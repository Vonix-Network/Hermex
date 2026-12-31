//! Session mutation and transcript-navigation routes (`/api/sessions/*`).
//!
//! The local store has no `pinned`/`unread`/`project_id`/revision columns; the routes answer the
//! upstream desktop mutation contract with a stable zero revision/generation and apply the fields
//! the store does own (`title`, `archived`).

use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::web_common::{atomic_write_text, detail, json_body, profile_for, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};

const META_FILE: &str = "sessions-meta.json";

pub(crate) fn load_meta(home: &ProfileHome) -> Map<String, Value> {
    let path = home.home.join(META_FILE);
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn save_meta(home: &ProfileHome, meta: &Map<String, Value>) -> Result<(), String> {
    let text = serde_json::to_string_pretty(&Value::Object(meta.clone()))
        .map_err(|error| error.to_string())?;
    atomic_write_text(&home.home.join(META_FILE), &text).map_err(|error| error.to_string())
}

fn meta_entry<'a>(meta: &'a Map<String, Value>, session_id: &str) -> &'a Value {
    static EMPTY: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    meta.get(session_id)
        .unwrap_or_else(|| EMPTY.get_or_init(|| json!({})))
}

/// Sidecar flags exposed by the upstream desktop contract. `hidden` is also persisted durably
/// in the store's `state_meta` for default-list filtering; the sidecar keeps all flags observable
/// across non-owned detail/list reads. Callers that project many rows should load the sidecar
/// once with [`load_meta`] and pass it to [`apply_session_meta_with_meta`].
pub fn apply_session_meta(home: &ProfileHome, session: &mut Value) {
    let meta = load_meta(home);
    apply_session_meta_with_meta(&meta, session);
}

pub(crate) fn apply_session_meta_with_meta(meta: &Map<String, Value>, session: &mut Value) {
    let Some(id) = session.get("id").and_then(Value::as_str).map(str::to_owned) else {
        return;
    };
    let entry = meta_entry(meta, &id);
    let Some(object) = session.as_object_mut() else {
        return;
    };
    for key in [
        "pinned",
        "unread",
        "hidden",
        "project_id",
        "project_membership",
    ] {
        let mut value = entry.get(key).cloned().unwrap_or_else(|| match key {
            "pinned" | "unread" | "hidden" => Value::Bool(false),
            _ => Value::Null,
        });
        if key == "hidden"
            && object
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            value = Value::Bool(true);
        }
        object.insert(key.to_owned(), value);
    }
}

fn remove_meta_entries(home: &ProfileHome, ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let mut meta = load_meta(home);
    let mut changed = false;
    for id in ids {
        changed |= meta.remove(id).is_some();
    }
    if changed {
        let _ = save_meta(home, &meta);
    }
}

fn safe_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && !value.contains('/')
        && !value.contains("..")
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':'))
}

fn mutation_snapshot(session_id: &str, exists: bool) -> Value {
    json!({
        "session_id": session_id,
        "exists": exists,
        "runtime_revision": 0,
        "runtime_generation": if exists { json!(0) } else { Value::Null },
        "project_id": Value::Null,
    })
}

/// Resolve a mutation's target profile: an explicit body `profile` names a specific profile
/// home (the upstream destructive/mutation routes accept it independent of the query string).
fn body_profile(
    home: &ProfileHome,
    request: &Request,
    body: &Value,
) -> Result<ProfileHome, Response> {
    if let Some(name) = body.get("profile").and_then(Value::as_str).map(str::trim) {
        if !name.is_empty() && name != home.name {
            let selected = home
                .for_name(name)
                .map_err(|_| detail(404, "profile not found"))?;
            if !selected.home.is_dir() {
                return Err(detail(404, "profile not found"));
            }
            return Ok(selected);
        }
        if name == home.name {
            return Ok(home.clone());
        }
    }
    profile_for(home, request)
}

