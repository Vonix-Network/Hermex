use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{MessageInput, SessionStore};
use rusqlite::Connection;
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
