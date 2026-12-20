//! Session mutation and transcript-navigation routes (`/api/sessions/*`).
//!
//! The local store has no `pinned`/`unread`/`project_id`/revision columns; the routes answer the
//! upstream desktop mutation contract with a stable zero revision/generation and apply the fields
//! the store does own (`title`, `archived`).

use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::web_common::{detail, json_body, profile_for, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};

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
    if rest == "owner-backfill" {
        return Some(owner_backfill(request, home));
    }
    return session_subroute(request, home, rest);
}

fn owner_backfill(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET", "POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    Response::json(
        200,
        &json!({
            "ok": true,
            "profile": profile.name,
            "updated": 0,
            "sessions": 0,
        }),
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

fn patch_session(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !home.state_path().try_exists().unwrap_or(false) {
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
    let updated = store.get(session_id).ok().flatten().unwrap_or(existing);
    Response::json(
        200,
        &json!({
            "ok": true,
            "session_id": session_id,
            "id": session_id,
            "exists": true,
            "runtime_revision": 0,
            "runtime_generation": 0,
            "project_id": Value::Null,
            "title": updated.title.clone().unwrap_or_default(),
            "archived": updated.archived,
            "pinned": body.get("pinned").and_then(Value::as_bool).unwrap_or(false),
            "unread": body.get("unread").and_then(Value::as_bool).unwrap_or(false),
            "session": {
                "id": updated.id,
                "title": updated.title.clone().unwrap_or_default(),
                "profile": updated.profile,
                "model": updated.model,
                "started_at": updated.started_at,
                "ended_at": updated.ended_at,
                "end_reason": updated.end_reason,
                "archived": updated.archived,
                "message_count": updated.message_count,
                "last_active_at": updated.last_active_at,
                "pinned": body.get("pinned").and_then(Value::as_bool).unwrap_or(false),
                "unread": body.get("unread").and_then(Value::as_bool).unwrap_or(false),
            },
        }),
    )
}

fn delete_session(request: &Request, home: &ProfileHome, session_id: &str) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    if !home.state_path().try_exists().unwrap_or(false) {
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
        Ok(deleted) => Response::json(
            200,
            &json!({
                "ok": true,
                "session_id": session_id,
                "deleted": deleted,
                "deleted_ids": if deleted { json!([session_id]) } else { json!([]) },
            }),
        ),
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
    let exists = if home.state_path().try_exists().unwrap_or(false) {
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
    let exists = if home.state_path().try_exists().unwrap_or(false) {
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
