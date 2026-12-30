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

const PROBE_TIMEOUT: Duration = Duration::from_secs(4);
const FLOWS_FILE: &str = "mcp_oauth_flows.json";

fn flows_path(home: &ProfileHome) -> std::path::PathBuf {
    home.home.join(FLOWS_FILE)
}

fn read_flows(home: &ProfileHome) -> Map<String, Value> {
    read_json_file(&flows_path(home))
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_flows(home: &ProfileHome, flows: &Map<String, Value>) -> Result<(), String> {
    write_json_file(&flows_path(home), &Value::Object(flows.clone()))
}

fn header_pairs(cfg: &Value) -> Vec<(String, String)> {
    cfg.get("headers")
        .and_then(Value::as_object)
        .map(|headers| {
            headers
                .iter()
                .filter_map(|(key, value)| {
                    let text = value.as_str()?;
                    if key.trim().is_empty() || text.is_empty() {
                        None
                    } else {
                        Some((key.clone(), text.to_owned()))
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_rpc_body(response: &crate::web_http::HttpResult) -> Result<Value, String> {
    if let Ok(value) = response.json() {
        return Ok(value);
    }
    let text = response.text();
    let mut parsed = None;
    for line in text.lines() {
        let line = line.trim();
        let payload = line.strip_prefix("data:").map(str::trim).unwrap_or(line);
        if payload.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(payload) {
                parsed = Some(value);
            }
        }
    }
    parsed.ok_or_else(|| "server did not return a JSON-RPC response".to_owned())
}

fn rpc_call(
    url: &str,
    headers: &[(String, String)],
    payload: &Value,
) -> Result<(crate::web_http::HttpResult, Value), String> {
    let borrowed: Vec<(&str, &str)> = headers
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    let response = crate::web_http::request_json(
        "POST",
        url,
        &borrowed,
        Some(payload),
        PROBE_TIMEOUT,
        2 * 1024 * 1024,
    )?;
    if !response.is_success() {
        return Err(format!("MCP server returned HTTP {}", response.status));
    }
    let body = parse_rpc_body(&response)?;
    if let Some(error) = body.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("JSON-RPC error");
        return Err(message.to_owned());
    }
    Ok((response, body))
}

fn probe_http_server(cfg: &Value) -> Result<Vec<Value>, String> {
    let url = cfg
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Server has no HTTP URL".to_owned())?;
    let mut headers = vec![(
        "Accept".to_owned(),
        "application/json, text/event-stream".to_owned(),
    )];
    headers.extend(header_pairs(cfg));
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "hermes-web", "version": "1.0"}
        }
    });
    let (response, body) = rpc_call(url, &headers, &init)?;
    if let Some(session) = response.header("mcp-session-id") {
        headers.push(("mcp-session-id".to_owned(), session.to_owned()));
    }
    headers.push(("MCP-Protocol-Version".to_owned(), "2025-03-26".to_owned()));
    let initialized = body
        .get("result")
        .cloned()
        .ok_or_else(|| "MCP initialize returned no result".to_owned())?;
    let _ = initialized;
    let list = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list",
        "params": {}
    });
    let (_, list_body) = rpc_call(url, &headers, &list)?;
    let tools = list_body
        .get("result")
        .and_then(|result| result.get("tools"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let name = row.get("name").and_then(Value::as_str)?.to_owned();
                    Some(json!({
                        "name": name,
                        "description": row.get("description").cloned().unwrap_or(Value::Null),
                        "inputSchema": row.get("inputSchema").cloned().unwrap_or(Value::Null),
                    }))
                })
                .collect::<Vec<Value>>()
        })
        .unwrap_or_default();
    Ok(tools)
}

