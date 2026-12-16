//! Kanban board tools (`kanban_*`, 15 tools).
//!
//! Ported from the pinned oracle's `tools/kanban_tools.py` handlers on top
//! of the oracle's `hermes_cli/kanban_db.py` schema. The board lives in the
//! selected profile's home (`<home>/kanban.db`); every handler requires a
//! profile-bound runtime and fails closed on an unbound one.
//!
//! Dispatcher/worker identity: the oracle derives the acting task and run
//! from `HERMES_KANBAN_TASK` / `HERMES_KANBAN_RUN_ID` environment. This port
//! has no dispatcher spawning workers yet, so env-less calls follow the
//! oracle's env-less paths: `kanban_complete`/`block`/`schedule`/
//! `request_review`/`request_changes`/`heartbeat` mutate a task only in a
//! transitional status with no live claim (the oracle enforces the same
//! fence via `LiveClaimError` for `complete_task`), `kanban_show` without a
//! task id returns the guidance payload, and `kanban_comment` requires an
//! explicit `task_id`. When the env vars ARE set (a future dispatcher),
//! ownership is enforced against `current_run_id` the same way.

use super::profile::bound_home;
use super::web;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rusqlite::{params, Connection, OptionalExtension, Transaction};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

const DEFAULT_LIST_LIMIT: i64 = 50;
const MAX_LIST_LIMIT: i64 = 200;
const MAX_ATTACHMENT_BYTES: usize = 25 * 1024 * 1024;
const BLOCK_KINDS: &[&str] = &["dependency", "needs_input", "capability", "transient"];
const GOAL_BLOCK_ALLOWED: &[&str] = &["dependency", "needs_input"];
const WORKSPACE_KINDS: &[&str] = &["scratch", "worktree", "dir"];
const INITIAL_STATUSES: &[&str] = &["running", "blocked"];
const BLOCK_RECURRENCE_LIMIT: i64 = 2;

const TASK_FIELDS: &[&str] = &[
    "id",
    "title",
    "body",
    "assignee",
    "status",
    "tenant",
    "priority",
    "workspace_kind",
    "workspace_path",
    "created_by",
    "created_at",
    "started_at",
    "completed_at",
    "result",
    "current_run_id",
    "model_override",
    "provider_override",
    "completion_contract",
    "last_failure_error",
];
const TASK_SUMMARY_FIELDS: &[&str] = &[
    "id",
    "title",
    "assignee",
    "status",
    "priority",
    "tenant",
    "workspace_kind",
    "workspace_path",
    "project_id",
    "created_by",
    "created_at",
    "started_at",
    "completed_at",
    "current_run_id",
    "model_override",
    "provider_override",
];

const SCHEMA_SQL: &str = include_str!("kanban_schema.sql");

// ── helpers ────────────────────────────────────────────────────────────────

fn now_seconds() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments, message)
}

fn handler_error(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::HandlerError, message)
}

fn str_arg<'a>(args: &'a Value, name: &str) -> Option<&'a str> {
    args.get(name).and_then(Value::as_str)
}

fn trimmed_arg(args: &Value, name: &str) -> Option<String> {
    str_arg(args, name)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn require_text(args: &Value, name: &str, message: &str) -> Result<String, ToolError> {
    trimmed_arg(args, name).ok_or_else(|| invalid(message.to_owned()))
}

fn opt_int(args: &Value, name: &str) -> Result<Option<i64>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n
            .as_i64()
            .map(Some)
            .ok_or_else(|| invalid(format!("'{name}' must be an integer"))),
        Some(_) => Err(invalid(format!("'{name}' must be an integer"))),
    }
}

fn parse_bool(args: &Value, name: &str) -> Result<bool, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(false),
        Some(Value::Bool(b)) => Ok(*b),
        Some(Value::String(s)) => match s.trim().to_lowercase().as_str() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" | "" => Ok(false),
            _ => Err(invalid(format!("'{name}' must be a boolean"))),
        },
        Some(_) => Err(invalid(format!("'{name}' must be a boolean"))),
    }
}

fn str_list(args: &Value, name: &str) -> Result<Vec<String>, ToolError> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                match item.as_str() {
                    Some(s) => out.push(s.trim().to_owned()),
                    None => return Err(invalid(format!("'{name}' must be a list of strings"))),
                }
            }
            Ok(out)
        }
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(Vec::new())
            } else {
                Ok(vec![trimmed.to_owned()])
            }
        }
        Some(_) => Err(invalid(format!("'{name}' must be a list of strings"))),
    }
}

fn redact(text: &str) -> String {
    super::redact_text(text, &[]).0
}

fn redact_opt(text: Option<String>) -> Option<String> {
    text.map(|t| redact(&t))
}

fn redact_map(value: &Value) -> Map<String, Value> {
    let mut out = Map::new();
    if let Value::Object(m) = value {
        for (k, v) in m {
            out.insert(
                k.clone(),
                match v {
                    Value::String(s) => json!(redact(s)),
                    other => other.clone(),
                },
            );
        }
    }
    out
}

fn author_of(home: &crate::home::ProfileHome) -> String {
    home.name.clone()
}

fn env_trimmed(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn expand_user_path(raw: &str) -> PathBuf {
    let raw = raw.trim();
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn normalize_board_slug(raw: &str) -> Result<String, ToolError> {
    let slug = raw.trim().to_ascii_lowercase();
    let bytes = slug.as_bytes();
    let valid_len = (1..=64).contains(&bytes.len());
    let valid_first = bytes
        .first()
        .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    let valid_rest = bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-' || *b == b'_');
    if valid_len && valid_first && valid_rest {
        Ok(slug)
    } else {
        Err(invalid(format!(
            "invalid board slug '{raw}': must be 1-64 chars, lowercase alphanumerics / \
             hyphens / underscores, not starting with '-' or '_'"
        )))
    }
}

fn kanban_home(home: &crate::home::ProfileHome) -> PathBuf {
    env_trimmed("HERMES_KANBAN_HOME")
        .map(|p| expand_user_path(&p))
        .unwrap_or_else(|| home.home.clone())
}

fn boards_root(home: &crate::home::ProfileHome) -> PathBuf {
    kanban_home(home).join("kanban").join("boards")
}

fn board_dir(home: &crate::home::ProfileHome, slug: &str) -> PathBuf {
    boards_root(home).join(slug)
}

fn board_metadata_path(home: &crate::home::ProfileHome, slug: &str) -> PathBuf {
    board_dir(home, slug).join("board.json")
}

fn board_exists(home: &crate::home::ProfileHome, slug: &str) -> bool {
    slug == "default" || board_metadata_path(home, slug).is_file()
}

fn board_metadata_archived(path: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| v.get("archived").and_then(Value::as_bool))
        .unwrap_or(false)
}

fn read_board_archived(home: &crate::home::ProfileHome, slug: &str) -> bool {
    board_metadata_archived(&board_metadata_path(home, slug))
}

fn current_board(home: &crate::home::ProfileHome) -> String {
    let existing = |candidate: &str| -> Option<String> {
        let candidate = candidate.trim();
        if candidate.is_empty() {
            return None;
        }
        let slug = normalize_board_slug(candidate).ok()?;
        if !board_exists(home, &slug) || read_board_archived(home, &slug) {
            return None;
        }
        Some(slug)
    };
    if let Some(slug) = env_trimmed("HERMES_KANBAN_BOARD").and_then(|c| existing(&c)) {
        return slug;
    }
    let current_path = kanban_home(home).join("kanban").join("current");
    if let Ok(text) = std::fs::read_to_string(&current_path) {
        let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
        if let Some(slug) = existing(text) {
            return slug;
        }
    }
    "default".to_owned()
}

fn explicit_board_intent_pinned() -> bool {
    env_task_id().is_some() || env_trimmed("HERMES_DELEGATED_CHILD_CONTEXT").is_some()
}

fn board_path_for(
    home: &crate::home::ProfileHome,
    env_var: &str,
    explicit_slug: Option<&str>,
    default_parts: &[&str],
    leaf: &str,
    resolved_slug: &str,
) -> PathBuf {
    let pin = env_trimmed(env_var);
    if let Some(pin) = pin {
        if explicit_slug.is_none() || explicit_board_intent_pinned() {
            return expand_user_path(&pin);
        }
    }
    if resolved_slug == "default" {
        let mut path = kanban_home(home);
        for part in default_parts {
            path = path.join(part);
        }
        path
    } else {
        board_dir(home, resolved_slug).join(leaf)
    }
}

struct BoardRef {
    slug: String,
    path: PathBuf,
    explicit_board: bool,
}

fn resolve_board(
    home: &Arc<crate::home::ProfileHome>,
    args: &Value,
) -> Result<BoardRef, ToolError> {
    let explicit_raw = trimmed_arg(args, "board");
    let explicit_slug = match &explicit_raw {
        Some(raw) => Some(normalize_board_slug(raw)?),
        None => None,
    };
    let slug = match &explicit_slug {
        Some(s) => s.clone(),
        None => current_board(home),
    };
    let path = board_path_for(
        home,
        "HERMES_KANBAN_DB",
        explicit_slug.as_deref(),
        &["kanban.db"],
        "kanban.db",
        &slug,
    );
    if !path.exists() {
        match explicit_slug.as_deref() {
            None => {
                let tombstone = path.parent().map(|p| p.join("board.json"));
                if let Some(tombstone) = tombstone.filter(|p| p.exists()) {
                    if board_metadata_archived(&tombstone) {
                        let name = path
                            .parent()
                            .and_then(|p| p.file_name())
                            .and_then(|n| n.to_str())
                            .unwrap_or("default");
                        return Err(invalid(format!(
                            "kanban board '{name}' is archived; refusing to recreate its database"
                        )));
                    }
                }
            }
            Some(slug_for_refusal) if slug_for_refusal != "default" => {
                if read_board_archived(home, slug_for_refusal) {
                    return Err(invalid(format!(
                        "kanban board '{slug_for_refusal}' is archived; refusing to recreate \
                         its database"
                    )));
                }
                if !board_metadata_path(home, slug_for_refusal).exists() {
                    return Err(invalid(format!(
                        "kanban board '{slug_for_refusal}' does not exist; create it with \
                         `hermes kanban boards create {slug_for_refusal}`"
                    )));
                }
            }
            Some(_) => {}
        }
    }
    Ok(BoardRef {
        slug,
        path,
        explicit_board: explicit_slug.is_some(),
    })
}

fn attachments_root(home: &crate::home::ProfileHome, board: &BoardRef) -> PathBuf {
    board_path_for(
        home,
        "HERMES_KANBAN_ATTACHMENTS_ROOT",
        board.explicit_board.then_some(board.slug.as_str()),
        &["kanban", "attachments"],
        "attachments",
        &board.slug,
    )
}

fn workspaces_root(home: &crate::home::ProfileHome, board: &BoardRef) -> PathBuf {
    board_path_for(
        home,
        "HERMES_KANBAN_WORKSPACES_ROOT",
        board.explicit_board.then_some(board.slug.as_str()),
        &["kanban", "workspaces"],
        "workspaces",
        &board.slug,
    )
}

fn open_board(
    home: &Arc<crate::home::ProfileHome>,
    board: &BoardRef,
) -> Result<Connection, ToolError> {
    home.ensure()
        .map_err(|e| handler_error(format!("cannot ensure profile home: {e}")))?;
    if let Some(parent) = board.path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| handler_error(format!("cannot create board dir: {e}")))?;
    }
    let path = &board.path;
    let conn = Connection::open(path)
        .map_err(|e| handler_error(format!("cannot open kanban board {}: {e}", path.display())))?;
    conn.execute_batch(
        "PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;",
    )
    .map_err(|e| handler_error(format!("cannot initialize board pragmas: {e}")))?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| handler_error(format!("cannot initialize kanban schema: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(conn)
}

fn open_board_for(
    home: &Arc<crate::home::ProfileHome>,
    args: &Value,
) -> Result<(Connection, BoardRef), ToolError> {
    let board = resolve_board(home, args)?;
    let conn = open_board(home, &board)?;
    Ok((conn, board))
}

struct NotifyTarget {
    platform: String,
    chat_id: String,
    thread_id: Option<String>,
    user_id: Option<String>,
    user_id_alt: Option<String>,
    chat_type: Option<String>,
    notifier_profile: Option<String>,
    delivery_mode: Option<String>,
    delivery_metadata: Option<Value>,
}

fn session_env(name: &str) -> String {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .unwrap_or_default()
}

fn resolve_notify_target(home: &crate::home::ProfileHome) -> Option<NotifyTarget> {
    let mut platform = session_env("HERMES_SESSION_PLATFORM");
    let mut chat_id = session_env("HERMES_SESSION_CHAT_ID");
    if platform.is_empty() || chat_id.is_empty() {
        let session_key = session_env("HERMES_SESSION_KEY");
        if session_key.is_empty() {
            return None;
        }
        platform = "tui".to_owned();
        chat_id = session_key;
    }
    let chat_type = Some(session_env("HERMES_SESSION_CHAT_TYPE")).filter(|s| !s.is_empty());
    let thread_id = Some(session_env("HERMES_SESSION_THREAD_ID")).filter(|s| !s.is_empty());
    let message_id = session_env("HERMES_SESSION_MESSAGE_ID");
    let notifier_profile = Some(session_env("HERMES_SESSION_PROFILE"))
        .filter(|s| !s.is_empty())
        .or_else(|| Some(home.name.clone()));
    let mut metadata = Map::new();
    if let Some(t) = &thread_id {
        metadata.insert("thread_id".to_owned(), json!(t));
    }
    if let Some(t) = &chat_type {
        metadata.insert("chat_type".to_owned(), json!(t));
    }
    let scope_id = session_env("HERMES_SESSION_SCOPE_ID");
    if !scope_id.is_empty() {
        metadata.insert("scope_id".to_owned(), json!(scope_id));
    }
    let parent_chat_id = session_env("HERMES_SESSION_PARENT_CHAT_ID");
    if !parent_chat_id.is_empty() {
        metadata.insert("parent_chat_id".to_owned(), json!(parent_chat_id));
    }
    if platform.eq_ignore_ascii_case("telegram")
        && thread_id.is_some()
        && chat_type
            .as_deref()
            .map(|t| matches!(t.to_ascii_lowercase().as_str(), "dm" | "direct" | "private"))
            .unwrap_or(false)
    {
        metadata.insert("telegram_dm_topic_reply_fallback".to_owned(), json!(true));
        if let Some(tid) = &thread_id {
            if tid != "" && tid != "1" {
                metadata.insert("direct_messages_topic_id".to_owned(), json!(tid));
            }
        }
        if !message_id.is_empty() {
            metadata.insert("telegram_reply_to_message_id".to_owned(), json!(message_id));
        }
    }
    let delivery_metadata = if metadata.is_empty() {
        None
    } else {
        Some(Value::Object(metadata))
    };
    let user_id = Some(session_env("HERMES_SESSION_USER_ID")).filter(|s| !s.is_empty());
    let user_id_alt = Some(session_env("HERMES_SESSION_USER_ID_ALT")).filter(|s| !s.is_empty());
    let delivery_mode = if platform != "tui" {
        Some("notify+wake".to_owned())
    } else {
        None
    };
    Some(NotifyTarget {
        platform,
        chat_id,
        thread_id,
        user_id,
        user_id_alt,
        chat_type,
        notifier_profile,
        delivery_mode,
        delivery_metadata,
    })
}

fn auto_subscribe_enabled(home: &crate::home::ProfileHome) -> bool {
    let Ok(cfg) = crate::config::load(home, false) else {
        return true;
    };
    match crate::config::get(&cfg, "kanban.auto_subscribe_on_create") {
        None | Some(serde_yaml::Value::Null) => true,
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(serde_yaml::Value::Number(n)) => n.as_i64() != Some(0),
        Some(serde_yaml::Value::String(s)) => !matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "false" | "no" | "0" | "off" | ""
        ),
        Some(_) => true,
    }
}

