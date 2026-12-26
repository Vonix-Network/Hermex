//! Pairing store, webhooks, credential pool and shared-metrics consent routes.

use crate::credential_pool::{
    load_pool, read_credential_pool, CredentialPool, PooledCredential, AUTH_TYPE_API_KEY,
    SOURCE_MANUAL,
};
use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_set, detail, json_body, now_secs, profile_for, random_hex, read_json_file,
    redact_key, require_method, write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::fs;

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path == "/api/pairing" || path.starts_with("/api/pairing/") {
        let profile = match profile_for(home, request) {
            Ok(profile) => profile,
            Err(response) => return Some(response),
        };
        return Some(pairing_route(
            request,
            &profile,
            &path["/api/pairing".len()..],
        ));
    }
    if path == "/api/webhooks" || path.starts_with("/api/webhooks/") {
        let profile = match profile_for(home, request) {
            Ok(profile) => profile,
            Err(response) => return Some(response),
        };
        return Some(webhooks_route(
            request,
            &profile,
            &path["/api/webhooks".len()..],
        ));
    }
    if path.starts_with("/api/credentials/pool") {
        let profile = match profile_for(home, request) {
            Ok(profile) => profile,
            Err(response) => return Some(response),
        };
        return Some(credential_pool_route(
            request,
            &profile,
            &path["/api/credentials/pool".len()..],
        ));
    }
    if path.starts_with("/api/shared-metrics/consent") {
        let profile = match profile_for(home, request) {
            Ok(profile) => profile,
            Err(response) => return Some(response),
        };
        return Some(consent_route(request, &profile));
    }
    None
}

// ── pairing ────────────────────────────────────────────────────────────

pub(crate) fn pairing_files(
    dir: &std::path::Path,
    suffix: &str,
) -> Vec<(String, std::path::PathBuf)> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let needle = format!("-{suffix}.json");
    let mut out: Vec<(String, std::path::PathBuf)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('_') || !name.ends_with(&needle) {
                return None;
            }
            let platform = name[..name.len() - needle.len()].to_owned();
            Some((platform, entry.path()))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

pub(crate) fn pairing_dir(home: &ProfileHome) -> std::path::PathBuf {
    let legacy = home.home.join("platforms").join("pairing");
    if legacy.is_dir() {
        legacy
    } else {
        home.home.join("pairing")
    }
}

pub(crate) fn pairing_list_pending(home: &ProfileHome) -> Vec<Value> {
    let now = now_secs();
    let mut pending = Vec::new();
    for (platform, path) in pairing_files(&pairing_dir(home), "pending") {
        let Ok(data) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        for (request_id, info) in map {
            let Some(info) = info.as_object() else {
                continue;
            };
            let created = info
                .get("created_at")
                .or_else(|| info.get("expires_at"))
                .and_then(Value::as_f64)
                .unwrap_or(now as f64);
            if info
                .get("expires_at")
                .and_then(Value::as_f64)
                .is_some_and(|expires| expires < now as f64)
            {
                continue;
            }
            pending.push(json!({
                "platform": platform,
                "request_id": request_id,
                "user_id": info.get("user_id").and_then(Value::as_str).unwrap_or(""),
                "user_name": info.get("user_name").and_then(Value::as_str).unwrap_or(""),
                "age_minutes": ((now as f64 - created).max(0.0) / 60.0) as i64,
            }));
        }
    }
    pending
}

pub(crate) fn pairing_list_approved(home: &ProfileHome) -> Vec<Value> {
    let mut approved = Vec::new();
    for (platform, path) in pairing_files(&pairing_dir(home), "approved") {
        let Ok(data) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&data) else {
            continue;
        };
        for (user_id, info) in map {
            let mut row = info.as_object().cloned().unwrap_or_default();
            row.insert("platform".to_owned(), json!(platform));
            row.insert("user_id".to_owned(), json!(user_id));
            approved.push(Value::Object(row));
        }
    }
    approved
}

