use crate::error::AppError;
use crate::home::ProfileHome;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_VERSION: i64 = 7;
const LEGACY_SCHEMA_VERSION: i64 = 1;
const PREVIOUS_SCHEMA_VERSION: i64 = 2;
const TOOL_SCHEMA_VERSION: i64 = 3;
/// Schema v4: the token/cost ledger (`usage`), one row per session.
const USAGE_SCHEMA_VERSION: i64 = 4;
/// Schema v5: the usage ledger shape before the `sessions.archived` flag (v1.0.4).
const ARCHIVE_SCHEMA_VERSION: i64 = 5;
/// Schema v6: the durable archive flag before the sessions-list revision journal (v1.0.5).
const SESSIONS_REVISION_SCHEMA_VERSION: i64 = 6;
pub const SESSION_LIST_REVISION_KEY: &str = "sessions_list_revision";
/// `state_meta` key prefix for durable session visibility (Oracle `sessions.hidden`). The v7
/// schema keeps list-only flags in the existing key/value table, so hidden state needs no DDL
/// version bump or schema-validation change.
const SESSION_HIDDEN_KEY_PREFIX: &str = "session_hidden:";
pub const SESSION_CHANGE_JOURNAL_ROWS: i64 = 4096;
pub const REPLY_SURFACES: [&str; 3] = ["cli", "desktop", "tui"];
/// Oracle `persistence.housekeeping.maintenance.SESSION_CHANGE_JOURNAL`.
pub const SESSION_CHANGE_JOURNAL: &str = "sessions_change_journal";
/// Oracle `SESSIONS_LIST_REVISION_TRIGGERS`: every trigger a trustworthy store carries.
pub const SESSIONS_LIST_REVISION_TRIGGERS: [&str; 3] = [
    "sessions_list_revision_insert",
    "sessions_list_revision_delete",
    "sessions_list_revision_update",
];

pub fn store_schema_version() -> i64 {
    SCHEMA_VERSION
}
/// Oracle `sqlite_support._WAL_SIZE_LIMIT_BYTES`: a checkpointed WAL is reused in place, so
/// without this the sidecar keeps the high-water mark of the largest transaction ever.
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 64 * 1024 * 1024;
const MAX_TITLE_LENGTH: usize = 100;
const MAX_MESSAGE_TOOL_CALLS: usize = 8;
const MAX_MESSAGE_TOOL_CALLS_BYTES: usize = 64 * 1024;
const MAX_TOOL_NAME_BYTES: usize = 64;
const MAX_TOOL_CALL_ID_BYTES: usize = 128;
/// Oracle `MAX_SEARCH_QUERY_CHARS`: the raw query is cut before sanitizing.
const MAX_SEARCH_QUERY_CHARS: usize = 2048;
const SEARCH_INDEX_NAME: &str = "message_fts";
const SEARCH_INDEX_SHADOW_TABLES: [&str; 5] = [
    "message_fts_config",
    "message_fts_content",
    "message_fts_data",
    "message_fts_docsize",
    "message_fts_idx",
];
const SEARCH_INDEX_DDL: &str = "CREATE VIRTUAL TABLE IF NOT EXISTS message_fts USING fts5(
         content,
         tool_name,
         tool_calls,
         tokenize = 'unicode61 remove_diacritics 2'
     )";
const SESSION_JOURNAL_TABLES_DDL: &str = "CREATE TABLE IF NOT EXISTS state_meta (
         key TEXT PRIMARY KEY,
         value TEXT NOT NULL
     );
     CREATE TABLE IF NOT EXISTS sessions_change_journal (
         revision INTEGER PRIMARY KEY,
         session_id TEXT NOT NULL
     );";
/// The `sessions` columns the Rust schema stores; a change to any bumps the list revision.
const SESSION_PROJECTION_FIELDS: [&str; 8] = [
    "id",
    "profile",
    "model",
    "title",
    "started_at",
    "ended_at",
    "end_reason",
    "archived",
];
const SESSION_JOURNAL_TRIGGER_NAMES: [&str; 3] = [
    "sessions_list_revision_delete",
    "sessions_list_revision_insert",
    "sessions_list_revision_update",
];

fn session_journal_trigger_body(session_expr: &str) -> String {
    format!(
        "BEGIN
    INSERT INTO state_meta(key, value) VALUES ('{SESSION_LIST_REVISION_KEY}', 1)
    ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1;
    INSERT OR REPLACE INTO sessions_change_journal(revision, session_id) VALUES ((SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = '{SESSION_LIST_REVISION_KEY}'), {session_expr});
    DELETE FROM sessions_change_journal
    WHERE revision <= (SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = '{SESSION_LIST_REVISION_KEY}') - {SESSION_CHANGE_JOURNAL_ROWS} OR revision > (SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = '{SESSION_LIST_REVISION_KEY}');
END;"
    )
}

fn session_journal_trigger_sql(name: &str, with_if_not_exists: bool) -> Option<String> {
    let clause = if with_if_not_exists {
        "IF NOT EXISTS "
    } else {
        ""
    };
    match name {
        "sessions_list_revision_insert" => Some(format!(
            "CREATE TRIGGER {clause}{name}\nAFTER INSERT ON sessions\n{}",
            session_journal_trigger_body("NEW.id")
        )),
        "sessions_list_revision_delete" => Some(format!(
            "CREATE TRIGGER {clause}{name}\nAFTER DELETE ON sessions\n{}",
            session_journal_trigger_body("OLD.id")
        )),
        "sessions_list_revision_update" => {
            let fields = SESSION_PROJECTION_FIELDS.join(", ");
            let changes = SESSION_PROJECTION_FIELDS
                .iter()
                .map(|field| format!("old.{field} IS NOT new.{field}"))
                .collect::<Vec<_>>()
                .join("\n  OR ");
            Some(format!(
                "CREATE TRIGGER {clause}{name}\nAFTER UPDATE OF {fields} ON sessions\nWHEN {changes}\n{}",
                session_journal_trigger_body("NEW.id")
            ))
        }
        _ => None,
    }
}

fn normalize_sql(sql: &str) -> String {
    sql.split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase()
        .trim_end_matches(';')
        .to_owned()
}

/// Oracle `persistence.authority.vocabulary.retry_input`: exact-retry identity omits the
/// owner's client stamp and negotiated reply surface, while HUD/live voice still distinguish
/// user intent and participate in the comparison.
pub fn retry_input(payload: &Value) -> Value {
    let Some(object) = payload.as_object() else {
        return payload.clone();
    };
    let Some(surface) = object.get("surface_v1").and_then(Value::as_object) else {
        return payload.clone();
    };
    if surface.is_empty() {
        return payload.clone();
    }
    let mut rest = surface.clone();
    rest.remove("client");
    if rest
        .get("surface")
        .and_then(Value::as_str)
        .is_some_and(|value| REPLY_SURFACES.contains(&value))
    {
        rest.remove("surface");
    }
    let mut cleaned = object.clone();
    if rest.is_empty() {
        cleaned.remove("surface_v1");
    } else {
        cleaned.insert("surface_v1".to_owned(), Value::Object(rest));
    }
    Value::Object(cleaned)
}

/// Pure helpers from `persistence.authority.coordination` (v1.0.5). The database-backed
/// repository lives outside this offline candidate; these preserve the payload contract.
pub mod authority {
    use serde_json::{Map, Value};

    /// Oracle `AutoRefusal` (`persistence.authority.subagents`): how a refused automatic
    /// continue settles.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum AutoRefusal {
        /// The parent's decision already wrote the row; only the attempt is refunded.
        Cancelled,
        /// Refunded and noted.
        Transient,
        /// Automatic resumes of the record end.
        Permanent,
    }

    fn auto_attempts(document: &Map<String, Value>) -> i64 {
        match document.get("auto_attempts") {
            None | Some(Value::Null) => 0,
            Some(Value::Bool(true)) => 1,
            Some(Value::Bool(false)) => 0,
            Some(Value::Number(number)) => number
                .as_i64()
                .or_else(|| number.as_f64().map(|value| value as i64))
                .unwrap_or(0),
            Some(Value::String(text)) => text.trim().parse().unwrap_or(0),
            Some(_) => 0,
        }
    }

    fn is_truthy(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(flag) => *flag,
            Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
        }
    }

    /// Oracle `settle_auto_refusal` (`persistence/sqlite/authority/subagents.py`, v1.0.6).
    /// `row` is the stored record shape: `state`, `owner_pid` and the decoded `document`
    /// (`record_json`). Only the automatic claim by `owner_pid` at `claimed_at` with
    /// `attempts + 1` spent may settle. An unstarted automatic claim returns to `resumable`
    /// with its refusal fields and without `auto_claim`; `cancelled` and `transient`
    /// refusals on a `stopped` or `superseded` row refund only the attempt count. `updated_at`
    /// never moves. Returns the updated row, or `None` when the verb writes nothing.
    pub fn settle_auto_refusal(
        row: Option<&Value>,
        claimed_at: f64,
        kind: AutoRefusal,
        attempts: i64,
        note: &str,
        owner_pid: i64,
    ) -> Option<Value> {
        let row = row?;
        let object = row.as_object()?;
        let state = object.get("state")?.as_str()?;
        if object.get("owner_pid").and_then(Value::as_i64) != Some(owner_pid) {
            return None;
        }
        let document = object.get("document")?.as_object()?;
        if document.get("auto_last_at").and_then(Value::as_f64) != Some(claimed_at) {
            return None;
        }
        if auto_attempts(document) != attempts.checked_add(1)? {
            return None;
        }

        let mut updated_document = document.clone();
        let unstarted_claim =
            state == "claimed" && document.get("auto_claim").is_some_and(is_truthy);
        let mut next_state = None;
        if unstarted_claim {
            match kind {
                AutoRefusal::Cancelled => {
                    updated_document.insert("auto_attempts".to_owned(), Value::from(attempts));
                }
                AutoRefusal::Transient => {
                    updated_document.insert("auto_attempts".to_owned(), Value::from(attempts));
                    updated_document.insert("auto_note".to_owned(), Value::String(note.to_owned()));
                }
                AutoRefusal::Permanent => {
                    updated_document.insert("auto_off".to_owned(), Value::String(note.to_owned()));
                    updated_document.insert("auto_note".to_owned(), Value::String(note.to_owned()));
                }
            }
            updated_document.remove("auto_claim");
            next_state = Some("resumable");
        } else if matches!(kind, AutoRefusal::Cancelled | AutoRefusal::Transient)
            && matches!(state, "stopped" | "superseded")
        {
            updated_document.insert(
                "auto_attempts".to_owned(),
                Value::from(auto_attempts(document).saturating_sub(1).max(0)),
            );
        } else {
            return None;
        }

        let mut updated = object.clone();
        updated.insert("document".to_owned(), Value::Object(updated_document));
        if let Some(state) = next_state {
            updated.insert("state".to_owned(), Value::String(state.to_owned()));
        }
        Some(Value::Object(updated))
    }

    fn without_retry_one(payload: &Value) -> Value {
        let Some(object) = payload.as_object() else {
            return payload.clone();
        };
        let mut saved = object.clone();
        saved.remove("auto_resume");
        saved.remove("auto_gave_up");
        saved.remove("waiting_to_resume");
        saved.remove("resumable_subagent_ids");
        if let Some(children) = saved.get("results").and_then(Value::as_array) {
            saved.insert(
                "results".to_owned(),
                Value::Array(children.iter().map(without_retry_one).collect()),
            );
        }
        Value::Object(saved)
    }

    /// Retain outcomes, not retry promises.
    pub fn without_retry_payload(payload: &Value) -> Value {
        without_retry_one(payload)
    }

    /// Oracle `cancelled_delegation_payload`: strip retry promises from both payloads,
    /// apply the caller-redacted cancellation error, and keep the result's original outcomes
    /// in the event instead of the notice's waiting labels.
    pub fn cancelled_delegation_payload(
        event: &Value,
        result: &Value,
        cancelled_error: Option<&str>,
    ) -> (Value, Value) {
        let mut event = without_retry_one(event);
        let mut result = without_retry_one(result);
        if let Some(error) = cancelled_error {
            for payload in [&mut event, &mut result] {
                if let Some(object) = payload.as_object_mut() {
                    object.insert("error".to_owned(), Value::String(error.to_owned()));
                }
            }
        }
        if let (Some(event_object), Some(result_object)) =
            (event.as_object_mut(), result.as_object())
        {
            if let (Some(event_results), Some(result_results)) =
                (event_object.get("results"), result_object.get("results"))
            {
                if !event_results.is_null() && !result_results.is_null() {
                    event_object.insert("results".to_owned(), result_results.clone());
                }
            }
        }
        (event, result)
    }
}
const EXPORTER_VERSION: &str = "hermes-agent-rs session export v1";
const JSON_EXPORT_FORMAT: &str = "hermes-agent-rs session transcript v1";
const EXPORT_SHA_PLACEHOLDER: &str = "__SHA256_PLACEHOLDER__";
/// The upstream foreign-log preview cap: a larger transcript is refused before parsing.
const MAX_IMPORT_BYTES: usize = 32 * 1024 * 1024;
/// Upstream's per-session import message limit (`IMPORT_MAX_MESSAGES_PER_SESSION`).
const MAX_IMPORT_MESSAGES: usize = 20_000;
const MAX_IMPORT_SESSION_ID_BYTES: usize = 256;
const IMPORT_MARKER_VERSION: u32 = 1;
static SESSION_COUNTER: AtomicU64 = AtomicU64::new(0);
static IMPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Disk-space helpers ported from the oracle's `storage_space.py`: whether a directory can
/// accept a new block, and the emergency reserve under the Hermes root that is released when
/// the filesystem fills so recovery commands can still write.
pub mod storage_space {
    use rand::RngCore;
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    pub const DISK_RESERVE_NAME: &str = ".disk_reserve";
    const NO_SPACE_ERRNOS: [i32; 2] = [28, 122]; // ENOSPC, EDQUOT (Linux)
    const ARM_HEADROOM: u64 = 16;
    static PROBE_COUNTER: AtomicU64 = AtomicU64::new(0);

    /// True when `directory` refuses a new data block for lack of space. A missing or read-only
    /// directory answers false: that is a different failure with a different fix.
    pub fn no_space_at(directory: &Path) -> bool {
        let path = directory.join(format!(
            ".space-probe-{}-{}",
            std::process::id(),
            PROBE_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let result = (|| -> std::io::Result<()> {
            let mut probe = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)?;
            probe.write_all(&[0u8; 4096])
        })();
        let _ = std::fs::remove_file(&path);
        match result {
            Ok(()) => false,
            Err(error) => error
                .raw_os_error()
                .is_some_and(|code| NO_SPACE_ERRNOS.contains(&code)),
        }
    }

    /// The Hermes root owning a profile home (`<root>` or `<root>/profiles/<name>`).
    pub fn root_for_profile_home(home: &Path) -> PathBuf {
        if home
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name == "profiles")
        {
            home.parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.to_path_buf())
        } else {
            home.to_path_buf()
        }
    }

    pub fn reserve_path_for_state(state_path: &Path) -> PathBuf {
        let home = state_path.parent().unwrap_or_else(|| Path::new("."));
        root_for_profile_home(home).join(DISK_RESERVE_NAME)
    }

    /// Delete the reserve; true when there was one. One per root: profiles share a filesystem.
    pub fn release_reserve_at(state_path: &Path) -> bool {
        std::fs::remove_file(reserve_path_for_state(state_path)).is_ok()
    }

    /// Release the reserve only when the disk under it refuses a new block right now.
    pub fn release_reserve_if_full_at(state_path: &Path) -> bool {
        let path = reserve_path_for_state(state_path);
        path.exists()
            && path.parent().is_some_and(no_space_at)
            && std::fs::remove_file(&path).is_ok()
    }

    #[cfg(target_os = "linux")]
    fn free_bytes(directory: &Path) -> Option<u64> {
        let stats = rustix::fs::statvfs(directory).ok()?;
        Some(
            stats
                .f_bavail
                .saturating_mul(u64::try_from(stats.f_frsize).ok()?),
        )
    }

    #[cfg(not(target_os = "linux"))]
    fn free_bytes(_directory: &Path) -> Option<u64> {
        None
    }

    /// Bring the reserve to `megabytes` (0 removes it). The bytes are random so a compressing
    /// filesystem cannot shrink them to nothing; arming only happens with headroom, and a
    /// partial file is removed on failure.
    pub fn ensure_reserve_at(state_path: &Path, megabytes: u64) -> std::io::Result<()> {
        let path = reserve_path_for_state(state_path);
        let size = megabytes.saturating_mul(1 << 20);
        if std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0) == size {
            return Ok(());
        }
        let _ = std::fs::remove_file(&path);
        if size == 0 {
            return Ok(());
        }
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        if free_bytes(parent).is_some_and(|free| free < size.saturating_mul(ARM_HEADROOM)) {
            return Ok(());
        }
        let result = (|| -> std::io::Result<()> {
            let mut reserve = std::fs::File::create(&path)?;
            let mut chunk = vec![0u8; 1 << 20];
            let mut remaining = size;
            while remaining > 0 {
                rand::thread_rng().fill_bytes(&mut chunk);
                let write =
                    usize::try_from(remaining.min(chunk.len() as u64)).unwrap_or(chunk.len());
                reserve.write_all(&chunk[..write])?;
                remaining -= write as u64;
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&path);
        }
        result
    }

    /// What to say after the reserve was deleted. Asks the disk again: on a snapshotting
    /// filesystem the delete frees nothing, and saying Hermes can keep working would be false.
    pub fn reserve_release_notice_at(state_path: &Path) -> String {
        let root = state_path
            .parent()
            .map(root_for_profile_home)
            .unwrap_or_else(|| PathBuf::from("."));
        if no_space_at(&root) {
            format!(
                "The disk holding {} is full. Hermes deleted its emergency reserve, but the disk is still full: a filesystem snapshot (Time Machine, btrfs, ZFS) may still hold its space. Free some disk space.",
                root.display()
            )
        } else {
            format!(
                "The disk holding {} is full. Hermes deleted its emergency reserve so it can keep working for now. Free some disk space.",
                root.display()
            )
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionSummary {
    pub id: String,
    pub profile: String,
    pub model: String,
    pub title: Option<String>,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub end_reason: Option<String>,
    /// Whether the session is archived (Oracle `sessions.archived`).
    pub archived: bool,
    /// Whether the session is hidden from default listings (Oracle `sessions.hidden`).
    pub hidden: bool,
    pub message_count: i64,
    /// Freshest of the session start and its newest message timestamp, as the oracle's
    /// `_sql_session_last_active` expression ranks a session. Message-write activity only:
    /// the oracle's independent mid-turn heartbeat field is not modeled here.
    pub last_active_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionMessage {
    pub id: i64,
    pub session_id: String,
    pub role: String,
    pub content: String,
    pub created_at: i64,
    /// Tool name for a `tool` result row; `None` for user/assistant rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Provider call id pairing a `tool` result with its assistant tool-call row.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// OpenAI-shaped assistant tool-call array; `None` for other rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionResume {
    pub session: SessionSummary,
    pub messages: Vec<SessionMessage>,
}

/// One bounded full-text hit for profile-scoped session search. The message
/// row plus the owning session's display metadata, joined in SQL so callers
/// never open the database themselves.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionMessageHit {
    pub session_id: String,
    pub message_id: i64,
    pub role: String,
    pub content: String,
    pub created_at: i64,
    pub title: Option<String>,
    pub model: String,
    pub session_started_at: i64,
    pub session_profile: String,
    /// Excerpt of the matching message content with `>>>match<<<` markers.
    pub snippet: String,
    /// FTS5 `bm25` score: lower is a better match, so the default order is best first.
    pub rank: f64,
}

/// Retention caps applied by [`SessionStore::prune`]. Age is measured from the
/// oracle recency (the freshest of the session start and its newest message),
/// size from the stored transcript bytes. An active (non-ended) session and the
/// newest `keep_newest` sessions are never removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub max_age_seconds: Option<i64>,
    pub max_total_bytes: Option<i64>,
    pub keep_newest: usize,
    /// Opt-in: `VACUUM` after the prune commits to return freed pages to the OS.
    pub vacuum: bool,
}

impl Default for RetentionPolicy {
    fn default() -> Self {
        Self {
            max_age_seconds: None,
            max_total_bytes: None,
            keep_newest: 0,
            vacuum: false,
        }
    }
}

/// Exactly what [`SessionStore::prune`] removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub removed_ids: Vec<String>,
    pub removed_messages: i64,
    pub reclaimed_bytes: i64,
    pub vacuumed: bool,
    /// A later cleanup batch was deferred by SQLite lock contention; the next pass must retry.
    pub incomplete: bool,
}

/// Outcome of [`SessionStore::delete_sessions`]. Missing or empty ids are reported in
/// `skipped_ids` in request order; every other id is deleted once and listed in `removed_ids`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SessionDeleteOutcome {
    pub deleted: usize,
    pub removed_ids: Vec<String>,
    pub skipped_ids: Vec<String>,
}

/// Database-growth caps. `storage.max_total_bytes` is enforced by SQLite's page limit, so a
/// refused write never allocates a page; `storage.max_sessions` is checked inside the write
/// transaction that would insert a session. `None` disables the corresponding cap.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct StorageLimits {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_sessions: Option<u64>,
}

impl StorageLimits {
    /// Read `storage.max_total_bytes` and `storage.max_sessions` from a merged config value.
    /// Missing keys disable the cap; a present non-integer or negative value is refused rather
    /// than silently ignored.
    pub fn from_config(config: &serde_yaml::Value) -> Result<Self, AppError> {
        let Some(storage) = config.get("storage") else {
            return Ok(Self::default());
        };
        if !storage.is_mapping() {
            return Err(AppError::InvalidInput(
                "storage must be a mapping".to_owned(),
            ));
        }
        Ok(Self {
            max_total_bytes: config_count(storage, "max_total_bytes")?,
            max_sessions: config_count(storage, "max_sessions")?,
        })
    }
}

