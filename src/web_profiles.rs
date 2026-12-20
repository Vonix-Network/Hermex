//! Profile lifecycle routes: active selection, metadata, soul, setup command, export/import and
//! desktop overlays. Resolution and archive work reuse `profile_lifecycle`.

use crate::home::ProfileHome;
use crate::profile_lifecycle;
use crate::web_common::{
    detail, json_body, random_hex, read_json_file, require_method, write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

fn resolve(root: &ProfileHome, name: &str) -> Result<ProfileHome, Response> {
    let name = name.trim();
    if name.is_empty() {
        return Err(detail(404, "Profile not found"));
    }
    let profile = root
        .for_name(name)
        .map_err(|_| detail(404, format!("Profile '{name}' not found")))?;
    if !profile.home.is_dir() && name != "default" {
        return Err(detail(404, format!("Profile '{name}' not found")));
    }
    Ok(profile)
}

fn meta_path(profile: &ProfileHome) -> PathBuf {
    profile.home.join("profile.yaml")
}

fn read_meta(profile: &ProfileHome) -> Value {
    let path = meta_path(profile);
    let Ok(text) = fs::read_to_string(&path) else {
        return json!({});
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return json!({});
    };
    serde_json::to_value(yaml).unwrap_or_else(|_| json!({}))
}

fn write_meta(profile: &ProfileHome, meta: &Value) -> Result<(), String> {
    let mut text = serde_yaml::to_string(meta).map_err(|error| error.to_string())?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    crate::web_common::atomic_write_text(&meta_path(profile), &text)
}

fn soul_content(profile: &ProfileHome) -> (String, bool) {
    let path = profile.soul_file();
    match fs::read_to_string(&path) {
        Ok(text) => (text.trim_start_matches('\u{feff}').to_owned(), true),
        Err(_) => (String::new(), false),
    }
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/profiles/") {
        return None;
    }
    let rest = &path["/api/profiles/".len()..];
    if rest.is_empty() || rest.starts_with("sessions") {
        return None;
    }
    Some(route(request, home, rest))
}

