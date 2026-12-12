//! `session_search` over the selected profile's persisted session store.
//!
//! Bounded full-text-ish search (case-insensitive substring over session
//! titles and message contents) against the profile's SQLite state DB,
//! opened read-only. Results are redacted with the runtime redaction shapes,
//! capped in count and snippet size, and never fabricate hits: a missing or
//! empty store is an explicit empty result. Cross-profile access is
//! impossible because the DB path comes only from the bound profile home.

use super::profile::bound_home;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::Path;

const MAX_QUERY_CHARS: usize = 512;
const MAX_RESULTS: usize = 50;
const MAX_SNIPPET_CHARS: usize = 280;
const MAX_SCANNED_MESSAGES: usize = 20_000;

pub(super) fn register_session_search_tool(
    registry: &mut ToolRegistry,
) -> Result<(), RegistryError> {
    registry.register(
        "session_search",
        "Search past sessions in the selected profile's persisted store. \
         Returns bounded, redacted snippets with session and message ids.",
        ToolSchema::new()
            .property("query", PropertySchema::string(1, MAX_QUERY_CHARS))
            .property("limit", PropertySchema::integer(1, MAX_RESULTS as i64))
            .require("query"),
        &[Scope::Local],
        session_search_handler,
    )
}

fn session_search_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|q| !q.is_empty())
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: query"))?;
    let limit = arguments
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(MAX_RESULTS as i64)
        .clamp(1, MAX_RESULTS as i64) as usize;

    let db_path = home.state_path();
    if !db_path.exists() {
        return Ok(json!({
            "query": query,
            "results": [],
            "count": 0,
            "store_exists": false,
        }));
    }
    let connection =
        Connection::open_with_flags(&db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(
            |error| ToolError::handler(format!("cannot open session store read-only: {error}")),
        )?;

    let needle = query.to_lowercase();
    let results = match collect_rows(&connection, &needle, limit) {
        Ok(rows) => rows,
        Err(message) => return Err(ToolError::handler(message)),
    };
    Ok(json!({
        "query": query,
        "results": results,
        "count": results.len(),
        "store_exists": true,
    }))
}

struct Hit {
    session_id: String,
    message_id: i64,
    role: String,
    title: Option<String>,
    snippet: String,
}

fn collect_rows(connection: &Connection, needle: &str, limit: usize) -> Result<Vec<Value>, String> {
    let mut stmt = connection
        .prepare(
            "SELECT m.id, m.session_id, m.role, m.content, s.title \
             FROM messages m JOIN sessions s ON s.id = m.session_id \
             ORDER BY m.id DESC LIMIT ?1",
        )
        .map_err(|error| format!("cannot prepare session search: {error}"))?;
    let rows = stmt
        .query_map([MAX_SCANNED_MESSAGES as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| format!("cannot run session search: {error}"))?;

    let mut hits: Vec<Hit> = Vec::new();
    for row in rows {
        let (id, session_id, role, content, title) = row.map_err(|error| error.to_string())?;
        let title_hit = title
            .as_deref()
            .is_some_and(|t| t.to_lowercase().contains(needle));
        let content_hit = content.to_lowercase().contains(needle);
        if title_hit || content_hit {
            hits.push(Hit {
                session_id,
                message_id: id,
                role,
                title,
                snippet: make_snippet(&content, needle),
            });
            if hits.len() >= limit {
                break;
            }
        }
    }
    drop(stmt);

    Ok(hits
        .into_iter()
        .map(|hit| {
            let (snippet, redacted) = super::redact_text(&hit.snippet, &[]);
            json!({
                "session_id": hit.session_id,
                "message_id": hit.message_id,
                "role": hit.role,
                "session_title": hit.title,
                "snippet": snippet,
                "redacted": redacted,
            })
        })
        .collect())
}

fn make_snippet(content: &str, needle: &str) -> String {
    let lower = content.to_lowercase();
    let start = lower.find(needle).unwrap_or(0);
    let window_start = start.saturating_sub(80);
    let mut snippet: String = content
        .chars()
        .skip(window_start)
        .take(MAX_SNIPPET_CHARS)
        .collect();
    if window_start > 0 {
        snippet = format!("…{snippet}");
    }
    snippet
}

#[allow(dead_code)]
fn _path_marker(_: &Path) {}