fn config_count(section: &serde_yaml::Value, key: &str) -> Result<Option<u64>, AppError> {
    let Some(value) = section.get(key) else {
        return Ok(None);
    };
    if value.is_null() {
        return Ok(None);
    }
    let number = value
        .as_u64()
        .or_else(|| value.as_i64().and_then(|number| u64::try_from(number).ok()));
    number.map(Some).ok_or_else(|| {
        AppError::InvalidInput(format!("storage.{key} must be a non-negative integer"))
    })
}

/// What the store actually occupies and holds, plus the configured byte cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageReport {
    /// Main database plus its WAL sidecar, in bytes.
    pub db_bytes: u64,
    pub sessions: u64,
    pub messages: u64,
    pub limit_bytes: Option<u64>,
}

/// Outcome of [`SessionStore::open_recovering`]. A healthy database reports all `None`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RecoveryReport {
    /// Where the damaged database (and its sidecars) was moved, if it was quarantined.
    pub quarantined: Option<PathBuf>,
    /// The backup copied over the damaged database.
    pub restored_from: Option<PathBuf>,
    /// Message rows the damaged database held that the restored backup does not. `None` when
    /// the damaged file was too broken to count.
    pub rows_lost: Option<u64>,
}

/// One imported session's provenance, stored beside the database because the schema is fixed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportProvenance {
    pub session_id: String,
    /// `json` or `markdown`: the interchange format that was read.
    pub source: String,
    /// The exporter string from the file, or `unknown`.
    pub exporter: String,
    /// The id the file carried, which may differ from the local id if a caller remaps it.
    pub original_id: String,
    /// The profile named by the file, when it named one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub imported_at: i64,
}

/// Outcome of an import. An identical session already present is reported as `imported: false`
/// and is not rewritten.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportResult {
    pub session_id: String,
    pub imported: bool,
    pub messages: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provenance: Option<ImportProvenance>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ImportMarkerFile {
    version: u32,
    imports: Vec<ImportProvenance>,
}

/// Export surface: the Markdown and standalone HTML renderings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Markdown,
    Html,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageInput {
    pub role: String,
    pub content: String,
    pub created_at: i64,
    pub tool_name: Option<String>,
    pub tool_call_id: Option<String>,
    pub tool_calls: Option<Value>,
}

/// One provider call's usage, recorded atomically with the transcript rows that call produced.
/// `cost_usd` is `Some` only when the call's model had a catalog rate; an unpriced call still
/// counts toward the session's call total.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct UsageRecord {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
    pub cost_usd: Option<f64>,
}

/// Session-cumulative usage read back from the durable ledger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct SessionUsageTotals {
    /// Prompt tokens outside both cache buckets.
    pub input_tokens: u64,
    /// Total output/completion tokens.
    pub output_tokens: u64,
    /// Total prompt side: uncached + cache reads + cache writes.
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
    pub total_tokens: u64,
    pub calls: u64,
    pub priced_calls: u64,
    pub unpriced_calls: u64,
    /// Sum of the priced calls, or `None` when no call has a catalog price or any call in the
    /// session is unpriced.
    pub cost_usd: Option<f64>,
}

fn bounded_identity(value: Option<&str>, label: &str, limit: usize) -> Result<(), AppError> {
    let value = value
        .ok_or_else(|| AppError::InvalidInput(format!("tool rows require a non-empty {label}")))?;
    if value.is_empty() || value.len() > limit || value.chars().any(char::is_control) {
        return Err(AppError::InvalidInput(format!(
            "tool rows require a bounded, non-control {label}"
        )));
    }
    Ok(())
}

fn validate_tool_calls_value(value: &Value) -> Result<String, AppError> {
    let calls = value.as_array().ok_or_else(|| {
        AppError::InvalidInput("assistant tool_calls must be a JSON array".to_owned())
    })?;
    if calls.is_empty() || calls.len() > MAX_MESSAGE_TOOL_CALLS {
        return Err(AppError::InvalidInput(format!(
            "assistant tool_calls must contain between 1 and {MAX_MESSAGE_TOOL_CALLS} calls"
        )));
    }
    let mut total_argument_bytes = 0usize;
    let mut ids = std::collections::BTreeSet::new();
    for call in calls {
        let object = call.as_object().ok_or_else(|| {
            AppError::InvalidInput("assistant tool_calls entries must be objects".to_owned())
        })?;
        let id = object
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| AppError::InvalidInput("tool call is missing a string id".to_owned()))?;
        bounded_identity(Some(id), "tool call id", MAX_TOOL_CALL_ID_BYTES)?;
        if !ids.insert(id) {
            return Err(AppError::InvalidInput(
                "assistant tool_calls contain duplicate ids".to_owned(),
            ));
        }
        if object.get("type").and_then(Value::as_str) != Some("function") {
            return Err(AppError::InvalidInput(
                "assistant tool_calls entries must have type 'function'".to_owned(),
            ));
        }
        let function = object
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::InvalidInput("tool call is missing a function object".to_owned())
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput("tool call is missing a string function name".to_owned())
            })?;
        bounded_identity(Some(name), "tool name", MAX_TOOL_NAME_BYTES)?;
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput("tool call is missing string arguments".to_owned())
            })?;
        total_argument_bytes = total_argument_bytes.saturating_add(arguments.len());
        if total_argument_bytes > MAX_MESSAGE_TOOL_CALLS_BYTES {
            return Err(AppError::InvalidInput(
                "assistant tool_calls exceed the bounded argument size".to_owned(),
            ));
        }
    }
    let serialized = serde_json::to_string(value).map_err(|error| {
        AppError::InvalidInput(format!(
            "assistant tool_calls cannot be serialized: {error}"
        ))
    })?;
    if serialized.len() > MAX_MESSAGE_TOOL_CALLS_BYTES {
        return Err(AppError::InvalidInput(
            "assistant tool_calls exceed the bounded stored size".to_owned(),
        ));
    }
    Ok(serialized)
}

fn prepare_message(message: &MessageInput) -> Result<Option<String>, AppError> {
    match message.role.as_str() {
        "user" => {
            if message.tool_name.is_some()
                || message.tool_call_id.is_some()
                || message.tool_calls.is_some()
            {
                return Err(AppError::InvalidInput(
                    "user rows cannot carry tool fields".to_owned(),
                ));
            }
            Ok(None)
        }
        "assistant" => {
            if message.tool_name.is_some() || message.tool_call_id.is_some() {
                return Err(AppError::InvalidInput(
                    "assistant rows cannot carry tool-result fields".to_owned(),
                ));
            }
            message
                .tool_calls
                .as_ref()
                .map(validate_tool_calls_value)
                .transpose()
        }
        "tool" => {
            if message.tool_calls.is_some() {
                return Err(AppError::InvalidInput(
                    "tool rows cannot carry assistant tool_calls".to_owned(),
                ));
            }
            bounded_identity(
                message.tool_call_id.as_deref(),
                "tool_call_id",
                MAX_TOOL_CALL_ID_BYTES,
            )?;
            bounded_identity(
                message.tool_name.as_deref(),
                "tool_name",
                MAX_TOOL_NAME_BYTES,
            )?;
            Ok(None)
        }
        _ => Err(AppError::InvalidInput(format!(
            "unsupported message role: {:?}",
            message.role
        ))),
    }
}

impl MessageInput {
    pub fn new(role: impl Into<String>, content: impl Into<String>, created_at: i64) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            created_at,
            tool_name: None,
            tool_call_id: None,
            tool_calls: None,
        }
    }

    /// One assistant turn that carries provider tool calls. `content` may be
    /// empty; `tool_calls` must be an OpenAI-shaped JSON array.
    pub fn assistant_tool_calls(
        content: impl Into<String>,
        tool_calls: Value,
        created_at: i64,
    ) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            created_at,
            tool_name: None,
            tool_call_id: None,
            tool_calls: Some(tool_calls),
        }
    }

    /// One tool result paired with the assistant call id that requested it.
    pub fn tool_result(
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
        created_at: i64,
    ) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            created_at,
            tool_name: Some(tool_name.into()),
            tool_call_id: Some(tool_call_id.into()),
            tool_calls: None,
        }
    }
}

pub struct SessionStore {
    connection: Connection,
    /// The profile this home serves; search never returns another profile's rows even if a
    /// state database were copied between homes.
    profile: String,
    state_path: PathBuf,
    limits: StorageLimits,
    /// WAL sidecars hold transcript bytes and SQLite creates them with the process umask. The
    /// first write that materializes them tightens them to 0600; this flag keeps that syscall
    /// off every later append.
    sidecars_private: AtomicBool,
}

impl SessionStore {
    /// Open the profile store without growth caps. Existing callers keep their behavior;
    /// use [`Self::open_with_limits`] or [`Self::open_configured`] to enforce storage caps.
    pub fn open(home: &ProfileHome) -> Result<Self, AppError> {
        Self::open_with_limits(home, StorageLimits::default())
    }

    /// Open with the `storage.max_total_bytes` / `storage.max_sessions` values from this home's
    /// merged config. A malformed cap is refused instead of silently ignored.
    pub fn open_configured(home: &ProfileHome) -> Result<Self, AppError> {
        let limits = StorageLimits::from_config(&crate::config::load(home, false)?)?;
        Self::open_with_limits(home, limits)
    }

    pub fn open_with_limits(home: &ProfileHome, limits: StorageLimits) -> Result<Self, AppError> {
        home.ensure()?;
        let state_path = home.state_path();
        Self::open_path(&state_path, &home.name, limits)
    }

