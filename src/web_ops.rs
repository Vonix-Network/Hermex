//! Dashboard actions, ops scripts (doctor/security/backup/import/hooks/checkpoints),
//! Hermes updates, gateway lifecycle and transfer port.

use crate::home::ProfileHome;
use crate::web_common::{
    action_status, detail, json_body, now_secs, profile_for, record_action_output, spawn_action,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if let Some(rest) = path.strip_prefix("/api/actions/") {
        return Some(action_route(request, home, rest));
    }
    if path.starts_with("/api/ops/") {
        return Some(ops_route(request, home, &path["/api/ops".len()..]));
    }
    if path == "/api/hermes/update" || path.starts_with("/api/hermes/update/") {
        return Some(update_route(request, home, &path["/api/hermes".len()..]));
    }
    if path == "/api/gateway/start" || path == "/api/gateway/stop" || path == "/api/gateway/restart"
    {
        return Some(gateway_lifecycle(request, home, path));
    }
    None
}

fn action_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let Some(name) = rest.strip_suffix("/status") else {
        return detail(404, "Unknown action route");
    };
    if name.is_empty() || name.contains('/') {
        return detail(404, format!("Unknown action: {name}"));
    }
    if let Err(response) = crate::web_common::require_method(request, &["GET"]) {
        return response;
    }
    let lines = request
        .query_param("lines")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    match action_status(home, name, lines) {
        Ok(value) => Response::json(200, &value),
        Err(error) if error.starts_with("Unknown action:") => detail(404, error),
        Err(error) => detail(500, error),
    }
}

fn profile_err(home: &ProfileHome, request: &Request) -> Result<ProfileHome, Response> {
    profile_for(home, request)
}

fn spawn(home: &ProfileHome, name: &str, args: &[&str]) -> Response {
    match spawn_action(home, name, args) {
        Ok(Some(pid)) => Response::json(200, &json!({"ok": true, "pid": pid, "name": name})),
        Ok(None) => detail(
            503,
            "Hermes CLI is not installed or configured for this profile.",
        ),
        Err(error) if error.starts_with("Unknown action:") => detail(404, error),
        Err(error) => detail(500, error),
    }
}

fn import_upload(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let content_type = request.header("content-type").unwrap_or("");
    let media = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let (_filename, data) = if media == "multipart/form-data" {
        let Some(boundary) = crate::web_server::multipart_boundary(content_type) else {
            return detail(400, "multipart boundary is missing");
        };
        let Some(fields) = crate::web_server::parse_multipart(&request.body, &boundary) else {
            return detail(400, "malformed multipart body");
        };
        let Some(filename) = fields.filename else {
            return detail(422, "Missing archive file");
        };
        (filename, fields.data)
    } else if media == "application/zip" || media == "application/octet-stream" {
        let filename = request
            .query_param("filename")
            .unwrap_or("backup.zip")
            .to_owned();
        (filename, request.body.clone())
    } else {
        return detail(422, "Missing archive file");
    };
    if data.len() < 4 || &data[..4] != b"PK\x03\x04" {
        return detail(400, "Uploaded archive is not a valid zip file");
    }
    let stamp = now_secs();
    let name = format!(
        "dashboard-import-{stamp}-{}.zip",
        crate::web_common::random_hex(4)
    );
    let dir = profile.home.join("backups");
    if let Err(error) = fs::create_dir_all(&dir) {
        return detail(
            500,
            format!("Could not create import staging directory: {error}"),
        );
    }
    let target = dir.join(&name);
    if let Err(error) = fs::write(&target, &data) {
        return detail(500, format!("Could not write uploaded archive: {error}"));
    }
    match spawn_action(
        profile,
        "import",
        &[
            "import",
            &target.to_string_lossy(),
            "--force",
            "--keep-host",
        ],
    ) {
        Ok(Some(pid)) => Response::json(
            200,
            &json!({
                "ok": true,
                "pid": pid,
                "name": "import",
                "archive": target.to_string_lossy(),
                "uploaded_bytes": data.len(),
            }),
        ),
        Ok(None) => detail(
            503,
            "Hermes CLI is not installed or configured for this profile.",
        ),
        Err(error) => detail(500, error),
    }
}