fn pairing_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let dir = pairing_dir(home);
    match rest {
        "" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({"pending": pairing_list_pending(home), "approved": pairing_list_approved(home)}),
            )
        }
        "/approve" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let platform = body
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let request_id = body
                .get("request_id")
                .and_then(Value::as_str)
                .or_else(|| body.get("code").and_then(Value::as_str))
                .unwrap_or("")
                .trim()
                .to_owned();
            if platform.is_empty() || request_id.is_empty() {
                return detail(400, "platform and request_id or code are required");
            }
            let pending_path = dir.join(format!("{platform}-pending.json"));
            let mut pending = read_json_file(&pending_path)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            let key = if pending.contains_key(&request_id) {
                Some(request_id.clone())
            } else {
                pending.iter().find_map(|(id, info)| {
                    let info = info.as_object()?;
                    let code_matches = info
                        .get("code")
                        .and_then(Value::as_str)
                        .is_some_and(|code| code.eq_ignore_ascii_case(&request_id));
                    code_matches.then(|| id.clone())
                })
            };
            let Some(key) = key else {
                return detail(
                    404,
                    format!(
                        "Pairing request or code not found or expired for platform '{platform}'."
                    ),
                );
            };
            let info = pending.remove(&key).unwrap_or_else(|| json!({}));
            if let Err(error) = write_json_file(&pending_path, &Value::Object(pending)) {
                return detail(500, error);
            }
            let user_id = info
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let user_name = info
                .get("user_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !user_id.is_empty() {
                let approved_path = dir.join(format!("{platform}-approved.json"));
                let mut approved = read_json_file(&approved_path)
                    .and_then(|v| v.as_object().cloned())
                    .unwrap_or_default();
                approved.insert(
                    user_id.clone(),
                    json!({"user_name": user_name, "approved_at": now_secs()}),
                );
                if let Err(error) = write_json_file(&approved_path, &Value::Object(approved)) {
                    return detail(500, error);
                }
            }
            Response::json(
                200,
                &json!({"ok": true, "user": {"platform": platform, "user_id": user_id, "user_name": user_name}}),
            )
        }
        "/revoke" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let platform = body
                .get("platform")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let user_id = body
                .get("user_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if platform.is_empty() || user_id.is_empty() {
                return detail(400, "platform and user_id are required");
            }
            let path = dir.join(format!("{platform}-approved.json"));
            let mut approved = read_json_file(&path)
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            if approved.remove(user_id).is_none() {
                return detail(
                    404,
                    format!("User {user_id} not found in approved list for {platform}."),
                );
            }
            if let Err(error) = write_json_file(&path, &Value::Object(approved)) {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true}))
        }
        "/clear-pending" => {
            if let Err(response) = require_method(request, &["POST", "DELETE"]) {
                return response;
            }
            let mut cleared = 0usize;
            for (_, path) in pairing_files(&dir, "pending") {
                let pending = read_json_file(&path);
                cleared += pending
                    .as_ref()
                    .and_then(Value::as_object)
                    .map(Map::len)
                    .unwrap_or(0);
                if let Err(error) = write_json_file(&path, &json!({})) {
                    return detail(500, error);
                }
            }
            Response::json(200, &json!({"ok": true, "cleared": cleared}))
        }
        _ => detail(404, "not found"),
    }
}

// ── webhooks ───────────────────────────────────────────────────────────