    fn open_path(
        state_path: &Path,
        profile: &str,
        limits: StorageLimits,
    ) -> Result<Self, AppError> {
        ensure_private_state_file(state_path)?;
        let connection = Connection::open(state_path)?;
        connection.execute_batch(
            // Several gateway/agent stores can open the same profile database; a writer waiting
            // on another connection's short transaction must outlast scheduler stalls and the
            // schema/integrity work every open performs.
            "PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 30000;",
        )?;
        // The oracle's writer stores are WAL-first (`database.journal_mode: wal`), subject to
        // its WAL-reset-bug version gate. A non-WAL filesystem keeps the rollback journal.
        configure_journal_mode(&connection)?;
        apply_storage_limits(&connection, limits)?;
        if let Err(error) = initialize_schema(&connection) {
            return Err(map_open_error(limits, state_path, error));
        }
        let sidecars_private = ensure_private_sqlite_sidecars(state_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(state_path, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(Self {
            connection,
            profile: profile.to_owned(),
            state_path: state_path.to_owned(),
            limits,
            sidecars_private: AtomicBool::new(sidecars_private),
        })
    }

    /// Open the profile store, quarantining a corrupt database and restoring the newest backup
    /// that opens cleanly. A damaged database with no usable backup is an error: this never
    /// returns a fresh empty store over data that failed to load.
    pub fn open_recovering(home: &ProfileHome) -> Result<(Self, RecoveryReport), AppError> {
        Self::open_recovering_with_limits(home, StorageLimits::default())
    }

    pub fn open_recovering_with_limits(
        home: &ProfileHome,
        limits: StorageLimits,
    ) -> Result<(Self, RecoveryReport), AppError> {
        match Self::open_with_limits(home, limits) {
            Ok(store) => Ok((store, RecoveryReport::default())),
            Err(open_error) => {
                let state_path = home.state_path();
                if !state_path.is_file() {
                    return Err(open_error);
                }
                let damage = match quick_check(&state_path) {
                    QuickCheck::Corrupt(reason) => reason,
                    QuickCheck::Clean | QuickCheck::Unavailable => return Err(open_error),
                };
                let damaged_rows = count_messages_best_effort(&state_path);
                let backups = backup_candidates(&state_path);
                for backup in backups {
                    if !backup_is_valid(&backup) {
                        continue;
                    }
                    let quarantined = match quarantine_database(&state_path) {
                        Ok(path) => path,
                        Err(error) => {
                            return Err(AppError::InvalidInput(format!(
                                "session database is corrupt ({damage}) and could not be quarantined: {error}"
                            )))
                        }
                    };
                    if let Err(error) = restore_backup(&backup, &state_path) {
                        let _ = restore_quarantine(&quarantined, &state_path);
                        return Err(AppError::InvalidInput(format!(
                            "session database is corrupt ({damage}); restoring backup {} failed: {error}",
                            backup.display()
                        )));
                    }
                    let store = match Self::open_with_limits(home, limits) {
                        Ok(store) => store,
                        Err(error) => {
                            return Err(AppError::InvalidInput(format!(
                                "session database is corrupt ({damage}); backup {} restored but does not open: {error}",
                                backup.display()
                            )))
                        }
                    };
                    let restored_rows = store.storage_report().map(|report| report.messages).ok();
                    let rows_lost = match (damaged_rows, restored_rows) {
                        (Some(damaged), Some(restored)) => Some(damaged.saturating_sub(restored)),
                        _ => None,
                    };
                    return Ok((
                        store,
                        RecoveryReport {
                            quarantined: Some(quarantined),
                            restored_from: Some(backup),
                            rows_lost,
                        },
                    ));
                }
                Err(AppError::InvalidInput(format!(
                    "session database is corrupt ({damage}) and no valid backup was found in {}; refusing to open an empty store",
                    state_path.display()
                )))
            }
        }
    }

    pub fn create_session(
        &self,
        profile: &str,
        model: &str,
        title: Option<&str>,
    ) -> Result<String, AppError> {
        self.create_session_at(profile, model, title, now_seconds())
    }

    pub fn create_session_at(
        &self,
        profile: &str,
        model: &str,
        title: Option<&str>,
        started_at: i64,
    ) -> Result<String, AppError> {
        let title = sanitize_title(title)?;
        let max_sessions = self.limits.max_sessions;
        self.write_transaction(|connection| loop {
            enforce_session_capacity(connection, max_sessions)?;
            let id = next_session_id(started_at);
            match connection.execute(
                "INSERT INTO sessions (id, profile, model, title, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![&id, profile, model, title.as_deref(), started_at],
            ) {
                Ok(_) => {
                    claim_title(connection, &id, title.as_deref())?;
                    return Ok(id);
                }
                Err(error) if is_constraint_error(&error) => continue,
                Err(error) => return Err(error.into()),
            }
        })
    }

    pub fn create_session_with_id(
        &self,
        id: &str,
        profile: &str,
        model: &str,
        title: Option<&str>,
        started_at: i64,
    ) -> Result<(), AppError> {
        let title = sanitize_title(title)?;
        let max_sessions = self.limits.max_sessions;
        self.write_transaction(|connection| {
            enforce_session_capacity(connection, max_sessions)?;
            connection.execute(
                "INSERT INTO sessions (id, profile, model, title, started_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![id, profile, model, title.as_deref(), started_at],
            )?;
            claim_title(connection, id, title.as_deref())?;
            Ok(())
        })
    }

    /// Oracle `set_session_title`: sanitize the title, free an ended empty ghost holding the
    /// same name inside this transaction, then write the row. `None` (or an all-whitespace
    /// title) clears it. Returns `false` when the session does not exist. Conflicts with a
    /// live holder are refused and the whole write rolls back.
    pub fn set_title(&self, session_id: &str, title: Option<&str>) -> Result<bool, AppError> {
        let title = sanitize_title(title)?;
        self.write_transaction(|connection| {
            // The oracle reads the row before resolving a conflict: a missing session is a
            // no-op, not a conflict with whoever happens to hold the requested title.
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(false);
            }
            claim_title(connection, session_id, title.as_deref())?;
            let changed = connection.execute(
                "UPDATE sessions SET title = ?1 WHERE id = ?2",
                params![title.as_deref(), session_id],
            )?;
            Ok(changed == 1)
        })
    }

    /// Oracle `set_auto_title`/`get_next_title_in_lineage`: write an automatic title, appending
    /// ` #N` when another live session already holds the exact name. Returns the stored title,
    /// or `None` when the session row does not exist. Explicit-user renames use [`Self::set_title`].
    pub fn set_auto_title(
        &self,
        session_id: &str,
        title: &str,
    ) -> Result<Option<String>, AppError> {
        let base = match sanitize_title(Some(title))? {
            Some(cleaned) => cleaned,
            None => return Ok(None),
        };
        for attempt in 0..64usize {
            let candidate = if attempt == 0 {
                base.clone()
            } else {
                let suffix = format!(" #{}", attempt + 1);
                let max_base = MAX_TITLE_LENGTH.saturating_sub(suffix.chars().count());
                let prefix: String = base.chars().take(max_base).collect();
                format!("{}{}", prefix.trim_end(), suffix)
            };
            match self.set_title(session_id, Some(candidate.as_str())) {
                Ok(true) => return Ok(Some(candidate)),
                Ok(false) => return Ok(None),
                Err(AppError::InvalidInput(detail)) if detail.contains("already in use") => {
                    continue;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    pub fn append_message(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
    ) -> Result<(), AppError> {
        self.append_message_at(session_id, role, content, now_seconds())
    }

    pub fn append_message_at(
        &self,
        session_id: &str,
        role: &str,
        content: &str,
        created_at: i64,
    ) -> Result<(), AppError> {
        let message = MessageInput::new(role, content, created_at);
        self.append_messages(session_id, std::slice::from_ref(&message))?;
        Ok(())
    }

    pub fn append_messages(
        &self,
        session_id: &str,
        messages: &[MessageInput],
    ) -> Result<usize, AppError> {
        self.append_messages_with_usage(session_id, messages, None)
    }

    /// Append transcript rows and, when supplied, this call's usage in one transaction. A
    /// cancellation or failure therefore never leaves usage counted for rows that did not commit.
    pub fn append_messages_with_usage(
        &self,
        session_id: &str,
        messages: &[MessageInput],
        usage: Option<&UsageRecord>,
    ) -> Result<usize, AppError> {
        if messages.is_empty() && usage.is_none() {
            return Ok(0);
        }
        self.write_transaction(|connection| {
            let ended_at: Option<i64> = connection
                .query_row(
                    "SELECT ended_at FROM sessions WHERE id = ?1",
                    params![session_id],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    AppError::InvalidInput(format!("session not found: {session_id}"))
                })?;
            if ended_at.is_some() {
                return Err(AppError::InvalidInput(format!(
                    "session is ended; reopen before appending: {session_id}"
                )));
            }

            let mut prepared = Vec::with_capacity(messages.len());
            for message in messages {
                prepared.push(prepare_message(message)?);
            }
            for (message, tool_calls) in messages.iter().zip(prepared.iter()) {
                connection.execute(
                    "INSERT INTO messages
                         (session_id, role, content, created_at, tool_name, tool_call_id, tool_calls)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        session_id,
                        &message.role,
                        &message.content,
                        message.created_at,
                        message.tool_name.as_deref(),
                        message.tool_call_id.as_deref(),
                        tool_calls.as_deref(),
                    ],
                )?;
                // The FTS row shares the message id and is written in the same transaction, so a
                // failed batch can never leave a searchable phantom or an unsearchable row.
                connection.execute(
                    "INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
                     VALUES (?1, ?2, ?3, ?4)",
                    params![
                        connection.last_insert_rowid(),
                        &message.content,
                        message.tool_name.as_deref().unwrap_or(""),
                        tool_calls.as_deref().unwrap_or(""),
                    ],
                )?;
            }
            if let Some(usage) = usage {
                apply_usage(connection, session_id, usage)?;
            }
            Ok(messages.len())
        })
    }

    /// Record one provider call whose response produced no transcript row (an empty final
    /// answer). Callers that do persist rows should prefer [`Self::append_messages_with_usage`].
    pub fn record_usage(&self, session_id: &str, usage: &UsageRecord) -> Result<(), AppError> {
        self.append_messages_with_usage(session_id, &[], Some(usage))
            .map(|_| ())
    }

    /// The session's durable usage ledger. A session with no metered call returns zeros with
    /// `cost_usd: None`.
    pub fn usage(&self, session_id: &str) -> Result<SessionUsageTotals, AppError> {
        self.read_transaction(|connection| {
            let row = connection
                .query_row(
                    "SELECT prompt_tokens, completion_tokens, cached_tokens,
                            cache_creation_tokens, reasoning_tokens, calls,
                            priced_calls, unpriced_calls, cost_usd
                     FROM usage WHERE session_id = ?1",
                    params![session_id],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, i64>(1)?,
                            row.get::<_, i64>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, f64>(8)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                prompt,
                completion,
                cached,
                creation,
                reasoning,
                calls,
                priced_calls,
                unpriced_calls,
                cost,
            )) = row
            else {
                return Ok(SessionUsageTotals::default());
            };
            let prompt_tokens = nonnegative(prompt);
            let cached_tokens = nonnegative(cached).min(prompt_tokens);
            let cache_creation_tokens =
                nonnegative(creation).min(prompt_tokens.saturating_sub(cached_tokens));
            let output_tokens = nonnegative(completion);
            let calls = nonnegative(calls);
            let priced_calls = nonnegative(priced_calls);
            let unpriced_calls = nonnegative(unpriced_calls);
            let cost_usd =
                (calls > 0 && unpriced_calls == 0 && priced_calls > 0 && cost.is_finite())
                    .then_some(cost);
            Ok(SessionUsageTotals {
                input_tokens: prompt_tokens
                    .saturating_sub(cached_tokens)
                    .saturating_sub(cache_creation_tokens),
                output_tokens,
                prompt_tokens,
                cached_tokens,
                cache_creation_tokens,
                reasoning_tokens: nonnegative(reasoning),
                total_tokens: prompt_tokens.saturating_add(output_tokens),
                calls,
                priced_calls,
                unpriced_calls,
                cost_usd,
            })
        })
    }

    /// Every session's durable usage ledger in one read transaction. The sidebar enumerates
    /// sessions per profile; calling [`Self::usage`] per row repeated transaction setup thousands
    /// of times and made cold boot wait on the session list.
    pub fn usage_totals_all(
        &self,
    ) -> Result<std::collections::HashMap<String, SessionUsageTotals>, AppError> {
        self.read_transaction(|connection| {
            let mut statement = connection.prepare(
                "SELECT session_id, prompt_tokens, completion_tokens, cached_tokens,
                        cache_creation_tokens, reasoning_tokens, calls,
                        priced_calls, unpriced_calls, cost_usd
                 FROM usage",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                    row.get::<_, f64>(9)?,
                ))
            })?;
            let mut totals = std::collections::HashMap::new();
            for row in rows {
                let (
                    session_id,
                    prompt,
                    completion,
                    cached,
                    creation,
                    reasoning,
                    calls,
                    priced_calls,
                    unpriced_calls,
                    cost,
                ) = row?;
                let prompt_tokens = nonnegative(prompt);
                let cached_tokens = nonnegative(cached).min(prompt_tokens);
                let cache_creation_tokens =
                    nonnegative(creation).min(prompt_tokens.saturating_sub(cached_tokens));
                let output_tokens = nonnegative(completion);
                let calls = nonnegative(calls);
                let priced_calls = nonnegative(priced_calls);
                let unpriced_calls = nonnegative(unpriced_calls);
                let cost_usd =
                    (calls > 0 && unpriced_calls == 0 && priced_calls > 0 && cost.is_finite())
                        .then_some(cost);
                totals.insert(
                    session_id,
                    SessionUsageTotals {
                        input_tokens: prompt_tokens
                            .saturating_sub(cached_tokens)
                            .saturating_sub(cache_creation_tokens),
                        output_tokens,
                        prompt_tokens,
                        cached_tokens,
                        cache_creation_tokens,
                        reasoning_tokens: nonnegative(reasoning),
                        total_tokens: prompt_tokens.saturating_add(output_tokens),
                        calls,
                        priced_calls,
                        unpriced_calls,
                        cost_usd,
                    },
                );
            }
            Ok(totals)
        })
    }

    /// Default listing excludes hidden sessions, matching `SessionQuery.include_hidden = False`.
    pub fn list(&self, limit: u32) -> Result<Vec<SessionSummary>, AppError> {
        self.list_filtered(limit, 0, false)
    }

    /// Default page listing excludes hidden sessions.
    pub fn list_page(&self, limit: u32, offset: u32) -> Result<Vec<SessionSummary>, AppError> {
        self.list_filtered(limit, offset, false)
    }

    /// Bounded listing with explicit hidden-session visibility. `include_hidden = true` mirrors
    /// `SessionQuery.include_hidden = True`; hidden rows always remain fetchable by id.
    pub fn list_filtered(
        &self,
        limit: u32,
        offset: u32,
        include_hidden: bool,
    ) -> Result<Vec<SessionSummary>, AppError> {
        self.list_filtered_by_archived(limit, offset, include_hidden, false)
    }

    /// Archived-only recovery listing (Oracle `SessionQuery.archived_only = True`). Hidden rows
    /// are always included: this view exists so archived hidden sessions stay reachable even
    /// when normal listings exclude them (#90946).
    pub fn list_archived_only(
        &self,
        limit: u32,
        offset: u32,
    ) -> Result<Vec<SessionSummary>, AppError> {
        self.list_filtered_by_archived(limit, offset, false, true)
    }

    fn list_filtered_by_archived(
        &self,
        limit: u32,
        offset: u32,
        include_hidden: bool,
        archived_only: bool,
    ) -> Result<Vec<SessionSummary>, AppError> {
        self.read_transaction(|connection| {
            let mut statement = connection.prepare(
                "SELECT s.id, s.profile, s.model, s.title, s.started_at, s.ended_at,
                        s.end_reason, s.archived,
                        EXISTS (SELECT 1 FROM state_meta AS hidden_meta
                                WHERE hidden_meta.key = 'session_hidden:' || s.id
                                  AND hidden_meta.value = '1') AS hidden,
                        COUNT(m.id),
                        MAX(CASE WHEN m.created_at > s.started_at
                                 THEN m.created_at ELSE s.started_at END) AS last_active_at
                 FROM sessions AS s
                 LEFT JOIN messages AS m ON m.session_id = s.id
                 WHERE (?3 OR ?4 OR NOT EXISTS (
                     SELECT 1 FROM state_meta AS hidden_meta
                     WHERE hidden_meta.key = 'session_hidden:' || s.id
                       AND hidden_meta.value = '1'))
                   AND (NOT ?4 OR s.archived = 1)
                 GROUP BY s.id, s.profile, s.model, s.title, s.started_at, s.ended_at,
                          s.end_reason, s.archived
                 ORDER BY last_active_at DESC, s.started_at DESC, s.id DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement.query_map(
                params![limit, offset, include_hidden, archived_only],
                session_summary_from_row,
            )?;
            rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
        })
    }

    /// Count every stored session, including hidden rows. Mirrors Oracle v1.0.7
    /// `SessionCountQuery` (`include_hidden = True` by default): storage and usage totals stay
    /// inclusive while paired listings opt out of hidden rows.
    pub fn count_sessions(&self) -> Result<i64, AppError> {
        self.count_sessions_filtered(true, false)
    }

    /// Count sessions with the same visibility predicates as [`Self::list_filtered`] and
    /// [`Self::list_archived_only`]. `archived_only` restricts to archived rows and always
    /// includes hidden rows; otherwise hidden rows require `include_hidden`.
    pub fn count_sessions_filtered(
        &self,
        include_hidden: bool,
        archived_only: bool,
    ) -> Result<i64, AppError> {
        self.read_transaction(|connection| {
            connection
                .query_row(
                    "SELECT COUNT(*)
                     FROM sessions AS s
                     WHERE (?1 OR ?2 OR NOT EXISTS (
                         SELECT 1 FROM state_meta AS hidden_meta
                         WHERE hidden_meta.key = 'session_hidden:' || s.id
                           AND hidden_meta.value = '1'))
                       AND (NOT ?2 OR s.archived = 1)",
                    params![include_hidden, archived_only],
                    |row| row.get(0),
                )
                .map_err(AppError::from)
        })
    }

    /// Set or clear the durable `archived` flag. Returns false when the session does not exist.
    pub fn set_archived(&self, session_id: &str, archived: bool) -> Result<bool, AppError> {
        self.write_transaction(|connection| {
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(false);
            }
            connection.execute(
                "UPDATE sessions SET archived = ?1 WHERE id = ?2",
                params![i64::from(archived), session_id],
            )?;
            Ok(true)
        })
    }

    /// Alias matching the oracle gateway operation name.
    pub fn archive_session(&self, session_id: &str, archived: bool) -> Result<bool, AppError> {
        self.set_archived(session_id, archived)
    }

    /// Set or clear the durable hidden flag. Returns false when the session does not exist.
    /// Hidden sessions stay resumable and deletable by id but are excluded from default listings,
    /// title-conflict checks and empty-session sweeps, matching Oracle `sessions.hidden = 0` filters.
    pub fn set_hidden(&self, session_id: &str, hidden: bool) -> Result<bool, AppError> {
        self.write_transaction(|connection| {
            let exists: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(false);
            }
            let key = format!("{SESSION_HIDDEN_KEY_PREFIX}{session_id}");
            let currently_hidden: bool = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM state_meta WHERE key = ?1 AND value = '1')",
                params![&key],
                |row| row.get(0),
            )?;
            if hidden {
                connection.execute(
                    "INSERT INTO state_meta(key, value) VALUES (?1, '1')
                     ON CONFLICT(key) DO UPDATE SET value = '1'",
                    params![&key],
                )?;
            } else {
                connection.execute("DELETE FROM state_meta WHERE key = ?1", params![&key])?;
            }
            if currently_hidden != hidden {
                bump_session_list_revision(connection, session_id)?;
            }
            Ok(true)
        })
    }

    /// Permanently delete one session and its messages, usage rows, FTS entries and import
    /// provenance in one transaction. Returns false when the session did not exist.
    pub fn delete_session(&self, session_id: &str) -> Result<bool, AppError> {
        let ids = vec![session_id.to_owned()];
        let outcome = self.delete_sessions(&ids)?;
        Ok(outcome.deleted == 1)
    }

    /// Delete several sessions atomically. Duplicate ids are deleted once; missing ids are
    /// reported in `skipped_ids` rather than failing the batch.
    pub fn delete_sessions(
        &self,
        session_ids: &[String],
    ) -> Result<SessionDeleteOutcome, AppError> {
        let mut ordered = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for id in session_ids {
            if seen.insert(id.as_str()) {
                ordered.push(id.as_str());
            }
        }
        let marker_path = self.import_marker_path();
        let (removed_ids, skipped_ids) = self.write_transaction(|connection| {
            let mut removed = Vec::new();
            let mut skipped = Vec::new();
            for id in ordered {
                let present: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                    params![id],
                    |row| row.get(0),
                )?;
                if !present {
                    skipped.push(id.to_owned());
                    continue;
                }
                delete_session_rows(connection, id)?;
                removed.push(id.to_owned());
            }
            if !removed.is_empty() && marker_path.exists() {
                if let Ok(mut marker) = read_import_marker(&marker_path) {
                    let before = marker.imports.len();
                    marker
                        .imports
                        .retain(|entry| !removed.iter().any(|id| id == &entry.session_id));
                    if marker.imports.len() != before {
                        write_import_marker(&marker_path, &marker)?;
                    }
                }
            }
            Ok((removed, skipped))
        })?;
        Ok(SessionDeleteOutcome {
            deleted: removed_ids.len(),
            removed_ids,
            skipped_ids,
        })
    }

    /// Remove a session only when it is ended, unarchived and carries no messages.
    pub fn delete_if_empty(&self, session_id: &str) -> Result<bool, AppError> {
        self.write_transaction(|connection| {
            let eligible: bool = connection.query_row(
                "SELECT EXISTS(
                     SELECT 1 FROM sessions AS s
                     WHERE s.id = ?1 AND s.ended_at IS NOT NULL AND s.archived = 0
                       AND NOT EXISTS (SELECT 1 FROM messages AS m WHERE m.session_id = s.id)
                       AND NOT EXISTS (
                           SELECT 1 FROM state_meta AS hidden_meta
                           WHERE hidden_meta.key = 'session_hidden:' || s.id
                             AND hidden_meta.value = '1')
                 )",
                params![session_id],
                |row| row.get(0),
            )?;
            if !eligible {
                return Ok(false);
            }
            delete_session_rows(connection, session_id)?;
            Ok(true)
        })
    }

    /// Sweep every ended, unarchived session that has no message rows (the oracle's
    /// `_EMPTY_SESSION_WHERE`). Returns the removed ids in stable id order.
    pub fn delete_empty(&self) -> Result<Vec<String>, AppError> {
        self.write_transaction(|connection| delete_empty_in_transaction(connection))
    }

    /// Delete never-active sessions older than `older_than_days`: still open, untitled,
    /// unarchived, with no messages and no activity in the usage ledger. The bounded store
    /// has no `session_key` column, so every stored session is eligible on that axis.
    pub fn prune_never_active(&self, older_than_days: f64, now: i64) -> Result<usize, AppError> {
        if !older_than_days.is_finite() || older_than_days < 0.0 {
            return Err(AppError::InvalidInput(
                "older_than_days must be a non-negative number".to_owned(),
            ));
        }
        let age = (older_than_days * 86_400.0).min(i64::MAX as f64) as i64;
        let cutoff = now.saturating_sub(age);
        self.write_transaction(|connection| prune_never_active_in_transaction(connection, cutoff))
    }

    pub fn read_messages(&self, session_id: &str) -> Result<Vec<SessionMessage>, AppError> {
        self.read_transaction(|connection| read_messages_from(connection, session_id))
    }

    /// Full-text search over this profile's messages. A blank query, or one that sanitizes
    /// to nothing, returns no hits (the oracle contract) instead of reaching FTS5 with an
    /// empty MATCH. `limit == 0` also returns nothing; hits are best-rank first.
    pub fn search_messages(
        &self,
        query: &str,
        limit: u32,
        session_id: Option<&str>,
    ) -> Result<Vec<SessionMessageHit>, AppError> {
        let Some(match_query) = sanitize_search_query(query) else {
            return Ok(Vec::new());
        };
        if limit == 0 {
            return Ok(Vec::new());
        }
        self.read_transaction(|connection| {
            search_messages_from(
                connection,
                &self.profile,
                &match_query,
                i64::from(limit),
                session_id,
            )
        })
    }

    /// The newest non-empty `role` message row of a session, `offset` rows
    /// back. Mirrors the oracle message repository's `latest_row_id`, whose
    /// default read skips rows without text; negative offsets are treated as
    /// zero.
    pub fn latest_message_row(
        &self,
        session_id: &str,
        role: &str,
        offset: i64,
    ) -> Result<Option<i64>, AppError> {
        let offset = offset.max(0);
        self.read_transaction(|connection| {
            connection
                .query_row(
                    "SELECT id FROM messages
                     WHERE session_id = ?1 AND role = ?2 AND content != ''
                     ORDER BY id DESC
                     LIMIT 1 OFFSET ?3",
                    params![session_id, role, offset],
                    |row| row.get::<_, i64>(0),
                )
                .optional()
                .map_err(AppError::from)
        })
    }

    /// The role of a message row in its session, or `None` when the row does
    /// not belong to that session. Mirrors `message_role` in the oracle's
    /// reduced store.
    pub fn message_role(
        &self,
        session_id: &str,
        message_id: i64,
    ) -> Result<Option<String>, AppError> {
        self.read_transaction(|connection| {
            connection
                .query_row(
                    "SELECT role FROM messages WHERE id = ?1 AND session_id = ?2",
                    params![message_id, session_id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(AppError::from)
        })
    }

    pub fn resume(&self, session_id: &str) -> Result<SessionResume, AppError> {
        self.read_transaction(|connection| {
            let session = query_session_summary(connection, session_id)?.ok_or_else(|| {
                AppError::InvalidInput(format!("session not found: {session_id}"))
            })?;
            let messages = read_messages_from(connection, session_id)?;
            Ok(SessionResume { session, messages })
        })
    }

    pub fn resume_session(&self, session_id: &str) -> Result<SessionResume, AppError> {
        self.resume(session_id)
    }

    pub fn end_session(&self, session_id: &str, reason: &str) -> Result<bool, AppError> {
        self.end_session_at(session_id, reason, now_seconds())
    }

    pub fn end_session_at(
        &self,
        session_id: &str,
        reason: &str,
        ended_at: i64,
    ) -> Result<bool, AppError> {
        if reason.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "session end reason must not be empty".to_owned(),
            ));
        }
        // Ending a session does not touch its message rows, so message_fts remains in sync:
        // the index is only ever mutated by append and prune, both inside their write
        // transaction. Search keeps returning the rows of an ended session.
        self.write_transaction(|connection| {
            let changed = connection.execute(
                "UPDATE sessions
                 SET ended_at = ?1, end_reason = ?2
                 WHERE id = ?3 AND ended_at IS NULL",
                params![ended_at, reason, session_id],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn end(&self, session_id: &str, reason: &str) -> Result<(), AppError> {
        self.end_session(session_id, reason).map(|_| ())
    }

    pub fn reopen_session(&self, session_id: &str) -> Result<bool, AppError> {
        self.write_transaction(|connection| {
            let changed = connection.execute(
                "UPDATE sessions
                 SET ended_at = NULL, end_reason = NULL
                 WHERE id = ?1 AND ended_at IS NOT NULL",
                params![session_id],
            )?;
            Ok(changed == 1)
        })
    }

    pub fn reopen(&self, session_id: &str) -> Result<(), AppError> {
        self.reopen_session(session_id).map(|_| ())
    }

    pub fn get(&self, session_id: &str) -> Result<Option<SessionSummary>, AppError> {
        self.read_transaction(|connection| query_session_summary(connection, session_id))
    }

    /// Apply age and total-size caps. Only ended sessions outside the protected newest set
    /// are eligible; the FTS rows of removed sessions are deleted in the same transaction,
    /// and every message row comes back through the schema's cascade. Returns the exact ids,
    /// message count and logical transcript bytes removed.
    pub fn prune(&self, retention: RetentionPolicy) -> Result<PruneReport, AppError> {
        self.prune_at(retention, now_seconds())
    }

    /// Deterministic clock seam for tests and callers replaying a maintenance pass.
    pub fn prune_at(&self, retention: RetentionPolicy, now: i64) -> Result<PruneReport, AppError> {
        if retention.max_age_seconds.is_some_and(|age| age < 0) {
            return Err(AppError::InvalidInput(
                "retention max_age_seconds must not be negative".to_owned(),
            ));
        }
        if retention.max_total_bytes.is_some_and(|bytes| bytes < 0) {
            return Err(AppError::InvalidInput(
                "retention max_total_bytes must not be negative".to_owned(),
            ));
        }
        let mut report =
            self.write_transaction(|connection| prune_in_transaction(connection, retention, now))?;
        if retention.vacuum {
            match self.connection.execute_batch("VACUUM") {
                Ok(()) => report.vacuumed = true,
                Err(error) if sqlite_lock_error(&error) && !report.removed_ids.is_empty() => {
                    // Committed deletions stay committed; the next pass retries final cleanup.
                    report.incomplete = true;
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(report)
    }

    /// Render one session's transcript. The output is a pure function of the stored rows:
    /// no wall-clock export time, no locale-dependent formatting and no random nonce, so
    /// repeated exports and golden files compare byte for byte.
    pub fn export_session(
        &self,
        session_id: &str,
        format: ExportFormat,
    ) -> Result<String, AppError> {
        let resume = self.resume(session_id)?;
        Ok(match format {
            ExportFormat::Markdown => render_markdown_export(&resume),
            ExportFormat::Html => render_html_export(&resume),
        })
    }

    /// Deterministic JSON transcript: the interchange format [`Self::import_session_json`]
    /// reads back without losing tool-call ids or session lifecycle fields.
    pub fn export_session_json(&self, session_id: &str) -> Result<String, AppError> {
        let resume = self.resume(session_id)?;
        let messages: Vec<Value> = resume
            .messages
            .iter()
            .map(|message| {
                json!({
                    "role": message.role,
                    "content": message.content,
                    "created_at": message.created_at,
                    "tool_name": message.tool_name,
                    "tool_call_id": message.tool_call_id,
                    "tool_calls": message.tool_calls,
                })
            })
            .collect();
        let transcript = json!({
            "format": JSON_EXPORT_FORMAT,
            "exporter": "hermes-agent-rs",
            "profile": resume.session.profile,
            "session": {
                "id": resume.session.id,
                "profile": resume.session.profile,
                "model": resume.session.model,
                "title": resume.session.title,
                "started_at": resume.session.started_at,
                "ended_at": resume.session.ended_at,
                "end_reason": resume.session.end_reason,
                "message_count": resume.session.message_count,
            },
            "messages": messages,
        });
        let mut text = serde_json::to_string_pretty(&transcript).map_err(|error| {
            AppError::InvalidInput(format!("cannot render session JSON: {error}"))
        })?;
        text.push('\n');
        Ok(text)
    }

    /// Import one JSON transcript (this store's [`Self::export_session_json`], or an upstream
    /// `sessions export --format jsonl` session object). Validation is complete before the
    /// write transaction, and an identical existing session is reported instead of duplicated.
    pub fn import_session_json(&self, text: &str) -> Result<ImportResult, AppError> {
        check_import_size(text)?;
        let value: Value = serde_json::from_str(text).map_err(|error| {
            AppError::InvalidInput(format!("invalid session import JSON: {error}"))
        })?;
        let value = match value {
            Value::Array(mut entries) => {
                if entries.len() != 1 {
                    return Err(AppError::InvalidInput(
                        "session import JSON must contain exactly one session".to_owned(),
                    ));
                }
                entries.remove(0)
            }
            other => other,
        };
        let root = value.as_object().ok_or_else(|| {
            AppError::InvalidInput("session import JSON must be an object".to_owned())
        })?;
        let (session, messages_value) = match root.get("session") {
            Some(Value::Object(session)) => (
                session,
                root.get("messages").or_else(|| session.get("messages")),
            ),
            Some(_) => {
                return Err(AppError::InvalidInput(
                    "session import `session` must be an object".to_owned(),
                ))
            }
            None => (root, root.get("messages")),
        };
        if let Some(format) = root
            .get("format")
            .or_else(|| session.get("format"))
            .and_then(Value::as_str)
        {
            if format != JSON_EXPORT_FORMAT && format != "json" && format != "jsonl" {
                return Err(AppError::InvalidInput(format!(
                    "unsupported session import format: {format:?}"
                )));
            }
        }
        let session_profile = value_string(
            session
                .get("profile")
                .or_else(|| session.get("profile_name")),
            "profile",
        )?;
        let root_profile = value_string(root.get("profile"), "profile")?;
        if let (Some(session_profile), Some(root_profile)) = (&session_profile, &root_profile) {
            if session_profile != root_profile {
                return Err(AppError::InvalidInput(format!(
                    "session import names conflicting profiles: {session_profile:?} and {root_profile:?}"
                )));
            }
        }
        let exported_profile = session_profile.or(root_profile);
        let exporter = value_string(
            root.get("exporter").or_else(|| session.get("exporter")),
            "exporter",
        )?
        .unwrap_or_else(|| "json".to_owned());
        let id = value_string(
            session
                .get("id")
                .or_else(|| session.get("session_id"))
                .or_else(|| root.get("session_id")),
            "id",
        )?
        .ok_or_else(|| AppError::InvalidInput("session import is missing id".to_owned()))?;
        let title = value_string(session.get("title"), "title")?;
        let model = value_string(session.get("model"), "model")?.unwrap_or_default();
        let started_at = import_timestamp(
            session
                .get("started_at")
                .or_else(|| session.get("created_at"))
                .or_else(|| session.get("started")),
            "started_at",
        )?
        .unwrap_or_else(now_seconds);
        let ended_at = import_timestamp(session.get("ended_at"), "ended_at")?;
        let end_reason = if ended_at.is_some() {
            value_string(session.get("end_reason"), "end_reason")?
        } else {
            None
        };
        let messages_value = messages_value.ok_or_else(|| {
            AppError::InvalidInput("session import is missing messages".to_owned())
        })?;
        let messages = messages_value.as_array().ok_or_else(|| {
            AppError::InvalidInput("session import messages must be an array".to_owned())
        })?;
        let header_count = session
            .get("message_count")
            .or_else(|| root.get("message_count"))
            .and_then(Value::as_i64);
        let mut imported = Vec::with_capacity(messages.len());
        let mut skipped_system = 0usize;
        for (index, message) in messages.iter().enumerate() {
            let message = message.as_object().ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "session import messages[{index}] must be an object"
                ))
            })?;
            let role = value_string(message.get("role"), &format!("messages[{index}].role"))?
                .ok_or_else(|| {
                    AppError::InvalidInput(format!(
                        "session import messages[{index}].role is required"
                    ))
                })?;
            if matches!(role.as_str(), "system" | "developer") {
                // The fixed schema stores conversation roles only; foreign harness prompts are
                // not part of the transcript a resumed conversation renders.
                skipped_system += 1;
                continue;
            }
            let content = imported_content(message.get("content").unwrap_or(&Value::Null));
            let created_at = import_timestamp(
                message
                    .get("created_at")
                    .or_else(|| message.get("timestamp")),
                &format!("messages[{index}].created_at"),
            )?
            .unwrap_or(0);
            let tool_name = value_string(
                message.get("tool_name").or_else(|| message.get("name")),
                &format!("messages[{index}].tool_name"),
            )?;
            let tool_call_id = value_string(
                message.get("tool_call_id"),
                &format!("messages[{index}].tool_call_id"),
            )?;
            let tool_calls = match message.get("tool_calls") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => {
                    Some(serde_json::from_str::<Value>(text).map_err(|error| {
                        AppError::InvalidInput(format!(
                            "session import messages[{index}].tool_calls is not valid JSON: {error}"
                        ))
                    })?)
                }
                Some(value) => Some(value.clone()),
            };
            imported.push(MessageInput {
                role,
                content,
                created_at,
                tool_name,
                tool_call_id,
                tool_calls,
            });
        }
        if let Some(expected) = header_count {
            let parsed = imported.len().saturating_add(skipped_system);
            if expected != parsed as i64 {
                return Err(AppError::InvalidInput(format!(
                    "session import message count mismatch: header says {expected}, parsed {parsed}"
                )));
            }
        }
        self.import_validated(ImportedSession {
            id,
            title,
            model,
            started_at,
            ended_at,
            end_reason,
            messages: finish_imported_messages(imported)?,
            source: "json".to_owned(),
            exporter,
            profile: exported_profile,
        })
    }

    /// Import a Markdown session export (this store's [`Self::export_session`] or the upstream
    /// `session_export_md` renderer). The export checksum is verified when the file carries one.
    pub fn import_session_markdown(&self, text: &str) -> Result<ImportResult, AppError> {
        check_import_size(text)?;
        let import = parse_markdown_export(text)?;
        self.import_validated(import)
    }

    /// Import an already-normalized conversation (used by foreign-session imports). Validation
    /// and provenance use the same bounded path as the JSON/Markdown importers.
    pub fn import_session_messages(
        &self,
        id: &str,
        title: Option<&str>,
        model: &str,
        messages: Vec<MessageInput>,
        source: &str,
        exporter: &str,
    ) -> Result<ImportResult, AppError> {
        let import = ImportedSession {
            id: id.to_owned(),
            title: title.map(str::to_owned),
            model: model.to_owned(),
            started_at: now_seconds(),
            ended_at: None,
            end_reason: None,
            messages: finish_imported_messages(messages)?,
            source: source.to_owned(),
            exporter: exporter.to_owned(),
            profile: Some(self.profile.clone()),
        };
        self.import_validated(import)
    }

    /// Rekey `sessions.profile` and import provenance after a profile rename. Candidate rows live
    /// in the renamed profile's own store, so the rewrite is a single bounded transaction and is
    /// idempotent (a second call changes zero rows).
    pub fn rekey_profile_identity(&self, old_name: &str, new_name: &str) -> Result<u64, AppError> {
        let old_name = old_name.trim();
        let new_name = new_name.trim();
        if old_name.is_empty() || new_name.is_empty() || old_name == new_name {
            return Ok(0);
        }
        let changed = self.write_transaction(|connection| {
            let count = connection.execute(
                "UPDATE sessions SET profile = ?1 WHERE profile = ?2",
                params![new_name, old_name],
            )?;
            Ok(count as u64)
        })?;
        let marker_path = self.import_marker_path();
        if let Ok(mut marker) = read_import_marker(&marker_path) {
            let mut marker_changed = false;
            for provenance in &mut marker.imports {
                if provenance.profile.as_deref() == Some(old_name) {
                    provenance.profile = Some(new_name.to_owned());
                    marker_changed = true;
                }
            }
            if marker_changed {
                write_import_marker(&marker_path, &marker)?;
            }
        }
        Ok(changed)
    }

    /// Delete durable session rows whose `profile` identity still names a deleted profile. Used
    /// by `profile delete` / `profile purge-identity` to settle identity after a delete.
    pub fn purge_profile_identity_rows(&self, profile_name: &str) -> Result<u64, AppError> {
        let profile_name = profile_name.trim();
        if profile_name.is_empty() {
            return Ok(0);
        }
        let changed = self.write_transaction(|connection| {
            let count = connection.execute(
                "DELETE FROM sessions WHERE profile = ?1",
                params![profile_name],
            )?;
            Ok(count as u64)
        })?;
        Ok(changed)
    }

    /// The provenance marker written when `session_id` was imported, if it still exists.
    pub fn import_provenance(
        &self,
        session_id: &str,
    ) -> Result<Option<ImportProvenance>, AppError> {
        let exists = self.read_transaction(|connection| {
            let present: i64 = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![session_id],
                |row| row.get(0),
            )?;
            Ok(present != 0)
        })?;
        if !exists {
            return Ok(None);
        }
        let marker = read_import_marker(&self.import_marker_path())?;
        Ok(marker
            .imports
            .into_iter()
            .find(|provenance| provenance.session_id == session_id))
    }

    /// What the store holds now and the configured byte cap. `db_bytes` counts the main file
    /// and its WAL sidecar.
    pub fn storage_report(&self) -> Result<StorageReport, AppError> {
        let (sessions, messages): (i64, i64) = self.read_transaction(|connection| {
            let sessions =
                connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
            let messages =
                connection.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
            Ok((sessions, messages))
        })?;
        Ok(StorageReport {
            db_bytes: database_bytes(&self.state_path),
            sessions: nonnegative(sessions),
            messages: nonnegative(messages),
            limit_bytes: self.limits.max_total_bytes,
        })
    }

    fn import_marker_path(&self) -> PathBuf {
        with_suffix(&self.state_path, ".imports.json")
    }

    fn import_validated(&self, import: ImportedSession) -> Result<ImportResult, AppError> {
        if let Some(profile) = import.profile.as_deref() {
            if !profile.is_empty() && profile != self.profile {
                return Err(AppError::InvalidInput(format!(
                    "cannot import session from profile {profile:?} into profile {:?}",
                    self.profile
                )));
            }
        }
        validate_import_session_id(&import.id)?;
        if import.messages.len() > MAX_IMPORT_MESSAGES {
            return Err(AppError::InvalidInput(format!(
                "session import exceeds the per-session message limit of {MAX_IMPORT_MESSAGES}"
            )));
        }
        let title = sanitize_title(import.title.as_deref())?;
        for message in &import.messages {
            prepare_message(message)?;
        }
        let provenance = ImportProvenance {
            session_id: import.id.clone(),
            source: import.source,
            exporter: import.exporter,
            original_id: import.id.clone(),
            profile: import.profile,
            imported_at: now_seconds(),
        };
        let marker_path = self.import_marker_path();
        let max_sessions = self.limits.max_sessions;
        let profile = self.profile.clone();
        let id = import.id;
        let model = import.model;
        let started_at = import.started_at;
        let ended_at = import.ended_at;
        let end_reason = import.end_reason;
        let messages = import.messages;
        self.write_transaction(|connection| {
            let present: i64 = connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)",
                params![&id],
                |row| row.get(0),
            )?;
            if present != 0 {
                if existing_transcript_matches(connection, &id, &messages)? {
                    let marker = read_import_marker(&marker_path)?;
                    let provenance = marker
                        .imports
                        .into_iter()
                        .find(|entry| entry.session_id == id);
                    return Ok(ImportResult {
                        session_id: id.clone(),
                        imported: false,
                        messages: messages.len(),
                        provenance,
                    });
                }
                return Err(AppError::InvalidInput(format!(
                    "session already exists with a different transcript: {id}"
                )));
            }
            enforce_session_capacity(connection, max_sessions)?;
            connection.execute(
                "INSERT INTO sessions (id, profile, model, title, started_at, ended_at, end_reason)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &id,
                    &profile,
                    &model,
                    title.as_deref(),
                    started_at,
                    ended_at,
                    end_reason.as_deref()
                ],
            )?;
            claim_title(connection, &id, title.as_deref())?;
            for message in &messages {
                insert_imported_message(connection, &id, message)?;
            }
            let mut marker = read_import_marker(&marker_path)?;
            marker.imports.retain(|entry| entry.session_id != id);
            marker.imports.push(provenance.clone());
            marker
                .imports
                .sort_by(|left, right| left.session_id.cmp(&right.session_id));
            write_import_marker(&marker_path, &marker)?;
            Ok(ImportResult {
                session_id: id.clone(),
                imported: true,
                messages: messages.len(),
                provenance: Some(provenance),
            })
        })
    }

    fn write_transaction<T, F>(&self, operation: F) -> Result<T, AppError>
    where
        F: FnOnce(&Connection) -> Result<T, AppError>,
    {
        if let Err(error) = self.connection.execute_batch("BEGIN IMMEDIATE") {
            return Err(self.map_write_error(error));
        }
        match operation(&self.connection) {
            Ok(value) => {
                // A WAL write creates its sidecars (umask permissions) inside this transaction.
                // Tighten them before commit so a transcript is never exposed by a committed
                // row; a permission failure rolls the write back instead of leaking it.
                if let Err(error) = self.ensure_sidecars_private() {
                    let _ = self.connection.execute_batch("ROLLBACK");
                    return Err(error);
                }
                match self.connection.execute_batch("COMMIT") {
                    Ok(()) => Ok(value),
                    Err(error) => {
                        let _ = self.connection.execute_batch("ROLLBACK");
                        let error = self.map_write_error(error);
                        self.discard_wal_residue(&error);
                        Err(error)
                    }
                }
            }
            Err(error) => {
                let _ = self.connection.execute_batch("ROLLBACK");
                let error = self.map_app_write_error(error);
                self.discard_wal_residue(&error);
                Err(error)
            }
        }
    }

    fn ensure_sidecars_private(&self) -> Result<(), AppError> {
        if self.sidecars_private.load(Ordering::Relaxed) {
            return Ok(());
        }
        if ensure_private_sqlite_sidecars(&self.state_path)? {
            self.sidecars_private.store(true, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Translate SQLITE_FULL into the configured cap when a cap caused it. With no cap, a full
    /// disk is a real filesystem failure and keeps SQLite's error.
    fn map_write_error(&self, error: rusqlite::Error) -> AppError {
        if is_disk_full(&error) {
            // Oracle `_backend.translated`: a real DiskFull frees the emergency reserve so the
            // process can still log, clean up and answer instead of dying unable to write.
            release_reserve_on_disk_full(&self.state_path);
        }
        match (is_disk_full(&error), self.limits.max_total_bytes) {
            (true, Some(limit)) => AppError::InvalidInput(storage_limit_message(
                limit,
                database_bytes(&self.state_path),
            )),
            _ => error.into(),
        }
    }

    fn map_app_write_error(&self, error: AppError) -> AppError {
        match error {
            AppError::Persistence(error) => self.map_write_error(error),
            other => other,
        }
    }

    /// A failed write must not leave WAL frames that turn the cap into a residue: the rollback
    /// already discarded the transaction; truncate the log so the next open starts from the
    /// committed database image.
    fn discard_wal_residue(&self, error: &AppError) {
        let full = match error {
            AppError::InvalidInput(message) => message.starts_with("storage limit reached:"),
            _ => false,
        };
        if full {
            let _ = self
                .connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)");
        }
    }

    fn read_transaction<T, F>(&self, operation: F) -> Result<T, AppError>
    where
        F: FnOnce(&Connection) -> Result<T, AppError>,
    {
        self.connection.execute_batch("BEGIN")?;
        match operation(&self.connection) {
            Ok(value) => match self.connection.execute_batch("COMMIT") {
                Ok(()) => Ok(value),
                Err(error) => {
                    let _ = self.connection.execute_batch("ROLLBACK");
                    Err(error.into())
                }
            },
            Err(error) => {
                let _ = self.connection.execute_batch("ROLLBACK");
                Err(error)
            }
        }
    }

    /// Returns `(revision, journal_row_count)` when this profile has the sessions-list
    /// revision state, or `None` for a pre-v7 store that must fall back to scanning.
    pub fn session_projection_revision(&self) -> Result<Option<(i64, i64)>, AppError> {
        session_projection_revision(&self.connection)
    }

    /// Session IDs changed after `since` up to `revision`, or `None` when the caller's
    /// cursor is older than the bounded journal and needs a full resync.
    pub fn journaled_session_ids(
        &self,
        since: i64,
        revision: i64,
    ) -> Result<Option<Vec<String>>, AppError> {
        journaled_session_ids(&self.connection, since, revision)
    }
}

/// Mirror the sessions-list revision trigger for state stored outside the `sessions` table
/// (hidden visibility), so cursors observe the change and invalidate cached listings.
fn bump_session_list_revision(connection: &Connection, session_id: &str) -> Result<(), AppError> {
    connection.execute(
        "INSERT INTO state_meta(key, value) VALUES (?1, '1')
         ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        params![SESSION_LIST_REVISION_KEY],
    )?;
    connection.execute(
        "INSERT OR REPLACE INTO sessions_change_journal(revision, session_id)
         VALUES ((SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = ?1), ?2)",
        params![SESSION_LIST_REVISION_KEY, session_id],
    )?;
    connection.execute(
        "DELETE FROM sessions_change_journal
         WHERE revision <= (SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = ?1) - ?2
            OR revision > (SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = ?1)",
        params![SESSION_LIST_REVISION_KEY, SESSION_CHANGE_JOURNAL_ROWS],
    )?;
    Ok(())
}

fn session_projection_revision(connection: &Connection) -> Result<Option<(i64, i64)>, AppError> {
    let tables = user_tables(connection)?;
    if !table_exists(&tables, "state_meta") || !table_exists(&tables, "sessions_change_journal") {
        return Ok(None);
    }
    // Oracle `_journal_revision`: an older build or interrupted trigger replacement leaves
    // no trustworthy revision because bumps may go unjournaled.
    let mut names = vec!["sessions_change_journal".to_owned()];
    names.extend(
        SESSION_JOURNAL_TRIGGER_NAMES
            .iter()
            .map(|name| (*name).to_owned()),
    );
    let placeholders = vec!["?"; names.len()].join(", ");
    let found: i64 = connection.query_row(
        &format!("SELECT COUNT(*) FROM sqlite_master WHERE name IN ({placeholders})"),
        rusqlite::params_from_iter(names.iter()),
        |row| row.get(0),
    )?;
    if found != names.len() as i64 {
        return Ok(None);
    }
    let revision: i64 = connection
        .query_row(
            "SELECT CAST(value AS INTEGER) FROM state_meta WHERE key = ?1",
            params![SESSION_LIST_REVISION_KEY],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .unwrap_or(0);
    let changes: i64 =
        connection.query_row("SELECT COUNT(*) FROM sessions_change_journal", [], |row| {
            row.get(0)
        })?;
    Ok(Some((revision, changes)))
}

fn journaled_session_ids(
    connection: &Connection,
    since: i64,
    revision: i64,
) -> Result<Option<Vec<String>>, AppError> {
    let tables = user_tables(connection)?;
    if !table_exists(&tables, "state_meta") || !table_exists(&tables, "sessions_change_journal") {
        return Ok(None);
    }
    if since < 0 || since > revision {
        return Ok(None);
    }
    let mut statement = connection.prepare(
        "SELECT session_id FROM sessions_change_journal
         WHERE revision > ?1 AND revision <= ?2
         ORDER BY revision",
    )?;
    let rows = statement.query_map(params![since, revision], |row| row.get(0))?;
    let mut ids: Vec<String> = Vec::new();
    for row in rows {
        let id: String = row?;
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    // Oracle `_journaled_ids`: every bump in the span must still have its journal row.
    let rows = connection.query_row(
        "SELECT COUNT(*) FROM sessions_change_journal WHERE revision > ?1 AND revision <= ?2",
        params![since, revision],
        |row| row.get::<_, i64>(0),
    )?;
    if rows != revision - since {
        return Ok(None);
    }
    Ok(Some(ids))
}

fn sql_count(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn nonnegative(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

/// Fold one provider call into the session ledger. The caller's transaction also carries the
/// transcript rows for that call.
fn apply_usage(
    connection: &Connection,
    session_id: &str,
    usage: &UsageRecord,
) -> Result<(), AppError> {
    let priced = i64::from(usage.cost_usd.is_some());
    let unpriced = 1 - priced;
    let cost = usage
        .cost_usd
        .filter(|cost| cost.is_finite())
        .unwrap_or(0.0);
    connection.execute(
        "INSERT INTO usage
             (session_id, prompt_tokens, completion_tokens, cached_tokens,
              cache_creation_tokens, reasoning_tokens, calls, priced_calls,
              unpriced_calls, cost_usd)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9)
         ON CONFLICT(session_id) DO UPDATE SET
             prompt_tokens = usage.prompt_tokens + excluded.prompt_tokens,
             completion_tokens = usage.completion_tokens + excluded.completion_tokens,
             cached_tokens = usage.cached_tokens + excluded.cached_tokens,
             cache_creation_tokens = usage.cache_creation_tokens + excluded.cache_creation_tokens,
             reasoning_tokens = usage.reasoning_tokens + excluded.reasoning_tokens,
             calls = usage.calls + 1,
             priced_calls = usage.priced_calls + excluded.priced_calls,
             unpriced_calls = usage.unpriced_calls + excluded.unpriced_calls,
             cost_usd = usage.cost_usd + excluded.cost_usd",
        params![
            session_id,
            sql_count(usage.prompt_tokens),
            sql_count(usage.completion_tokens),
            sql_count(usage.cached_tokens),
            sql_count(usage.cache_creation_tokens),
            sql_count(usage.reasoning_tokens),
            priced,
            unpriced,
            cost,
        ],
    )?;
    Ok(())
}

fn read_messages_from(
    connection: &Connection,
    session_id: &str,
) -> Result<Vec<SessionMessage>, AppError> {
    let mut statement = connection.prepare(
        "SELECT id, session_id, role, content, created_at, tool_name, tool_call_id, tool_calls
         FROM messages
         WHERE session_id = ?1
         ORDER BY id ASC",
    )?;
    let rows = statement.query_map(params![session_id], |row| {
        let tool_calls: Option<String> = row.get(7)?;
        let tool_calls = tool_calls
            .map(|value| {
                serde_json::from_str(&value).map_err(|error| {
                    rusqlite::Error::FromSqlConversionFailure(
                        7,
                        rusqlite::types::Type::Text,
                        Box::new(error),
                    )
                })
            })
            .transpose()?;
        Ok(SessionMessage {
            id: row.get(0)?,
            session_id: row.get(1)?,
            role: row.get(2)?,
            content: row.get(3)?,
            created_at: row.get(4)?,
            tool_name: row.get(5)?,
            tool_call_id: row.get(6)?,
            tool_calls,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
}

/// Oracle `_sanitize_fts5_query`: bound the text, keep balanced quoted phrases, turn every
/// FTS5 special character outside a phrase into whitespace, collapse repeated `*`, drop a
/// leading `*`, drop one dangling boolean operator at either end, and quote a term joined by
/// `.`, `_` or `-` so FTS5 reads it as one phrase instead of a NOT/column expression.
/// `None` means the text is blank after sanitizing; the caller returns no hits and never
/// sends an empty MATCH (which FTS5 rejects).
fn sanitize_search_query(query: &str) -> Option<String> {
    let capped: Vec<char> = query.chars().take(MAX_SEARCH_QUERY_CHARS).collect();
    let mut units: Vec<String> = Vec::new();
    let mut index = 0;
    while index < capped.len() {
        if capped[index] == '"' {
            let start = index + 1;
            let mut end = start;
            while end < capped.len() && capped[end] != '"' {
                end += 1;
            }
            if end < capped.len() {
                let phrase: String = capped[start..end].iter().collect();
                let phrase = phrase.trim();
                if !phrase.is_empty() {
                    units.push(format!("\"{phrase}\""));
                }
                index = end + 1;
            } else {
                // A stray quote is whitespace, not a syntax error.
                index += 1;
            }
            continue;
        }
        let start = index;
        while index < capped.len() && capped[index] != '"' {
            index += 1;
        }
        let run: String = capped[start..index].iter().collect();
        push_plain_search_units(&run, &mut units);
    }
    // The oracle drops one leading and one trailing operator word, case-insensitively.
    if units
        .first()
        .is_some_and(|unit| is_search_operator_word(unit))
    {
        units.remove(0);
    }
    if units
        .last()
        .is_some_and(|unit| is_search_operator_word(unit))
    {
        units.pop();
    }
    if units.is_empty() {
        None
    } else {
        Some(units.join(" "))
    }
}

fn is_search_operator_word(word: &str) -> bool {
    word.eq_ignore_ascii_case("AND")
        || word.eq_ignore_ascii_case("OR")
        || word.eq_ignore_ascii_case("NOT")
}

fn is_fts5_special_character(character: char) -> bool {
    matches!(
        character,
        '+' | '{'
            | '}'
            | '('
            | ')'
            | ':'
            | '"'
            | '^'
            | '@'
            | '/'
            | '#'
            | '&'
            | '|'
            | '~'
            | '['
            | ']'
            | '<'
            | '>'
            | ','
            | ';'
            | '!'
            | '?'
            | '$'
            | '='
            | '\\'
            | '\''
    )
}

fn push_plain_search_units(run: &str, units: &mut Vec<String>) {
    let mut cleaned = String::with_capacity(run.len());
    for character in run.chars() {
        // `%` is a LIKE wildcard in the oracle's fallback routes; FTS5 treats it as junk.
        if is_fts5_special_character(character) || character == '%' || character.is_control() {
            cleaned.push(' ');
        } else {
            cleaned.push(character);
        }
    }
    for raw in cleaned.split_whitespace() {
        let mut collapsed = String::with_capacity(raw.len());
        let mut previous_star = false;
        for character in raw.chars() {
            if character == '*' {
                if !previous_star {
                    collapsed.push(character);
                }
                previous_star = true;
            } else {
                previous_star = false;
                collapsed.push(character);
            }
        }
        let token = collapsed.trim_start_matches('*');
        if token.is_empty() {
            continue;
        }
        if token == "AND" || token == "OR" || token == "NOT" {
            units.push(token.to_owned());
        } else {
            units.push(quote_compound_search_term(token));
        }
    }
}

fn quote_compound_search_term(token: &str) -> String {
    let core = token.trim_end_matches('*');
    let stars = &token[core.len()..];
    let mut characters = core.chars();
    let starts_with_word = characters
        .next()
        .is_some_and(|character| character.is_alphanumeric());
    let has_separator = core
        .chars()
        .any(|character| character == '.' || character == '_' || character == '-');
    let only_word_separators = core.chars().all(|character| {
        character.is_alphanumeric() || character == '.' || character == '_' || character == '-'
    });
    if starts_with_word && has_separator && only_word_separators {
        format!("\"{core}\"{stars}")
    } else {
        token.to_owned()
    }
}

fn is_fts_query_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(_, Some(message))
            if message.contains("fts5: syntax error")
                || message.contains("unknown special query")
                || message.contains("unterminated string")
    )
}

fn search_messages_from(
    connection: &Connection,
    profile: &str,
    match_query: &str,
    limit: i64,
    session_id: Option<&str>,
) -> Result<Vec<SessionMessageHit>, AppError> {
    let mut statement = connection.prepare(
        "SELECT m.id, m.session_id, m.role, m.content, m.created_at,
                s.title, s.model, s.started_at, s.profile,
                snippet(message_fts, 0, '>>>', '<<<', '...', 32),
                bm25(message_fts)
         FROM message_fts
         JOIN messages AS m ON m.id = message_fts.rowid
         JOIN sessions AS s ON s.id = m.session_id
         WHERE message_fts MATCH ?1
           AND s.profile = ?2
           AND (?3 IS NULL OR m.session_id = ?3)
         ORDER BY rank, m.created_at DESC, m.id DESC
         LIMIT ?4",
    )?;
    let rows = statement.query_map(params![match_query, profile, session_id, limit], |row| {
        Ok(SessionMessageHit {
            message_id: row.get(0)?,
            session_id: row.get(1)?,
            role: row.get(2)?,
            content: row.get(3)?,
            created_at: row.get(4)?,
            title: row.get(5)?,
            model: row.get(6)?,
            session_started_at: row.get(7)?,
            session_profile: row.get(8)?,
            snippet: row.get(9)?,
            rank: row.get(10)?,
        })
    })?;
    match rows.collect::<Result<Vec<_>, _>>() {
        Ok(hits) => Ok(hits),
        // FTS5 rejects some user syntax outright (`a OR NOT b`, an unbalanced phrase after
        // sanitizing). The oracle contract is no matches for that text, never a failed search.
        Err(error) if is_fts_query_error(&error) => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

struct PruneSessionRow {
    id: String,
    ended_at: Option<i64>,
    last_active: i64,
    bytes: i64,
    messages: i64,
}

fn sqlite_lock_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

fn prune_in_transaction(
    connection: &Connection,
    retention: RetentionPolicy,
    now: i64,
) -> Result<PruneReport, AppError> {
    let mut statement = connection.prepare(
        "SELECT s.id, s.ended_at,
                MAX(s.started_at, COALESCE(
                    (SELECT MAX(m.created_at) FROM messages AS m WHERE m.session_id = s.id),
                    s.started_at)),
                COALESCE((
                    SELECT SUM(length(m.content)
                               + length(COALESCE(m.tool_name, ''))
                               + length(COALESCE(m.tool_call_id, ''))
                               + length(COALESCE(m.tool_calls, '')))
                    FROM messages AS m WHERE m.session_id = s.id
                ), 0),
                (SELECT COUNT(*) FROM messages AS m WHERE m.session_id = s.id)
         FROM sessions AS s",
    )?;
    let rows = statement.query_map([], |row| {
        Ok(PruneSessionRow {
            id: row.get(0)?,
            ended_at: row.get(1)?,
            last_active: row.get(2)?,
            bytes: row.get(3)?,
            messages: row.get(4)?,
        })
    })?;
    let mut sessions = rows.collect::<Result<Vec<_>, _>>()?;
    // Oldest recency first, id as the stable tie-break, so a prune pass is reproducible.
    sessions.sort_by(|left, right| {
        left.last_active
            .cmp(&right.last_active)
            .then_with(|| left.id.cmp(&right.id))
    });

    let protected: std::collections::BTreeSet<&str> = sessions
        .iter()
        .rev()
        .take(retention.keep_newest)
        .map(|session| session.id.as_str())
        .collect();
    let total_bytes: i64 = sessions.iter().map(|session| session.bytes).sum();

    let mut selected: Vec<&PruneSessionRow> = Vec::new();
    if let Some(max_age_seconds) = retention.max_age_seconds {
        let cutoff = now.saturating_sub(max_age_seconds);
        for session in &sessions {
            if session.ended_at.is_some()
                && session.last_active < cutoff
                && !protected.contains(session.id.as_str())
            {
                selected.push(session);
            }
        }
    }

    if let Some(max_total_bytes) = retention.max_total_bytes {
        let mut remaining = total_bytes - selected.iter().map(|session| session.bytes).sum::<i64>();
        for session in &sessions {
            if remaining <= max_total_bytes {
                break;
            }
            if session.ended_at.is_none()
                || protected.contains(session.id.as_str())
                || selected.iter().any(|chosen| chosen.id == session.id)
            {
                continue;
            }
            selected.push(session);
            remaining -= session.bytes;
        }
    }

    let mut removed_ids = Vec::with_capacity(selected.len());
    let mut removed_messages = 0i64;
    let mut reclaimed_bytes = 0i64;
    for session in selected {
        delete_session_rows(connection, &session.id)?;
        removed_ids.push(session.id.clone());
        removed_messages += session.messages;
        reclaimed_bytes += session.bytes;
    }
    Ok(PruneReport {
        removed_ids,
        removed_messages,
        reclaimed_bytes,
        vacuumed: false,
        incomplete: false,
    })
}

fn format_export_timestamp(seconds: i64) -> String {
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .map(|timestamp| timestamp.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_else(|| seconds.to_string())
}

fn export_json_scalar(value: Option<&str>) -> String {
    match value {
        Some(value) => serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned()),
        None => "null".to_owned(),
    }
}

fn export_tool_calls(tool_calls: &Value) -> String {
    serde_json::to_string_pretty(tool_calls).unwrap_or_else(|_| tool_calls.to_string())
}

fn export_message_label(message: &SessionMessage) -> String {
    match message.role.as_str() {
        "user" => "User".to_owned(),
        "assistant" => "Assistant".to_owned(),
        "tool" => match message.tool_name.as_deref() {
            Some(name) if !name.is_empty() => format!("Tool - {name}"),
            _ => "Tool".to_owned(),
        },
        other => {
            let mut characters = other.chars();
            match characters.next() {
                Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
                None => "Message".to_owned(),
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct ImportedSession {
    id: String,
    title: Option<String>,
    model: String,
    started_at: i64,
    ended_at: Option<i64>,
    end_reason: Option<String>,
    messages: Vec<MessageInput>,
    source: String,
    exporter: String,
    profile: Option<String>,
}

fn check_import_size(text: &str) -> Result<(), AppError> {
    if text.len() > MAX_IMPORT_BYTES {
        return Err(AppError::InvalidInput(format!(
            "session import exceeds the {MAX_IMPORT_BYTES} byte limit"
        )));
    }
    Ok(())
}

fn value_string(value: Option<&Value>, field: &str) -> Result<Option<String>, AppError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(AppError::InvalidInput(format!(
            "session import {field} must be a string"
        ))),
    }
}

fn import_timestamp(value: Option<&Value>, field: &str) -> Result<Option<i64>, AppError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => number.as_i64().map(Some).ok_or_else(|| {
            AppError::InvalidInput(format!(
                "session import {field} must be an integer timestamp"
            ))
        }),
        Some(Value::String(text)) => parse_timestamp_text(text).map(Some).ok_or_else(|| {
            AppError::InvalidInput(format!(
                "session import {field} is not a supported timestamp: {text:?}"
            ))
        }),
        Some(_) => Err(AppError::InvalidInput(format!(
            "session import {field} must be a timestamp"
        ))),
    }
}

fn parse_timestamp_text(text: &str) -> Option<i64> {
    if let Ok(seconds) = text.parse::<i64>() {
        return Some(seconds);
    }
    if let Ok(timestamp) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(timestamp.timestamp());
    }
    chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%SZ")
        .ok()
        .map(|timestamp| timestamp.and_utc().timestamp())
}

/// JSON transcript content may be a string, an OpenAI content-part array, or a structured
/// value. Structured parts flatten to text the way the upstream foreign-session reader does.
fn imported_content(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .map(imported_content_part)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(object) => object
            .get("text")
            .or_else(|| object.get("content"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default()),
        other => other.to_string(),
    }
}

fn imported_content_part(value: &Value) -> String {
    match value {
        Value::Object(object) => object
            .get("text")
            .or_else(|| object.get("content"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| serde_json::to_string(value).unwrap_or_default()),
        other => imported_content(other),
    }
}

/// A Markdown export carries tool results without their `tool_call_id`. Pair each result with
/// the nearest unmatched assistant call of the same tool name; anything still missing gets a
/// stable synthetic id so the row stays a valid tool row.
fn finish_imported_messages(
    mut messages: Vec<MessageInput>,
) -> Result<Vec<MessageInput>, AppError> {
    let mut used = std::collections::BTreeSet::new();
    for index in 0..messages.len() {
        if messages[index].role != "tool" || messages[index].tool_call_id.is_some() {
            continue;
        }
        let tool_name = messages[index].tool_name.clone().unwrap_or_default();
        let mut pair = None;
        'outer: for previous in (0..index).rev() {
            if messages[previous].role != "assistant" {
                continue;
            }
            let Some(calls) = messages[previous]
                .tool_calls
                .as_ref()
                .and_then(Value::as_array)
            else {
                continue;
            };
            for (call_index, call) in calls.iter().enumerate() {
                if used.contains(&(previous, call_index)) {
                    continue;
                }
                if tool_call_name(call).as_deref() == Some(tool_name.as_str()) {
                    pair = Some((
                        previous,
                        call_index,
                        tool_call_name(call).unwrap_or_default(),
                        tool_call_id(call),
                    ));
                    break 'outer;
                }
            }
        }
        if let Some((previous, call_index, name, id)) = pair {
            used.insert((previous, call_index));
            if messages[index]
                .tool_name
                .as_deref()
                .unwrap_or("")
                .is_empty()
            {
                messages[index].tool_name = Some(name);
            }
            messages[index].tool_call_id = id;
        }
        if messages[index]
            .tool_name
            .as_deref()
            .unwrap_or("")
            .is_empty()
        {
            messages[index].tool_name = Some("tool".to_owned());
        }
        if messages[index].tool_call_id.is_none() {
            messages[index].tool_call_id = Some(format!("imported-tool-{index}"));
        }
    }
    for message in &messages {
        prepare_message(message)?;
    }
    Ok(messages)
}

fn tool_call_name(call: &Value) -> Option<String> {
    call.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn tool_call_id(call: &Value) -> Option<String> {
    call.get("id").and_then(Value::as_str).map(str::to_owned)
}

fn validate_import_session_id(id: &str) -> Result<(), AppError> {
    if id.is_empty() {
        return Err(AppError::InvalidInput(
            "session import id is empty".to_owned(),
        ));
    }
    if id.len() > MAX_IMPORT_SESSION_ID_BYTES {
        return Err(AppError::InvalidInput(format!(
            "session import id exceeds {MAX_IMPORT_SESSION_ID_BYTES} bytes"
        )));
    }
    if id.chars().any(char::is_control) {
        return Err(AppError::InvalidInput(
            "session import id contains control characters".to_owned(),
        ));
    }
    Ok(())
}

fn existing_transcript_matches(
    connection: &Connection,
    session_id: &str,
    messages: &[MessageInput],
) -> Result<bool, AppError> {
    let mut statement = connection.prepare(
        "SELECT role, content, created_at, tool_name, tool_call_id, tool_calls
         FROM messages WHERE session_id = ?1 ORDER BY id ASC",
    )?;
    let mut rows = statement.query(params![session_id])?;
    let mut index = 0usize;
    while let Some(row) = rows.next()? {
        let Some(message) = messages.get(index) else {
            return Ok(false);
        };
        let role: String = row.get(0)?;
        let content: String = row.get(1)?;
        let created_at: i64 = row.get(2)?;
        let tool_name: Option<String> = row.get(3)?;
        let tool_call_id: Option<String> = row.get(4)?;
        let tool_calls: Option<String> = row.get(5)?;
        if role != message.role
            || content != message.content
            || created_at != message.created_at
            || tool_name != message.tool_name
            || tool_call_id != message.tool_call_id
            || tool_calls != prepare_message(message)?
        {
            return Ok(false);
        }
        index += 1;
    }
    Ok(index == messages.len())
}

fn insert_imported_message(
    connection: &Connection,
    session_id: &str,
    message: &MessageInput,
) -> Result<(), AppError> {
    let tool_calls = prepare_message(message)?;
    connection.execute(
        "INSERT INTO messages
             (session_id, role, content, created_at, tool_name, tool_call_id, tool_calls)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            session_id,
            &message.role,
            &message.content,
            message.created_at,
            message.tool_name.as_deref(),
            message.tool_call_id.as_deref(),
            tool_calls.as_deref(),
        ],
    )?;
    connection.execute(
        "INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
         VALUES (?1, ?2, ?3, ?4)",
        params![
            connection.last_insert_rowid(),
            &message.content,
            message.tool_name.as_deref().unwrap_or(""),
            tool_calls.as_deref().unwrap_or(""),
        ],
    )?;
    Ok(())
}

/// Rekey an existing profile home's durable identity if its store is present. Does not create
/// a profile directory: `profile migrate-identity` may be retried after any partial state.
pub fn rekey_profile_identity_home(
    home: &ProfileHome,
    old_name: &str,
    new_name: &str,
) -> Result<u64, AppError> {
    let state_path = home.state_path();
    if !state_path.is_file() {
        return Ok(0);
    }
    let store = SessionStore::open_path(&state_path, &home.name, StorageLimits::default())?;
    store.rekey_profile_identity(old_name, new_name)
}

/// Purge a deleted profile name's durable identity from a store that still exists. Does not
/// create or open a missing profile directory.
pub fn purge_profile_identity_home(
    home: &ProfileHome,
    profile_name: &str,
) -> Result<u64, AppError> {
    let state_path = home.state_path();
    if !state_path.is_file() {
        return Ok(0);
    }
    let store = SessionStore::open_path(&state_path, &home.name, StorageLimits::default())?;
    store.purge_profile_identity_rows(profile_name)
}

fn read_import_marker(path: &Path) -> Result<ImportMarkerFile, AppError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let marker: ImportMarkerFile = serde_json::from_slice(&bytes).map_err(|error| {
                AppError::InvalidInput(format!(
                    "import provenance file is malformed: {}: {error}",
                    path.display()
                ))
            })?;
            if marker.version != IMPORT_MARKER_VERSION {
                return Err(AppError::InvalidInput(format!(
                    "import provenance file has unsupported version {}: {}",
                    marker.version,
                    path.display()
                )));
            }
            Ok(marker)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(ImportMarkerFile {
            version: IMPORT_MARKER_VERSION,
            imports: Vec::new(),
        }),
        Err(error) => Err(error.into()),
    }
}

fn write_import_marker(path: &Path, marker: &ImportMarkerFile) -> Result<(), AppError> {
    let mut bytes = serde_json::to_vec_pretty(marker).map_err(|error| {
        AppError::InvalidInput(format!("cannot encode import provenance: {error}"))
    })?;
    bytes.push(b'\n');
    let temporary = with_suffix(
        path,
        &format!(
            ".tmp-{}-{}",
            std::process::id(),
            IMPORT_COUNTER.fetch_add(1, Ordering::Relaxed)
        ),
    );
    let result = (|| -> Result<(), AppError> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

fn parse_markdown_export(text: &str) -> Result<ImportedSession, AppError> {
    let (metadata, body) = markdown_frontmatter(text)?;
    let format = metadata
        .get("format")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "session import is not a Hermes Markdown export (missing format)".to_owned(),
            )
        })?;
    if !matches!(format, "markdown" | "md" | "qmd") {
        return Err(AppError::InvalidInput(format!(
            "unsupported session export format: {format:?}"
        )));
    }
    let exporter = metadata
        .get("exporter")
        .and_then(Value::as_str)
        .ok_or_else(|| {
            AppError::InvalidInput(
                "session import is not a Hermes Markdown export (missing exporter)".to_owned(),
            )
        })?;
    if !exporter.to_ascii_lowercase().contains("hermes") {
        return Err(AppError::InvalidInput(format!(
            "session import exporter is not Hermes: {exporter:?}"
        )));
    }
    let id = metadata
        .get("session_id")
        .and_then(Value::as_str)
        .ok_or_else(|| AppError::InvalidInput("session import is missing session_id".to_owned()))?
        .to_owned();
    let title = metadata
        .get("title")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let model = metadata
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let profile = metadata
        .get("profile")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let started_at = metadata_timestamp(&metadata, &["started_at", "created_at", "started"])?
        .unwrap_or_else(now_seconds);
    let ended_at = metadata_timestamp(&metadata, &["ended_at"])?;
    let end_reason = if ended_at.is_some() {
        metadata
            .get("end_reason")
            .and_then(Value::as_str)
            .map(str::to_owned)
    } else {
        None
    };
    verify_markdown_checksum(text)?;
    let messages = parse_markdown_messages(body, format == "markdown")?;
    if format == "markdown" {
        // This store's renderer never writes system rows; upstream Markdown exports may, and
        // those are skipped rather than imported with an invented role.
        if let Some(expected) = metadata.get("message_count").and_then(Value::as_i64) {
            if expected != messages.len() as i64 {
                return Err(AppError::InvalidInput(format!(
                    "session import message count mismatch: header says {expected}, parsed {}",
                    messages.len()
                )));
            }
        }
    }
    Ok(ImportedSession {
        id,
        title,
        model,
        started_at,
        ended_at,
        end_reason,
        messages: finish_imported_messages(messages)?,
        source: "markdown".to_owned(),
        exporter: exporter.to_owned(),
        profile,
    })
}

fn markdown_frontmatter(text: &str) -> Result<(serde_json::Map<String, Value>, &str), AppError> {
    let rest = text.strip_prefix("---\n").ok_or_else(|| {
        AppError::InvalidInput(
            "session import is not a Markdown export (missing frontmatter)".to_owned(),
        )
    })?;
    let end = rest.find("\n---\n").ok_or_else(|| {
        AppError::InvalidInput("session import Markdown frontmatter is not terminated".to_owned())
    })?;
    let header = &rest[..end];
    let body = &rest[end + "\n---\n".len()..];
    let mut metadata = serde_json::Map::new();
    for line in header.lines() {
        let Some((key, value)) = line.split_once(':') else {
            return Err(AppError::InvalidInput(format!(
                "session import frontmatter line is malformed: {line:?}"
            )));
        };
        let key = key.trim();
        if key.is_empty() {
            return Err(AppError::InvalidInput(
                "session import frontmatter has an empty key".to_owned(),
            ));
        }
        let raw = value.trim();
        let parsed =
            serde_json::from_str::<Value>(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
        metadata.insert(key.to_owned(), parsed);
    }
    Ok((metadata, body))
}

fn metadata_timestamp(
    metadata: &serde_json::Map<String, Value>,
    keys: &[&str],
) -> Result<Option<i64>, AppError> {
    for key in keys {
        if let Some(value) = metadata.get(*key) {
            if !value.is_null() {
                return import_timestamp(Some(value), key);
            }
        }
    }
    Ok(None)
}

fn verify_markdown_checksum(text: &str) -> Result<(), AppError> {
    let mut digest = None;
    for segment in text.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        let Some(value) = line
            .strip_prefix("- SHA256 of exported body: `")
            .and_then(|rest| rest.strip_suffix('`'))
        else {
            continue;
        };
        if value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            digest = Some(value.to_owned());
            break;
        }
    }
    let Some(digest) = digest else {
        return Ok(());
    };
    let expected_line = format!("- SHA256 of exported body: `{digest}`");
    let mut pending = String::with_capacity(text.len());
    for segment in text.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        if line == expected_line {
            pending.push_str("- SHA256 of exported body: `pending`");
            if segment.ends_with('\n') {
                pending.push('\n');
            }
        } else {
            pending.push_str(segment);
        }
    }
    if sha256_hex(pending.as_bytes()) != digest {
        return Err(AppError::InvalidInput(
            "session import checksum mismatch".to_owned(),
        ));
    }
    Ok(())
}

fn parse_markdown_messages(
    body: &str,
    exact_separators: bool,
) -> Result<Vec<MessageInput>, AppError> {
    let heading = "## Messages\n";
    let start = body.find(heading).ok_or_else(|| {
        AppError::InvalidInput("session import has no Messages section".to_owned())
    })?;
    let mut section = &body[start + heading.len()..];
    if let Some(end) = section.find("\n## Export verification") {
        section = &section[..end];
    }
    let mut raw = Vec::new();
    let mut current: Option<RawMarkdownMessage> = None;
    for segment in section.split_inclusive('\n') {
        let line = segment.trim_end_matches(['\n', '\r']);
        if let Some((role, tool_name, created_at)) = parse_markdown_heading(line) {
            if let Some(previous) = current.take() {
                if previous.role != "system" {
                    raw.push(previous.finish(exact_separators)?);
                }
            }
            current = Some(RawMarkdownMessage {
                role,
                tool_name,
                created_at: created_at.unwrap_or(0),
                content: String::new(),
            });
        } else if let Some(message) = current.as_mut() {
            message.content.push_str(segment);
        }
    }
    if let Some(previous) = current.take() {
        if previous.role != "system" {
            raw.push(previous.finish(exact_separators)?);
        }
    }
    Ok(raw)
}

struct RawMarkdownMessage {
    role: String,
    tool_name: Option<String>,
    created_at: i64,
    content: String,
}

impl RawMarkdownMessage {
    fn finish(self, exact_separators: bool) -> Result<MessageInput, AppError> {
        let (mut content, tool_calls) = split_markdown_section(&self.content, exact_separators)?;
        // Both renderers put one blank line between a message heading and its body.
        if let Some(rest) = content.strip_prefix('\n') {
            content = rest.to_owned();
        }
        Ok(MessageInput {
            role: self.role,
            content,
            created_at: self.created_at,
            tool_name: self.tool_name,
            tool_call_id: None,
            tool_calls,
        })
    }
}

fn parse_markdown_heading(line: &str) -> Option<(String, Option<String>, Option<i64>)> {
    let rest = line.strip_prefix("### ")?;
    let (label, timestamp) = split_heading_timestamp(rest);
    let created_at = timestamp.and_then(parse_timestamp_text);
    let (role, tool_name) = match label {
        "User" => ("user", None),
        "Assistant" => ("assistant", None),
        "System" | "Developer" => ("system", None),
        "Tool" => ("tool", None),
        other => {
            if let Some(name) = other.strip_prefix("Tool - ") {
                ("tool", Some(name.to_owned()))
            } else if let Some(name) = other.strip_prefix("Tool — ") {
                ("tool", Some(name.to_owned()))
            } else if let Some(name) = other.strip_prefix("Tool: ") {
                ("tool", Some(name.to_owned()))
            } else {
                return None;
            }
        }
    };
    Some((role.to_owned(), tool_name, created_at))
}

fn split_heading_timestamp(rest: &str) -> (&str, Option<&str>) {
    for separator in [" — ", " - "] {
        if let Some((label, stamp)) = rest.rsplit_once(separator) {
            if parse_timestamp_text(stamp).is_some() {
                return (label, Some(stamp));
            }
        }
    }
    (rest, None)
}

fn split_markdown_section(
    section: &str,
    exact_separators: bool,
) -> Result<(String, Option<Value>), AppError> {
    let markers = ["\n#### Tool calls\n", "\n## Tool calls\n"];
    let mut found = None;
    for marker in markers {
        if let Some(index) = section.find(marker) {
            if found.map_or(true, |(best, _)| index < best) {
                found = Some((index, marker));
            }
        }
    }
    match found {
        Some((index, marker)) => {
            let mut content = section[..index].to_owned();
            // Our renderer leaves one structural newline before its four-hash marker; the
            // upstream renderer leaves two before its two-hash marker.
            let structural = if marker.starts_with("\n####") { 1 } else { 2 };
            for _ in 0..structural {
                if content.ends_with('\n') {
                    content.pop();
                }
            }
            let tool_calls = parse_tool_calls_block(&section[index + marker.len()..])?;
            Ok((content, Some(tool_calls)))
        }
        None if exact_separators => Ok((strip_message_separator(section), None)),
        None => Ok((section.trim_end_matches('\n').to_owned(), None)),
    }
}

fn strip_message_separator(section: &str) -> String {
    if let Some(rest) = section.strip_suffix("\n\n") {
        rest.to_owned()
    } else if let Some(rest) = section.strip_suffix('\n') {
        rest.to_owned()
    } else {
        section.to_owned()
    }
}

fn parse_tool_calls_block(rest: &str) -> Result<Value, AppError> {
    let fence = "```json\n";
    let start = rest.find(fence).ok_or_else(|| {
        AppError::InvalidInput("session import tool-call section has no JSON block".to_owned())
    })? + fence.len();
    let end = rest[start..].find("\n```").ok_or_else(|| {
        AppError::InvalidInput("session import tool-call JSON block is not terminated".to_owned())
    })?;
    serde_json::from_str(&rest[start..start + end]).map_err(|error| {
        AppError::InvalidInput(format!(
            "session import tool-call JSON is malformed: {error}"
        ))
    })
}

enum QuickCheck {
    Clean,
    Corrupt(String),
    Unavailable,
}

fn quick_check(path: &Path) -> QuickCheck {
    let connection =
        match Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY) {
            Ok(connection) => connection,
            Err(error) => return classify_quick_check_error(error.to_string()),
        };
    let mut statement = match connection.prepare("PRAGMA quick_check") {
        Ok(statement) => statement,
        Err(error) => return classify_quick_check_error(error.to_string()),
    };
    let mut rows = match statement.query([]) {
        Ok(rows) => rows,
        Err(error) => return classify_quick_check_error(error.to_string()),
    };
    let mut checked = false;
    loop {
        match rows.next() {
            Ok(Some(row)) => {
                checked = true;
                let value: String = match row.get(0) {
                    Ok(value) => value,
                    Err(_error) => return QuickCheck::Unavailable,
                };
                if value != "ok" {
                    return QuickCheck::Corrupt(value);
                }
            }
            Ok(None) => break,
            Err(error) => return classify_quick_check_error(error.to_string()),
        }
    }
    if checked {
        QuickCheck::Clean
    } else {
        QuickCheck::Unavailable
    }
}

fn classify_quick_check_error(message: String) -> QuickCheck {
    let lowered = message.to_ascii_lowercase();
    let corrupt = [
        "malformed",
        "not a database",
        "corrupt",
        "database disk image",
        "file is encrypted",
        "invalid page",
    ]
    .iter()
    .any(|marker| lowered.contains(marker));
    if corrupt {
        QuickCheck::Corrupt(message)
    } else {
        QuickCheck::Unavailable
    }
}

fn count_messages_best_effort(path: &Path) -> Option<u64> {
    let connection =
        Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).ok()?;
    connection
        .query_row("SELECT COUNT(*) FROM messages", [], |row| {
            row.get::<_, i64>(0)
        })
        .ok()
        .and_then(|count| u64::try_from(count).ok())
}

