//! `react_to_message` — the agent's one-per-author emoji reaction.
//!
//! Ported from the pinned oracle's `tools/react_to_message_tool.py` at
//! commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. Message resolution is
//! the oracle's exact rule: an explicit `message_row_id` must belong to the
//! live durable session; otherwise the latest non-empty user row is chosen,
//! with `messages_back` stepping to earlier turns. The session key comes from
//! `HERMES_SESSION_ID`, falling back to `HERMES_SESSION_KEY`.
//!
//! Store boundary: this candidate's reduced session schema has no
//! `display_metadata` column, so reactions live in a profile-scoped SQLite
//! store beside the desktop-bridge state
//! (`<home>/desktop-bridge/reactions.db`) instead of in the message row. The
//! observable tapback semantics are the oracle's: one reaction per author per
//! message, the same emoji retracts, a different emoji replaces, an empty
//! emoji retracts, and the row's reactions are returned after the write.
//! There is no desktop renderer in this runtime, so the oracle's
//! `message.reaction` live-paint emission is not produced; the persisted
//! result is the whole observable effect here.

use super::profile::bound_home;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use crate::persistence::SessionStore;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

const AUTHOR: &str = "agent";

const DESCRIPTION: &str = "React to a message with a single emoji, the way you'd tapback in iMessage. Reach for it when a reaction is what a person would do: something funny gets a 😂, warmth gets a ❤️, a plan you're on board with gets a 👍 — then just carry on with whatever the message actually needs. If a reaction says it all, it can BE the reply (skip the redundant 'sounds good!' turn). Use it like a person would: occasionally, when felt — not on every message, and never as a status signal. NEVER narrate or explain a reaction ('I reacted with...', 'Reacting now') — the emoji appearing on the bubble is the whole point, and commentary kills it. Defaults to the user's most recent message. One reaction per message: a different emoji replaces yours, an empty string retracts it.";

fn handler_error(message: impl Into<String>) -> ToolError {
    ToolError::handler(message)
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn reactions_path(home: &crate::home::ProfileHome) -> PathBuf {
    home.home.join("desktop-bridge").join("reactions.db")
}

fn open_reactions(home: &crate::home::ProfileHome) -> Result<Connection, ToolError> {
    home.ensure()
        .map_err(|error| handler_error(format!("cannot ensure profile home: {error}")))?;
    let path = reactions_path(home);
    let existing = path.exists();
    if let Some(parent) = path.parent() {
        let parent_existed = parent.exists();
        std::fs::create_dir_all(parent)
            .map_err(|error| handler_error(format!("cannot create reaction store: {error}")))?;
        #[cfg(unix)]
        if !parent_existed {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let connection = Connection::open(&path)
        .map_err(|error| handler_error(format!("cannot open reaction store: {error}")))?;
    connection
        .execute_batch(
            "PRAGMA journal_mode = WAL;
             -- Reactions are cosmetic local state; skipping the per-commit
             -- fsync keeps a UI tapback off the disk-latency critical path.
             PRAGMA synchronous = OFF;
             PRAGMA busy_timeout = 5000;
             CREATE TABLE IF NOT EXISTS message_reactions (
                 session_id     TEXT NOT NULL,
                 message_row_id INTEGER NOT NULL,
                 author         TEXT NOT NULL,
                 emoji          TEXT NOT NULL,
                 at             REAL NOT NULL,
                 seen           INTEGER NOT NULL DEFAULT 0,
                 PRIMARY KEY (session_id, message_row_id, author)
             );",
        )
        .map_err(|error| handler_error(format!("cannot initialize reaction store: {error}")))?;
    #[cfg(unix)]
    if !existing {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(connection)
}

fn session_key() -> Option<String> {
    for name in ["HERMES_SESSION_ID", "HERMES_SESSION_KEY"] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_owned());
            }
        }
    }
    None
}

