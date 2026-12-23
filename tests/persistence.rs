use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::authority::{settle_auto_refusal, AutoRefusal};
use hermes_agent_rs::persistence::{ExportFormat, MessageInput, RetentionPolicy, SessionStore};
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
    drop(reopened);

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
    drop(store);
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
    drop(connection);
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
    drop(connection);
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
    drop(store);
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
    drop(final_store);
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
    drop(store);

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
    drop(store);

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
    drop(store);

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
    drop(store);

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
    drop(store);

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
    assert_eq!((version, user_version), (7, 7));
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
    drop(connection);
    drop(reopened);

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
    assert_eq!((version, user_version), (7, 7));
    drop(connection);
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
    drop(store);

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
        drop(connection);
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
    drop(connection);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn title_mutation_persists_and_respects_the_shared_title_rules() {
    let (root, home) = test_home("title-mutation");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("title-a", "default", "model", Some("Alpha"), 10)
        .unwrap();
    assert!(
        !store.set_title("missing", Some("Alpha")).unwrap(),
        "a missing session reports no change instead of inventing a row"
    );

    // Sanitization runs before the write: zero-width space collapses to one space.
    assert!(store
        .set_title("title-a", Some(" Beta\u{200b} chat "))
        .unwrap());
    assert_eq!(
        store.get("title-a").unwrap().unwrap().title.as_deref(),
        Some("Beta chat")
    );
    assert!(store.set_title("title-a", Some("  Beta   chat  ")).unwrap());

    // An ended empty holder yields its title; a live holder refuses and leaves both rows alone.
    store
        .create_session_with_id("title-b", "default", "model", Some("Gamma"), 11)
        .unwrap();
    store.end_session_at("title-b", "user_exit", 12).unwrap();
    assert!(store.set_title("title-a", Some("Gamma")).unwrap());
    assert_eq!(store.get("title-b").unwrap().unwrap().title, None);

    store
        .create_session_with_id("title-c", "default", "model", Some("Kept"), 13)
        .unwrap();
    let error = store.set_title("title-a", Some("Kept")).unwrap_err();
    assert!(error
        .to_string()
        .contains("Title 'Kept' is already in use by session title-c"));
    assert_eq!(
        store.get("title-a").unwrap().unwrap().title.as_deref(),
        Some("Gamma")
    );

    // Over the oracle limit nothing is written; whitespace clears an existing title.
    let too_long = "x".repeat(101);
    assert!(store.set_title("title-a", Some(&too_long)).is_err());
    assert_eq!(
        store.get("title-a").unwrap().unwrap().title.as_deref(),
        Some("Gamma")
    );
    assert!(store.set_title("title-a", Some("   ")).unwrap());
    assert_eq!(store.get("title-a").unwrap().unwrap().title, None);

    drop(store);
    let reopened = SessionStore::open(&home).unwrap();
    assert!(reopened.set_title("title-a", Some("Delta")).unwrap());
    drop(reopened);
    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(
        reopened.get("title-a").unwrap().unwrap().title.as_deref(),
        Some("Delta"),
        "a mutated title survives reopen"
    );
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn v3_schema_migrates_to_fts5_and_backfills_history() {
    let (root, home) = test_home("v3-fts-migration");
    let connection = Connection::open(home.state_path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE schema_version (
                 version INTEGER NOT NULL CHECK (version > 0)
             );
             INSERT INTO schema_version (version) VALUES (3);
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
                 role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
                 content TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 tool_name TEXT,
                 tool_call_id TEXT,
                 tool_calls TEXT
             );
             CREATE INDEX idx_messages_session ON messages(session_id, id);
             CREATE INDEX idx_sessions_started ON sessions(started_at DESC);
             PRAGMA user_version = 3;
             INSERT INTO sessions (id, profile, model, started_at)
                 VALUES ('v3-session', 'default', 'model', 11);
             INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('v3-session', 'user', 'legacy full text needle', 12);",
        )
        .unwrap();
    drop(connection);

    let store = SessionStore::open(&home).unwrap();
    assert_eq!(store.read_messages("v3-session").unwrap().len(), 1);
    let hits = store.search_messages("needle", 10, None).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].message_id, 1);
    assert_eq!(hits[0].session_id, "v3-session");
    assert!(
        hits[0].snippet.contains(">>>needle<<<"),
        "{}",
        hits[0].snippet
    );
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    let version: i64 = connection
        .query_row("SELECT version FROM schema_version", [], |row| row.get(0))
        .unwrap();
    let user_version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!((version, user_version), (7, 7));
    let fts_sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'message_fts'",
            [],
            |row| row.get(0),
        )
        .expect("the v4 search index is a named table");
    assert!(
        fts_sql.to_ascii_lowercase().contains("using fts5"),
        "the index must be FTS5: {fts_sql}"
    );
    let indexed: i64 = connection
        .query_row("SELECT COUNT(*) FROM message_fts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(indexed, 1);
    drop(connection);

    // Reopening validates the index count and must not duplicate the backfilled row.
    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(
        reopened.search_messages("needle", 10, None).unwrap().len(),
        1
    );
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn search_scopes_profile_and_session_and_guards_blank_queries() {
    let (root, home) = test_home("search");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("search-a", "default", "model-a", Some("Rust"), 100)
        .unwrap();
    store
        .append_message_at("search-a", "user", "The quick brown fox jumps", 110)
        .unwrap();
    store
        .append_message_at("search-a", "assistant", "Rust and SQLite full text", 120)
        .unwrap();
    store
        .append_message_at("search-a", "user", "Café meeting notes", 125)
        .unwrap();
    store
        .append_message_at("search-a", "user", "chat-send is wired", 126)
        .unwrap();
    store
        .create_session_with_id("search-b", "default", "model-b", None, 130)
        .unwrap();
    store
        .append_message_at("search-b", "user", "A quick note about rust", 140)
        .unwrap();
    store
        .create_session_with_id("search-other", "other-profile", "model-c", None, 150)
        .unwrap();
    store
        .append_message_at("search-other", "user", "hidden rust needle", 160)
        .unwrap();

    let hits = store.search_messages("rust", 10, None).unwrap();
    assert_eq!(
        hits.len(),
        2,
        "one hit per matching message in this profile"
    );
    assert!(hits.iter().all(|hit| hit.session_id != "search-other"));
    assert!(hits.iter().all(|hit| hit.session_profile == "default"));
    assert!(hits
        .windows(2)
        .all(|window| window[0].rank <= window[1].rank));
    assert!(hits.iter().all(|hit| hit.snippet.contains(">>>")));

    let scoped = store.search_messages("rust", 10, Some("search-a")).unwrap();
    assert_eq!(scoped.len(), 1);
    assert_eq!(scoped[0].session_id, "search-a");
    assert_eq!(store.search_messages("rust", 1, None).unwrap().len(), 1);

    // Case folding and diacritics: `cafe` matches `Café`; the snippet keeps stored text.
    let cafe = store.search_messages("cafe", 10, None).unwrap();
    assert_eq!(cafe.len(), 1);
    assert!(cafe[0].snippet.contains("Café"), "{}", cafe[0].snippet);
    // A hyphenated term is a phrase, not an FTS5 NOT expression.
    assert_eq!(
        store.search_messages("chat-send", 10, None).unwrap().len(),
        1
    );
    assert_eq!(
        store
            .search_messages("\"quick brown\"", 10, None)
            .unwrap()
            .len(),
        1
    );

    // Blank, stars-only and syntactically rejected text match nothing without failing.
    for query in ["", "   ", "***", "a OR NOT b"] {
        assert!(
            store.search_messages(query, 10, None).unwrap().is_empty(),
            "query {query:?} must have no hits"
        );
    }
    assert!(store.search_messages("rust", 0, None).unwrap().is_empty());

    // Tool names and tool-call JSON are indexed alongside content.
    let calls = json!([{
        "id": "call_search",
        "type": "function",
        "function": {"name": "probe_tool", "arguments": "{\"needle\":\"value\"}"}
    }]);
    store
        .append_messages(
            "search-a",
            &[
                MessageInput::assistant_tool_calls("", calls, 170),
                MessageInput::tool_result(
                    "call_search",
                    "probe_tool",
                    r#"{"needle":"value"}"#,
                    170,
                ),
            ],
        )
        .unwrap();
    let tool_hits = store
        .search_messages("needle", 10, Some("search-a"))
        .unwrap();
    assert_eq!(tool_hits.len(), 2);

    // Ending a session leaves its rows searchable: the index is only touched by append/prune.
    store
        .end_session_at("search-b", "agent_close", 200)
        .unwrap();
    assert_eq!(store.search_messages("rust", 10, None).unwrap().len(), 2);
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn retention_prunes_only_ended_sessions_outside_age_keep_and_active_rules() {
    let (root, home) = test_home("retention-age");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("active", "default", "model", None, 10)
        .unwrap();
    store
        .append_message_at("active", "user", "live beta payload", 10)
        .unwrap();
    store
        .create_session_with_id("old-ended", "default", "model", None, 20)
        .unwrap();
    store
        .append_message_at("old-ended", "user", "expired alpha payload", 20)
        .unwrap();
    store
        .end_session_at("old-ended", "agent_close", 30)
        .unwrap();
    store
        .create_session_with_id("ended-mid", "default", "model", None, 40)
        .unwrap();
    store
        .append_message_at("ended-mid", "user", "middle gamma payload", 40)
        .unwrap();
    store
        .end_session_at("ended-mid", "agent_close", 45)
        .unwrap();
    store
        .create_session_with_id("newest", "default", "model", None, 60)
        .unwrap();
    store
        .append_message_at("newest", "user", "newest delta payload", 60)
        .unwrap();
    store.end_session_at("newest", "agent_close", 65).unwrap();
    store
        .create_session_with_id("active-newest", "default", "model", None, 70)
        .unwrap();

    let report = store
        .prune_at(
            RetentionPolicy {
                max_age_seconds: Some(50),
                max_total_bytes: None,
                keep_newest: 2,
                vacuum: false,
            },
            100,
        )
        .unwrap();
    assert_eq!(report.removed_ids, vec!["old-ended", "ended-mid"]);
    assert_eq!(report.removed_messages, 2);
    assert!(report.reclaimed_bytes > 0);
    assert!(!report.vacuumed);
    assert!(store.get("old-ended").unwrap().is_none());
    assert!(store.get("ended-mid").unwrap().is_none());
    assert!(
        store.get("active").unwrap().is_some(),
        "active is never pruned"
    );
    assert!(store.get("newest").unwrap().is_some(), "newest N survive");
    assert!(store.get("active-newest").unwrap().is_some());
    assert!(store.search_messages("alpha", 10, None).unwrap().is_empty());
    assert_eq!(store.search_messages("beta", 10, None).unwrap().len(), 1);

    // Negative controls: a negative cap is refused, and an empty policy removes nothing.
    assert!(store
        .prune_at(
            RetentionPolicy {
                max_age_seconds: Some(-1),
                ..RetentionPolicy::default()
            },
            100,
        )
        .is_err());
    let empty = store.prune_at(RetentionPolicy::default(), 100).unwrap();
    assert!(empty.removed_ids.is_empty());
    assert_eq!(empty.removed_messages, 0);
    assert_eq!(empty.reclaimed_bytes, 0);
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn retention_size_cap_and_vacuum_are_reportable_and_opt_in() {
    let (root, home) = test_home("retention-size");
    let store = SessionStore::open(&home).unwrap();
    let payload = "s".repeat(100);
    for (id, started_at) in [("size-old", 10), ("size-mid", 20), ("size-new", 30)] {
        store
            .create_session_with_id(id, "default", "model", None, started_at)
            .unwrap();
        store
            .append_message_at(id, "user", &payload, started_at)
            .unwrap();
        store
            .end_session_at(id, "agent_close", started_at + 1)
            .unwrap();
    }
    store
        .create_session_with_id("size-active", "default", "model", None, 40)
        .unwrap();
    store
        .append_message_at("size-active", "user", &payload, 40)
        .unwrap();

    // Total logical transcript bytes are 400; keep the newest session (the active one), then
    // remove the oldest ended rows until 250 bytes remain.
    let report = store
        .prune_at(
            RetentionPolicy {
                max_age_seconds: None,
                max_total_bytes: Some(250),
                keep_newest: 1,
                vacuum: true,
            },
            100,
        )
        .unwrap();
    assert_eq!(report.removed_ids, vec!["size-old", "size-mid"]);
    assert_eq!(report.removed_messages, 2);
    assert_eq!(report.reclaimed_bytes, 200);
    assert!(report.vacuumed);
    assert!(store.get("size-new").unwrap().is_some());
    assert!(store.get("size-active").unwrap().is_some());
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn export_is_deterministic_and_matches_golden_files() {
    let (root, home) = test_home("export");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id(
            "export-session",
            "default",
            "model-a",
            Some("Quarterly report"),
            1_700_000_000,
        )
        .unwrap();
    store
        .append_message_at("export-session", "user", "hello **world**", 1_700_000_040)
        .unwrap();
    let calls = json!([{
        "id": "call_1",
        "type": "function",
        "function": {"name": "echo", "arguments": "{\"message\":\"x\"}"}
    }]);
    store
        .append_messages(
            "export-session",
            &[
                MessageInput::assistant_tool_calls("done", calls, 1_700_000_100),
                MessageInput::tool_result("call_1", "echo", r#"{"echo":"x"}"#, 1_700_000_160),
            ],
        )
        .unwrap();
    store
        .end_session_at("export-session", "agent_close", 1_700_000_400)
        .unwrap();

    let markdown = store
        .export_session("export-session", ExportFormat::Markdown)
        .unwrap();
    assert_eq!(
        markdown,
        include_str!("golden/persistence/session-export.md").replace("\r\n", "\n")
    );
    assert_eq!(
        markdown,
        store
            .export_session("export-session", ExportFormat::Markdown)
            .unwrap(),
        "repeated exports are byte-identical"
    );

    let html = store
        .export_session("export-session", ExportFormat::Html)
        .unwrap();
    assert_eq!(
        html,
        include_str!("golden/persistence/session-export.html").replace("\r\n", "\n")
    );
    assert_eq!(
        html,
        store
            .export_session("export-session", ExportFormat::Html)
            .unwrap(),
        "repeated exports are byte-identical"
    );
    assert!(html.contains("2023-11-14T22:13:20Z"));
    assert!(html.contains("hello **world**"));

    let error = store
        .export_session("missing", ExportFormat::Markdown)
        .unwrap_err();
    assert!(error.to_string().contains("session not found: missing"));
    drop(store);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn archive_delete_and_empty_sweep_are_durable() {
    let (root, home) = test_home("archive-delete-sweep");
    let store = SessionStore::open(&home).unwrap();
    for id in ["kept", "empty-plain", "empty-active", "empty-archived"] {
        store
            .create_session_with_id(id, "default", "model", None, 10)
            .unwrap();
    }
    store
        .append_message_at("kept", "user", "searchable archive payload", 11)
        .unwrap();
    for id in ["empty-plain", "empty-archived"] {
        store.end_session_at(id, "agent_close", 12).unwrap();
    }
    assert!(!store.set_archived("missing", true).unwrap());
    assert!(store.archive_session("kept", true).unwrap());
    assert!(store.archive_session("empty-archived", true).unwrap());
    let summaries = store.list(10).unwrap();
    let kept = summaries.iter().find(|row| row.id == "kept").unwrap();
    assert!(kept.archived);
    let active = summaries
        .iter()
        .find(|row| row.id == "empty-active")
        .unwrap();
    assert!(!active.archived);

    // An archived or still-open empty session is never swept; an ended unarchived one is.
    assert!(!store.delete_if_empty("empty-archived").unwrap());
    assert!(!store.delete_if_empty("empty-active").unwrap());
    assert!(store.delete_if_empty("empty-plain").unwrap());
    store
        .create_session_with_id("empty-two", "default", "model", None, 20)
        .unwrap();
    store
        .end_session_at("empty-two", "agent_close", 21)
        .unwrap();
    assert_eq!(store.delete_empty().unwrap(), vec!["empty-two".to_owned()]);
    assert!(store.get("empty-archived").unwrap().is_some());

    // Named delete is idempotent per id, reports missing ids and removes FTS rows.
    let outcome = store
        .delete_sessions(&["kept".to_owned(), "kept".to_owned(), "missing".to_owned()])
        .unwrap();
    assert_eq!(outcome.deleted, 1);
    assert_eq!(outcome.removed_ids, vec!["kept".to_owned()]);
    assert_eq!(outcome.skipped_ids, vec!["missing".to_owned()]);
    assert!(store.get("kept").unwrap().is_none());
    assert!(store
        .search_messages("searchable", 10, None)
        .unwrap()
        .is_empty());
    assert!(!store.delete_session("kept").unwrap());
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn storage_space_probes_and_reserve_round_trip() {
    use hermes_agent_rs::persistence::storage_space;
    let (root, home) = test_home("storage-space");
    let state_path = home.state_path();
    assert!(!storage_space::no_space_at(&home.root));
    assert_eq!(
        storage_space::reserve_path_for_state(&state_path),
        home.root.join(storage_space::DISK_RESERVE_NAME)
    );
    storage_space::ensure_reserve_at(&state_path, 0).unwrap();
    assert!(!storage_space::reserve_path_for_state(&state_path).exists());
    storage_space::ensure_reserve_at(&state_path, 1).unwrap();
    let reserve = storage_space::reserve_path_for_state(&state_path);
    if reserve.exists() {
        assert_eq!(fs::metadata(&reserve).unwrap().len(), 1 << 20);
        assert!(storage_space::release_reserve_at(&state_path));
        assert!(!storage_space::release_reserve_at(&state_path));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hidden_sessions_are_filtered_by_default_and_survive_reopen() {
    let (root, home) = test_home("hidden-listing");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("visible", "default", "model", None, 10)
        .unwrap();
    store
        .append_message_at("visible", "user", "visible payload", 10)
        .unwrap();
    store
        .create_session_with_id("hidden", "default", "model", None, 20)
        .unwrap();
    store
        .append_message_at("hidden", "user", "hidden payload", 20)
        .unwrap();
    store
        .create_session_with_id("hidden-empty", "default", "model", None, 30)
        .unwrap();
    store
        .end_session_at("hidden-empty", "agent_close", 31)
        .unwrap();

    assert!(!store.set_hidden("missing", true).unwrap());
    let (before_revision, _) = store.session_projection_revision().unwrap().unwrap();
    assert!(store.set_hidden("hidden", true).unwrap());
    assert!(store.set_hidden("hidden-empty", true).unwrap());
    let (revision, _) = store.session_projection_revision().unwrap().unwrap();
    assert_eq!(revision, before_revision + 2);
    assert_eq!(
        store
            .journaled_session_ids(before_revision, revision)
            .unwrap(),
        Some(vec!["hidden".to_owned(), "hidden-empty".to_owned()])
    );
    assert!(store.set_hidden("hidden", true).unwrap());
    assert_eq!(
        store.session_projection_revision().unwrap().unwrap().0,
        revision,
        "a no-op hidden write must not bump the list revision"
    );

    let hidden = store.get("hidden").unwrap().unwrap();
    assert!(hidden.hidden);
    assert!(store.resume("hidden").unwrap().session.hidden);
    assert_eq!(store.resume("hidden").unwrap().messages.len(), 1);
    assert!(!store.get("visible").unwrap().unwrap().hidden);

    let visible_ids = |rows: Vec<hermes_agent_rs::persistence::SessionSummary>| {
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };
    assert_eq!(visible_ids(store.list(10).unwrap()), ["visible"]);
    assert_eq!(visible_ids(store.list_page(10, 0).unwrap()), ["visible"]);
    assert_eq!(
        visible_ids(store.list_filtered(10, 0, false).unwrap()),
        ["visible"]
    );
    assert_eq!(
        visible_ids(store.list_filtered(10, 0, true).unwrap()),
        ["hidden-empty", "hidden", "visible"]
    );
    assert_eq!(
        visible_ids(store.list_filtered(1, 1, true).unwrap()),
        ["hidden"]
    );
    assert!(store.list_filtered(1, 1, false).unwrap().is_empty());
    assert!(
        store
            .list_filtered(10, 0, true)
            .unwrap()
            .iter()
            .find(|row| row.id == "hidden")
            .unwrap()
            .hidden
    );

    // Hidden empty sessions are exempt from the empty-session sweeps, like the oracle.
    assert!(!store.delete_if_empty("hidden-empty").unwrap());
    assert!(store.delete_empty().unwrap().is_empty());
    assert!(store.get("hidden-empty").unwrap().is_some());

    // Visibility is durable across reopen and can be cleared again.
    assert!(store.set_hidden("hidden", false).unwrap());
    assert!(store.list(10).unwrap().iter().any(|row| row.id == "hidden"));
    drop(store);
    let reopened = SessionStore::open(&home).unwrap();
    assert!(!reopened.get("hidden").unwrap().unwrap().hidden);
    assert!(reopened.get("hidden-empty").unwrap().unwrap().hidden);
    assert_eq!(
        visible_ids(reopened.list(10).unwrap()),
        ["hidden", "visible"]
    );
    assert!(reopened.set_hidden("hidden", true).unwrap());
    drop(reopened);
    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(visible_ids(reopened.list(10).unwrap()), ["visible"]);
    assert_eq!(
        visible_ids(reopened.list_filtered(10, 0, true).unwrap()),
        ["hidden-empty", "hidden", "visible"]
    );
    assert!(reopened.delete_session("hidden").unwrap());
    drop(reopened);

    let connection = Connection::open(home.state_path()).unwrap();
    let hidden_keys: i64 = connection
        .query_row(
            "SELECT COUNT(*) FROM state_meta WHERE key = 'session_hidden:hidden'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(hidden_keys, 0, "deleting a session clears its hidden state");
    drop(connection);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hidden_sessions_are_exempt_from_title_conflicts() {
    let (root, home) = test_home("hidden-title");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("hidden-title", "default", "model", Some("Shared"), 10)
        .unwrap();
    assert!(store.set_hidden("hidden-title", true).unwrap());
    store
        .create_session_with_id("visible-title", "default", "model", Some("Shared"), 20)
        .unwrap();
    assert_eq!(
        store.get("hidden-title").unwrap().unwrap().title.as_deref(),
        Some("Shared"),
        "the hidden holder keeps its title even when the visible session claims it"
    );
    let error = store
        .create_session_with_id("third", "default", "model", Some("Shared"), 30)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Title 'Shared' is already in use by session visible-title"),
        "{error}"
    );
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn session_counts_share_hidden_visibility_and_archived_recovery() {
    let (root, home) = test_home("hidden-counts");
    let store = SessionStore::open(&home).unwrap();
    for (id, started_at) in [
        ("visible", 10),
        ("hidden", 20),
        ("archived-visible", 30),
        ("archived-hidden", 40),
    ] {
        store
            .create_session_with_id(id, "default", "model", None, started_at)
            .unwrap();
        store
            .append_message_at(id, "user", &format!("{id} payload"), started_at)
            .unwrap();
    }
    store.archive_session("archived-visible", true).unwrap();
    store.archive_session("archived-hidden", true).unwrap();
    store.set_hidden("hidden", true).unwrap();
    store.set_hidden("archived-hidden", true).unwrap();

    let ids = |rows: Vec<hermes_agent_rs::persistence::SessionSummary>| {
        rows.into_iter().map(|row| row.id).collect::<Vec<_>>()
    };

    // Oracle v1.0.7: SessionCountQuery includes hidden rows by default
    // (storage/usage totals stay inclusive), while paired listings opt out.
    assert_eq!(store.count_sessions().unwrap(), 4);
    assert_eq!(store.count_sessions_filtered(true, false).unwrap(), 4);
    assert_eq!(store.count_sessions_filtered(false, false).unwrap(), 2);
    assert_eq!(
        ids(store.list_filtered(10, 0, false).unwrap()),
        ["archived-visible", "visible"]
    );
    assert_eq!(
        ids(store.list_filtered(10, 0, true).unwrap()),
        ["archived-hidden", "archived-visible", "hidden", "visible"]
    );
    assert_eq!(
        store.list_filtered(10, 0, false).unwrap().len() as i64,
        store.count_sessions_filtered(false, false).unwrap()
    );

    // Archived-only is the recovery view for hidden Bot Mode sessions: it keeps hidden rows
    // reachable even when the caller's normal listing excludes them.
    assert_eq!(store.count_sessions_filtered(false, true).unwrap(), 2);
    assert_eq!(store.count_sessions_filtered(true, true).unwrap(), 2);
    assert_eq!(
        ids(store.list_archived_only(10, 0).unwrap()),
        ["archived-hidden", "archived-visible"]
    );
    assert_eq!(
        ids(store.list_archived_only(1, 1).unwrap()),
        ["archived-visible"]
    );
    assert_eq!(
        store.list_archived_only(10, 0).unwrap().len() as i64,
        store.count_sessions_filtered(false, true).unwrap()
    );

    // Visibility changes update the counts; the default total remains inclusive.
    store.set_hidden("visible", true).unwrap();
    assert_eq!(store.count_sessions().unwrap(), 4);
    assert_eq!(store.count_sessions_filtered(false, false).unwrap(), 1);
    drop(store);

    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(reopened.count_sessions().unwrap(), 4);
    assert_eq!(reopened.count_sessions_filtered(false, false).unwrap(), 1);
    assert_eq!(reopened.count_sessions_filtered(false, true).unwrap(), 2);
    assert!(reopened.delete_session("archived-hidden").unwrap());
    assert_eq!(reopened.count_sessions().unwrap(), 3);
    assert_eq!(reopened.count_sessions_filtered(false, true).unwrap(), 1);
    assert_eq!(
        ids(reopened.list_archived_only(10, 0).unwrap()),
        ["archived-visible"]
    );
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn settle_auto_refusal_matches_v106_claim_and_refund_guards() {
    // Oracle: persistence/sqlite/authority/subagents.py::settle_auto_refusal (v1.0.6).
    let owner = 4242;
    let claimed = json!({
        "state": "claimed",
        "owner_pid": owner,
        "updated_at": 10.0,
        "document": {
            "auto_attempts": 1,
            "auto_last_at": 11.0,
            "auto_claim": "parent-1",
            "auto_note": "previous",
            "cwd": "/w"
        }
    });
    let snapshot = claimed.clone();

    let cancelled = settle_auto_refusal(
        Some(&claimed),
        11.0,
        AutoRefusal::Cancelled,
        0,
        "cancelled",
        owner,
    )
    .expect("an unstarted automatic claim settles");
    assert_eq!(cancelled["state"], "resumable");
    assert_eq!(cancelled["updated_at"], 10.0);
    assert_eq!(cancelled["document"]["auto_attempts"], 0);
    assert_eq!(
        cancelled["document"]["auto_note"], "previous",
        "cancelled refunds only the attempt count"
    );
    assert_eq!(cancelled["document"]["cwd"], "/w");
    assert!(cancelled["document"].get("auto_claim").is_none());
    assert_eq!(claimed, snapshot, "settling never mutates the caller's row");

    let transient = settle_auto_refusal(
        Some(&claimed),
        11.0,
        AutoRefusal::Transient,
        0,
        "busy",
        owner,
    )
    .expect("a transient refusal settles an unstarted claim");
    assert_eq!(transient["state"], "resumable");
    assert_eq!(transient["document"]["auto_attempts"], 0);
    assert_eq!(transient["document"]["auto_note"], "busy");
    assert!(transient["document"].get("auto_claim").is_none());
    assert!(transient["document"].get("auto_off").is_none());

    let permanent = settle_auto_refusal(
        Some(&claimed),
        11.0,
        AutoRefusal::Permanent,
        0,
        "off",
        owner,
    )
    .expect("a permanent refusal settles an unstarted claim");
    assert_eq!(permanent["state"], "resumable");
    assert_eq!(
        permanent["document"]["auto_attempts"], 1,
        "permanent refusal keeps the spent attempt"
    );
    assert_eq!(permanent["document"]["auto_off"], "off");
    assert_eq!(permanent["document"]["auto_note"], "off");
    assert!(permanent["document"].get("auto_claim").is_none());

    assert_eq!(
        settle_auto_refusal(Some(&claimed), 12.0, AutoRefusal::Cancelled, 0, "n", owner),
        None,
        "a stale claim stamp may not settle"
    );
    assert_eq!(
        settle_auto_refusal(
            Some(&claimed),
            11.0,
            AutoRefusal::Cancelled,
            0,
            "n",
            owner + 1
        ),
        None,
        "another owner's claim may not settle"
    );
    assert_eq!(
        settle_auto_refusal(Some(&claimed), 11.0, AutoRefusal::Cancelled, 1, "n", owner),
        None,
        "the attempt count must match the spent claim"
    );
    assert_eq!(
        settle_auto_refusal(None, 11.0, AutoRefusal::Cancelled, 0, "n", owner),
        None
    );

    for state in ["stopped", "superseded"] {
        let dismissed = json!({
            "state": state,
            "owner_pid": owner,
            "updated_at": 10.0,
            "document": {
                "auto_attempts": 1,
                "auto_last_at": 11.0,
                "auto_note": "dismissed"
            }
        });
        let settled = settle_auto_refusal(
            Some(&dismissed),
            11.0,
            AutoRefusal::Transient,
            0,
            "pool full",
            owner,
        )
        .expect("a transient refusal after dismissal refunds the attempt");
        assert_eq!(settled["state"], state);
        assert_eq!(settled["updated_at"], 10.0);
        assert_eq!(settled["document"]["auto_attempts"], 0);
        assert_eq!(
            settled["document"]["auto_note"], "dismissed",
            "the refund must not rewrite the dismissal note"
        );
        assert!(settled["document"].get("auto_off").is_none());
        assert_eq!(
            settle_auto_refusal(
                Some(&settled),
                11.0,
                AutoRefusal::Transient,
                0,
                "pool full",
                owner
            ),
            None,
            "a refunded attempt cannot be refunded twice"
        );
        assert_eq!(
            settle_auto_refusal(
                Some(&dismissed),
                11.0,
                AutoRefusal::Permanent,
                0,
                "off",
                owner
            ),
            None,
            "a permanent refusal does not rewrite a dismissed row"
        );
        let cancelled_refund = settle_auto_refusal(
            Some(&dismissed),
            11.0,
            AutoRefusal::Cancelled,
            0,
            "cancelled",
            owner,
        )
        .expect("a cancelled refusal after dismissal refunds the attempt");
        assert_eq!(cancelled_refund["document"]["auto_attempts"], 0);
        assert_eq!(cancelled_refund["document"]["auto_note"], "dismissed");
    }

    let manual = json!({
        "state": "claimed",
        "owner_pid": owner,
        "updated_at": 10.0,
        "document": {"auto_attempts": 1, "auto_last_at": 11.0}
    });
    assert_eq!(
        settle_auto_refusal(Some(&manual), 11.0, AutoRefusal::Cancelled, 0, "n", owner),
        None,
        "a stale refusal leaves a newer manual claim intact"
    );
    let resumable = json!({
        "state": "resumable",
        "owner_pid": owner,
        "updated_at": 10.0,
        "document": {"auto_attempts": 1, "auto_last_at": 11.0}
    });
    assert_eq!(
        settle_auto_refusal(
            Some(&resumable),
            11.0,
            AutoRefusal::Transient,
            0,
            "n",
            owner
        ),
        None
    );
}