fn encode_delivery_metadata(metadata: Option<&Value>, chat_type: Option<&str>) -> Option<String> {
    let mut map = Map::new();
    if let Some(Value::Object(existing)) = metadata {
        for (k, v) in existing {
            if v.is_string() || v.is_number() || v.is_boolean() {
                map.insert(k.clone(), v.clone());
            }
        }
    }
    if let Some(ct) = chat_type {
        if !ct.is_empty() {
            map.insert("chat_type".to_owned(), json!(ct));
        }
    }
    if map.is_empty() {
        None
    } else {
        serde_json::to_string(&Value::Object(map)).ok()
    }
}

fn add_notify_sub(
    conn: &Connection,
    task_id: &str,
    target: &NotifyTarget,
    now: i64,
) -> Result<(), ToolError> {
    const MODES: &[&str] = &["notify", "notify+wake", "wake"];
    let valid_mode = target
        .delivery_mode
        .as_deref()
        .filter(|m| MODES.contains(m));
    let insert_mode = valid_mode.unwrap_or(if target.platform == "api_server" {
        "notify+wake"
    } else {
        "notify"
    });
    let thread_key = target.thread_id.as_deref().unwrap_or("");
    let existing_metadata: Option<String> = conn
        .query_row(
            "SELECT delivery_metadata FROM kanban_notify_subs \
             WHERE task_id = ?1 AND platform = ?2 AND chat_id = ?3 AND thread_id = ?4",
            params![task_id, target.platform, target.chat_id, thread_key],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| handler_error(format!("notify lookup: {e}")))?
        .flatten();
    let parsed_existing: Option<Value> = existing_metadata
        .as_deref()
        .and_then(|s| serde_json::from_str::<Value>(s).ok());
    let merged_metadata: Option<Value> = match (parsed_existing, target.delivery_metadata.clone()) {
        (Some(Value::Object(mut a)), Some(Value::Object(b))) => {
            for (k, v) in b {
                a.insert(k, v);
            }
            Some(Value::Object(a))
        }
        (_, Some(v)) => Some(v),
        (Some(v), None) => Some(v),
        (None, None) => None,
    };
    let metadata_json =
        encode_delivery_metadata(merged_metadata.as_ref(), target.chat_type.as_deref());
    conn.execute(
        "INSERT OR IGNORE INTO kanban_notify_subs \
         (task_id, platform, chat_id, thread_id, user_id, user_id_alt, chat_type, \
          notifier_profile, delivery_mode, delivery_metadata, created_at, last_event_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, \
                 COALESCE((SELECT MAX(id) FROM task_events WHERE task_id = ?1), 0))",
        params![
            task_id,
            target.platform,
            target.chat_id,
            thread_key,
            target.user_id,
            target.user_id_alt,
            target.chat_type.clone().unwrap_or_else(|| "dm".to_owned()),
            target.notifier_profile,
            insert_mode,
            metadata_json,
            now,
        ],
    )
    .map_err(|e| handler_error(format!("notify insert: {e}")))?;
    for (column, value, fill_only) in [
        ("chat_type", target.chat_type.as_deref(), false),
        ("user_id", target.user_id.as_deref(), true),
        ("user_id_alt", target.user_id_alt.as_deref(), true),
        ("notifier_profile", target.notifier_profile.as_deref(), true),
        ("delivery_mode", valid_mode, false),
        ("delivery_metadata", metadata_json.as_deref(), false),
    ] {
        if value.is_none_or(|v| v.is_empty()) {
            continue;
        }
        let guard = if fill_only {
            format!(" AND ({column} IS NULL OR {column} = '')")
        } else {
            String::new()
        };
        let sql = format!(
            "UPDATE kanban_notify_subs SET {column} = ?1 WHERE task_id = ?2 AND platform = ?3 \
             AND chat_id = ?4 AND thread_id = ?5{guard}"
        );
        conn.execute(
            &sql,
            params![value, task_id, target.platform, target.chat_id, thread_key],
        )
        .map_err(|e| handler_error(format!("notify update: {e}")))?;
    }
    Ok(())
}

fn maybe_auto_subscribe(
    home: &Arc<crate::home::ProfileHome>,
    conn: &Connection,
    task_id: &str,
) -> bool {
    if !auto_subscribe_enabled(home) {
        return false;
    }
    let Some(target) = resolve_notify_target(home) else {
        return false;
    };
    let thread_key = target.thread_id.as_deref().unwrap_or("");
    let existing: Result<Option<i64>, rusqlite::Error> = conn
        .query_row(
            "SELECT 1 FROM kanban_notify_subs WHERE task_id = ?1 AND platform = ?2 \
             AND chat_id = ?3 AND thread_id = ?4",
            params![task_id, target.platform, target.chat_id, thread_key],
            |r| r.get::<_, i64>(0),
        )
        .optional();
    if matches!(existing, Ok(Some(_))) {
        return true;
    }
    match add_notify_sub(conn, task_id, &target, now_seconds()) {
        Ok(()) => true,
        Err(_) => false,
    }
}

fn inherit_notify_subs(
    conn: &Connection,
    child_id: &str,
    parents: &[String],
    now: i64,
) -> Result<(), ToolError> {
    let mut seen = BTreeSet::new();
    let parent_ids: Vec<&String> = parents
        .iter()
        .filter(|p| !p.is_empty() && seen.insert((*p).clone()))
        .collect();
    if parent_ids.is_empty() {
        return Ok(());
    }
    let cursor: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(id), 0) FROM task_events WHERE task_id = ?1",
            params![child_id],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(|e| handler_error(format!("notify cursor: {e}")))?
        .unwrap_or(0);
    for parent in parent_ids {
        conn.execute(
            "INSERT OR IGNORE INTO kanban_notify_subs \
             (task_id, platform, chat_id, thread_id, user_id, user_id_alt, chat_type, \
              notifier_profile, delivery_mode, delivery_metadata, created_at, last_event_id) \
             SELECT ?1, platform, chat_id, thread_id, user_id, user_id_alt, \
                    COALESCE(chat_type, 'dm'), notifier_profile, \
                    COALESCE(delivery_mode, 'notify'), delivery_metadata, ?2, ?3 \
             FROM kanban_notify_subs WHERE task_id = ?4",
            params![child_id, now, cursor, parent],
        )
        .map_err(|e| handler_error(format!("notify inherit: {e}")))?;
    }
    Ok(())
}

fn env_task_id() -> Option<String> {
    std::env::var("HERMES_KANBAN_TASK")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn env_run_id() -> Option<i64> {
    std::env::var("HERMES_KANBAN_RUN_ID")
        .ok()
        .and_then(|s| s.trim().parse::<i64>().ok())
}

fn delegated_child_context() -> bool {
    env_trimmed("HERMES_DELEGATED_CHILD_CONTEXT").is_some()
}

/// The card this dispatcher-owned worker owns; `None` for delegated children
/// and every other caller (the oracle gates this on context-local state too).
fn owned_kanban_task() -> Option<String> {
    if delegated_child_context() {
        return None;
    }
    env_task_id()
}

fn current_instantiation_epoch() -> String {
    let boot = std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .map(|s| s.trim().to_owned())
        .unwrap_or_default();
    let pid1 = std::fs::read_to_string("/proc/1/stat")
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, tail)| tail.split_whitespace().nth(19))
                .map(str::to_owned)
        })
        .unwrap_or_default();
    if boot.is_empty() && pid1.is_empty() {
        String::new()
    } else {
        format!("{boot}:{pid1}")
    }
}

// Mirrors hermes_cli.kanban_db_dispatch._worker_alive for the two cases the
// card carries: legacy rows with no fingerprint, the dispatcher's
// "unverified" marker, and integer/epoch-prefixed start fingerprints.
fn worker_alive(pid: i64, started_at: Option<&Value>) -> bool {
    if pid <= 0 {
        return false;
    }
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    let Some(ticks) = crate::cron::process_start_time(pid) else {
        return false;
    };
    match started_at {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) if s == "unverified" => true,
        Some(Value::String(s)) => {
            if let Some((epoch, tail)) = s.rsplit_once('|') {
                return tail.parse::<u64>().ok() == Some(ticks)
                    && epoch == current_instantiation_epoch();
            }
            s.trim().parse::<u64>().ok() == Some(ticks)
        }
        Some(Value::Number(n)) => n.as_u64() == Some(ticks),
        Some(_) => false,
    }
}

fn claim_is_live(task: &Map<String, Value>) -> bool {
    if task_status(task) != "running" {
        return false;
    }
    if matches!(task.get("claim_lock"), None | Some(Value::Null)) {
        return false;
    }
    let Some(pid) = task.get("worker_pid").and_then(Value::as_i64) else {
        return false;
    };
    worker_alive(pid, task.get("worker_started_at"))
}

fn stamp_worker_session_metadata(tid: &str, metadata: Option<Value>) -> Option<Value> {
    if owned_kanban_task().as_deref() != Some(tid) {
        return metadata;
    }
    let session_id = std::env::var("HERMES_SESSION_ID").unwrap_or_default();
    if session_id.is_empty() {
        return metadata;
    }
    let mut obj = match metadata {
        Some(Value::Object(map)) => map,
        _ => Map::new(),
    };
    obj.insert("worker_session_id".to_owned(), json!(session_id));
    Some(Value::Object(obj))
}

fn reject_delegated_child_mutation(tool_name: &str) -> Result<(), ToolError> {
    if delegated_child_context() {
        return Err(invalid(format!(
            "{tool_name} refused: delegate_task child agents are not Kanban run owners. \
             Return findings to the parent agent; the dispatcher worker or an explicitly \
             configured Kanban orchestrator must perform board mutations."
        )));
    }
    Ok(())
}

fn reject_inherited_task_mutation(tid: &str) -> Result<(), ToolError> {
    let env_tid = env_task_id();
    if let Some(env_tid) = env_tid {
        if tid == env_tid && owned_kanban_task().is_none() {
            return Err(invalid(format!(
                "refusing to mutate task {tid}: this run inherited it from the Kanban worker that \
                 fired it and does not own it. Report findings in this run's output or file a new \
                 card with kanban_create; only the card's own worker may change it."
            )));
        }
    }
    Ok(())
}

fn default_task_id(args: &Value) -> Option<String> {
    trimmed_arg(args, "task_id").or_else(owned_kanban_task)
}

fn require_task_id(args: &Value) -> Result<String, ToolError> {
    if let Some(tid) = trimmed_arg(args, "task_id") {
        return Ok(tid);
    }
    if env_task_id().is_some() {
        return Err(invalid(
            "task_id is required: this session does not own the inherited \
             HERMES_KANBAN_TASK, so it is not a valid default. Pass an explicit task_id.",
        ));
    }
    Err(invalid(
        "task_id is required: this session has no dispatcher-assigned task to default to. \
         Pass an explicit task_id; discover task ids with kanban_list.",
    ))
}