fn backup_candidates(state_path: &Path) -> Vec<PathBuf> {
    let Some(parent) = state_path.parent() else {
        return Vec::new();
    };
    let Some(name) = state_path.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let prefix = format!("{name}.bak-");
    let mut candidates = Vec::new();
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name().to_string_lossy().to_string();
        if !file_name.starts_with(&prefix) {
            continue;
        }
        if !entry
            .file_type()
            .map(|kind| kind.is_file())
            .unwrap_or(false)
        {
            continue;
        }
        let suffix = &file_name[prefix.len()..];
        let stamp = suffix
            .split(['-', '_', '.'])
            .next()
            .and_then(|part| part.parse::<i64>().ok())
            .unwrap_or(i64::MIN);
        let mtime = entry
            .metadata()
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|duration| i64::try_from(duration.as_secs()).unwrap_or(i64::MAX))
            .unwrap_or(i64::MIN);
        candidates.push((stamp, mtime, file_name, entry.path()));
    }
    candidates.sort_by(|left, right| {
        right
            .0
            .cmp(&left.0)
            .then_with(|| right.1.cmp(&left.1))
            .then_with(|| right.2.cmp(&left.2))
    });
    candidates.into_iter().map(|(_, _, _, path)| path).collect()
}

fn backup_is_valid(backup: &Path) -> bool {
    match quick_check(backup) {
        QuickCheck::Clean => {}
        QuickCheck::Corrupt(_) | QuickCheck::Unavailable => return false,
    }
    if !backup_has_core_schema(backup) {
        return false;
    }
    backup_schema_opens(backup)
}

