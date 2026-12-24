//! Schema-ladder, WAL, lifecycle and restart-replay evidence for the persistence lane.
//!
//! Fixtures are built from the candidate's own v1-v5 fixture DDL (v6 is created by the store), not from a SQLite file produced by
//! the Python oracle. The oracle's current shape is recorded separately in
//! `parity/SCHEMA-DIFF.md`; these tests pin the candidate ladder and the durability behavior
//! users depend on when several processes share one profile store.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionMessage, SessionStore};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn test_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-persistence-schema-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .unwrap();
    home.ensure().unwrap();
    (root, home)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn read_stamp(home: &ProfileHome) -> (i64, i64) {
    let connection = Connection::open(home.state_path()).unwrap();
    let version = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    let user_version = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    (version, user_version)
}

fn schema_fingerprint(home: &ProfileHome) -> String {
    let connection = Connection::open(home.state_path()).unwrap();
    let mut statement = connection
        .prepare(
            "SELECT type, name, tbl_name, COALESCE(sql, '')
             FROM sqlite_master
             WHERE name NOT LIKE 'sqlite_%'
             ORDER BY type, name",
        )
        .unwrap();
    let objects = statement
        .query_map([], |row| {
            Ok(format!(
                "{}|{}|{}|{}",
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    drop(statement);
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    let journal_mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    let sessions: i64 = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    let messages: i64 = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    format!(
        "user_version={user_version}\njournal_mode={journal_mode}\nsessions={sessions}\nmessages={messages}\n{}",
        objects.join("\n")
    )
}

const V1_SESSIONS: &str = "CREATE TABLE sessions (
         id TEXT PRIMARY KEY,
         profile TEXT NOT NULL,
         model TEXT NOT NULL,
         title TEXT,
         started_at INTEGER NOT NULL,
         ended_at INTEGER
     )";
const V2_SESSIONS: &str = "CREATE TABLE sessions (
         id TEXT PRIMARY KEY,
         profile TEXT NOT NULL,
         model TEXT NOT NULL,
         title TEXT,
         started_at INTEGER NOT NULL,
         ended_at INTEGER,
         end_reason TEXT
     )";
const LEGACY_MESSAGES: &str = "CREATE TABLE messages (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
         role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
         content TEXT NOT NULL,
         created_at INTEGER NOT NULL
     )";
const TOOL_MESSAGES: &str = "CREATE TABLE messages (
         id INTEGER PRIMARY KEY AUTOINCREMENT,
         session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
         role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
         content TEXT NOT NULL,
         created_at INTEGER NOT NULL,
         tool_name TEXT,
         tool_call_id TEXT,
         tool_calls TEXT
     )";
const COMMON_INDEXES: &str = "CREATE INDEX idx_messages_session ON messages(session_id, id);
     CREATE INDEX idx_sessions_started ON sessions(started_at DESC);";

/// Build the candidate's DDL for one ladder rung. v6/v7 are produced by the store itself; v1-v5
/// are the exact shapes each migration branch validates before advancing the stamp.
fn seed_fixture(home: &ProfileHome, version: i64) {
    if version >= 6 {
        let store = SessionStore::open(home).unwrap();
        let id = format!("fixture-v{version}");
        store
            .create_session_with_id(&id, "default", "fixture-model", Some("fixture"), 100)
            .unwrap();
        store
            .append_message_at(&id, "user", &format!("fixture v{version} message"), 101)
            .unwrap();
        return;
    }
    let connection = Connection::open(home.state_path()).unwrap();
    let mut sql = format!(
        "CREATE TABLE schema_version (version INTEGER NOT NULL);
         INSERT INTO schema_version (version) VALUES ({version});"
    );
    sql.push_str(match version {
        1 => V1_SESSIONS,
        2..=5 => V2_SESSIONS,
        _ => unreachable!(),
    });
    sql.push(';');
    sql.push_str(if version <= 2 {
        LEGACY_MESSAGES
    } else {
        TOOL_MESSAGES
    });
    sql.push(';');
    sql.push_str(COMMON_INDEXES);
    sql.push_str(&format!(
        "INSERT INTO sessions (id, profile, model, title, started_at)
             VALUES ('fixture-v{version}', 'default', 'fixture-model', 'fixture', 100);
         INSERT INTO messages (session_id, role, content, created_at)
             VALUES ('fixture-v{version}', 'user', 'fixture v{version} message', 101);
         PRAGMA user_version = {version};"
    ));
    if version >= 4 {
        sql.push_str(
            "CREATE VIRTUAL TABLE message_fts USING fts5(
                 content,
                 tool_name,
                 tool_calls,
                 tokenize = 'unicode61 remove_diacritics 2'
             );
             INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
                 SELECT id, content, COALESCE(tool_name, ''), COALESCE(tool_calls, '')
                 FROM messages;",
        );
    }
    if version == 5 {
        sql.push_str(
            "CREATE TABLE usage (
                 session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
                 prompt_tokens INTEGER NOT NULL DEFAULT 0,
                 completion_tokens INTEGER NOT NULL DEFAULT 0,
                 cached_tokens INTEGER NOT NULL DEFAULT 0,
                 cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
                 reasoning_tokens INTEGER NOT NULL DEFAULT 0,
                 calls INTEGER NOT NULL DEFAULT 0,
                 priced_calls INTEGER NOT NULL DEFAULT 0,
                 unpriced_calls INTEGER NOT NULL DEFAULT 0,
                 cost_usd REAL NOT NULL DEFAULT 0
             );",
        );
    }
    connection.execute_batch(&sql).unwrap();
}