fn enforce_worker_task_ownership(tid: &str) -> Result<(), ToolError> {
    let Some(env_tid) = env_task_id() else {
        return Ok(());
    };
    if owned_kanban_task().is_none() {
        return reject_inherited_task_mutation(tid);
    }
    if tid != env_tid {
        return Err(invalid(format!(
            "worker is scoped to task {env_tid}; refusing to mutate {tid}. Use kanban_comment \
             to hand off information to other tasks, or kanban_create to spawn follow-up work."
        )));
    }
    Ok(())
}

fn worker_run_id_for(tid: &str) -> Option<i64> {
    if owned_kanban_task().as_deref() == Some(tid) {
        env_run_id()
    } else {
        None
    }
}

fn worker_guard(tool_name: &str, args: &Value, lifecycle: bool) -> Result<String, ToolError> {
    reject_delegated_child_mutation(tool_name)?;
    let tid = require_task_id(args)?;
    enforce_worker_task_ownership(&tid)?;
    if lifecycle && owned_kanban_task().is_some() && worker_run_id_for(&tid).is_none() {
        return Err(invalid(format!(
            "{tool_name} refused: this worker cannot resolve its HERMES_KANBAN_RUN_ID, so it \
             cannot prove ownership of the card's current run. A stale or unbound worker must \
             not terminate a run a live successor owns. Re-run through the dispatcher so the run \
             id is pinned, or use an orchestrator/CLI path that passes an explicit expected_run_id."
        )));
    }
    Ok(tid)
}

fn require_orchestrator_tool(tool_name: &str) -> Result<(), ToolError> {
    if env_task_id().is_some() {
        return Err(invalid(format!(
            "{tool_name} is orchestrator-only; dispatcher-spawned workers must use \
             kanban_complete, kanban_request_review, kanban_request_changes, kanban_block, \
             kanban_heartbeat, or kanban_comment for their assigned task."
        )));
    }
    Ok(())
}

fn row_to_map(row: &rusqlite::Row<'_>) -> Result<Map<String, Value>, rusqlite::Error> {
    let mut map = Map::new();
    for (i, name) in row.as_ref().column_names().enumerate() {
        let value: Value = match row.get_ref(i)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(v) => json!(v),
            rusqlite::types::ValueRef::Real(v) => json!(v),
            rusqlite::types::ValueRef::Text(b) => json!(String::from_utf8_lossy(b).into_owned()),
            rusqlite::types::ValueRef::Blob(b) => json!(String::from_utf8_lossy(b).into_owned()),
        };
        map.insert(name.to_owned(), value);
    }
    Ok(map)
}

fn get_task(conn: &Connection, tid: &str) -> Result<Option<Map<String, Value>>, ToolError> {
    let mut stmt = conn
        .prepare("SELECT * FROM tasks WHERE id = ?1")
        .map_err(|e| handler_error(format!("prepare task lookup: {e}")))?;
    let mut rows = stmt
        .query(params![tid])
        .map_err(|e| handler_error(format!("task lookup: {e}")))?;
    match rows
        .next()
        .map_err(|e| handler_error(format!("task lookup: {e}")))?
    {
        Some(row) => row_to_map(row)
            .map(Some)
            .map_err(|e| handler_error(format!("task lookup: {e}"))),
        None => Ok(None),
    }
}

fn require_task(conn: &Connection, tid: &str) -> Result<Map<String, Value>, ToolError> {
    get_task(conn, tid)?.ok_or_else(|| invalid(format!("task {tid} not found")))
}

fn task_status(task: &Map<String, Value>) -> String {
    task.get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn fields_of(task: &Map<String, Value>, names: &[&str]) -> Value {
    let mut out = Map::new();
    for name in names {
        out.insert(
            (*name).to_owned(),
            task.get(*name).cloned().unwrap_or(Value::Null),
        );
    }
    Value::Object(out)
}

fn link_ids(conn: &Connection, column: &str, value: &str) -> Result<Vec<String>, ToolError> {
    // column is an internal constant ("parent_id" / "child_id"), never caller input.
    let sql = format!(
        "SELECT {column} FROM task_links WHERE {} = ?1 ORDER BY {column}",
        if column == "parent_id" {
            "child_id"
        } else {
            "parent_id"
        }
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| handler_error(format!("link lookup: {e}")))?;
    let rows = stmt
        .query_map(params![value], |r| r.get::<_, String>(0))
        .map_err(|e| handler_error(format!("link lookup: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row.map_err(|e| handler_error(format!("link lookup: {e}")))?);
    }
    Ok(out)
}

fn parent_ids(conn: &Connection, tid: &str) -> Result<Vec<String>, ToolError> {
    link_ids(conn, "parent_id", tid)
}

fn child_ids(conn: &Connection, tid: &str) -> Result<Vec<String>, ToolError> {
    link_ids(conn, "child_id", tid)
}

fn parents_satisfied(conn: &Connection, tid: &str) -> Result<bool, ToolError> {
    let open: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM task_links l JOIN tasks p ON p.id = l.parent_id \
             WHERE l.child_id = ?1 AND p.status NOT IN ('done', 'archived') LIMIT 1",
            params![tid],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| handler_error(format!("parent check: {e}")))?;
    Ok(open.is_none())
}

fn unsatisfied_parents(conn: &Connection, tid: &str) -> Result<Vec<Value>, ToolError> {
    let mut stmt = conn
        .prepare(
            "SELECT p.id, p.status FROM task_links l JOIN tasks p ON p.id = l.parent_id \
             WHERE l.child_id = ?1 AND p.status NOT IN ('done', 'archived') ORDER BY p.id",
        )
        .map_err(|e| handler_error(format!("parent check: {e}")))?;
    let rows = stmt
        .query_map(params![tid], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| handler_error(format!("parent check: {e}")))?;
    let mut out = Vec::new();
    for row in rows {
        let (id, status) = row.map_err(|e| handler_error(format!("parent check: {e}")))?;
        out.push(json!({"id": id, "status": status}));
    }
    Ok(out)
}

fn append_event(
    conn: &Connection,
    tid: &str,
    kind: &str,
    payload: Option<&Value>,
    run_id: Option<i64>,
) -> Result<(), ToolError> {
    let payload_text = match payload {
        Some(p) => Some(
            serde_json::to_string(p).map_err(|e| handler_error(format!("event payload: {e}")))?,
        ),
        None => None,
    };
    conn.execute(
        "INSERT INTO task_events (task_id, run_id, kind, payload, created_at) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![tid, run_id, kind, payload_text, now_seconds()],
    )
    .map_err(|e| handler_error(format!("event write: {e}")))?;
    Ok(())
}

fn new_task_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    let bytes: [u8; 4] = rng.gen();
    format!(
        "t_{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

fn latest_run_id(conn: &Connection, tid: &str) -> Result<Option<i64>, ToolError> {
    conn.query_row(
        "SELECT id FROM task_runs WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
        params![tid],
        |r| r.get::<_, i64>(0),
    )
    .optional()
    .map_err(|e| handler_error(format!("run lookup: {e}")))
}

/// Close the task's running run row, synthesizing one when `synthesize` and
/// none is open (oracle `_end_or_synthesize_run`).
fn end_run(
    tx: &Transaction<'_>,
    tid: &str,
    outcome: &str,
    status: &str,
    summary: Option<&str>,
    metadata: Option<&Value>,
    synthesize: bool,
) -> Result<Option<i64>, ToolError> {
    let open_run: Option<i64> = tx
        .query_row(
            "SELECT id FROM task_runs WHERE task_id = ?1 AND status = 'running' ORDER BY id DESC LIMIT 1",
            params![tid],
            |r| r.get(0),
        )
        .optional()
        .map_err(|e| handler_error(format!("run lookup: {e}")))?;
    let now = now_seconds();
    let meta_text = match metadata {
        Some(m) => Some(
            serde_json::to_string(m).map_err(|e| handler_error(format!("run metadata: {e}")))?,
        ),
        None => None,
    };
    if let Some(run_id) = open_run {
        tx.execute(
            "UPDATE task_runs SET status = ?1, outcome = ?2, ended_at = ?3, \
             summary = COALESCE(?4, summary), metadata = COALESCE(?5, metadata) WHERE id = ?6",
            params![status, outcome, now, summary, meta_text, run_id],
        )
        .map_err(|e| handler_error(format!("run close: {e}")))?;
        return Ok(Some(run_id));
    }
    if synthesize {
        tx.execute(
            "INSERT INTO task_runs (task_id, profile, step_key, status, claim_lock, claim_expires, \
             worker_pid, worker_started_at, max_runtime_seconds, last_heartbeat_at, started_at, \
             ended_at, outcome, summary, metadata, error) \
             VALUES (?1, NULL, NULL, ?2, NULL, NULL, NULL, NULL, NULL, NULL, ?3, ?3, ?4, ?5, ?6, NULL)",
            params![tid, status, now, outcome, summary, meta_text],
        )
        .map_err(|e| handler_error(format!("run synthesize: {e}")))?;
        return Ok(Some(tx.last_insert_rowid()));
    }
    Ok(None)
}

fn ok_landed(
    conn: &Connection,
    tid: &str,
    default_status: &str,
    extra: Vec<(String, Value)>,
) -> Result<Value, ToolError> {
    let task = get_task(conn, tid)?;
    let status = task
        .as_ref()
        .and_then(|t| t.get("status").and_then(Value::as_str))
        .unwrap_or(default_status)
        .to_owned();
    let mut out = Map::new();
    out.insert("ok".to_owned(), json!(true));
    out.insert("task_id".to_owned(), json!(tid));
    out.insert("status".to_owned(), json!(status));
    for (k, v) in extra {
        out.insert(k, v);
    }
    Ok(Value::Object(out))
}

fn write_txn<F, T>(conn: &mut Connection, f: F) -> Result<T, ToolError>
where
    F: FnOnce(&Transaction<'_>) -> Result<T, ToolError>,
{
    let tx = conn
        .transaction()
        .map_err(|e| handler_error(format!("begin write transaction: {e}")))?;
    match f(&tx) {
        Ok(v) => {
            tx.commit()
                .map_err(|e| handler_error(format!("commit: {e}")))?;
            Ok(v)
        }
        Err(e) => Err(e),
    }
}

fn check_run_ownership(
    task: &Map<String, Value>,
    expected_run: Option<i64>,
    tid: &str,
    action: &str,
) -> Result<(), ToolError> {
    if let Some(run_id) = expected_run {
        let current = task.get("current_run_id").and_then(Value::as_i64);
        if current != Some(run_id) {
            return Err(invalid(format!(
                "could not {action} {tid} (stale run: this worker does not own the active run)"
            )));
        }
    }
    Ok(())
}

fn goal_mode(task: &Map<String, Value>) -> bool {
    task.get("goal_mode").and_then(Value::as_i64).unwrap_or(0) != 0
}

// ── read handlers ──────────────────────────────────────────────────────────

fn build_worker_context(conn: &Connection, tid: &str) -> Result<String, ToolError> {
    let task = match get_task(conn, tid)? {
        Some(t) => t,
        None => return Ok(String::new()),
    };
    let title = task
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut out = format!("# Task {tid}: {title}\n");
    if let Some(body) = task.get("body").and_then(Value::as_str) {
        if !body.trim().is_empty() {
            out.push_str(&format!("\n{body}\n"));
        }
    }
    Ok(out)
}

fn handle_show(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = default_task_id(args);
    let Some(tid) = tid else {
        return Ok(json!({
            "current_task": null,
            "hint": "No dispatcher-assigned task in this session, so there is no \
                     task to show by default. Call kanban_list to see task ids on \
                     the board, then kanban_show(task_id=<id>) for full state.",
        }));
    };
    let conn = open_board_for(&home, args)?.0;
    let task = require_task(&conn, &tid)?;
    let parents = parent_ids(&conn, &tid)?;
    let children = child_ids(&conn, &tid)?;
    let unsatisfied = unsatisfied_parents(&conn, &tid)?;

    let comments = {
        let mut stmt = conn
            .prepare(
                "SELECT author, body, created_at FROM task_comments WHERE task_id = ?1 ORDER BY id",
            )
            .map_err(|e| handler_error(format!("comments: {e}")))?;
        let rows = stmt
            .query_map(params![tid], |r| {
                Ok(json!({
                    "author": r.get::<_, String>(0)?,
                    "body": r.get::<_, String>(1)?,
                    "created_at": r.get::<_, i64>(2)?,
                }))
            })
            .map_err(|e| handler_error(format!("comments: {e}")))?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row.map_err(|e| handler_error(format!("comments: {e}")))?);
        }
        v
    };

    let events = {
        let mut stmt = conn
            .prepare(
                "SELECT kind, payload, created_at, run_id FROM task_events \
                 WHERE task_id = ?1 ORDER BY id DESC LIMIT 50",
            )
            .map_err(|e| handler_error(format!("events: {e}")))?;
        let rows = stmt
            .query_map(params![tid], |r| {
                let payload: Option<String> = r.get(1)?;
                let payload_value: Value = payload
                    .as_deref()
                    .and_then(|p| serde_json::from_str(p).ok())
                    .unwrap_or(Value::Null);
                Ok(json!({
                    "kind": r.get::<_, String>(0)?,
                    "payload": payload_value,
                    "created_at": r.get::<_, i64>(2)?,
                    "run_id": r.get::<_, Option<i64>>(3)?,
                }))
            })
            .map_err(|e| handler_error(format!("events: {e}")))?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row.map_err(|e| handler_error(format!("events: {e}")))?);
        }
        v.reverse();
        v
    };

    let runs = {
        let mut stmt = conn
            .prepare(
                "SELECT id, profile, status, outcome, summary, error, metadata, started_at, ended_at \
                 FROM task_runs WHERE task_id = ?1 ORDER BY id",
            )
            .map_err(|e| handler_error(format!("runs: {e}")))?;
        let rows = stmt
            .query_map(params![tid], |r| {
                let meta: Option<String> = r.get(6)?;
                let meta_value: Value = meta
                    .as_deref()
                    .and_then(|m| serde_json::from_str(m).ok())
                    .unwrap_or(Value::Null);
                Ok(json!({
                    "id": r.get::<_, i64>(0)?,
                    "profile": r.get::<_, Option<String>>(1)?,
                    "status": r.get::<_, String>(2)?,
                    "outcome": r.get::<_, Option<String>>(3)?,
                    "summary": r.get::<_, Option<String>>(4)?,
                    "error": r.get::<_, Option<String>>(5)?,
                    "metadata": meta_value,
                    "started_at": r.get::<_, i64>(7)?,
                    "ended_at": r.get::<_, Option<i64>>(8)?,
                }))
            })
            .map_err(|e| handler_error(format!("runs: {e}")))?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row.map_err(|e| handler_error(format!("runs: {e}")))?);
        }
        v
    };

    Ok(json!({
        "task": fields_of(&task, TASK_FIELDS),
        "parents": parents,
        "unsatisfied_parents": unsatisfied,
        "children": children,
        "comments": comments,
        "events": events,
        "runs": runs,
        "worker_context": build_worker_context(&conn, &tid)?,
    }))
}