fn ops_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let profile = match profile_err(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match rest {
        "/doctor" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            local_report_action(
                &profile,
                "doctor",
                crate::operations::doctor_preflight(&profile, false),
            )
        }
        "/security-audit" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            local_report_action(&profile, "security-audit", security_audit_report(&profile))
        }
        "/backup" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let output = body
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let generated = output.is_empty();
            let target = if generated {
                let dir = profile.home.join("backups");
                if let Err(error) = fs::create_dir_all(&dir) {
                    return detail(500, format!("Could not create backup directory: {error}"));
                }
                dir.join(format!(
                    "hermes-backup-{}-{}.zip",
                    now_secs(),
                    crate::web_common::random_hex(4)
                ))
                .to_string_lossy()
                .to_string()
            } else {
                output
            };
            let paused = body
                .get("routines_paused")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut args = vec!["backup", "-o", target.as_str()];
            if paused {
                args.push("--routines-paused");
            }
            match spawn_action(&profile, "backup", &args) {
                Ok(Some(pid)) => {
                    let mut out = json!({"ok": true, "pid": pid, "name": "backup"});
                    if generated {
                        out["archive"] = json!(target);
                    }
                    Response::json(200, &out)
                }
                Ok(None) => detail(
                    503,
                    "Hermes CLI is not installed or configured for this profile.",
                ),
                Err(error) => detail(500, error),
            }
        }
        "/backup/download" => download_backup(request, &profile, false),
        "/backup/chunk" => download_backup(request, &profile, true),
        "/import" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let archive = body
                .get("archive")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if archive.is_empty() {
                return detail(400, "archive path is required");
            }
            if !Path::new(&archive).is_file() {
                return detail(404, format!("Archive not found: {archive}"));
            }
            let force = body.get("force").and_then(Value::as_bool).unwrap_or(false);
            let keep_host = body
                .get("keep_host")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut args = vec!["import", archive.as_str()];
            if force || keep_host {
                args.push("--force");
            }
            if keep_host {
                args.push("--keep-host");
            }
            spawn(&profile, "import", &args)
        }
        "/import-upload" => import_upload(request, &profile),
        "/hooks" => hooks_route(request, &profile),
        "/hooks/" => hooks_route(request, &profile),
        "/checkpoints" => checkpoints_route(request, &profile, false),
        "/checkpoints/prune" => checkpoints_route(request, &profile, true),
        "/transfer/chunk" => transfer_chunk(request, &profile),
        "/transfer/restore" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let upload_id = body.get("upload_id").and_then(Value::as_str).unwrap_or("");
            let path = upload_path(&profile, upload_id);
            if upload_id.is_empty() || !path.is_file() {
                return detail(404, "Unknown upload");
            }
            let size = body.get("size").and_then(Value::as_u64).unwrap_or(0);
            let received = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
            if size != 0 && received != size {
                return detail(
                    409,
                    format!("The upload holds {received} bytes, not {size}"),
                );
            }
            spawn(
                &profile,
                "import",
                &["import", &path.to_string_lossy(), "--force", "--keep-host"],
            )
        }
        "/transfer/pack" => transfer_pack(request, &profile),
        "/transfer/pack/discard" => transfer_discard(request, &profile),
        "/transfer/profiles" => match request.method.as_str() {
            "GET" => Response::json(
                200,
                &json!({
                    "names": profile_names(&profile),
                    "host": std::env::var("HOSTNAME").unwrap_or_else(|_| "localhost".to_owned()),
                }),
            ),
            _ => detail(
                503,
                "Profile transfer between hosts is not enabled for this profile.",
            ),
        },
        "/transfer/profiles/status" => transfer_status(request, &profile),
        "/transfer/profiles/undo" => transfer_undo(request, &profile),
        "/prompt-size" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST", "GET"]) {
                return response;
            }
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let platform = request
                .query_param("platform")
                .map(str::to_owned)
                .or_else(|| {
                    body.get("platform")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| "cli".to_owned());
            match crate::cli::families::prompt_size(
                &profile,
                false,
                crate::cli::families::PromptSizeArgs {
                    platform,
                    json: true,
                },
            ) {
                Ok(text) => match serde_json::from_str::<Value>(&text) {
                    Ok(value) => Response::json(200, &value),
                    Err(error) => {
                        detail(500, format!("prompt-size produced invalid JSON: {error}"))
                    }
                },
                Err(error) => detail(500, error.to_string()),
            }
        }
        "/dump" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            spawn(&profile, "dump", &["dump"])
        }
        "/config-migrate" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            spawn(&profile, "config-migrate", &["config", "migrate"])
        }
        "/debug-share" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            if body.get("nous_consent").and_then(Value::as_bool) != Some(true) {
                return detail(400, "nous_consent must be true to share a debug bundle.");
            }
            spawn(&profile, "debug-share", &["debug", "share"])
        }
        _ => detail(404, "not found"),
    }
}

