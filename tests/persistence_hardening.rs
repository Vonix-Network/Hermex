use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::{
    ExportFormat, ImportResult, MessageInput, SessionMessage, SessionStore, StorageLimits,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn test_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-persistence-hardening-{label}-{}-{}",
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

fn backup_path(home: &ProfileHome, stamp: i64) -> PathBuf {
    let mut name = home.state_path().as_os_str().to_os_string();
    name.push(format!(".bak-{stamp}"));
    PathBuf::from(name)
}

fn truncate_state(home: &ProfileHome, length: u64) {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(home.state_path())
        .unwrap();
    file.set_len(length).unwrap();
}

fn corrupt_files(home: &ProfileHome) -> Vec<PathBuf> {
    let parent = home.state_path().parent().unwrap().to_path_buf();
    let prefix = format!(
        "{}.corrupt-",
        home.state_path().file_name().unwrap().to_string_lossy()
    );
    fs::read_dir(parent)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().starts_with(&prefix))
                .unwrap_or(false)
        })
        .collect()
}

fn vestigial_wal(home: &ProfileHome) -> bool {
    let mut name = home.state_path().as_os_str().to_os_string();
    name.push("-wal");
    match fs::metadata(PathBuf::from(name)) {
        Ok(metadata) => metadata.len() > 0,
        Err(_) => false,
    }
}

fn transcript(
    store: &SessionStore,
    session_id: &str,
) -> Vec<(
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<Value>,
)> {
    store
        .resume(session_id)
        .unwrap()
        .messages
        .into_iter()
        .map(message_tuple)
        .collect()
}

fn message_tuple(
    message: SessionMessage,
) -> (
    String,
    String,
    i64,
    Option<String>,
    Option<String>,
    Option<Value>,
) {
    (
        message.role,
        message.content,
        message.created_at,
        message.tool_name,
        message.tool_call_id,
        message.tool_calls,
    )
}

fn seed_session(store: &SessionStore) {
    store
        .create_session_with_id("round-trip", "default", "model-a", Some("Round trip"), 100)
        .unwrap();
    store
        .append_message_at("round-trip", "user", "hello\nworld", 101)
        .unwrap();
    let calls = json!([{
        "id": "call-1",
        "type": "function",
        "function": {"name": "search", "arguments": "{\"q\":\"rust\"}"}
    }]);
    store
        .append_messages(
            "round-trip",
            &[
                MessageInput::assistant_tool_calls("", calls, 102),
                MessageInput::tool_result("call-1", "search", "search result", 103),
                MessageInput::new("assistant", "done", 104),
            ],
        )
        .unwrap();
}

