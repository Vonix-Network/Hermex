//! `skills_list`, `skill_view`, and `skill_manage` over the selected profile's
//! own `skills/` root, aligned with the v1.0.4 oracle's observable contract.
//!
//! Fail-closed divergences: profile `skills/` root only (no external/project/
//! plugin tiers); symlinks are refused; secret-like content is rejected before
//! disk; patch matching is exact-substring (no fuzzy similarity tiers or
//! read-before-write guard).
//!
//! Successful mutations append a best-effort telemetry entry to the profile's
//! `skills/.curator_ledger.jsonl` with content-addressed before/after manifests
//! under `<home>/.curator_backups/blobs/` (upstream `skill_ledger.py` shape).
//! Ledger failures never gate a write; rollback/compaction/GC remain open.
//!
//! `skills.write_approval` gates every `skill_manage` write: when on, a
//! validated flat call or batch is staged under `pending/skills/` for
//! `/skills pending|diff|approve|reject` review instead of touching disk.

use super::profile::{atomic_write_private, bound_home, char_len, ensure_real_dir, secret_like};
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_SKILL_CONTENT_CHARS: usize = 100_000;
const MAX_SKILL_FILE_BYTES: usize = 1_048_576;
const ALLOWED_SUBDIRS: [&str; 4] = ["assets", "references", "scripts", "templates"];
const LINKED_SUBDIRS: [(&str, &[&str], bool); 4] = [
    ("references", &["md"], false),
    (
        "templates",
        &["md", "py", "yaml", "yml", "json", "tex", "sh"],
        true,
    ),
    ("assets", &[], true),
    ("scripts", &["py", "sh", "bash", "js", "ts", "rb"], false),
];
const LEDGER_FILE: &str = ".curator_ledger.jsonl";
const TRANSIENT_DIRS: [&str; 10] = [
    ".venv",
    "venv",
    "env",
    ".env",
    "node_modules",
    "__pycache__",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
    ".git",
];
static LEDGER_TEMP: AtomicU64 = AtomicU64::new(0);
const LINT_HINT: &str = "The write succeeded. These are advisory authoring-convention findings (not blockers) — fix them with skill_manage(action='patch') to match Hermes skill standards.";
const IDENTICAL_ERR: &str = "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string.";
const PATCH_OLD_ERR: &str = "old_string is required for 'patch' and must be the EXACT text currently in the file. Read the target file first (read_file on the skill's SKILL.md, or the file named by file_path) and copy the snippet verbatim, then retry 'patch'. Do NOT fall back to action='write_file' — that rewrites the entire file and destroys unrelated content.";
const PATCH_NEW_ERR: &str =
    "new_string is required for 'patch'. Use an empty string to delete matched text.";

pub(super) fn register_skills_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "skills_list",
        "List available skills (name + description). Use skill_view(name) to load full content.",
        ToolSchema::new().property("category", PropertySchema::string(0, 128)),
        &[Scope::Local],
        skills_list_handler,
    )?;
    registry.register(
        "skill_view",
        "Load a skill's SKILL.md, or one of its linked references, templates or scripts. \
         The first call returns SKILL.md plus a 'linked_files' dict; call again with file_path to read one.",
        ToolSchema::new()
            .property_documented(
                "name",
                PropertySchema::plain_string(),
                "The skill name (use skills_list to see available skills).",
            )
            .property_documented(
                "file_path",
                PropertySchema::plain_string(),
                "OPTIONAL: Path to a linked file within the skill (e.g., 'references/api.md').",
            )
            .require("name"),
        &[Scope::Local],
        skill_view_handler,
    )?;
    registry.register(
        "skill_manage",
        "Create, patch, and manage skills in the profile skills root. \
         operations[] entries: create{name,content,category?}, patch{name,old_string,new_string} or patch{name,content}, \
         write_file{name,file_path,file_content}, remove_file{name,file_path}, delete{name} (sole op only). \
         A batch is atomic: any failure rolls back every touched skill.",
        skill_manage_schema(),
        &[Scope::Local],
        skill_manage_handler,
    )?;
    Ok(())
}

fn skill_manage_schema() -> ToolSchema {
    let op_props = vec![
        ObjectProperty::new("name", PropertySchema::plain_string()),
        ObjectProperty::new("action", PropertySchema::plain_string()),
        ObjectProperty::new("content", PropertySchema::plain_string()),
        ObjectProperty::new("category", PropertySchema::plain_string()),
        ObjectProperty::new("old_string", PropertySchema::plain_string()),
        ObjectProperty::new("new_string", PropertySchema::plain_string()),
        ObjectProperty::new("replace_all", PropertySchema::boolean()),
        ObjectProperty::new("file_path", PropertySchema::plain_string()),
        ObjectProperty::new("file_content", PropertySchema::plain_string()),
        ObjectProperty::new("absorbed_into", PropertySchema::plain_string()),
    ];
    ToolSchema::new()
        .property_documented(
            "operations",
            PropertySchema::object_array(op_props, &[]),
            "Batch of skill operations, applied atomically.",
        )
        .property("name", PropertySchema::plain_string())
        .property("action", PropertySchema::plain_string())
        .property("content", PropertySchema::plain_string())
        .property("category", PropertySchema::plain_string())
        .property("old_string", PropertySchema::plain_string())
        .property("new_string", PropertySchema::plain_string())
        .property("replace_all", PropertySchema::boolean())
        .property("file_path", PropertySchema::plain_string())
        .property("file_content", PropertySchema::plain_string())
        .property("absorbed_into", PropertySchema::plain_string())
}

fn root_of(home: &crate::home::ProfileHome) -> PathBuf {
    home.home.join("skills")
}
fn err(message: impl Into<String>) -> Value {
    json!({"success": false, "error": message.into()})
}
fn sval(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}
fn truthy(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Null) | None => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
    }
}
fn clip(text: &str, n: usize, ellipsis: &str) -> String {
    let len = char_len(text);
    if len > n {
        let mut out: String = text.chars().take(n).collect();
        out.push_str(ellipsis);
        out
    } else {
        text.to_owned()
    }
}
fn first_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .map(str::to_owned)
}
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME_LENGTH
        && name.chars().enumerate().all(|(i, c)| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || (i > 0 && matches!(c, '.' | '_' | '-'))
        })
}
fn valid_category(category: &str) -> bool {
    valid_name(category)
}
fn invalid_name_error(name: &str) -> String {
    format!(
        "Invalid skill name '{name}'. Use lowercase letters, numbers, hyphens, dots, and underscores. Must start with a letter or digit."
    )
}
fn posix(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}
fn normalize_rel(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let cleaned = path.replace('\\', "/");
    for part in cleaned.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    parts.join("/")
}
fn config_desc_limit(home: &crate::home::ProfileHome) -> usize {
    let Ok(cfg) = crate::config::load(home, false) else {
        return 60;
    };
    let Some(skills) = crate::config::get(&cfg, "skills") else {
        return 60;
    };
    skills
        .get("index_desc_limit")
        .or_else(|| skills.get("description_limit"))
        .and_then(|v| crate::config::scalar_text(v).trim().parse::<usize>().ok())
        .unwrap_or(60)
}
fn yaml_str(v: &serde_yaml::Value) -> Option<String> {
    match v {
        serde_yaml::Value::String(s) => Some(s.clone()),
        serde_yaml::Value::Bool(b) => Some(if *b { "true".into() } else { "false".into() }),
        serde_yaml::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}
fn yaml_get<'a>(m: &'a serde_yaml::Mapping, key: &str) -> Option<&'a serde_yaml::Value> {
    m.get(serde_yaml::Value::String(key.to_owned()))
}
fn yaml_scalar(m: &serde_yaml::Mapping, key: &str) -> Option<String> {
    yaml_get(m, key).and_then(yaml_str)
}
fn yaml_truthy(v: Option<&serde_yaml::Value>) -> bool {
    match v {
        Some(serde_yaml::Value::Bool(b)) => *b,
        Some(serde_yaml::Value::Number(n)) => n.as_f64().map(|v| v != 0.0).unwrap_or(true),
        Some(serde_yaml::Value::String(s)) => !s.is_empty(),
        Some(serde_yaml::Value::Sequence(s)) => !s.is_empty(),
        Some(serde_yaml::Value::Mapping(m)) => !m.is_empty(),
        _ => false,
    }
}
fn yaml_json(v: &serde_yaml::Value) -> Value {
    serde_json::to_value(v).unwrap_or(Value::Null)
}

struct Parsed {
    map: serde_yaml::Mapping,
    body: String,
}

fn split_frontmatter(content: &str) -> Result<(String, String), String> {
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);
    if !stripped.starts_with("---") {
        return Err(
            "SKILL.md must start with YAML frontmatter (---). See existing skills for format."
                .into(),
        );
    }
    let rest = &stripped[3..];
    let mut search = 0usize;
    while let Some(pos) = rest[search..].find("\n---") {
        let idx = search + pos;
        let after = idx + 4;
        let tail = &rest[after..];
        let ws = tail
            .char_indices()
            .find(|(_, c)| !(*c == ' ' || *c == '\t' || *c == '\r'))
            .map(|(i, _)| i)
            .unwrap_or(tail.len());
        if tail[ws..].starts_with('\n') {
            let block = &rest[..idx];
            let body = tail[ws + 1..].to_owned();
            return Ok((block.to_owned(), body));
        }
        search = idx + 4;
    }
    Err("SKILL.md frontmatter is not closed. Ensure you have a closing '---' line.".into())
}