fn local_report_action(
    profile: &ProfileHome,
    name: &str,
    result: Result<String, crate::error::AppError>,
) -> Response {
    match result {
        Ok(text) => {
            let exit_code = if text.contains("\"status\": \"attention_required\"")
                || text.contains("\"status\":\"attention_required\"")
            {
                1
            } else {
                0
            };
            if let Err(error) = record_action_output(profile, name, &text, exit_code) {
                return detail(500, error);
            }
            let report = serde_json::from_str::<Value>(&text).unwrap_or_else(|_| json!(text));
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "name": name,
                    "pid": Value::Null,
                    "completed": true,
                    "exit_code": exit_code,
                    "report": report,
                }),
            )
        }
        Err(error) => detail(500, error.to_string()),
    }
}

fn check_secret_file(path: &Path, id: &str, findings: &mut Vec<Value>) -> Value {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            findings.push(json!({
                "id": format!("{id}-symlink"),
                "severity": "high",
                "path": path.to_string_lossy(),
                "detail": "File is a symlink.",
            }));
            json!({"status": "attention_required", "path": path.to_string_lossy(), "symlink": true})
        }
        Ok(metadata) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = metadata.permissions().mode() & 0o777;
                let private = mode & 0o077 == 0;
                if !private {
                    findings.push(json!({
                        "id": format!("{id}-permissions"),
                        "severity": "medium",
                        "path": path.to_string_lossy(),
                        "detail": format!("File mode is {mode:o}; expected 600."),
                    }));
                }
                return json!({
                    "status": if private { "ok" } else { "attention_required" },
                    "path": path.to_string_lossy(),
                    "mode": format!("{mode:o}"),
                    "private": private,
                });
            }
            #[cfg(not(unix))]
            {
                let _ = metadata;
                json!({"status": "ok", "path": path.to_string_lossy()})
            }
        }
        Err(_) => json!({"status": "missing", "path": path.to_string_lossy()}),
    }
}

