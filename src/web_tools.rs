//! Toolset configuration, terminal backend selection and computer-use status routes.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_get, config_set, detail, json_body, profile_for, require_method,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};

fn terminal_backends() -> Vec<(&'static str, &'static str, &'static str)> {
    vec![
        ("local", "Local", "Run commands directly on this machine."),
        (
            "docker",
            "Docker",
            "Run commands inside a Docker container.",
        ),
        ("ssh", "SSH", "Run commands on a remote host over SSH."),
        (
            "singularity",
            "Singularity",
            "Run commands inside a Singularity container.",
        ),
        ("modal", "Modal", "Run commands on a Modal sandbox."),
        ("daytona", "Daytona", "Run commands on a Daytona sandbox."),
    ]
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/tools/") {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    let rest = &path["/api/tools/".len()..];
    if let Some(tail) = rest.strip_prefix("toolsets/") {
        return Some(toolsets(request, &profile, tail));
    }
    match rest {
        "terminal/backends" => Some(terminal_backends_get(request, &profile)),
        "terminal/backend" => Some(terminal_backend_put(request, &profile)),
        "computer-use/status" => Some(computer_use_status(request)),
        "computer-use/permissions/grant" => Some(computer_use_grant(request)),
        _ => None,
    }
}

fn toolsets(request: &Request, home: &ProfileHome, tail: &str) -> Response {
    let parts: Vec<&str> = tail.split('/').collect();
    let name = parts.first().copied().unwrap_or("");
    if name.is_empty() || name.contains("..") {
        return detail(404, "Toolset not found");
    }
    let base = format!("toolsets.{name}");
    match parts.get(1).copied() {
        None => match request.method.as_str() {
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
                    return detail(400, "enabled is required");
                };
                match config_set(home, &format!("{base}.enabled"), json!(enabled)) {
                    Ok(()) => {
                        Response::json(200, &json!({"ok": true, "name": name, "enabled": enabled}))
                    }
                    Err(error) => detail(500, error),
                }
            }
            "GET" | "HEAD" => {
                let cfg = config_file(home);
                let value = cfg
                    .get("toolsets")
                    .and_then(|toolsets| toolsets.get(name))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                Response::json(200, &value)
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("config") => {
            if let Err(response) = require_method(request, &["GET", "PUT"]) {
                return response;
            }
            let cfg = config_file(home);
            let current = cfg
                .get("toolsets")
                .and_then(|toolsets| toolsets.get(name))
                .and_then(|value| value.get("config"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if request.method == "GET" {
                return Response::json(200, &json!({"name": name, "config": current}));
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let config = body.get("config").cloned().unwrap_or(body);
            match config_set(home, &format!("{base}.config"), config) {
                Ok(()) => Response::json(200, &json!({"ok": true, "name": name})),
                Err(error) => detail(500, error),
            }
        }
        Some("models") => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let body = config_get(&config_file(home), &format!("{base}.model"))
                .cloned()
                .unwrap_or(Value::Null);
            Response::json(200, &json!({"name": name, "models": [], "current": body}))
        }
        Some("model") => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(model) = body.get("model").and_then(Value::as_str) else {
                return detail(400, "model is required");
            };
            match config_set(home, &format!("{base}.model"), json!(model)) {
                Ok(()) => Response::json(200, &json!({"ok": true, "name": name, "model": model})),
                Err(error) => detail(500, error),
            }
        }
        Some("provider") => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(provider) = body.get("provider").and_then(Value::as_str) else {
                return detail(400, "provider is required");
            };
            match config_set(home, &format!("{base}.provider"), json!(provider)) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "name": name, "provider": provider}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("env") => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(env) = body.get("env").and_then(Value::as_object) else {
                return detail(400, "env must be an object");
            };
            for (key, value) in env {
                if let Some(text) = value.as_str() {
                    if let Err(error) = crate::web_common::set_env_values(
                        &home.env_path(),
                        &[(key.clone(), text.to_owned())],
                        &[],
                    ) {
                        return detail(500, error);
                    }
                }
            }
            Response::json(200, &json!({"ok": true, "name": name}))
        }
        Some("post-setup") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            Response::json(200, &json!({"ok": true, "name": name}))
        }
        Some(_) => detail(404, "not found"),
    }
}

fn terminal_backends_get(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let active = config_file(home)
        .get("terminal")
        .and_then(|terminal| terminal.get("backend"))
        .and_then(Value::as_str)
        .unwrap_or("local")
        .to_ascii_lowercase();
    let rows: Vec<Value> = terminal_backends()
        .into_iter()
        .map(|(name, label, description)| {
            let is_active = name == active;
            json!({
                "name": name,
                "label": label,
                "description": description,
                "active": is_active,
                "status": if name == "local" { "ready" } else { "needs_setup" },
                "detail": if name == "local" { Value::Null } else { json!("Not configured") },
            })
        })
        .collect();
    let active = if terminal_backends()
        .iter()
        .any(|(name, _, _)| *name == active)
    {
        active
    } else {
        "local".to_owned()
    };
    Response::json(200, &json!({"active": active, "backends": rows}))
}

fn terminal_backend_put(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["PUT", "POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let backend = body
        .get("backend")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !terminal_backends()
        .iter()
        .any(|(name, _, _)| *name == backend)
    {
        return detail(400, format!("Unknown terminal backend: {backend}"));
    }
    match config_set(home, "terminal.backend", json!(backend)) {
        Ok(()) => Response::json(
            200,
            &json!({"ok": true, "backend": backend, "active": backend}),
        ),
        Err(error) => detail(500, error),
    }
}

fn computer_use_status(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(
        200,
        &json!({
            "available": false,
            "enabled": false,
            "platform": std::env::consts::OS,
            "permissions": {
                "screen_recording": false,
                "accessibility": false,
            },
            "detail": "Computer-use permissions are not configured for this profile.",
        }),
    )
}

fn computer_use_grant(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    Response::json(
        200,
        &json!({
            "ok": false,
            "granted": false,
            "detail": "Computer-use permissions are not configured for this profile.",
        }),
    )
}