fn parse_mapping_block(block: &str) -> Result<serde_yaml::Mapping, String> {
    let value: serde_yaml::Value =
        serde_yaml::from_str(block).map_err(|e| format!("YAML frontmatter parse error: {e}"))?;
    value
        .as_mapping()
        .cloned()
        .ok_or_else(|| "Frontmatter must be a YAML mapping (key: value pairs).".to_owned())
}

fn parse_frontmatter(content: &str) -> Result<Parsed, String> {
    let (block, body) = split_frontmatter(content)?;
    let map = parse_mapping_block(&block)?;
    Ok(Parsed { map, body })
}

fn description_of(content: &str) -> Option<String> {
    let p = parse_frontmatter(content).ok()?;
    yaml_scalar(&p.map, "description")
        .map(|s| s.trim().trim_matches(|c| c == '\'' || c == '"').to_owned())
}

fn validate_frontmatter(content: &str) -> Result<serde_yaml::Mapping, String> {
    if content.trim().is_empty() {
        return Err("Content cannot be empty.".into());
    }
    let p = parse_frontmatter(content)?;
    for field in ["name", "description"] {
        if yaml_get(&p.map, field).is_none() {
            return Err(format!("Frontmatter must include '{field}' field."));
        }
    }
    let desc = yaml_scalar(&p.map, "description").unwrap_or_default();
    if char_len(&desc) > MAX_DESCRIPTION_LENGTH {
        return Err(format!(
            "Description exceeds {MAX_DESCRIPTION_LENGTH} characters."
        ));
    }
    if p.body.trim().is_empty() {
        return Err(
            "SKILL.md must have content after the frontmatter (instructions, procedures, etc.)."
                .into(),
        );
    }
    Ok(p.map)
}

fn comma_usize(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}
fn validate_content_size(content: &str, label: &str) -> Result<(), String> {
    let n = char_len(content);
    if n > MAX_SKILL_CONTENT_CHARS {
        return Err(format!(
            "{label} content is {} characters (limit: {}). Consider splitting into a smaller SKILL.md with supporting files in references/ or templates/.",
            comma_usize(n), comma_usize(MAX_SKILL_CONTENT_CHARS)
        ));
    }
    Ok(())
}
fn description_budget(content: &str, before: Option<&str>, limit: usize) -> Result<(), String> {
    let desc = description_of(content).unwrap_or_default();
    if char_len(&desc) <= limit || before.and_then(description_of).as_deref() == Some(desc.as_str())
    {
        return Ok(());
    }
    Err(format!(
        "Description is {} chars; a skill description must fit the {limit}-char skill index (one sentence, trigger first, ends with a period, without repeating the category name). The index clips anything longer. Move detail into the skill body.",
        char_len(&desc)
    ))
}

struct Entry {
    name: String,
    description: String,
    category: Option<String>,
    dir: PathBuf,
    rel: String,
}

fn read_text(path: &Path) -> Option<String> {
    let data = fs::read(path).ok()?;
    let mut s = String::from_utf8_lossy(&data).into_owned();
    if let Some(rest) = s.strip_prefix('\u{feff}') {
        s = rest.to_owned();
    }
    Some(s)
}
fn entry_from(root: &Path, dir: &Path) -> Option<Entry> {
    let skill_md = dir.join("SKILL.md");
    let text = read_text(&skill_md)?;
    let name = dir.file_name()?.to_string_lossy().into_owned();
    let parsed = parse_frontmatter(&text).ok();
    let description = parsed
        .as_ref()
        .and_then(|p| yaml_scalar(&p.map, "description"))
        .filter(|d| !d.is_empty())
        .or_else(|| parsed.as_ref().and_then(|p| first_line(&p.body)))
        .unwrap_or_default();
    let rel_dir = dir.strip_prefix(root).unwrap_or(dir);
    let category = if rel_dir.components().count() > 1 {
        rel_dir
            .components()
            .next()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
    } else {
        None
    };
    let description = if char_len(&description) > MAX_DESCRIPTION_LENGTH {
        clip(&description, MAX_DESCRIPTION_LENGTH - 3, "...")
    } else {
        description
    };
    Some(Entry {
        name,
        description,
        category,
        dir: dir.to_path_buf(),
        rel: posix(rel_dir),
    })
}
fn scan_skills(root: &Path) -> Result<Vec<Entry>, String> {
    let mut out = Vec::new();
    let Ok(read) = fs::read_dir(root) else {
        return Ok(out);
    };
    for top in read.flatten() {
        let path = top.path();
        let fname = top.file_name().to_string_lossy().into_owned();
        if fname.starts_with('.') || top.file_type().map(|t| t.is_symlink()).unwrap_or(true) {
            continue;
        }
        if !top.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        if path.join("SKILL.md").is_file() {
            if let Some(e) = entry_from(root, &path) {
                out.push(e);
            }
        } else {
            if let Ok(sub) = fs::read_dir(&path) {
                for child in sub.flatten() {
                    let p = child.path();
                    let cf = child.file_name().to_string_lossy().into_owned();
                    if cf.starts_with('.')
                        || child
                            .file_type()
                            .map(|t| t.is_symlink() || !t.is_dir())
                            .unwrap_or(true)
                    {
                        continue;
                    }
                    if p.join("SKILL.md").is_file() {
                        if let Some(e) = entry_from(root, &p) {
                            out.push(e);
                        }
                    }
                }
            }
        }
    }
    out.sort_by(|a, b| {
        (a.category.as_deref().unwrap_or(""), a.name.as_str())
            .cmp(&(b.category.as_deref().unwrap_or(""), b.name.as_str()))
    });
    Ok(out)
}

fn skill_not_found(home: &crate::home::ProfileHome, name: &str, suffix: &str) -> String {
    format!(
        "Skill '{name}' not found in active profile '{}'. Use skills_list() to see available skills.{suffix}",
        home.name
    )
}

fn find_skill(root: &Path, name: &str) -> Option<Entry> {
    let entries = scan_skills(root).ok()?;
    let key = name.trim().trim_start_matches("./");
    let mut exact: Option<Entry> = None;
    let mut by_fm: Vec<Entry> = Vec::new();
    for e in entries {
        if e.rel == key || e.name == key {
            exact = Some(e);
            break;
        }
        if e.dir.join("SKILL.md").is_file() {
            if let Some(t) = read_text(&e.dir.join("SKILL.md")) {
                if parse_frontmatter(&t)
                    .ok()
                    .and_then(|p| yaml_scalar(&p.map, "name"))
                    .as_deref()
                    == Some(key)
                {
                    by_fm.push(e);
                }
            }
        }
    }
    exact.or_else(|| by_fm.into_iter().next())
}

fn ensure_root(root: &Path) -> Result<(), String> {
    ensure_real_dir(root).map_err(|e| e.to_string())
}

fn skills_list_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let root = root_of(&home);
    let _ = fs::create_dir_all(&root);
    let entries = scan_skills(&root).unwrap_or_default();
    let category = arguments
        .get("category")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty());
    let filtered: Vec<&Entry> = entries
        .iter()
        .filter(|e| {
            category
                .map(|c| e.category.as_deref() == Some(c))
                .unwrap_or(true)
                && crate::skill_revocation::load_refusal(&e.dir, &home.home).is_none()
        })
        .collect();
    if filtered.is_empty() {
        return Ok(
            json!({"success": true, "skills": [], "categories": [], "message": "No skills found in skills/ directory."}),
        );
    }
    let mut categories = BTreeSet::new();
    let skills: Vec<Value> = filtered
        .iter()
        .map(|e| {
            if let Some(c) = &e.category {
                categories.insert(c.clone());
            }
            json!({"name": e.name, "description": e.description, "category": e.category})
        })
        .collect();
    Ok(json!({
        "success": true,
        "skills": skills,
        "categories": categories.into_iter().collect::<Vec<_>>(),
        "count": skills.len(),
        "hint": "Use skill_view(name) to see full content, tags, and linked files",
    }))
}

fn lookup_path_error(name: &Value) -> Option<(String, &'static str)> {
    let Some(s) = name.as_str() else {
        return Some((
            "Skill name must be a string.".into(),
            "Use a skill name or relative path within the skills directory.",
        ));
    };
    if s.starts_with('/') || s.starts_with('\\') || s.as_bytes().get(1) == Some(&b':') {
        return Some((
            "Skill name must be a relative path within the skills directory.".into(),
            "Use a skill name or relative path within the skills directory.",
        ));
    }
    if s.split(['/', '\\']).any(|p| p == "..") {
        return Some((
            "Skill name cannot contain '..' path traversal components.".into(),
            "Use a skill name or relative path within the skills directory.",
        ));
    }
    None
}