fn security_audit_report(profile: &ProfileHome) -> Result<String, crate::error::AppError> {
    let mut checks = Map::new();
    let mut findings: Vec<Value> = Vec::new();
    let env_path = profile.env_path();
    let env_check = check_secret_file(&env_path, "env-file", &mut findings);
    checks.insert("env_file".to_owned(), env_check);
    let config_path = profile.config_path();
    let config_check = check_secret_file(&config_path, "config-file", &mut findings);
    checks.insert("config_file".to_owned(), config_check);
    let hooks = crate::web_common::config_file(profile)
        .get("hooks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    checks.insert(
        "hooks".to_owned(),
        json!({"status": "ok", "count": hooks.len(), "approved": hooks.iter().filter(|hook| hook.get("approved").and_then(Value::as_bool) == Some(true)).count()}),
    );
    let status = if findings.is_empty() {
        "ok"
    } else {
        "attention_required"
    };
    let report = json!({
        "schema": "hermes-rs/security-audit@1",
        "command": "security-audit",
        "mode": "local",
        "external_effects": false,
        "mutations": [],
        "status": status,
        "checks": Value::Object(checks),
        "findings": findings,
        "notes": [
            "local filesystem checks only; online supply-chain (OSV) audit was not run"
        ]
    });
    serde_json::to_string_pretty(&report)
        .map_err(|error| crate::error::AppError::Config(error.to_string()))
}

fn transfer_state_path(profile: &ProfileHome) -> PathBuf {
    profile.root.join("transfer-state.json")
}

fn read_transfer_state(profile: &ProfileHome) -> Value {
    fs::read_to_string(transfer_state_path(profile))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_transfer_state(profile: &ProfileHome, state: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(state).map_err(|error| error.to_string())?;
    crate::web_common::atomic_write_text(&transfer_state_path(profile), &text)
}

fn transfer_pack(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let body = json_body(request).unwrap_or_else(|_| json!({}));
    let selected = body
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| profile.name.clone());
    let root = crate::web_common::root_of(profile);
    let exports = profile.root.join("exports");
    if let Err(error) = fs::create_dir_all(&exports) {
        return detail(500, error.to_string());
    }
    let archive = exports.join(format!(
        "transfer-{}-{}.tar.gz",
        selected.replace(['/', '\\', '.'], "_"),
        crate::web_common::random_hex(4)
    ));
    let archive = match crate::profile_lifecycle::export_profile(&root, &selected, &archive) {
        Ok(path) => path,
        Err(error) => {
            let message = error.to_string();
            if message.to_ascii_lowercase().contains("unknown profile") {
                return detail(404, message);
            }
            return detail(500, message);
        }
    };
    let state = json!({
        "kind": "pack",
        "status": "ready",
        "profile": selected,
        "archive": archive.to_string_lossy(),
        "created_at": now_secs(),
    });
    if let Err(error) = write_transfer_state(profile, &state) {
        return detail(500, error);
    }
    Response::json(
        200,
        &json!({
            "ok": true,
            "status": "ready",
            "profile": selected,
            "profiles": [selected],
            "archive": archive.to_string_lossy(),
        }),
    )
}

fn transfer_discard(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let state = read_transfer_state(profile);
    let archive = state
        .get("archive")
        .and_then(Value::as_str)
        .map(PathBuf::from);
    let discarded = match archive {
        Some(path) if path.is_file() => match fs::remove_file(&path) {
            Ok(()) => true,
            Err(error) => return detail(500, error.to_string()),
        },
        _ => false,
    };
    if let Err(error) = write_transfer_state(profile, &json!({})) {
        return detail(500, error);
    }
    Response::json(200, &json!({"ok": true, "discarded": discarded}))
}

fn transfer_status(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["GET"]) {
        return response;
    }
    let state = read_transfer_state(profile);
    if state
        .as_object()
        .map(|object| object.is_empty())
        .unwrap_or(true)
    {
        return Response::json(200, &json!({"ok": true, "status": "idle", "active": false}));
    }
    Response::json(
        200,
        &json!({
            "ok": true,
            "status": state.get("status").cloned().unwrap_or_else(|| json!("idle")),
            "active": false,
            "state": state,
        }),
    )
}