#[test]
fn migration_ladder_stamps_every_boundary_and_reopens_idempotently() {
    for version in 1..=7 {
        let (root, home) = test_home(&format!("ladder-v{version}"));
        seed_fixture(&home, version);
        let session_id = format!("fixture-v{version}");

        let store = SessionStore::open(&home).unwrap();
        let resumed = store.resume(&session_id).unwrap();
        assert_eq!(resumed.messages.len(), 1, "v{version} row lost");
        assert_eq!(
            resumed.messages[0].content,
            format!("fixture v{version} message")
        );
        assert_eq!(resumed.messages[0].created_at, 101);
        assert_eq!(resumed.session.message_count, 1);
        assert_eq!(
            store.search_messages("fixture", 10, None).unwrap().len(),
            1,
            "v{version} text must be indexed after the ladder"
        );
        store
            .append_message_at(&session_id, "user", "post-migration row", 200)
            .unwrap();
        drop(store);

        assert_eq!(read_stamp(&home), (7, 7), "v{version} stamp");
        let fingerprint = schema_fingerprint(&home);

        // Running the ladder again is a v7 validation-only open: no DDL, rows, stamp or index
        // may move.
        let reopened = SessionStore::open(&home).unwrap();
        assert_eq!(
            reopened.resume(&session_id).unwrap().messages.len(),
            2,
            "v{version} rows changed on reopen"
        );
        drop(reopened);
        assert_eq!(read_stamp(&home), (7, 7), "v{version} reopen stamp");
        assert_eq!(
            schema_fingerprint(&home),
            fingerprint,
            "second open changed the v{version} schema"
        );

        fs::remove_dir_all(root).unwrap();
    }
}

fn seed_stamped_without_schema(home: &ProfileHome, version: i64) {
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute_batch(&format!(
            "CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES ({version});
             CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 profile TEXT NOT NULL,
                 model TEXT NOT NULL,
                 title TEXT,
                 started_at INTEGER NOT NULL,
                 ended_at INTEGER,
                 end_reason TEXT
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 tool_name TEXT,
                 tool_call_id TEXT,
                 tool_calls TEXT
             );
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('preserved', 'default', 'model', 10);
             PRAGMA user_version = {version};"
        ))
        .unwrap();
}