fn with_store<T>(
    home: &ProfileHome,
    f: impl FnOnce(&SessionStore) -> Result<T, crate::error::AppError>,
) -> Result<T, Response> {
    if !home.state_path().try_exists().unwrap_or(false) {
        return Err(detail(404, "session not found"));
    }
    let store = SessionStore::open(home).map_err(|error| detail(500, error.to_string()))?;
    f(&store).map_err(|error| detail(500, error.to_string()))
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/sessions/") {
        return None;
    }
    let rest = &path["/api/sessions/".len()..];
    match rest {
        "owner-backfill" => return Some(owner_backfill(request, home)),
        "bulk-delete" => return Some(bulk_delete(request, home)),
        "import" => return Some(import_sessions(request, home)),
        "empty/count" => return Some(empty_count(request, home)),
        "empty" => return Some(delete_empty(request, home)),
        "stats" => return Some(stats(request, home)),
        "prune" => return Some(prune(request, home)),
        _ => {}
    }
    return session_subroute(request, home, rest);
}

fn owner_backfill(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match body_profile(home, request, &body) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(
            200,
            &json!({"ok": true, "stamped": 0, "profile": profile.name}),
        );
    }
    let stamped = match rusqlite::Connection::open(profile.state_path()) {
        Ok(connection) => match connection.execute(
            "UPDATE sessions SET profile = ?1 WHERE TRIM(COALESCE(profile, '')) = ''",
            rusqlite::params![profile.name],
        ) {
            Ok(count) => count,
            Err(error) => return detail(500, error.to_string()),
        },
        Err(error) => return detail(500, error.to_string()),
    };
    Response::json(
        200,
        &json!({"ok": true, "stamped": stamped, "profile": profile.name}),
    )
}

fn session_subroute(request: &Request, home: &ProfileHome, rest: &str) -> Option<Response> {
    let (session_id, suffix) = match rest.split_once('/') {
        Some((id, suffix)) => (id, Some(suffix)),
        None => (rest, None),
    };
    if !safe_id(session_id) {
        return None;
    }
    let suffix = suffix.unwrap_or("");
    match suffix {
        "" => match request.method.as_str() {
            "PATCH" | "PUT" => Some(patch_session(request, home, session_id)),
            "DELETE" => Some(delete_session(request, home, session_id)),
            _ => None,
        },
        "mutation-snapshot" => Some(mutation_snapshot_route(request, home, session_id)),
        "export" => Some(export_session_route(request, home, session_id)),
        "messages/around" => Some(messages_around(request, home, session_id)),
        "timeline" => Some(timeline(request, home, session_id)),
        "latest-descendant" => Some(latest_descendant(request, home, session_id)),
        _ => {
            if let Some(message_id) = suffix.strip_prefix("messages/") {
                if !message_id.is_empty() && !message_id.contains('/') {
                    return Some(message_detail(request, home, session_id, message_id));
                }
            }
            None
        }
    }
}