fn backup_has_core_schema(backup: &Path) -> bool {
    let Ok(connection) =
        Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
    else {
        return false;
    };
    connection
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master
             WHERE type = 'table' AND name IN ('sessions', 'messages')",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count == 2)
        .unwrap_or(false)
}

fn backup_schema_opens(backup: &Path) -> bool {
    let temporary = temporary_sqlite_path(backup);
    cleanup_sqlite_files(&temporary);
    if std::fs::copy(backup, &temporary).is_err() {
        cleanup_sqlite_files(&temporary);
        return false;
    }
    let wal = with_suffix(backup, "-wal");
    if wal.is_file() {
        let _ = std::fs::copy(&wal, with_suffix(&temporary, "-wal"));
    }
    let valid =
        SessionStore::open_path(&temporary, "recovery-check", StorageLimits::default()).is_ok();
    cleanup_sqlite_files(&temporary);
    valid
}

fn quarantine_database(state_path: &Path) -> Result<PathBuf, AppError> {
    let stamp = now_seconds();
    let mut quarantined = with_suffix(state_path, &format!(".corrupt-{stamp}"));
    let mut attempt = 0u32;
    while quarantined.exists() {
        attempt = attempt.saturating_add(1);
        quarantined = with_suffix(state_path, &format!(".corrupt-{stamp}-{attempt}"));
    }
    std::fs::rename(state_path, &quarantined)?;
    for suffix in ["-wal", "-shm"] {
        let source = with_suffix(state_path, suffix);
        if source.exists() {
            let _ = std::fs::rename(&source, with_suffix(&quarantined, suffix));
        }
    }
    let marker = with_suffix(state_path, ".imports.json");
    if marker.exists() {
        let _ = std::fs::rename(&marker, with_suffix(&quarantined, ".imports.json"));
    }
    Ok(quarantined)
}