#[test]
fn ladder_refuses_zero_and_future_stamps_without_partial_migration() {
    for (label, version, expected) in [
        ("zero", 0_i64, "unsupported database version 0"),
        ("next", 8, "newer than supported version 7"),
        ("far", 99, "newer than supported version 7"),
    ] {
        let (root, home) = test_home(&format!("refusal-{label}"));
        seed_stamped_without_schema(&home, version);

        let error = match SessionStore::open(&home) {
            Ok(_) => panic!("{label}: unsupported stamp {version} was accepted"),
            Err(error) => error.to_string(),
        };
        assert!(error.contains(expected), "{label}: {error}");

        assert_eq!(read_stamp(&home), (version, version), "{label}");
        let connection = Connection::open(home.state_path()).unwrap();
        let tables: Vec<String> = connection
            .prepare(
                "SELECT name FROM sqlite_master
                 WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
                 ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            tables,
            ["messages", "schema_version", "sessions"],
            "{label}: refusal must not add a partial table"
        );
        let preserved: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'preserved'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 1, "{label}: refused open dropped rows");
        drop(connection);

        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn wal_mode_is_active_and_sidecars_are_private() {
    let (root, home) = test_home("wal");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("wal-session", "default", "model", None, 10)
        .unwrap();
    store
        .append_message_at("wal-session", "user", "durable", 11)
        .unwrap();

    let connection = Connection::open(home.state_path()).unwrap();
    let mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");

    assert!(
        with_suffix(&home.state_path(), "-wal").is_file(),
        "an uncheckpointed commit must have a WAL sidecar"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for suffix in ["-wal", "-shm"] {
            let path = with_suffix(&home.state_path(), suffix);
            if path.exists() {
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600,
                    "{suffix} must not be world/group readable"
                );
            }
        }
    }

    drop(connection);
    drop(store);
    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(
        reopened.resume("wal-session").unwrap().messages[0].content,
        "durable"
    );
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn eight_writers_commit_without_corruption() {
    let (root, home) = test_home("eight-writers");
    {
        let store = SessionStore::open(&home).unwrap();
        store
            .create_session_with_id("writers", "default", "model", None, 1)
            .unwrap();
    }

    let workers = 8usize;
    let per_worker = 8usize;
    let barrier = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for worker in 0..workers {
        let worker_home = home.clone();
        let worker_barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), String> {
            let store = SessionStore::open(&worker_home);
            worker_barrier.wait();
            let store = store.map_err(|error| error.to_string())?;
            for offset in 0..per_worker {
                store
                    .append_message_at(
                        "writers",
                        "user",
                        &format!("worker-{worker}-{offset}"),
                        (worker * per_worker + offset) as i64,
                    )
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        }));
    }
    barrier.wait();
    for handle in handles {
        handle.join().unwrap().unwrap();
    }

    let store = SessionStore::open(&home).unwrap();
    let resumed = store.resume("writers").unwrap();
    assert_eq!(resumed.messages.len(), workers * per_worker);
    assert!(resumed
        .messages
        .windows(2)
        .all(|window| window[0].id < window[1].id));
    let mut contents = resumed
        .messages
        .iter()
        .map(|message| message.content.clone())
        .collect::<Vec<_>>();
    contents.sort();
    contents.dedup();
    assert_eq!(contents.len(), workers * per_worker);
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    let integrity: String = connection
        .query_row("PRAGMA integrity_check", [], |row| row.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");
    let mut foreign_keys = connection.prepare("PRAGMA foreign_key_check").unwrap();
    assert!(foreign_keys.query([]).unwrap().next().unwrap().is_none());
    let mode: String = connection
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(foreign_keys);
    drop(connection);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn writer_waits_for_a_held_write_lock_instead_of_failing_immediately() {
    let (root, home) = test_home("busy-timeout");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("busy", "default", "model", None, 1)
        .unwrap();

    let raw = Connection::open(home.state_path()).unwrap();
    raw.execute_batch("PRAGMA busy_timeout = 30000; BEGIN IMMEDIATE")
        .unwrap();
    let release = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1000));
        raw.execute_batch("COMMIT").unwrap();
    });

    let started = Instant::now();
    store
        .append_message_at("busy", "user", "waited for the lock", 2)
        .unwrap();
    let waited = started.elapsed();
    release.join().unwrap();
    assert!(
        waited >= Duration::from_millis(500),
        "append returned after {waited:?}; a busy_timeout of 0 would not wait"
    );
    assert_eq!(store.resume("busy").unwrap().messages.len(), 1);
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn interleaved_sessions_keep_lifecycle_order_and_tool_pairs_isolated() {
    let (root, home) = test_home("interleaved");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("alpha", "default", "model", Some("Alpha"), 10)
        .unwrap();
    store
        .create_session_with_id("beta", "default", "model", Some("Beta"), 11)
        .unwrap();

    let alpha_calls = json!([{
        "id": "call_alpha",
        "type": "function",
        "function": {"name": "echo", "arguments": "{\"x\":1}"}
    }]);
    let beta_calls = json!([{
        "id": "call_beta",
        "type": "function",
        "function": {"name": "echo", "arguments": "{\"x\":2}"}
    }]);

    store
        .append_message_at("alpha", "user", "alpha-user", 20)
        .unwrap();
    store
        .append_message_at("beta", "user", "beta-user", 21)
        .unwrap();
    store
        .append_messages(
            "alpha",
            &[
                MessageInput::assistant_tool_calls("", alpha_calls.clone(), 22),
                MessageInput::tool_result("call_alpha", "echo", "alpha-result", 22),
            ],
        )
        .unwrap();
    store
        .append_messages(
            "beta",
            &[
                MessageInput::assistant_tool_calls("", beta_calls.clone(), 23),
                MessageInput::tool_result("call_beta", "echo", "beta-result", 23),
            ],
        )
        .unwrap();

    assert!(store.end_session_at("alpha", "agent_close", 30).unwrap());
    assert!(
        !store.end_session_at("alpha", "agent_close", 31).unwrap(),
        "a second end must not move the first stamp"
    );
    store
        .append_message_at("beta", "user", "beta-after", 32)
        .unwrap();
    assert!(
        store
            .append_message_at("alpha", "user", "must-fail", 33)
            .is_err(),
        "an ended session accepts no rows while its sibling keeps writing"
    );

    let beta_resume = store.resume("beta").unwrap();
    assert_eq!(
        beta_resume
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool", "user"]
    );
    assert_eq!(
        beta_resume.messages[1].tool_calls.as_ref(),
        Some(&beta_calls)
    );
    assert_eq!(
        beta_resume.messages[2].tool_call_id.as_deref(),
        Some("call_beta")
    );
    assert_eq!(beta_resume.messages[3].content, "beta-after");
    assert_eq!(beta_resume.session.ended_at, None);

    let alpha_resume = store.resume("alpha").unwrap();
    assert_eq!(alpha_resume.session.ended_at, Some(30));
    assert_eq!(alpha_resume.session.message_count, 3);
    assert_eq!(
        alpha_resume.messages[1].tool_calls.as_ref(),
        Some(&alpha_calls)
    );
    assert_eq!(
        alpha_resume.messages[2].tool_call_id.as_deref(),
        Some("call_alpha")
    );
    assert!(alpha_resume
        .messages
        .windows(2)
        .all(|window| window[0].id < window[1].id));

    let counts = store
        .list(10)
        .unwrap()
        .into_iter()
        .map(|summary| (summary.id, summary.message_count))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(counts.get("alpha"), Some(&3));
    assert_eq!(counts.get("beta"), Some(&4));

    drop(store);
    let reopened = SessionStore::open(&home).unwrap();
    assert!(reopened
        .append_message_at("alpha", "user", "still-ended", 40)
        .is_err());
    assert!(reopened.reopen_session("alpha").unwrap());
    assert!(!reopened.reopen_session("alpha").unwrap());
    reopened
        .append_message_at("alpha", "user", "alpha-after-reopen", 41)
        .unwrap();
    assert!(reopened.end_session_at("beta", "user_exit", 42).unwrap());
    assert_eq!(reopened.get("alpha").unwrap().unwrap().ended_at, None);
    assert_eq!(reopened.get("beta").unwrap().unwrap().ended_at, Some(42));
    drop(reopened);

    fs::remove_dir_all(root).unwrap();
}