fn skill_view_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let root = root_of(&home);
    if let Some((error, hint)) = lookup_path_error(arguments.get("name").unwrap_or(&Value::Null)) {
        return Ok(json!({"success": false, "error": error, "hint": hint}));
    }
    let name = sval(arguments, "name").unwrap_or_default();
    let Some(entry) = find_skill(&root, &name) else {
        let mut names: Vec<String> = scan_skills(&root)
            .unwrap_or_default()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        names.truncate(20);
        return Ok(json!({
            "success": false,
            "error": format!("Skill '{name}' not found."),
            "available_skills": names,
            "hint": "Use skills_list to see all available skills",
        }));
    };
    if let Some(notice) = crate::skill_revocation::load_refusal(&entry.dir, &home.home) {
        return Ok(json!({"success": false, "error": notice, "revoked": true}));
    }
    if let Some(file_path) = sval(arguments, "file_path").filter(|p| !p.trim().is_empty()) {
        return Ok(view_file(&entry, file_path.trim()));
    }
    let skill_md = entry.dir.join("SKILL.md");
    let Some(text) = read_text(&skill_md) else {
        return Ok(err(format!(
            "Cannot read SKILL.md for skill '{}'.",
            entry.name
        )));
    };
    let parsed = parse_frontmatter(&text).ok();
    let map = parsed.as_ref().map(|p| &p.map);
    let description = map
        .and_then(|m| yaml_scalar(m, "description"))
        .unwrap_or_default();
    let (tags, related) = metadata_lists(map);
    let linked = linked_files(&entry.dir);
    let has_linked = !linked.is_empty();
    let (readiness, setup_help, setup_note, setup_needed) =
        readiness_for(&home, &root, &entry.dir, map);
    let mut out = Map::new();
    out.insert("success".into(), json!(true));
    out.insert("name".into(), json!(entry.name));
    out.insert("description".into(), json!(description));
    out.insert("tags".into(), json!(tags));
    out.insert("related_skills".into(), json!(related));
    out.insert("content".into(), json!(text));
    out.insert("path".into(), json!(posix_rel(&root, &skill_md)));
    out.insert("skill_dir".into(), json!(entry.dir.to_string_lossy()));
    out.insert(
        "linked_files".into(),
        if has_linked {
            Value::Object(linked)
        } else {
            Value::Null
        },
    );
    out.insert("usage_hint".into(), if has_linked {
        json!("To view linked files, call skill_view(name, file_path) where file_path is e.g. 'references/api.md' or 'assets/config.yaml'")
    } else { json!("") });
    for (k, v) in readiness {
        out.insert(k, v);
    }
    if let Some(v) = setup_help {
        out.insert("setup_help".into(), json!(v));
    }
    if setup_needed {
        out.insert("setup_note".into(), json!(setup_note.unwrap_or_default()));
    }
    if let Some(m) = map {
        if let Some(compat) = yaml_scalar(m, "compatibility").filter(|s| !s.is_empty()) {
            out.insert("compatibility".into(), json!(compat));
        }
        if let Some(meta) = yaml_get(m, "metadata") {
            if meta.as_mapping().is_some() {
                out.insert("metadata".into(), yaml_json(meta));
            }
        }
    }
    Ok(Value::Object(out))
}

fn posix_rel(root: &Path, path: &Path) -> String {
    posix(path.strip_prefix(root).unwrap_or(path))
}

fn list_from_value(v: &serde_yaml::Value) -> Vec<String> {
    let mut out = Vec::new();
    let push = |raw: &str, out: &mut Vec<String>| {
        let t = raw.trim().trim_matches(|c| c == '\'' || c == '"').trim();
        if !t.is_empty() {
            out.push(t.to_owned());
        }
    };
    match v {
        serde_yaml::Value::Sequence(seq) => {
            for item in seq {
                if let Some(s) = yaml_str(item) {
                    push(&s, &mut out);
                }
            }
        }
        serde_yaml::Value::String(s) => {
            let t = s.trim();
            if t.starts_with('[') && t.ends_with(']') {
                for part in t[1..t.len() - 1].split(',') {
                    push(part, &mut out);
                }
            } else {
                for part in t.split(',') {
                    push(part, &mut out);
                }
            }
        }
        _ => {}
    }
    out
}
fn metadata_lists(map: Option<&serde_yaml::Mapping>) -> (Vec<String>, Vec<String>) {
    let Some(m) = map else {
        return (vec![], vec![]);
    };
    let hermes = yaml_get(m, "metadata")
        .and_then(|v| v.as_mapping())
        .and_then(|mm| yaml_get(mm, "hermes"))
        .and_then(|v| v.as_mapping());
    let get = |key: &str| -> Vec<String> {
        hermes
            .and_then(|hm| yaml_get(hm, key))
            .or_else(|| yaml_get(m, key))
            .map(list_from_value)
            .unwrap_or_default()
    };
    (get("tags"), get("related_skills"))
}

fn walk_files(
    dir: &Path,
    recursive: bool,
    extensions: &[&str],
    out: &mut Vec<String>,
    root: &Path,
) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for item in rd.flatten() {
        let p = item.path();
        let name = item.file_name().to_string_lossy().into_owned();
        let Ok(ft) = item.file_type() else { continue };
        if ft.is_symlink() || name.starts_with('.') {
            continue;
        }
        if ft.is_dir() {
            if recursive {
                walk_files(&p, recursive, extensions, out, root);
            }
            continue;
        }
        if !ft.is_file() {
            continue;
        }
        if !extensions.is_empty() {
            let ext = p
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if !extensions.iter().any(|e| *e == ext) {
                continue;
            }
        }
        out.push(posix(p.strip_prefix(root).unwrap_or(&p)));
    }
}
fn linked_files(skill_dir: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    for (sub, exts, recursive) in LINKED_SUBDIRS {
        let dir = skill_dir.join(sub);
        let mut items = Vec::new();
        walk_files(&dir, recursive, exts, &mut items, skill_dir);
        items.sort();
        if !items.is_empty() {
            out.insert(sub.to_owned(), json!(items));
        }
    }
    out
}
fn all_skill_files(skill_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    walk_files(skill_dir, true, &[], &mut out, skill_dir);
    out.sort();
    out
}
fn support_files(skill_dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for sub in ["references", "templates", "scripts", "assets"] {
        walk_files(&skill_dir.join(sub), true, &[], &mut out, skill_dir);
    }
    out
}
fn grouped_files(skill_dir: &Path) -> Map<String, Value> {
    let mut groups: Map<String, Value> = Map::new();
    for rel in all_skill_files(skill_dir) {
        let key = rel.split('/').next().unwrap_or("other").to_owned();
        groups
            .entry(key)
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .unwrap()
            .push(json!(rel));
    }
    groups
}

fn view_file(entry: &Entry, file_path: &str) -> Value {
    if file_path.split(['/', '\\']).any(|p| p == "..") {
        return json!({"success": false, "error": "Path traversal ('..') is not allowed.", "hint": "Use a relative path within the skill directory"});
    }
    let rel = normalize_rel(file_path.trim_start_matches('/'));
    let target = entry.dir.join(&rel);
    let not_found = || {
        let files = grouped_files(&entry.dir);
        let mut v = json!({"success": false, "error": format!("File '{file_path}' not found in skill '{}'.", entry.name), "hint": "Use one of the available file paths listed above"});
        if !files.is_empty() {
            v.as_object_mut()
                .unwrap()
                .insert("available_files".into(), Value::Object(files));
        }
        v
    };
    let Ok(meta) = fs::symlink_metadata(&target) else {
        return not_found();
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return not_found();
    }
    let Ok(bytes) = fs::read(&target) else {
        return not_found();
    };
    let fname = target
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_default();
    if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
        return json!({
            "success": true,
            "name": entry.name,
            "file": rel,
            "is_binary": true,
            "content": format!("[Binary file: {fname}, size: {} bytes]", bytes.len()),
        });
    }
    let mut content = String::from_utf8_lossy(&bytes).into_owned();
    if let Some(rest) = content.strip_prefix('\u{feff}') {
        content = rest.to_owned();
    }
    let suffix = target
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    json!({"success": true, "name": entry.name, "file": rel, "content": content, "file_type": suffix})
}

fn regex_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() || c == '_' => {}
        _ => return false,
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn profile_env(home: &crate::home::ProfileHome) -> HashSet<String> {
    let mut set = HashSet::new();
    let Ok(text) = fs::read_to_string(home.home.join(".env")) else {
        return set;
    };
    for line in text.lines() {
        let t = line.trim().trim_start_matches("export ").trim();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = t.split_once('=') {
            let key = k.trim();
            let val = v.trim().trim_matches(|c| c == '"' || c == '\'').trim();
            if !key.is_empty() && !val.is_empty() {
                set.insert(key.to_owned());
            }
        }
    }
    set
}

