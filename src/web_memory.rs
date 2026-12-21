//! Memory, memory-provider, curator and learning-graph routes.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_set, detail, json_body, profile_for, read_json_file, require_method,
    write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

const MEMORY_DELIMITER: &str = "\n§\n";

fn memories_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("memories")
}

fn active_provider(home: &ProfileHome) -> String {
    config_file(home)
        .get("memory")
        .and_then(|memory| memory.get("provider"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("builtin")
        .to_owned()
}

fn provider_names(home: &ProfileHome) -> Vec<String> {
    let bundled = home.root.join("plugins").join("memory");
    let user = home.root.join("memory-plugins");
    crate::memory_providers::list_memory_provider_names(&bundled, Some(&user), None)
}

fn provider_statuses(home: &ProfileHome) -> Vec<Value> {
    let active = active_provider(home);
    let mut providers = vec![json!({
        "name": "builtin",
        "description": "Built-in file-backed memory",
        "available": true,
        "configured": true,
        "status": "active",
    })];
    let names = provider_names(home);
    for name in names {
        if name == "builtin" {
            continue;
        }
        let configured = active == name;
        providers.push(json!({
            "name": name,
            "description": String::new(),
            "available": true,
            "configured": configured,
            "status": if configured { "active" } else { "available" },
        }));
    }
    providers
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|meta| meta.len()).unwrap_or(0)
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !path.starts_with("/api/memory")
        && !path.starts_with("/api/curator")
        && !path.starts_with("/api/learning/")
    {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    match path {
        "/api/memory" => Some(memory_status(request, &profile)),
        "/api/memory/provider" => Some(set_provider(request, &profile)),
        "/api/memory/reset" => Some(reset_memory(request, &profile)),
        "/api/curator" => Some(curator_status(request, &profile)),
        "/api/curator/paused" => Some(curator_paused(request, &profile)),
        "/api/curator/run" => Some(curator_run(request, &profile)),
        "/api/learning/graph" => Some(learning_graph_route(request, &profile)),
        "/api/learning/node" => Some(learning_node_route(request, &profile)),
        _ if path.starts_with("/api/memory/providers/") => {
            let rest = &path["/api/memory/providers/".len()..];
            Some(provider_subroute(request, &profile, rest))
        }
        _ => None,
    }
}

fn memory_status(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(
        200,
        &json!({
            "active": active_provider(home),
            "providers": provider_statuses(home),
            "builtin_files": {
                "memory": file_size(&memories_dir(home).join("MEMORY.md")),
                "user": file_size(&memories_dir(home).join("USER.md")),
            },
        }),
    )
}

fn set_provider(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["PUT", "POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if provider.is_empty() {
        return detail(400, "provider is required");
    }
    if provider != "builtin" {
        let names = provider_names(home);
        if !names.iter().any(|name| name == provider) {
            return detail(400, format!("Unknown memory provider: {provider}"));
        }
    }
    match config_set(home, "memory.provider", json!(provider)) {
        Ok(()) => Response::json(200, &json!({"ok": true, "active": provider})),
        Err(error) => detail(500, error),
    }
}

fn reset_memory(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let target = body
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_ascii_lowercase();
    if !matches!(target.as_str(), "all" | "memory" | "user") {
        return detail(400, "target must be all, memory, or user");
    }
    let dir = memories_dir(home);
    let files = [("MEMORY.md", "memory"), ("USER.md", "user")];
    let mut deleted: Vec<String> = Vec::new();
    for (fname, key) in files {
        if target == "all" || target == key {
            let path = dir.join(fname);
            if path.exists() {
                match fs::remove_file(&path) {
                    Ok(()) => deleted.push(fname.to_owned()),
                    Err(error) => return detail(500, format!("Could not delete {fname}: {error}")),
                }
            }
        }
    }
    Response::json(200, &json!({"ok": true, "deleted": deleted}))
}

fn provider_subroute(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    let name = parts.first().copied().unwrap_or("");
    if name.is_empty() || name.contains("..") {
        return detail(400, "Invalid memory provider name");
    }
    let known = name == "builtin" || provider_names(home).iter().any(|item| item == name);
    if !known {
        return detail(404, format!("Unknown memory provider '{name}'"));
    }
    match (parts.get(1).copied(), parts.get(2).copied()) {
        (Some("config"), None) => match request.method.as_str() {
            "GET" | "HEAD" => Response::json(
                200,
                &json!({"name": name, "label": name, "docs_url": "", "fields": []}),
            ),
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(values) = body.get("values").and_then(Value::as_object) else {
                    return detail(400, "values must be an object");
                };
                if values.is_empty() {
                    return Response::json(200, &json!({"ok": true}));
                }
                for (key, value) in values {
                    let dotted = format!("memory.providers.{name}.{key}");
                    if let Err(error) = config_set(home, &dotted, value.clone()) {
                        return detail(500, error);
                    }
                }
                Response::json(200, &json!({"ok": true, "active": name}))
            }
            _ => detail(405, "Method Not Allowed"),
        },
        (Some("oauth"), Some("start")) => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(
                501,
                format!(
                    "OAuth sign-in is not implemented for memory provider '{name}' in this build."
                ),
            )
        }
        (Some("oauth"), Some("status")) => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({
                    "ok": false,
                    "status": "unsupported",
                    "authorized": false,
                    "detail": format!("OAuth sign-in is not implemented for memory provider '{name}' in this build."),
                }),
            )
        }
        _ => detail(404, "not found"),
    }
}