fn discover_authorization_endpoint(cfg: &Value) -> Result<String, String> {
    if let Some(url) = cfg
        .get("oauth")
        .and_then(|oauth| oauth.get("authorization_url"))
        .or_else(|| cfg.get("authorization_url"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(url.to_owned());
    }
    let server_url = cfg
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Server has no HTTP URL".to_owned())?;
    let base = server_url.trim_end_matches('/');
    let well_known = format!("{base}/.well-known/oauth-authorization-server");
    let response = crate::web_http::request_json(
        "GET",
        &well_known,
        &[("Accept", "application/json")],
        None,
        PROBE_TIMEOUT,
        512 * 1024,
    )?;
    if !response.is_success() {
        return Err(format!(
            "OAuth metadata discovery returned HTTP {}",
            response.status
        ));
    }
    let body = response
        .json()
        .map_err(|error| format!("OAuth metadata was not JSON: {error}"))?;
    body.get("authorization_endpoint")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "OAuth metadata did not advertise an authorization endpoint".to_owned())
}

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
            crate::mcp_runtime::invalidate_cache(Some(home));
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
            crate::mcp_runtime::invalidate_cache(Some(home));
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
                    Ok(()) => {
                        crate::mcp_runtime::invalidate_cache(Some(home));
                        Response::json(200, &json!({"ok": true}))
                    }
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
                    crate::mcp_runtime::invalidate_cache(Some(home));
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
                Ok(()) => {
                    crate::mcp_runtime::invalidate_cache(Some(home));
                    Response::json(
                        200,
                        &json!({"ok": true, "name": name, "tools": Value::Object(tools)}),
                    )
                }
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
            let has_url = cfg
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .is_some_and(|value| !value.is_empty());
            let result: Result<Vec<Value>, String> = if has_url {
                probe_http_server(cfg)
            } else {
                crate::mcp_runtime::probe_tools(home, name, cfg, PROBE_TIMEOUT).map(|tools| {
                    tools
                        .into_iter()
                        .map(|tool| {
                            json!({
                                "name": tool.name,
                                "description": tool.description,
                                "inputSchema": tool.parameters,
                            })
                        })
                        .collect()
                })
            };
            match result {
                Ok(tools) => {
                    Response::json(200, &json!({"ok": true, "name": name, "tools": tools}))
                }
                Err(error) => Response::json(
                    200,
                    &json!({"ok": false, "name": name, "error": error, "tools": []}),
                ),
            }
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

fn oauth_flow_route(request: &Request, home: &ProfileHome, flow_id: &str) -> Response {
    let flow_id = flow_id.trim().trim_end_matches('/');
    if flow_id.is_empty() || flow_id.contains('/') || flow_id.contains("..") {
        return detail(404, "OAuth flow not found");
    }
    match request.method.as_str() {
        "GET" | "HEAD" => match read_flows(home).get(flow_id) {
            Some(flow) => Response::json(200, flow),
            None => detail(404, format!("OAuth flow '{flow_id}' not found")),
        },
        "DELETE" => {
            let mut flows = read_flows(home);
            if flows.remove(flow_id).is_none() {
                return detail(404, format!("OAuth flow '{flow_id}' not found"));
            }
            match write_flows(home, &flows) {
                Ok(()) => Response::json(200, &json!({"ok": true, "id": flow_id})),
                Err(error) => detail(500, error),
            }
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn oauth_callback(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET", "POST"]) {
        return response;
    }
    let state = request
        .query_param("state")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            json_body(request).ok().and_then(|body| {
                body.get("state")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
            })
        });
    let Some(state) = state else {
        return detail(400, "Invalid OAuth callback state");
    };
    let mut flows = read_flows(home);
    let flow_id = flows.iter().find_map(|(id, flow)| {
        (flow.get("state").and_then(Value::as_str) == Some(state.as_str())).then(|| id.clone())
    });
    let Some(flow_id) = flow_id else {
        return detail(400, "Invalid OAuth callback state");
    };
    let Some(flow) = flows.remove(&flow_id) else {
        return detail(400, "Invalid OAuth callback state");
    };
    if let Err(error) = write_flows(home, &flows) {
        return detail(500, error);
    }
    let server = flow
        .get("server")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let code_present = request
        .query_param("code")
        .is_some_and(|code| !code.trim().is_empty());
    Response::json(
        200,
        &json!({
            "ok": true,
            "flow_id": flow_id,
            "server": server,
            "code_received": code_present,
        }),
    )
}
