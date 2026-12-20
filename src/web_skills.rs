//! Skill editor, enable/lock flags and skills-hub routes beyond the `/api/skills` list.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_set, detail, json_body, profile_for, read_json_file, require_method,
    write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

fn skills_root(home: &ProfileHome) -> PathBuf {
    home.home.join("skills")
}

/// Locate `<skills_root>/**/<name>/SKILL.md` (catalog directories nest by category).
fn find_skill_dir(home: &ProfileHome, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return None;
    }
    let root = skills_root(home);
    fn walk(dir: &Path, name: &str, depth: usize, out: &mut Option<PathBuf>) {
        if out.is_some() || depth > 3 {
            return;
        }
        if dir.file_name().and_then(|v| v.to_str()) == Some(name) && dir.join("SKILL.md").is_file()
        {
            *out = Some(dir.to_path_buf());
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            if path.is_dir() {
                let file_name = path.file_name().and_then(|v| v.to_str()).unwrap_or("");
                if file_name.starts_with('.') {
                    continue;
                }
                walk(&path, name, depth + 1, out);
            }
        }
    }
    let mut found = None;
    if root.is_dir() {
        walk(&root, name, 1, &mut found);
    }
    found
}

fn usage_path(home: &ProfileHome) -> PathBuf {
    skills_root(home).join(".usage.json")
}

fn set_usage_flag(
    home: &ProfileHome,
    dir_name: &str,
    field: &str,
    value: bool,
) -> Result<(), String> {
    let path = usage_path(home);
    let mut doc = read_json_file(&path).unwrap_or_else(|| json!({}));
    if !doc.is_object() {
        doc = json!({});
    }
    let object = doc.as_object_mut().expect("object");
    let entry = object
        .entry(dir_name.to_owned())
        .or_insert_with(|| json!({}));
    if !entry.is_object() {
        *entry = json!({});
    }
    entry
        .as_object_mut()
        .expect("object")
        .insert(field.to_owned(), json!(value));
    write_json_file(&path, &doc)
}

fn disabled_names(home: &ProfileHome) -> Vec<String> {
    config_file(home)
        .get("skills")
        .and_then(|skills| skills.get("disabled"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path == "/api/skills/hub" || path.starts_with("/api/skills/hub/") {
        return Some(hub_route(request, home));
    }
    match path {
        "/api/skills/content" => Some(content_route(request, home)),
        "/api/skills/lock" => Some(lock_route(request, home)),
        "/api/skills/toggle" => Some(toggle_route(request, home)),
        "/api/skills" => {
            if request.method == "POST" {
                Some(create_skill(request, home))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn content_route(request: &Request, home: &ProfileHome) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let Some(name) = request.query_param("name").filter(|v| !v.is_empty()) else {
                return detail(400, "name is required");
            };
            let Some(dir) = find_skill_dir(&profile, name) else {
                return detail(404, format!("Skill '{name}' not found."));
            };
            let skill_md = dir.join("SKILL.md");
            match fs::read_to_string(&skill_md) {
                Ok(content) => Response::json(
                    200,
                    &json!({
                        "name": name,
                        "content": content.trim_start_matches('\u{feff}'),
                        "path": skill_md.to_string_lossy(),
                    }),
                ),
                Err(_) => detail(404, format!("Skill '{name}' has no SKILL.md.")),
            }
        }
        "PUT" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(name) = body.get("name").and_then(Value::as_str) else {
                return detail(400, "name is required");
            };
            let Some(content) = body.get("content").and_then(Value::as_str) else {
                return detail(400, "content is required");
            };
            let Some(dir) = find_skill_dir(&profile, name) else {
                return detail(404, format!("Skill '{name}' not found."));
            };
            let skill_md = dir.join("SKILL.md");
            match crate::web_common::atomic_write_text(&skill_md, content) {
                Ok(()) => Response::json(
                    200,
                    &json!({
                        "success": true,
                        "ok": true,
                        "name": name,
                        "path": skill_md.to_string_lossy(),
                        "message": format!("Updated skill '{name}'."),
                    }),
                ),
                Err(error) => detail(500, error),
            }
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn lock_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["PUT", "POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body.get("name").and_then(Value::as_str) else {
        return detail(400, "name is required");
    };
    let Some(locked) = body.get("locked").and_then(Value::as_bool) else {
        return detail(400, "locked is required");
    };
    let Some(dir) = find_skill_dir(&profile, name) else {
        return detail(404, format!("Skill '{name}' not found."));
    };
    let dir_name = dir
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(name)
        .to_owned();
    match set_usage_flag(&profile, &dir_name, "locked", locked) {
        Ok(()) => Response::json(200, &json!({"ok": true, "name": name, "locked": locked})),
        Err(error) => detail(
            500,
            format!("Could not lock '{dir_name}': skills/.usage.json is damaged or not writable: {error}"),
        ),
    }
}

fn toggle_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["PUT", "POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body.get("name").and_then(Value::as_str) else {
        return detail(400, "name is required");
    };
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return detail(400, "enabled is required");
    };
    let mut disabled = disabled_names(&profile);
    if enabled {
        disabled.retain(|item| item != name);
    } else if !disabled.iter().any(|item| item == name) {
        disabled.push(name.to_owned());
        disabled.sort();
    }
    match config_set(&profile, "skills.disabled", json!(disabled)) {
        Ok(()) => Response::json(200, &json!({"ok": true, "name": name, "enabled": enabled})),
        Err(error) => detail(500, error),
    }
}

fn create_skill(request: &Request, home: &ProfileHome) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body.get("name").and_then(Value::as_str).map(str::trim) else {
        return detail(400, "name is required");
    };
    if name.is_empty()
        || name.len() > 64
        || !name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
    {
        return detail(400, "Invalid skill name.");
    }
    let Some(content) = body.get("content").and_then(Value::as_str) else {
        return detail(400, "content is required");
    };
    if content.trim().is_empty() {
        return detail(400, "content is required");
    }
    let category = body
        .get("category")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.is_empty()
                && value
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_'))
        });
    if find_skill_dir(&profile, name).is_some() {
        return detail(400, format!("Skill '{name}' already exists."));
    }
    let parent = match category {
        Some(category) => skills_root(&profile).join(category),
        None => skills_root(&profile),
    };
    let dir = parent.join(name);
    let skill_md = dir.join("SKILL.md");
    if let Err(error) = fs::create_dir_all(&dir) {
        return detail(500, error.to_string());
    }
    if let Err(error) = crate::web_common::atomic_write_text(&skill_md, content) {
        return detail(500, error);
    }
    Response::json(
        200,
        &json!({
            "success": true,
            "ok": true,
            "name": name,
            "path": skill_md.to_string_lossy(),
            "message": format!("Created skill '{name}'."),
        }),
    )
}