fn transcript_shape(
    messages: &[SessionMessage],
) -> Vec<(
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<Value>,
)> {
    messages
        .iter()
        .map(|message| {
            (
                message.role.clone(),
                message.content.clone(),
                message.created_at,
                message.tool_name.clone(),
                message.tool_call_id.clone(),
                message.tool_calls.clone(),
            )
        })
        .collect()
}

#[test]
fn restart_mid_turn_replays_the_same_transcript() {
    let (root, home) = test_home("restart-replay");
    let calls = json!([{
        "id": "call_1",
        "type": "function",
        "function": {"name": "echo", "arguments": "{\"ok\":true}"}
    }]);

    {
        let store = SessionStore::open(&home).unwrap();
        store
            .create_session_with_id("crash-replay", "default", "model", Some("Restart"), 100)
            .unwrap();
        store
            .append_messages(
                "crash-replay",
                &[MessageInput::assistant_tool_calls(
                    "working",
                    calls.clone(),
                    101,
                )],
            )
            .unwrap();
        assert_eq!(store.resume("crash-replay").unwrap().messages.len(), 1);
    }

    // Restart 1: the assistant tool-call row is durable and keeps its identity.
    let first_ids;
    {
        let store = SessionStore::open(&home).unwrap();
        let resumed = store.resume("crash-replay").unwrap();
        assert_eq!(resumed.messages.len(), 1);
        assert_eq!(resumed.messages[0].role, "assistant");
        assert_eq!(resumed.messages[0].content, "working");
        assert_eq!(resumed.messages[0].tool_calls.as_ref(), Some(&calls));
        assert_eq!(
            store
                .message_role("crash-replay", resumed.messages[0].id)
                .unwrap(),
            Some("assistant".to_owned())
        );
        first_ids = resumed
            .messages
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>();

        store
            .append_messages(
                "crash-replay",
                &[MessageInput::tool_result(
                    "call_1",
                    "echo",
                    "{\"ok\":true}",
                    102,
                )],
            )
            .unwrap();

        // A torn batch is atomic: the paired assistant row must not survive without its result.
        let before = store.resume("crash-replay").unwrap().messages;
        let torn = [
            MessageInput::assistant_tool_calls("", calls.clone(), 103),
            MessageInput::tool_result("", "echo", "missing call id", 103),
        ];
        assert!(store.append_messages("crash-replay", &torn).is_err());
        assert_eq!(store.resume("crash-replay").unwrap().messages, before);
        assert_eq!(
            store.latest_message_row("crash-replay", "tool", 0).unwrap(),
            Some(before[1].id)
        );
        assert_eq!(store.read_messages("crash-replay").unwrap(), before);
    }

    // Restart 2: the transcript resumes with the same rows and ids, then completes the turn.
    let store = SessionStore::open(&home).unwrap();
    let replayed = store.resume("crash-replay").unwrap();
    assert_eq!(
        replayed
            .messages
            .iter()
            .map(|message| message.id)
            .collect::<Vec<_>>()[..first_ids.len()],
        first_ids[..],
        "restart must not duplicate or renumber the persisted prefix"
    );
    assert_eq!(
        replayed
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["assistant", "tool"]
    );
    assert_eq!(replayed.messages[1].tool_name.as_deref(), Some("echo"));
    assert_eq!(replayed.messages[1].tool_call_id.as_deref(), Some("call_1"));
    assert_eq!(replayed.messages[1].content, "{\"ok\":true}");
    store
        .append_message_at("crash-replay", "assistant", "finished", 104)
        .unwrap();

    // Control: the same logical rows appended atomically have the same user-visible transcript.
    store
        .create_session_with_id("control", "default", "model", Some("Control"), 200)
        .unwrap();
    store
        .append_messages(
            "control",
            &[
                MessageInput::assistant_tool_calls("working", calls.clone(), 101),
                MessageInput::tool_result("call_1", "echo", "{\"ok\":true}", 102),
                MessageInput::new("assistant", "finished", 104),
            ],
        )
        .unwrap();

    let replayed = store.resume("crash-replay").unwrap();
    let control = store.resume("control").unwrap();
    assert_eq!(
        transcript_shape(&replayed.messages),
        transcript_shape(&control.messages)
    );
    assert_eq!(replayed.session.message_count, 3);
    assert_eq!(replayed.messages[2].content, "finished");

    let replayed_json: Value =
        serde_json::from_str(&store.export_session_json("crash-replay").unwrap()).unwrap();
    let control_json: Value =
        serde_json::from_str(&store.export_session_json("control").unwrap()).unwrap();
    assert_eq!(replayed_json["messages"], control_json["messages"]);
    assert_eq!(replayed_json["session"]["message_count"], 3);
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

fn seed_v6_fixture(home: &ProfileHome) {
    let connection = Connection::open(home.state_path()).unwrap();
    let sql = format!(
        "CREATE TABLE schema_version (version INTEGER NOT NULL);
         INSERT INTO schema_version (version) VALUES (6);
         {V2_SESSIONS};
         ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0;
         {TOOL_MESSAGES};
         {COMMON_INDEXES}
         CREATE TABLE usage (
             session_id TEXT PRIMARY KEY REFERENCES sessions(id) ON DELETE CASCADE,
             prompt_tokens INTEGER NOT NULL DEFAULT 0,
             completion_tokens INTEGER NOT NULL DEFAULT 0,
             cached_tokens INTEGER NOT NULL DEFAULT 0,
             cache_creation_tokens INTEGER NOT NULL DEFAULT 0,
             reasoning_tokens INTEGER NOT NULL DEFAULT 0,
             calls INTEGER NOT NULL DEFAULT 0,
             priced_calls INTEGER NOT NULL DEFAULT 0,
             unpriced_calls INTEGER NOT NULL DEFAULT 0,
             cost_usd REAL NOT NULL DEFAULT 0
         );
         CREATE VIRTUAL TABLE message_fts USING fts5(
             content,
             tool_name,
             tool_calls,
             tokenize = 'unicode61 remove_diacritics 2'
         );
         INSERT INTO sessions (id, profile, model, title, started_at)
             VALUES ('fixture-v6', 'default', 'fixture-model', 'fixture', 100);
         INSERT INTO messages (session_id, role, content, created_at)
             VALUES ('fixture-v6', 'user', 'fixture v6 message', 101);
         INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
             SELECT id, content, COALESCE(tool_name, ''), COALESCE(tool_calls, '')
             FROM messages;
         PRAGMA user_version = 6;"
    );
    connection.execute_batch(&sql).unwrap();
}

#[test]
fn v6_migration_keeps_hidden_filtering_in_state_meta_without_schema_drift() {
    let (root, home) = test_home("v6-hidden");
    seed_v6_fixture(&home);
    assert_eq!(read_stamp(&home), (6, 6));

    let store = SessionStore::open(&home).unwrap();
    assert_eq!(read_stamp(&home), (7, 7));
    assert!(
        !store.get("fixture-v6").unwrap().unwrap().hidden,
        "migrated v6 rows default to visible"
    );
    let fingerprint = schema_fingerprint(&home);
    assert!(store.set_hidden("fixture-v6", true).unwrap());
    assert_eq!(
        schema_fingerprint(&home),
        fingerprint,
        "hidden filtering must use existing state_meta without altering the v7 schema"
    );
    assert_eq!(read_stamp(&home), (7, 7));
    assert!(store.list(10).unwrap().is_empty());
    let all = store.list_filtered(10, 0, true).unwrap();
    assert_eq!(all.len(), 1);
    assert!(all[0].hidden);
    drop(store);

    let reopened = SessionStore::open(&home).unwrap();
    assert!(reopened.get("fixture-v6").unwrap().unwrap().hidden);
    assert!(reopened.list(10).unwrap().is_empty());
    assert_eq!(
        reopened.resume("fixture-v6").unwrap().messages.len(),
        1,
        "hidden sessions remain resumable by id"
    );
    drop(reopened);
    assert_eq!(read_stamp(&home), (7, 7));
    assert_eq!(schema_fingerprint(&home), fingerprint);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn patch_pin_clears_hidden_except_canonical_bot_chat() {
    use hermes_agent_rs::web_server::{WebServer, WebServerConfig};

    let (root, home) = test_home("pin-hidden");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("pin-me", "default", "fixture-model", None, 10)
        .unwrap();
    store.set_hidden("pin-me", true).unwrap();
    store
        .create_session_with_id("bot-chat", "default", "fixture-model", Some("Bot Chat"), 20)
        .unwrap();
    store.set_hidden("bot-chat", true).unwrap();
    drop(store);
    let fingerprint = schema_fingerprint(&home);

    let runtime = WebServer::new(WebServerConfig::new(home.clone()))
        .bind()
        .await
        .unwrap();
    let api = runtime.desktop_api();

    // A pin after an explicit hidden in the same request wins, and the cleared flag is durable.
    let response = api
        .request(
            "PATCH",
            "/api/sessions/pin-me",
            Some(&json!({"hidden": true, "pinned": true})),
        )
        .await
        .unwrap();
    assert_eq!(response["hermesIpc"], json!("ok"));
    let value = &response["value"];
    assert_eq!(value["pinned"], json!(true));
    assert_eq!(value["hidden"], json!(false));
    assert_eq!(value["session"]["hidden"], json!(false));

    // The hidden canonical Bot Chat stays hidden when pinned.
    let bot = api
        .request(
            "PATCH",
            "/api/sessions/bot-chat",
            Some(&json!({"pinned": true})),
        )
        .await
        .unwrap();
    assert_eq!(bot["hermesIpc"], json!("ok"));
    assert_eq!(bot["value"]["pinned"], json!(true));
    assert_eq!(bot["value"]["hidden"], json!(true));
    assert_eq!(bot["value"]["session"]["hidden"], json!(true));

    let listed = api.request("GET", "/api/sessions", None).await.unwrap();
    let sessions = listed["value"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["id"], json!("pin-me"));
    assert_eq!(sessions[0]["hidden"], json!(false));
    drop(runtime);

    let reopened = SessionStore::open(&home).unwrap();
    assert!(!reopened.get("pin-me").unwrap().unwrap().hidden);
    assert!(reopened.get("bot-chat").unwrap().unwrap().hidden);
    drop(reopened);
    assert_eq!(schema_fingerprint(&home), fingerprint);
    fs::remove_dir_all(root).unwrap();
}