fn transfer_undo(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let state = read_transfer_state(profile);
    let entries = state
        .get("undo")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if entries.is_empty() {
        return detail(409, "No pending transfer changes to undo.");
    }
    let mut removed: Vec<String> = Vec::new();
    let mut failed: Vec<Value> = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for entry in entries {
        let Some(path) = entry
            .get("created")
            .or_else(|| entry.get("path"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let path = PathBuf::from(path);
        if !path.exists() {
            lines.push(format!("Already absent: {}", path.to_string_lossy()));
            continue;
        }
        match fs::remove_file(&path).or_else(|_| fs::remove_dir_all(&path)) {
            Ok(()) => {
                lines.push(format!("Removed {}", path.to_string_lossy()));
                removed.push(path.to_string_lossy().to_string());
            }
            Err(error) => {
                failed.push(json!({"path": path.to_string_lossy(), "error": error.to_string()}));
            }
        }
    }
    let mut next = state.clone();
    if let Some(object) = next.as_object_mut() {
        object.remove("undo");
    }
    if let Err(error) = write_transfer_state(profile, &next) {
        return detail(500, error);
    }
    Response::json(
        200,
        &json!({"ok": failed.is_empty(), "removed": removed, "failed": failed, "lines": lines}),
    )
}

fn upload_path(profile: &ProfileHome, upload_id: &str) -> PathBuf {
    let name: String = upload_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(64)
        .collect();
    profile
        .home
        .join("backups")
        .join(format!("transfer-{name}.zip"))
}

fn transfer_chunk(request: &Request, profile: &ProfileHome) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let offset = match body.get("offset").and_then(Value::as_u64) {
        Some(offset) => offset,
        None => return detail(400, "offset must be a non-negative integer"),
    };
    let mut upload_id = body
        .get("upload_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let encoded = body.get("data").and_then(Value::as_str).unwrap_or("");
    use base64::Engine;
    let data = match base64::engine::general_purpose::STANDARD.decode(encoded) {
        Ok(data) => data,
        Err(_) => return detail(400, "data is not base64"),
    };
    if data.len() > 4 * 1024 * 1024 {
        return detail(413, "Chunk is too large");
    }
    let dir = profile.home.join("backups");
    if upload_id.is_empty() {
        if offset != 0 {
            return detail(400, "A new upload starts at offset 0");
        }
        if let Err(error) = fs::create_dir_all(&dir) {
            return detail(500, error.to_string());
        }
        upload_id = format!("up-{}", crate::web_common::random_hex(8));
    }
    let path = upload_path(profile, &upload_id);
    if offset > 0 && !path.is_file() {
        return detail(404, "Unknown upload");
    }
    let mut bytes = fs::read(&path).unwrap_or_default();
    let received = bytes.len() as u64;
    if offset > received {
        return detail(409, format!("offset_gap: received {received}"));
    }
    let offset_usize = offset as usize;
    let end = offset_usize + data.len();
    if end > bytes.len() {
        bytes.resize(end, 0);
    }
    if (offset_usize as u64) < received {
        let overlap = (received as usize).min(end).saturating_sub(offset_usize);
        if bytes[offset_usize..offset_usize + overlap] != data[..overlap] {
            return detail(409, "The chunk differs from the bytes already received");
        }
    }
    bytes[offset_usize..end].copy_from_slice(&data);
    if let Err(error) = fs::write(&path, &bytes) {
        return detail(500, error.to_string());
    }
    Response::json(
        200,
        &json!({"upload_id": upload_id, "received": bytes.len()}),
    )
}

fn backup_dir(profile: &ProfileHome) -> PathBuf {
    profile.home.join("backups")
}

fn backup_path(profile: &ProfileHome, archive: &str) -> Result<PathBuf, Response> {
    if archive.trim().is_empty() {
        return Err(detail(404, "Backup not found"));
    }
    let dir = fs::canonicalize(backup_dir(profile)).map_err(|_| detail(404, "Backup not found"))?;
    let target = fs::canonicalize(archive).map_err(|_| detail(404, "Backup not found"))?;
    if !target.starts_with(&dir) {
        return Err(detail(
            403,
            "Backup is outside the dashboard backup directory",
        ));
    }
    if !target.is_file() {
        return Err(detail(404, "Backup not found"));
    }
    Ok(target)
}

fn download_backup(request: &Request, profile: &ProfileHome, chunk: bool) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["GET"]) {
        return response;
    }
    let archive = request.query_param("archive").unwrap_or("");
    let target = match backup_path(profile, archive) {
        Ok(target) => target,
        Err(response) => return response,
    };
    if chunk {
        let offset = request
            .query_param("offset")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        let length = request
            .query_param("length")
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(4 * 1024 * 1024);
        if length == 0 || length > 4 * 1024 * 1024 {
            return detail(400, "offset/length out of range");
        }
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut file) = fs::File::open(&target) else {
            return detail(404, "Backup not found");
        };
        if file.seek(SeekFrom::Start(offset)).is_err() {
            return detail(400, "offset/length out of range");
        }
        let mut buffer = vec![0u8; length as usize];
        let read = file.read(&mut buffer).unwrap_or(0);
        buffer.truncate(read);
        use base64::Engine;
        return Response::json(
            200,
            &json!({
                "data": base64::engine::general_purpose::STANDARD.encode(&buffer),
                "offset": offset,
                "size": target.metadata().map(|m| m.len()).unwrap_or(0),
                "eof": offset + read as u64 >= target.metadata().map(|m| m.len()).unwrap_or(0),
            }),
        );
    }
    let Ok(bytes) = fs::read(&target) else {
        return detail(404, "Backup not found");
    };
    let name = target
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "backup.zip".to_owned());
    Response::bytes(200, "application/zip", bytes).header(
        "content-disposition",
        &format!("attachment; filename=\"{name}\""),
    )
}