fn normalized_env_entry(
    entry: Option<&serde_yaml::Value>,
    name: &str,
    help_default: Option<&str>,
) -> Value {
    let map = entry.and_then(|v| v.as_mapping());
    let prompt = map
        .and_then(|m| yaml_scalar(m, "prompt"))
        .unwrap_or_else(|| format!("Enter value for {name}"));
    let help = map
        .and_then(|m| {
            yaml_scalar(m, "help")
                .or_else(|| yaml_scalar(m, "provider_url"))
                .or_else(|| yaml_scalar(m, "url"))
        })
        .or_else(|| help_default.map(str::to_owned));
    let mut out = Map::new();
    out.insert("name".into(), json!(name));
    out.insert("prompt".into(), json!(prompt));
    if let Some(h) = help {
        out.insert("help".into(), json!(h));
    }
    if let Some(rf) = map
        .and_then(|m| yaml_scalar(m, "required_for"))
        .filter(|s| !s.is_empty())
    {
        out.insert("required_for".into(), json!(rf));
    }
    if map
        .and_then(|m| yaml_get(m, "optional"))
        .map(|v| yaml_truthy(Some(v)))
        .unwrap_or(false)
    {
        out.insert("optional".into(), json!(true));
    }
    Value::Object(out)
}

fn readiness_for(
    home: &crate::home::ProfileHome,
    _root: &Path,
    skill_dir: &Path,
    map: Option<&serde_yaml::Mapping>,
) -> (Vec<(String, Value)>, Option<String>, Option<String>, bool) {
    let mut env_defs: Vec<(String, Option<serde_yaml::Value>, bool)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let setup_help = map
        .and_then(|m| yaml_get(m, "setup"))
        .and_then(|v| v.as_mapping())
        .and_then(|sm| yaml_scalar(sm, "help"))
        .filter(|s| !s.is_empty());
    let mut add = |name: String, entry: Option<serde_yaml::Value>, optional: bool| {
        if regex_env_name(&name) && seen.insert(name.clone()) {
            env_defs.push((name, entry, optional));
        }
    };
    if let Some(req) = map.and_then(|m| yaml_get(m, "required_environment_variables")) {
        match req {
            serde_yaml::Value::Mapping(_) => {
                if let Some(m) = req.as_mapping() {
                    if let Some(n) = yaml_scalar(m, "name") {
                        let opt = yaml_truthy(yaml_get(m, "optional"));
                        add(n, Some(req.clone()), opt);
                    }
                }
            }
            serde_yaml::Value::Sequence(seq) => {
                for item in seq {
                    if let Some(s) = yaml_str(item) {
                        add(s, None, false);
                    } else if let Some(m) = item.as_mapping() {
                        if let Some(n) = yaml_scalar(m, "name") {
                            let opt = yaml_truthy(yaml_get(m, "optional"));
                            add(n, Some(item.clone()), opt);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(collect) = map
        .and_then(|m| yaml_get(m, "setup"))
        .and_then(|v| v.as_mapping())
        .and_then(|sm| yaml_get(sm, "collect_secrets"))
        .and_then(|v| v.as_sequence())
    {
        for item in collect {
            if let Some(m) = item.as_mapping() {
                if let Some(n) = yaml_scalar(m, "env_var").or_else(|| yaml_scalar(m, "name")) {
                    add(n, Some(item.clone()), false);
                }
            }
        }
    }
    if let Some(legacy) = map
        .and_then(|m| yaml_get(m, "prerequisites"))
        .and_then(|v| v.as_mapping())
        .and_then(|pm| yaml_get(pm, "env_vars"))
    {
        for s in list_from_value(legacy) {
            add(s, None, false);
        }
    }
    let env_available = profile_env(home);
    let mut required_env = Vec::new();
    let mut missing_env = Vec::new();
    for (name, entry, optional) in &env_defs {
        required_env.push(normalized_env_entry(
            entry.as_ref(),
            name,
            setup_help.as_deref(),
        ));
        if !optional && !env_available.contains(name) {
            missing_env.push(name.clone());
        }
    }
    let mut missing_creds = Vec::new();
    if let Some(req) = map.and_then(|m| yaml_get(m, "required_credential_files")) {
        for path in list_from_value(req) {
            if !Path::new(&path).exists() {
                missing_creds.push(path);
            }
        }
    }
    let setup_needed = !missing_env.is_empty() || !missing_creds.is_empty();
    let setup_note = if setup_needed {
        let mut items: Vec<String> = missing_env.iter().map(|n| format!("env ${n}")).collect();
        items.extend(missing_creds.iter().map(|p| format!("file {p}")));
        Some(format!(
            "Setup needed before using this skill: missing {}.",
            if items.is_empty() {
                "required prerequisites".to_owned()
            } else {
                items.join(", ")
            }
        ))
    } else {
        None
    };
    let _ = skill_dir;
    let fields = vec![
        (
            "required_environment_variables".to_owned(),
            json!(required_env),
        ),
        ("required_commands".to_owned(), json!([])),
        (
            "missing_required_environment_variables".to_owned(),
            json!(missing_env),
        ),
        ("missing_credential_files".to_owned(), json!(missing_creds)),
        ("missing_required_commands".to_owned(), json!([])),
        ("setup_needed".to_owned(), json!(setup_needed)),
        ("setup_skipped".to_owned(), json!(false)),
        (
            "readiness_status".to_owned(),
            json!(if setup_needed {
                "setup_needed"
            } else {
                "available"
            }),
        ),
    ];
    (fields, setup_help, setup_note, setup_needed)
}

fn attach_lint(out: &mut Map<String, Value>, skill_md: &Path, before: Option<&str>) {
    let mut findings = crate::skill_linter::lint_skill(skill_md).unwrap_or_default();
    if let Some(before_text) = before {
        let standing: HashSet<String> = crate::skill_linter::lint_content(
            before_text,
            Some(skill_md.parent().unwrap_or(Path::new("."))),
        )
        .into_iter()
        .map(|f| f.rule)
        .collect();
        findings.retain(|f| !standing.contains(&f.rule));
    }
    if findings.is_empty() {
        return;
    }
    let vals: Vec<Value> = findings
        .into_iter()
        .map(|f| json!({"severity": f.severity, "rule": f.rule, "message": f.message}))
        .collect();
    out.insert("lint_warnings".into(), Value::Array(vals));
    out.insert("lint_hint".into(), json!(LINT_HINT));
}

fn write_under(root: &Path, target: &Path, content: &str) -> Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(target) {
        if meta.file_type().is_symlink() {
            return Err("Refusing to write through a symlink.".into());
        }
    }
    let parent = target
        .parent()
        .ok_or_else(|| "target has no parent".to_owned())?;
    if let Ok(rel) = parent.strip_prefix(root) {
        let mut cur = root.to_path_buf();
        for part in rel.components() {
            if let Component::Normal(p) = part {
                cur.push(p);
                ensure_real_dir(&cur)?;
            }
        }
    }
    ensure_real_dir(parent)?;
    atomic_write_private(target, content)
}

fn normalize_action(action: &str) -> &str {
    match action {
        "edit" => "edit",
        other => other,
    }
}

fn misplaced_hint(action: &str, args: &Value) -> String {
    let (reads, destination): (&[&str], &str) = match action {
        "create" | "edit" => (&["content"], "'content'"),
        "patch" => (
            &["content", "new_string"],
            "old_string/new_string (targeted) or 'content' (full rewrite, last resort)",
        ),
        "write_file" => (&["file_content"], "'file_content'"),
        _ => return String::new(),
    };
    let roles = [
        ("content", "create (and a full-rewrite patch)"),
        ("new_string", "a targeted patch (with old_string)"),
        ("file_content", "write_file"),
    ];
    let carried: Vec<String> = roles
        .iter()
        .filter(|(key, _)| !reads.contains(key))
        .filter(|(key, _)| args.get(*key).map(|v| !v.is_null()).unwrap_or(false))
        .map(|(key, owner)| format!("'{key}' (that key is for {owner})"))
        .collect();
    if carried.is_empty() {
        return String::new();
    }
    format!(
        " Note: this op carries {} — move that text to {destination}.",
        carried.join(" and ")
    )
}

fn op_shape_error(action: &str, args: &Value) -> Option<String> {
    let not_value = |k: &str| !truthy(args.get(k));
    let is_none = |k: &str| args.get(k).map(|v| v.is_null()).unwrap_or(true);
    match action {
        "create" => {
            if not_value("content") {
                return Some(format!(
                    "content is required for 'create'. Provide the full SKILL.md text (frontmatter + body).{}",
                    misplaced_hint(action, args)
                ));
            }
        }
        "write_file" => {
            if not_value("file_path") {
                return Some(format!(
                    "file_path is required for 'write_file'. Example: 'references/api-guide.md'{}",
                    misplaced_hint(action, args)
                ));
            }
            if is_none("file_content") {
                return Some(format!(
                    "file_content is required for 'write_file'.{}",
                    misplaced_hint(action, args)
                ));
            }
        }
        "remove_file" => {
            if not_value("file_path") {
                return Some(format!(
                    "file_path is required for 'remove_file'.{}",
                    misplaced_hint(action, args)
                ));
            }
        }
        "patch" => {
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let old = args
                .get("old_string")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let new_present = args
                .get("new_string")
                .map(|v| !v.is_null())
                .unwrap_or(false);
            if content.is_some() && (old.is_some() || new_present) {
                return Some(format!(
                    "Pass EITHER content (full SKILL.md rewrite) OR old_string/new_string (targeted replacement), not both.{}",
                    misplaced_hint(action, args)
                ));
            }
            if content.is_none() && old.is_none() {
                return Some(format!("{PATCH_OLD_ERR}{}", misplaced_hint(action, args)));
            }
            if content.is_none() && args.get("new_string").map(|v| v.is_null()).unwrap_or(true) {
                return Some(format!("{PATCH_NEW_ERR}{}", misplaced_hint(action, args)));
            }
        }
        _ => {}
    }
    None
}

fn do_create(
    home: &crate::home::ProfileHome,
    root: &Path,
    name: &str,
    content: &str,
    category: Option<&str>,
) -> Value {
    if name.is_empty() {
        return err("Skill name is required.");
    }
    if !valid_name(name) {
        return err(invalid_name_error(name));
    }
    let category = category.map(str::trim).filter(|c| !c.is_empty());
    if let Some(cat) = category {
        if cat.contains('/') || cat.contains('\\') || !valid_category(cat) {
            return err(format!(
                "Invalid category '{cat}'. Use lowercase letters, numbers, hyphens, dots, and underscores. Must start with a letter or digit. Categories must be a single directory name."
            ));
        }
    }
    if let Err(e) = validate_frontmatter(content) {
        return err(e);
    }
    if let Err(e) = validate_content_size(content, "SKILL.md") {
        return err(e);
    }
    if secret_like(content) {
        return err("Refusing to write secret-like content to SKILL.md.");
    }
    if let Some(existing) = find_skill(root, &format!("{name}").as_str())
        .or_else(|| category.and_then(|c| find_skill(root, &format!("{c}/{name}"))))
    {
        return err(format!(
            "A skill named '{name}' already exists at {}.",
            existing.dir.display()
        ));
    }
    if let Err(e) = description_budget(content, None, config_desc_limit(home)) {
        return err(e);
    }
    let _ = ensure_root(root);
    let rel_dir = match category {
        Some(c) => format!("{c}/{name}"),
        None => name.to_owned(),
    };
    let dir = root.join(&rel_dir);
    if let Ok(meta) = fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return err(format!(
                "A skill named '{name}' already exists at {}.",
                dir.display()
            ));
        }
        if fs::read_dir(&dir)
            .map(|mut r| r.next().is_some())
            .unwrap_or(false)
        {
            return err(format!(
                "A skill named '{name}' already exists at {}.",
                dir.display()
            ));
        }
    }
    if let Err(e) = write_under(root, &dir.join("SKILL.md"), content) {
        return err(e);
    }
    let desc = description_of(content).unwrap_or_default();
    let mut out = Map::new();
    out.insert("success".into(), json!(true));
    out.insert("message".into(), json!(format!("Skill '{name}' created.")));
    out.insert("path".into(), json!(rel_dir));
    out.insert(
        "skill_md".into(),
        json!(dir.join("SKILL.md").to_string_lossy()),
    );
    out.insert(
        "_change".into(),
        json!({"description": clip(&desc, 120, "")}),
    );
    if let Some(c) = category {
        out.insert("category".into(), json!(c));
    }
    out.insert(
        "hint".into(),
        json!(format!(
            "To add reference files, templates, or scripts, use skill_manage(action='write_file', name='{name}', file_path='references/example.md', file_content='...')"
        )),
    );
    attach_lint(&mut out, &dir.join("SKILL.md"), None);
    Value::Object(out)
}

fn do_edit(home: &crate::home::ProfileHome, root: &Path, name: &str, content: &str) -> Value {
    if let Err(e) = validate_frontmatter(content) {
        return err(e);
    }
    if let Err(e) = validate_content_size(content, "SKILL.md") {
        return err(e);
    }
    let Some(entry) = find_skill(root, name) else {
        return err(skill_not_found(home, name, ""));
    };
    let skill_md = entry.dir.join("SKILL.md");
    if !skill_md.is_file() {
        return err(format!("SKILL.md not found in skill '{name}'."));
    }
    let before = read_text(&skill_md).unwrap_or_default();
    if let Err(e) = description_budget(content, Some(&before), config_desc_limit(home)) {
        return err(e);
    }
    if secret_like(content) {
        return err("Refusing to write secret-like content to SKILL.md.");
    }
    if let Err(e) = write_under(root, &skill_md, content) {
        return err(e);
    }
    let desc = description_of(content).unwrap_or_default();
    let mut out = Map::new();
    out.insert("success".into(), json!(true));
    out.insert(
        "message".into(),
        json!(format!("Skill '{name}' updated (full rewrite).")),
    );
    out.insert("path".into(), json!(entry.dir.to_string_lossy()));
    out.insert(
        "_change".into(),
        json!({"description": clip(&desc, 120, "")}),
    );
    attach_lint(&mut out, &skill_md, Some(&before));
    Value::Object(out)
}

fn validate_file_path(file_path: &str) -> Result<(), String> {
    if file_path.is_empty() {
        return Err("file_path is required.".into());
    }
    if file_path.split(['/', '\\']).any(|p| p == "..") {
        return Err("Path traversal ('..') is not allowed.".into());
    }
    let cleaned = file_path.trim_start_matches('/');
    let parts: Vec<&str> = cleaned
        .split('/')
        .filter(|p| !p.is_empty() && *p != ".")
        .collect();
    if !parts.is_empty()
        && parts[parts.len() - 1] == "SKILL.md"
        && (parts.len() == 1 || parts.len() == 2)
    {
        return Ok(());
    }
    if parts.is_empty() || !ALLOWED_SUBDIRS.contains(&parts[0]) {
        return Err(format!(
            "File must be under one of: assets, references, scripts, templates. Got: '{file_path}'"
        ));
    }
    if parts.len() < 2 {
        return Err(format!(
            "Provide a file path, not just a directory. Example: '{}/myfile.md'",
            parts[0]
        ));
    }
    Ok(())
}

fn find_matches(content: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut start = 0;
    while let Some(pos) = content[start..].find(needle) {
        let abs = start + pos;
        out.push(abs);
        start = abs + needle.len();
    }
    out
}

fn match_rows(content: &str, matches: &[usize]) -> String {
    let mut rows = Vec::new();
    for start in matches.iter().take(5) {
        let line_no = content[..*start].bytes().filter(|b| *b == b'\n').count() + 1;
        let line_start = content[..*start].rfind('\n').map(|i| i + 1).unwrap_or(0);
        let line_end = content[line_start..]
            .find('\n')
            .map(|i| line_start + i)
            .unwrap_or(content.len());
        let mut snippet = content[line_start..line_end].trim().to_owned();
        if char_len(&snippet) > 80 {
            snippet = clip(&snippet, 77, "...");
        }
        rows.push(format!("  L{line_no}: {snippet}"));
    }
    if matches.len() > 5 {
        rows.push(format!("  ... and {} more", matches.len() - 5));
    }
    rows.join("\n")
}

fn do_patch(home: &crate::home::ProfileHome, root: &Path, name: &str, args: &Value) -> Value {
    let content_rewrite = args
        .get("content")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    if let Some(content) = content_rewrite {
        return do_edit(home, root, name, content);
    }
    let Some(old_string) = args
        .get("old_string")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return err(PATCH_OLD_ERR);
    };
    let Some(new_string) = args.get("new_string").and_then(Value::as_str) else {
        return err(PATCH_NEW_ERR);
    };
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let Some(entry) = find_skill(root, name) else {
        return err(skill_not_found(home, name, ""));
    };
    let target_rel = file_path.unwrap_or("SKILL.md");
    if let Err(e) = validate_file_path(target_rel) {
        return err(e);
    }
    let target = entry.dir.join(target_rel.trim_start_matches('/'));
    let label = if target_rel == "SKILL.md" {
        "SKILL.md".to_owned()
    } else {
        target_rel.to_owned()
    };
    let Some(original) = read_text(&target) else {
        return err(format!("File '{target_rel}' not found in skill '{name}'."));
    };
    if old_string == new_string {
        return err(IDENTICAL_ERR);
    }
    if old_string.trim().is_empty() {
        return err("old_string is only whitespace — provide non-blank text to match. Set it to the exact existing text the replacement should replace (read the file first if unsure). Do not re-send this call unchanged.");
    }
    let matches = find_matches(&original, old_string);
    if matches.is_empty() {
        return json!({
            "success": false,
            "error": "Could not find a match for old_string in the file",
            "file_preview": clip(&original, 500, "..."),
        });
    }
    let replace_all = args
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if matches.len() > 1 && !replace_all {
        return err(format!(
            "Found {} matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n{}",
            matches.len(),
            match_rows(&original, &matches)
        ));
    }
    let new_content = if replace_all {
        original.replace(old_string, new_string)
    } else {
        let pos = matches[0];
        format!(
            "{}{}{}",
            &original[..pos],
            new_string,
            &original[pos + old_string.len()..]
        )
    };
    if let Err(e) = validate_content_size(&new_content, &label) {
        return err(e);
    }
    if target_rel == "SKILL.md" {
        if let Err(e) = validate_frontmatter(&new_content) {
            return err(format!("Patch would break SKILL.md structure: {e}"));
        }
    }
    if target_rel.eq_ignore_ascii_case("SKILL.md")
        || target.file_name().and_then(|f| f.to_str()) == Some("SKILL.md")
    {
        if let Err(e) = description_budget(&new_content, Some(&original), config_desc_limit(home)) {
            return err(e);
        }
    }
    if secret_like(new_string) {
        return err("Refusing to write secret-like content.");
    }
    if let Err(e) = write_under(root, &target, &new_content) {
        return err(e);
    }
    let count = if replace_all { matches.len() } else { 1 };
    let mut out = Map::new();
    out.insert("success".into(), json!(true));
    out.insert(
        "message".into(),
        json!(format!(
            "Patched {label} in skill '{name}' ({count} replacement{}).",
            if count > 1 { "s" } else { "" }
        )),
    );
    out.insert(
        "_change".into(),
        json!({"old": clip(old_string, 200, "…"), "new": clip(new_string, 200, "…")}),
    );
    if target.file_name().and_then(|f| f.to_str()) == Some("SKILL.md") {
        attach_lint(&mut out, &target, Some(&original));
    }
    Value::Object(out)
}

fn do_write_file(home: &crate::home::ProfileHome, root: &Path, name: &str, args: &Value) -> Value {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if let Err(e) = validate_file_path(file_path) {
        return err(e);
    }
    let Some(file_content) = args.get("file_content").and_then(Value::as_str) else {
        return err("file_content is required.");
    };
    let bytes = file_content.len();
    if bytes > MAX_SKILL_FILE_BYTES {
        return err(format!(
            "File content is {} bytes (limit: {} bytes / 1 MiB). Consider splitting into smaller files.",
            comma_usize(bytes), comma_usize(MAX_SKILL_FILE_BYTES)
        ));
    }
    if let Err(e) = validate_content_size(file_content, file_path) {
        return err(e);
    }
    let Some(entry) = find_skill(root, name) else {
        return err(skill_not_found(
            home,
            name,
            " Create it first with action='create'.",
        ));
    };
    let rel = normalize_rel(file_path.trim_start_matches('/'));
    let target = entry.dir.join(&rel);
    let is_skill_md = target.file_name().and_then(|f| f.to_str()) == Some("SKILL.md");
    if is_skill_md {
        let before = read_text(&target);
        if let Err(e) = description_budget(file_content, before.as_deref(), config_desc_limit(home))
        {
            return err(e);
        }
    }
    if secret_like(file_content) {
        return err("Refusing to write secret-like content.");
    }
    if let Err(e) = write_under(root, &target, file_content) {
        return err(e);
    }
    let mut out = Map::new();
    out.insert("success".into(), json!(true));
    out.insert(
        "message".into(),
        json!(format!("File '{rel}' written to skill '{name}'.")),
    );
    out.insert("path".into(), json!(target.to_string_lossy()));
    if is_skill_md {
        attach_lint(&mut out, &target, None);
    }
    Value::Object(out)
}

fn do_remove_file(home: &crate::home::ProfileHome, root: &Path, name: &str, args: &Value) -> Value {
    let file_path = args
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if let Err(e) = validate_file_path(file_path) {
        return err(e);
    }
    let Some(entry) = find_skill(root, name) else {
        return err(skill_not_found(
            home,
            name,
            " Create it first with action='create'.",
        ));
    };
    let rel = normalize_rel(file_path.trim_start_matches('/'));
    let target = entry.dir.join(&rel);
    let exists = fs::symlink_metadata(&target)
        .map(|m| m.is_file() && !m.file_type().is_symlink())
        .unwrap_or(false);
    if !exists {
        let files = support_files(&entry.dir);
        let mut out = Map::new();
        out.insert("success".into(), json!(false));
        out.insert(
            "error".into(),
            json!(format!("File '{file_path}' not found in skill '{name}'.")),
        );
        out.insert(
            "available_files".into(),
            if files.is_empty() {
                Value::Null
            } else {
                json!(files)
            },
        );
        return Value::Object(out);
    }
    if let Err(e) = fs::remove_file(&target) {
        return err(format!("Cannot remove '{file_path}': {e}"));
    }
    let mut parent = target.parent().map(Path::to_path_buf);
    while let Some(dir) = parent {
        if dir == entry.dir || !dir.starts_with(&entry.dir) {
            break;
        }
        if fs::read_dir(&dir)
            .map(|mut r| r.next().is_none())
            .unwrap_or(false)
        {
            let _ = fs::remove_dir(&dir);
            parent = dir.parent().map(Path::to_path_buf);
        } else {
            break;
        }
    }
    json!({"success": true, "message": format!("File '{file_path}' removed from skill '{name}'.")})
}

fn do_delete(
    home: &crate::home::ProfileHome,
    root: &Path,
    name: &str,
    absorbed: Option<&str>,
) -> Value {
    let Some(entry) = find_skill(root, name) else {
        return err(skill_not_found(home, name, ""));
    };
    let absorbed = absorbed.map(str::trim).filter(|s| !s.is_empty());
    if let Some(target) = absorbed {
        if target == name || target == entry.name {
            return err(format!(
                "absorbed_into='{target}' cannot equal the skill being deleted."
            ));
        }
        if find_skill(root, target).is_none() {
            return err(format!(
                "absorbed_into='{target}' does not exist. Create or patch the umbrella skill first, then retry the delete."
            ));
        }
    }
    if let Err(e) = fs::remove_dir_all(&entry.dir) {
        return err(format!("Cannot delete skill '{name}': {e}"));
    }
    if let Some(cat) = &entry.category {
        let cat_dir = root.join(cat);
        if cat_dir != root
            && fs::read_dir(&cat_dir)
                .map(|mut r| r.next().is_none())
                .unwrap_or(false)
        {
            let _ = fs::remove_dir(&cat_dir);
        }
    }
    let note = absorbed
        .map(|t| format!(" Content absorbed into '{t}'."))
        .unwrap_or_default();
    json!({"success": true, "message": format!("Skill '{name}' deleted.{note}")})
}

fn ledger_enabled(home: &crate::home::ProfileHome) -> bool {
    let Ok(cfg) = crate::config::load(home, false) else {
        return true;
    };
    crate::config::get(&cfg, "skills")
        .and_then(|skills| skills.get("ledger"))
        .map(|value| yaml_truthy(Some(value)))
        .unwrap_or(true)
}

fn hex_digest(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn store_blob(home: &crate::home::ProfileHome, data: &[u8]) -> Result<String, String> {
    let digest = hex_digest(data);
    let dir = home.home.join(".curator_backups").join("blobs");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let dest = dir.join(&digest);
    if fs::symlink_metadata(&dest)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return Err(format!("{} is a symlink", dest.display()));
    }
    if let Ok(existing) = fs::read(&dest) {
        if hex_digest(&existing) == digest {
            return Ok(digest);
        }
    }
    let seq = LEDGER_TEMP.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".tmp-{}-{seq}-{digest}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&tmp).map_err(|error| error.to_string())?;
    if let Err(error) = file.write_all(data).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    drop(file);
    #[cfg(windows)]
    let _ = fs::remove_file(&dest);
    if let Err(error) = fs::rename(&tmp, &dest) {
        let _ = fs::remove_file(&tmp);
        return Err(error.to_string());
    }
    Ok(digest)
}

fn collect_ledger_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let read = fs::read_dir(dir).map_err(|error| error.to_string())?;
    for item in read {
        let item = item.map_err(|error| error.to_string())?;
        let path = item.path();
        let meta = fs::symlink_metadata(&path).map_err(|error| error.to_string())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            let name = item.file_name();
            let name = name.to_string_lossy();
            let name = name.as_ref();
            if TRANSIENT_DIRS.contains(&name) {
                continue;
            }
            collect_ledger_files(&path, out)?;
        } else if meta.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

fn snapshot_paths(
    home: &crate::home::ProfileHome,
    root: Option<&Path>,
) -> Result<Vec<Value>, String> {
    let Some(root) = root else {
        return Ok(Vec::new());
    };
    let mut files: Vec<PathBuf> = Vec::new();
    if root.is_file() {
        files.push(root.to_path_buf());
    } else if root.is_dir() {
        collect_ledger_files(root, &mut files)?;
    }
    files.sort();
    let mut out = Vec::with_capacity(files.len());
    for path in files {
        let data = fs::read(&path).map_err(|error| error.to_string())?;
        let sha = store_blob(home, &data)?;
        out.push(json!({"path": path.to_string_lossy(), "sha256": sha}));
    }
    Ok(out)
}

fn ledger_delta(before: Vec<Value>, after: Vec<Value>) -> (Vec<Value>, Vec<Value>) {
    let sha_of = |items: &[Value]| -> HashMap<String, String> {
        items
            .iter()
            .filter_map(|item| {
                Some((
                    item.get("path")?.as_str()?.to_owned(),
                    item.get("sha256")?.as_str()?.to_owned(),
                ))
            })
            .collect()
    };
    let before_sha = sha_of(&before);
    let after_sha = sha_of(&after);
    let unchanged: HashSet<String> = before_sha
        .iter()
        .filter(|(path, sha)| after_sha.get(*path) == Some(*sha))
        .map(|(path, _)| path.clone())
        .collect();
    let keep = |items: Vec<Value>| -> Vec<Value> {
        items
            .into_iter()
            .filter(|item| {
                !item
                    .get("path")
                    .and_then(Value::as_str)
                    .map(|path| unchanged.contains(path))
                    .unwrap_or(false)
            })
            .collect()
    };
    (keep(before), keep(after))
}

fn ledger_id() -> String {
    let mut bytes = [0u8; 6];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ledger_capture(home: &crate::home::ProfileHome, root: &Path, name: &str) -> Option<Vec<Value>> {
    if !ledger_enabled(home) {
        return None;
    }
    match find_skill(root, name) {
        Some(entry) => snapshot_paths(home, Some(&entry.dir)).ok(),
        None => Some(Vec::new()),
    }
}

fn record_ledger_mutation(
    home: &crate::home::ProfileHome,
    root: &Path,
    action: &str,
    name: &str,
    before: Option<Vec<Value>>,
    args: &Value,
) {
    if !ledger_enabled(home) {
        return;
    }
    let Some(before) = before else {
        return;
    };
    let after = match find_skill(root, name) {
        Some(entry) => snapshot_paths(home, Some(&entry.dir)).unwrap_or_default(),
        None => Vec::new(),
    };
    let (before, after) = ledger_delta(before, after);
    let mut evidence = Map::new();
    if action == "delete" {
        let absorbed = args
            .get("absorbed_into")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|target| !target.is_empty())
            .map(|target| json!(target))
            .unwrap_or(Value::Null);
        evidence.insert("absorbed_into".into(), absorbed);
        evidence.insert("archived".into(), json!(false));
    } else if let Some(file_path) = args
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|path| !path.is_empty())
    {
        evidence.insert("file_path".into(), json!(file_path));
    }
    let actor = if crate::write_approval::is_background_review(home) {
        "curator"
    } else {
        "agent"
    };
    let entry = json!({
        "id": ledger_id(),
        "ts": chrono::Utc::now().to_rfc3339(),
        "actor": actor,
        "action": action,
        "skill": name,
        "evidence": Value::Object(evidence),
        "before": before,
        "after": after,
    });
    let line = format!("{entry}\n");
    if fs::symlink_metadata(root)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        return;
    }
    let _ = fs::create_dir_all(root);
    let ledger_path = root.join(LEDGER_FILE);
    if fs::symlink_metadata(&ledger_path)
        .map(|meta| meta.file_type().is_symlink() || !meta.is_file())
        .unwrap_or(false)
    {
        return;
    }
    let mut options = fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let Ok(mut file) = options.open(&ledger_path) else {
        return;
    };
    let _ = file.write_all(line.as_bytes());
}