fn restore_backup(backup: &Path, state_path: &Path) -> Result<(), AppError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let destination = with_suffix(state_path, suffix);
        match std::fs::remove_file(&destination) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    std::fs::copy(backup, state_path)?;
    let wal = with_suffix(backup, "-wal");
    if wal.is_file() {
        std::fs::copy(wal, with_suffix(state_path, "-wal"))?;
    }
    let _ = std::fs::remove_file(with_suffix(state_path, ".imports.json"));
    let marker = with_suffix(backup, ".imports.json");
    if marker.is_file() {
        std::fs::copy(marker, with_suffix(state_path, ".imports.json"))?;
    }
    Ok(())
}

fn restore_quarantine(quarantined: &Path, state_path: &Path) -> Result<(), AppError> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(with_suffix(state_path, suffix));
    }
    std::fs::rename(quarantined, state_path)?;
    for suffix in ["-wal", "-shm"] {
        let source = with_suffix(quarantined, suffix);
        if source.exists() {
            let _ = std::fs::rename(source, with_suffix(state_path, suffix));
        }
    }
    let marker = with_suffix(quarantined, ".imports.json");
    if marker.exists() {
        let _ = std::fs::rename(marker, with_suffix(state_path, ".imports.json"));
    }
    Ok(())
}

fn cleanup_sqlite_files(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = std::fs::remove_file(with_suffix(path, suffix));
    }
}

fn temporary_sqlite_path(reference: &Path) -> PathBuf {
    let name = reference
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "restore-check".to_owned());
    reference.with_file_name(format!(
        ".{name}.restore-check-{}-{}",
        std::process::id(),
        IMPORT_COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

fn apply_storage_limits(connection: &Connection, limits: StorageLimits) -> Result<(), AppError> {
    let Some(limit) = limits.max_total_bytes else {
        return Ok(());
    };
    let page_size: i64 = connection.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    let page_size = u64::try_from(page_size).unwrap_or(4096).max(1);
    let pages = (limit / page_size).max(1);
    let pages = i64::try_from(pages).unwrap_or(i64::MAX);
    connection.pragma_update(None, "max_page_count", pages)?;
    Ok(())
}

fn map_open_error(limits: StorageLimits, state_path: &Path, error: AppError) -> AppError {
    match error {
        AppError::Persistence(error) if is_disk_full(&error) => {
            release_reserve_on_disk_full(state_path);
            match limits.max_total_bytes {
                Some(limit) => {
                    AppError::InvalidInput(storage_limit_message(limit, database_bytes(state_path)))
                }
                None => error.into(),
            }
        }
        other => other,
    }
}

fn is_disk_full(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::DiskFull
    )
}

/// Release the emergency reserve beside the state database when SQLite reports DiskFull.
fn release_reserve_on_disk_full(state_path: &Path) -> bool {
    storage_space::release_reserve_at(state_path)
}

/// Release the reserve only when the surrounding filesystem currently refuses a new block.
pub fn release_reserve_if_full(state_path: &Path) -> bool {
    storage_space::release_reserve_if_full_at(state_path)
}

/// The user-facing notice after the emergency reserve was released.
pub fn reserve_release_notice(state_path: &Path) -> String {
    storage_space::reserve_release_notice_at(state_path)
}

fn storage_limit_message(limit: u64, current: u64) -> String {
    format!(
        "storage limit reached: state database is {current} bytes, limit is {limit} bytes (storage.max_total_bytes)"
    )
}

fn session_limit_message(limit: u64, current: u64) -> String {
    format!(
        "session limit reached: {current} sessions stored, limit is {limit} (storage.max_sessions)"
    )
}

fn enforce_session_capacity(connection: &Connection, limit: Option<u64>) -> Result<(), AppError> {
    let Some(limit) = limit else {
        return Ok(());
    };
    let count: i64 = connection.query_row("SELECT COUNT(*) FROM sessions", [], |row| row.get(0))?;
    let count = nonnegative(count);
    if count >= limit {
        return Err(AppError::InvalidInput(session_limit_message(limit, count)));
    }
    Ok(())
}

fn database_bytes(state_path: &Path) -> u64 {
    ["", "-wal"]
        .iter()
        .filter_map(|suffix| std::fs::metadata(with_suffix(state_path, suffix)).ok())
        .map(|metadata| metadata.len())
        .sum()
}

fn render_markdown_export(resume: &SessionResume) -> String {
    let session = &resume.session;
    let display_title = session.title.as_deref().unwrap_or(&session.id);
    let mut body = String::new();
    body.push_str("---\n");
    let _ = writeln!(
        body,
        "session_id: {}",
        export_json_scalar(Some(&session.id))
    );
    let _ = writeln!(
        body,
        "title: {}",
        export_json_scalar(session.title.as_deref())
    );
    let _ = writeln!(body, "model: {}", export_json_scalar(Some(&session.model)));
    let _ = writeln!(
        body,
        "started_at: {}",
        export_json_scalar(Some(&format_export_timestamp(session.started_at)))
    );
    let _ = writeln!(
        body,
        "ended_at: {}",
        export_json_scalar(session.ended_at.map(format_export_timestamp).as_deref())
    );
    let _ = writeln!(
        body,
        "end_reason: {}",
        export_json_scalar(session.end_reason.as_deref())
    );
    let _ = writeln!(body, "message_count: {}", session.message_count);
    let _ = writeln!(body, "format: \"markdown\"");
    let _ = writeln!(
        body,
        "exporter: {}",
        export_json_scalar(Some(EXPORTER_VERSION))
    );
    body.push_str("---\n\n");

    let _ = writeln!(body, "# {display_title}\n");
    let _ = writeln!(body, "Session ID: `{}`\n", session.id);
    let _ = writeln!(body, "- Model: `{}`", session.model);
    let _ = writeln!(
        body,
        "- Started: `{}`",
        format_export_timestamp(session.started_at)
    );
    if let Some(ended_at) = session.ended_at {
        let timestamp = format_export_timestamp(ended_at);
        match session.end_reason.as_deref() {
            Some(reason) if !reason.is_empty() => {
                let _ = writeln!(body, "- Ended: `{timestamp}` (`{reason}`)");
            }
            _ => {
                let _ = writeln!(body, "- Ended: `{timestamp}`");
            }
        }
    }
    let _ = writeln!(body, "- Messages: `{}`\n", session.message_count);

    body.push_str("## Messages\n\n");
    if resume.messages.is_empty() {
        body.push_str("_No messages in this session._\n\n");
    }
    for message in &resume.messages {
        let _ = writeln!(
            body,
            "### {} - {}\n",
            export_message_label(message),
            format_export_timestamp(message.created_at)
        );
        if !message.content.is_empty() {
            body.push_str(&message.content);
            body.push('\n');
        }
        if let Some(tool_calls) = &message.tool_calls {
            body.push_str("\n#### Tool calls\n\n```json\n");
            body.push_str(&export_tool_calls(tool_calls));
            body.push_str("\n```\n");
        }
        body.push('\n');
    }

    body.push_str("## Export verification\n\n");
    let _ = writeln!(body, "- Session id: `{}`", session.id);
    let _ = writeln!(body, "- Exported messages: `{}`", session.message_count);
    let _ = writeln!(
        body,
        "- SHA256 of exported body: `{EXPORT_SHA_PLACEHOLDER}`"
    );
    let digest = sha256_hex(body.replace(EXPORT_SHA_PLACEHOLDER, "pending").as_bytes());
    body.replace(EXPORT_SHA_PLACEHOLDER, &digest)
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn render_html_export(resume: &SessionResume) -> String {
    let session = &resume.session;
    let display_title = session.title.as_deref().unwrap_or(&session.id);
    let mut body = String::new();
    body.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    let _ = writeln!(
        body,
        "<title>{}</title>",
        escape_html(&format!("{display_title} - {}", session.id))
    );
    body.push_str(
        "<style>\n\
body { font-family: system-ui, sans-serif; line-height: 1.5; margin: 2rem auto; max-width: 52rem; padding: 0 1rem; color: #111; background: #fff; }\n\
h1 { margin-bottom: 0.25rem; }\n\
.meta { color: #444; margin: 0.15rem 0; }\n\
.message { border-top: 1px solid #ddd; padding-top: 1rem; margin-top: 1rem; }\n\
.message h2 { font-size: 1rem; margin: 0 0 0.5rem; }\n\
.message h2 time { color: #666; font-weight: normal; margin-left: 0.5rem; }\n\
pre { background: #f6f8fa; padding: 0.75rem; overflow-x: auto; white-space: pre-wrap; word-break: break-word; }\n\
footer { border-top: 1px solid #ddd; margin-top: 2rem; padding-top: 1rem; color: #444; }\n\
</style>\n</head>\n<body>\n<header>\n",
    );
    let _ = writeln!(body, "<h1>{}</h1>", escape_html(display_title));
    let _ = writeln!(
        body,
        "<p class=\"meta\">Session ID: <code>{}</code></p>",
        escape_html(&session.id)
    );
    let _ = writeln!(
        body,
        "<p class=\"meta\">Model: <code>{}</code></p>",
        escape_html(&session.model)
    );
    let _ = writeln!(
        body,
        "<p class=\"meta\">Started: <time datetime=\"{}\">{}</time></p>",
        format_export_timestamp(session.started_at),
        format_export_timestamp(session.started_at)
    );
    if let Some(ended_at) = session.ended_at {
        let timestamp = format_export_timestamp(ended_at);
        match session.end_reason.as_deref() {
            Some(reason) if !reason.is_empty() => {
                let _ = writeln!(
                    body,
                    "<p class=\"meta\">Ended: <time datetime=\"{timestamp}\">{timestamp}</time> ({})</p>",
                    escape_html(reason)
                );
            }
            _ => {
                let _ = writeln!(
                    body,
                    "<p class=\"meta\">Ended: <time datetime=\"{timestamp}\">{timestamp}</time></p>"
                );
            }
        }
    }
    let _ = writeln!(
        body,
        "<p class=\"meta\">Messages: {}</p>",
        session.message_count
    );
    body.push_str("</header>\n<main>\n");
    if resume.messages.is_empty() {
        body.push_str("<p><em>No messages in this session.</em></p>\n");
    }
    for message in &resume.messages {
        let role = match message.role.as_str() {
            "user" | "assistant" | "tool" => message.role.as_str(),
            _ => "message",
        };
        let timestamp = format_export_timestamp(message.created_at);
        let _ = writeln!(body, "<section class=\"message {role}\">");
        let _ = writeln!(
            body,
            "<h2>{}</h2>",
            escape_html(&export_message_label(message))
                + &format!(" <time datetime=\"{timestamp}\">{timestamp}</time>")
        );
        if !message.content.is_empty() {
            let _ = writeln!(body, "<pre>{}</pre>", escape_html(&message.content));
        }
        if let Some(tool_calls) = &message.tool_calls {
            let _ = writeln!(
                body,
                "<h3>Tool calls</h3>\n<pre>{}</pre>",
                escape_html(&export_tool_calls(tool_calls))
            );
        }
        body.push_str("</section>\n");
    }
    body.push_str("</main>\n<footer>\n<h2>Export verification</h2>\n<ul>\n");
    let _ = writeln!(
        body,
        "<li>Session id: <code>{}</code></li>",
        escape_html(&session.id)
    );
    let _ = writeln!(
        body,
        "<li>Exported messages: <code>{}</code></li>",
        session.message_count
    );
    let _ = writeln!(
        body,
        "<li>SHA256 of exported body: <code>{EXPORT_SHA_PLACEHOLDER}</code></li>"
    );
    body.push_str("</ul>\n</footer>\n</body>\n</html>\n");
    let digest = sha256_hex(body.replace(EXPORT_SHA_PLACEHOLDER, "pending").as_bytes());
    body.replace(EXPORT_SHA_PLACEHOLDER, &digest)
}

fn query_session_summary(
    connection: &Connection,
    session_id: &str,
) -> Result<Option<SessionSummary>, AppError> {
    connection
        .query_row(
            "SELECT s.id, s.profile, s.model, s.title, s.started_at, s.ended_at,
                    s.end_reason, s.archived,
                    EXISTS (SELECT 1 FROM state_meta AS hidden_meta
                            WHERE hidden_meta.key = 'session_hidden:' || s.id
                              AND hidden_meta.value = '1') AS hidden,
                    (SELECT COUNT(*) FROM messages AS m WHERE m.session_id = s.id),
                    MAX(s.started_at, COALESCE(
                        (SELECT MAX(m.created_at) FROM messages AS m WHERE m.session_id = s.id),
                        s.started_at))
             FROM sessions AS s
             WHERE s.id = ?1",
            params![session_id],
            session_summary_from_row,
        )
        .optional()
        .map_err(AppError::from)
}

fn session_summary_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        id: row.get(0)?,
        profile: row.get(1)?,
        model: row.get(2)?,
        title: row.get(3)?,
        started_at: row.get(4)?,
        ended_at: row.get(5)?,
        end_reason: row.get(6)?,
        archived: row.get(7)?,
        hidden: row.get(8)?,
        message_count: row.get(9)?,
        last_active_at: row.get(10)?,
    })
}

