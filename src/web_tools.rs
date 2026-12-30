//! Toolset configuration, terminal backend selection and computer-use status routes.

use crate::home::ProfileHome;
use crate::web_common::{config_file, config_set, detail, json_body, profile_for, require_method};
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
        "browser/real-profile" => Some(browser_real_profile(request, &profile)),
        "computer-use/status" => Some(computer_use_status(request, &profile)),
        "computer-use/permissions/grant" => Some(computer_use_grant(request, &profile)),
        _ => None,
    }
}

/// Read-only discovery for the desktop real-profile browser picker
/// (`GET /api/tools/browser/real-profile`). Never launches a browser or copies credentials.
fn browser_real_profile(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let config_value = crate::config::load(home, false).unwrap_or(serde_yaml::Value::Null);
    let (pinned_browser, pinned_profile, mut error) =
        match crate::cli::extras::browser_config_choice(&config_value) {
            Ok((browser, pin)) => (browser, pin, None),
            Err(caught) => (None, None, Some(caught.to_string())),
        };
    let detected = crate::cli::extras::windows_default_browser().map(str::to_owned);
    let active = pinned_browser.clone().or_else(|| detected.clone());
    let mut browsers = Vec::new();
    let mut rows_by_key = std::collections::BTreeMap::new();
    for (key, _) in crate::cli::extras::BROWSER_KEYS {
        let dir = crate::cli::extras::browser_profile_dir(key);
        let rows = dir
            .as_deref()
            .map(crate::cli::extras::browser_profile_rows)
            .unwrap_or_default();
        let profiles: Vec<Value> = rows
            .iter()
            .map(|row| {
                json!({
                    "directory": row.directory,
                    "name": row.name,
                    "last_used": row.last_used,
                })
            })
            .collect();
        browsers.push(json!({
            "key": key,
            "label": crate::cli::extras::browser_label(key),
            "installed": crate::cli::extras::browser_installed(key),
            "has_profile": dir.is_some(),
            "is_system_default": detected.as_deref() == Some(*key),
            "data_dir": dir.as_ref().map(|value| value.to_string_lossy().to_string()).unwrap_or_default(),
            "profiles": profiles,
        }));
        rows_by_key.insert((*key).to_owned(), rows);
    }
    let active_rows = active
        .as_deref()
        .and_then(|key| rows_by_key.get(key))
        .cloned()
        .unwrap_or_default();
    let resolved_profile = pinned_profile
        .clone()
        .filter(|pin| active_rows.iter().any(|row| row.directory == *pin))
        .or_else(|| {
            active_rows
                .iter()
                .find(|row| row.last_used)
                .map(|row| row.directory.clone())
        })
        .or_else(|| active_rows.first().map(|row| row.directory.clone()));
    if error.is_none() {
        if let Some(pin) = pinned_profile.as_deref() {
            if let Some(active_key) = active.as_deref() {
                if !active_rows.iter().any(|row| row.directory == pin) {
                    error = Some(format!(
                        "browser.real_profile_pin is set to '{pin}' but that profile directory does not exist for {active_key}; list profiles with: hermex browser profiles."
                    ));
                }
            } else {
                error = Some(format!(
                    "browser.real_profile_pin is set to '{pin}' but no active browser was resolved."
                ));
            }
        }
    }
    let supported = cfg!(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "linux"
    ));
    Response::json(
        200,
        &json!({
            "supported": supported,
            "platform": std::env::consts::OS,
            "detected_default": detected,
            "detected_unsupported_channel": false,
            "resolved_browser": active.filter(|key| key != "unsupported"),
            "resolved_profile": resolved_profile,
            "pinned_browser": pinned_browser,
            "pinned_profile": pinned_profile,
            "error": error,
            "browsers": browsers,
        }),
    )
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
                match crate::toolset_catalog::toggle_toolset(home, name, enabled) {
                    Ok(value) => Response::json(200, &value),
                    Err(error) if error.starts_with("Unknown toolset") => detail(400, error),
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
                if value.as_object().is_some_and(|object| !object.is_empty()) {
                    Response::json(200, &value)
                } else if let Some(row) = crate::toolset_catalog::toolset_rows(home)
                    .into_iter()
                    .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
                {
                    Response::json(200, &row)
                } else {
                    Response::json(200, &value)
                }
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
            let cfg = config_file(home);
            let toolset = cfg
                .get("toolsets")
                .and_then(|toolsets| toolsets.get(name))
                .cloned()
                .unwrap_or_else(|| json!({}));
            let provider = request
                .query_param("provider")
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    toolset
                        .get("provider")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                });
            let current = toolset.get("model").cloned().unwrap_or(Value::Null);
            let mut models: Vec<Value> = toolset
                .get("models")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .filter_map(|row| match row {
                            Value::String(id) => Some(json!({"id": id, "label": id})),
                            Value::Object(_) => Some(row.clone()),
                            _ => None,
                        })
                        .collect()
                })
                .unwrap_or_default();
            if models.is_empty() {
                if let Some(provider) = provider.as_deref() {
                    if let Some(rows) = cfg
                        .get("providers")
                        .and_then(|providers| providers.get(provider))
                        .and_then(|row| row.get("models"))
                        .and_then(Value::as_array)
                    {
                        models = rows
                            .iter()
                            .filter_map(|row| match row {
                                Value::String(id) => Some(json!({"id": id, "label": id})),
                                Value::Object(_) => Some(row.clone()),
                                _ => None,
                            })
                            .collect();
                    }
                    if models.is_empty() {
                        let main_provider = cfg
                            .get("model")
                            .and_then(|model| model.get("provider"))
                            .and_then(Value::as_str);
                        let main_model = cfg
                            .get("model")
                            .and_then(|model| model.get("default"))
                            .and_then(Value::as_str);
                        if main_provider == Some(provider) {
                            if let Some(model) = main_model.filter(|value| !value.is_empty()) {
                                models.push(json!({"id": model, "label": model}));
                            }
                        }
                    }
                }
            }
            let default = models
                .first()
                .and_then(|row| row.get("id").and_then(Value::as_str).map(str::to_owned));
            Response::json(
                200,
                &json!({
                    "name": name,
                    "provider": provider,
                    "models": models,
                    "has_models": !models.is_empty(),
                    "default": default,
                    "current": current,
                }),
            )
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
            if let Err(error) = config_set(home, &format!("{base}.model"), json!(model)) {
                return detail(500, error);
            }
            if let Some(provider) = body.get("provider").and_then(Value::as_str) {
                if let Err(error) = config_set(home, &format!("{base}.provider"), json!(provider)) {
                    return detail(500, error);
                }
            }
            Response::json(200, &json!({"ok": true, "name": name, "model": model}))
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
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let key = body.get("key").and_then(Value::as_str).unwrap_or("").trim();
            if key.is_empty() {
                return detail(400, "key is required");
            }
            let cfg = config_file(home);
            let hook = cfg
                .get("toolsets")
                .and_then(|toolsets| toolsets.get(name))
                .and_then(|toolset| toolset.get("post_setup"))
                .and_then(|hooks| hooks.get(key));
            if hook.is_none() {
                return detail(
                    404,
                    format!("No post-setup hook '{key}' is configured for toolset '{name}'."),
                );
            }
            detail(
                501,
                format!("Running the post-setup hook '{key}' for toolset '{name}' is not implemented in this build."),
            )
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

fn computer_use_status(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let cfg = config_file(home);
    let section = cfg
        .get("computer_use")
        .or_else(|| cfg.get("computer-use"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let enabled = section
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let permissions = section
        .get("permissions")
        .cloned()
        .unwrap_or_else(|| json!({"screen_recording": false, "accessibility": false}));
    Response::json(
        200,
        &json!({
            "available": false,
            "enabled": enabled,
            "platform": std::env::consts::OS,
            "permissions": permissions,
            "detail": "Computer-use control is not available in this build; permissions must be granted in the desktop app.",
        }),
    )
}

fn computer_use_grant(request: &Request, _home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    detail(
        501,
        "Granting computer-use permissions requires the desktop app's OS permission prompts.",
    )
}