fn execute_action(
    home: &crate::home::ProfileHome,
    root: &Path,
    action: &str,
    name: &str,
    args: &Value,
) -> Value {
    let before = ledger_capture(home, root, name);
    let result = match action {
        "create" => do_create(
            home,
            root,
            name,
            args.get("content").and_then(Value::as_str).unwrap_or(""),
            args.get("category").and_then(Value::as_str),
        ),
        "edit" => do_edit(
            home,
            root,
            name,
            args.get("content").and_then(Value::as_str).unwrap_or(""),
        ),
        "patch" => do_patch(home, root, name, args),
        "write_file" => do_write_file(home, root, name, args),
        "remove_file" => do_remove_file(home, root, name, args),
        "delete" => do_delete(
            home,
            root,
            name,
            args.get("absorbed_into").and_then(Value::as_str),
        ),
        other => err(format!(
            "Unknown action '{other}'. Use: create, edit, patch, delete, write_file, remove_file"
        )),
    };
    if result
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        record_ledger_mutation(home, root, action, name, before, args);
    }
    result
}

fn flat_handler(home: &crate::home::ProfileHome, root: &Path, arguments: &Value) -> Value {
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some(shape) = op_shape_error(action, arguments) {
        return err(shape);
    }
    let raw_name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
    let name_to_validate = if action == "create" || raw_name.is_empty() {
        raw_name.to_owned()
    } else {
        Path::new(raw_name)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| raw_name.to_owned())
    };
    if name_to_validate.is_empty() {
        return err("Skill name is required.");
    }
    if !valid_name(&name_to_validate) {
        return err(invalid_name_error(&name_to_validate));
    }
    let action = normalize_action(action);
    execute_action(home, root, action, raw_name, arguments)
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), String> {
    fs::create_dir_all(dst).map_err(|e| e.to_string())?;
    let rd = fs::read_dir(src).map_err(|e| e.to_string())?;
    for item in rd.flatten() {
        let p = item.path();
        let meta = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let to = dst.join(item.file_name());
        if meta.is_dir() {
            copy_tree(&p, &to)?;
        } else if meta.is_file() {
            fs::copy(&p, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn batch_validate(
    root: &Path,
    operations: &[Value],
    default_name: Option<&str>,
) -> Result<Vec<(String, String)>, String> {
    let mut names: Vec<String> = Vec::new();
    let mut out = Vec::new();
    const BATCHABLE: [&str; 4] = ["create", "patch", "remove_file", "write_file"];
    for (i, op) in operations.iter().enumerate() {
        let Some(obj) = op.as_object() else {
            return Err(format!("operations[{i}] needs an 'action'."));
        };
        let action = obj.get("action").and_then(Value::as_str).unwrap_or("");
        if action.is_empty() {
            return Err(format!("operations[{i}] needs an 'action'."));
        }
        if !BATCHABLE.contains(&action) {
            return Err(format!(
                "operations[{i}]: unknown action '{action}'. Batchable: create, patch, remove_file, write_file; delete must be sole."
            ));
        }
        let nm = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(default_name)
            .unwrap_or("");
        if nm.is_empty() {
            return Err(format!(
                "operations[{i}] needs a 'name' (the skill it targets)."
            ));
        }
        if let Some(shape) = op_shape_error(action, op) {
            return Err(format!("operations[{i}] ({action} on '{nm}'): {shape}"));
        }
        if action == "create" {
            if let Some(cat) = obj
                .get("category")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty())
            {
                if cat.contains('/') || cat.contains('\\') || !valid_category(cat) {
                    return Err(format!(
                        "operations[{i}] (create on '{nm}'): Invalid category '{cat}'. Use lowercase letters, numbers, hyphens, dots, and underscores. Must start with a letter or digit. Categories must be a single directory name."
                    ));
                }
            }
            if names.iter().any(|n| n == nm) {
                return Err(format!(
                    "operations[{i}]: create for '{nm}' must precede that skill's other ops."
                ));
            }
        }
        names.push(nm.to_owned());
        out.push((action.to_owned(), nm.to_owned()));
    }
    let _ = root;
    Ok(out)
}

fn check_clobber(operations: &[Value], actions: &[(String, String)]) -> Result<(), String> {
    let mut touched: HashSet<(String, String)> = HashSet::new();
    for (i, (op, (action, nm))) in operations.iter().zip(actions.iter()).enumerate() {
        let content_truthy = op
            .get("content")
            .and_then(Value::as_str)
            .map(|s| !s.is_empty())
            .unwrap_or(false);
        let full_rewrite = action == "patch" && content_truthy;
        let destructive =
            matches!(action.as_str(), "create" | "write_file" | "remove_file") || full_rewrite;
        let fp = op
            .get("file_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let target = if matches!(action.as_str(), "create") || full_rewrite || fp.is_empty() {
            "SKILL.md".to_owned()
        } else {
            normalize_rel(fp.trim_start_matches('/'))
        };
        if !touched.insert((nm.clone(), target.clone())) && destructive {
            return Err(format!(
                "operations[{i}]: {action} on '{target}' of skill '{nm}' — an earlier op in this batch already touched that file, and this op would silently discard its work. One destructive op (write_file/remove_file/full rewrite) per file per batch; put it first, or fold the change in. Patch chains are fine."
            ));
        }
    }
    Ok(())
}

fn batch_handler(home: &crate::home::ProfileHome, root: &Path, arguments: &Value) -> Value {
    let Some(raw_ops) = arguments.get("operations") else {
        return err("operations must be a non-empty array.");
    };
    let Some(operations) = raw_ops.as_array() else {
        return err("operations must be a non-empty array.");
    };
    if operations.is_empty() {
        return err("operations must be a non-empty array.");
    }
    if operations.len() > 20 {
        return err("operations is capped at 20 ops per call.");
    }
    let default_name = arguments
        .get("name")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let has_delete = operations
        .iter()
        .any(|op| op.get("action").and_then(Value::as_str) == Some("delete"));
    if has_delete {
        if operations.len() != 1 {
            return err("delete must be the SOLE op in its call — it doesn't compose with other ops' rollback.");
        }
        let op = &operations[0];
        let nm = op
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(default_name);
        let Some(nm) = nm else {
            return err("operations[0] (delete) needs a 'name'.");
        };
        let name_ok = valid_name(
            Path::new(nm)
                .file_name()
                .and_then(|f| f.to_str())
                .unwrap_or(nm),
        );
        if !name_ok {
            return err(invalid_name_error(nm));
        }
        return execute_action(home, root, "delete", nm, op);
    }
    let actions = match batch_validate(root, operations, default_name) {
        Ok(a) => a,
        Err(e) => return err(e),
    };
    if let Err(e) = check_clobber(operations, &actions) {
        return err(e);
    }
    let _ = ensure_root(root);
    let stamp = format!(
        ".batch-snap-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    );
    let snap_root = root.join(&stamp);
    let mut targets: Vec<(String, PathBuf)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for (i, (action, nm)) in actions.iter().enumerate() {
        if !seen.insert(nm.clone()) {
            continue;
        }
        let target = if let Some(entry) = find_skill(root, nm) {
            entry.dir
        } else if action == "create" {
            let cat = operations[i]
                .get("category")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|c| !c.is_empty());
            match cat {
                Some(c) => root.join(c).join(nm),
                None => root.join(nm),
            }
        } else {
            root.join(nm)
        };
        let snap = snap_root.join(format!("{i}"));
        let existed = target.is_dir();
        if existed {
            if copy_tree(&target, &snap).is_err() {
                let _ = fs::remove_dir_all(&snap_root);
                return err("operations failed: cannot snapshot target skills.");
            }
        }
        targets.push((
            format!(
                "{}|{}|{}",
                nm,
                target.to_string_lossy(),
                if existed { "1" } else { "0" }
            ),
            snap,
        ));
    }
    let mut results: Vec<Value> = Vec::new();
    for (i, op) in operations.iter().enumerate() {
        let (action, nm) = &actions[i];
        let result = execute_action(home, root, action, nm, op);
        let success = result
            .get("success")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !success {
            for (meta, snap) in &targets {
                let mut parts = meta.splitn(3, '|');
                let _nm = parts.next();
                let target = PathBuf::from(parts.next().unwrap_or(""));
                let existed = parts.next() == Some("1");
                if existed {
                    let _ = fs::remove_dir_all(&target);
                    let _ = copy_tree(snap, &target);
                } else {
                    let _ = fs::remove_dir_all(&target);
                }
            }
            let _ = fs::remove_dir_all(&snap_root);
            let error_text = result
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("unknown error");
            let mut fail = Map::new();
            fail.insert("success".into(), json!(false));
            fail.insert(
                "error".into(),
                json!(format!(
                    "operations[{i}] ({action} on '{nm}') failed: {error_text} — batch aborted, all touched skills rolled back."
                )),
            );
            fail.insert("failed_index".into(), json!(i));
            fail.insert("completed_before_failure".into(), json!(i));
            if let Some(obj) = result.as_object() {
                for (k, v) in obj {
                    if k != "success" && k != "error" && !v.is_null() {
                        fail.entry(k.clone()).or_insert_with(|| v.clone());
                    }
                }
            }
            return Value::Object(fail);
        }
        let mut entry = Map::new();
        entry.insert("name".into(), json!(nm));
        entry.insert("action".into(), json!(action));
        entry.insert(
            "file_path".into(),
            op.get("file_path").cloned().unwrap_or(Value::Null),
        );
        entry.insert("success".into(), json!(true));
        if let Some(obj) = result.as_object() {
            for k in ["lint_warnings", "lint_hint"] {
                if let Some(v) = obj.get(k) {
                    if !v.is_null() {
                        entry.insert(k.into(), v.clone());
                    }
                }
            }
        }
        results.push(Value::Object(entry));
    }
    let _ = fs::remove_dir_all(&snap_root);
    json!({"success": true, "operations_applied": results.len(), "results": results})
}

fn run_skill_manage_ungated(home: &crate::home::ProfileHome, arguments: &Value) -> Value {
    let root = root_of(home);
    match arguments.get("operations") {
        Some(v) if !v.is_null() => batch_handler(home, &root, arguments),
        _ => flat_handler(home, &root, arguments),
    }
}

fn stage_skill_write(home: &crate::home::ProfileHome, arguments: &Value) -> Value {
    let decision = crate::write_approval::evaluate_gate(home, crate::write_approval::SKILLS);
    if decision.allow {
        return run_skill_manage_ungated(home, arguments);
    }
    if decision.blocked {
        return err(&decision.message);
    }
    let root = root_of(home);
    let is_batch = matches!(arguments.get("operations"), Some(v) if !v.is_null());
    if is_batch {
        let Some(operations) = arguments.get("operations").and_then(Value::as_array) else {
            return err("operations must be a non-empty array.");
        };
        if operations.is_empty() {
            return err("operations must be a non-empty array.");
        }
        if operations.len() > 20 {
            return err("operations is capped at 20 ops per call.");
        }
        let default_name = arguments
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let has_delete = operations
            .iter()
            .any(|op| op.get("action").and_then(Value::as_str) == Some("delete"));
        let (payload, gist) = if has_delete {
            if operations.len() != 1 {
                return err("delete must be the SOLE op in its call — it doesn't compose with other ops' rollback.");
            }
            let op = &operations[0];
            let nm = op
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or(default_name);
            let Some(nm) = nm else {
                return err("operations[0] (delete) needs a 'name'.");
            };
            (
                crate::write_approval::flat_skill_payload("delete", nm, op),
                crate::write_approval::skill_gist("delete", nm, "", "", "", ""),
            )
        } else {
            let actions = match batch_validate(&root, operations, default_name) {
                Ok(actions) => actions,
                Err(error) => return err(&error),
            };
            if let Err(error) = check_clobber(operations, &actions) {
                return err(&error);
            }
            let acts: Vec<&str> = actions.iter().map(|(action, _)| action.as_str()).collect();
            let names: BTreeSet<&str> = actions.iter().map(|(_, name)| name.as_str()).collect();
            let joined_names: Vec<&str> = names.into_iter().collect();
            let gist = format!(
                "batch({} ops: {}) on {}",
                operations.len(),
                acts.join(", "),
                joined_names.join(", ")
            );
            (json!({"action": "batch", "operations": operations}), gist)
        };
        let record = crate::write_approval::stage_write(
            home,
            crate::write_approval::SKILLS,
            payload,
            &gist,
            &crate::write_approval::current_origin(home),
        );
        let mut response = crate::write_approval::staged_response(&record, &decision);
        response["gist"] = json!(gist);
        return response;
    }
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("");
    // The oracle gates only known actions; an unknown action fails normally instead
    // of staging something approval could never apply.
    if !matches!(
        action,
        "create" | "edit" | "patch" | "delete" | "write_file" | "remove_file"
    ) {
        return run_skill_manage_ungated(home, arguments);
    }
    let name = arguments.get("name").and_then(Value::as_str).unwrap_or("");
    let gist = crate::write_approval::skill_gist(
        action,
        name,
        arguments
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or(""),
        arguments
            .get("file_path")
            .and_then(Value::as_str)
            .unwrap_or(""),
        arguments
            .get("old_string")
            .and_then(Value::as_str)
            .unwrap_or(""),
        arguments
            .get("new_string")
            .and_then(Value::as_str)
            .unwrap_or(""),
    );
    let payload = crate::write_approval::flat_skill_payload(action, name, arguments);
    let record = crate::write_approval::stage_write(
        home,
        crate::write_approval::SKILLS,
        payload,
        &gist,
        &crate::write_approval::current_origin(home),
    );
    let mut response = crate::write_approval::staged_response(&record, &decision);
    response["gist"] = json!(gist);
    response
}

/// Skill install directory for `/skills diff` base lookup.
pub(crate) fn installed_skill_dir(home: &crate::home::ProfileHome, name: &str) -> Option<PathBuf> {
    find_skill(&root_of(home), name).map(|entry| entry.dir)
}

/// Replay an approved skill pending payload through the normal handler with the
/// write gate bypassed.
pub(crate) fn apply_skill_pending(home: &crate::home::ProfileHome, payload: &Value) -> Value {
    let mut arguments = Map::new();
    let action = payload.get("action").cloned().unwrap_or_else(|| json!(""));
    let name = payload.get("name").cloned().unwrap_or_else(|| json!(""));
    arguments.insert("action".to_owned(), action);
    arguments.insert("name".to_owned(), name);
    for key in [
        "content",
        "category",
        "file_path",
        "file_content",
        "old_string",
        "new_string",
        "absorbed_into",
    ] {
        if let Some(value) = payload.get(key) {
            if !value.is_null() {
                arguments.insert(key.to_owned(), value.clone());
            }
        }
    }
    if let Some(replace_all) = payload.get("replace_all") {
        arguments.insert("replace_all".to_owned(), replace_all.clone());
    }
    if let Some(operations) = payload.get("operations") {
        if !operations.is_null() {
            arguments.insert("operations".to_owned(), operations.clone());
        }
    }
    run_skill_manage_ungated(home, &Value::Object(arguments))
}

fn skill_manage_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let value =
        if crate::write_approval::write_approval_enabled(&home, crate::write_approval::SKILLS) {
            stage_skill_write(&home, arguments)
        } else {
            run_skill_manage_ungated(&home, arguments)
        };
    Ok(value)
}