/// Delete one session's rows in dependency order, including its manual FTS entries.
fn delete_session_rows(connection: &Connection, session_id: &str) -> Result<(), AppError> {
    connection.execute(
        "DELETE FROM message_fts
         WHERE rowid IN (SELECT id FROM messages WHERE session_id = ?1)",
        params![session_id],
    )?;
    connection.execute(
        "DELETE FROM messages WHERE session_id = ?1",
        params![session_id],
    )?;
    connection.execute(
        "DELETE FROM usage WHERE session_id = ?1",
        params![session_id],
    )?;
    connection.execute(
        "DELETE FROM state_meta WHERE key = 'session_hidden:' || ?1",
        params![session_id],
    )?;
    connection.execute("DELETE FROM sessions WHERE id = ?1", params![session_id])?;
    Ok(())
}

fn delete_empty_in_transaction(connection: &Connection) -> Result<Vec<String>, AppError> {
    let mut statement = connection.prepare(
        "SELECT s.id FROM sessions AS s
         WHERE s.ended_at IS NOT NULL AND s.archived = 0
           AND NOT EXISTS (SELECT 1 FROM messages AS m WHERE m.session_id = s.id)
           AND NOT EXISTS (
               SELECT 1 FROM state_meta AS hidden_meta
               WHERE hidden_meta.key = 'session_hidden:' || s.id
                 AND hidden_meta.value = '1')
         ORDER BY s.id",
    )?;
    let rows = statement.query_map([], |row| row.get::<_, String>(0))?;
    let ids = rows.collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in &ids {
        delete_session_rows(connection, id)?;
    }
    Ok(ids)
}

fn prune_never_active_in_transaction(
    connection: &Connection,
    cutoff: i64,
) -> Result<usize, AppError> {
    let mut statement = connection.prepare(
        "SELECT s.id FROM sessions AS s
         WHERE s.ended_at IS NULL AND s.title IS NULL AND s.archived = 0
           AND s.started_at < ?1
           AND NOT EXISTS (SELECT 1 FROM messages AS m WHERE m.session_id = s.id)
           AND NOT EXISTS (
               SELECT 1 FROM state_meta AS hidden_meta
               WHERE hidden_meta.key = 'session_hidden:' || s.id
                 AND hidden_meta.value = '1')
           AND NOT EXISTS (
               SELECT 1 FROM usage AS u
               WHERE u.session_id = s.id
                 AND (u.calls > 0 OR u.prompt_tokens > 0 OR u.completion_tokens > 0
                      OR u.cost_usd > 0)
           )
         ORDER BY s.started_at, s.id",
    )?;
    let rows = statement.query_map(params![cutoff], |row| row.get::<_, String>(0))?;
    let ids = rows.collect::<Result<Vec<_>, _>>()?;
    drop(statement);
    for id in &ids {
        delete_session_rows(connection, id)?;
    }
    Ok(ids.len())
}

fn next_session_id(started_at: i64) -> String {
    let counter = SESSION_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("local-{started_at}-{}-{counter}", std::process::id())
}

/// Oracle `sanitize_title` (persistence/conversation/sessions.py): strip ASCII controls except
/// tab/newline/return plus zero-width, bidi, BOM, object-replacement and interlinear mark code
/// points, collapse whitespace runs, trim, normalize empty to `None`, and refuse a title longer
/// than `MAX_TITLE_LENGTH` characters. Lone surrogates cannot reach a Rust `&str`; the oracle
/// replaces them with U+FFFD before cleaning, so a replacement character is kept as ordinary text.
fn sanitize_title(title: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(title) = title else {
        return Ok(None);
    };
    let mut cleaned = String::with_capacity(title.len());
    let mut pending_space = false;
    for character in title.chars() {
        if is_removed_title_character(character) {
            continue;
        }
        if character.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(character);
    }
    if cleaned.is_empty() {
        return Ok(None);
    }
    let length = cleaned.chars().count();
    if length > MAX_TITLE_LENGTH {
        return Err(AppError::InvalidInput(format!(
            "Title too long ({length} chars, max {MAX_TITLE_LENGTH})"
        )));
    }
    Ok(Some(cleaned))
}

fn is_removed_title_character(character: char) -> bool {
    matches!(
        character as u32,
        0x00..=0x08
            | 0x0b
            | 0x0c
            | 0x0e..=0x1f
            | 0x7f
            | 0x200b..=0x200f
            | 0x2028..=0x202e
            | 0x2060..=0x2069
            | 0xfeff
            | 0xfffc
            | 0xfff9..=0xfffb
    )
}

/// Oracle `_resolve_title_conflict`: a title is exclusive across sessions. Every holder that is
/// ended, has never received a message and is visible yields its title to the new session; any
/// other holder keeps it and the create is refused (the caller's insert rolls back). Archived and
/// hidden rows are exempt; compression ancestors are not modeled by this bounded schema. Legacy
/// stores can hold duplicates because earlier candidates did not constrain titles, so the whole
/// holder set is judged rather than a single row.
fn claim_title(
    connection: &Connection,
    session_id: &str,
    title: Option<&str>,
) -> Result<(), AppError> {
    let Some(title) = title else {
        return Ok(());
    };
    let mut statement = connection.prepare(
        "SELECT id, ended_at FROM sessions
         WHERE title = ?1 AND id != ?2 AND archived = 0
           AND NOT EXISTS (
               SELECT 1 FROM state_meta AS hidden_meta
               WHERE hidden_meta.key = 'session_hidden:' || sessions.id
                 AND hidden_meta.value = '1')
         ORDER BY started_at, id",
    )?;
    let rows = statement.query_map(params![title, session_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?))
    })?;
    let holders = rows.collect::<Result<Vec<_>, _>>()?;
    let mut ghosts = Vec::new();
    for (holder_id, ended_at) in holders {
        let empty = !connection.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages WHERE session_id = ?1)",
            params![&holder_id],
            |row| row.get::<_, bool>(0),
        )?;
        if ended_at.is_some() && empty {
            ghosts.push(holder_id);
        } else {
            return Err(AppError::InvalidInput(format!(
                "Title '{title}' is already in use by session {holder_id}"
            )));
        }
    }
    for holder_id in ghosts {
        connection.execute(
            "UPDATE sessions SET title = NULL WHERE id = ?1",
            params![&holder_id],
        )?;
    }
    Ok(())
}

fn is_constraint_error(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

pub fn now_seconds() -> i64 {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    i64::try_from(seconds).unwrap_or(i64::MAX)
}

fn ensure_private_state_file(path: &Path) -> Result<(), AppError> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(AppError::InvalidInput(format!(
                "state database path cannot be a symlink: {}",
                path.display()
            )));
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(AppError::InvalidInput(format!(
                "state database path is not a regular file: {}",
                path.display()
            )));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut options = std::fs::OpenOptions::new();
            options.create_new(true).read(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(path) {
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        Err(error) => return Err(error.into()),
    }

    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(AppError::InvalidInput(format!(
            "state database path cannot be a symlink: {}",
            path.display()
        ))),
        Ok(metadata) if !metadata.is_file() => Err(AppError::InvalidInput(format!(
            "state database path is not a regular file: {}",
            path.display()
        ))),
        Ok(_) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

/// Whether the linked SQLite carries the WAL-reset bug (3.7.0 through 3.51.2, with the
/// 3.44.6 and 3.50.7 backports fixed). Mirror of `sqlite_support.is_sqlite_wal_reset_vulnerable`;
/// vulnerable runtimes never enable WAL on a non-WAL file.
fn sqlite_wal_reset_vulnerable(version: i32) -> bool {
    let version = (
        version / 1_000_000,
        (version / 1_000) % 1_000,
        version % 1_000,
    );
    if version < (3, 7, 0) || version >= (3, 51, 3) {
        return false;
    }
    let backported =
        ((3, 44, 6)..(3, 45, 0)).contains(&version) || ((3, 50, 7)..(3, 51, 0)).contains(&version);
    !backported
}

fn wal_pragma(connection: &Connection) -> rusqlite::Result<String> {
    connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
}

fn is_database_locked(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(failure, _)
            if failure.code == rusqlite::ErrorCode::DatabaseBusy =>
        {
            true
        }
        rusqlite::Error::SqliteFailure(_, Some(message)) => {
            message.to_ascii_lowercase().contains("database is locked")
        }
        _ => false,
    }
}

/// The oracle falls back to the rollback journal when the filesystem refuses WAL. It does not
/// swallow unrelated failures, so neither do we.
fn is_wal_incompatible(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(_, Some(message)) => {
            let message = message.to_ascii_lowercase();
            ["locking protocol", "not authorized", "disk i/o error"]
                .iter()
                .any(|marker| message.contains(marker))
        }
        _ => false,
    }
}

fn configure_journal_mode(connection: &Connection) -> Result<(), AppError> {
    if sqlite_wal_reset_vulnerable(rusqlite::version_number()) {
        return Ok(());
    }
    // A first opener initializing a shared database can make `PRAGMA journal_mode=WAL`
    // ignore the busy timeout (notably on Windows); the oracle retries that one transient.
    match wal_pragma(connection) {
        Ok(mode) => {
            if mode.eq_ignore_ascii_case("wal") {
                connection.pragma_update(
                    None,
                    "journal_size_limit",
                    WAL_JOURNAL_SIZE_LIMIT_BYTES,
                )?;
            }
            Ok(())
        }
        Err(error) if is_database_locked(&error) => {
            std::thread::sleep(std::time::Duration::from_millis(50));
            match wal_pragma(connection) {
                Ok(mode) => {
                    if mode.eq_ignore_ascii_case("wal") {
                        connection.pragma_update(
                            None,
                            "journal_size_limit",
                            WAL_JOURNAL_SIZE_LIMIT_BYTES,
                        )?;
                    }
                    Ok(())
                }
                Err(error) if is_wal_incompatible(&error) => Ok(()),
                Err(error) => Err(error.into()),
            }
        }
        Err(error) if is_wal_incompatible(&error) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// Tighten `state.db-wal` / `state.db-shm` to 0600 without opening them (opening and closing a
/// sidecar would drop the POSIX locks a live SQLite connection holds on it). Returns whether the
/// WAL sidecar existed, so a caller can skip the syscall once the data-bearing sidecar is known
/// private; a `-shm`-only sighting keeps the check active until the first real commit.
fn ensure_private_sqlite_sidecars(state_path: &Path) -> Result<bool, AppError> {
    let mut wal_present = false;
    for suffix in ["-wal", "-shm"] {
        let path = with_suffix(state_path, suffix);
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(AppError::InvalidInput(format!(
                    "SQLite sidecar cannot be a symlink: {}",
                    path.display()
                )));
            }
            Ok(metadata) if !metadata.is_file() => {
                return Err(AppError::InvalidInput(format!(
                    "SQLite sidecar is not a regular file: {}",
                    path.display()
                )));
            }
            Ok(_) => {
                if suffix == "-wal" {
                    wal_present = true;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(wal_present)
}

fn initialize_schema(connection: &Connection) -> Result<(), AppError> {
    connection.execute_batch("BEGIN IMMEDIATE")?;
    match initialize_schema_in_transaction(connection) {
        Ok(()) => match connection.execute_batch("COMMIT") {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = connection.execute_batch("ROLLBACK");
                Err(error.into())
            }
        },
        Err(error) => {
            let _ = connection.execute_batch("ROLLBACK");
            Err(error)
        }
    }
}

fn initialize_schema_in_transaction(connection: &Connection) -> Result<(), AppError> {
    let tables = user_tables(connection)?;
    if tables.is_empty() {
        create_current_schema(connection)?;
        validate_current_schema(connection)?;
        return Ok(());
    }

    reject_unexpected_objects(connection)?;
    if table_exists(&tables, "schema_version") {
        let version = read_schema_version(connection)?;
        if version > SCHEMA_VERSION {
            return Err(schema_refusal(format!(
                "database version {version} is newer than supported version {SCHEMA_VERSION}"
            )));
        }
        if version < LEGACY_SCHEMA_VERSION {
            return Err(schema_refusal(format!(
                "unsupported database version {version}"
            )));
        }
        match version {
            LEGACY_SCHEMA_VERSION => {
                validate_legacy_schema(connection)?;
                migrate_legacy_schema(connection)?;
            }
            PREVIOUS_SCHEMA_VERSION => {
                validate_previous_schema(connection)?;
                migrate_previous_schema(connection)?;
            }
            TOOL_SCHEMA_VERSION => {
                validate_tool_schema(connection)?;
                migrate_tool_schema(connection)?;
                migrate_usage_schema(connection)?;
            }
            USAGE_SCHEMA_VERSION => {
                migrate_usage_schema(connection)?;
            }
            ARCHIVE_SCHEMA_VERSION => {
                validate_archive_schema(connection)?;
            }
            SESSIONS_REVISION_SCHEMA_VERSION => {
                validate_sessions_revision_schema(connection)?;
            }
            _ => {}
        }
        if read_schema_version(connection)? < SESSIONS_REVISION_SCHEMA_VERSION {
            migrate_archive_schema(connection)?;
        }
        if read_schema_version(connection)? < SCHEMA_VERSION {
            migrate_sessions_revision_schema(connection)?;
        }
        validate_current_schema(connection)?;
        return Ok(());
    }

    if has_legacy_schema_shape(connection)? {
        validate_legacy_schema(connection)?;
        migrate_unversioned_schema(connection)?;
        migrate_archive_schema(connection)?;
        migrate_sessions_revision_schema(connection)?;
        validate_current_schema(connection)?;
        return Ok(());
    }

    Err(schema_refusal(
        "database has no recognized schema version and was not a known legacy state",
    ))
}

fn create_current_schema(connection: &Connection) -> Result<(), AppError> {
    let schema = format!(
        "CREATE TABLE schema_version (
             version INTEGER NOT NULL CHECK (version > 0)
         );
         INSERT INTO schema_version (version) VALUES ({SCHEMA_VERSION});
         CREATE TABLE sessions (
             id TEXT PRIMARY KEY,
             profile TEXT NOT NULL,
             model TEXT NOT NULL,
             title TEXT,
             started_at INTEGER NOT NULL,
             ended_at INTEGER,
             end_reason TEXT,
             archived INTEGER NOT NULL DEFAULT 0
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
         {SEARCH_INDEX_DDL};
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
         PRAGMA user_version = {SCHEMA_VERSION};"
    );
    connection.execute_batch(&schema)?;
    create_session_journal(connection)?;
    Ok(())
}

fn create_session_journal(connection: &Connection) -> Result<(), AppError> {
    connection.execute_batch(SESSION_JOURNAL_TABLES_DDL)?;
    for name in SESSION_JOURNAL_TRIGGER_NAMES {
        connection.execute_batch(&format!("DROP TRIGGER IF EXISTS {name};"))?;
        let sql = session_journal_trigger_sql(name, false)
            .ok_or_else(|| schema_refusal(format!("unknown trigger: {name}")))?;
        connection.execute_batch(&sql)?;
    }
    Ok(())
}

fn migrate_sessions_revision_schema(connection: &Connection) -> Result<(), AppError> {
    create_session_journal(connection)?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version < ?1",
        params![SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    Ok(())
}

fn migrate_unversioned_schema(connection: &Connection) -> Result<(), AppError> {
    let user_version = sqlite_user_version(connection)?;
    if user_version != 0 {
        return Err(schema_refusal(format!(
            "unversioned database has unexpected SQLite user_version {user_version}"
        )));
    }
    let session_columns = table_column_names(connection, "sessions")?;
    if session_columns.len() == 6 {
        connection.execute("ALTER TABLE sessions ADD COLUMN end_reason TEXT", [])?;
    }
    migrate_messages_to_current(connection)?;
    create_search_index(connection)?;
    create_usage_table(connection)?;
    connection.execute_batch(&format!(
        "CREATE TABLE schema_version (
             version INTEGER NOT NULL CHECK (version > 0)
         );
         INSERT INTO schema_version (version) VALUES ({ARCHIVE_SCHEMA_VERSION});
         PRAGMA user_version = {ARCHIVE_SCHEMA_VERSION};"
    ))?;
    Ok(())
}

fn migrate_legacy_schema(connection: &Connection) -> Result<(), AppError> {
    connection.execute("ALTER TABLE sessions ADD COLUMN end_reason TEXT", [])?;
    migrate_messages_to_current(connection)?;
    create_search_index(connection)?;
    create_usage_table(connection)?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version = ?2",
        params![ARCHIVE_SCHEMA_VERSION, LEGACY_SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!("PRAGMA user_version = {ARCHIVE_SCHEMA_VERSION};"))?;
    Ok(())
}

fn migrate_previous_schema(connection: &Connection) -> Result<(), AppError> {
    migrate_messages_to_current(connection)?;
    create_search_index(connection)?;
    create_usage_table(connection)?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version = ?2",
        params![ARCHIVE_SCHEMA_VERSION, PREVIOUS_SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!("PRAGMA user_version = {ARCHIVE_SCHEMA_VERSION};"))?;
    Ok(())
}

/// v3 -> v4: add the FTS5 index and backfill every stored message. Running against an
/// index that already exists (a retried migration inside a rolled-back transaction) inserts
/// only the rows that are missing by message id, so it is idempotent.
fn migrate_tool_schema(connection: &Connection) -> Result<(), AppError> {
    create_search_index(connection)?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version = ?2",
        params![USAGE_SCHEMA_VERSION, TOOL_SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!("PRAGMA user_version = {USAGE_SCHEMA_VERSION};"))?;
    Ok(())
}

fn create_search_index(connection: &Connection) -> Result<(), AppError> {
    connection
        .execute_batch(&format!("{SEARCH_INDEX_DDL};"))
        .map_err(|error| match error {
            rusqlite::Error::SqliteFailure(_, Some(message))
                if message.contains("no such module: fts5") =>
            {
                AppError::InvalidInput(
                    "persistence requires a SQLite build compiled with FTS5".to_owned(),
                )
            }
            error => error.into(),
        })?;
    connection.execute(
        "INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
         SELECT id, content, COALESCE(tool_name, ''), COALESCE(tool_calls, '')
         FROM messages
         WHERE id NOT IN (SELECT rowid FROM message_fts)",
        [],
    )?;
    Ok(())
}

fn create_usage_table(connection: &Connection) -> Result<(), AppError> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage (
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
    )?;
    Ok(())
}

/// v4 -> v5: add the token/cost ledger. Idempotent so a retried migration is safe.
fn migrate_usage_schema(connection: &Connection) -> Result<(), AppError> {
    create_usage_table(connection)?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version < ?1",
        params![ARCHIVE_SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!("PRAGMA user_version = {ARCHIVE_SCHEMA_VERSION};"))?;
    Ok(())
}

/// v5 -> v6: add the durable archive flag. The v1-v4 branch migrations all end at v5;
/// the sessions-list revision migration stamps the current schema version.
fn migrate_archive_schema(connection: &Connection) -> Result<(), AppError> {
    connection.execute(
        "ALTER TABLE sessions ADD COLUMN archived INTEGER NOT NULL DEFAULT 0",
        [],
    )?;
    connection.execute(
        "UPDATE schema_version SET version = ?1 WHERE version < ?1",
        params![SESSIONS_REVISION_SCHEMA_VERSION],
    )?;
    connection.execute_batch(&format!(
        "PRAGMA user_version = {SESSIONS_REVISION_SCHEMA_VERSION};"
    ))?;
    Ok(())
}

/// Rebuild the messages table with the v3 role vocabulary and tool columns.
/// A rebuild (rather than only ALTER ADD COLUMN) is required because SQLite
/// cannot widen a CHECK constraint in place.
fn migrate_messages_to_current(connection: &Connection) -> Result<(), AppError> {
    connection.execute_batch(
        "CREATE TABLE messages_v3 (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
             role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'tool')),
             content TEXT NOT NULL,
             created_at INTEGER NOT NULL,
             tool_name TEXT,
             tool_call_id TEXT,
             tool_calls TEXT
         );
         INSERT INTO messages_v3 (id, session_id, role, content, created_at)
             SELECT id, session_id, role, content, created_at FROM messages;
         DROP TABLE messages;
         ALTER TABLE messages_v3 RENAME TO messages;
         CREATE INDEX idx_messages_session ON messages(session_id, id);
         UPDATE sqlite_sequence
             SET seq = COALESCE((SELECT MAX(id) FROM messages), 0)
             WHERE name = 'messages';",
    )?;
    Ok(())
}

fn has_legacy_schema_shape(connection: &Connection) -> Result<bool, AppError> {
    let tables = user_tables(connection)?;
    if !table_exists(&tables, "sessions") || !table_exists(&tables, "messages") {
        return Ok(false);
    }
    if tables.len() != 2 {
        return Ok(false);
    }
    let session_columns = table_column_names(connection, "sessions")?;
    let message_columns = table_column_names(connection, "messages")?;
    Ok(
        session_columns == ["id", "profile", "model", "title", "started_at", "ended_at"]
            && message_columns == ["id", "session_id", "role", "content", "created_at"],
    )
}

fn validate_legacy_schema(connection: &Connection) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "sessions",
        &[
            ("id", "TEXT", false, true),
            ("profile", "TEXT", true, false),
            ("model", "TEXT", true, false),
            ("title", "TEXT", false, false),
            ("started_at", "INTEGER", true, false),
            ("ended_at", "INTEGER", false, false),
        ],
    )?;
    validate_legacy_message_table(connection)?;
    validate_common_objects(connection)?;
    Ok(())
}

fn validate_previous_schema(connection: &Connection) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "schema_version",
        &[("version", "INTEGER", true, false)],
    )?;
    validate_table_layout(
        connection,
        "sessions",
        &[
            ("id", "TEXT", false, true),
            ("profile", "TEXT", true, false),
            ("model", "TEXT", true, false),
            ("title", "TEXT", false, false),
            ("started_at", "INTEGER", true, false),
            ("ended_at", "INTEGER", false, false),
            ("end_reason", "TEXT", false, false),
        ],
    )?;
    validate_legacy_message_table(connection)?;
    validate_common_objects(connection)?;
    Ok(())
}