fn recompute_ready(conn: &mut Connection) -> Result<i64, ToolError> {
    let candidates: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare("SELECT id, status FROM tasks WHERE status IN ('todo', 'blocked') ORDER BY id")
            .map_err(|e| handler_error(format!("recompute scan: {e}")))?;
        let rows = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| handler_error(format!("recompute scan: {e}")))?;
        let mut v = Vec::new();
        for row in rows {
            v.push(row.map_err(|e| handler_error(format!("recompute scan: {e}")))?);
        }
        v
    };
    let mut promoted = 0i64;
    for (tid, status) in candidates {
        if status == "blocked" {
            let kind: Option<String> = conn
                .query_row(
                    "SELECT block_kind FROM tasks WHERE id = ?1",
                    params![tid],
                    |r| r.get::<_, Option<String>>(0),
                )
                .optional()
                .map_err(|e| handler_error(format!("recompute scan: {e}")))?
                .flatten();
            if kind.is_some() {
                continue;
            }
        }
        if !parents_satisfied(conn, &tid)? {
            continue;
        }
        let cur = conn
            .execute(
                "UPDATE tasks SET status = 'ready' WHERE id = ?1 AND status IN ('todo', 'blocked')",
                params![tid],
            )
            .map_err(|e| handler_error(format!("recompute promote: {e}")))?;
        if cur == 1 {
            append_event(conn, &tid, "promoted", None, None)?;
            promoted += 1;
        }
    }
    Ok(promoted)
}

/// Oracle `normalize_profile_name`: trim, then lowercase (the `default`
/// alias is already lowercase after this).
fn canonical_assignee(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        String::new()
    } else {
        trimmed.to_lowercase()
    }
}

fn handle_list(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    require_orchestrator_tool("kanban_list")?;
    let include_archived = parse_bool(args, "include_archived")?;
    let limit = opt_int(args, "limit")?.unwrap_or(DEFAULT_LIST_LIMIT);
    if limit < 1 {
        return Err(invalid("limit must be >= 1"));
    }
    if limit > MAX_LIST_LIMIT {
        return Err(invalid(format!("limit must be <= {MAX_LIST_LIMIT}")));
    }
    let assignee = trimmed_arg(args, "assignee").map(|a| canonical_assignee(&a));
    let status = trimmed_arg(args, "status");
    let tenant = trimmed_arg(args, "tenant");

    let mut conn = open_board_for(&home, args)?.0;
    let promoted = recompute_ready(&mut conn)?;

    use rusqlite::types::Value as SqlValue;
    let mut sql = String::from("SELECT * FROM tasks WHERE 1 = 1");
    let mut binds: Vec<SqlValue> = Vec::new();
    if let Some(a) = &assignee {
        binds.push(SqlValue::Text(a.clone()));
        sql.push_str(&format!(" AND assignee = ?{}", binds.len()));
    }
    if let Some(s) = &status {
        binds.push(SqlValue::Text(s.clone()));
        sql.push_str(&format!(" AND status = ?{}", binds.len()));
    }
    if let Some(t) = &tenant {
        binds.push(SqlValue::Text(t.clone()));
        sql.push_str(&format!(" AND tenant = ?{}", binds.len()));
    }
    if !include_archived && status.as_deref() != Some("archived") {
        sql.push_str(" AND status != 'archived'");
    }
    binds.push(SqlValue::Integer(limit + 1));
    sql.push_str(&format!(
        " ORDER BY priority DESC, created_at ASC LIMIT ?{}",
        binds.len()
    ));

    let rows: Vec<Map<String, Value>> = {
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| handler_error(format!("list prepare: {e}")))?;
        let mut q = stmt
            .query(rusqlite::params_from_iter(binds.iter()))
            .map_err(|e| handler_error(format!("list query: {e}")))?;
        let mut v = Vec::new();
        while let Some(row) = q
            .next()
            .map_err(|e| handler_error(format!("list query: {e}")))?
        {
            v.push(row_to_map(row).map_err(|e| handler_error(format!("list query: {e}")))?);
        }
        v
    };

    let truncated = (rows.len() as i64) > limit;
    let tasks: Vec<Value> = rows
        .into_iter()
        .take(limit as usize)
        .map(|t| {
            let id = t.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            let parents = parent_ids(&conn, &id).unwrap_or_default();
            let children = child_ids(&conn, &id).unwrap_or_default();
            let mut summary = fields_of(&t, TASK_SUMMARY_FIELDS);
            if let Value::Object(ref mut m) = summary {
                let pc = parents.len();
                let cc = children.len();
                m.insert("parents".to_owned(), json!(parents));
                m.insert("children".to_owned(), json!(children));
                m.insert("parent_count".to_owned(), json!(pc));
                m.insert("child_count".to_owned(), json!(cc));
            }
            summary
        })
        .collect();
    let count = tasks.len();
    Ok(json!({
        "tasks": tasks,
        "count": count,
        "limit": limit,
        "truncated": truncated,
        "next_limit": if truncated && limit < MAX_LIST_LIMIT {
            json!((limit * 2).min(MAX_LIST_LIMIT))
        } else {
            Value::Null
        },
        "promoted": promoted,
    }))
}

// ── transition handlers ────────────────────────────────────────────────────

fn merge_artifacts_metadata(metadata: &mut Option<Value>, artifacts: &[String]) {
    if artifacts.is_empty() {
        return;
    }
    let mut obj = match metadata.take() {
        Some(Value::Object(m)) => m,
        _ => Map::new(),
    };
    let mut merged: Vec<Value> = match obj.get("artifacts") {
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    };
    for a in artifacts {
        if !merged.iter().any(|v| v.as_str() == Some(a.as_str())) {
            merged.push(json!(a));
        }
    }
    obj.insert("artifacts".to_owned(), Value::Array(merged));
    *metadata = Some(Value::Object(obj));
}

fn require_dict_metadata(metadata: &Option<Value>) -> Result<Option<Value>, ToolError> {
    match metadata {
        None | Some(Value::Null) => Ok(None),
        Some(v @ Value::Object(_)) => Ok(Some(v.clone())),
        Some(_) => Err(invalid("metadata must be an object")),
    }
}

fn completion_metadata(args: &Value) -> Result<Option<Value>, ToolError> {
    let mut metadata = args.get("metadata").cloned();
    if let Some(Value::Object(_)) = metadata {
        metadata = Some(Value::Object(redact_map(metadata.as_ref().unwrap())));
    }
    let artifacts = str_list(args, "artifacts")?;
    merge_artifacts_metadata(&mut metadata, &artifacts);
    require_dict_metadata(&metadata)
}