fn curator_state_path(home: &ProfileHome) -> PathBuf {
    home.skills_dir().join(".curator_state")
}

fn curator_config_number(home: &ProfileHome, key: &str, default: f64) -> f64 {
    config_file(home)
        .get("curator")
        .and_then(|curator| curator.get(key))
        .and_then(Value::as_f64)
        .unwrap_or(default)
}

fn curator_status(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let state = read_json_file(&curator_state_path(home)).unwrap_or_else(|| json!({}));
    let enabled = config_file(home)
        .get("curator")
        .and_then(|curator| curator.get("enabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Response::json(
        200,
        &json!({
            "enabled": enabled,
            "paused": state.get("paused").and_then(Value::as_bool).unwrap_or(false),
            "interval_hours": curator_config_number(home, "interval_hours", 168.0),
            "last_run_at": state.get("last_run_at").cloned().unwrap_or(Value::Null),
            "min_idle_hours": curator_config_number(home, "min_idle_hours", 2.0),
            "stale_after_days": curator_config_number(home, "stale_after_days", 14.0),
            "archive_after_days": curator_config_number(home, "archive_after_days", 30.0),
        }),
    )
}

fn curator_paused(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["PUT", "POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(paused) = body.get("paused").and_then(Value::as_bool) else {
        return detail(400, "paused is required");
    };
    let path = curator_state_path(home);
    let mut state = read_json_file(&path).unwrap_or_else(|| json!({}));
    if !state.is_object() {
        state = json!({});
    }
    state
        .as_object_mut()
        .expect("object")
        .insert("paused".to_owned(), json!(paused));
    match write_json_file(&path, &state) {
        Ok(()) => Response::json(200, &json!({"ok": true, "paused": paused})),
        Err(error) => detail(500, error),
    }
}

fn curator_run(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    match crate::web_common::spawn_action(home, "curator-run", &["curator", "run"]) {
        Ok(Some(pid)) => {
            Response::json(200, &json!({"ok": true, "pid": pid, "name": "curator-run"}))
        }
        Ok(None) => detail(503, "Curator run requires the Hermes CLI."),
        Err(error) => detail(500, error),
    }
}

// ── Learning graph ──────────────────────────────────────────────────────────

struct MemoryEntry {
    source: String,
    timestamp: String,
    title: String,
    body: String,
    chunk: String,
    fingerprint: String,
    index: usize,
}

fn parse_memory_entries(home: &ProfileHome, source: &str, file_name: &str) -> Vec<MemoryEntry> {
    let path = memories_dir(home).join(file_name);
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let mut entries = Vec::new();
    let mut global_index = 0usize;
    for chunk in text.split(MEMORY_DELIMITER) {
        let trimmed = chunk.trim();
        if trimmed.is_empty() {
            continue;
        }
        let fingerprint = hex_prefix(&sha256_hex(trimmed.as_bytes()), 12);
        let first_line = trimmed.lines().next().unwrap_or("").trim();
        let cleaned = first_line.strip_prefix('#').unwrap_or(first_line).trim();
        let title = if cleaned.chars().count() > 80 {
            format!("{}…", cleaned.chars().take(80).collect::<String>())
        } else {
            cleaned.to_owned()
        };
        let timestamp = trimmed
            .lines()
            .find_map(|line| {
                let line = line.trim();
                line.strip_prefix("[")
                    .and_then(|rest| rest.split(']').next())
                    .filter(|value| value.contains('T') || value.contains('-'))
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        entries.push(MemoryEntry {
            source: source.to_owned(),
            timestamp,
            title,
            body: trimmed.chars().take(1200).collect(),
            chunk: trimmed.to_owned(),
            fingerprint: fingerprint.clone(),
            index: global_index,
        });
        global_index += 1;
    }
    let _ = &mut entries;
    entries
}

fn memory_node_id(entry: &MemoryEntry) -> String {
    format!(
        "memory:{}:{}:{}",
        entry.source, entry.index, entry.fingerprint
    )
}

fn all_memory_entries(home: &ProfileHome) -> Vec<MemoryEntry> {
    let mut out = parse_memory_entries(home, "memory", "MEMORY.md");
    out.extend(parse_memory_entries(home, "profile", "USER.md"));
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn hex_prefix(text: &str, len: usize) -> String {
    text.chars().take(len).collect()
}

struct SkillEntry {
    name: String,
    title: String,
    category: String,
    created_by: String,
    use_count: u64,
    pinned: bool,
    related: Vec<String>,
    content: String,
}

fn discover_skill_entries(home: &ProfileHome) -> Vec<SkillEntry> {
    let root = home.skills_dir();
    let mut out = Vec::new();
    fn walk(dir: &Path, depth: usize, out: &mut Vec<SkillEntry>) {
        if depth > 3 {
            return;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let name = path
                .file_name()
                .and_then(|v| v.to_str())
                .unwrap_or("")
                .to_owned();
            if name.starts_with('.') || name == "archived" {
                continue;
            }
            let skill_md = path.join("SKILL.md");
            if skill_md.is_file() {
                let content = fs::read_to_string(&skill_md).unwrap_or_default();
                let frontmatter = content
                    .strip_prefix("---")
                    .and_then(|rest| rest.split("\n---").next())
                    .unwrap_or("");
                let field = |key: &str| -> String {
                    frontmatter
                        .lines()
                        .find_map(|line| {
                            line.trim()
                                .strip_prefix(&format!("{key}:"))
                                .map(|value| value.trim().trim_matches('"').to_owned())
                        })
                        .unwrap_or_default()
                };
                let created_by = field("created_by");
                let use_count = field("use_count").parse::<u64>().unwrap_or(0);
                let pinned = matches!(field("pinned").as_str(), "true" | "True" | "1");
                let related: Vec<String> = field("related_skills")
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .split(',')
                    .map(|value| value.trim().trim_matches('"').to_owned())
                    .filter(|value| !value.is_empty())
                    .collect();
                let category = path
                    .parent()
                    .and_then(|parent| parent.file_name())
                    .and_then(|v| v.to_str())
                    .filter(|value| *value != "skills")
                    .unwrap_or("general")
                    .to_owned();
                let title = content
                    .lines()
                    .find_map(|line| line.strip_prefix("# ").map(str::trim))
                    .unwrap_or(&name)
                    .to_owned();
                out.push(SkillEntry {
                    name,
                    title,
                    category,
                    created_by,
                    use_count,
                    pinned,
                    related,
                    content,
                });
            } else {
                walk(&path, depth + 1, out);
            }
        }
    }
    if root.is_dir() {
        walk(&root, 1, &mut out);
    }
    out
}

fn tokens(text: &str) -> Vec<String> {
    let mut out: Vec<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.len() >= 4)
        .map(str::to_owned)
        .collect();
    out.sort();
    out.dedup();
    out
}

fn lexical_overlap(a: &str, b: &str) -> usize {
    let a = tokens(a);
    let b = tokens(b);
    a.iter().filter(|token| b.contains(token)).count()
}

fn build_learning_graph(home: &ProfileHome) -> Value {
    let memories = all_memory_entries(home);
    let skills = discover_skill_entries(home);
    let mut nodes: Vec<Value> = Vec::new();
    let mut edges: Vec<(String, String)> = Vec::new();
    let mut memory_cards: Vec<Value> = Vec::new();
    let mut categories: BTreeMap<String, usize> = BTreeMap::new();
    let mut skill_nodes = 0usize;
    let mut learned_skills = 0usize;
    let mut used_skills = 0usize;
    let mut agent_created = 0usize;
    let mut linked_nodes = std::collections::BTreeSet::new();
    let mut memory_skill_edges = 0usize;

    for entry in &memories {
        let id = memory_node_id(entry);
        memory_cards.push(json!({
            "source": entry.source,
            "timestamp": entry.timestamp,
            "title": entry.title,
            "body": entry.body,
            "fingerprint": entry.fingerprint,
        }));
        nodes.push(json!({
            "id": id,
            "label": entry.title,
            "kind": "memory",
            "timestamp": entry.timestamp,
            "category": "memory",
            "useCount": 0,
            "state": "active",
            "createdBy": "user",
            "pinned": false,
            "memorySource": entry.source,
        }));
        *categories.entry("memory".to_owned()).or_insert(0) += 1;
    }

    for skill in &skills {
        let is_agent = matches!(skill.created_by.as_str(), "agent" | "learn");
        let include = is_agent || skill.use_count > 0;
        if !is_agent && skill.use_count == 0 {
            // Still expose the node so related-skill edges have a target, but mark unused.
        }
        let _ = include;
        let id = format!("skill:{}", skill.name);
        nodes.push(json!({
            "id": id,
            "label": skill.title,
            "kind": "skill",
            "timestamp": Value::Null,
            "category": skill.category,
            "useCount": skill.use_count,
            "state": "active",
            "createdBy": skill.created_by,
            "pinned": skill.pinned,
        }));
        skill_nodes += 1;
        *categories.entry(skill.category.clone()).or_insert(0) += 1;
        if is_agent {
            learned_skills += 1;
            agent_created += 1;
        }
        if skill.use_count > 0 {
            used_skills += 1;
        }
        for related in &skill.related {
            let target = format!("skill:{}", related.trim_start_matches("skill:"));
            if target != id {
                edges.push((id.clone(), target.clone()));
                linked_nodes.insert(id.clone());
                linked_nodes.insert(target);
            }
        }
    }

    // Top-4 lexical overlap between each memory entry and skills.
    for entry in &memories {
        let source_id = memory_node_id(entry);
        let mut scored: Vec<(usize, &SkillEntry)> = skills
            .iter()
            .map(|skill| (lexical_overlap(&entry.chunk, &skill.content), skill))
            .filter(|(score, _)| *score > 0)
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0));
        for (_, skill) in scored.into_iter().take(4) {
            let target = format!("skill:{}", skill.name);
            edges.push((source_id.clone(), target.clone()));
            linked_nodes.insert(source_id.clone());
            linked_nodes.insert(target);
            memory_skill_edges += 1;
        }
    }
    edges.sort();
    edges.dedup();

    let edge_values: Vec<Value> = edges
        .iter()
        .map(|(source, target)| json!({"source": source, "target": target}))
        .collect();
    let total_nodes = nodes.len();
    let related_edges = edge_values.len();
    let clusters: Vec<Value> = categories
        .iter()
        .map(|(category, count)| json!({"category": category, "count": count}))
        .collect();
    let isolated = total_nodes.saturating_sub(linked_nodes.len());
    let isolated_pct = if total_nodes == 0 {
        0.0
    } else {
        (isolated as f64 / total_nodes as f64 * 100.0 * 10.0).round() / 10.0
    };
    let edges_per_node = if total_nodes == 0 {
        0.0
    } else {
        (related_edges as f64 / total_nodes as f64 * 100.0).round() / 100.0
    };
    json!({
        "nodes": nodes,
        "edges": edge_values,
        "clusters": clusters,
        "memory": memory_cards,
        "stats": {
            "nodes": total_nodes,
            "related_edges": related_edges,
            "edges_per_node": edges_per_node,
            "linked_nodes": linked_nodes.len(),
            "isolated_pct": isolated_pct,
            "categories": categories.len(),
            "agent_created": agent_created,
            "used": used_skills,
            "top_categories": clusters.iter().take(5).cloned().collect::<Vec<_>>(),
            "memory_nodes": memories.len(),
            "skill_nodes": skill_nodes,
            "memory_skill_edges": memory_skill_edges,
            "learned_skills": learned_skills,
        },
    })
}

fn learning_graph_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(200, &build_learning_graph(home))
}