fn validate_tool_schema(connection: &Connection) -> Result<(), AppError> {
    let tables = user_tables(connection)?;
    let expected = ["messages", "schema_version", "sessions"];
    if tables != expected {
        return Err(schema_refusal(format!("unexpected table set: {tables:?}")));
    }
    validate_core_schema(connection)?;
    validate_schema_stamp(connection, TOOL_SCHEMA_VERSION)?;
    validate_integrity(connection)
}

fn validate_current_schema(connection: &Connection) -> Result<(), AppError> {
    validate_usage_schema_shape_impl(connection, SCHEMA_VERSION, true, true, true)
}

const VALIDATION_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
const VALIDATION_CACHE_MAX: usize = 64;

#[derive(Clone, PartialEq, Eq)]
struct ValidationStamp {
    main: Option<(u64, Option<std::time::SystemTime>)>,
    wal: Option<(u64, Option<std::time::SystemTime>)>,
    user_version: i64,
    schema_version: i64,
}

fn file_validation_stamp(path: &Path) -> Option<(u64, Option<std::time::SystemTime>)> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()))
}

fn connection_validation_key(connection: &Connection) -> Option<(PathBuf, ValidationStamp)> {
    let raw = connection.path()?;
    if raw.is_empty() || raw == ":memory:" {
        return None;
    }
    let path = PathBuf::from(raw);
    let mut wal_path = path.as_os_str().to_os_string();
    wal_path.push("-wal");
    let user_version = sqlite_user_version(connection).ok()?;
    let schema_version: i64 = connection
        .query_row("PRAGMA schema_version", [], |row| row.get(0))
        .ok()?;
    Some((
        path.clone(),
        ValidationStamp {
            main: file_validation_stamp(&path),
            wal: file_validation_stamp(Path::new(&wal_path)),
            user_version,
            schema_version,
        },
    ))
}

static VALIDATION_CACHE: std::sync::Mutex<Vec<(PathBuf, ValidationStamp, std::time::Instant)>> =
    std::sync::Mutex::new(Vec::new());

fn validation_cache_fresh(connection: &Connection) -> bool {
    let Some((path, stamp)) = connection_validation_key(connection) else {
        return false;
    };
    let now = std::time::Instant::now();
    let Ok(mut cache) = VALIDATION_CACHE.lock() else {
        return false;
    };
    cache.retain(|(_, _, at)| now.saturating_duration_since(*at) < VALIDATION_CACHE_TTL);
    cache
        .iter()
        .any(|(entry_path, entry_stamp, _)| *entry_path == path && *entry_stamp == stamp)
}

fn remember_validated(connection: &Connection) {
    let Some((path, stamp)) = connection_validation_key(connection) else {
        return;
    };
    let Ok(mut cache) = VALIDATION_CACHE.lock() else {
        return;
    };
    cache.retain(|(entry_path, _, _)| *entry_path != path);
    cache.push((path, stamp, std::time::Instant::now()));
    if cache.len() > VALIDATION_CACHE_MAX {
        let excess = cache.len() - VALIDATION_CACHE_MAX;
        cache.drain(0..excess);
    }
}

/// v5 validation before the archive migration: identical to current except the sessions table
/// does not yet carry `archived`.
fn validate_archive_schema(connection: &Connection) -> Result<(), AppError> {
    validate_usage_schema_shape(connection, ARCHIVE_SCHEMA_VERSION, false, false)
}

/// v6 validation before the sessions-list revision migration.
fn validate_sessions_revision_schema(connection: &Connection) -> Result<(), AppError> {
    validate_usage_schema_shape(connection, SESSIONS_REVISION_SCHEMA_VERSION, true, false)
}

fn validate_usage_schema_shape(
    connection: &Connection,
    expected_stamp: i64,
    has_archived: bool,
    has_journal: bool,
) -> Result<(), AppError> {
    validate_usage_schema_shape_impl(connection, expected_stamp, has_archived, has_journal, false)
}

fn validate_usage_schema_shape_impl(
    connection: &Connection,
    expected_stamp: i64,
    has_archived: bool,
    has_journal: bool,
    allow_validation_cache: bool,
) -> Result<(), AppError> {
    let tables = user_tables(connection)?;
    if !tables.iter().any(|table| table == SEARCH_INDEX_NAME) {
        return Err(schema_refusal(format!(
            "required search index is missing: {SEARCH_INDEX_NAME}"
        )));
    }
    let shadow_tables: Vec<&str> = tables
        .iter()
        .filter(|table| table.starts_with("message_fts_"))
        .map(String::as_str)
        .collect();
    if shadow_tables != SEARCH_INDEX_SHADOW_TABLES {
        return Err(schema_refusal(format!(
            "search index shadow tables are incompatible: {shadow_tables:?}"
        )));
    }
    let base_tables: Vec<&str> = tables
        .iter()
        .filter(|table| !table.starts_with("message_fts_"))
        .map(String::as_str)
        .collect();
    let expected: &[&str] = if has_journal {
        &[
            "message_fts",
            "messages",
            "schema_version",
            "sessions",
            "sessions_change_journal",
            "state_meta",
            "usage",
        ]
    } else {
        &[
            "message_fts",
            "messages",
            "schema_version",
            "sessions",
            "usage",
        ]
    };
    if base_tables != expected {
        return Err(schema_refusal(format!(
            "unexpected table set: {base_tables:?}"
        )));
    }
    validate_core_schema_with_archive(connection, has_archived)?;
    validate_usage_table(connection)?;
    validate_session_journal(connection, has_journal)?;
    validate_schema_stamp(connection, expected_stamp)?;
    if allow_validation_cache && validation_cache_fresh(connection) {
        return validate_search_index_shape(connection);
    }
    // Integrity first: a foreign-key or page corruption refusal must win over the derived
    // index's row-count check, which a raw insert by a repair tool would also trip.
    validate_integrity(connection)?;
    validate_search_index(connection)?;
    if allow_validation_cache {
        remember_validated(connection);
    }
    Ok(())
}

fn validate_core_schema(connection: &Connection) -> Result<(), AppError> {
    validate_core_schema_with_archive(connection, false)
}

fn validate_core_schema_with_archive(
    connection: &Connection,
    has_archived: bool,
) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "schema_version",
        &[("version", "INTEGER", true, false)],
    )?;
    if has_archived {
        validate_table_layout(
            connection,
            "sessions",
            &[
                ("id", "TEXT", false, true),
                ("profile", "TEXT", true, false),
                ("model", "TEXT", true, false),
                ("title", "TEXT", false, false),
                ("started_at", "INTEGER", true, false),
                ("ended_at", "INTEGER", false, false),
                ("end_reason", "TEXT", false, false),
                ("archived", "INTEGER", true, false),
            ],
        )?;
    } else {
        validate_table_layout(
            connection,
            "sessions",
            &[
                ("id", "TEXT", false, true),
                ("profile", "TEXT", true, false),
                ("model", "TEXT", true, false),
                ("title", "TEXT", false, false),
                ("started_at", "INTEGER", true, false),
                ("ended_at", "INTEGER", false, false),
                ("end_reason", "TEXT", false, false),
            ],
        )?;
    }
    validate_message_table(connection)?;
    validate_common_objects(connection)
}

fn validate_schema_stamp(connection: &Connection, expected: i64) -> Result<(), AppError> {
    if sqlite_user_version(connection)? != expected {
        return Err(schema_refusal(
            "SQLite user_version does not match schema_version",
        ));
    }
    let row_count: i64 =
        connection.query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))?;
    if row_count != 1 {
        return Err(schema_refusal(
            "schema_version must contain exactly one version row",
        ));
    }
    let (version, value_type) = schema_version_cell(connection)?;
    if version != expected || value_type != "integer" {
        return Err(schema_refusal(format!(
            "schema_version contains {version:?} ({value_type})"
        )));
    }
    Ok(())
}

fn validate_search_index_shape(connection: &Connection) -> Result<(), AppError> {
    let sql: String = connection.query_row(
        "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = ?1",
        params![SEARCH_INDEX_NAME],
        |row| row.get(0),
    )?;
    let normalized: String = sql
        .split_whitespace()
        .collect::<String>()
        .to_ascii_lowercase();
    if !normalized.contains("usingfts5(") {
        return Err(schema_refusal("search index is not an FTS5 table"));
    }
    let columns = table_column_names(connection, SEARCH_INDEX_NAME)?;
    if columns != ["content", "tool_name", "tool_calls"] {
        return Err(schema_refusal("search index columns are incompatible"));
    }
    Ok(())
}

fn validate_search_index(connection: &Connection) -> Result<(), AppError> {
    validate_search_index_shape(connection)?;
    let indexed: i64 =
        connection.query_row("SELECT COUNT(*) FROM message_fts", [], |row| row.get(0))?;
    let stored: i64 =
        connection.query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))?;
    if indexed != stored {
        return Err(schema_refusal("search index is out of sync with messages"));
    }
    Ok(())
}

fn validate_usage_table(connection: &Connection) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "usage",
        &[
            ("session_id", "TEXT", false, true),
            ("prompt_tokens", "INTEGER", true, false),
            ("completion_tokens", "INTEGER", true, false),
            ("cached_tokens", "INTEGER", true, false),
            ("cache_creation_tokens", "INTEGER", true, false),
            ("reasoning_tokens", "INTEGER", true, false),
            ("calls", "INTEGER", true, false),
            ("priced_calls", "INTEGER", true, false),
            ("unpriced_calls", "INTEGER", true, false),
            ("cost_usd", "REAL", true, false),
        ],
    )
}

fn validate_message_table(connection: &Connection) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "messages",
        &[
            ("id", "INTEGER", false, true),
            ("session_id", "TEXT", true, false),
            ("role", "TEXT", true, false),
            ("content", "TEXT", true, false),
            ("created_at", "INTEGER", true, false),
            ("tool_name", "TEXT", false, false),
            ("tool_call_id", "TEXT", false, false),
            ("tool_calls", "TEXT", false, false),
        ],
    )?;
    validate_message_constraints(connection, "check(rolein('user','assistant','tool'))")
}

fn validate_legacy_message_table(connection: &Connection) -> Result<(), AppError> {
    validate_table_layout(
        connection,
        "messages",
        &[
            ("id", "INTEGER", false, true),
            ("session_id", "TEXT", true, false),
            ("role", "TEXT", true, false),
            ("content", "TEXT", true, false),
            ("created_at", "INTEGER", true, false),
        ],
    )?;
    validate_message_constraints(connection, "check(rolein('user','assistant'))")
}

fn validate_message_constraints(connection: &Connection, role_check: &str) -> Result<(), AppError> {
    let sql: String = connection.query_row(
        "SELECT lower(sql) FROM sqlite_master WHERE type = 'table' AND name = 'messages'",
        [],
        |row| row.get(0),
    )?;
    let normalized: String = sql.split_whitespace().collect();
    if !normalized.contains("autoincrement")
        || !normalized.contains(role_check)
        || !normalized.contains("session_idtextnotnullreferencessessions(id)ondeletecascade")
    {
        return Err(schema_refusal(
            "messages table constraints are incompatible",
        ));
    }
    Ok(())
}

fn validate_session_journal(connection: &Connection, present: bool) -> Result<(), AppError> {
    let mut statement = connection.prepare(
        "SELECT name, sql
         FROM sqlite_master
         WHERE type = 'trigger' AND name NOT LIKE 'sqlite_%'
         ORDER BY name",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
    })?;
    let triggers = rows
        .collect::<Result<Vec<(String, Option<String>)>, _>>()
        .map_err(AppError::from)?;
    if !present {
        if !triggers.is_empty() {
            return Err(schema_refusal(format!(
                "unexpected triggers on pre-revision schema: {:?}",
                triggers
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>()
            )));
        }
        return Ok(());
    }
    let names: Vec<&str> = triggers.iter().map(|(name, _)| name.as_str()).collect();
    if names != SESSION_JOURNAL_TRIGGER_NAMES {
        return Err(schema_refusal(format!(
            "sessions-list revision triggers are incompatible: {names:?}"
        )));
    }
    for (name, sql) in &triggers {
        let expected = session_journal_trigger_sql(name, false)
            .ok_or_else(|| schema_refusal(format!("unknown trigger: {name}")))?;
        if normalize_sql(sql.as_deref().unwrap_or("")) != normalize_sql(&expected) {
            return Err(schema_refusal(format!(
                "sessions-list revision trigger {name} is incompatible"
            )));
        }
    }
    validate_table_layout(
        connection,
        "state_meta",
        &[("key", "TEXT", false, true), ("value", "TEXT", true, false)],
    )?;
    validate_table_layout(
        connection,
        "sessions_change_journal",
        &[
            ("revision", "INTEGER", false, true),
            ("session_id", "TEXT", true, false),
        ],
    )?;
    let revision_value: Option<String> = connection
        .query_row(
            "SELECT value FROM state_meta WHERE key = ?1",
            params![SESSION_LIST_REVISION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(revision_value) = revision_value {
        let parsed: i64 = revision_value
            .parse()
            .map_err(|_| schema_refusal("sessions_list_revision state is not an integer"))?;
        if parsed < 0 {
            return Err(schema_refusal("sessions_list_revision state is negative"));
        }
    }
    Ok(())
}

fn validate_common_objects(connection: &Connection) -> Result<(), AppError> {
    for name in ["idx_messages_session", "idx_sessions_started"] {
        let present: i64 = connection.query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
            params![name],
            |row| row.get(0),
        )?;
        if present != 1 {
            return Err(schema_refusal(format!("required index is missing: {name}")));
        }
    }
    Ok(())
}

fn validate_integrity(connection: &Connection) -> Result<(), AppError> {
    let integrity: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    if integrity != "ok" {
        return Err(schema_refusal(format!(
            "SQLite integrity_check failed: {integrity}"
        )));
    }
    let mut foreign_keys = connection.prepare("PRAGMA foreign_key_check")?;
    let mut rows = foreign_keys.query([])?;
    if rows.next()?.is_some() {
        return Err(schema_refusal("foreign key check failed"));
    }
    Ok(())
}

fn validate_table_layout(
    connection: &Connection,
    table: &str,
    expected: &[(&str, &str, bool, bool)],
) -> Result<(), AppError> {
    let columns = table_columns(connection, table)?;
    if columns.len() != expected.len() {
        return Err(schema_refusal(format!(
            "{table} has {} columns; expected {}",
            columns.len(),
            expected.len()
        )));
    }
    for (column, (name, sql_type, not_null, primary_key)) in columns.iter().zip(expected) {
        if column.name != *name
            || !column.sql_type.eq_ignore_ascii_case(sql_type)
            || column.not_null != *not_null
            || column.primary_key != *primary_key
        {
            return Err(schema_refusal(format!(
                "{table} column {} is incompatible",
                column.name
            )));
        }
    }
    Ok(())
}

#[derive(Debug)]
struct ColumnInfo {
    name: String,
    sql_type: String,
    not_null: bool,
    primary_key: bool,
}

fn table_columns(connection: &Connection, table: &str) -> Result<Vec<ColumnInfo>, AppError> {
    let pragma = match table {
        "schema_version" => "PRAGMA table_info(schema_version)",
        "sessions" => "PRAGMA table_info(sessions)",
        "messages" => "PRAGMA table_info(messages)",
        "message_fts" => "PRAGMA table_info(message_fts)",
        "usage" => "PRAGMA table_info(usage)",
        "state_meta" => "PRAGMA table_info(state_meta)",
        "sessions_change_journal" => "PRAGMA table_info(sessions_change_journal)",
        _ => return Err(schema_refusal(format!("unknown table: {table}"))),
    };
    let mut statement = connection.prepare(pragma)?;
    let rows = statement.query_map([], |row| {
        Ok(ColumnInfo {
            name: row.get(1)?,
            sql_type: row.get(2)?,
            not_null: row.get::<_, i64>(3)? != 0,
            primary_key: row.get::<_, i64>(5)? != 0,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
}

fn table_column_names(connection: &Connection, table: &str) -> Result<Vec<String>, AppError> {
    Ok(table_columns(connection, table)?
        .into_iter()
        .map(|column| column.name)
        .collect())
}

fn user_tables(connection: &Connection) -> Result<Vec<String>, AppError> {
    let mut statement = connection.prepare(
        "SELECT name
         FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         ORDER BY name",
    )?;
    let rows = statement.query_map([], |row| row.get(0))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(AppError::from)
}

fn table_exists(tables: &[String], name: &str) -> bool {
    tables.iter().any(|table| table == name)
}

fn reject_unexpected_objects(connection: &Connection) -> Result<(), AppError> {
    let mut statement = connection.prepare(
        "SELECT type, name, sql
         FROM sqlite_master
         WHERE name NOT LIKE 'sqlite_%'
           AND type IN ('trigger', 'view')",
    )?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let object_type: String = row.get(0)?;
        let name: String = row.get(1)?;
        let sql: Option<String> = row.get(2)?;
        if object_type == "trigger" {
            if let Some(expected) = session_journal_trigger_sql(&name, false) {
                if normalize_sql(sql.as_deref().unwrap_or("")) == normalize_sql(&expected) {
                    continue;
                }
            }
        }
        return Err(schema_refusal(format!(
            "unsupported SQLite object {object_type} {name}"
        )));
    }
    Ok(())
}

fn read_schema_version(connection: &Connection) -> Result<i64, AppError> {
    let columns = table_column_names(connection, "schema_version")?;
    if columns != ["version"] {
        return Err(schema_refusal(
            "schema_version table has an incompatible layout",
        ));
    }
    let row_count: i64 =
        connection.query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))?;
    if row_count != 1 {
        return Err(schema_refusal(
            "schema_version must contain exactly one version row",
        ));
    }
    let (version, value_type) = schema_version_cell(connection)?;
    if value_type != "integer" {
        return Err(schema_refusal("schema_version value is not an integer"));
    }
    Ok(version)
}

/// Read the single `schema_version.version` cell without letting a corrupt storage class surface as
/// a raw rusqlite conversion error: a non-integer cell is a schema refusal with the table intact.
fn schema_version_cell(connection: &Connection) -> Result<(i64, String), AppError> {
    let (value, value_type): (rusqlite::types::Value, String) = connection.query_row(
        "SELECT version, typeof(version) FROM schema_version",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    match value {
        rusqlite::types::Value::Integer(version) => Ok((version, value_type)),
        _ => Err(schema_refusal("schema_version value is not an integer")),
    }
}

fn sqlite_user_version(connection: &Connection) -> Result<i64, AppError> {
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(AppError::from)
}

fn schema_refusal(message: impl Into<String>) -> AppError {
    AppError::InvalidInput(format!("persistence schema refusal: {}", message.into()))
}

#[cfg(test)]
mod validation_cache_tests {
    use super::{
        connection_validation_key, validate_current_schema, validation_cache_fresh, SessionStore,
        VALIDATION_CACHE,
    };
    use crate::home::ProfileHome;
    use rusqlite::Connection;
    use std::fs;
    use std::path::PathBuf;

    fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "hermex-persistence-validation-{}-{label}-{}",
            std::process::id(),
            crate::web_common::random_hex(4)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        let home =
            ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
                .expect("profile home");
        home.ensure().expect("ensure profile");
        (home, root)
    }

    #[test]
    fn fresh_store_validates_and_populates_cache_then_corruption_is_refused() {
        let (home, root) = temp_home("corruption");
        if let Ok(mut cache) = VALIDATION_CACHE.lock() {
            cache.clear();
        }
        let session_id = {
            let store = SessionStore::open(&home).expect("fresh store");
            let id = store
                .create_session("default", "test-model", Some("validation"))
                .expect("session");
            store
                .append_message(&id, "user", "hello validation")
                .expect("message");
            id
        };
        let connection = Connection::open(home.state_path()).expect("raw connection");
        validate_current_schema(&connection).expect("fresh schema validates");
        assert!(
            validation_cache_fresh(&connection),
            "successful validation must remember the validated stamp"
        );
        let planted = connection_validation_key(&connection).expect("validation key");
        assert!(
            planted.1.wal.is_some() || planted.1.main.is_some(),
            "stamp must observe the database file metadata"
        );

        // External raw SQL that breaks the derived search index advances the DB/WAL metadata
        // stamp, so the 60s cache entry no longer matches and full validation refuses it.
        connection
            .execute("DELETE FROM message_fts WHERE rowid = 1", [])
            .expect("break index");
        assert!(
            !validation_cache_fresh(&connection),
            "raw external write must invalidate the cached stamp"
        );
        let error = validate_current_schema(&connection).expect_err("index mismatch refused");
        assert!(
            format!("{error}").contains("search index is out of sync"),
            "{error}"
        );

        // Rebuild the index so only the integrity/FK checks can fail, then corrupt a foreign key
        // with a raw insert while bypassing triggers (foreign_keys=OFF on this connection).
        connection
            .execute(
                "INSERT INTO message_fts (rowid, content, tool_name, tool_calls)
                 SELECT id, content, tool_name, tool_calls FROM messages",
                [],
            )
            .expect("rebuild index");
        connection
            .pragma_update(None, "foreign_keys", false)
            .expect("disable fk");
        connection
            .execute(
                "INSERT INTO messages (session_id, role, content, created_at)
                 VALUES ('missing-session', 'user', 'orphan', 1)",
                [],
            )
            .expect("orphan message");
        let error = validate_current_schema(&connection).expect_err("orphan FK refused");
        assert!(
            format!("{error}").contains("foreign key check failed"),
            "{error}"
        );

        // A fresh store still opens and validates; its key is distinct from the corrupted DB.
        let other = temp_home("fresh-after-corruption");
        let reopened = SessionStore::open(&other.0).expect("second fresh store");
        validate_current_schema(&reopened.connection).expect("fresh store validates");
        let other_key = connection_validation_key(&reopened.connection).expect("other key");
        let corrupted_key = connection_validation_key(&connection).expect("corrupted key");
        assert_ne!(other_key.0, corrupted_key.0);
        assert!(
            validation_cache_fresh(&reopened.connection),
            "fresh store validation is cached under its own metadata stamp"
        );
        drop(reopened);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(other.1);
        let _ = session_id;
    }
}
