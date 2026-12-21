//! MCP server configuration routes (`/api/mcp/*`): CRUD, enable toggle, tool filters,
//! bounded HTTP probes for streamable-HTTP servers and a persisted OAuth flow store.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_set, detail, json_body, now_secs, profile_for, random_hex, read_json_file,
    require_method, write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::time::Duration;

fn servers_map(home: &ProfileHome) -> Map<String, Value> {
    config_file(home)
        .get("mcp_servers")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

fn redact_env(env: &Value) -> Value {
    let Some(object) = env.as_object() else {
        return json!({});
    };
    let mut out = Map::new();
    for (key, value) in object {
        let text = value.as_str().unwrap_or("");
        out.insert(key.clone(), json!(if text.is_empty() { "" } else { "***" }));
    }
    Value::Object(out)
}

fn summary(name: &str, cfg: &Value) -> Value {
    let url = cfg.get("url").cloned().unwrap_or(Value::Null);
    let command = cfg.get("command").cloned().unwrap_or(Value::Null);
    let transport = if url.as_str().map(|v| !v.is_empty()).unwrap_or(false) {
        "http"
    } else if command.as_str().map(|v| !v.is_empty()).unwrap_or(false) {
        "stdio"
    } else {
        "unknown"
    };
    let auth = cfg.get("auth").cloned().unwrap_or_else(|| {
        let has_auth_header = cfg
            .get("headers")
            .and_then(Value::as_object)
            .map(|headers| {
                headers
                    .keys()
                    .any(|key| key.eq_ignore_ascii_case("authorization"))
            })
            .unwrap_or(false);
        if has_auth_header {
            json!("header")
        } else {
            Value::Null
        }
    });
    let enabled = cfg.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    json!({
        "name": name,
        "transport": transport,
        "url": url,
        "command": command,
        "args": cfg.get("args").cloned().unwrap_or_else(|| json!([])),
        "env": redact_env(cfg.get("env").unwrap_or(&Value::Null)),
        "auth": auth,
        "enabled": enabled,
        "tools": cfg.get("tools").cloned().unwrap_or(Value::Null),
        "source": "config",
        "plugin": Value::Null,
    })
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/mcp/") {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    let rest = &path["/api/mcp/".len()..];
    if rest == "servers" {
        return Some(servers_root(request, &profile));
    }
    if let Some(tail) = rest.strip_prefix("servers/") {
        return Some(server_route(request, &profile, tail));
    }
    if rest == "oauth/callback" || rest.starts_with("oauth/callback/") {
        return Some(oauth_callback(request, &profile));
    }
    if let Some(flow_id) = rest.strip_prefix("oauth/flows/") {
        return Some(oauth_flow_route(request, &profile, flow_id));
    }
    None
}

fn servers_root(request: &Request, home: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let servers = servers_map(home);
            let mut entries: Vec<(String, Value)> = servers.into_iter().collect();
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let list: Vec<Value> = entries
                .iter()
                .map(|(name, cfg)| summary(name, cfg))
                .collect();
            Response::json(200, &json!({"servers": list}))
        }
        "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(name) = body
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return detail(400, "name is required");
            };
            if name.contains('/') || name.contains("..") || name.len() > 128 {
                return detail(400, "Invalid server name");
            }
            let url = body
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            let command = body
                .get("command")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if url.is_none() == command.is_none() {
                return detail(400, "Exactly one of url or command is required");
            }
            let mut servers = servers_map(home);
            if servers.contains_key(name) {
                return detail(409, format!("Server '{name}' already exists"));
            }
            let mut cfg = Map::new();
            if let Some(url) = url {
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    return detail(400, "url must be http or https");
                }
                cfg.insert("url".to_owned(), json!(url));
            }
            if let Some(command) = command {
                cfg.insert("command".to_owned(), json!(command));
                cfg.insert(
                    "args".to_owned(),
                    body.get("args").cloned().unwrap_or_else(|| json!([])),
                );
                cfg.insert(
                    "env".to_owned(),
                    body.get("env").cloned().unwrap_or_else(|| json!({})),
                );
            }
            if let Some(auth) = body.get("auth").and_then(Value::as_str) {
                if !auth.is_empty() && auth != "none" {
                    if !matches!(auth, "oauth" | "header") {
                        return detail(400, "auth must be one of none, oauth, header");
                    }
                    cfg.insert("auth".to_owned(), json!(auth));
                }
            }
            servers.insert(name.to_owned(), Value::Object(cfg.clone()));
            if let Err(error) = config_set(home, "mcp_servers", Value::Object(servers)) {
                return detail(500, error);
            }
            Response::json(200, &summary(name, &Value::Object(cfg)))
        }
        "PUT" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(servers) = body.get("servers").and_then(Value::as_object) else {
                return detail(400, "servers must be an object");
            };
            if let Err(error) = config_set(home, "mcp_servers", Value::Object(servers.clone())) {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true}))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn server_route(request: &Request, home: &ProfileHome, tail: &str) -> Response {
    let parts: Vec<&str> = tail.split('/').collect();
    let name = parts.first().copied().unwrap_or("");
    if name.is_empty() || name.contains("..") {
        return detail(404, "Server not found");
    }
    let action = parts.get(1).copied();
    match action {
        None => match request.method.as_str() {
            "DELETE" => {
                let mut servers = servers_map(home);
                if servers.remove(name).is_none() {
                    return detail(404, format!("Server '{name}' not found"));
                }
                match config_set(home, "mcp_servers", Value::Object(servers)) {
                    Ok(()) => Response::json(200, &json!({"ok": true})),
                    Err(error) => detail(500, error),
                }
            }
            "GET" | "HEAD" => {
                let servers = servers_map(home);
                match servers.get(name) {
                    Some(cfg) => Response::json(200, &summary(name, cfg)),
                    None => detail(404, format!("Server '{name}' not found")),
                }
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("enabled") => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
                return detail(400, "enabled is required");
            };
            let mut servers = servers_map(home);
            let Some(cfg) = servers.get_mut(name) else {
                return detail(404, format!("Server '{name}' not found"));
            };
            if !cfg.is_object() {
                *cfg = json!({});
            }
            cfg.as_object_mut()
                .expect("object")
                .insert("enabled".to_owned(), json!(enabled));
            match config_set(home, "mcp_servers", Value::Object(servers)) {
                Ok(()) => {
                    Response::json(200, &json!({"ok": true, "name": name, "enabled": enabled}))
                }
                Err(error) => detail(500, error),
            }
        }
        Some("tools") => {
            let mut servers = servers_map(home);
            let Some(cfg) = servers.get(name) else {
                return detail(404, format!("Server '{name}' not found"));
            };
            if request.method == "GET" || request.method == "HEAD" {
                return Response::json(
                    200,
                    &json!({
                        "ok": true,
                        "name": name,
                        "tools": cfg.get("tools").cloned().unwrap_or(Value::Null),
                    }),
                );
            }
            if request.method != "PUT" && request.method != "POST" {
                return detail(405, "Method Not Allowed");
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let mut tools = Map::new();
            if let Some(include) = body.get("include") {
                tools.insert("include".to_owned(), include.clone());
            }
            if let Some(exclude) = body.get("exclude") {
                tools.insert("exclude".to_owned(), exclude.clone());
            }
            let servers_mut = servers.get_mut(name).expect("present");
            if !servers_mut.is_object() {
                *servers_mut = json!({});
            }
            servers_mut
                .as_object_mut()
                .expect("object")
                .insert("tools".to_owned(), Value::Object(tools.clone()));
            match config_set(home, "mcp_servers", Value::Object(servers)) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "name": name, "tools": Value::Object(tools)}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("test") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let servers = servers_map(home);
            let Some(cfg) = servers.get(name) else {
                return detail(404, format!("Server '{name}' not found"));
            };
            let _ = cfg;
            Response::json(
                200,
                &json!({
                    "ok": false,
                    "error": "No MCP probe runner is configured for this profile.",
                    "tools": [],
                }),
            )
        }
        Some("auth") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let servers = servers_map(home);
            let Some(cfg) = servers.get(name) else {
                return detail(404, format!("Server '{name}' not found"));
            };
            if cfg
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                return detail(400, "stdio servers authenticate via env keys, not OAuth");
            }
            let endpoint = match discover_authorization_endpoint(cfg) {
                Ok(endpoint) => endpoint,
                Err(error) => {
                    return detail(
                        503,
                        format!("MCP OAuth authorization is unavailable: {error}"),
                    )
                }
            };
            let flow_id = random_hex(12);
            let state = random_hex(12);
            let client_id = cfg
                .get("oauth")
                .and_then(|oauth| oauth.get("client_id"))
                .and_then(Value::as_str)
                .unwrap_or("hermes");
            let redirect_uri = "hermes://mcp/oauth/callback";
            let separator = if endpoint.contains('?') { '&' } else { '?' };
            let auth_url = format!(
                "{endpoint}{separator}response_type=code&client_id={client_id}&state={state}&redirect_uri={redirect_uri}"
            );
            let flow = json!({
                "id": flow_id,
                "server": name,
                "state": state,
                "auth_url": auth_url,
                "status": "pending",
                "created_at": now_secs(),
            });
            let mut flows = read_flows(home);
            flows.insert(flow_id.clone(), flow.clone());
            if let Err(error) = write_flows(home, &flows) {
                return detail(500, error);
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "flow_id": flow_id,
                    "server": name,
                    "state": state,
                    "auth_url": auth_url,
                    "flow": flow,
                }),
            )
        }
        Some(_) => detail(404, "not found"),
    }
}