fn handle_complete(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_complete", args, true)?;
    let summary = redact_opt(trimmed_arg(args, "summary"));
    let result = redact_opt(trimmed_arg(args, "result"));
    let created_cards = str_list(args, "created_cards")?;
    let mut metadata = stamp_worker_session_metadata(&tid, completion_metadata(args)?);
    let evidence = summary
        .as_deref()
        .or(result.as_deref())
        .unwrap_or("")
        .trim()
        .to_owned();
    if evidence.is_empty() {
        return Err(invalid(
            "kanban_complete needs at least one of: summary (preferred), result — \
             nothing was changed",
        ));
    }

    let (mut conn, board) = open_board_for(&home, args)?;
    if !created_cards.is_empty() {
        let mut phantom: Vec<String> = Vec::new();
        for card in &created_cards {
            if get_task(&conn, card)?.is_none() {
                phantom.push(card.clone());
            }
        }
        if !phantom.is_empty() {
            let _ = append_event(
                &conn,
                &tid,
                "complete_rejected",
                Some(&json!({"phantom_cards": phantom})),
                None,
            );
            return Err(invalid(format!(
                "kanban_complete blocked: created_cards do not exist: {}. \
                 Your task is still in-flight (no state change). Retry with \
                 created_cards=[] to skip the card-claim check.",
                phantom.join(", ")
            )));
        }
    }

    let expected_run = worker_run_id_for(&tid);
    let handoff_summary = summary.clone().or_else(|| result.clone());
    let mut out_run: Option<i64> = None;
    let mut staged_copies: Vec<PathBuf> = Vec::new();
    let write_result = write_txn(&mut conn, |tx| {
        if !parents_satisfied(tx, &tid)? {
            let blockers = unsatisfied_parents(tx, &tid)?;
            let detail = blockers
                .iter()
                .filter_map(|b| {
                    let id = b.get("id")?.as_str()?;
                    let st = b.get("status")?.as_str()?;
                    Some(format!("{id} ({st})"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            return Err(invalid(format!(
                "could not complete {tid}: unsatisfied parent dependencies: {detail}; \
                 complete the parents first (done or archived)"
            )));
        }
        let task = get_task(tx, &tid)?
            .ok_or_else(|| invalid(format!("could not complete {tid} (unknown id)")))?;
        let status = task_status(&task);
        if !matches!(status.as_str(), "running" | "ready" | "blocked" | "review") {
            return Err(invalid(format!(
                "could not complete {tid} (unknown id, stale run, or already terminal)"
            )));
        }
        if expected_run.is_none() && claim_is_live(&task) {
            return Err(invalid(format!(
                "kanban_complete refused: {tid} is running under a live worker claim; \
                 pass expected_run_id (worker ownership) or force=True (explicit operator \
                 override) instead of closing the live run. Nothing changed. Wait for the \
                 worker to finish, or an operator can run `hermes kanban complete --force {tid}`."
            )));
        }
        check_run_ownership(&task, expected_run, &tid, "complete")?;
        let now = now_seconds();
        tx.execute(
            "UPDATE tasks SET status = 'done', result = ?1, completed_at = ?2, \
             claim_lock = NULL, claim_expires = NULL, worker_pid = NULL, worker_started_at = NULL, \
             block_kind = NULL, block_recurrences = 0, consecutive_failures = 0 \
             WHERE id = ?3 AND status IN ('running', 'ready', 'blocked', 'review')",
            params![result, now, tid],
        )
        .map_err(|e| handler_error(format!("complete update: {e}")))?;
        stage_completion_artifacts(
            &home,
            &board,
            tx,
            &tid,
            &mut metadata,
            "kanban_complete",
            now,
            &mut staged_copies,
        )
        .map_err(|e| {
            invalid(format!(
                "kanban_complete could not preserve the declared artifacts: {}. \
                 Your task is still in-flight and its scratch workspace was kept. Fix the \
                 artifact path or storage error, then retry kanban_complete with the same \
                 handoff.",
                e.message
            ))
        })?;
        let run_id = end_run(
            tx,
            &tid,
            "completed",
            "done",
            handoff_summary.as_deref(),
            metadata.as_ref(),
            true,
        )?;
        append_event(tx, &tid, "completed", metadata.as_ref(), run_id)?;
        out_run = run_id;
        Ok(())
    });
    if let Err(e) = write_result {
        for copy in staged_copies {
            let _ = std::fs::remove_file(copy);
        }
        return Err(e);
    }
    cleanup_scratch_workspace(&home, &board, &conn, &tid);
    let attachments = list_task_attachments(&conn, &tid)?;

    Ok(json!({
        "ok": true,
        "task_id": tid,
        "run_id": out_run.or_else(|| latest_run_id(&conn, &tid).ok().flatten()),
        "attachments": attachments,
    }))
}

fn handle_block(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_block", args, true)?;
    let reason = redact(&require_text(
        args,
        "reason",
        "reason is required — explain what input you need",
    )?);
    let kind = trimmed_arg(args, "kind");
    if let Some(k) = &kind {
        if !BLOCK_KINDS.contains(&k.as_str()) {
            return Err(invalid(format!(
                "kind must be one of {} (or omit it)",
                BLOCK_KINDS.join(", ")
            )));
        }
    }
    let mut conn = open_board_for(&home, args)?.0;
    let task = require_task(&conn, &tid)?;
    if goal_mode(&task) {
        let allowed = kind
            .as_deref()
            .is_some_and(|k| GOAL_BLOCK_ALLOWED.contains(&k));
        if !allowed {
            return Err(invalid(format!(
                "goal_mode tasks can only block with kind in {} — use kanban_complete for the judge instead",
                GOAL_BLOCK_ALLOWED.join(", ")
            )));
        }
    }
    let expected_run = worker_run_id_for(&tid);
    let mut landed_kind: Option<String> = None;
    write_txn(&mut conn, |tx| {
        let current = get_task(tx, &tid)?
            .ok_or_else(|| invalid(format!("could not block {tid} (unknown id)")))?;
        let status = task_status(&current);
        if status == "blocked" {
            let has_kind = current.get("block_kind").is_some_and(|v| !v.is_null());
            let has_run = current.get("current_run_id").is_some_and(|v| !v.is_null());
            if kind.is_none() || has_kind || has_run || expected_run.is_some() {
                return Err(invalid(format!(
                    "could not block {tid} (already blocked; kind-less or typed re-block refused)"
                )));
            }
            let k = kind.clone().expect("kind checked above");
            let n = tx
                .execute(
                    "UPDATE tasks SET block_kind = ?1, block_recurrences = 1 \
                     WHERE id = ?2 AND status = 'blocked' AND block_kind IS NULL AND current_run_id IS NULL",
                    params![k, reason, tid],
                )
                .map_err(|e| handler_error(format!("block classify: {e}")))?;
            if n != 1 {
                return Err(invalid(format!("could not block {tid} (classify refused)")));
            }
            landed_kind = Some(k.clone());
            append_event(
                tx,
                &tid,
                "blocked",
                Some(&json!({"kind": k, "reason": reason, "classified_in_place": true})),
                None,
            )?;
            return Ok(());
        }
        if !matches!(status.as_str(), "running" | "ready") {
            return Err(invalid(format!(
                "could not block {tid} (unknown id or not in running/ready)"
            )));
        }
        check_run_ownership(&current, expected_run, &tid, "block")?;

        let mut effective_kind = kind.clone();
        let mut rekind_note: Option<String> = None;
        if effective_kind.as_deref() == Some("dependency") && parents_satisfied(tx, &tid)? {
            effective_kind = Some("needs_input".to_owned());
            rekind_note = Some(
                "kind='dependency' only waits on an incomplete parent; no parent is open, \
                 so this was recorded as needs_input (sticky until a human unblocks)"
                    .to_owned(),
            );
        }
        let prev_kind = current
            .get("block_kind")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let prev_recurrences = current
            .get("block_recurrences")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let same_kind =
            effective_kind.is_some() && prev_kind.as_deref() == effective_kind.as_deref();
        let new_recurrences = if same_kind { prev_recurrences + 1 } else { 0 };
        let new_status = if effective_kind.as_deref() == Some("dependency") {
            "todo"
        } else if same_kind && new_recurrences >= BLOCK_RECURRENCE_LIMIT {
            "triage"
        } else {
            "blocked"
        };
        tx.execute(
            "UPDATE tasks SET status = ?1, claim_lock = NULL, claim_expires = NULL, worker_pid = NULL, \
             worker_started_at = NULL, block_kind = ?2, block_recurrences = ?3 \
             WHERE id = ?4 AND status IN ('running', 'ready')",
            params![new_status, effective_kind, new_recurrences, tid],
        )
        .map_err(|e| handler_error(format!("block update: {e}")))?;
        landed_kind = effective_kind.clone();
        let mut payload =
            json!({"kind": effective_kind, "reason": reason, "source_status": status});
        if let Some(note) = rekind_note {
            payload["note"] = json!(note);
            payload["requested_kind"] = json!("dependency");
        }
        let run_id = end_run(tx, &tid, "blocked", "blocked", Some(&reason), None, true)?;
        append_event(tx, &tid, "blocked", Some(&payload), run_id)?;
        Ok(())
    })?;

    let extra = vec![("block_kind".to_owned(), json!(landed_kind))];
    ok_landed(&conn, &tid, "blocked", extra)
}

fn handle_schedule(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_schedule", args, true)?;
    let reason = str_arg(args, "reason").map(|s| redact(s.trim()));
    let until = trimmed_arg(args, "until");
    let deadline = resolve_deadline(reason.as_deref(), until.as_deref())?;
    let mut conn = open_board_for(&home, args)?.0;
    let task = require_task(&conn, &tid)?;
    if goal_mode(&task) {
        return Err(invalid(
            "goal_mode tasks cannot be scheduled: use kanban_block with kind \
             dependency/needs_input for a genuine external blocker, or \
             kanban_complete so the completion judge can evaluate it",
        ));
    }
    let expected_run = worker_run_id_for(&tid);
    write_txn(&mut conn, |tx| {
        let current = get_task(tx, &tid)?
            .ok_or_else(|| invalid(format!("could not schedule {tid} (unknown id)")))?;
        check_run_ownership(&current, expected_run, &tid, "schedule")?;
        let cur = tx
            .execute(
                "UPDATE tasks SET status = 'scheduled', claim_lock = NULL, claim_expires = NULL, \
                 worker_pid = NULL, worker_started_at = NULL, scheduled_until = ?1 \
                 WHERE id = ?2 AND status IN ('todo', 'ready', 'running', 'blocked')",
                params![deadline, tid],
            )
            .map_err(|e| handler_error(format!("schedule update: {e}")))?;
        if cur != 1 {
            return Err(invalid(format!(
                "could not schedule {tid} (unknown id or not in todo/ready/running/blocked)"
            )));
        }
        let run_id = end_run(
            tx,
            &tid,
            "scheduled",
            "scheduled",
            reason.as_deref(),
            None,
            reason.is_some(),
        )?;
        let mut payload = json!({"reason": reason});
        if let Some(d) = deadline {
            payload["scheduled_until"] = json!(d);
        }
        append_event(tx, &tid, "scheduled", Some(&payload), run_id)?;
        Ok(())
    })?;
    let mut extra = Vec::new();
    if let Some(r) = &reason {
        extra.push(("reason".to_owned(), json!(r)));
    }
    ok_landed(&conn, &tid, "scheduled", extra)
}

fn resolve_deadline(reason: Option<&str>, until: Option<&str>) -> Result<Option<i64>, ToolError> {
    if let Some(u) = until {
        let u = u.trim();
        if !u.is_empty() {
            return parse_iso8601_z(u)
                .ok_or_else(|| invalid(format!("until '{u}' is not a valid ISO-8601 timestamp")))
                .map(Some);
        }
    }
    if let Some(r) = reason {
        for marker in ["SCHEDULED_UNTIL=", "SCHEDULED_UNTIL:"] {
            if let Some(pos) = r.find(marker) {
                let rest = r[pos + marker.len()..].trim_start();
                let token: String = rest.chars().take_while(|c| !c.is_whitespace()).collect();
                return parse_iso8601_z(&token)
                    .ok_or_else(|| {
                        invalid(format!(
                            "SCHEDULED_UNTIL marker '{token}' is not a valid ISO-8601 timestamp"
                        ))
                    })
                    .map(Some);
            }
        }
    }
    Ok(None)
}

fn parse_iso8601_z(text: &str) -> Option<i64> {
    let s = text.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |start: usize, len: usize| -> Option<i64> { s.get(start..start + len)?.parse().ok() };
    let year = num(0, 4)?;
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    let month = num(5, 2)?;
    let day = num(8, 2)?;
    if !(bytes.get(10) == Some(&b'T') || bytes.get(10) == Some(&b' ')) {
        return None;
    }
    let hour = num(11, 2)?;
    if bytes.get(13) != Some(&b':') {
        return None;
    }
    let minute = num(14, 2)?;
    if bytes.get(16) != Some(&b':') {
        return None;
    }
    let second = num(17, 2)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut offset_secs: i64 = 0;
    let mut rest = &s[19..];
    if let Some(after_dot) = rest.strip_prefix('.') {
        let frac_len = after_dot.bytes().take_while(|b| b.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }
    if !rest.is_empty() && rest != "Z" {
        let sign: i64 = match rest.chars().next() {
            Some('+') => 1,
            Some('-') => -1,
            _ => return None,
        };
        let body = &rest[1..];
        let (oh, om): (i64, i64) = if let Some((a, b)) = body.split_once(':') {
            (a.parse().ok()?, b.parse().ok()?)
        } else if body.len() == 4 {
            (body[..2].parse().ok()?, body[2..].parse().ok()?)
        } else {
            return None;
        };
        offset_secs = sign * (oh * 3600 + om * 60);
    }
    let days = days_from_civil(year, month, day)?;
    Some(days * 86400 + hour * 3600 + minute * 60 + second - offset_secs)
}

fn days_from_civil(y_in: i64, m: i64, d: i64) -> Option<i64> {
    let mut y = y_in;
    if m <= 2 {
        y -= 1;
    }
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146097 + doe - 719468)
}

fn handle_request_review(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_request_review", args, true)?;
    let summary = redact(&require_text(
        args,
        "summary",
        "summary is required — describe what was implemented and how it was verified \
         so the reviewer has context",
    )?);
    let mut metadata = stamp_worker_session_metadata(&tid, completion_metadata(args)?);
    let reviewer = redact_opt(trimmed_arg(args, "reviewer"));
    if let Some(r) = &reviewer {
        let profiles_root = home.root.join("profiles");
        let installed = profiles_root.join(r).exists() || r == "default";
        if !installed {
            let mut names: Vec<String> = Vec::new();
            if let Ok(entries) = std::fs::read_dir(&profiles_root) {
                for entry in entries.flatten() {
                    names.push(entry.file_name().to_string_lossy().into_owned());
                }
            }
            names.push("default".to_owned());
            return Err(invalid(format!(
                "reviewer profile '{r}' is not installed. Installed profiles: {}",
                names.join(", ")
            )));
        }
    }
    let (mut conn, board) = open_board_for(&home, args)?;
    let expected_run = worker_run_id_for(&tid);
    let implementer = author_of(&home);
    let mut staged_copies: Vec<PathBuf> = Vec::new();
    let write_result = write_txn(&mut conn, |tx| {
        let current = get_task(tx, &tid)?.ok_or_else(|| {
            invalid(format!(
                "could not request review for {tid}: unknown id or not in running/ready"
            ))
        })?;
        if !matches!(task_status(&current).as_str(), "running" | "ready") {
            return Err(invalid(format!(
                "could not request review for {tid}: unknown id or not in running/ready"
            )));
        }
        if expected_run.is_none() && claim_is_live(&current) {
            return Err(invalid(format!(
                "could not request review for {tid}: task is running under a live claim; \
                 pass expected_run_id (worker ownership) or force=True (explicit operator \
                 override) instead of clearing the live run's claim"
            )));
        }
        check_run_ownership(&current, expected_run, &tid, "request review for")?;
        tx.execute(
            "UPDATE tasks SET status = 'review', claim_lock = NULL, claim_expires = NULL, \
             worker_pid = NULL, worker_started_at = NULL \
             WHERE id = ?1 AND status IN ('running', 'ready')",
            params![tid],
        )
        .map_err(|e| handler_error(format!("review update: {e}")))?;
        stage_completion_artifacts(
            &home,
            &board,
            tx,
            &tid,
            &mut metadata,
            "kanban_request_review",
            now_seconds(),
            &mut staged_copies,
        )
        .map_err(|e| {
            invalid(format!(
                "kanban_request_review could not preserve the declared artifacts: {}. \
                 Your task is still in-flight (no state change) and its scratch workspace was \
                 kept. Fix the artifact path or storage error, then retry \
                 kanban_request_review with the same handoff.",
                e.message
            ))
        })?;
        let run_id = end_run(
            tx,
            &tid,
            "review_requested",
            "review",
            Some(&summary),
            metadata.as_ref(),
            true,
        )?;
        let mut payload = json!({"summary": summary, "implementer": implementer});
        if let Some(r) = &reviewer {
            payload["reviewer"] = json!(r);
        }
        if let Some(Value::Object(m)) = metadata.as_ref() {
            if let Some(Value::Array(items)) = m.get("artifacts") {
                let paths: Vec<Value> = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim())
                    .filter(|s| !s.is_empty())
                    .map(|s| json!(s))
                    .collect();
                if !paths.is_empty() {
                    payload["artifacts"] = json!(paths);
                }
            }
        }
        append_event(tx, &tid, "review_requested", Some(&payload), run_id)?;
        Ok(())
    });
    if let Err(e) = write_result {
        for copy in staged_copies {
            let _ = std::fs::remove_file(copy);
        }
        return Err(e);
    }
    ok_landed(&conn, &tid, "review", Vec::new())
}

fn latest_event_payload(
    conn: &Connection,
    tid: &str,
    kind: &str,
) -> Result<Option<Value>, ToolError> {
    let text: Option<String> = conn
        .query_row(
            "SELECT payload FROM task_events WHERE task_id = ?1 AND kind = ?2 ORDER BY id DESC LIMIT 1",
            params![tid, kind],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map_err(|e| handler_error(format!("event lookup: {e}")))?
        .flatten();
    Ok(text
        .as_deref()
        .and_then(|t| serde_json::from_str::<Value>(t).ok()))
}

fn handle_request_changes(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_request_changes", args, true)?;
    let reason = redact(&require_text(
        args,
        "reason",
        "reason is required — describe the changes needed",
    )?);
    let mut conn = open_board_for(&home, args)?.0;
    let expected_run = worker_run_id_for(&tid);
    let mut implementer_out: Option<String> = None;
    write_txn(&mut conn, |tx| {
        let task = get_task(tx, &tid)?
            .ok_or_else(|| invalid(format!("could not request changes for {tid}: unknown id")))?;
        let status = task_status(&task);
        let current_run = task.get("current_run_id").and_then(Value::as_i64);
        let claimed = latest_event_payload(tx, &tid, "claimed")?.and_then(|v| {
            v.get("source_status")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        let ok_claimed =
            status == "running" && current_run.is_some() && claimed.as_deref() == Some("review");
        let ok_envless = status == "review" && current_run.is_none();
        if !ok_claimed && !ok_envless {
            return Err(invalid(format!(
                "could not request changes for {tid}: invalid review state"
            )));
        }
        check_run_ownership(&task, expected_run, &tid, "request changes for")?;

        let implementer = latest_event_payload(tx, &tid, "review_requested")?.and_then(|v| {
            v.get("implementer")
                .and_then(Value::as_str)
                .map(str::to_owned)
        });
        implementer_out = implementer.clone();
        let landing = if parents_satisfied(tx, &tid)? {
            "ready"
        } else {
            "todo"
        };
        if ok_claimed {
            let cid = current_run.expect("claimed implies a run");
            match &implementer {
                Some(impl_) => {
                    tx.execute(
                        "UPDATE tasks SET status = ?1, current_run_id = NULL, claim_lock = NULL, \
                         claim_expires = NULL, worker_pid = NULL, worker_started_at = NULL, assignee = ?2 \
                         WHERE id = ?3 AND status = 'running' AND current_run_id = ?4",
                        params![landing, impl_, tid, cid],
                    )
                    .map_err(|e| handler_error(format!("changes update: {e}")))?;
                }
                None => {
                    tx.execute(
                        "UPDATE tasks SET status = ?1, current_run_id = NULL, claim_lock = NULL, \
                         claim_expires = NULL, worker_pid = NULL, worker_started_at = NULL \
                         WHERE id = ?2 AND status = 'running' AND current_run_id = ?3",
                        params![landing, tid, cid],
                    )
                    .map_err(|e| handler_error(format!("changes update: {e}")))?;
                }
            }
        } else {
            match &implementer {
                Some(impl_) => {
                    tx.execute(
                        "UPDATE tasks SET status = ?1, current_run_id = NULL, assignee = ?2 \
                         WHERE id = ?3 AND status = 'review'",
                        params![landing, impl_, tid],
                    )
                    .map_err(|e| handler_error(format!("changes update: {e}")))?;
                }
                None => {
                    tx.execute(
                        "UPDATE tasks SET status = ?1, current_run_id = NULL \
                         WHERE id = ?2 AND status = 'review'",
                        params![landing, tid],
                    )
                    .map_err(|e| handler_error(format!("changes update: {e}")))?;
                }
            }
        }
        let run_id = end_run(
            tx,
            &tid,
            "changes_requested",
            landing,
            Some(&reason),
            None,
            true,
        )?;
        let mut payload = json!({"status": landing, "reason": reason});
        if let Some(impl_) = &implementer {
            payload["implementer"] = json!(impl_);
        }
        append_event(tx, &tid, "review_reopened", Some(&payload), run_id)?;
        Ok(())
    })?;
    let mut extra = Vec::new();
    if let Some(i) = implementer_out {
        extra.push(("implementer".to_owned(), json!(i)));
    }
    ok_landed(&conn, &tid, "ready", extra)
}

fn handle_heartbeat(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_heartbeat", args, false)?;
    let note = str_arg(args, "note").map(redact);
    let mut conn = open_board_for(&home, args)?.0;
    let task = require_task(&conn, &tid)?;
    if task_status(&task) != "running" {
        return Err(invalid(format!(
            "could not heartbeat {tid} (unknown id or not running)"
        )));
    }
    let expected_run = worker_run_id_for(&tid);
    let now = now_seconds();
    write_txn(&mut conn, |tx| {
        let cur = match expected_run {
            Some(run_id) => tx
                .execute(
                    "UPDATE tasks SET last_heartbeat_at = ?1 WHERE id = ?2 AND status = 'running' AND current_run_id = ?3",
                    params![now, tid, run_id],
                )
                .map_err(|e| handler_error(format!("heartbeat update: {e}")))?,
            None => tx
                .execute(
                    "UPDATE tasks SET last_heartbeat_at = ?1 WHERE id = ?2 AND status = 'running'",
                    params![now, tid],
                )
                .map_err(|e| handler_error(format!("heartbeat update: {e}")))?,
        };
        if cur != 1 {
            return Err(invalid(format!(
                "could not heartbeat {tid} (unknown id or not running)"
            )));
        }
        let run_id = expected_run.or_else(|| {
            tx.query_row(
                "SELECT current_run_id FROM tasks WHERE id = ?1",
                params![tid],
                |r| r.get::<_, Option<i64>>(0),
            )
            .ok()
            .flatten()
        });
        let mut payload = json!({});
        if let Some(n) = &note {
            payload["note"] = json!(n);
        }
        append_event(tx, &tid, "heartbeat", Some(&payload), run_id)?;
        Ok(())
    })?;
    Ok(json!({"ok": true, "task_id": tid}))
}

fn handle_comment(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    reject_delegated_child_mutation("kanban_comment")?;
    let tid = trimmed_arg(args, "task_id").ok_or_else(|| {
        invalid(
            "task_id is required: comments are per-task and this session has no \
             dispatcher-assigned task to default to. Discover task ids with \
             kanban_list, or pass the task id you mean.",
        )
    })?;
    reject_inherited_task_mutation(&tid)?;
    let body = redact(&require_text(args, "body", "body is required")?);
    let author = author_of(&home);
    let conn = open_board_for(&home, args)?.0;
    require_task(&conn, &tid)?;
    conn.execute(
        "INSERT INTO task_comments (task_id, author, body, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![tid, author, body, now_seconds()],
    )
    .map_err(|e| handler_error(format!("comment insert: {e}")))?;
    Ok(json!({
        "ok": true,
        "task_id": tid,
        "comment_id": conn.last_insert_rowid(),
    }))
}

fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "attachment".to_owned());
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('.').to_owned();
    if cleaned.is_empty() {
        "attachment".to_owned()
    } else {
        cleaned
    }
}

fn unique_attachment_path(dir: &Path, filename: &str) -> PathBuf {
    let safe = Path::new(filename)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "artifact".to_owned());
    let candidate = dir.join(&safe);
    if !candidate.exists() {
        return candidate;
    }
    let path = Path::new(&safe);
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "artifact".to_owned());
    let suffix = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let mut idx = 1u64;
    loop {
        let candidate = dir.join(format!("{stem}_{idx}{suffix}"));
        if !candidate.exists() {
            return candidate;
        }
        idx += 1;
    }
}

fn store_attachment(
    home: &Arc<crate::home::ProfileHome>,
    board: &BoardRef,
    conn: &Connection,
    tid: &str,
    filename: &str,
    data: &[u8],
    content_type: Option<&str>,
) -> Result<i64, ToolError> {
    if data.len() > MAX_ATTACHMENT_BYTES {
        return Err(invalid(format!(
            "attachment exceeds the {} MB limit",
            MAX_ATTACHMENT_BYTES / (1024 * 1024)
        )));
    }
    let safe_name = sanitize_filename(filename);
    let dir = attachments_root(home, board).join(tid);
    std::fs::create_dir_all(&dir)
        .map_err(|e| handler_error(format!("cannot create attachment dir: {e}")))?;
    let stored = unique_attachment_path(&dir, &safe_name);
    let stored_name = stored
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| safe_name.clone());
    std::fs::write(&stored, data)
        .map_err(|e| handler_error(format!("cannot store attachment: {e}")))?;
    conn.execute(
        "INSERT INTO task_attachments (task_id, filename, stored_path, content_type, size, uploaded_by, created_at) \
         VALUES (?1, ?2, ?3, ?4, ?5, 'agent', ?6)",
        params![
            tid,
            stored_name,
            stored.to_string_lossy().into_owned(),
            content_type,
            data.len() as i64,
            now_seconds()
        ],
    )
    .map_err(|e| handler_error(format!("attachment insert: {e}")))?;
    Ok(conn.last_insert_rowid())
}

fn list_task_attachments(conn: &Connection, tid: &str) -> Result<Vec<Value>, ToolError> {
    let mut stmt = conn
        .prepare(
            "SELECT id, filename, content_type, size, uploaded_by, stored_path, created_at \
             FROM task_attachments WHERE task_id = ?1 ORDER BY id",
        )
        .map_err(|e| handler_error(format!("attachments: {e}")))?;
    let rows = stmt
        .query_map(params![tid], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "filename": r.get::<_, String>(1)?,
                "content_type": r.get::<_, Option<String>>(2)?,
                "size": r.get::<_, i64>(3)?,
                "uploaded_by": r.get::<_, Option<String>>(4)?,
                "stored_path": r.get::<_, String>(5)?,
                "created_at": r.get::<_, i64>(6)?,
            }))
        })
        .map_err(|e| handler_error(format!("attachments: {e}")))?;
    let mut v = Vec::new();
    for row in rows {
        v.push(row.map_err(|e| handler_error(format!("attachments: {e}")))?);
    }
    Ok(v)
}