fn bulk_delete(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match body_profile(home, request, &body) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Some(raw_ids) = body.get("ids").and_then(Value::as_array) else {
        return detail(400, "ids must be an array");
    };
    if raw_ids.len() > 500 {
        return detail(400, "ids must contain at most 500 entries");
    }
    let mut ids = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for raw in raw_ids {
        let Some(id) = raw.as_str().filter(|id| !id.is_empty()) else {
            return detail(400, "ids must contain only session id strings");
        };
        if seen.insert(id.to_owned()) {
            ids.push(id.to_owned());
        }
    }
    if ids.is_empty() || !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(
            200,
            &json!({"ok": true, "deleted": 0, "skipped_active": []}),
        );
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    match store.delete_sessions(&ids) {
        Ok(outcome) => {
            remove_meta_entries(&profile, &outcome.removed_ids);
            Response::json(
                200,
                &json!({"ok": true, "deleted": outcome.deleted, "skipped_active": []}),
            )
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn import_sessions(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    if request.body.len() > 25 * 1024 * 1024 {
        return detail(413, "Session import payload is too large");
    }
    let mut profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if let Some(name) = body.get("profile").and_then(Value::as_str) {
        if !name.is_empty() && name != profile.name {
            match home.for_name(name) {
                Ok(selected) => profile = selected,
                Err(_) => return detail(404, "profile not found"),
            }
        }
    }
    let Some(sessions) = body.get("sessions").and_then(Value::as_array) else {
        return detail(400, "Invalid session import payload");
    };
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    let mut results = Vec::new();
    let mut imported_ids = Vec::new();
    for entry in sessions {
        if !entry.is_object() {
            return detail(400, "Invalid session import payload");
        }
        let text = match serde_json::to_string(entry) {
            Ok(text) => text,
            Err(_) => return detail(400, "Invalid session import payload"),
        };
        match store.import_session_json(&text) {
            Ok(result) => {
                imported_ids.push(result.session_id.clone());
                results.push(json!({
                    "session_id": result.session_id,
                    "imported": result.imported,
                    "messages": result.messages,
                    "provenance": result.provenance,
                }));
            }
            Err(crate::error::AppError::InvalidInput(message)) => {
                return detail(400, &format!("Invalid session import payload: {message}"));
            }
            Err(error) => return detail(500, error.to_string()),
        }
    }
    let anchor = sessions
        .first()
        .and_then(|entry| entry.get("id"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    Response::json(
        200,
        &json!({
            "ok": true,
            "operation": "import",
            "session_id": anchor,
            "imported": imported_ids.len(),
            "imported_ids": imported_ids,
            "results": results,
            "deleted_ids": [],
            "runtime_revision": 0,
            "runtime_generation": 0,
            "request_id": body.get("request_id").cloned().unwrap_or(Value::Null),
        }),
    )
}

fn empty_count(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(200, &json!({"count": 0}));
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    match store.list(u32::MAX) {
        Ok(sessions) => {
            let count = sessions
                .iter()
                .filter(|session| {
                    session.ended_at.is_some() && !session.archived && session.message_count == 0
                })
                .count();
            Response::json(200, &json!({"count": count}))
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn delete_empty(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["DELETE"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(200, &json!({"ok": true, "deleted": 0}));
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    match store.delete_empty() {
        Ok(removed) => {
            remove_meta_entries(&profile, &removed);
            Response::json(200, &json!({"ok": true, "deleted": removed.len()}))
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn stats(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(
            200,
            &json!({"total": 0, "active_store": 0, "archived": 0, "messages": 0, "by_source": {}}),
        );
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    match store.list(u32::MAX) {
        Ok(sessions) => {
            let total = sessions.len();
            let archived = sessions.iter().filter(|session| session.archived).count();
            let messages: i64 = sessions
                .iter()
                .map(|session| session.message_count.max(0))
                .sum();
            let meta = load_meta(&profile);
            let mut by_source = serde_json::Map::new();
            for session in &sessions {
                let source = meta
                    .get(&session.id)
                    .and_then(|entry| entry.get("source"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|source| !source.is_empty())
                    .unwrap_or("cli");
                let count = by_source.get(source).and_then(Value::as_u64).unwrap_or(0) + 1;
                by_source.insert(source.to_owned(), json!(count));
            }
            Response::json(
                200,
                &json!({
                    "total": total,
                    "active_store": total - archived,
                    "archived": archived,
                    "messages": messages,
                    "by_source": Value::Object(by_source),
                }),
            )
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn export_session_route(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let found = match with_store(&profile, |store| {
        let Some(session) = store.get(session_id)? else {
            return Ok(None);
        };
        let messages = store.read_messages(session_id)?;
        Ok(Some((session, messages)))
    }) {
        Ok(found) => found,
        Err(response) => return response,
    };
    let Some((session, messages)) = found else {
        return detail(404, "session not found");
    };
    let mut body = json!(session);
    if let Some(object) = body.as_object_mut() {
        object.insert("session_id".to_owned(), json!(session.id));
        object.insert("is_active".to_owned(), json!(session.ended_at.is_none()));
        object.insert("messages".to_owned(), json!(messages));
    }
    apply_session_meta(&profile, &mut body);
    Response::json(200, &body)
}

fn prune(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match body_profile(home, request, &body) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let dry_run = body
        .get("dry_run")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_window = body.get("started_before").and_then(Value::as_f64).is_some()
        || body.get("started_after").and_then(Value::as_f64).is_some();
    let explicit_cutoff = body
        .get("older_than_days")
        .map(|value| !value.is_null())
        .unwrap_or(false);
    let older_than_days = match body.get("older_than_days") {
        None | Some(Value::Null) => None,
        Some(value) => match value.as_f64() {
            Some(days) if days.is_finite() => Some(days),
            _ => return detail(400, "older_than_days must be a number"),
        },
    };
    if let Some(days) = older_than_days {
        if days < 1.0 && !has_window {
            return detail(400, "older_than_days must be >= 1");
        }
    }
    let include_archived = body
        .get("include_archived")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let started_before = body.get("started_before").and_then(Value::as_f64);
    let started_after = body.get("started_after").and_then(Value::as_f64);
    let text_filter = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| value.trim_matches('%').to_ascii_lowercase())
    };
    let title_like = text_filter("title_like");
    let model_like = text_filter("model_like");
    let end_reason = text_filter("end_reason");
    let cwd_prefix = text_filter("cwd_prefix");
    let provider = text_filter("provider");
    let branch_like = text_filter("branch_like");
    let source = body
        .get("source")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let string_filter_keys = [
        "source",
        "title_like",
        "end_reason",
        "cwd_prefix",
        "model_like",
        "provider",
        "user_id",
        "chat_id",
        "chat_type",
        "branch_like",
    ];
    let number_filter_keys = [
        "min_messages",
        "max_messages",
        "min_tokens",
        "max_tokens",
        "min_cost",
        "max_cost",
        "min_tool_calls",
        "max_tool_calls",
    ];
    let attr_filter_set = string_filter_keys
        .iter()
        .chain(number_filter_keys.iter())
        .any(|key| {
            body.get(*key)
                .map(|value| !value.is_null())
                .unwrap_or(false)
        });
    // A bare prune defaults to 90 days; any attribute filter suppresses the implicit cutoff
    // unless older_than_days was sent explicitly, and any explicit window does the same.
    let effective_cutoff = if has_window {
        None
    } else if older_than_days.is_some() {
        older_than_days
    } else if attr_filter_set && explicit_cutoff {
        None
    } else if attr_filter_set {
        None
    } else {
        Some(90.0)
    };
    let number_filter = |key: &str| body.get(key).and_then(Value::as_f64);
    let min_messages = number_filter("min_messages");
    let max_messages = number_filter("max_messages");
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let cutoff = effective_cutoff.map(|days| now - (days * 86_400.0) as i64);
    if !profile.state_path().try_exists().unwrap_or(false) {
        if dry_run {
            return Response::json(
                200,
                &json!({
                    "ok": true,
                    "removed": 0,
                    "matched": 0,
                    "skipped_open": 0,
                    "oldest_last_active": Value::Null,
                    "newest_last_active": Value::Null,
                    "oldest_started_at": Value::Null,
                    "newest_started_at": Value::Null,
                    "sessions": [],
                }),
            );
        }
        return Response::json(200, &json!({"ok": true, "removed": 0, "skipped_open": 0}));
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    let sessions = match store.list(u32::MAX) {
        Ok(sessions) => sessions,
        Err(error) => return detail(500, error.to_string()),
    };
    let matches_filters = |session: &crate::persistence::SessionSummary| {
        if !include_archived && session.archived {
            return false;
        }
        if let Some(source) = source {
            if source != "cli" && source != "local" {
                return false;
            }
        }
        if let Some(cutoff) = cutoff {
            if session.last_active_at >= cutoff
                || session.ended_at.is_some_and(|ended| ended >= cutoff)
            {
                return false;
            }
        }
        if let Some(before) = started_before {
            if session.started_at as f64 > before {
                return false;
            }
        }
        if let Some(after) = started_after {
            if (session.started_at as f64) < after {
                return false;
            }
        }
        if let Some(needle) = &title_like {
            let title = session.title.as_deref().unwrap_or("").to_ascii_lowercase();
            if !title.contains(needle) {
                return false;
            }
        }
        if let Some(needle) = &model_like {
            if !session.model.to_ascii_lowercase().contains(needle) {
                return false;
            }
        }
        if let Some(needle) = &end_reason {
            let actual = session
                .end_reason
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase();
            if !actual.contains(needle) {
                return false;
            }
        }
        if let Some(minimum) = min_messages {
            if (session.message_count as f64) < minimum {
                return false;
            }
        }
        if let Some(maximum) = max_messages {
            if (session.message_count as f64) > maximum {
                return false;
            }
        }
        // cwd_prefix/provider/branch_like/user_id/chat_id/chat_type and token/cost/tool-call
        // filters have no column in the bounded store; a set string filter that the store
        // cannot observe rejects nothing except provider-style selectors.
        if cwd_prefix.is_some() || provider.is_some() || branch_like.is_some() {
            // The bounded store does not retain these attributes. Leave rows unpruned rather
            // than deleting rows whose unknown attribute may not match.
            return false;
        }
        if ["user_id", "chat_id", "chat_type"]
            .iter()
            .any(|key| text_filter(key).is_some())
        {
            return false;
        }
        if [
            "min_tokens",
            "max_tokens",
            "min_cost",
            "max_cost",
            "min_tool_calls",
            "max_tool_calls",
        ]
        .iter()
        .any(|key| number_filter(key).is_some())
        {
            return false;
        }
        true
    };
    let skipped_open = sessions
        .iter()
        .filter(|session| session.ended_at.is_none() && matches_filters(session))
        .count();
    let mut candidates: Vec<&crate::persistence::SessionSummary> = sessions
        .iter()
        .filter(|session| session.ended_at.is_some() && matches_filters(session))
        .collect();
    candidates.sort_by_key(|session| {
        (
            session.last_active_at,
            session.started_at,
            session.id.clone(),
        )
    });
    if dry_run {
        let rows: Vec<Value> = candidates
            .iter()
            .map(|session| {
                json!({
                    "id": session.id,
                    "source": "cli",
                    "title": session.title,
                    "model": session.model,
                    "started_at": session.started_at,
                    "last_active": session.last_active_at,
                    "message_count": session.message_count,
                })
            })
            .collect();
        let oldest_last_active = candidates.first().map(|row| row.last_active_at);
        let newest_last_active = candidates.last().map(|row| row.last_active_at);
        let oldest_started_at = candidates.iter().map(|row| row.started_at).min();
        let newest_started_at = candidates.iter().map(|row| row.started_at).max();
        return Response::json(
            200,
            &json!({
                "ok": true,
                "removed": 0,
                "matched": rows.len(),
                "skipped_open": skipped_open,
                "oldest_last_active": oldest_last_active,
                "newest_last_active": newest_last_active,
                "oldest_started_at": oldest_started_at,
                "newest_started_at": newest_started_at,
                "sessions": rows,
            }),
        );
    }
    let ids: Vec<String> = candidates
        .iter()
        .map(|session| session.id.clone())
        .collect();
    match store.delete_sessions(&ids) {
        Ok(outcome) => {
            remove_meta_entries(&profile, &outcome.removed_ids);
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "removed": outcome.deleted,
                    "skipped_open": skipped_open,
                }),
            )
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn patch_session(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return detail(404, "session not found");
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    let existing = match store.get(session_id) {
        Ok(Some(session)) => session,
        Ok(None) => return detail(404, "session not found"),
        Err(error) => return detail(500, error.to_string()),
    };
    let mut title_update = None;
    if let Some(title) = body.get("title") {
        match title {
            Value::Null => title_update = Some(None),
            Value::String(text) => title_update = Some(Some(text.clone())),
            _ => return detail(400, "title must be a string or null"),
        }
    }
    if let Some(title) = title_update {
        if let Err(error) = store.set_title(session_id, title.as_deref()) {
            return detail(500, error.to_string());
        }
    }
    if let Some(archived) = body.get("archived") {
        let Some(archived) = archived.as_bool() else {
            return detail(400, "archived must be a boolean");
        };
        if let Err(error) = store.set_archived(session_id, archived) {
            return detail(500, error.to_string());
        }
    }
    let mut requested_flags = Map::new();
    for key in ["pinned", "unread", "hidden"] {
        if let Some(raw) = body.get(key) {
            let Some(value) = raw.as_bool() else {
                return detail(400, &format!("{key} must be a boolean"));
            };
            requested_flags.insert(key.to_owned(), Value::Bool(value));
        }
    }
    if let Some(hidden) = requested_flags.get("hidden").and_then(Value::as_bool) {
        if let Err(error) = store.set_hidden(session_id, hidden) {
            return detail(500, error.to_string());
        }
    }
    let updated = store.get(session_id).ok().flatten().unwrap_or(existing);
    let mut final_hidden = updated.hidden;
    let mut flags = requested_flags;
    if flags.get("pinned").and_then(Value::as_bool) == Some(true) {
        // Upstream `set_session_pinned`: pinning clears `hidden` so the row stays in the default
        // list; the hidden canonical Bot Chat keeps its hidden flag. A pin in the same request
        // wins over an explicit `hidden`, matching the oracle's hidden-then-pinned order.
        let effective_hidden = match flags.get("hidden").and_then(Value::as_bool) {
            Some(value) => value,
            None => {
                let meta = load_meta(&profile);
                updated.hidden
                    || meta_entry(&meta, session_id)
                        .get("hidden")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
            }
        };
        let canonical_bot_chat = effective_hidden && updated.title.as_deref() == Some("Bot Chat");
        if canonical_bot_chat {
            final_hidden = true;
            flags.insert("hidden".to_owned(), Value::Bool(true));
        } else {
            if let Err(error) = store.set_hidden(session_id, false) {
                return detail(500, error.to_string());
            }
            final_hidden = false;
            flags.insert("hidden".to_owned(), Value::Bool(false));
        }
    }
    let mut project_id: Option<Value> = None;
    if let Some(raw) = body.get("project_membership") {
        let Some(object) = raw.as_object() else {
            return detail(400, "project_membership must be an object");
        };
        let state = object
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("assigned");
        if !matches!(state, "assigned" | "detached" | "auto") {
            return detail(
                400,
                "project_membership.state must be assigned, detached, or auto",
            );
        }
        let membership_project = object.get("project_id").and_then(Value::as_str);
        if state == "assigned" {
            let Some(pid) = membership_project.filter(|pid| !pid.is_empty()) else {
                return detail(
                    400,
                    "project_membership.project_id is required when state is assigned",
                );
            };
            project_id = Some(json!(pid));
        } else {
            project_id = Some(Value::Null);
        }
        flags.insert("project_membership".to_owned(), raw.clone());
    }
    if !flags.is_empty() {
        let mut meta = load_meta(&profile);
        let entry = meta
            .entry(session_id.to_owned())
            .or_insert_with(|| json!({}));
        if let Some(object) = entry.as_object_mut() {
            for (key, value) in &flags {
                object.insert(key.clone(), value.clone());
            }
            if let Some(pid) = &project_id {
                object.insert("project_id".to_owned(), pid.clone());
            }
        }
        if let Err(error) = save_meta(&profile, &meta) {
            return detail(500, error);
        }
    }
    let meta = load_meta(&profile);
    let entry = meta_entry(&meta, session_id);
    let mut session = json!({
        "id": updated.id,
        "title": updated.title.clone().unwrap_or_default(),
        "profile": updated.profile,
        "model": updated.model,
        "started_at": updated.started_at,
        "ended_at": updated.ended_at,
        "end_reason": updated.end_reason,
        "archived": updated.archived,
        "hidden": final_hidden,
        "message_count": updated.message_count,
        "last_active_at": updated.last_active_at,
    });
    apply_session_meta(&profile, &mut session);
    let response = json!({
        "ok": true,
        "session_id": session_id,
        "id": session_id,
        "exists": true,
        "runtime_revision": 0,
        "runtime_generation": 0,
        "title": updated.title.clone().unwrap_or_default(),
        "archived": updated.archived,
        "pinned": entry.get("pinned").and_then(Value::as_bool).unwrap_or(false),
        "unread": entry.get("unread").and_then(Value::as_bool).unwrap_or(false),
        "hidden": entry.get("hidden").and_then(Value::as_bool).unwrap_or(false),
        "project_id": entry.get("project_id").cloned().unwrap_or(Value::Null),
        "project_membership": entry.get("project_membership").cloned().unwrap_or(Value::Null),
        "session": session,
    });
    Response::json(200, &response)
}

fn delete_session(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !profile.state_path().try_exists().unwrap_or(false) {
        return Response::json(
            200,
            &json!({"ok": true, "session_id": session_id, "deleted": false, "deleted_ids": []}),
        );
    }
    let store = match SessionStore::open(&profile) {
        Ok(store) => store,
        Err(error) => return detail(500, error.to_string()),
    };
    match store.delete_session(session_id) {
        Ok(deleted) => {
            if deleted {
                remove_meta_entries(&profile, &[session_id.to_owned()]);
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "session_id": session_id,
                    "deleted": deleted,
                    "deleted_ids": if deleted { json!([session_id]) } else { json!([]) },
                }),
            )
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn mutation_snapshot_route(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let exists = if profile.state_path().try_exists().unwrap_or(false) {
        SessionStore::open(&profile)
            .ok()
            .and_then(|store| store.get(session_id).ok().flatten())
            .is_some()
    } else {
        false
    };
    Response::json(200, &mutation_snapshot(session_id, exists))
}

fn latest_descendant(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let exists = if profile.state_path().try_exists().unwrap_or(false) {
        SessionStore::open(&profile)
            .ok()
            .and_then(|store| store.get(session_id).ok().flatten())
            .is_some()
    } else {
        false
    };
    if exists {
        Response::json(
            200,
            &json!({"session_id": session_id, "exists": true, "latest_id": session_id}),
        )
    } else {
        detail(404, "session not found")
    }
}

fn messages_around(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let Some(message_id) = request.query_param("message_id") else {
        return detail(400, "message_id is required");
    };
    let limit = match request.query_param("limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(value) if (1..=2000).contains(&value) => value,
            _ => return detail(400, "limit must be a positive integer"),
        },
        None => 50,
    };
    let messages = match with_store(&profile, |store| {
        if store.get(session_id)?.is_none() {
            return Ok(None);
        }
        Ok(Some(store.read_messages(session_id)?))
    }) {
        Ok(Some(messages)) => messages,
        Ok(None) => return detail(404, "session not found"),
        Err(response) => return response,
    };
    let anchor_index = messages.iter().position(|message| {
        message.id.to_string() == message_id || message.id.to_string() == message_id.trim()
    });
    let Some(anchor_index) = anchor_index else {
        return detail(404, "message not found");
    };
    let half = limit / 2;
    let start = anchor_index.saturating_sub(half);
    let end = (start + limit).min(messages.len());
    let start = end.saturating_sub(limit);
    let page = &messages[start..end];
    Response::json(
        200,
        &json!({
            "session_id": session_id,
            "messages": page,
            "anchor_index": anchor_index,
            "start": start,
            "limit": limit,
            "has_more": end < messages.len() || start > 0,
            "has_more_before": start > 0,
            "has_more_after": end < messages.len(),
        }),
    )
}

fn message_detail(
    request: &Request,
    home: &ProfileHome,
    session_id: &str,
    message_id: &str,
) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let found = match with_store(&profile, |store| {
        if store.get(session_id)?.is_none() {
            return Ok(None);
        }
        let messages = store.read_messages(session_id)?;
        Ok(messages
            .into_iter()
            .find(|message| message.id.to_string() == message_id))
    }) {
        Ok(found) => found,
        Err(response) => return response,
    };
    match found {
        Some(message) => Response::json(200, &json!(message)),
        None => detail(404, "message not found"),
    }
}

fn timeline(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match with_store(&profile, |store| {
        let Some(session) = store.get(session_id)? else {
            return Ok(None);
        };
        let messages = store.read_messages(session_id)?;
        Ok(Some((session, messages)))
    }) {
        Ok(Some((session, messages))) => Response::json(
            200,
            &json!({
                "session_id": session.id,
                "profile": session.profile,
                "messages": messages,
                "total": messages.len(),
                "has_more": false,
                "session": {
                    "id": session.id,
                    "title": session.title.clone().unwrap_or_default(),
                    "profile": session.profile,
                    "model": session.model,
                    "started_at": session.started_at,
                    "archived": session.archived,
                },
            }),
        ),
        Ok(None) => detail(404, "session not found"),
        Err(response) => response,
    }
}