fn learning_node_route(request: &Request, home: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let Some(id) = request.query_param("id") else {
                return detail(400, "id is required");
            };
            if let Some(rest) = id.strip_prefix("memory:") {
                let mut parts = rest.splitn(3, ':');
                let source = parts.next().unwrap_or("");
                let file_name = if source == "profile" {
                    "USER.md"
                } else {
                    "MEMORY.md"
                };
                let entries = parse_memory_entries(home, source, file_name);
                let Some(entry) = entries
                    .into_iter()
                    .find(|entry| memory_node_id(entry) == id)
                else {
                    return detail(404, "Memory node not found");
                };
                return Response::json(
                    200,
                    &json!({
                        "ok": true,
                        "kind": "memory",
                        "id": id,
                        "label": entry.title,
                        "content": entry.chunk,
                    }),
                );
            }
            if let Some(name) = id.strip_prefix("skill:") {
                let skills = discover_skill_entries(home);
                let Some(skill) = skills.into_iter().find(|skill| skill.name == name) else {
                    return detail(404, "Skill node not found");
                };
                return Response::json(
                    200,
                    &json!({
                        "ok": true,
                        "kind": "skill",
                        "id": id,
                        "label": skill.title,
                        "content": skill.content,
                    }),
                );
            }
            detail(404, "Node not found")
        }
        "PUT" | "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let Some(id) = body.get("id").and_then(Value::as_str) else {
                return detail(400, "id is required");
            };
            let Some(content) = body.get("content").and_then(Value::as_str) else {
                return detail(400, "content is required");
            };
            let Some(rest) = id.strip_prefix("memory:") else {
                return detail(400, "Only memory nodes can be edited");
            };
            let mut parts = rest.splitn(3, ':');
            let source = parts.next().unwrap_or("");
            let index = parts.next().and_then(|value| value.parse::<usize>().ok());
            let file_name = if source == "profile" {
                "USER.md"
            } else {
                "MEMORY.md"
            };
            let (Some(index), Some(file_name)) = (
                index,
                (source == "memory" || source == "profile").then_some(file_name),
            ) else {
                return detail(404, "Memory node not found");
            };
            let path = memories_dir(home).join(file_name);
            let text = fs::read_to_string(&path).unwrap_or_default();
            let mut chunks: Vec<&str> = text.split(MEMORY_DELIMITER).collect();
            if index >= chunks.len() {
                return detail(404, "Memory node not found");
            }
            chunks[index] = content;
            match crate::web_common::atomic_write_text(&path, &chunks.join(MEMORY_DELIMITER)) {
                Ok(()) => Response::json(200, &json!({"ok": true, "id": id, "content": content})),
                Err(error) => detail(500, error),
            }
        }
        "DELETE" => {
            let body = json_body(request).unwrap_or_else(|_| json!({}));
            let id = body
                .get("id")
                .and_then(Value::as_str)
                .or_else(|| request.query_param("id"))
                .unwrap_or("");
            let Some(rest) = id.strip_prefix("memory:") else {
                return detail(400, "Only memory nodes can be deleted");
            };
            let mut parts = rest.splitn(3, ':');
            let source = parts.next().unwrap_or("");
            let index = parts.next().and_then(|value| value.parse::<usize>().ok());
            let (Some(index), true) = (index, source == "memory" || source == "profile") else {
                return detail(404, "Memory node not found");
            };
            let file_name = if source == "profile" {
                "USER.md"
            } else {
                "MEMORY.md"
            };
            let path = memories_dir(home).join(file_name);
            let text = fs::read_to_string(&path).unwrap_or_default();
            let chunks: Vec<&str> = text.split(MEMORY_DELIMITER).collect();
            if index >= chunks.len() {
                return detail(404, "Memory node not found");
            }
            let remaining: Vec<&str> = chunks
                .into_iter()
                .enumerate()
                .filter(|(i, _)| *i != index)
                .map(|(_, chunk)| chunk)
                .collect();
            match crate::web_common::atomic_write_text(&path, &remaining.join(MEMORY_DELIMITER)) {
                Ok(()) => Response::json(200, &json!({"ok": true, "id": id})),
                Err(error) => detail(500, error),
            }
        }
        _ => detail(405, "Method Not Allowed"),
    }
}