fn lexical_absolute(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn resolve_possibly_missing(path: &Path) -> PathBuf {
    let abs = lexical_absolute(path);
    let mut existing = abs.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name().map(|n| n.to_os_string()) else {
            break;
        };
        suffix.push(name);
        if !existing.pop() {
            break;
        }
    }
    let mut resolved = std::fs::canonicalize(&existing).unwrap_or(existing);
    for part in suffix.into_iter().rev() {
        resolved.push(part);
    }
    resolved
}

fn managed_scratch_workspace(
    home: &crate::home::ProfileHome,
    board: &BoardRef,
    workspace: &Path,
) -> Option<PathBuf> {
    if workspace.as_os_str().is_empty() {
        return None;
    }
    let root = workspaces_root(home, board);
    let root_real = resolve_possibly_missing(&root);
    let workspace_real = resolve_possibly_missing(workspace);
    if workspace_real == root_real || !workspace_real.starts_with(&root_real) {
        return None;
    }
    let lex_workspace = lexical_absolute(workspace);
    let lex_root = lexical_absolute(&root);
    let lex_home_root = std::fs::canonicalize(kanban_home(home))
        .ok()
        .map(|h| lexical_absolute(&h.join("kanban").join("workspaces")))
        .or_else(|| {
            let mut p = lex_root.clone();
            for _ in 0..2 {
                p.pop();
            }
            Some(p.join("kanban").join("workspaces"))
        });
    let lexical_ok = lex_workspace != lex_root
        && (lex_workspace.starts_with(&lex_root)
            || lex_home_root
                .as_ref()
                .is_some_and(|r| lex_workspace != *r && lex_workspace.starts_with(r)));
    if !lexical_ok {
        return None;
    }
    Some(workspace_real)
}

fn discard_staged_copies(copies: &mut Vec<PathBuf>) {
    for p in copies.drain(..) {
        let _ = std::fs::remove_file(p);
    }
}