fn reactions_for(
    connection: &Connection,
    session_id: &str,
    row_id: i64,
) -> Result<Vec<Value>, ToolError> {
    let mut statement = connection
        .prepare(
            "SELECT emoji, author, at, seen FROM message_reactions
             WHERE session_id = ?1 AND message_row_id = ?2
             ORDER BY at ASC, author ASC",
        )
        .map_err(|error| handler_error(format!("cannot read reactions: {error}")))?;
    let rows = statement
        .query_map(params![session_id, row_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, f64>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(|error| handler_error(format!("cannot read reactions: {error}")))?;
    let mut reactions = Vec::new();
    for row in rows {
        let (emoji, author, at, seen) =
            row.map_err(|error| handler_error(format!("cannot read reactions: {error}")))?;
        let mut reaction = json!({"emoji": emoji, "author": author, "at": at});
        if seen != 0 {
            reaction["seen"] = Value::Bool(true);
        }
        reactions.push(reaction);
    }
    Ok(reactions)
}

fn set_reaction(
    connection: &Connection,
    session_id: &str,
    row_id: i64,
    emoji: &str,
) -> Result<Vec<Value>, ToolError> {
    let transaction = connection
        .unchecked_transaction()
        .map_err(|error| handler_error(format!("cannot start reaction write: {error}")))?;
    let existing = transaction
        .query_row(
            "SELECT emoji FROM message_reactions
             WHERE session_id = ?1 AND message_row_id = ?2 AND author = ?3",
            params![session_id, row_id, AUTHOR],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(|error| handler_error(format!("cannot read reaction: {error}")))?;
    if emoji.is_empty() || existing.as_deref() == Some(emoji) {
        transaction
            .execute(
                "DELETE FROM message_reactions
                 WHERE session_id = ?1 AND message_row_id = ?2 AND author = ?3",
                params![session_id, row_id, AUTHOR],
            )
            .map_err(|error| handler_error(format!("cannot retract reaction: {error}")))?;
    } else {
        transaction
            .execute(
                "INSERT INTO message_reactions
                     (session_id, message_row_id, author, emoji, at, seen)
                 VALUES (?1, ?2, ?3, ?4, ?5, 0)
                 ON CONFLICT(session_id, message_row_id, author)
                 DO UPDATE SET emoji = excluded.emoji, at = excluded.at, seen = 0",
                params![session_id, row_id, AUTHOR, emoji, now_seconds()],
            )
            .map_err(|error| handler_error(format!("cannot store reaction: {error}")))?;
    }
    transaction
        .commit()
        .map_err(|error| handler_error(format!("cannot commit reaction: {error}")))?;
    reactions_for(connection, session_id, row_id)
}

fn handle_react(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let emoji = arguments
        .get("emoji")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    // The oracle refuses a session-less call before opening storage.
    let Some(session_id) = session_key() else {
        return Err(handler_error(
            "No active session — reactions need a persisted conversation.",
        ));
    };
    let home = bound_home(context)?;
    let store =
        SessionStore::open(&home).map_err(|_| handler_error("Session storage is unavailable."))?;
    let requested_row = arguments.get("message_row_id").and_then(Value::as_i64);
    let row_id = if let Some(row_id) = requested_row {
        if store
            .message_role(&session_id, row_id)
            .map_err(|_| handler_error("Session storage is unavailable."))?
            .is_none()
        {
            return Err(handler_error(format!(
                "Message {row_id} is not part of this conversation."
            )));
        }
        row_id
    } else {
        let back = arguments
            .get("messages_back")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .max(0);
        match store
            .latest_message_row(&session_id, "user", back)
            .map_err(|_| handler_error("Session storage is unavailable."))?
        {
            Some(row_id) => row_id,
            None if back == 0 => return Err(handler_error("No user message to react to yet.")),
            None => return Err(handler_error(format!("No user message found {back} back."))),
        }
    };
    let reactions = set_reaction(&open_reactions(&home)?, &session_id, row_id, &emoji)?;
    Ok(json!({
        "success": true,
        "row_id": row_id,
        "reactions": reactions,
    }))
}

fn react_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "emoji",
            PropertySchema::plain_string(),
            "The emoji to react with (e.g. '❤️', '😂', '👍'). Pass an empty string to remove your reaction.",
        )
        .property_documented(
            "message_row_id",
            PropertySchema::integer(i64::MIN, i64::MAX),
            "Optional. The specific message to react to. Omit to react to the user's latest message, which is almost always what you want.",
        )
        .property_documented(
            "messages_back",
            PropertySchema::integer(i64::MIN, i64::MAX),
            "Optional. React to an EARLIER user message: 1 = the one before the latest, 2 = two before, and so on. For when something lands late — the joke you only got after answering.",
        )
        .require("emoji")
}

pub(super) fn register_react_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "react_to_message",
        DESCRIPTION,
        react_schema(),
        &[Scope::Local],
        handle_react,
    )
}
