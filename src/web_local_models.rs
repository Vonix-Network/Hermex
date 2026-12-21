//! Local Models status/catalog/jobs/actions backed by the profile config and an
//! optional Ollama-compatible server probed with a bounded timeout.

use crate::home::ProfileHome;
use crate::web_common::{config_file, detail, env_value, json_body, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::time::Duration;

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);

fn configured_server_url(home: &ProfileHome) -> Option<String> {
    let cfg = config_file(home);
    let from_config = cfg
        .get("local_models")
        .and_then(|section| {
            section
                .get("server_url")
                .or_else(|| section.get("base_url"))
                .or_else(|| section.get("server_base_url"))
        })
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    from_config.or_else(|| {
        env_value(home, "OLLAMA_HOST")
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            .map(|value| {
                if value.starts_with("http://") || value.starts_with("https://") {
                    value
                } else {
                    format!("http://{value}")
                }
            })
    })
}

struct Probe {
    url: String,
    running: bool,
    models: Vec<Value>,
    error: Option<String>,
}

fn probe_server(home: &ProfileHome) -> Probe {
    let configured = configured_server_url(home);
    let url = configured
        .clone()
        .unwrap_or_else(|| "http://127.0.0.1:11434".to_owned());
    let base = url.trim_end_matches('/').to_owned();
    let target = format!("{base}/api/tags");
    match crate::web_http::request_json("GET", &target, &[], None, PROBE_TIMEOUT, 2 * 1024 * 1024) {
        Ok(response) if response.is_success() => match response.json() {
            Ok(body) => {
                let mut models = Vec::new();
                if let Some(rows) = body.get("models").and_then(Value::as_array) {
                    for row in rows {
                        let id = row
                            .get("name")
                            .or_else(|| row.get("model"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if id.is_empty() {
                            continue;
                        }
                        let bytes = row.get("size").and_then(Value::as_u64).unwrap_or_default();
                        models.push(json!({
                            "model_id": id,
                            "name": id,
                            "bytes": bytes,
                            "size": human_gb(bytes),
                            "runtime": "ollama",
                        }));
                    }
                }
                models.sort_by(|a, b| {
                    a.get("model_id")
                        .and_then(Value::as_str)
                        .cmp(&b.get("model_id").and_then(Value::as_str))
                });
                Probe {
                    url: base,
                    running: true,
                    models,
                    error: None,
                }
            }
            Err(error) => Probe {
                url: base,
                running: false,
                models: Vec::new(),
                error: Some(error),
            },
        },
        Ok(response) => Probe {
            url: base,
            running: false,
            models: Vec::new(),
            error: Some(format!("server returned HTTP {}", response.status)),
        },
        Err(error) => Probe {
            url: base,
            running: false,
            models: Vec::new(),
            error: Some(error),
        },
    }
}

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

fn jobs_path(home: &ProfileHome) -> std::path::PathBuf {
    home.home.join("local_models_jobs.json")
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
            let probe = probe_server(home);
            let mut models = probe.models;
            if !probe.running {
                models = staged_rows();
            }
            let runtime_backend = if probe.running {
                Some("ollama".to_owned())
            } else {
                section
                    .get("runtime_backend")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            Response::json(
                200,
                &json!({
                    "enabled": enabled,
                    "tag": null,
                    "configured_tag": null,
                    "update_available": false,
                    "runtime_installed": probe.running,
                    "runtime_backend": runtime_backend,
                    "server_running": probe.running,
                    "server_base_url": configured_server_url(home).or_else(|| probe.running.then(|| probe.url.clone())),
                    "server_error": probe.error,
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
            let cfg = config_file(home);
            let models = cfg
                .get("local_models")
                .and_then(|section| section.get("catalog"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            Response::json(200, &json!({"models": models}))
        }
        "/jobs" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let jobs = crate::web_common::read_json_file(&jobs_path(home))
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default();
            Response::json(200, &json!({"jobs": jobs}))
        }
        "/search" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let query = request
                .query_param("q")
                .or_else(|| request.query_param("query"))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let probe = probe_server(home);
            let mut hits = probe.models;
            if hits.is_empty() {
                hits = staged_rows();
            }
            if !query.is_empty() {
                hits.retain(|row| {
                    let haystack = row
                        .get("model_id")
                        .or_else(|| row.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    haystack.contains(&query)
                });
            }
            Response::json(200, &json!({"hits": hits}))
        }
        "/search/files" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let query = request
                .query_param("q")
                .or_else(|| request.query_param("query"))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let mut files: Vec<Value> = staged_rows()
                .into_iter()
                .filter(|row| {
                    query.is_empty()
                        || row
                            .get("model_id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_ascii_lowercase()
                            .contains(&query)
                })
                .collect();
            files.sort_by(|a, b| {
                a.get("path")
                    .and_then(Value::as_str)
                    .cmp(&b.get("path").and_then(Value::as_str))
            });
            Response::json(200, &json!({"files": files}))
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
            let job_id = body
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if job_id.is_empty() {
                return detail(422, "job_id is required");
            }
            detail(404, format!("job not found: {job_id}"))
        }
        "/download/resume" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let job_id = body
                .get("job_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if job_id.is_empty() {
                return detail(422, "job_id is required");
            }
            detail(404, format!("job not found: {job_id}"))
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
            let probe = probe_server(home);
            if action == "start" {
                if probe.running {
                    return Response::json(
                        200,
                        &json!({"ok": true, "action": "start", "already_running": true, "server_base_url": probe.url}),
                    );
                }
                return detail(
                    503,
                    "No local model runtime is installed for this profile. Start the Ollama-compatible server externally or configure local_models.server_url.",
                );
            }
            if !probe.running {
                return detail(409, "local server is not running");
            }
            detail(
                409,
                format!(
                    "The local model server at {} is externally managed and cannot be stopped from Hermes.",
                    probe.url
                ),
            )
        }
        "/eject" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let probe = probe_server(home);
            if !probe.running {
                return detail(409, "local server is not running");
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let model_id = body
                .get("model_id")
                .or_else(|| body.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if model_id.is_empty() {
                return detail(422, "model_id is required");
            }
            let target = format!("{}/api/generate", probe.url);
            match crate::web_http::request_json(
                "POST",
                &target,
                &[],
                Some(&json!({"model": model_id, "keep_alive": 0})),
                Duration::from_secs(5),
                1024 * 1024,
            ) {
                Ok(response) if response.is_success() => Response::json(
                    200,
                    &json!({"ok": true, "ejected": model_id, "model_id": model_id}),
                ),
                Ok(response) => detail(
                    502,
                    format!(
                        "Local model server rejected the eject request with HTTP {}.",
                        response.status
                    ),
                ),
                Err(error) => detail(502, format!("Local model server request failed: {error}")),
            }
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
            let staged = staged_rows()
                .iter()
                .any(|row| row.get("model_id").and_then(Value::as_str) == Some(model_id));
            let probe = probe_server(home);
            let remote = probe
                .models
                .iter()
                .any(|row| row.get("model_id").and_then(Value::as_str) == Some(model_id));
            if !staged && !remote {
                return detail(404, format!("{model_id} is not downloaded"));
            }
            if !probe.running {
                return detail(409, "local server is not running");
            }
            Response::json(200, &json!({"ok": true, "active_model_id": model_id}))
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
            let source = Path::new(path);
            if !source.is_file() {
                return detail(422, "Pick a .gguf model file");
            }
            let Some(file_name) = source.file_name().and_then(|name| name.to_str()) else {
                return detail(422, "Pick a .gguf model file");
            };
            let dir = models_dir();
            if let Err(error) = fs::create_dir_all(&dir) {
                return detail(500, error.to_string());
            }
            let dest = dir.join(file_name);
            if dest.exists() {
                return detail(409, format!("{file_name} is already staged"));
            }
            let linked = fs::hard_link(source, &dest).is_ok() || {
                #[cfg(unix)]
                {
                    std::os::unix::fs::symlink(source, &dest).is_ok()
                }
                #[cfg(not(unix))]
                {
                    false
                }
            };
            if !linked {
                return detail(
                    500,
                    "Could not stage the model file in the local models directory.",
                );
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "model_id": file_name.trim_end_matches(".gguf"),
                    "path": dest.to_string_lossy(),
                }),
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