const VALID_HOOK_EVENTS: &[&str] = &[
    "agent_loop_stopped",
    "api_request_error",
    "gateway_platform_event",
    "kanban_task_blocked",
    "kanban_task_claimed",
    "kanban_task_completed",
    "on_human_input_request",
    "on_human_input_resolved",
    "on_interim_message",
    "on_kanban_dispatch_tick",
    "on_kanban_task_updated",
    "on_kanban_worker_exited",
    "on_kanban_worker_spawned",
    "on_kanban_worker_stale_claim",
    "on_room_member_activity",
    "on_session_delete",
    "on_session_end",
    "on_session_finalize",
    "on_session_open",
    "on_session_prompt",
    "on_session_prompt_settled",
    "on_session_reset",
    "on_session_start",
    "on_skill_lifecycle",
    "on_stream_delta",
    "on_stream_end",
    "on_stream_start",
    "on_tool_start",
    "post_api_request",
    "post_approval_response",
    "post_auxiliary_call",
    "post_compaction",
    "post_curator_run",
    "post_gateway_admission",
    "post_llm_call",
    "post_tool_call",
    "pre_api_request",
    "pre_approval_request",
    "pre_auxiliary_call",
    "pre_background_review",
    "pre_command",
    "pre_gateway_dispatch",
    "pre_llm_call",
    "pre_tool_call",
    "pre_transcription",
    "pre_verify",
    "subagent_start",
    "subagent_stop",
    "transform_api_error_classification",
    "transform_llm_output",
    "transform_terminal_output",
    "transform_tool_result",
];