fn cleanup_scratch_workspace(
    home: &Arc<crate::home::ProfileHome>,
    board: &BoardRef,
    conn: &Connection,
    tid: &str,
) {
    let row = conn
        .query_row(
            "SELECT workspace_kind, workspace_path FROM tasks WHERE id = ?1",
            params![tid],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional();
    if let Ok(Some((Some(kind), Some(ws)))) = row {
        if kind == "scratch" && !ws.trim().is_empty() {
            let path = expand_user_path(&ws);
            if let Some(real) = managed_scratch_workspace(home, board, &path) {
                let _ = std::fs::remove_dir_all(real);
            }
        }
    }
}

fn stage_completion_artifacts(
    home: &Arc<crate::home::ProfileHome>,
    board: &BoardRef,
    conn: &Connection,
    tid: &str,
    metadata: &mut Option<Value>,
    uploaded_by: &str,
    now: i64,
    staged_copies: &mut Vec<PathBuf>,
) -> Result<(), ToolError> {
    let artifacts: Vec<String> = match metadata
        .as_ref()
        .and_then(|m| m.get("artifacts"))
        .and_then(Value::as_array)
    {
        Some(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect(),
        None => return Ok(()),
    };
    let row = conn
        .query_row(
            "SELECT workspace_kind, workspace_path FROM tasks WHERE id = ?1",
            params![tid],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()
        .map_err(|e| handler_error(format!("artifact workspace lookup: {e}")))?;
    let Some((Some(kind), Some(ws))) = row else {
        return Ok(());
    };
    if kind != "scratch" || ws.trim().is_empty() {
        return Ok(());
    }
    let workspace = expand_user_path(&ws);
    let Some(workspace_real) = managed_scratch_workspace(home, board, &workspace) else {
        return Ok(());
    };
    let lexical_workspace = lexical_absolute(&workspace);
    let attachment_dir = attachments_root(home, board).join(tid);
    let mut persisted: Vec<String> = Vec::new();
    let mut changed = false;
    let mut staged_paths: Vec<PathBuf> = Vec::new();
    for artifact in artifacts {
        let src = expand_user_path(&artifact);
        let resolved_src = match std::fs::canonicalize(&src) {
            Ok(path) => path,
            Err(_) => {
                let lex_src = lexical_absolute(&src);
                if lex_src.starts_with(&lexical_workspace) {
                    discard_staged_copies(staged_copies);
                    return Err(invalid(format!(
                        "declared scratch artifact is unavailable or not a regular file: {artifact}"
                    )));
                }
                persisted.push(artifact);
                continue;
            }
        };
        if !resolved_src.starts_with(&workspace_real) {
            persisted.push(artifact);
            continue;
        }
        let meta = std::fs::metadata(&resolved_src).map_err(|e| {
            discard_staged_copies(staged_copies);
            invalid(format!(
                "declared scratch artifact is unavailable or not a regular file: {artifact} ({e})"
            ))
        })?;
        if !meta.is_file() {
            discard_staged_copies(staged_copies);
            return Err(invalid(format!(
                "declared scratch artifact is unavailable or not a regular file: {artifact}"
            )));
        }
        if meta.len() > MAX_ATTACHMENT_BYTES as u64 {
            discard_staged_copies(staged_copies);
            return Err(invalid(format!(
                "declared scratch artifact exceeds the {MAX_ATTACHMENT_BYTES}-byte limit: {artifact}"
            )));
        }
        std::fs::create_dir_all(&attachment_dir).map_err(|e| {
            discard_staged_copies(staged_copies);
            handler_error(format!(
                "could not preserve declared scratch artifact {artifact}: {e}"
            ))
        })?;
        let file_name = resolved_src
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "artifact".to_owned());
        let dest = unique_attachment_path(&attachment_dir, &file_name);
        if let Err(e) = std::fs::copy(&resolved_src, &dest) {
            let _ = std::fs::remove_file(&dest);
            discard_staged_copies(staged_copies);
            return Err(handler_error(format!(
                "could not preserve declared scratch artifact {artifact}: {e}"
            )));
        }
        let dest_real = std::fs::canonicalize(&dest).unwrap_or_else(|_| dest.clone());
        staged_copies.push(dest.clone());
        staged_paths.push(dest_real.clone());
        persisted.push(dest_real.to_string_lossy().into_owned());
        changed = true;
    }
    if !changed {
        return Ok(());
    }
    if let Some(Value::Object(obj)) = metadata.as_mut() {
        obj.insert("artifacts".to_owned(), json!(persisted));
    }
    for path in staged_paths {
        let file_name = path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "artifact".to_owned());
        let size = std::fs::metadata(&path)
            .map(|m| m.len() as i64)
            .unwrap_or(0);
        let stored = path.to_string_lossy().into_owned();
        conn.execute(
            "INSERT INTO task_attachments (task_id, filename, stored_path, content_type, size, uploaded_by, created_at) \
             VALUES (?1, ?2, ?3, NULL, ?4, ?5, ?6)",
            params![tid, file_name, stored, size, uploaded_by, now],
        )
        .map_err(|e| handler_error(format!("completion attachment insert: {e}")))?;
        append_event(
            conn,
            tid,
            "attached",
            Some(&json!({"filename": file_name, "size": size, "by": uploaded_by})),
            None,
        )?;
    }
    Ok(())
}

fn handle_attach(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_attach", args, false)?;
    let filename = require_text(args, "filename", "filename is required")?;
    let content_b64 = require_text(args, "content_base64", "content_base64 is required")?;
    let data = STANDARD
        .decode(content_b64.trim())
        .map_err(|e| invalid(format!("content_base64 is not valid base64: {e}")))?;
    let (conn, board) = open_board_for(&home, args)?;
    require_task(&conn, &tid)?;
    let content_type = trimmed_arg(args, "content_type");
    let id = store_attachment(
        &home,
        &board,
        &conn,
        &tid,
        &filename,
        &data,
        content_type.as_deref(),
    )?;
    Ok(json!({"ok": true, "task_id": tid, "attachment_id": id, "size": data.len()}))
}

fn derive_filename(url: &str) -> String {
    let path = url.split(['?', '#']).next().unwrap_or(url);
    let leaf = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(leaf);
    let trimmed = decoded.trim();
    if trimmed.is_empty() {
        "download".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn handle_attach_url(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = worker_guard("kanban_attach_url", args, false)?;
    let url = require_text(args, "url", "url is required")?;
    let filename = trimmed_arg(args, "filename")
        .or_else(|| trimmed_arg(args, "title"))
        .unwrap_or_else(|| derive_filename(&url));
    let (conn, board) = open_board_for(&home, args)?;
    require_task(&conn, &tid)?;
    let (data, fetched_ct) = web::fetch_with_cap(context, &url, MAX_ATTACHMENT_BYTES)
        .map_err(|e| handler_error(format!("kanban_attach_url: {e}")))?;
    let ct = trimmed_arg(args, "content_type").or(fetched_ct);
    let id = store_attachment(&home, &board, &conn, &tid, &filename, &data, ct.as_deref())?;
    Ok(json!({"ok": true, "task_id": tid, "attachment_id": id, "size": data.len()}))
}

fn handle_attachments(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let tid = require_task_id(args)?;
    let conn = open_board_for(&home, args)?.0;
    require_task(&conn, &tid)?;
    let attachments = list_task_attachments(&conn, &tid)?;
    Ok(json!({"ok": true, "task_id": tid, "attachments": attachments}))
}

fn is_valid_reasoning(level: &str) -> bool {
    matches!(
        level.to_lowercase().as_str(),
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max" | "ultra"
    )
}

fn resolve_session_id(args: &Value, home: &Arc<crate::home::ProfileHome>) -> Option<String> {
    let state_path = home.state_path();
    if !state_path.exists() {
        return None;
    }
    let conn = Connection::open_with_flags(&state_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()?;
    let exists = |id: &str| -> bool {
        conn.query_row("SELECT 1 FROM sessions WHERE id = ?1", params![id], |r| {
            r.get::<_, i64>(0)
        })
        .optional()
        .is_ok_and(|v| v.is_some())
    };
    if let Some(id) = trimmed_arg(args, "session_id") {
        if exists(&id) {
            return Some(id);
        }
    }
    if let Ok(env_id) = std::env::var("HERMES_SESSION_ID") {
        let env_id = env_id.trim().to_owned();
        if !env_id.is_empty() && exists(&env_id) {
            return Some(env_id);
        }
    }
    None
}

fn handle_create(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    reject_delegated_child_mutation("kanban_create")?;
    let title = require_text(args, "title", "title is required")?;
    let assignee = trimmed_arg(args, "assignee")
        .map(|a| canonical_assignee(&a))
        .ok_or_else(|| {
            invalid(
                "assignee is required — name the profile that should execute this \
                 task (the dispatcher will only spawn tasks with an assignee)",
            )
        })?;
    let workspace_kind_in = trimmed_arg(args, "workspace_kind");
    let workspace_path = trimmed_arg(args, "workspace_path");
    let project_id: Option<String> = if args.get("project").is_some() {
        match args.get("project") {
            Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
            _ => None,
        }
    } else {
        trimmed_arg(args, "project_id")
    };
    let triage = parse_bool(args, "triage")?;
    let skills = str_list(args, "skills")?;
    let goal_mode = parse_bool(args, "goal_mode")?;
    let goal_max_turns = opt_int(args, "goal_max_turns")?;
    let model_override = trimmed_arg(args, "model");
    let provider_override = trimmed_arg(args, "provider");
    if provider_override.is_some() && model_override.is_none() {
        return Err(invalid("'provider' requires 'model' to be set as well"));
    }
    let parents = str_list(args, "parents")?;
    let initial_status =
        trimmed_arg(args, "initial_status").unwrap_or_else(|| "running".to_owned());
    if !INITIAL_STATUSES.contains(&initial_status.as_str()) {
        return Err(invalid(format!(
            "initial_status must be one of {}",
            INITIAL_STATUSES.join(", ")
        )));
    }
    let workspace_kind = match workspace_kind_in.as_deref() {
        None => "scratch".to_owned(),
        Some(w) if WORKSPACE_KINDS.contains(&w) => w.to_owned(),
        Some(other) => {
            return Err(invalid(format!(
                "workspace_kind '{other}' must be one of {}",
                WORKSPACE_KINDS.join(", ")
            )))
        }
    };
    let branch_name = trimmed_arg(args, "branch_name");
    if branch_name.is_some() && workspace_kind != "worktree" {
        return Err(invalid("branch_name is only valid for worktree workspaces"));
    }
    let tenant = trimmed_arg(args, "tenant").or_else(|| {
        std::env::var("HERMES_TENANT")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    });
    let priority = opt_int(args, "priority")?.unwrap_or(0);
    let max_runtime = opt_int(args, "max_runtime_seconds")?;
    let max_retries = opt_int(args, "max_retries")?;
    let reasoning = trimmed_arg(args, "reasoning_effort");
    if let Some(r) = &reasoning {
        if !is_valid_reasoning(r) {
            return Err(invalid(format!(
                "reasoning_effort '{r}' is not a known level"
            )));
        }
    }
    let idempotency_key = trimmed_arg(args, "idempotency_key");
    let completion_contract = trimmed_arg(args, "completion_contract");
    let body = redact_opt(str_arg(args, "body").map(str::to_owned));
    let session_id = resolve_session_id(args, &home);
    let created_by = author_of(&home);

    let mut conn = open_board_for(&home, args)?.0;
    if let Some(key) = &idempotency_key {
        let existing: Option<String> = conn
            .query_row(
                "SELECT id FROM tasks WHERE idempotency_key = ?1 AND status != 'archived' ORDER BY created_at DESC LIMIT 1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(|e| handler_error(format!("idempotency lookup: {e}")))?;
        if let Some(id) = existing {
            let task = require_task(&conn, &id)?;
            let mut out = Map::new();
            out.insert("ok".to_owned(), json!(true));
            out.insert("task_id".to_owned(), json!(id));
            if let Value::Object(m) = fields_of(
                &task,
                &["status", "workspace_kind", "workspace_path", "project_id"],
            ) {
                out.extend(m);
            }
            out.insert("gated".to_owned(), json!(false));
            let subscribed = maybe_auto_subscribe(&home, &conn, &id);
            out.insert("subscribed".to_owned(), json!(subscribed));
            return Ok(Value::Object(out));
        }
    }

    for pid in &parents {
        if get_task(&conn, pid)?.is_none() {
            return Err(invalid(format!("unknown parent task(s): {pid}")));
        }
    }

    let now = now_seconds();
    let mut last_error: Option<ToolError> = None;
    for _attempt in 0..2 {
        let task_id = new_task_id();
        let status = if initial_status == "blocked" {
            "blocked"
        } else if triage {
            "triage"
        } else {
            let mut open = false;
            for pid in &parents {
                if let Some(p) = get_task(&conn, pid)? {
                    let st = task_status(&p);
                    if st != "done" && st != "archived" {
                        open = true;
                    }
                }
            }
            if open {
                "todo"
            } else {
                "ready"
            }
        };
        let effective_tenant = tenant.clone().or_else(|| {
            parents.iter().find_map(|pid| {
                get_task(&conn, pid)
                    .ok()
                    .flatten()
                    .and_then(|t| t.get("tenant").and_then(Value::as_str).map(str::to_owned))
            })
        });
        let gating_parent: Option<String> = if status == "todo" {
            let mut found = None;
            for pid in &parents {
                if let Some(p) = get_task(&conn, pid)? {
                    let st = task_status(&p);
                    if st != "done" && st != "archived" {
                        found = Some(pid.clone());
                        break;
                    }
                }
            }
            found
        } else {
            None
        };
        let skills_text = if skills.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&skills).unwrap_or_default())
        };
        // Clone the owned inputs the closure needs so it stays 'static-free.
        let title_owned = title.clone();
        let assignee_owned = assignee.clone();
        let body_owned = body.clone();
        let parents_owned = parents.clone();
        let workspace_kind_owned = workspace_kind.clone();
        let workspace_path_owned = workspace_path.clone();
        let branch_owned = branch_name.clone();
        let project_owned = project_id.clone();
        let tenant_owned = effective_tenant.clone();
        let idem_owned = idempotency_key.clone();
        let skills_owned = skills_text.clone();
        let model_owned = model_override.clone();
        let provider_owned = provider_override.clone();
        let reasoning_owned = reasoning.clone();
        let session_owned = session_id.clone();
        let contract_owned = completion_contract.clone();
        let created_owned = created_by.clone();
        let gating_owned = gating_parent.clone();
        let status_owned = status.to_owned();
        let result = write_txn(&mut conn, |tx| {
            tx.execute(
                "INSERT INTO tasks (id, title, body, assignee, status, priority, created_by, created_at, \
                 workspace_kind, workspace_path, branch_name, project_id, tenant, idempotency_key, \
                 max_runtime_seconds, max_retries, skills, model_override, provider_override, reasoning_effort, \
                 goal_mode, goal_max_turns, session_id, completion_contract) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)",
                params![
                    task_id,
                    redact(title_owned.trim()),
                    body_owned,
                    assignee_owned,
                    status_owned,
                    priority,
                    created_owned,
                    now,
                    workspace_kind_owned,
                    workspace_path_owned,
                    branch_owned,
                    project_owned,
                    tenant_owned,
                    idem_owned,
                    max_runtime,
                    max_retries,
                    skills_owned,
                    model_owned,
                    provider_owned,
                    reasoning_owned,
                    if goal_mode { 1 } else { 0 },
                    goal_max_turns,
                    session_owned,
                    contract_owned,
                ],
            )
            .map_err(|e| handler_error(format!("task insert: {e}")))?;
            for pid in &parents_owned {
                tx.execute(
                    "INSERT OR IGNORE INTO task_links (parent_id, child_id) VALUES (?1, ?2)",
                    params![pid, task_id],
                )
                .map_err(|e| handler_error(format!("link insert: {e}")))?;
            }
            append_event(
                tx,
                &task_id,
                "created",
                Some(&json!({"status": status_owned, "assignee": assignee_owned})),
                None,
            )?;
            if status_owned == "blocked" {
                append_event(
                    tx,
                    &task_id,
                    "blocked",
                    Some(
                        &json!({"reason": "initial_status", "status": "blocked", "actor": created_owned}),
                    ),
                    None,
                )?;
            }
            if let Some(g) = &gating_owned {
                append_event(
                    tx,
                    &task_id,
                    "dependency_wait",
                    Some(&json!({"reason": "parent_not_done", "parent": g})),
                    None,
                )?;
            }
            inherit_notify_subs(tx, &task_id, &parents_owned, now)?;
            Ok(task_id.clone())
        });
        match result {
            Ok(task_id) => {
                let subscribed = maybe_auto_subscribe(&home, &conn, &task_id);
                let created = require_task(&conn, &task_id)?;
                let mut out = Map::new();
                out.insert("ok".to_owned(), json!(true));
                out.insert("task_id".to_owned(), json!(task_id));
                if let Value::Object(m) = fields_of(
                    &created,
                    &["status", "workspace_kind", "workspace_path", "project_id"],
                ) {
                    out.extend(m);
                }
                out.insert("gated".to_owned(), json!(gating_parent.is_some()));
                if let Some(g) = &gating_parent {
                    out.insert("gated_by".to_owned(), json!(g));
                }
                out.insert("subscribed".to_owned(), json!(subscribed));
                return Ok(Value::Object(out));
            }
            Err(e) => last_error = Some(e),
        }
    }
    Err(last_error.unwrap_or_else(|| handler_error("task create failed")))
}

fn resume_status_from_events(conn: &Connection, tid: &str) -> Result<String, ToolError> {
    let payload = latest_event_payload(conn, tid, "blocked")?;
    if let Some(src) = payload
        .as_ref()
        .and_then(|v| v.get("source_status"))
        .and_then(Value::as_str)
    {
        if src == "review" {
            return Ok("review".to_owned());
        }
    }
    Ok("ready".to_owned())
}

fn handle_unblock(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    reject_delegated_child_mutation("kanban_unblock")?;
    require_orchestrator_tool("kanban_unblock")?;
    let tid = require_text(args, "task_id", "task_id is required")?;
    enforce_worker_task_ownership(&tid)?;
    let mut conn = open_board_for(&home, args)?.0;
    let mut landed: Option<String> = None;
    write_txn(&mut conn, |tx| {
        let task = get_task(tx, &tid)?
            .ok_or_else(|| invalid(format!("could not unblock {tid} (not blocked or unknown)")))?;
        let status = task_status(&task);
        if status != "blocked" && status != "scheduled" {
            return Err(invalid(format!(
                "could not unblock {tid} (not blocked or unknown)"
            )));
        }
        // Close any dangling run left by the block (invariant recovery).
        let _ = end_run(tx, &tid, "unblocked", &status, None, None, false);
        let resume = if status == "blocked" {
            resume_status_from_events(tx, &tid)?
        } else {
            "ready".to_owned()
        };
        let landing = if parents_satisfied(tx, &tid)? {
            "ready".to_owned()
        } else {
            "todo".to_owned()
        };
        let new_status = if landing == "ready" && resume == "review" {
            "review".to_owned()
        } else {
            landing
        };
        let cur = tx
            .execute(
                "UPDATE tasks SET status = ?1, current_run_id = NULL, scheduled_until = NULL, \
                 consecutive_failures = 0, last_failure_error = NULL \
                 WHERE id = ?2 AND status IN ('blocked', 'scheduled')",
                params![new_status, tid],
            )
            .map_err(|e| handler_error(format!("unblock update: {e}")))?;
        if cur != 1 {
            return Err(invalid(format!(
                "could not unblock {tid} (not blocked or unknown)"
            )));
        }
        append_event(
            tx,
            &tid,
            "unblocked",
            Some(&json!({"status": new_status, "resume_status": resume})),
            None,
        )?;
        landed = Some(new_status);
        Ok(())
    })?;
    Ok(json!({
        "ok": true,
        "task_id": tid,
        "status": landed.unwrap_or_else(|| "ready".to_owned()),
    }))
}

fn would_cycle(conn: &Connection, parent: &str, child: &str) -> Result<bool, ToolError> {
    let mut stack: Vec<String> = vec![child.to_owned()];
    let mut seen: BTreeSet<String> = BTreeSet::new();
    while let Some(node) = stack.pop() {
        if node == parent {
            return Ok(true);
        }
        if !seen.insert(node.clone()) {
            continue;
        }
        for next in child_ids(conn, &node)? {
            stack.push(next);
        }
    }
    Ok(false)
}

fn handle_link(context: &ToolContext, args: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    reject_delegated_child_mutation("kanban_link")?;
    let parent = trimmed_arg(args, "parent_id")
        .ok_or_else(|| invalid("both parent_id and child_id are required"))?;
    let child = trimmed_arg(args, "child_id")
        .ok_or_else(|| invalid("both parent_id and child_id are required"))?;
    if parent == child {
        return Err(invalid("a task cannot depend on itself"));
    }
    let mut conn = open_board_for(&home, args)?.0;
    require_task(&conn, &parent)?;
    let child_task = require_task(&conn, &child)?;
    if task_status(&child_task) == "running" {
        let current_run = child_task.get("current_run_id").and_then(Value::as_i64);
        let expected_child_run = worker_run_id_for(&child);
        if expected_child_run.is_none() || current_run != expected_child_run {
            return Err(invalid(format!(
                "cannot link {parent} -> {child}: child is already running"
            )));
        }
    }
    if would_cycle(&conn, &parent, &child)? {
        return Err(invalid(format!(
            "linking {parent} -> {child} would create a cycle"
        )));
    }
    let mut gated = false;
    write_txn(&mut conn, |tx| {
        tx.execute(
            "INSERT OR IGNORE INTO task_links (parent_id, child_id) VALUES (?1, ?2)",
            params![parent, child],
        )
        .map_err(|e| handler_error(format!("link insert: {e}")))?;
        if !parents_satisfied(tx, &child)? {
            let cur = tx
                .execute(
                    "UPDATE tasks SET status = 'todo' WHERE id = ?1 AND status = 'ready'",
                    params![child],
                )
                .map_err(|e| handler_error(format!("link demote: {e}")))?;
            gated = cur == 1;
        }
        if gated {
            append_event(
                tx,
                &child,
                "dependency_wait",
                Some(&json!({"reason": "parent_not_done", "demoted": true, "parent": parent})),
                None,
            )?;
        }
        append_event(
            tx,
            &child,
            "linked",
            Some(&json!({"parent": parent, "child": child})),
            None,
        )?;
        inherit_notify_subs(tx, &child, std::slice::from_ref(&parent), now_seconds())?;
        Ok(())
    })?;
    let mut out = json!({
        "ok": true,
        "parent_id": parent,
        "child_id": child,
        "gated": gated,
    });
    if gated {
        out["gated_by"] = json!(parent);
    }
    Ok(out)
}

// ── registration ───────────────────────────────────────────────────────────

pub(super) fn register_kanban_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes = &[Scope::Local];

    registry.register(
        "kanban_show",
        "Full task state: row, parents, children, comments, runs, last 50 events. \
         With no task_id and no dispatcher task in scope, returns guidance instead of an error.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string()),
        scopes,
        handle_show,
    )?;
    registry.register(
        "kanban_list",
        "Task summaries with assignee/status/tenant filters. Promotes parent-satisfied \
         tasks to ready before listing.",
        ToolSchema::new()
            .property("assignee", PropertySchema::plain_string())
            .property(
                "status",
                PropertySchema::plain_string_enum(&[
                    "triage",
                    "todo",
                    "scheduled",
                    "ready",
                    "running",
                    "blocked",
                    "review",
                    "done",
                    "archived",
                ]),
            )
            .property("tenant", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property_default(
                "include_archived",
                PropertySchema::boolean(),
                "Include archived tasks.",
                json!(false),
            )
            .property_default(
                "limit",
                PropertySchema::integer(1, MAX_LIST_LIMIT),
                "Optional maximum rows to return.",
                json!(DEFAULT_LIST_LIMIT),
            ),
        scopes,
        handle_list,
    )?;
    registry.register(
        "kanban_complete",
        "Mark the current task done with a structured handoff (summary or result required, \
         plus optional metadata, created_cards, artifacts). Refuses phantom cards and \
         unsatisfied parents without mutating the task.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("summary", PropertySchema::string(0, 8192))
            .property("result", PropertySchema::string(0, 8192))
            .property("metadata", PropertySchema::object())
            .property("created_cards", PropertySchema::string_array(100, 256))
            .property("artifacts", PropertySchema::string_array(100, 4096)),
        scopes,
        handle_complete,
    )?;
    registry.register(
        "kanban_block",
        "Transition the task to blocked with a reason. kind: dependency|needs_input|capability|transient.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("reason", PropertySchema::string(1, 8192))
            .property("kind", PropertySchema::plain_string_enum(BLOCK_KINDS))
            .require("reason"),
        scopes,
        handle_block,
    )?;
    registry.register(
        "kanban_schedule",
        "Park the current task as scheduled until an ISO-8601 deadline or manual unblock.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("reason", PropertySchema::string(0, 8192))
            .property("until", PropertySchema::string(0, 128)),
        scopes,
        handle_schedule,
    )?;
    registry.register(
        "kanban_request_review",
        "Move implementation into the first-class review phase with a summary and optional metadata/artifacts/reviewer.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("summary", PropertySchema::string(1, 8192))
            .property("reviewer", PropertySchema::plain_string())
            .property("artifacts", PropertySchema::string_array(100, 4096))
            .property("metadata", PropertySchema::object())
            .require("summary"),
        scopes,
        handle_request_review,
    )?;
    registry.register(
        "kanban_request_changes",
        "Return a reviewer-owned task to its implementer with required changes (reason required).",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("reason", PropertySchema::string(1, 8192))
            .require("reason"),
        scopes,
        handle_request_changes,
    )?;
    registry.register(
        "kanban_heartbeat",
        "Signal liveness for the running task (optional note).",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("note", PropertySchema::string(0, 4096)),
        scopes,
        handle_heartbeat,
    )?;
    registry.register(
        "kanban_comment",
        "Append a comment to a task's thread. task_id is required; author is the bound profile, never caller-supplied.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("body", PropertySchema::string(1, 16384))
            .require("task_id")
            .require("body"),
        scopes,
        handle_comment,
    )?;
    registry.register(
        "kanban_attach",
        "Attach an inline (base64) file to a task. Filename and base64 content required.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("filename", PropertySchema::string(1, 1024))
            .property("content_base64", PropertySchema::string(1, 34_000_000))
            .property("content_type", PropertySchema::plain_string())
            .require("filename")
            .require("content_base64"),
        scopes,
        handle_attach,
    )?;
    registry.register(
        "kanban_attach_url",
        "Attach a file fetched server-side from an http(s) URL under the shared size cap and SSRF policy.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .property("url", PropertySchema::string(1, 8192))
            .property("filename", PropertySchema::plain_string())
            .property("title", PropertySchema::plain_string())
            .property("content_type", PropertySchema::plain_string())
            .require("url"),
        scopes,
        handle_attach_url,
    )?;
    registry.register(
        "kanban_attachments",
        "List a task's attachments (read-only; no ownership restriction).",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string()),
        scopes,
        handle_attachments,
    )?;
    registry.register(
        "kanban_create",
        "Create a task (optionally gated on parents). title and assignee required; idempotent via idempotency_key.",
        ToolSchema::new()
            .property("title", PropertySchema::string(1, 4096))
            .property("assignee", PropertySchema::plain_string())
            .property("body", PropertySchema::string(0, 65536))
            .property("board", PropertySchema::plain_string())
            .property("tenant", PropertySchema::plain_string())
            .property("priority", PropertySchema::integer(-1000, 1000))
            .property("parents", PropertySchema::string_array(100, 256))
            .property("workspace_kind", PropertySchema::plain_string_enum(WORKSPACE_KINDS))
            .property("workspace_path", PropertySchema::plain_string())
            .property("project", PropertySchema::plain_string())
            .property("project_id", PropertySchema::plain_string())
            .property("idempotency_key", PropertySchema::plain_string())
            .property("max_runtime_seconds", PropertySchema::integer(0, 31_536_000))
            .property("skills", PropertySchema::string_array(100, 256))
            .property("model", PropertySchema::plain_string())
            .property("provider", PropertySchema::plain_string())
            .property_default(
                "goal_mode",
                PropertySchema::boolean(),
                "Whether this task is judged by a goal-mode loop.",
                json!(false),
            )
            .property("goal_max_turns", PropertySchema::integer(0, i64::MAX))
            .property_default(
                "completion_contract",
                PropertySchema::plain_string(),
                "Completion contract for goal-mode tasks.",
                json!("local-only"),
            )
            .property_default(
                "initial_status",
                PropertySchema::plain_string_enum(INITIAL_STATUSES),
                "Initial task status.",
                json!("running"),
            )
            .property("triage", PropertySchema::boolean())
            .property("session_id", PropertySchema::plain_string())
            .require("title")
            .require("assignee"),
        scopes,
        handle_create,
    )?;
    registry.register(
        "kanban_unblock",
        "Transition a blocked/scheduled task to ready (or todo while parents remain open). task_id required.",
        ToolSchema::new()
            .property("task_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .require("task_id"),
        scopes,
        handle_unblock,
    )?;
    registry.register(
        "kanban_link",
        "Add a parent→child dependency edge. Cycles, self-links, and running children are refused.",
        ToolSchema::new()
            .property("parent_id", PropertySchema::plain_string())
            .property("child_id", PropertySchema::plain_string())
            .property("board", PropertySchema::plain_string())
            .require("parent_id")
            .require("child_id"),
        scopes,
        handle_link,
    )?;
    Ok(())
}
