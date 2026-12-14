use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionStore};
use rusqlite::Connection;
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn test_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-persistence-{label}-{}-{}",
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

#[test]
fn restart_persists_transcript_and_lifecycle() {
    let (root, home) = test_home("restart");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("restart-session", "default", "model-a", Some("title"), 100)
        .unwrap();
    store
        .append_message_at("restart-session", "user", "first", 200)
        .unwrap();
    store
        .append_message_at("restart-session", "assistant", "second", 100)
        .unwrap();

    let resumed = store.resume("restart-session").unwrap();
    assert_eq!(resumed.session.message_count, 2);
    assert_eq!(
        resumed
            .messages
            .iter()
            .map(|message| (
                message.role.as_str(),
                message.content.as_str(),
                message.created_at
            ))
            .collect::<Vec<_>>(),
        vec![("user", "first", 200), ("assistant", "second", 100)]
    );
    drop(store);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(home.state_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    let restarted = SessionStore::open(&home).unwrap();
    let listed = restarted.list(10).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "restart-session");
    assert_eq!(listed[0].message_count, 2);
    assert_eq!(listed[0].started_at, 100);

    assert!(restarted
        .end_session_at("restart-session", "agent_close", 300)
        .unwrap());
    assert!(restarted
        .append_message_at("restart-session", "user", "rejected", 301)
        .is_err());
    let ended = restarted.resume("restart-session").unwrap();
    assert_eq!(ended.session.ended_at, Some(300));
    assert_eq!(ended.session.end_reason.as_deref(), Some("agent_close"));

    drop(restarted);
    let reopened = SessionStore::open(&home).unwrap();
    assert!(reopened.reopen_session("restart-session").unwrap());
    assert!(!reopened.reopen_session("restart-session").unwrap());
    reopened
        .append_message_at("restart-session", "user", "after reopen", 400)
        .unwrap();
    let final_state = reopened.resume("restart-session").unwrap();
    assert_eq!(final_state.session.ended_at, None);
    assert_eq!(final_state.session.end_reason, None);
    assert_eq!(final_state.messages.len(), 3);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn failed_batch_append_rolls_back_all_rows() {
    let (root, home) = test_home("rollback");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("rollback-session", "default", "model", None, 1)
        .unwrap();
    let messages = [
        MessageInput::new("user", "committed only if the batch succeeds", 2),
        MessageInput::new("system", "must fail", 3),
    ];
    assert!(store
        .append_messages("rollback-session", &messages)
        .is_err());
    assert!(store.read_messages("rollback-session").unwrap().is_empty());
    assert_eq!(store.list(10).unwrap()[0].message_count, 0);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn schema_corruption_is_refused_without_resetting_data() {
    let (root, home) = test_home("corrupt");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("preserve-me", "default", "model", None, 10)
        .unwrap();
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    connection.execute("DROP TABLE messages", []).unwrap();
    drop(connection);

    let error = match SessionStore::open(&home) {
        Ok(_) => panic!("corrupt schema was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("schema"));

    let connection = Connection::open(home.state_path()).unwrap();
    let count: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = 'preserve-me'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn newer_schema_is_refused_without_downgrade() {
    let (root, home) = test_home("newer-schema");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("future-row", "default", "model", None, 10)
        .unwrap();
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute("UPDATE schema_version SET version = 99", [])
        .unwrap();
    connection
        .execute_batch("PRAGMA user_version = 99")
        .unwrap();
    drop(connection);

    let error = match SessionStore::open(&home) {
        Ok(_) => panic!("newer schema was accepted"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("newer"));
    let connection = Connection::open(home.state_path()).unwrap();
    let version: i64 = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 99);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn known_unversioned_schema_is_migrated_in_place() {
    let (root, home) = test_home("migration");
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 profile TEXT NOT NULL,
                 model TEXT NOT NULL,
                 title TEXT,
                 started_at INTEGER NOT NULL,
                 ended_at INTEGER
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE INDEX idx_sessions_started ON sessions(started_at DESC);
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('legacy', 'default', 'legacy-model', 11);
             INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('legacy', 'user', 'old data', 12);",
        )
        .unwrap();
    drop(connection);

    let store = SessionStore::open(&home).unwrap();
    let resumed = store.resume("legacy").unwrap();
    assert_eq!(resumed.session.message_count, 1);
    assert_eq!(resumed.messages[0].content, "old data");
    assert_eq!(resumed.messages[0].created_at, 12);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn separate_connections_see_committed_rows_and_concurrent_appends_are_ordered() {
    let (root, home) = test_home("concurrent");
    let first = SessionStore::open(&home).unwrap();
    first
        .create_session_with_id("concurrent-session", "default", "model", None, 1)
        .unwrap();
    drop(first);

    let workers = 4;
    let per_worker = 8;
    let barrier = Arc::new(Barrier::new(workers + 1));
    let mut handles = Vec::new();
    for worker in 0..workers {
        let worker_home = home.clone();
        let worker_barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), String> {
            let store = SessionStore::open(&worker_home).map_err(|error| error.to_string())?;
            worker_barrier.wait();
            for offset in 0..per_worker {
                store
                    .append_message_at(
                        "concurrent-session",
                        "user",
                        &format!("worker-{worker}-{offset}"),
                        (worker * per_worker + offset) as i64,
                    )
                    .map_err(|error| error.to_string())?;
            }
            Ok(())
        }));
    }

    let reader_home = home.clone();
    let reader_barrier = Arc::clone(&barrier);
    let reader = thread::spawn(move || -> Result<(), String> {
        let store = SessionStore::open(&reader_home).map_err(|error| error.to_string())?;
        reader_barrier.wait();
        for _ in 0..32 {
            let rows = store.list(10).map_err(|error| error.to_string())?;
            if let Some(row) = rows.first() {
                if row.message_count > (workers * per_worker) as i64 {
                    return Err("reader observed an impossible count".to_owned());
                }
            }
        }
        Ok(())
    });

    for handle in handles {
        handle.join().unwrap().unwrap();
    }
    reader.join().unwrap().unwrap();

    let final_store = SessionStore::open(&home).unwrap();
    let resumed = final_store.resume("concurrent-session").unwrap();
    assert_eq!(resumed.messages.len(), workers * per_worker);
    assert!(resumed
        .messages
        .windows(2)
        .all(|window| window[0].id < window[1].id));
    assert_eq!(
        final_store.list(10).unwrap()[0].message_count,
        (workers * per_worker) as i64
    );
    fs::remove_dir_all(root).unwrap();
}

#[cfg(unix)]
#[test]
fn state_database_symlink_is_rejected() {
    use std::os::unix::fs::symlink;

    let (root, home) = test_home("state-symlink");
    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::write(&outside, b"do not touch").unwrap();
    symlink(&outside, home.state_path()).unwrap();

    assert!(SessionStore::open(&home).is_err());
    assert_eq!(fs::read(&outside).unwrap(), b"do not touch");
    fs::remove_file(&outside).unwrap();
    fs::remove_dir_all(root).unwrap();
}

// ── Differential fixtures pinned to Hermes Agent v1.0.2 ──────────────────────────────────────
//
// Oracle: /home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.0.2 at 750c82d8.
// Title expectations were produced by executing
// `persistence.conversation.sessions.sanitize_title` in that tree. Conflict, recency, lifecycle
// and schema expectations come from persistence/conversation/sessions.py,
// persistence/sqlite/conversation/_store/{sessions,titles,compression}.py and
// persistence/sqlite/_schema.py / _schema_ddl.py. Every scenario carries an explicit negative
// control; schema-shape cases alone are never treated as user-path parity.

const ORACLE_TITLE_FIXTURES: &[(&str, Option<&str>)] = &[
    ("  hello   world  ", Some("hello world")),
    ("a\tb\nc\rd", Some("a b c d")),
    ("a\u{0}b\u{7}c\u{7f}d", Some("abcd")),
    ("zero\u{200b}width\u{200f}", Some("zerowidth")),
    ("bidi\u{202e}override\u{2069}", Some("bidioverride")),
    ("\u{feff}bom", Some("bom")),
    ("line\u{2028}sep", Some("linesep")),
    ("nbsp\u{a0}here", Some("nbsp here")),
    ("object\u{fffc}", Some("object")),
    ("\u{202f}narrow", Some("narrow")),
    ("   ", None),
    ("\t\n", None),
    (" Title #2 ", Some("Title #2")),
];

#[test]
fn oracle_title_sanitization_fixtures_match_store_rows() {
    let (root, home) = test_home("oracle-title-sanitize");
    let store = SessionStore::open(&home).unwrap();
    for (index, (input, expected)) in ORACLE_TITLE_FIXTURES.iter().enumerate() {
        let id = format!("sanitize-{index}");
        store
            .create_session_with_id(&id, "default", "model", Some(input), 100)
            .unwrap();
        assert_eq!(
            store.get(&id).unwrap().unwrap().title.as_deref(),
            *expected,
            "fixture {index}, input {input:?}"
        );
    }

    // Negative control: the oracle raises past 100 cleaned characters and writes no row.
    let too_long = "x".repeat(101);
    let before = store.list(100).unwrap().len();
    let error = store
        .create_session_with_id("too-long", "default", "model", Some(&too_long), 100)
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("Title too long (101 chars, max 100)"));
    assert!(store.get("too-long").unwrap().is_none());
    assert_eq!(store.list(100).unwrap().len(), before);

    // Boundary control: exactly 100 cleaned characters is accepted.
    let boundary = "y".repeat(100);
    store
        .create_session_with_id("boundary", "default", "model", Some(&boundary), 100)
        .unwrap();
    assert_eq!(
        store.get("boundary").unwrap().unwrap().title.as_deref(),
        Some(boundary.as_str())
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oracle_title_conflicts_yield_only_to_ended_empty_holders() {
    let (root, home) = test_home("oracle-title-conflict");
    let store = SessionStore::open(&home).unwrap();

    // A live empty holder keeps its title (oracle test_sessions title param: holder_ended=False).
    store
        .create_session_with_id("ghost", "default", "model", Some("Canada"), 10)
        .unwrap();
    let error = store
        .create_session_with_id("live-new", "default", "model", Some("Canada"), 11)
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("Title 'Canada' is already in use by session ghost"));
    assert!(store.get("live-new").unwrap().is_none());
    assert_eq!(
        store.get("ghost").unwrap().unwrap().title.as_deref(),
        Some("Canada")
    );

    // Negative control: the generated-id create path enforces the same conflict and rolls back.
    let error = store
        .create_session("default", "model", Some("Canada"))
        .unwrap_err();
    assert!(error.to_string().contains("already in use"));
    assert_eq!(store.list(10).unwrap().len(), 1);

    // An ended, never-messaged holder is the oracle ghost and yields its title.
    store.end_session_at("ghost", "user_exit", 20).unwrap();
    store
        .create_session_with_id("real", "default", "model", Some("Canada"), 21)
        .unwrap();
    assert_eq!(store.get("ghost").unwrap().unwrap().title, None);
    assert_eq!(
        store.get("real").unwrap().unwrap().title.as_deref(),
        Some("Canada")
    );

    // A live empty holder again keeps the title.
    let error = store
        .create_session_with_id("second", "default", "model", Some("Canada"), 22)
        .unwrap_err();
    assert!(error.to_string().contains("session real"));

    // An ended holder that has a message keeps the title.
    store
        .append_message_at("real", "user", "hello", 23)
        .unwrap();
    store.end_session_at("real", "user_exit", 24).unwrap();
    let error = store
        .create_session_with_id("third", "default", "model", Some("Canada"), 25)
        .unwrap_err();
    assert!(error.to_string().contains("session real"));

    // Surrounding whitespace sanitizes to the same title and cannot evade the conflict.
    let error = store
        .create_session_with_id("fourth", "default", "model", Some("  Canada  "), 26)
        .unwrap_err();
    assert!(error.to_string().contains("session real"));

    // Legacy stores can hold duplicate titles (earlier candidates did not constrain them): every
    // ended-empty holder yields, while any live holder refuses and leaves the ghost untouched.
    store
        .create_session_with_id("legacy-a", "default", "model", Some("Legacy"), 30)
        .unwrap();
    store
        .create_session_with_id("legacy-b", "default", "model", Some("Legacy #2"), 31)
        .unwrap();
    store.end_session_at("legacy-a", "agent_close", 32).unwrap();
    store.end_session_at("legacy-b", "agent_close", 33).unwrap();
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute(
            "UPDATE sessions SET title = 'Legacy' WHERE id IN ('legacy-a', 'legacy-b')",
            [],
        )
        .unwrap();
    drop(connection);
    store
        .create_session_with_id("legacy-real", "default", "model", Some("Legacy"), 34)
        .unwrap();
    assert_eq!(store.get("legacy-a").unwrap().unwrap().title, None);
    assert_eq!(store.get("legacy-b").unwrap().unwrap().title, None);

    store
        .create_session_with_id("mixed-a", "default", "model", Some("Mixed #1"), 35)
        .unwrap();
    store
        .create_session_with_id("mixed-b", "default", "model", Some("Mixed #2"), 36)
        .unwrap();
    store.end_session_at("mixed-a", "agent_close", 37).unwrap();
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute(
            "UPDATE sessions SET title = 'Mixed' WHERE id IN ('mixed-a', 'mixed-b')",
            [],
        )
        .unwrap();
    drop(connection);
    let error = store
        .create_session_with_id("mixed-new", "default", "model", Some("Mixed"), 38)
        .unwrap_err();
    assert!(error.to_string().contains("session mixed-b"));
    assert_eq!(
        store.get("mixed-a").unwrap().unwrap().title.as_deref(),
        Some("Mixed"),
        "a refused create must not partially clear the ghost holder"
    );
    assert!(store.get("mixed-new").unwrap().is_none());

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oracle_recency_ranks_sessions_by_freshest_message_or_start() {
    let (root, home) = test_home("oracle-recency");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("a", "default", "model", None, 100)
        .unwrap();
    store.append_message_at("a", "user", "a", 300).unwrap();
    store
        .create_session_with_id("b", "default", "model", None, 200)
        .unwrap();
    store
        .create_session_with_id("c", "default", "model", None, 400)
        .unwrap();
    store.append_message_at("c", "user", "c", 450).unwrap();
    store
        .create_session_with_id("d", "default", "model", None, 450)
        .unwrap();

    let listed = |limit| {
        store
            .list(limit)
            .unwrap()
            .into_iter()
            .map(|session| session.id)
            .collect::<Vec<_>>()
    };
    // `c` and `d` both rank at 450; started_at then breaks the tie, as the oracle list does.
    assert_eq!(listed(10), ["d", "c", "a", "b"]);
    assert_eq!(listed(2), ["d", "c"]);

    store.append_message_at("a", "user", "later", 500).unwrap();
    assert_eq!(listed(10), ["a", "d", "c", "b"]);

    // Negative control: a message older than the session start never moves recency backwards.
    store.append_message_at("b", "user", "stale", 50).unwrap();
    assert_eq!(listed(10), ["a", "d", "c", "b"]);
    assert_eq!(store.get("b").unwrap().unwrap().last_active_at, 200);
    assert_eq!(
        store.resume("a").unwrap().session.last_active_at,
        500,
        "resume exposes the same recency the list ranks"
    );

    // Negative control: ending a session is not activity and does not rotate its rank.
    store.end_session_at("a", "agent_close", 900).unwrap();
    assert_eq!(store.get("a").unwrap().unwrap().last_active_at, 500);
    assert_eq!(listed(10), ["a", "d", "c", "b"]);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oracle_end_first_wins_and_plain_reopen_clears_stamps() {
    let (root, home) = test_home("oracle-lifecycle");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("lifecycle", "default", "model", None, 100)
        .unwrap();

    assert!(store
        .end_session_at("lifecycle", "agent_close", 300)
        .unwrap());
    // First stamp wins; a stale second end must not rewrite the reason or timestamp.
    assert!(!store
        .end_session_at("lifecycle", "compression", 301)
        .unwrap());
    let ended = store.get("lifecycle").unwrap().unwrap();
    assert_eq!(ended.ended_at, Some(300));
    assert_eq!(ended.end_reason.as_deref(), Some("agent_close"));

    // Negative control: an ended session refuses appends until reopened.
    let error = store
        .append_message_at("lifecycle", "user", "late", 302)
        .unwrap_err();
    assert!(error.to_string().contains("reopen before appending"));

    assert!(store.reopen_session("lifecycle").unwrap());
    assert!(!store.reopen_session("lifecycle").unwrap());
    store
        .append_message_at("lifecycle", "user", "after reopen", 303)
        .unwrap();

    // The deliberate reopen verb clears automatic and boundary stamps too, matching the oracle's
    // plain reopen_session; the narrow reopen_if_explicitly_closed verb is not modeled.
    for (reason, at) in [("idle_timeout", 400), ("session_reset", 500)] {
        assert!(store.end_session_at("lifecycle", reason, at).unwrap());
        assert!(store.reopen_session("lifecycle").unwrap());
        assert_eq!(store.get("lifecycle").unwrap().unwrap().ended_at, None);
    }

    // Negative control: an empty reason stamps nothing.
    let error = store.end_session_at("lifecycle", "   ", 600).unwrap_err();
    assert!(error.to_string().contains("must not be empty"));
    assert_eq!(store.get("lifecycle").unwrap().unwrap().ended_at, None);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oracle_append_conflicts_and_insertion_order() {
    let (root, home) = test_home("oracle-append");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("append", "default", "model", None, 1)
        .unwrap();
    // Reads follow stored row id, never the caller's timestamp.
    store
        .append_message_at("append", "user", "first", 900)
        .unwrap();
    store
        .append_message_at("append", "assistant", "second", 100)
        .unwrap();
    let messages = store.read_messages("append").unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|message| message.content.as_str())
            .collect::<Vec<_>>(),
        ["first", "second"]
    );
    assert!(messages[0].id < messages[1].id);

    // An empty batch writes nothing.
    assert_eq!(store.append_messages("append", &[]).unwrap(), 0);

    // Negative control: a missing session is refused by name.
    let error = store
        .append_message_at("missing", "user", "x", 1)
        .unwrap_err();
    assert!(error.to_string().contains("session not found: missing"));

    // Negative control: a tool row without its pairing identity is refused, and
    // the bounded role vocabulary still rejects unknown roles.
    let error = store
        .append_message_at("append", "tool", "result", 1)
        .unwrap_err();
    assert!(error
        .to_string()
        .contains("tool rows require a non-empty tool_call_id"));
    let batch = [
        MessageInput::new("user", "would commit", 1000),
        MessageInput::new("system", "refused", 1001),
    ];
    assert!(store.append_messages("append", &batch).is_err());
    assert_eq!(store.read_messages("append").unwrap().len(), 2);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn oracle_v1_schema_migrates_forward_without_losing_rows() {
    let (root, home) = test_home("oracle-v1-migration");
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version (
                 version INTEGER NOT NULL CHECK (version > 0)
             );
             INSERT INTO schema_version (version) VALUES (1);
             CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 profile TEXT NOT NULL,
                 model TEXT NOT NULL,
                 title TEXT,
                 started_at INTEGER NOT NULL,
                 ended_at INTEGER
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE INDEX idx_sessions_started ON sessions(started_at DESC);
             PRAGMA user_version = 1;
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('legacy-v1', 'default', 'legacy-model', 11);
             INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('legacy-v1', 'user', 'old v1 data', 12);",
        )
        .unwrap();
    drop(connection);

    let store = SessionStore::open(&home).unwrap();
    let resumed = store.resume("legacy-v1").unwrap();
    assert_eq!(resumed.session.message_count, 1);
    assert_eq!(resumed.messages[0].content, "old v1 data");
    assert_eq!(resumed.session.end_reason, None);
    assert_eq!(resumed.session.last_active_at, 12);
    assert!(store
        .end_session_at("legacy-v1", "agent_close", 13)
        .unwrap());
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    let version: i64 = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!((version, user_version), (4, 4));
    drop(connection);

    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(
        reopened
            .resume("legacy-v1")
            .unwrap()
            .session
            .end_reason
            .as_deref(),
        Some("agent_close")
    );

    // Negative control: an incompatible v1 message table is refused before the migration ALTER,
    // leaving the sessions layout and every row untouched.
    let (bad_root, bad_home) = test_home("oracle-v1-refusal");
    let connection = Connection::open(bad_home.state_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version (
                 version INTEGER NOT NULL CHECK (version > 0)
             );
             INSERT INTO schema_version (version) VALUES (1);
             CREATE TABLE sessions (
                 id TEXT PRIMARY KEY,
                 profile TEXT NOT NULL,
                 model TEXT NOT NULL,
                 title TEXT,
                 started_at INTEGER NOT NULL,
                 ended_at INTEGER
             );
             CREATE TABLE messages (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                 role TEXT NOT NULL,
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE INDEX idx_sessions_started ON sessions(started_at DESC);
             PRAGMA user_version = 1;
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('preserve-v1', 'default', 'legacy-model', 11);",
        )
        .unwrap();
    drop(connection);

    let error = refusal(&bad_home);
    assert!(
        error.contains("messages table constraints are incompatible"),
        "{error}"
    );
    let connection = Connection::open(bad_home.state_path()).unwrap();
    let columns: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('sessions')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(columns, 6, "refused migration must not ALTER the table");
    let preserved: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE id = 'preserve-v1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(preserved, 1);

    fs::remove_dir_all(root).unwrap();
    fs::remove_dir_all(bad_root).unwrap();
}

#[test]
fn v2_schema_migrates_to_tool_rows_without_losing_history() {
    let (root, home) = test_home("v2-migration");
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version (
                 version INTEGER NOT NULL CHECK (version > 0)
             );
             INSERT INTO schema_version (version) VALUES (2);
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
                 role TEXT NOT NULL CHECK (role IN ('user', 'assistant')),
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE INDEX idx_sessions_started ON sessions(started_at DESC);
             PRAGMA user_version = 2;
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('v2-session', 'default', 'model', 11);
             INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('v2-session', 'user', 'old v2 data', 12);",
        )
        .unwrap();
    drop(connection);

    let store = SessionStore::open(&home).unwrap();
    let resumed = store.resume("v2-session").unwrap();
    assert_eq!(resumed.messages.len(), 1);
    assert_eq!(resumed.messages[0].content, "old v2 data");
    let calls = json!([{
        "id": "call_v2",
        "type": "function",
        "function": {"name": "port_probe_echo", "arguments": "{}"}
    }]);
    store
        .append_messages(
            "v2-session",
            &[
                MessageInput::assistant_tool_calls("", calls.clone(), 13),
                MessageInput::tool_result("call_v2", "port_probe_echo", "{\"echo\":\"\"}", 13),
            ],
        )
        .unwrap();
    let resumed = store.resume("v2-session").unwrap();
    assert_eq!(
        resumed
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["user", "assistant", "tool"]
    );
    assert_eq!(resumed.messages[1].tool_calls.as_ref(), Some(&calls));
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    let version: i64 = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!((version, user_version), (4, 4));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn tool_call_and_result_rows_round_trip_atomically() {
    let (root, home) = test_home("tool-rows");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("tool-session", "default", "model", None, 10)
        .unwrap();
    let calls = json!([{
        "id": "call_1",
        "type": "function",
        "function": {"name": "port_probe_echo", "arguments": "{\"message\":\"x\"}"}
    }]);
    let round = [
        MessageInput::assistant_tool_calls("", calls.clone(), 20),
        MessageInput::tool_result("call_1", "port_probe_echo", r#"{"echo":"x"}"#, 20),
    ];
    assert_eq!(store.append_messages("tool-session", &round).unwrap(), 2);

    let resumed = store.resume("tool-session").unwrap();
    assert_eq!(
        resumed
            .messages
            .iter()
            .map(|message| message.role.as_str())
            .collect::<Vec<_>>(),
        ["assistant", "tool"]
    );
    assert_eq!(resumed.messages[0].tool_calls.as_ref(), Some(&calls));
    assert_eq!(
        resumed.messages[1].tool_name.as_deref(),
        Some("port_probe_echo")
    );
    assert_eq!(resumed.messages[1].tool_call_id.as_deref(), Some("call_1"));

    // Negative control: a malformed second row rolls the whole round back, so
    // an assistant call can never be stored without its paired result.
    let invalid = [
        MessageInput::assistant_tool_calls("", calls.clone(), 21),
        MessageInput::tool_result("", "port_probe_echo", "missing id", 21),
    ];
    assert!(store.append_messages("tool-session", &invalid).is_err());
    assert_eq!(store.read_messages("tool-session").unwrap().len(), 2);

    // Negative control: malformed assistant tool_calls are refused before insert.
    let malformed = [MessageInput::assistant_tool_calls(
        "",
        json!({"not": "an array"}),
        22,
    )];
    assert!(store.append_messages("tool-session", &malformed).is_err());
    assert_eq!(store.read_messages("tool-session").unwrap().len(), 2);

    fs::remove_dir_all(root).unwrap();
}

fn raw_state(home: &ProfileHome, sql: &str) {
    let connection = Connection::open(home.state_path()).unwrap();
    connection.execute_batch(sql).unwrap();
}

fn refusal(home: &ProfileHome) -> String {
    match SessionStore::open(home) {
        Ok(_) => panic!("corrupt schema was accepted"),
        Err(error) => error.to_string(),
    }
}

#[test]
fn oracle_schema_refusals_preserve_rows() {
    let cases: &[(&str, &str, &str)] = &[
        (
            "version-zero",
            "DROP TABLE schema_version;
             CREATE TABLE schema_version (version INTEGER NOT NULL);
             INSERT INTO schema_version (version) VALUES (0)",
            "unsupported database version 0",
        ),
        (
            "duplicate-version",
            "INSERT INTO schema_version (version) VALUES (2)",
            "exactly one version row",
        ),
        (
            "text-version",
            "UPDATE schema_version SET version = 'two'",
            "schema_version value is not an integer",
        ),
        (
            "user-version-mismatch",
            "PRAGMA user_version = 1",
            "SQLite user_version does not match schema_version",
        ),
        (
            "missing-index",
            "DROP INDEX idx_messages_session",
            "required index is missing",
        ),
        (
            "extra-table",
            "CREATE TABLE stray (value INTEGER)",
            "unexpected table set",
        ),
        (
            "view",
            "CREATE VIEW probe AS SELECT 1",
            "unsupported SQLite object view probe",
        ),
        (
            "schema-version-shape",
            "ALTER TABLE schema_version ADD COLUMN extra TEXT",
            "incompatible layout",
        ),
        (
            "no-version-marker",
            "DROP TABLE schema_version",
            "no recognized schema version",
        ),
    ];

    for (label, sql, expected) in cases {
        let (root, home) = test_home(&format!("oracle-refusal-{label}"));
        let store = SessionStore::open(&home).unwrap();
        store
            .create_session_with_id("preserve-me", "default", "model", None, 10)
            .unwrap();
        drop(store);

        raw_state(&home, sql);
        let error = refusal(&home);
        assert!(error.contains(expected), "{label}: {error}");

        let connection = Connection::open(home.state_path()).unwrap();
        let preserved: i64 = connection
            .query_row(
                "SELECT COUNT(*) FROM sessions WHERE id = 'preserve-me'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 1, "{label}: refusal must not reset or drop data");
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn oracle_foreign_key_violation_is_refused_without_repair() {
    let (root, home) = test_home("oracle-fk-refusal");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("kept", "default", "model", None, 10)
        .unwrap();
    drop(store);
    raw_state(
        &home,
        "PRAGMA foreign_keys = OFF;
         INSERT INTO messages (session_id, role, content, created_at)
         VALUES ('missing-session', 'user', 'orphan', 11);",
    );

    let error = refusal(&home);
    assert!(error.contains("foreign key check failed"), "{error}");

    let connection = Connection::open(home.state_path()).unwrap();
    let sessions: i64 = connection
        .query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))
        .unwrap();
    let messages: i64 = connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!((sessions, messages), (1, 1));

    fs::remove_dir_all(root).unwrap();
}
