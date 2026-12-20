//! Local Models status/catalog/jobs/actions. No runtime or model server is bundled
//! with this build; every route returns the typed idle/signed-out rows upstream uses.

use crate::home::ProfileHome;
use crate::web_common::{config_file, detail, json_body, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/local-models/") {
        return None;
    }
    Some(route(request, home, &path["/api/local-models".len()..]))
}

fn ram() -> (u64, u64) {
    #[cfg(target_os = "linux")]
    {
        let mut total = 0;
        let mut avail = 0;
        if let Ok(text) = fs::read_to_string("/proc/meminfo") {
            for line in text.lines() {
                let value = line
                    .split_whitespace()
                    .nth(1)
                    .and_then(|v| v.parse::<u64>().ok())
                    .map(|kb| kb * 1024);
                if line.starts_with("MemTotal:") {
                    total = value.unwrap_or(0);
                } else if line.starts_with("MemAvailable:") {
                    avail = value.unwrap_or(0);
                }
            }
        }
        (total, avail)
    }
    #[cfg(not(target_os = "linux"))]
    {
        (0, 0)
    }
}

fn human_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
}

fn models_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_owned());
    Path::new(&home).join(".hermes").join("models")
}

fn staged_rows() -> Vec<Value> {
    let dir = models_dir();
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut rows: Vec<Value> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("gguf"))
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            if !meta.is_file() {
                return None;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            Some(json!({
                "model_id": name.trim_end_matches(".gguf"),
                "path": entry.path().to_string_lossy(),
                "bytes": meta.len(),
                "size": human_gb(meta.len()),
            }))
        })
        .collect();
    rows.sort_by(|a, b| {
        a.get("model_id")
            .and_then(Value::as_str)
            .cmp(&b.get("model_id").and_then(Value::as_str))
    });
    rows
}

fn route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    match rest {
        "/status" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let cfg = config_file(home);
            let section = cfg
                .get("local_models")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let enabled = section
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let models = staged_rows();
            Response::json(
                200,
                &json!({
                    "enabled": enabled,
                    "tag": null,
                    "configured_tag": null,
                    "update_available": false,
                    "runtime_installed": false,
                    "runtime_backend": null,
                    "server_running": false,
                    "server_base_url": null,
                    "active_model_id": null,
                    "loaded_models": {},
                    "loading": {},
                    "placement": {},
                    "models": models,
                    "models_dir": models_dir().to_string_lossy(),
                }),
            )
        }
        "/hardware" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let (total, available) = ram();
            Response::json(
                200,
                &json!({
                    "uma": false,
                    "vram_total_bytes": 0,
                    "vram_usable_bytes": 0,
                    "ram_total_bytes": total,
                    "ram_available_bytes": available,
                    "vram_label": human_gb(0),
                    "gpu_name": null,
                    "gpu_util_percent": null,
                    "vram_used_bytes": null,
                }),
            )
        }
        "/catalog" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"models": []}))
        }
        "/jobs" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"jobs": []}))
        }
        "/search" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"hits": []}))
        }
        "/search/files" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"files": []}))
        }
        "/runtime/install" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(
                503,
                "Local model runtime installation is disabled until a runtime installer is configured.",
            )
        }
        "/download" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let model_id = body
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if model_id.is_empty() {
                return detail(422, "model_id is required");
            }
            detail(404, format!("Unknown local model: {model_id}"))
        }
        "/download/pause" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            if body
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::is_empty)
                .unwrap_or(true)
            {
                return detail(422, "job_id is required");
            }
            Response::json(200, &json!({"ok": true, "paused": false}))
        }
        "/download/resume" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            if body
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::is_empty)
                .unwrap_or(true)
            {
                return detail(422, "job_id is required");
            }
            Response::json(200, &json!({"ok": true, "resumed": false}))
        }
        "/quickstart" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(
                503,
                "Local model quickstart is not configured for this profile.",
            )
        }
        "/server" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let action = body
                .get("action")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !matches!(action.as_str(), "start" | "stop") {
                return detail(400, "action must be 'stop' or 'start'");
            }
            Response::json(200, &json!({"ok": true, "action": action}))
        }
        "/eject" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(409, "local server is not running")
        }
        "/activate" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let model_id = body
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if model_id.is_empty() {
                return detail(422, "model_id is required");
            }
            detail(404, format!("{model_id} is not downloaded"))
        }
        "/download-browsed" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let paths = body
                .get("paths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if !paths.iter().any(|path| {
                path.as_str()
                    .is_some_and(|p| p.to_ascii_lowercase().ends_with(".gguf"))
            }) {
                return detail(422, "no .gguf files given");
            }
            detail(
                503,
                "Hugging Face download backend is not configured for this profile.",
            )
        }
        "/sideload" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let path = body
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if path.is_empty() || !path.to_ascii_lowercase().ends_with(".gguf") {
                return detail(422, "Pick a .gguf model file");
            }
            if !Path::new(path).is_file() {
                return detail(422, "Pick a .gguf model file");
            }
            detail(
                503,
                "Local model sideloading is not enabled for this profile.",
            )
        }
        _ => {
            if let Some(_id) = rest.strip_prefix("/jobs/") {
                if let Err(response) = require_method(request, &["GET"]) {
                    return response;
                }
                return detail(404, "job not found");
            }
            if let Some(id) = rest.strip_prefix("/models/") {
                if let Err(response) = require_method(request, &["DELETE"]) {
                    return response;
                }
                let id = id.trim();
                if !id.is_empty() && !id.contains('/') {
                    let path = models_dir().join(format!("{id}.gguf"));
                    if path.is_file() && fs::remove_file(&path).is_ok() {
                        return Response::json(200, &json!({"ok": true}));
                    }
                }
                return detail(404, "model not found");
            }
            detail(404, "not found")
        }
    }
}