fn route(request: &Request, root: &ProfileHome, rest: &str) -> Response {
    if rest == "active" {
        return active(request, root);
    }
    if rest == "import" {
        return import(request, root);
    }
    if rest == "projects/tree" {
        return projects_tree(request);
    }
    let parts: Vec<&str> = rest.split('/').collect();
    let name = parts[0];
    if name.is_empty() || name.contains("..") {
        return detail(404, "Profile not found");
    }
    let profile = match resolve(root, name) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match parts.get(1).copied() {
        None => match request.method.as_str() {
            "GET" | "HEAD" => {
                let meta = read_meta(&profile);
                let (_, soul_exists) = soul_content(&profile);
                Response::json(
                    200,
                    &json!({
                        "name": profile.name,
                        "path": profile.home.to_string_lossy(),
                        "description": meta.get("description").cloned().unwrap_or_else(|| json!("")),
                        "description_auto": meta.get("description_auto").and_then(Value::as_bool).unwrap_or(false),
                        "display_name": meta.get("display_name").cloned().unwrap_or(Value::Null),
                        "soul_exists": soul_exists,
                    }),
                )
            }
            "PATCH" => rename(request, root, &profile),
            "DELETE" => delete(request, root, &profile),
            "PUT" => {
                // PUT `/api/profiles/{name}` supports updating description too.
                let Some(attr) = parts.get(1) else {
                    return detail(404, "not found");
                };
                let _ = attr;
                detail(405, "Method Not Allowed")
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("soul") => match request.method.as_str() {
            "GET" | "HEAD" => {
                let (content, exists) = soul_content(&profile);
                Response::json(200, &json!({"content": content, "exists": exists}))
            }
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(content) = body.get("content").and_then(Value::as_str) else {
                    return detail(400, "content is required");
                };
                match crate::web_common::atomic_write_text(&profile.soul_file(), content) {
                    Ok(()) => Response::json(200, &json!({"ok": true})),
                    Err(error) => detail(500, error),
                }
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("setup-command") => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({
                    "command": if profile.is_default() {
                        "hermes setup".to_owned()
                    } else {
                        format!("{} setup", profile.name)
                    }
                }),
            )
        }
        Some("description") => {
            if let Err(response) = require_method(request, &["PUT"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let text = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let mut meta = read_meta(&profile);
            if !meta.is_object() {
                meta = json!({});
            }
            let object = meta.as_object_mut().expect("object");
            object.insert("description".to_owned(), json!(text));
            object.insert("description_auto".to_owned(), json!(false));
            match write_meta(&profile, &meta) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "description": text, "description_auto": false}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("describe-auto") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let meta = read_meta(&profile);
            let description = meta
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Response::json(
                200,
                &json!({
                    "ok": false,
                    "reason": "Auto-description requires a configured auxiliary model.",
                    "description": description,
                    "description_auto": false,
                }),
            )
        }
        Some("model") => {
            if let Err(response) = require_method(request, &["PUT"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let provider = body
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if provider.is_empty() || model.is_empty() {
                return detail(400, "provider and model are required");
            }
            let mut config = crate::web_common::config_file(&profile);
            if !config.is_object() {
                config = json!({});
            }
            let object = config.as_object_mut().expect("object");
            let model_cfg = object.entry("model").or_insert_with(|| json!({}));
            if !model_cfg.is_object() {
                *model_cfg = json!({});
            }
            let model_obj = model_cfg.as_object_mut().expect("object");
            model_obj.insert("provider".to_owned(), json!(provider));
            model_obj.insert("default".to_owned(), json!(model));
            match crate::web_common::write_config_file(&profile, &config) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "provider": provider, "model": model}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("open-terminal") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let command = if profile.is_default() {
                "hermes setup".to_owned()
            } else {
                format!("{} setup", profile.name)
            };
            Response::json(
                200,
                &json!({"ok": false, "command": command, "detail": "Opening a terminal requires a desktop session."}),
            )
        }
        Some("export") => export_route(request, root, &profile, parts.get(2).copied()),
        Some("desktop-overlay") => match request.method.as_str() {
            "GET" | "HEAD" => {
                let path = profile.home.join("desktop.json");
                if !path.is_file() {
                    return Response::json(200, &json!({"exists": false, "desktop": null}));
                }
                match read_json_file(&path) {
                    Some(desktop) => Response::json(
                        200,
                        &json!({"exists": true, "desktop": desktop, "name": profile.name, "ok": true, "path": profile.home.to_string_lossy()}),
                    ),
                    None => detail(500, "desktop.json is unreadable"),
                }
            }
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let desktop = body.get("desktop").cloned().unwrap_or(body);
                match write_json_file(&profile.home.join("desktop.json"), &desktop) {
                    Ok(()) => Response::json(
                        200,
                        &json!({
                            "exists": true,
                            "desktop": desktop,
                            "name": profile.name,
                            "ok": true,
                            "path": profile.home.to_string_lossy(),
                        }),
                    ),
                    Err(error) => detail(500, error),
                }
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some(_) => detail(404, "not found"),
    }
}

fn active(request: &Request, root: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let active = root
                .active_profile()
                .ok()
                .flatten()
                .unwrap_or_else(|| "default".to_owned());
            Response::json(200, &json!({"name": active, "active": active}))
        }
        "POST" | "PUT" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(name) = body
                .get("name")
                .or_else(|| body.get("profile"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            else {
                return detail(400, "name is required");
            };
            let profile = match resolve(root, name) {
                Ok(profile) => profile,
                Err(response) => return response,
            };
            if profile.is_default() {
                let _ = fs::remove_file(root.root.join("active_profile"));
            } else {
                match crate::web_common::atomic_write_text(
                    &root.root.join("active_profile"),
                    &format!("{}\n", profile.name),
                ) {
                    Ok(()) => {}
                    Err(error) => return detail(500, error),
                }
            }
            Response::json(
                200,
                &json!({"ok": true, "name": profile.name, "active": profile.name}),
            )
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn rename(request: &Request, root: &ProfileHome, profile: &ProfileHome) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(new_name) = body
        .get("new_name")
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return detail(400, "new_name is required");
    };
    match profile_lifecycle::rename_profile(&root.root, &profile.name, new_name) {
        Ok(renamed) => Response::json(
            200,
            &json!({"ok": true, "name": renamed.name, "path": renamed.home.to_string_lossy()}),
        ),
        Err(error) => error_response(error),
    }
}

fn delete(request: &Request, root: &ProfileHome, profile: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["DELETE"]) {
        return response;
    }
    match profile_lifecycle::delete_profile(&root.root, &profile.name) {
        Ok(path) => Response::json(200, &json!({"ok": true, "path": path.to_string_lossy()})),
        Err(error) => error_response(error),
    }
}

fn error_response(error: crate::error::AppError) -> Response {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();
    let status = if lower.contains("not found") || lower.contains("unknown profile") {
        404
    } else if lower.contains("invalid")
        || lower.contains("cannot")
        || lower.contains("exists")
        || lower.contains("already")
    {
        400
    } else {
        500
    };
    detail(status, message)
}

fn export_route(
    request: &Request,
    root: &ProfileHome,
    profile: &ProfileHome,
    sub: Option<&str>,
) -> Response {
    if request.method != "POST" {
        return detail(405, "Method Not Allowed");
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let output = if sub == Some("download") {
        let dir = root.root.join("exports");
        if let Err(error) = fs::create_dir_all(&dir) {
            return detail(500, error.to_string());
        }
        dir.join(format!("{}-{}.tar.gz", profile.name, random_hex(4)))
    } else if let Some(output) = body
        .get("output")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        PathBuf::from(output)
    } else {
        match profile_lifecycle::default_export_path(root, &profile.name) {
            Ok(path) => path,
            Err(error) => return error_response(error),
        }
    };
    let archive = match profile_lifecycle::export_profile(root, &profile.name, &output) {
        Ok(path) => path,
        Err(error) => return error_response(error),
    };
    if sub == Some("download") {
        match fs::read(&archive) {
            Ok(bytes) => {
                let _ = fs::remove_file(&archive);
                Response::bytes(200, "application/gzip", bytes).header(
                    "content-disposition",
                    &format!(
                        "attachment; filename=\"{}\"",
                        archive
                            .file_name()
                            .and_then(|v| v.to_str())
                            .unwrap_or("profile.tar.gz")
                    ),
                )
            }
            Err(error) => detail(500, error.to_string()),
        }
    } else {
        Response::json(
            200,
            &json!({"ok": true, "archive": archive.to_string_lossy()}),
        )
    }
}

fn import(request: &Request, root: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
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
        .trim();
    if archive.is_empty() {
        return detail(400, "archive path is required");
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    match profile_lifecycle::import_profile(&root.root, Path::new(archive), name) {
        Ok(profile) => {
            let overlay_path = profile.home.join("desktop.json");
            let desktop = if overlay_path.is_file() {
                read_json_file(&overlay_path)
            } else {
                None
            };
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "name": profile.name,
                    "path": profile.home.to_string_lossy(),
                    "desktop": desktop,
                }),
            )
        }
        Err(error) => error_response(error),
    }
}

fn projects_tree(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(
        200,
        &json!({"projects": [], "active_id": null, "scoped_session_ids": [], "errors": []}),
    )
}
