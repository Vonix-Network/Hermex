//! Browser file helpers (mkdir/stream/ticket), local auth identity, chat workspaces
//! and Hermex Router's disabled legacy-Nous handoff notice. Also 404/400 guards for prefix artifacts.

use crate::home::ProfileHome;
use crate::web_common::{detail, json_body, random_hex, require_method};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    match path {
        "/api/auth/me" => Some(auth_me(request)),
        "/api/chat/workspaces" => Some(workspaces(request, home)),
        "/api/files/mkdir" => Some(mkdir(request, home)),
        "/api/files/stream" | "/api/files/download" => Some(stream(request, home)),
        "/api/files/ticket" => Some(ticket(request)),
        "/api/providers/oauth/nous/handoff" => Some(handoff(request)),
        _ => None,
    }
}

fn auth_me(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(
        200,
        &json!({
            "user_id": "local",
            "email": "",
            "display_name": "Local",
            "org_id": "",
            "provider": "loopback",
            "expires_at": 0,
        }),
    )
}

fn workspaces(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let user_home =
        std::env::var("HOME").unwrap_or_else(|_| home.home.to_string_lossy().to_string());
    Response::json(
        200,
        &json!({
            "projects": [],
            "repos": [],
            "default_cwd": home.home.to_string_lossy(),
            "home": user_home,
            "scan_enabled": false,
        }),
    )
}

fn safe_join(root: &Path, raw: &str) -> Result<PathBuf, Response> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(detail(400, "path is required"));
    }
    let candidate = Path::new(trimmed);
    let relative = if candidate.is_absolute() {
        candidate
            .strip_prefix(root)
            .map_err(|_| detail(403, "Path is outside the managed workspace"))?
            .to_path_buf()
    } else {
        candidate.to_path_buf()
    };
    if relative.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(detail(403, "Path is outside the managed workspace"));
    }
    Ok(root.join(relative))
}

fn managed_root(home: &ProfileHome) -> PathBuf {
    let root = home.home.join("files");
    let _ = fs::create_dir_all(&root);
    root
}

fn mkdir(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let raw = body.get("path").and_then(Value::as_str).unwrap_or("");
    let root = managed_root(home);
    let target = match safe_join(&root, raw) {
        Ok(target) => target,
        Err(response) => return response,
    };
    if target.exists() && !target.is_dir() {
        return detail(409, "A file already exists at that path");
    }
    if let Err(error) = fs::create_dir_all(&target) {
        return detail(500, format!("Could not create directory: {error}"));
    }
    Response::json(
        200,
        &json!({"ok": true, "path": target.to_string_lossy(), "name": target.file_name().map(|n| n.to_string_lossy().to_string())}),
    )
}

fn ticket(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let path = body
        .get("path")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if path.is_empty() {
        return detail(422, "path is required");
    }
    Response::json(200, &json!({"ticket": format!("file.{}", random_hex(24))}))
        .header("cache-control", "no-store")
}

fn mime_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" | "oga" => "audio/ogg",
        "m4a" => "audio/mp4",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        _ => "application/octet-stream",
    }
}

fn stream(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET", "HEAD"]) {
        return response;
    }
    let raw = request.query_param("path").unwrap_or("");
    let root = managed_root(home);
    let target = match safe_join(&root, raw) {
        Ok(target) => target,
        Err(response) => return response,
    };
    if !target.is_file() {
        return detail(404, "File not found");
    }
    let Ok(bytes) = fs::read(&target) else {
        return detail(404, "File not found");
    };
    let content_type = mime_for(&target);
    if request.method == "HEAD" {
        return Response::json(200, &json!({})).header("content-type", content_type);
    }
    Response::bytes(200, content_type, bytes)
}

fn handoff(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    // Local Nous Portal support is removed; Hermex Router is coming soon.
    detail(
        410,
        "Local Nous Portal support has been removed. Hermex Router is coming soon; connect to a remote Hermes instance for Nous Portal.",
    )
}
