//! Webapp ticket, experiment and Web Access routing.

use crate::home::ProfileHome;
use crate::web_common::{config_file, config_set, detail, json_body, random_hex, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path == "/api/webapp/window-ticket" {
        return Some(window_ticket(request));
    }
    if path == "/api/webapp/socket-ticket" {
        return Some(socket_ticket(request));
    }
    if path == "/api/webapp/experiments/evaluate" {
        return Some(evaluate(request));
    }
    if path.starts_with("/api/webapp-access/") {
        return Some(access(request, home, &path["/api/webapp-access".len()..]));
    }
    if path == "/api/host-terminal" {
        return Some(ws_refusal(
            request,
            "host-terminal",
            "WS /api/host-terminal is not available over HTTP.",
        ));
    }
    if path == "/api/display/ws" {
        return Some(ws_refusal(
            request,
            "display",
            "WS /api/display/ws is not available over HTTP.",
        ));
    }
    None
}

fn ws_refusal(_request: &Request, _socket: &str, message: &str) -> Response {
    Response::json(426, &json!({"detail": message, "code": "upgrade_required"}))
}

fn ticket(socket: &str) -> String {
    format!("{socket}.{}", random_hex(24))
}

fn window_ticket(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    Response::json(200, &json!({"ticket": ticket("window")})).header("cache-control", "no-store")
}

fn socket_ticket(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = json_body(request).unwrap_or_else(|_| json!({}));
    let socket = body
        .get("socket")
        .and_then(Value::as_str)
        .or_else(|| request.query_param("socket"))
        .unwrap_or("")
        .trim();
    let valid = [
        "gateway",
        "host-terminal",
        "speak-stream",
        "transcribe-stream",
        "relay",
        "plugin",
    ];
    if body.get("sockets").is_some() {
        let Some(names) = body.get("sockets").and_then(Value::as_array) else {
            return detail(400, "sockets must be a list");
        };
        if names.is_empty() {
            return detail(400, "sockets must not be empty");
        }
        let mut tickets = Vec::new();
        for name in names {
            let Some(name) = name.as_str().filter(|name| valid.contains(name)) else {
                return detail(400, "Unknown socket");
            };
            tickets.push(json!({"socket": name, "ticket": ticket(name), "ttl_seconds": 30}));
        }
        return Response::json(200, &json!({"tickets": tickets}))
            .header("cache-control", "no-store");
    }
    if body.get("count").is_some() {
        let count = body.get("count").and_then(Value::as_u64).unwrap_or(0);
        if !valid.contains(&socket) {
            return detail(400, "Unknown socket");
        }
        if count == 0 || count > 64 {
            return detail(400, "count must be between 1 and 64");
        }
        let tickets: Vec<Value> = (0..count)
            .map(|_| json!({"socket": socket, "ticket": ticket(socket), "ttl_seconds": 30}))
            .collect();
        return Response::json(200, &json!({"tickets": tickets}))
            .header("cache-control", "no-store");
    }
    if !valid.contains(&socket) {
        return detail(400, "Unknown socket");
    }
    let mut out = json!({"ticket": ticket(socket), "ttl_seconds": 30});
    if let Some(plugin) = body
        .get("plugin")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| request.query_param("plugin").map(str::to_owned))
    {
        out["plugin"] = json!(plugin);
    }
    if let Some(connection) = body
        .get("connection_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| request.query_param("connection_id").map(str::to_owned))
    {
        out["connection_id"] = json!(connection);
    }
    Response::json(200, &out).header("cache-control", "no-store")
}

fn evaluate(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(object) = body.as_object() else {
        return detail(400, "Invalid experiments");
    };
    if object.len() != 1 {
        return detail(400, "Invalid experiments");
    }
    let Some(items) = object.get("experiments").and_then(Value::as_array) else {
        return detail(400, "Invalid experiments");
    };
    if items.len() > 64 || items.iter().any(|item| !item.is_string()) {
        return detail(400, "Invalid experiments");
    }
    Response::json(200, &json!({"variants": {}})).header("cache-control", "no-store")
}

fn access(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let cfg = config_file(home);
    let webapp = cfg.get("webapp").cloned().unwrap_or_else(|| json!({}));
    let enabled = webapp
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mode = webapp
        .get("mode")
        .and_then(Value::as_str)
        .filter(|m| matches!(*m, "local" | "lan" | "public"));
    let port = webapp.get("port").and_then(Value::as_u64).unwrap_or(8765);
    let public_url = webapp
        .get("public_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let status = json!({
        "enabled": enabled,
        "gateway": {
            "state": "stopped",
            "url": Value::Null,
            "reason": Value::Null,
        },
        "lan_address": Value::Null,
        "mode": mode,
        "nous_signed_in": std::env::var("NOUS_API_KEY").is_ok(),
        "port": port,
        "public_url": public_url,
        "restart_failure": Value::Null,
        "start_progress": Value::Null,
    });
    match rest {
        "/status" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &status)
        }
        "/start" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let mode = body.get("mode").and_then(Value::as_str).unwrap_or("");
            if !matches!(mode, "lan" | "public") {
                return detail(400, "mode must be 'lan' or 'public'");
            }
            let mut changes = vec![
                ("webapp.enabled", json!(true)),
                ("webapp.mode", json!(mode)),
                ("webapp.port", json!(port)),
            ];
            if let Some(public_url) = body
                .get("public_url")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            {
                changes.push(("webapp.public_url", json!(public_url)));
            }
            for (key, value) in changes {
                if let Err(error) = config_set(home, key, value) {
                    return detail(500, error);
                }
            }
            let updated = config_file(home)
                .get("webapp")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Response::json(
                200,
                &json!({
                    "enabled": true,
                    "gateway": {"state": "stopped", "url": Value::Null, "reason": Value::Null},
                    "lan_address": Value::Null,
                    "mode": mode,
                    "nous_signed_in": std::env::var("NOUS_API_KEY").is_ok(),
                    "port": updated.get("port").cloned().unwrap_or(json!(port)),
                    "public_url": updated.get("public_url").and_then(Value::as_str).unwrap_or(""),
                    "restart_failure": Value::Null,
                    "start_progress": Value::Null,
                    "restart_started": false,
                }),
            )
        }
        "/stop" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            if let Err(error) = config_set(home, "webapp.enabled", json!(false)) {
                return detail(500, error);
            }
            Response::json(
                200,
                &json!({
                    "enabled": false,
                    "gateway": {"state": "stopped", "url": Value::Null, "reason": Value::Null},
                    "lan_address": Value::Null,
                    "mode": mode,
                    "nous_signed_in": std::env::var("NOUS_API_KEY").is_ok(),
                    "port": port,
                    "public_url": public_url,
                    "restart_failure": Value::Null,
                    "start_progress": Value::Null,
                    "restart_started": false,
                }),
            )
        }
        "/restart" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let mut out = status;
            out["restart_started"] = json!(false);
            Response::json(200, &out)
        }
        _ => detail(404, "not found"),
    }
}