fn hooks_route(request: &Request, profile: &ProfileHome) -> Response {
    let cfg = crate::web_common::config_file(profile);
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let mut hooks = Vec::new();
            if let Some(events) = cfg.get("hooks").and_then(Value::as_object) {
                let mut event_names: Vec<&String> = events.keys().collect();
                event_names.sort();
                for event in event_names {
                    let Some(entries) = events.get(event).and_then(Value::as_array) else {
                        continue;
                    };
                    for entry in entries {
                        let Some(entry) = entry.as_object() else {
                            continue;
                        };
                        let Some(command) = entry.get("command").and_then(Value::as_str) else {
                            continue;
                        };
                        hooks.push(json!({
                            "event": event,
                            "matcher": entry.get("matcher").cloned().unwrap_or(Value::Null),
                            "command": command,
                            "timeout": entry.get("timeout").cloned().unwrap_or(Value::Null),
                            "allowed": false,
                            "approved_at": Value::Null,
                            "executable": Path::new(command).is_file(),
                        }));
                    }
                }
            }
            Response::json(
                200,
                &json!({"hooks": hooks, "valid_events": VALID_HOOK_EVENTS}),
            )
        }
        "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let event = body
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let command = body
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if event.is_empty() || command.is_empty() {
                return detail(400, "event and command are required");
            }
            if !VALID_HOOK_EVENTS.contains(&event) {
                return detail(
                    400,
                    format!(
                        "Unknown event '{event}'. Valid: {}",
                        VALID_HOOK_EVENTS.join(", ")
                    ),
                );
            }
            let mut cfg = cfg;
            if !cfg.is_object() {
                cfg = json!({});
            }
            let events = cfg
                .as_object_mut()
                .expect("object")
                .entry("hooks".to_owned())
                .or_insert_with(|| json!({}));
            if !events.is_object() {
                *events = json!({});
            }
            let entries = events
                .as_object_mut()
                .expect("object")
                .entry(event.to_owned())
                .or_insert_with(|| json!([]));
            if !entries.is_array() {
                *entries = json!([]);
            }
            let mut new_entry = json!({"command": command});
            if let Some(matcher) = body.get("matcher").and_then(Value::as_str) {
                if !matcher.is_empty() {
                    new_entry["matcher"] = json!(matcher);
                }
            }
            if let Some(timeout) = body.get("timeout").and_then(Value::as_i64) {
                new_entry["timeout"] = json!(timeout);
            }
            if let Some(entries) = entries.as_array_mut() {
                entries.push(new_entry);
            }
            if let Err(error) = crate::web_common::write_config_file(profile, &cfg) {
                return detail(500, error);
            }
            let approved = body
                .get("approve")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Response::json(
                200,
                &json!({"ok": true, "event": event, "command": command, "approved": approved}),
            )
        }
        "DELETE" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let event = body
                .get("event")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let command = body
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if event.is_empty() || command.is_empty() {
                return detail(400, "event and command are required");
            }
            let mut cfg = cfg;
            let mut removed = false;
            if let Some(events) = cfg.get_mut("hooks").and_then(Value::as_object_mut) {
                if let Some(entries) = events.get_mut(event).and_then(Value::as_array_mut) {
                    let before = entries.len();
                    entries.retain(|entry| {
                        entry.get("command").and_then(Value::as_str) != Some(command)
                    });
                    removed = entries.len() < before;
                    if entries.is_empty() {
                        events.remove(event);
                    }
                }
                if events.is_empty() {
                    cfg.as_object_mut().expect("object").remove("hooks");
                }
            }
            if !removed {
                return detail(404, "No matching hook found");
            }
            if let Err(error) = crate::web_common::write_config_file(profile, &cfg) {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true}))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn checkpoints_route(request: &Request, profile: &ProfileHome, prune: bool) -> Response {
    if prune {
        if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
            return response;
        }
        return spawn(profile, "checkpoints-prune", &["checkpoints", "prune"]);
    }
    if let Err(response) = crate::web_common::require_method(request, &["GET"]) {
        return response;
    }
    let dir = profile.home.join("checkpoints");
    let mut sessions = Vec::new();
    let mut total = 0u64;
    if let Ok(entries) = fs::read_dir(&dir) {
        let mut dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .collect();
        dirs.sort_by_key(|entry| entry.file_name());
        for entry in dirs {
            let mut files = 0u64;
            let mut bytes = 0u64;
            fn walk(dir: &Path, files: &mut u64, bytes: &mut u64) {
                if let Ok(entries) = fs::read_dir(dir) {
                    for entry in entries.filter_map(Result::ok) {
                        if let Ok(meta) = entry.metadata() {
                            if meta.is_dir() {
                                walk(&entry.path(), files, bytes);
                            } else if meta.is_file() {
                                *files += 1;
                                *bytes += meta.len();
                            }
                        }
                    }
                }
            }
            walk(&entry.path(), &mut files, &mut bytes);
            total += bytes;
            sessions.push(json!({"session": entry.file_name().to_string_lossy(), "files": files, "bytes": bytes}));
        }
    }
    Response::json(200, &json!({"sessions": sessions, "total_bytes": total}))
}

