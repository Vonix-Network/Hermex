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

fn profile_for_body(
    home: &ProfileHome,
    request: &Request,
    body: &Value,
) -> Result<ProfileHome, Response> {
    if let Some(name) = body
        .get("profile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        return home
            .for_name(name)
            .map_err(|_| detail(404, format!("Profile '{name}' not found")));
    }
    profile_for(home, request)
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
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let profile = match profile_for(home, request) {
                Ok(profile) => profile,
                Err(response) => return response,
            };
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
            let profile = match profile_for_body(home, request, &body) {
                Ok(profile) => profile,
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
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match profile_for_body(home, request, &body) {
        Ok(profile) => profile,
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
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match profile_for_body(home, request, &body) {
        Ok(profile) => profile,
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
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let profile = match profile_for_body(home, request, &body) {
        Ok(profile) => profile,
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
            let sources = vec![
                json!({"id": "official", "label": "Official catalog", "searchable": true}),
                json!({"id": "hermes-index", "label": "Hermes Index", "available": false, "searchable": true}),
                json!({"id": "skills-sh", "label": "skills.sh", "searchable": true}),
                json!({"id": "well-known", "label": "Well-Known", "searchable": true}),
                json!({"id": "url", "label": "Direct URL", "searchable": true}),
                json!({"id": "github", "label": "GitHub", "rate_limited": false, "searchable": true}),
                json!({"id": "clawhub", "label": "ClawHub", "searchable": true}),
                json!({"id": "lobehub", "label": "LobeHub", "searchable": true}),
                json!({"id": "browse-sh", "label": "browse.sh", "searchable": true}),
            ];
            Response::json(
                200,
                &json!({
                    "sources": sources,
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
            let installed = installed_hub_skills(&profile);
            let skills: Vec<Value> = official_catalog(&profile)
                .into_iter()
                .map(|entry| {
                    let is_installed = installed
                        .as_object()
                        .is_some_and(|map| map.contains_key(&entry.identifier));
                    json!({
                        "name": entry.name,
                        "description": entry.description,
                        "source": "official",
                        "identifier": entry.identifier,
                        "trust_level": entry.trust_level,
                        "repo": entry.repo,
                        "tags": entry.tags,
                        "category": entry.category,
                        "installed": is_installed,
                    })
                })
                .collect();
            Response::json(200, &json!({"skills": skills}))
        }
        "updates" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"updates": hub_updates(&profile)}))
        }
        "search" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let query = request
                .query_param("q")
                .or_else(|| request.query_param("query"))
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let limit = request
                .query_param("limit")
                .and_then(|raw| raw.parse::<usize>().ok())
                .unwrap_or(20)
                .clamp(1, 50);
            let source = request.query_param("source").unwrap_or("all");
            if query.is_empty() {
                return Response::json(
                    200,
                    &json!({
                        "results": [],
                        "source_counts": {},
                        "timed_out": [],
                        "installed": {},
                    }),
                );
            }
            if !matches!(source, "all" | "official") {
                return Response::json(
                    200,
                    &json!({
                        "results": [],
                        "source_counts": {},
                        "timed_out": [],
                        "installed": installed_hub_skills(&profile),
                    }),
                );
            }
            let terms: Vec<&str> = query.split_whitespace().collect();
            let mut results = Vec::new();
            for entry in official_catalog(&profile) {
                let haystack = format!(
                    "{} {} {} {} {}",
                    entry.name,
                    entry.description,
                    entry.identifier,
                    entry.category,
                    entry.tags.join(" ")
                )
                .to_ascii_lowercase();
                if !terms.iter().all(|term| haystack.contains(term)) {
                    continue;
                }
                results.push(json!({
                    "name": entry.name,
                    "description": entry.description,
                    "source": "official",
                    "identifier": entry.identifier,
                    "trust_level": entry.trust_level,
                    "repo": entry.repo,
                    "tags": entry.tags,
                }));
                if results.len() >= limit {
                    break;
                }
            }
            let count = results.len();
            Response::json(
                200,
                &json!({
                    "results": results,
                    "source_counts": if count > 0 { json!({"official": count}) } else { json!({}) },
                    "timed_out": [],
                    "installed": installed_hub_skills(&profile),
                }),
            )
        }
        "preview" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let identifier = request.query_param("identifier").unwrap_or("").trim();
            if identifier.is_empty() {
                return detail(400, "identifier is required");
            }
            let Some(entry) = resolve_official(&profile, identifier) else {
                return detail(404, format!("Skill not found: {identifier}"));
            };
            let files = read_bundle_files(&entry.dir);
            let skill_md = files.get("SKILL.md").cloned().unwrap_or_default();
            Response::json(
                200,
                &json!({
                    "name": entry.name,
                    "description": entry.description,
                    "source": "official",
                    "identifier": entry.identifier,
                    "trust_level": entry.trust_level,
                    "repo": entry.repo,
                    "tags": entry.tags,
                    "skill_md": skill_md,
                    "files": files.keys().cloned().collect::<Vec<_>>(),
                }),
            )
        }
        "scan" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let identifier = request.query_param("identifier").unwrap_or("").trim();
            if identifier.is_empty() {
                return detail(400, "identifier is required");
            }
            let Some(entry) = resolve_official(&profile, identifier) else {
                return detail(404, format!("Skill not found: {identifier}"));
            };
            let result = match crate::skills_guard::scan_skill(&entry.dir, "official", None) {
                Ok(result) => result,
                Err(error) => return detail(502, format!("Hub scan failed: {error}")),
            };
            let (allowed, reason) = crate::skills_guard::should_allow_install(&result, false);
            let findings: Vec<Value> = result
                .findings
                .iter()
                .map(|finding| {
                    json!({
                        "severity": finding.severity,
                        "category": finding.category,
                        "file": finding.file,
                        "line": finding.line,
                        "description": finding.description,
                    })
                })
                .collect();
            let mut counts = serde_json::Map::new();
            for severity in ["critical", "high", "medium", "low"] {
                let count = result
                    .findings
                    .iter()
                    .filter(|finding| finding.severity == severity)
                    .count();
                counts.insert(severity.to_owned(), json!(count));
            }
            let policy = if allowed == Some(true) {
                "allow"
            } else if allowed.is_none() {
                "ask"
            } else {
                "block"
            };
            Response::json(
                200,
                &json!({
                    "name": result.skill_name,
                    "identifier": identifier,
                    "source": result.source,
                    "trust_level": result.trust_level,
                    "verdict": result.verdict,
                    "summary": result.summary,
                    "policy": policy,
                    "policy_reason": reason,
                    "findings": findings,
                    "severity_counts": Value::Object(counts),
                    "tier1": Value::Null,
                }),
            )
        }
        "install" | "uninstall" | "update" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let mut target = profile;
            let mut args = vec!["skills".to_owned()];
            let action_name = match rest {
                "install" | "uninstall" => {
                    let body = match json_body(request) {
                        Ok(body) => body,
                        Err(response) => return response,
                    };
                    if let Some(name) = body.get("profile").and_then(Value::as_str) {
                        if !name.trim().is_empty() && name.trim() != target.name {
                            match home.for_name(name.trim()) {
                                Ok(selected) => target = selected,
                                Err(_) => return detail(404, "Profile not found"),
                            }
                        }
                    }
                    if rest == "install" {
                        let identifier = body
                            .get("identifier")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        if identifier.is_empty() {
                            return detail(400, "identifier is required");
                        }
                        args.extend([
                            "install".to_owned(),
                            identifier.to_owned(),
                            "--yes".to_owned(),
                        ]);
                        "skills-install"
                    } else {
                        let name = body
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .unwrap_or("");
                        if name.is_empty() {
                            return detail(400, "name is required");
                        }
                        args.extend(["uninstall".to_owned(), name.to_owned(), "--yes".to_owned()]);
                        "skills-uninstall"
                    }
                }
                _ => {
                    let body = match json_body(request) {
                        Ok(body) => body,
                        Err(response) => return response,
                    };
                    if let Some(name) = body.get("profile").and_then(Value::as_str) {
                        if !name.trim().is_empty() && name.trim() != target.name {
                            match home.for_name(name.trim()) {
                                Ok(selected) => target = selected,
                                Err(_) => return detail(404, "Profile not found"),
                            }
                        }
                    }
                    args.push("update".to_owned());
                    "skills-update"
                }
            };
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match crate::web_common::spawn_action(&target, action_name, &arg_refs) {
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

struct OfficialEntry {
    name: String,
    description: String,
    identifier: String,
    trust_level: String,
    repo: String,
    tags: Vec<String>,
    category: String,
    dir: PathBuf,
    rel: String,
}

fn installed_hub_skills(home: &ProfileHome) -> Value {
    let skills_dir = skills_root(home);
    let mut installed = serde_json::Map::new();
    let Some(lock) = crate::skills_sync_optional::load_hub_lock_lenient(&skills_dir) else {
        return Value::Object(installed);
    };
    for (name, entry) in lock.installed {
        let key = entry
            .identifier
            .clone()
            .filter(|identifier| !identifier.is_empty())
            .unwrap_or_else(|| name.clone());
        installed.insert(
            key,
            json!({
                "name": name,
                "trust_level": entry.trust_level,
                "scan_verdict": entry.scan_verdict,
            }),
        );
        if matches!(entry.source, crate::skills_hub::Source::ClawHub { .. }) {
            if let Some(identifier) = entry.identifier.as_deref() {
                let slug = identifier
                    .trim_start_matches('@')
                    .rsplit('/')
                    .next()
                    .unwrap_or(identifier);
                let alias = (!slug.is_empty()).then(|| format!("clawhub/{slug}"));
                if let Some(alias) = alias.filter(|alias| alias != &identifier) {
                    installed.entry(alias).or_insert_with(|| {
                        json!({
                            "name": name,
                            "trust_level": entry.trust_level,
                            "scan_verdict": entry.scan_verdict,
                        })
                    });
                }
            }
        }
    }
    Value::Object(installed)
}

fn optional_skills_dir(home: &ProfileHome) -> Option<PathBuf> {
    for key in ["HERMES_OPTIONAL_SKILLS", "HERMEX_OPTIONAL_SKILLS"] {
        if let Ok(value) = std::env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_dir() {
                return Some(path);
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(parent) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        candidates.push(parent.join("optional-skills"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("optional-skills"));
    candidates.push(home.home.join("optional-skills"));
    candidates.push(home.root.join("optional-skills"));
    candidates.into_iter().find(|path| path.is_dir())
}

fn parse_frontmatter(text: &str) -> serde_json::Map<String, Value> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---") else {
        return serde_json::Map::new();
    };
    let rest = rest
        .strip_prefix('\r')
        .unwrap_or(rest)
        .strip_prefix('\n')
        .unwrap_or(rest);
    let Some(end) = rest.find("\n---").or_else(|| rest.find("\r\n---")) else {
        return serde_json::Map::new();
    };
    let block = &rest[..end];
    if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(block) {
        if let Ok(Value::Object(map)) = serde_json::to_value(yaml) {
            return map;
        }
    }
    let mut map = serde_json::Map::new();
    for line in block.lines() {
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim();
            if !key.is_empty() && !key.contains(' ') {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                map.insert(key.to_owned(), json!(value));
            }
        }
    }
    map
}

fn official_entry(src: &Path, rel: String) -> Option<OfficialEntry> {
    let skill_md = fs::read_to_string(src.join("SKILL.md")).ok()?;
    let front = parse_frontmatter(&skill_md);
    let folder = src
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("")
        .to_owned();
    let name = front
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(&folder)
        .to_owned();
    let description = front
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let tags: Vec<String> = front
        .get("tags")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let upstream_repo = front
        .get("metadata")
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(|hermes| hermes.get("upstream"))
        .and_then(|upstream| upstream.get("repo"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let trust_level = if upstream_repo.is_some() {
        "trusted"
    } else {
        "builtin"
    };
    let repo = upstream_repo.unwrap_or_else(|| "NousResearch/hermes-agent".to_owned());
    let category = if rel.contains('/') {
        rel.split('/').next().unwrap_or("general").to_owned()
    } else {
        "general".to_owned()
    };
    Some(OfficialEntry {
        name,
        description,
        identifier: format!("official/{rel}"),
        trust_level: trust_level.to_owned(),
        repo,
        tags,
        category,
        dir: src.to_path_buf(),
        rel,
    })
}

fn official_catalog(home: &ProfileHome) -> Vec<OfficialEntry> {
    let Some(root) = optional_skills_dir(home) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    for (_skill_md, src, rel) in crate::skills_sync_optional::iter_optional_skills(&root) {
        if let Some(entry) = official_entry(&src, rel) {
            entries.push(entry);
        }
    }
    entries
}

fn resolve_official(home: &ProfileHome, identifier: &str) -> Option<OfficialEntry> {
    let rel = identifier.strip_prefix("official/").unwrap_or(identifier);
    let wanted_name = rel.rsplit('/').next().unwrap_or(rel);
    let entries = official_catalog(home);
    entries
        .iter()
        .position(|entry| {
            entry.rel == rel
                || entry.name == identifier
                || entry.name == rel
                || entry.name == wanted_name
                || entry.dir.file_name().and_then(|name| name.to_str()) == Some(wanted_name)
        })
        .map(|index| {
            let mut entry = entries.into_iter().nth(index).expect("index");
            entry.identifier = format!("official/{}", entry.rel);
            entry
        })
}

fn hub_updates(home: &ProfileHome) -> Vec<Value> {
    let skills_dir = skills_root(home);
    let Some(lock) = crate::skills_sync_optional::load_hub_lock_lenient(&skills_dir) else {
        return Vec::new();
    };
    let mut updates = Vec::new();
    for (name, entry) in lock.installed {
        if !matches!(entry.source, crate::skills_hub::Source::Official) {
            continue;
        }
        let identifier = entry.identifier.clone().unwrap_or_default();
        if !identifier.starts_with("official/") {
            continue;
        }
        let Some(local) = resolve_official(home, &identifier) else {
            continue;
        };
        let current = entry.content_hash.clone().unwrap_or_default();
        let latest = crate::skills_guard::content_hash(&local.dir)
            .unwrap_or_else(|_| crate::skills_sync::dir_hash(&local.dir));
        if !current.is_empty() && current != latest {
            updates.push(json!({
                "name": name,
                "identifier": identifier,
                "source": "official",
            }));
        }
    }
    updates
}

fn read_bundle_files(root: &Path) -> std::collections::BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, String>) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                walk(root, &path, out);
            } else if meta.is_file() {
                let Ok(rel) = path.strip_prefix(root) else {
                    continue;
                };
                let rel = rel.to_string_lossy().replace('\\', "/");
                let bytes = fs::read(&path).unwrap_or_default();
                let content =
                    String::from_utf8(bytes).unwrap_or_else(|_| "(binary file)".to_owned());
                out.insert(rel, content);
            }
        }
    }
    let mut files = std::collections::BTreeMap::new();
    walk(root, root, &mut files);
    files
}