pub(crate) fn webhook_enabled(home: &ProfileHome) -> bool {
    config_file(home)
        .get("platforms")
        .and_then(|platforms| platforms.get("webhook"))
        .and_then(|platform| platform.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

pub(crate) fn webhooks_path(home: &ProfileHome) -> std::path::PathBuf {
    home.home.join("webhook_subscriptions.json")
}

pub(crate) fn webhook_subscriptions(home: &ProfileHome) -> Map<String, Value> {
    read_json_file(&webhooks_path(home))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

pub(crate) fn webhook_summary(name: &str, route: &Value, base_url: &str) -> Value {
    let route = route.as_object().cloned().unwrap_or_default();
    let string = |key: &str| {
        route
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let strings = |key: &str| {
        route
            .get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default()
    };
    json!({
        "name": name,
        "description": string("description"),
        "events": strings("events"),
        "deliver": route.get("deliver").and_then(Value::as_str).filter(|v| !v.is_empty()).unwrap_or("log"),
        "deliver_only": route.get("deliver_only").and_then(Value::as_bool).unwrap_or(false),
        "prompt": string("prompt"),
        "script": string("script"),
        "skills": strings("skills"),
        "created_at": route.get("created_at").cloned().unwrap_or(Value::Null),
        "url": format!("{base_url}/webhooks/{name}"),
        "signature": route.get("signature").cloned().unwrap_or(Value::Null),
        "secret_set": route.get("secret").and_then(Value::as_str).is_some_and(|v| !v.is_empty()),
        "enabled": route.get("enabled").and_then(Value::as_bool).unwrap_or(true),
    })
}

pub(crate) fn webhook_base_url(home: &ProfileHome) -> String {
    let cfg = config_file(home);
    cfg.get("gateway")
        .and_then(|gateway| gateway.get("public_url"))
        .or_else(|| {
            cfg.get("platforms")
                .and_then(|p| p.get("webhook"))
                .and_then(|w| w.get("public_url"))
        })
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("http://127.0.0.1:8765")
        .to_owned()
}

pub(crate) fn find_webhook_key(subscriptions: &Map<String, Value>, name: &str) -> Option<String> {
    let key = name.trim().to_ascii_lowercase();
    subscriptions
        .keys()
        .find(|existing| existing.trim().to_ascii_lowercase() == key)
        .cloned()
}

fn webhooks_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let base_url = webhook_base_url(home);
    match rest {
        "" => match request.method.as_str() {
            "GET" | "HEAD" => {
                let subscriptions = webhook_subscriptions(home);
                let rows: Vec<Value> = subscriptions
                    .iter()
                    .map(|(name, route)| webhook_summary(name, route, &base_url))
                    .collect();
                Response::json(
                    200,
                    &json!({
                        "enabled": webhook_enabled(home),
                        "base_url": base_url,
                        "subscriptions": rows,
                    }),
                )
            }
            "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                if !webhook_enabled(home) {
                    return detail(
                        400,
                        "Webhook platform is not enabled. Enable it from the Webhooks page first.",
                    );
                }
                let name = body
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
                    .replace(' ', "-");
                let valid = !name.is_empty()
                    && name.chars().enumerate().all(|(idx, c)| {
                        c.is_ascii_lowercase()
                            || c.is_ascii_digit()
                            || c == '-'
                            || c == '_'
                            || (idx > 0 && false)
                    })
                    && name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_alphanumeric());
                if !valid {
                    return detail(
                        400,
                        "Invalid name. Use lowercase alphanumeric with hyphens/underscores.",
                    );
                }
                let deliver = body
                    .get("deliver")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .unwrap_or("log");
                let deliver_only = body
                    .get("deliver_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if deliver_only && deliver == "log" {
                    return detail(
                        400,
                        "Direct delivery requires a real target (telegram, discord, …), not 'log'.",
                    );
                }
                let secret = body
                    .get("secret")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| random_hex(24));
                let strings = |key: &str| -> Vec<String> {
                    body.get(key)
                        .and_then(Value::as_array)
                        .map(|items| {
                            items
                                .iter()
                                .filter_map(Value::as_str)
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty())
                                .collect()
                        })
                        .unwrap_or_default()
                };
                let mut route = Map::new();
                route.insert(
                    "description".to_owned(),
                    json!(body
                        .get("description")
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("Dashboard-created subscription: {name}"))),
                );
                route.insert("events".to_owned(), json!(strings("events")));
                route.insert("secret".to_owned(), json!(secret));
                route.insert(
                    "prompt".to_owned(),
                    json!(body.get("prompt").and_then(Value::as_str).unwrap_or("")),
                );
                route.insert("skills".to_owned(), json!(strings("skills")));
                route.insert("deliver".to_owned(), json!(deliver));
                route.insert("created_at".to_owned(), json!(format!("{}", now_secs())));
                if let Some(script) = body
                    .get("script")
                    .and_then(Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                {
                    route.insert("script".to_owned(), json!(script.trim()));
                }
                if deliver_only {
                    route.insert("deliver_only".to_owned(), json!(true));
                }
                if let Some(chat_id) = body
                    .get("deliver_chat_id")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty())
                {
                    route.insert("deliver_extra".to_owned(), json!({"chat_id": chat_id}));
                }
                if let Some(signature) = body.get("signature").and_then(Value::as_str) {
                    route.insert("signature".to_owned(), json!(signature));
                } else {
                    route.insert("signature".to_owned(), json!("generic"));
                }
                let mut subscriptions = webhook_subscriptions(home);
                subscriptions.insert(name.clone(), Value::Object(route));
                if let Err(error) =
                    write_json_file(&webhooks_path(home), &Value::Object(subscriptions.clone()))
                {
                    return detail(500, error);
                }
                let mut summary = webhook_summary(
                    &name,
                    subscriptions.get(&name).expect("inserted"),
                    &base_url,
                );
                summary["secret"] = json!(secret);
                Response::json(200, &summary)
            }
            _ => detail(405, "Method Not Allowed"),
        },
        "/enable" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let enabled = body.get("enabled").and_then(Value::as_bool).unwrap_or(true);
            if let Err(error) = config_set(home, "platforms.webhook.enabled", json!(enabled)) {
                return detail(500, error);
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "platform": "webhook",
                    "enabled": enabled,
                    "needs_restart": false,
                    "restart_started": false,
                }),
            )
        }
        _ => {
            let tail = rest.trim_start_matches('/');
            let (name, action) = match tail.split_once('/') {
                Some((name, "enabled")) => (name, Some("enabled")),
                Some((name, _)) => (name, None),
                None => (tail, None),
            };
            if action == Some("enabled") {
                if let Err(response) = require_method(request, &["PUT", "POST", "PATCH"]) {
                    return response;
                }
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
                    return detail(400, "enabled is required");
                };
                let mut subscriptions = webhook_subscriptions(home);
                let Some(key) = find_webhook_key(&subscriptions, name) else {
                    return detail(404, format!("Webhook subscription not found: {name}"));
                };
                if let Some(route) = subscriptions.get_mut(&key).and_then(Value::as_object_mut) {
                    route.insert("enabled".to_owned(), json!(enabled));
                }
                if let Err(error) =
                    write_json_file(&webhooks_path(home), &Value::Object(subscriptions.clone()))
                {
                    return detail(500, error);
                }
                return Response::json(200, &json!({"ok": true, "name": key, "enabled": enabled}));
            }
            match request.method.as_str() {
                "DELETE" => {
                    let mut subscriptions = webhook_subscriptions(home);
                    let Some(key) = find_webhook_key(&subscriptions, name) else {
                        return detail(404, format!("Webhook subscription not found: {name}"));
                    };
                    subscriptions.remove(&key);
                    if let Err(error) =
                        write_json_file(&webhooks_path(home), &Value::Object(subscriptions.clone()))
                    {
                        return detail(500, error);
                    }
                    Response::json(200, &json!({"ok": true}))
                }
                "PUT" => {
                    let body = match json_body(request) {
                        Ok(body) => body,
                        Err(response) => return response,
                    };
                    let mut subscriptions = webhook_subscriptions(home);
                    let Some(key) = find_webhook_key(&subscriptions, name) else {
                        return detail(404, format!("Webhook subscription not found: {name}"));
                    };
                    let Some(route) = subscriptions.get_mut(&key).and_then(Value::as_object_mut)
                    else {
                        return detail(500, "Invalid subscription record");
                    };
                    for field in ["description", "prompt", "script", "deliver", "signature"] {
                        if let Some(value) = body.get(field).and_then(Value::as_str) {
                            route.insert(field.to_owned(), json!(value));
                        }
                    }
                    for field in ["events", "skills"] {
                        if let Some(value) = body.get(field).and_then(Value::as_array) {
                            route.insert(field.to_owned(), Value::Array(value.clone()));
                        }
                    }
                    if let Some(value) = body.get("enabled").and_then(Value::as_bool) {
                        route.insert("enabled".to_owned(), json!(value));
                    }
                    if let Err(error) =
                        write_json_file(&webhooks_path(home), &Value::Object(subscriptions.clone()))
                    {
                        return detail(500, error);
                    }
                    Response::json(
                        200,
                        &webhook_summary(&key, subscriptions.get(&key).expect("exists"), &base_url),
                    )
                }
                _ => detail(405, "Method Not Allowed"),
            }
        }
    }
}