fn profile_names(profile: &ProfileHome) -> Vec<String> {
    let mut names = Vec::new();
    let profiles_dir = profile.root.join("profiles");
    if let Ok(entries) = fs::read_dir(profiles_dir) {
        for entry in entries.filter_map(Result::ok) {
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                names.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    if !names.iter().any(|name| name == "default") {
        names.insert(0, "default".to_owned());
    }
    names.sort();
    names.dedup();
    names
}

fn update_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let profile = match profile_err(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match rest {
        "/update" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            match spawn_action(&profile, "hermes-update", &["update"]) {
                Ok(Some(pid)) => {
                    let action_id = crate::web_common::random_hex(16);
                    let _ = record_action_output(
                        &profile,
                        "hermes-update",
                        &format!("=== hermes-update started {} {action_id} ===\n", now_secs()),
                        0,
                    );
                    Response::json(
                        200,
                        &json!({"ok": true, "pid": pid, "name": "hermes-update", "action_id": action_id}),
                    )
                }
                Ok(None) => detail(
                    503,
                    "Hermes CLI is not installed or configured for this profile.",
                ),
                Err(error) => detail(500, error),
            }
        }
        "/update/cancel" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            detail(409, "No running update to force-stop.")
        }
        "/update/check" => {
            if let Err(response) = crate::web_common::require_method(request, &["GET", "POST"]) {
                return response;
            }
            let current = crate::operations::build_version();
            Response::json(
                200,
                &json!({
                    "install_method": "standalone",
                    "current_version": current,
                    "version": current,
                    "latest_version": current,
                    "behind": 0,
                    "update_available": false,
                    "applyable": false,
                    "can_apply": false,
                    "channel_selectable": false,
                    "channel": "stable",
                    "update_command": null,
                    "message": "Hermex updates are delivered by the Hermex desktop release installer; this backend build is current.",
                    "commits_behind": 0,
                    "commits": [],
                }),
            )
        }
        "/update/active-work" => {
            if let Err(response) = crate::web_common::require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"active_work": [], "count": 0}))
        }
        "/update/channel" => {
            if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let channel = body
                .get("channel")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if !matches!(channel.as_str(), "stable" | "canary" | "main") {
                return detail(400, "Update channel must be stable, canary, or main.");
            }
            detail(409, "Update channels only apply to git source installs.")
        }
        _ => detail(404, "not found"),
    }
}

fn gateway_lifecycle(request: &Request, home: &ProfileHome, path: &str) -> Response {
    if let Err(response) = crate::web_common::require_method(request, &["POST"]) {
        return response;
    }
    let profile = match profile_err(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let verb = &path["/api/gateway/".len()..];
    let name = format!("gateway-{verb}");
    let mut args: Vec<&str> = vec!["gateway", verb];
    if verb == "restart" {
        args.push("--interrupt");
    } else if verb == "stop"
        && request
            .query_param("interrupt")
            .is_some_and(|value| matches!(value, "true" | "1" | "yes"))
    {
        args.push("--interrupt");
    }
    match spawn_action(&profile, &name, &args) {
        Ok(Some(pid)) => Response::json(200, &json!({"ok": true, "pid": pid, "name": name})),
        Ok(None) => detail(
            503,
            "Hermes CLI is not installed or configured for this profile.",
        ),
        Err(error) => detail(500, error),
    }
}

#[allow(dead_code)]
fn _clean(_: PathBuf) {
    let _ = Component::RootDir;
    let _ = Map::new();
}