fn hub_route(request: &Request, home: &ProfileHome) -> Response {
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let rest = request
        .path
        .strip_prefix("/api/skills/hub")
        .unwrap_or("")
        .trim_start_matches('/');
    match rest {
        "sources" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({
                    "sources": [
                        {"id": "hermes-index", "label": "Hermes Index", "available": false, "searchable": false},
                        {"id": "github", "label": "GitHub", "available": false, "rate_limited": false, "searchable": false},
                    ],
                    "index_available": false,
                    "featured": [],
                    "installed": installed_hub_skills(&profile),
                }),
            )
        }
        "official" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"skills": []}))
        }
        "updates" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"updates": []}))
        }
        "search" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let _query = request
                .query_param("q")
                .or_else(|| request.query_param("query"));
            Response::json(
                200,
                &json!({
                    "results": [],
                    "source_counts": {},
                    "timed_out": [],
                    "installed": installed_hub_skills(&profile),
                }),
            )
        }
        "preview" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let identifier = request.query_param("identifier").unwrap_or("");
            if identifier.is_empty() {
                return detail(400, "identifier is required");
            }
            detail(
                404,
                format!("Skill '{identifier}' not found in any hub source."),
            )
        }
        "scan" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let identifier = request.query_param("identifier").unwrap_or("");
            if identifier.is_empty() {
                return detail(400, "identifier is required");
            }
            detail(
                404,
                format!("Skill '{identifier}' not found in any hub source."),
            )
        }
        "install" | "uninstall" | "update" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            if rest != "update" {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                if rest == "install"
                    && body
                        .get("identifier")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                {
                    return detail(400, "identifier is required");
                }
                if rest == "uninstall"
                    && body
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                {
                    return detail(400, "name is required");
                }
            }
            let action_name = match rest {
                "install" => "skills-install",
                "uninstall" => "skills-uninstall",
                _ => "skills-update",
            };
            match crate::web_common::spawn_action(&profile, action_name, &["skills", rest]) {
                Ok(Some(pid)) => {
                    Response::json(200, &json!({"ok": true, "pid": pid, "name": action_name}))
                }
                Ok(None) => detail(
                    503,
                    format!(
                        "Failed to {} skill: the Hermes CLI is not installed or configured for this profile.",
                        rest
                    ),
                ),
                Err(error) => detail(500, error),
            }
        }
        _ => detail(404, "not found"),
    }
}

fn installed_hub_skills(home: &ProfileHome) -> Value {
    let root = skills_root(home);
    let mut installed = serde_json::Map::new();
    let Ok(entries) = fs::read_dir(&root) else {
        return Value::Object(installed);
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|v| v.to_str()) else {
            continue;
        };
        if name.starts_with('.') || !path.join("SKILL.md").is_file() {
            continue;
        }
        installed.insert(
            name.to_owned(),
            json!({"name": name, "trust_level": null, "scan_verdict": null}),
        );
    }
    Value::Object(installed)
}