// ── credential pool ────────────────────────────────────────────────────

fn pool_providers(home: &ProfileHome) -> Vec<Value> {
    let Ok(rows) = read_credential_pool(home, None) else {
        return Vec::new();
    };
    let mut providers = Vec::new();
    for provider in rows.keys() {
        let Ok(pool) = load_pool(home, provider) else {
            continue;
        };
        let entries: Vec<Value> = pool
            .entries()
            .iter()
            .enumerate()
            .map(|(idx, entry)| {
                json!({
                    "index": idx + 1,
                    "id": entry.id,
                    "label": entry.label,
                    "auth_type": entry.auth_type,
                    "source": entry.source,
                    "priority": entry.priority,
                    "last_status": entry.last_status,
                    "request_count": entry.request_count,
                    "token_preview": if entry.access_token.is_empty() { String::new() } else { redact_key(&entry.access_token) },
                    "has_refresh": entry.refresh_token.as_deref().is_some_and(|v| !v.is_empty()),
                })
            })
            .collect();
        if !entries.is_empty() {
            providers.push(json!({"provider": provider, "entries": entries}));
        }
    }
    providers
}

fn credential_pool_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    match rest {
        "" => match request.method.as_str() {
            "GET" | "HEAD" => Response::json(200, &json!({"providers": pool_providers(home)})),
            "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let provider = body
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase();
                let api_key = body
                    .get("api_key")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if provider.is_empty() || api_key.is_empty() {
                    return detail(400, "provider and api_key are required");
                }
                let mut pool = match load_pool(home, &provider) {
                    Ok(pool) => pool,
                    Err(error) => return detail(400, error.to_string()),
                };
                let label = body
                    .get("label")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("key #{}", pool.entries().len() + 1));
                let entry = PooledCredential {
                    provider: provider.clone(),
                    id: random_hex(3),
                    label,
                    auth_type: AUTH_TYPE_API_KEY.to_owned(),
                    source: SOURCE_MANUAL.to_owned(),
                    access_token: api_key,
                    ..Default::default()
                };
                if let Err(error) = pool.add_entry(entry) {
                    return detail(400, error.to_string());
                }
                Response::json(
                    200,
                    &json!({"ok": true, "provider": provider, "count": pool.entries().len()}),
                )
            }
            _ => detail(405, "Method Not Allowed"),
        },
        _ => {
            if let Err(response) = require_method(request, &["DELETE"]) {
                return response;
            }
            let tail = rest.trim_start_matches('/');
            let Some((provider, index)) = tail.rsplit_once('/') else {
                return detail(404, "not found");
            };
            let provider = provider.trim().to_ascii_lowercase();
            let Ok(index) = index.parse::<usize>() else {
                return detail(400, "index must be an integer");
            };
            let mut pool: CredentialPool = match load_pool(home, &provider) {
                Ok(pool) => pool,
                Err(error) => return detail(400, error.to_string()),
            };
            let Some(removed) = pool.remove_index(index) else {
                return detail(404, "No pool entry at that index");
            };
            let mut cleaned = Vec::new();
            if removed.source.starts_with("env:") {
                let var = removed.source.trim_start_matches("env:");
                let present = crate::web_common::read_env_file(&home.env_path())
                    .iter()
                    .any(|(key, _)| key == var);
                if present {
                    if crate::web_common::set_env_values(&home.env_path(), &[], &[var.to_owned()])
                        .is_ok()
                    {
                        cleaned.push(format!("removed {var} from .env"));
                    }
                }
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "provider": provider,
                    "count": pool.entries().len(),
                    "cleaned": cleaned,
                    "hints": Vec::<String>::new(),
                }),
            )
        }
    }
}