#[test]
fn recovery_quarantines_truncated_database_and_restores_newest_valid_backup() {
    let (root, home) = test_home("recover");
    let store = SessionStore::open(&home).unwrap();
    seed_session(&store);
    drop(store);

    fs::copy(home.state_path(), backup_path(&home, 100)).unwrap();
    fs::write(backup_path(&home, 300), b"not a sqlite database").unwrap();
    truncate_state(&home, 100);

    let (store, report) = SessionStore::open_recovering(&home).unwrap();
    assert_eq!(
        report.restored_from.as_deref(),
        Some(backup_path(&home, 100).as_path())
    );
    let quarantined = report
        .quarantined
        .expect("corrupt database was not quarantined");
    assert_eq!(fs::metadata(&quarantined).unwrap().len(), 100);
    assert!(report.rows_lost.map(|lost| lost == 0).unwrap_or(true));
    assert_eq!(store.resume("round-trip").unwrap().messages.len(), 4);
    assert!(corrupt_files(&home).contains(&quarantined));
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovery_without_a_backup_refuses_and_preserves_the_damaged_file() {
    let (root, home) = test_home("recover-no-backup");
    let store = SessionStore::open(&home).unwrap();
    seed_session(&store);
    drop(store);
    truncate_state(&home, 100);

    let error = SessionStore::open_recovering(&home)
        .err()
        .expect("corrupt database without a backup was accepted");
    let text = error.to_string();
    assert!(text.contains("corrupt"), "{text}");
    assert!(text.contains("no valid backup"), "{text}");
    assert_eq!(fs::metadata(home.state_path()).unwrap().len(), 100);
    assert!(corrupt_files(&home).is_empty());
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovery_leaves_a_healthy_store_untouched() {
    let (root, home) = test_home("recover-healthy");
    let store = SessionStore::open(&home).unwrap();
    seed_session(&store);
    drop(store);

    let (store, report) = SessionStore::open_recovering(&home).unwrap();
    assert!(report.quarantined.is_none());
    assert!(report.restored_from.is_none());
    assert_eq!(report.rows_lost, None);
    assert_eq!(store.resume("round-trip").unwrap().messages.len(), 4);
    assert!(corrupt_files(&home).is_empty());
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn recovery_does_not_quarantine_a_schema_refusal() {
    let (root, home) = test_home("recover-schema");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("preserve-me", "default", "model", None, 10)
        .unwrap();
    drop(store);
    let connection = Connection::open(home.state_path()).unwrap();
    connection.execute("DROP TABLE messages", []).unwrap();
    drop(connection);

    let error = SessionStore::open_recovering(&home)
        .err()
        .expect("schema refusal was treated as recoverable corruption");
    assert!(error.to_string().contains("schema"), "{error}");
    assert!(corrupt_files(&home).is_empty());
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
fn json_round_trip_preserves_transcript_and_writes_provenance() {
    let (source_root, source_home) = test_home("json-source");
    let source = SessionStore::open(&source_home).unwrap();
    seed_session(&source);
    let exported = source.export_session_json("round-trip").unwrap();
    let original = transcript(&source, "round-trip");
    drop(source);

    let (target_root, target_home) = test_home("json-target");
    let target = SessionStore::open(&target_home).unwrap();
    let result: ImportResult = target.import_session_json(&exported).unwrap();
    assert!(result.imported);
    assert_eq!(result.messages, 4);
    assert_eq!(transcript(&target, "round-trip"), original);
    let provenance = target.import_provenance("round-trip").unwrap().unwrap();
    assert_eq!(provenance.source, "json");
    assert_eq!(provenance.exporter, "hermes-agent-rs");
    assert_eq!(provenance.original_id, "round-trip");

    let replay = target.import_session_json(&exported).unwrap();
    assert!(!replay.imported);
    assert_eq!(replay.messages, 4);
    assert_eq!(target.storage_report().unwrap().sessions, 1);
    drop(target);

    fs::remove_dir_all(source_root).unwrap();
    fs::remove_dir_all(target_root).unwrap();
}

#[test]
fn markdown_round_trip_preserves_transcript() {
    let (source_root, source_home) = test_home("markdown-source");
    let source = SessionStore::open(&source_home).unwrap();
    seed_session(&source);
    let exported = source
        .export_session("round-trip", ExportFormat::Markdown)
        .unwrap();
    let original = transcript(&source, "round-trip");
    drop(source);

    let (target_root, target_home) = test_home("markdown-target");
    let target = SessionStore::open(&target_home).unwrap();
    target.import_session_markdown(&exported).unwrap();
    assert_eq!(transcript(&target, "round-trip"), original);
    let provenance = target.import_provenance("round-trip").unwrap().unwrap();
    assert_eq!(provenance.source, "markdown");
    assert_eq!(provenance.exporter, "hermes-agent-rs session export v1");
    drop(target);

    fs::remove_dir_all(source_root).unwrap();
    fs::remove_dir_all(target_root).unwrap();
}

#[test]
fn import_refuses_foreign_profile_bad_checksum_and_malformed_files() {
    let (source_root, source_home) = test_home("import-refusals-source");
    let source = SessionStore::open(&source_home).unwrap();
    seed_session(&source);
    let exported = source.export_session_json("round-trip").unwrap();
    let markdown = source
        .export_session("round-trip", ExportFormat::Markdown)
        .unwrap();
    drop(source);

    let (target_root, target_home) = test_home("import-refusals-target");
    let target = SessionStore::open(&target_home).unwrap();

    let foreign = exported.replace("\"profile\": \"default\"", "\"profile\": \"work\"");
    let error = target
        .import_session_json(&foreign)
        .unwrap_err()
        .to_string();
    assert!(error.contains("profile \"work\""), "{error}");
    assert!(target.storage_report().unwrap().sessions == 0);

    let error = target.import_session_json("{").unwrap_err().to_string();
    assert!(error.contains("invalid session import JSON"), "{error}");

    let tampered = markdown.replace("hello", "hallo");
    let error = target
        .import_session_markdown(&tampered)
        .unwrap_err()
        .to_string();
    assert!(error.contains("checksum"), "{error}");

    let error = target
        .import_session_markdown("# not an export")
        .unwrap_err()
        .to_string();
    assert!(error.contains("frontmatter"), "{error}");
    drop(target);

    fs::remove_dir_all(source_root).unwrap();
    fs::remove_dir_all(target_root).unwrap();
}

#[test]
fn storage_limits_refuse_oversized_writes_without_rows_or_wal() {
    let (root, home) = test_home("storage-bytes");
    let store = SessionStore::open(&home).unwrap();
    store
        .create_session_with_id("capped", "default", "model", None, 10)
        .unwrap();
    drop(store);

    let connection = Connection::open(home.state_path()).unwrap();
    let mode: String = connection
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    drop(connection);

    let current = fs::metadata(home.state_path()).unwrap().len();
    let limit = current + 4096;
    let store = SessionStore::open_with_limits(
        &home,
        StorageLimits {
            max_total_bytes: Some(limit),
            max_sessions: None,
        },
    )
    .unwrap();
    let report = store.storage_report().unwrap();
    assert_eq!(report.limit_bytes, Some(limit));
    assert_eq!(report.messages, 0);

    let huge = "x".repeat(2 * 1024 * 1024);
    let error = store
        .append_message_at("capped", "user", &huge, 20)
        .unwrap_err()
        .to_string();
    assert!(error.contains("storage limit reached"), "{error}");
    assert!(error.contains("storage.max_total_bytes"), "{error}");
    assert!(error.contains(&limit.to_string()), "{error}");
    let report = store.storage_report().unwrap();
    assert_eq!(report.messages, 0);
    assert!(report.db_bytes <= limit, "{} > {limit}", report.db_bytes);
    assert!(!vestigial_wal(&home), "failed write left a WAL sidecar");
    drop(store);

    let reopened = SessionStore::open(&home).unwrap();
    assert_eq!(reopened.resume("capped").unwrap().messages.len(), 0);
    drop(reopened);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn storage_limits_refuse_a_new_session_at_max_sessions() {
    let (root, home) = test_home("storage-sessions");
    let store = SessionStore::open_with_limits(
        &home,
        StorageLimits {
            max_total_bytes: None,
            max_sessions: Some(1),
        },
    )
    .unwrap();
    store
        .create_session_at("default", "model", None, 10)
        .unwrap();
    let error = store
        .create_session_at("default", "model", None, 20)
        .unwrap_err()
        .to_string();
    assert!(error.contains("session limit reached"), "{error}");
    assert!(error.contains("storage.max_sessions"), "{error}");
    assert!(error.contains('1'), "{error}");
    assert_eq!(store.storage_report().unwrap().sessions, 1);
    drop(store);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn storage_limits_from_config_reads_both_caps() {
    let config: serde_yaml::Value =
        serde_yaml::from_str("storage:\n  max_total_bytes: 4096\n  max_sessions: 3\n").unwrap();
    let limits = StorageLimits::from_config(&config).unwrap();
    assert_eq!(limits.max_total_bytes, Some(4096));
    assert_eq!(limits.max_sessions, Some(3));

    let config: serde_yaml::Value = serde_yaml::from_str("{}\n").unwrap();
    let limits = StorageLimits::from_config(&config).unwrap();
    assert_eq!(limits, StorageLimits::default());

    let config: serde_yaml::Value = serde_yaml::from_str("storage:\n  max_sessions: -1\n").unwrap();
    let error = StorageLimits::from_config(&config).unwrap_err().to_string();
    assert!(error.contains("storage.max_sessions"), "{error}");
}

#[test]
fn imports_upstream_markdown_and_json_transcripts() {
    let (root, home) = test_home("upstream-import");
    let store = SessionStore::open(&home).unwrap();

    let markdown = "\
---
session_id: \"upstream-md\"
title: \"Upstream markdown\"
created_at: \"2024-01-01T00:00:00Z\"
ended_at: null
model: \"model-u\"
message_count: 3
format: \"md\"
exporter: \"hermes sessions export (md/qmd) v1\"
---

# Upstream markdown

Session ID: `upstream-md`

## Messages

### System — 2024-01-01T00:00:00Z

system prompt


### User — 2024-01-01T00:00:01Z

hello upstream


### Assistant — 2024-01-01T00:00:02Z

reply


## Export verification

- Session id: `upstream-md`
- Exported messages: `2`
";
    store.import_session_markdown(markdown).unwrap();
    let imported = store.resume("upstream-md").unwrap();
    assert_eq!(imported.session.title.as_deref(), Some("Upstream markdown"));
    assert_eq!(imported.session.model, "model-u");
    assert_eq!(imported.session.started_at, 1704067200);
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|message| (
                message.role.as_str(),
                message.content.as_str(),
                message.created_at
            ))
            .collect::<Vec<_>>(),
        vec![
            ("user", "hello upstream", 1704067201),
            ("assistant", "reply", 1704067202)
        ]
    );

    let jsonl = json!({
        "id": "upstream-json",
        "model": "m",
        "started_at": 1700000000,
        "message_count": 3,
        "messages": [
            {"role": "system", "content": "system prompt", "timestamp": 1699999999},
            {"role": "user", "content": "hi", "timestamp": 1700000001},
            {"role": "assistant", "content": [{"type": "text", "text": "hello"}], "timestamp": 1700000002}
        ]
    });
    store
        .import_session_json(&serde_json::to_string(&jsonl).unwrap())
        .unwrap();
    let imported = store.resume("upstream-json").unwrap();
    assert_eq!(
        imported
            .messages
            .iter()
            .map(|message| (message.role.as_str(), message.content.as_str()))
            .collect::<Vec<_>>(),
        vec![("user", "hi"), ("assistant", "hello")]
    );
    drop(store);

    fs::remove_dir_all(root).unwrap();
}