// ── shared metrics consent ──────────────���──────────────────────────────

fn consent_state(cfg: &Value) -> Value {
    let section = cfg
        .get("telemetry")
        .and_then(|telemetry| telemetry.get("shared_metrics"))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let enabled = section
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let answered = section.contains_key("enabled") || section.contains_key("send");
    let offer_version = section.get("offer_version").and_then(Value::as_i64);
    let reask = answered && !enabled && offer_version != Some(2);
    json!({
        "enabled": enabled,
        "send": enabled && section.get("send").and_then(Value::as_bool).unwrap_or(false),
        "decided": answered && !reask,
        "reask": reask,
        "managed": false,
    })
}

fn consent_route(request: &Request, home: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => Response::json(200, &consent_state(&config_file(home))),
        "PUT" | "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let enabled = body
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let send = enabled && body.get("send").and_then(Value::as_bool).unwrap_or(false);
            let mut cfg = config_file(home);
            if !cfg.is_object() {
                cfg = json!({});
            }
            let root = cfg.as_object_mut().expect("object");
            let telemetry = root.entry("telemetry").or_insert_with(|| json!({}));
            if !telemetry.is_object() {
                *telemetry = json!({});
            }
            telemetry.as_object_mut().expect("object").insert(
                "shared_metrics".to_owned(),
                json!({"enabled": enabled, "send": send, "offer_version": 2}),
            );
            if let Err(error) = crate::web_common::write_config_file(home, &cfg) {
                return detail(500, error);
            }
            Response::json(200, &consent_state(&cfg))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}
