//! `skills_list`, `skill_view`, and `skill_manage` over the selected
//! profile's own `skills/` root.
//!
//! Ported from the oracle's `tools/skills_tool.py` and
//! `tools/skill_manager_tool.py` observable contract: tier-1 name/description
//! listing sorted by (category, name), bounded `SKILL.md` view with
//! `linked_files`, frontmatter validation (name + description ≤1024 chars +
//! non-empty body), create/patch/write_file/remove_file/delete with
//! supporting files confined to `references|templates|scripts|assets`, and
//! batch atomicity (any failure rolls back every touched skill).
//!
//! Fail-closed divergences, stated plainly: profile `skills/` root only (no
//! external dirs, project tier, or plugin skills — plugin-qualified names are
//! rejected explicitly); symlinks are refused, never followed, so a skill
//! cannot escape the root through a link; patch matching is exact-substring
//! (the oracle's fuzzy matcher, approval staging, read-before-write guard,
//! and usage ledger have no equivalent in this lane); secret-like content is
//! rejected before it reaches disk.

use super::profile::{
    atomic_write_private, bound_home, char_len, ensure_real_dir, read_bounded_text, truncate_chars,
    validate_relative_lookup,
};
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_NAME_LENGTH: usize = 64;
const MAX_DESCRIPTION_LENGTH: usize = 1024;
const MAX_SKILL_CONTENT_CHARS: usize = 100_000;
const MAX_SKILL_FILE_BYTES: usize = 1_048_576;
const MAX_READ_BYTES: usize = 2_000_000;
const MAX_FRONTMATTER_BYTES: usize = 16_384;
const MAX_SCAN_DIRS: usize = 2048;
const MAX_SCAN_SKILLS: usize = 512;
const MAX_SNAPSHOT_BYTES: usize = 8 * 1024 * 1024;
const ALLOWED_SUBDIRS: [&str; 4] = ["references", "templates", "scripts", "assets"];
const LINKED_SUBDIRS: [&str; 4] = ["references", "templates", "assets", "scripts"];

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
                "The skill name (use skills_list to see available skills). Bare names and 'category/name' paths resolve under the profile skills root.",
            )
            .property_documented(
                "file_path",
                PropertySchema::plain_string(),
                "OPTIONAL: Path to a linked file within the skill (e.g., 'references/api.md'). Omit to get the main SKILL.md content.",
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
            PropertySchema::object_array(op_props, &["name", "action"]),
            "Batch of skill operations, applied atomically.",
        )
        // Legacy flat single-op shape (oracle compat): one operation's fields at top level.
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

// ── Shared helpers ──────────────────────────────────────────────────────────

fn root_of(home: &crate::home::ProfileHome) -> PathBuf {
    home.home.join("skills")
}

fn err(message: impl Into<String>) -> Value {
    json!({ "success": false, "error": message.into() })
}

fn valid_segment(segment: &str) -> bool {
    // Oracle VALID_NAME_RE = ^[a-z0-9][a-z0-9._-]*$ with a 64-char cap.
    !segment.is_empty()
        && segment.len() <= MAX_NAME_LENGTH
        && segment.chars().enumerate().all(|(index, c)| {
            c.is_ascii_lowercase()
                || c.is_ascii_digit()
                || (index > 0 && matches!(c, '.' | '_' | '-'))
        })
}

fn posix_rel(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .components()
        .map(|component| component.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

/// Split a SKILL.md into (frontmatter block lines, body). Returns None when
/// the leading `---` fence is absent or unclosed.
fn split_frontmatter(content: &str) -> Option<(String, &str)> {
    let mut lines = content.lines();
    let first = lines.next()?;
    if first.trim() != "---" {
        return None;
    }
    let mut block = String::new();
    let mut rest_start = None;
    let mut offset = first.len();
    for line in &mut lines {
        offset += 1; // newline
        if line.trim() == "---" {
            rest_start = Some(offset + line.len());
            break;
        }
        block.push_str(line);
        block.push('\n');
        offset += line.len();
    }
    let start = rest_start?;
    Some((block, &content[start..]))
}

fn parse_frontmatter(content: &str) -> Option<(Option<String>, String, BTreeSet<String>)> {
    let (block, _body) = split_frontmatter(content)?;
    let value: serde_yaml::Value = serde_yaml::from_str(&block).ok()?;
    let mapping = value.as_mapping()?;
    let scalar = |key: &str| -> Option<String> {
        mapping
            .get(serde_yaml::Value::String(key.to_owned()))
            .map(crate::config::scalar_text)
    };
    let name = scalar("name").filter(|text| !text.is_empty());
    let description = scalar("description").unwrap_or_default();
    let mut tags = BTreeSet::new();
    if let Some(seq) = mapping
        .get(serde_yaml::Value::String("tags".to_owned()))
        .and_then(serde_yaml::Value::as_sequence)
    {
        for item in seq {
            let text = crate::config::scalar_text(item);
            if !text.is_empty() {
                tags.insert(text);
            }
        }
    }
    Some((name, description, tags))
}

/// Validate create/rewrite content the way the oracle's `_validate_frontmatter`
/// does: fenced YAML mapping with name + description (≤1024 chars) and a
/// non-empty body; the frontmatter name must match the target skill name.
fn validate_skill_content(content: &str, expected_name: &str) -> Result<(), String> {
    if char_len(content) > MAX_SKILL_CONTENT_CHARS {
        return Err(format!(
            "Skill content exceeds the {MAX_SKILL_CONTENT_CHARS}-character limit."
        ));
    }
    let Some((block, body)) = split_frontmatter(content) else {
        return Err(
            "SKILL.md must start with a '---' frontmatter fence and close it with a second '---'."
                .to_owned(),
        );
    };
    let value: serde_yaml::Value = serde_yaml::from_str(&block)
        .map_err(|error| format!("Frontmatter is not valid YAML: {error}"))?;
    let Some(mapping) = value.as_mapping() else {
        return Err("Frontmatter must be a YAML mapping with 'name' and 'description'.".to_owned());
    };
    let get = |key: &str| {
        mapping
            .get(serde_yaml::Value::String(key.to_owned()))
            .map(crate::config::scalar_text)
    };
    let name = get("name").unwrap_or_default();
    if name.is_empty() {
        return Err("Frontmatter is missing a non-empty 'name'.".to_owned());
    }
    if name != expected_name {
        return Err(format!(
            "Frontmatter name '{name}' does not match the skill name '{expected_name}'."
        ));
    }
    let description = get("description").unwrap_or_default();
    if description.is_empty() {
        return Err("Frontmatter is missing a non-empty 'description'.".to_owned());
    }
    if char_len(&description) > MAX_DESCRIPTION_LENGTH {
        return Err(format!(
            "Frontmatter description exceeds the {MAX_DESCRIPTION_LENGTH}-character limit."
        ));
    }
    if body.trim().is_empty() {
        return Err("Skill body after the frontmatter must not be empty.".to_owned());
    }
    Ok(())
}

fn read_prefix(path: &Path, max_bytes: usize) -> Result<String, String> {
    let metadata = fs::symlink_metadata(path)
        .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    let file =
        fs::File::open(path).map_err(|error| format!("cannot open {}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[derive(Clone, Debug)]
struct SkillEntry {
    /// Absolute skill directory under the root.
    dir: PathBuf,
    /// Directory path relative to the skills root (posix separators).
    rel_dir: String,
    name: String,
    description: String,
    category: Option<String>,
}

fn category_of(rel_dir: &Path) -> Option<String> {
    let mut components = rel_dir.components();
    let first = components.next()?;
    if components.next().is_some() {
        Some(first.as_os_str().to_string_lossy().into_owned())
    } else {
        None
    }
}

fn entry_for(root: &Path, dir: &Path) -> Result<Option<SkillEntry>, String> {
    let skill_md = dir.join("SKILL.md");
    let metadata = match fs::symlink_metadata(&skill_md) {
        Ok(metadata) => metadata,
        Err(_) => return Ok(None),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Ok(None);
    }
    let head = read_prefix(&skill_md, MAX_FRONTMATTER_BYTES).unwrap_or_default();
    let (front_name, description, _tags) =
        parse_frontmatter(&head).unwrap_or((None, String::new(), BTreeSet::new()));
    let dir_name = dir
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let rel = dir.strip_prefix(root).unwrap_or(dir).to_path_buf();
    let (description, _) = truncate_chars(&description, MAX_DESCRIPTION_LENGTH);
    Ok(Some(SkillEntry {
        dir: dir.to_path_buf(),
        rel_dir: posix_rel(root, dir),
        name: front_name.unwrap_or(dir_name),
        description,
        category: category_of(&rel),
    }))
}

/// Scan the skills root for `SKILL.md` directories. Symlinked directories and
/// files are skipped outright (never followed), hidden directories are
/// skipped, and the walk is bounded in both breadth and depth.
fn scan_skills(root: &Path) -> Result<Vec<SkillEntry>, String> {
    match fs::symlink_metadata(root) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "skills root {} is not a real directory; refusing",
                    root.display()
                ));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot stat {}: {error}", root.display())),
    }
    let mut entries = Vec::new();
    let mut stack: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        visited += 1;
        if visited > MAX_SCAN_DIRS || entries.len() >= MAX_SCAN_SKILLS {
            break;
        }
        if let Some(entry) = entry_for(root, &dir)? {
            if dir != root {
                entries.push(entry);
            }
        }
        if depth >= 3 {
            continue;
        }
        let read_dir = match fs::read_dir(&dir) {
            Ok(read_dir) => read_dir,
            Err(_) => continue,
        };
        for child in read_dir.flatten() {
            let file_type = match child.file_type() {
                Ok(file_type) => file_type,
                Err(_) => continue,
            };
            if file_type.is_symlink() || !file_type.is_dir() {
                continue;
            }
            let name = child.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') {
                continue;
            }
            stack.push((child.path(), depth + 1));
        }
    }
    entries.sort_by(|a, b| {
        (
            a.category.as_deref().unwrap_or(""),
            a.name.as_str(),
            a.rel_dir.as_str(),
        )
            .cmp(&(
                b.category.as_deref().unwrap_or(""),
                b.name.as_str(),
                b.rel_dir.as_str(),
            ))
    });
    Ok(entries)
}

fn not_found(name: &str) -> String {
    format!("Skill '{name}' not found. Use skills_list to see available skills.")
}

/// Resolve a view/manage lookup name to a scanned skill directory. Accepts a
/// bare directory/frontmatter name or a `category/name` relative path.
/// Plugin-qualified names (`plugin:skill`) and traversal are rejected.
fn resolve_skill(root: &Path, name: &str) -> Result<SkillEntry, String> {
    let name = name.trim();
    if name.contains(':') {
        return Err(format!(
            "Skill '{name}' looks plugin-qualified; plugin skills are not available in this profile runtime. Use skills_list."
        ));
    }
    validate_relative_lookup(name)?;
    // Direct relative-path candidate first (category/name or bare dir).
    let candidate = root.join(name);
    if let Ok(Some(entry)) = entry_for(root, &candidate) {
        return Ok(entry);
    }
    let entries = scan_skills(root)?;
    let mut matches: Vec<SkillEntry> = entries
        .iter()
        .filter(|entry| entry.name == name)
        .cloned()
        .collect();
    if matches.is_empty() {
        matches = entries
            .iter()
            .filter(|entry| entry.rel_dir.rsplit('/').next() == Some(name))
            .cloned()
            .collect();
    }
    match matches.len() {
        0 => Err(not_found(name)),
        1 => Ok(matches.into_iter().next().expect("one match")),
        _ => Err(format!(
            "Skill name '{name}' is ambiguous ({} skills match); address it by its category/name path from skills_list.",
            matches.len()
        )),
    }
}

fn linked_files(skill_dir: &Path, root: &Path) -> Map<String, Value> {
    let mut out = Map::new();
    for subdir in LINKED_SUBDIRS {
        let base = skill_dir.join(subdir);
        let mut found = Vec::new();
        let mut stack = vec![(base, 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            if depth > 3 {
                continue;
            }
            let Ok(read_dir) = fs::read_dir(&dir) else {
                continue;
            };
            for child in read_dir.flatten() {
                let Ok(file_type) = child.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    stack.push((child.path(), depth + 1));
                } else if file_type.is_file() && found.len() < 200 {
                    found.push(posix_rel(skill_dir, &child.path()));
                }
            }
        }
        found.sort();
        let _ = root;
        out.insert(
            subdir.to_owned(),
            Value::Array(found.into_iter().map(Value::String).collect()),
        );
    }
    out
}

fn bounded_content(text: &str) -> (String, bool) {
    truncate_chars(text, MAX_SKILL_CONTENT_CHARS)
}

/// Read a skill file with the runtime secret scan applied by the caller where
/// the contract requires it. Missing/oversized/invalid-UTF8/symlink failures
/// are errors, never silent truncations of the stored bytes.
fn read_skill_file(path: &Path) -> Result<String, String> {
    read_bounded_text(path, MAX_READ_BYTES)?
        .ok_or_else(|| format!("{} does not exist", path.display()))
}

// ── skills_list ─────────────────────────────────────────────────────────────

fn skills_list_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let root = root_of(&home);
    let entries = match scan_skills(&root) {
        Ok(entries) => entries,
        Err(error) => return Ok(err(error)),
    };
    let category = arguments
        .get("category")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let filtered: Vec<&SkillEntry> = entries
        .iter()
        .filter(|entry| category.is_none() || entry.category.as_deref() == category)
        .collect();
    if filtered.is_empty() {
        return Ok(json!({
            "success": true,
            "skills": [],
            "categories": [],
            "count": 0,
            "message": "No skills found in skills/ directory.",
        }));
    }
    let mut categories = BTreeSet::new();
    let skills: Vec<Value> = filtered
        .iter()
        .map(|entry| {
            if let Some(category) = &entry.category {
                categories.insert(category.clone());
            }
            json!({
                "name": entry.name,
                "description": entry.description,
                "category": entry.category,
            })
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

// ── skill_view ──────────────────────────────────────────────────────────────

fn skill_view_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let root = root_of(&home);
    let name = arguments
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let entry = match resolve_skill(&root, name) {
        Ok(entry) => entry,
        Err(error) => return Ok(err(error)),
    };
    let skill_md = entry.dir.join("SKILL.md");
    let text = match read_skill_file(&skill_md) {
        Ok(text) => text,
        Err(error) => return Ok(err(error)),
    };
    let (_front_name, description, tags) =
        parse_frontmatter(&text).unwrap_or((None, String::new(), BTreeSet::new()));
    let (description, _) = truncate_chars(&description, MAX_DESCRIPTION_LENGTH);

    if let Some(file_path) = arguments
        .get("file_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        if file_path == "SKILL.md" {
            // Fall through to the main view below.
        } else {
            return Ok(view_linked_file(&entry, &root, file_path, &description));
        }
    }

    let (content, truncated) = bounded_content(&text);
    let linked = linked_files(&entry.dir, &root);
    let has_linked = linked.values().any(|value| {
        value
            .as_array()
            .map(|list| !list.is_empty())
            .unwrap_or(false)
    });
    let rel_path = posix_rel(&root, &skill_md);
    Ok(json!({
        "success": true,
        "name": entry.name,
        "description": description,
        "tags": tags.into_iter().collect::<Vec<_>>(),
        "related_skills": [],
        "content": content,
        "content_truncated": truncated,
        "path": rel_path,
        "skill_dir": entry.dir.to_string_lossy(),
        "linked_files": if has_linked { Value::Object(linked) } else { Value::Null },
        "usage_hint": if has_linked {
            json!("To view linked files, call skill_view(name, file_path) where file_path is e.g. 'references/api.md' or 'assets/config.yaml'")
        } else {
            Value::Null
        },
    }))
}

fn view_linked_file(entry: &SkillEntry, root: &Path, file_path: &str, description: &str) -> Value {
    let target = match validate_supporting_path(file_path) {
        Ok(SupportingTarget::Linked(rel)) => entry.dir.join(rel),
        Ok(SupportingTarget::SkillMd) => entry.dir.join("SKILL.md"),
        Err(error) => return err(error),
    };
    let metadata = match fs::symlink_metadata(&target) {
        Ok(metadata) => metadata,
        Err(_) => {
            return err(format!(
                "Linked file '{file_path}' not found in skill '{}'.",
                entry.name
            ));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return err(format!(
            "Linked file '{file_path}' is not a regular file; refusing."
        ));
    }
    // Canonical confinement: the resolved file must live inside the skill dir.
    let canonical_dir = match entry.dir.canonicalize() {
        Ok(path) => path,
        Err(error) => return err(format!("cannot resolve skill directory: {error}")),
    };
    let canonical = match target.canonicalize() {
        Ok(path) => path,
        Err(error) => return err(format!("cannot resolve '{file_path}': {error}")),
    };
    if !canonical.starts_with(&canonical_dir) {
        return err(format!(
            "Linked file '{file_path}' resolves outside the skill directory; refusing."
        ));
    }
    let text = match read_bounded_text(&target, MAX_SKILL_FILE_BYTES) {
        Ok(Some(text)) => text,
        Ok(None) => {
            return err(format!(
                "Linked file '{file_path}' not found in skill '{}'.",
                entry.name
            ))
        }
        Err(error) => return err(error),
    };
    let (content, truncated) = bounded_content(&text);
    let _ = root;
    json!({
        "success": true,
        "name": entry.name,
        "description": description,
        "file_path": posix_rel(&entry.dir, &target),
        "path": posix_rel(&entry.dir, &target),
        "content": content,
        "content_truncated": truncated,
        "skill_dir": entry.dir.to_string_lossy(),
    })
}

// ── skill_manage ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
enum SupportingTarget {
    SkillMd,
    Linked(PathBuf),
}

/// Validate a write_file/remove_file/patch/view supporting path: relative, no
/// traversal, and either the root `SKILL.md` exception or a first segment in
/// [`ALLOWED_SUBDIRS`] with at least one file segment beneath it.
fn validate_supporting_path(file_path: &str) -> Result<SupportingTarget, String> {
    let file_path = file_path.trim();
    validate_relative_lookup(file_path)?;
    let parts: Vec<&str> = file_path.split('/').collect();
    if parts.last() == Some(&"SKILL.md") && (parts.len() == 1 || parts.len() == 2) {
        return Ok(SupportingTarget::SkillMd);
    }
    if !ALLOWED_SUBDIRS.contains(&parts[0]) {
        return Err(format!(
            "File must be under one of: {}. Got: '{file_path}'",
            ALLOWED_SUBDIRS.join(", ")
        ));
    }
    if parts.len() < 2 {
        return Err(format!(
            "Provide a file path, not just a directory. Example: '{}/myfile.md'",
            parts[0]
        ));
    }
    // Every segment must be a plain name (validate_relative_lookup already
    // rejects '.'/'..'/empty); reject '.'-prefixed segments too.
    if parts.iter().any(|part| part.starts_with('.')) {
        return Err(format!(
            "Invalid file path '{file_path}': hidden path segments are not allowed."
        ));
    }
    Ok(SupportingTarget::Linked(PathBuf::from(file_path)))
}

#[derive(Debug, Default)]
struct OpInput {
    name: String,
    action: String,
    content: Option<String>,
    category: Option<String>,
    old_string: Option<String>,
    new_string: Option<String>,
    replace_all: bool,
    file_path: Option<String>,
    file_content: Option<String>,
    absorbed_into: Option<String>,
}

fn op_string(object: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("'{field}' must be a string.")),
    }
}

fn parse_op(object: &Map<String, Value>) -> Result<OpInput, String> {
    let mut op = OpInput {
        name: op_string(object, "name")?.unwrap_or_default(),
        action: op_string(object, "action")?.unwrap_or_default(),
        content: op_string(object, "content")?,
        category: op_string(object, "category")?,
        old_string: op_string(object, "old_string")?,
        new_string: op_string(object, "new_string")?,
        replace_all: matches!(object.get("replace_all"), Some(Value::Bool(true))),
        file_path: op_string(object, "file_path")?,
        file_content: op_string(object, "file_content")?,
        absorbed_into: op_string(object, "absorbed_into")?,
    };
    if matches!(object.get("replace_all"), Some(value) if !value.is_boolean()) {
        return Err("'replace_all' must be a boolean.".to_owned());
    }
    if op.name.trim().is_empty() {
        return Err("Operation requires a non-empty 'name'.".to_owned());
    }
    if op.action.trim().is_empty() {
        return Err("Operation requires an 'action'.".to_owned());
    }
    op.action = op.action.trim().to_owned();
    Ok(op)
}

fn bare_name(name: &str) -> Result<String, String> {
    validate_relative_lookup(name.trim())?;
    let bare = name.trim().rsplit('/').next().unwrap_or("").to_owned();
    if !valid_segment(&bare) {
        return Err(format!(
            "Invalid skill name '{name}': names match ^[a-z0-9][a-z0-9._-]*$ and are at most {MAX_NAME_LENGTH} characters."
        ));
    }
    Ok(bare)
}

fn scan_reject(content: &str) -> Option<String> {
    if super::profile::secret_like(content) {
        Some(
            "Content blocked: secret-like payload detected (credential-shaped token or assignment). \
             Reference where the secret lives instead of storing it."
                .to_owned(),
        )
    } else {
        None
    }
}

/// Ensure `dir` and every existing ancestor down from `base` are real
/// directories (no symlinks), creating missing ones.
fn ensure_dir_under(base: &Path, dir: &Path) -> Result<(), String> {
    let rel = dir
        .strip_prefix(base)
        .map_err(|_| format!("{} is outside {}", dir.display(), base.display()))?;
    ensure_real_dir(base)?;
    let mut current = base.to_path_buf();
    for component in rel.components() {
        let Component::Normal(part) = component else {
            return Err(format!("invalid path component in {}", dir.display()));
        };
        current.push(part);
        ensure_real_dir(&current)?;
    }
    Ok(())
}

/// Write `content` to `target` (must stay under `skill_dir`), creating real
/// parent directories as needed.
fn write_under(skill_dir: &Path, target: &Path, content: &str) -> Result<(), String> {
    if let Some(parent) = target.parent() {
        ensure_dir_under(skill_dir, parent)?;
    }
    if let Ok(metadata) = fs::symlink_metadata(target) {
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return Err(format!(
                "{} exists and is not a regular file; refusing",
                target.display()
            ));
        }
    }
    atomic_write_private(target, content)
}

fn occurrences(text: &str, needle: &str) -> usize {
    if needle.is_empty() || needle.len() > text.len() {
        return 0;
    }
    let mut count = 0;
    let mut start = 0;
    while start + needle.len() <= text.len() {
        if text[start..].starts_with(needle) {
            count += 1;
        }
        match text[start..].char_indices().nth(1) {
            Some((next, _)) => start += next,
            None => break,
        }
    }
    count
}

// Snapshot/rollback for batch atomicity.
#[derive(Clone)]
enum SnapshotEntry {
    Dir(PathBuf),
    File(PathBuf, Vec<u8>),
    Symlink(PathBuf, PathBuf),
}

fn snapshot_dir(
    root: &Path,
    dir: &Path,
    out: &mut Vec<SnapshotEntry>,
    budget: &mut usize,
) -> Result<(), String> {
    let metadata = match fs::symlink_metadata(dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(format!("cannot stat {}: {error}", dir.display())),
    };
    if metadata.file_type().is_symlink() {
        let target = fs::read_link(dir).unwrap_or_default();
        out.push(SnapshotEntry::Symlink(dir.to_path_buf(), target));
        return Ok(());
    }
    if !metadata.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    out.push(SnapshotEntry::Dir(dir.to_path_buf()));
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let read_dir = fs::read_dir(&current)
            .map_err(|error| format!("cannot read {}: {error}", current.display()))?;
        for child in read_dir.flatten() {
            let path = child.path();
            let file_type = child.file_type().map_err(|error| error.to_string())?;
            if file_type.is_symlink() {
                let target = fs::read_link(&path).unwrap_or_default();
                out.push(SnapshotEntry::Symlink(path, target));
            } else if file_type.is_dir() {
                out.push(SnapshotEntry::Dir(path.clone()));
                stack.push(path);
            } else if file_type.is_file() {
                let metadata = child.metadata().map_err(|error| error.to_string())?;
                *budget = budget.saturating_add(metadata.len() as usize);
                if *budget > MAX_SNAPSHOT_BYTES {
                    return Err(
                        "Affected skill is too large to snapshot for an atomic batch; refusing."
                            .to_owned(),
                    );
                }
                let bytes = fs::read(&path)
                    .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
                out.push(SnapshotEntry::File(path, bytes));
            }
        }
    }
    let _ = root;
    Ok(())
}

fn restore_snapshot(entries: &[SnapshotEntry], dirs: &[PathBuf]) {
    // Remove current trees first (shallowest roots), then recreate.
    for dir in dirs {
        if dir.symlink_metadata().is_ok() {
            let _ = fs::remove_dir_all(dir).or_else(|_| fs::remove_file(dir));
        }
    }
    for entry in entries {
        match entry {
            SnapshotEntry::Dir(path) => {
                let _ = fs::create_dir_all(path);
            }
            SnapshotEntry::File(path, bytes) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let _ = fs::write(path, bytes);
            }
            SnapshotEntry::Symlink(path, target) => {
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                #[cfg(unix)]
                {
                    let _ = std::os::unix::fs::symlink(target, path);
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    let _ = target;
                }
            }
        }
    }
}

fn skill_manage_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let root = root_of(&home);

    let (raw_ops, legacy): (Vec<Map<String, Value>>, bool) =
        if let Some(operations) = arguments.get("operations") {
            let Some(list) = operations.as_array() else {
                return Ok(err("operations must be a list of operation objects."));
            };
            if list.is_empty() {
                return Ok(err("operations list is empty."));
            }
            let mut parsed = Vec::with_capacity(list.len());
            for item in list {
                let Some(object) = item.as_object() else {
                    return Ok(err("Every operation must be an object."));
                };
                parsed.push(object.clone());
            }
            (parsed, false)
        } else {
            // Legacy flat shape: the call itself is the single operation.
            let Some(object) = arguments.as_object() else {
                return Ok(err("skill_manage arguments must be an object."));
            };
            (vec![object.clone()], true)
        };

    let mut ops: Vec<OpInput> = Vec::with_capacity(raw_ops.len());
    for raw in &raw_ops {
        match parse_op(raw) {
            Ok(op) => ops.push(op),
            Err(error) => return Ok(err(error)),
        }
    }

    // delete is a sole-op action (oracle contract).
    if ops.iter().any(|op| op.action == "delete") && ops.len() > 1 {
        return Ok(err(
            "'delete' must be the only operation in a skill_manage call. Nothing was changed.",
        ));
    }

    // Determine every affected skill directory up-front for snapshots.
    // Creates target root[/category]/name even before it exists.
    let mut affected: Vec<PathBuf> = Vec::new();
    for op in &ops {
        let dir = match affected_dir_for(&root, op) {
            Ok(dir) => dir,
            Err(error) => return Ok(err(error)),
        };
        if !affected.contains(&dir) {
            affected.push(dir);
        }
    }
    // Reject batches whose affected dirs escape the root before touching disk.
    ensure_real_dir(&root).map_err(ToolError::handler)?;
    let canonical_root = match root.canonicalize() {
        Ok(path) => path,
        Err(error) => return Ok(err(format!("cannot resolve skills root: {error}"))),
    };
    let mut snapshot: Vec<SnapshotEntry> = Vec::new();
    let mut budget = 0usize;
    for dir in &affected {
        // Existing dirs must resolve inside the canonical root. A symlinked
        // skill dir is refused outright below during apply; snapshot refuses
        // to bless anything escaping.
        if dir.exists() {
            let canonical = match dir.canonicalize() {
                Ok(path) => path,
                Err(error) => return Ok(err(format!("cannot resolve {}: {error}", dir.display()))),
            };
            if !canonical.starts_with(&canonical_root) {
                return Ok(err(format!(
                    "Skill directory {} resolves outside the skills root; refusing.",
                    dir.display()
                )));
            }
        }
        if let Err(error) = snapshot_dir(&root, dir, &mut snapshot, &mut budget) {
            return Ok(err(error));
        }
    }

    let mut results: Vec<Value> = Vec::new();
    for op in &ops {
        match apply_manage_op(&root, &canonical_root, op) {
            Ok(result) => results.push(result),
            Err(error) => {
                restore_snapshot(&snapshot, &affected);
                let mut payload = err(error);
                payload["batch_rolled_back"] = json!(true);
                payload["note"] = json!(
                    "The batch failed and every touched skill was restored to its prior state."
                );
                return Ok(payload);
            }
        }
    }

    context.check()?;
    if legacy {
        let mut result = results
            .into_iter()
            .next()
            .unwrap_or_else(|| json!({ "success": true }));
        result["success"] = json!(true);
        Ok(result)
    } else {
        Ok(json!({
            "success": true,
            "batch": true,
            "count": results.len(),
            "operations": results,
            "message": format!("Applied {} operation(s).", ops.len()),
        }))
    }
}

/// The skill directory an op will touch (existing resolved dir, or the
/// would-be create target). Create targets need name/category validation;
/// other ops resolve through the scan.
fn affected_dir_for(root: &Path, op: &OpInput) -> Result<PathBuf, String> {
    match op.action.as_str() {
        "create" => {
            let bare = bare_name(&op.name)?;
            let mut dir = root.to_path_buf();
            if let Some(category) = op.category.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
                if category.contains('/') || category.contains('\\') || !valid_segment(category) {
                    return Err(format!("Invalid category '{category}': a single directory name matching ^[a-z0-9][a-z0-9._-]*$ (max {MAX_NAME_LENGTH} chars)."));
                }
                dir.push(category);
            }
            dir.push(bare);
            Ok(dir)
        }
        "patch" | "edit" | "write_file" | "remove_file" | "delete" => {
            validate_relative_lookup(op.name.trim())?;
            if op.action == "delete" {
                Ok(root.join(op.name.trim()))
            } else {
                match resolve_skill(root, &op.name) {
                    Ok(entry) => Ok(entry.dir),
                    Err(_) => {
                        // Unresolvable now (e.g. created by an earlier op in
                        // this batch): fall back to the direct path so the
                        // snapshot/rollback covers the would-be location.
                        Ok(root.join(op.name.trim()))
                    }
                }
            }
        }
        other => Err(format!(
            "Unknown skill_manage action '{other}'. Use create, patch, write_file, remove_file, or delete."
        )),
    }
}

fn apply_manage_op(root: &Path, canonical_root: &Path, op: &OpInput) -> Result<Value, String> {
    match op.action.as_str() {
        "create" => manage_create(root, op),
        "patch" => manage_patch(root, canonical_root, op, false),
        "edit" => manage_patch(root, canonical_root, op, true),
        "write_file" => manage_write_file(root, canonical_root, op),
        "remove_file" => manage_remove_file(root, canonical_root, op),
        "delete" => manage_delete(root, canonical_root, op),
        other => Err(format!("Unknown skill_manage action '{other}'. Use create, patch, write_file, remove_file, or delete.")),
    }
}

fn manage_create(root: &Path, op: &OpInput) -> Result<Value, String> {
    let bare = bare_name(&op.name)?;
    let Some(content) = op.content.as_deref() else {
        return Err(
            "create requires 'content' (the full SKILL.md text with frontmatter).".to_owned(),
        );
    };
    if content.trim().is_empty() {
        return Err("create requires non-empty 'content'.".to_owned());
    }
    validate_skill_content(content, &bare)?;
    if let Some(error) = scan_reject(content) {
        return Err(error);
    }
    let mut dir = root.to_path_buf();
    let mut category_rel: Option<String> = None;
    if let Some(category) = op
        .category
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
    {
        if category.contains('/') || category.contains('\\') || !valid_segment(category) {
            return Err(format!("Invalid category '{category}': a single directory name matching ^[a-z0-9][a-z0-9._-]*$ (max {MAX_NAME_LENGTH} characters)."));
        }
        category_rel = Some(category.to_owned());
        dir.push(category);
    }
    dir.push(&bare);
    // Claim the directory: only a missing path or an existing EMPTY real
    // directory is adoptable; anything else is a duplicate.
    match fs::symlink_metadata(&dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "Skill '{bare}' already exists at {}; refusing to overwrite.",
                    dir.display()
                ));
            }
            let mut entries = fs::read_dir(&dir)
                .map_err(|error| format!("cannot read {}: {error}", dir.display()))?;
            if entries.next().is_some() {
                return Err(format!("Skill '{bare}' already exists; refusing to overwrite a non-empty skill directory."));
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            ensure_real_dir(root)?;
            if let Some(parent) = dir.parent() {
                ensure_dir_under(root, parent)?;
            }
            fs::create_dir(&dir).map_err(|error| {
                format!("cannot create skill directory {}: {error}", dir.display())
            })?;
        }
        Err(error) => return Err(format!("cannot stat {}: {error}", dir.display())),
    }
    let skill_md = dir.join("SKILL.md");
    write_under(&dir, &skill_md, content)?;
    let mut result = json!({
        "success": true,
        "action": "create",
        "name": bare,
        "message": format!("Skill '{bare}' created."),
        "path": posix_rel(root, &dir),
        "skill_md": posix_rel(root, &skill_md),
        "hint": "Use skill_view to confirm the skill loads correctly.",
    });
    if let Some(category) = category_rel {
        result["category"] = json!(category);
    }
    Ok(result)
}

fn resolve_existing(
    root: &Path,
    canonical_root: &Path,
    op: &OpInput,
) -> Result<SkillEntry, String> {
    let entry = resolve_skill(root, &op.name)?;
    let canonical = entry
        .dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", entry.dir.display()))?;
    if !canonical.starts_with(canonical_root) {
        return Err(format!(
            "Skill '{}' resolves outside the skills root; refusing.",
            entry.name
        ));
    }
    // The skill dir itself must not be a symlink.
    let metadata = fs::symlink_metadata(&entry.dir)
        .map_err(|error| format!("cannot stat {}: {error}", entry.dir.display()))?;
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "Skill directory {} is a symlink; refusing.",
            entry.dir.display()
        ));
    }
    Ok(entry)
}

fn manage_patch(
    root: &Path,
    canonical_root: &Path,
    op: &OpInput,
    edit_mode: bool,
) -> Result<Value, String> {
    let entry = resolve_existing(root, canonical_root, op)?;
    let bare = bare_name(&entry.name).unwrap_or_else(|_| entry.name.clone());
    let target_kind = match op
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        None => SupportingTarget::SkillMd,
        Some(path) => validate_supporting_path(path)?,
    };
    let target = match &target_kind {
        SupportingTarget::SkillMd => entry.dir.join("SKILL.md"),
        SupportingTarget::Linked(rel) => entry.dir.join(rel),
    };
    let current = read_skill_file(&target)?;

    let new_content: String = if edit_mode || op.content.is_some() {
        if !edit_mode && (op.old_string.is_some() || op.new_string.is_some()) {
            return Err("patch takes either 'content' (full rewrite) or 'old_string'/'new_string', not both.".to_owned());
        }
        let content = op.content.clone().ok_or_else(|| {
            if edit_mode {
                "edit requires 'content' (the full new SKILL.md text).".to_owned()
            } else {
                "patch requires 'content' or 'old_string'/'new_string'.".to_owned()
            }
        })?;
        if content.trim().is_empty() {
            return Err(
                "patch 'content' must not be empty; use remove_file/delete to remove content."
                    .to_owned(),
            );
        }
        content
    } else {
        let old_string = op
            .old_string
            .clone()
            .filter(|text| !text.is_empty())
            .ok_or_else(|| "patch requires a non-empty 'old_string'.".to_owned())?;
        let new_string = op.new_string.clone().unwrap_or_default();
        let count = occurrences(&current, &old_string);
        if count == 0 {
            return Err(format!(
                "patch: 'old_string' was not found in {} (exact-match patching; fuzzy matching is not supported in this runtime).",
                target.display()
            ));
        }
        if count > 1 && !op.replace_all {
            return Err(format!(
                "patch: 'old_string' occurs {count} times in {}; include more surrounding context or set replace_all.",
                target.display()
            ));
        }
        if op.replace_all {
            current.replace(&old_string, &new_string)
        } else {
            current.replacen(&old_string, &new_string, 1)
        }
    };

    if new_content == current {
        return Err("patch is a no-op: the result is identical to the current content.".to_owned());
    }
    if matches!(target_kind, SupportingTarget::SkillMd) {
        validate_skill_content(&new_content, &bare)?;
    } else if char_len(&new_content) > MAX_SKILL_CONTENT_CHARS {
        return Err(format!(
            "Patched content exceeds the {MAX_SKILL_CONTENT_CHARS}-character limit."
        ));
    }
    if let Some(error) = scan_reject(&new_content) {
        return Err(error);
    }
    write_under(&entry.dir, &target, &new_content)?;
    Ok(json!({
        "success": true,
        "action": op.action,
        "name": entry.name,
        "message": format!("Skill '{}' patched.", entry.name),
        "path": posix_rel(root, &target),
    }))
}

fn manage_write_file(root: &Path, canonical_root: &Path, op: &OpInput) -> Result<Value, String> {
    let entry = resolve_existing(root, canonical_root, op)?;
    let bare = bare_name(&entry.name).unwrap_or_else(|_| entry.name.clone());
    let Some(file_path) = op
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return Err("write_file requires 'file_path'.".to_owned());
    };
    let Some(content) = op.file_content.clone() else {
        return Err("write_file requires 'file_content'.".to_owned());
    };
    if content.len() > MAX_SKILL_FILE_BYTES {
        return Err(format!(
            "file_content exceeds the {MAX_SKILL_FILE_BYTES}-byte supporting-file limit."
        ));
    }
    let target_kind = validate_supporting_path(file_path)?;
    let target = match &target_kind {
        SupportingTarget::SkillMd => entry.dir.join("SKILL.md"),
        SupportingTarget::Linked(rel) => entry.dir.join(rel),
    };
    if matches!(target_kind, SupportingTarget::SkillMd) {
        validate_skill_content(&content, &bare)?;
    }
    if let Some(error) = scan_reject(&content) {
        return Err(error);
    }
    write_under(&entry.dir, &target, &content)?;
    Ok(json!({
        "success": true,
        "action": "write_file",
        "name": entry.name,
        "message": format!("Wrote {} to skill '{}'.", posix_rel(&entry.dir, &target), entry.name),
        "path": posix_rel(root, &target),
    }))
}

fn manage_remove_file(root: &Path, canonical_root: &Path, op: &OpInput) -> Result<Value, String> {
    let entry = resolve_existing(root, canonical_root, op)?;
    let Some(file_path) = op
        .file_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return Err("remove_file requires 'file_path'.".to_owned());
    };
    let target_kind = validate_supporting_path(file_path)?;
    let SupportingTarget::Linked(rel) = target_kind else {
        return Err("remove_file cannot delete SKILL.md; use the 'delete' action to remove the whole skill.".to_owned());
    };
    let target = entry.dir.join(&rel);
    let metadata = fs::symlink_metadata(&target).map_err(|_| {
        format!(
            "File '{file_path}' does not exist in skill '{}'.",
            entry.name
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!("'{file_path}' is not a regular file; refusing."));
    }
    let canonical_dir = entry
        .dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve skill directory: {error}"))?;
    let canonical = target
        .canonicalize()
        .map_err(|error| format!("cannot resolve '{file_path}': {error}"))?;
    if !canonical.starts_with(&canonical_dir) {
        return Err(format!(
            "'{file_path}' resolves outside the skill directory; refusing."
        ));
    }
    fs::remove_file(&target)
        .map_err(|error| format!("cannot remove {}: {error}", target.display()))?;
    Ok(json!({
        "success": true,
        "action": "remove_file",
        "name": entry.name,
        "message": format!("Removed {} from skill '{}'.", posix_rel(&entry.dir, &target), entry.name),
        "path": posix_rel(root, &target),
    }))
}

fn manage_delete(root: &Path, canonical_root: &Path, op: &OpInput) -> Result<Value, String> {
    let entry = resolve_existing(root, canonical_root, op)?;
    if let Some(absorbed) = op
        .absorbed_into
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        if absorbed == entry.name || absorbed.rsplit('/').next() == Some(entry.name.as_str()) {
            return Err(format!(
                "absorbed_into must differ from the deleted skill '{absorbed}'."
            ));
        }
        // The absorbing skill must exist (oracle curator semantics).
        resolve_skill(root, absorbed).map_err(|_| {
            format!("absorbed_into skill '{absorbed}' does not exist; refusing to delete.")
        })?;
    }
    let canonical = entry
        .dir
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", entry.dir.display()))?;
    if canonical == *canonical_root || !canonical.starts_with(canonical_root) {
        return Err(
            "Refusing to delete a directory outside (or equal to) the skills root.".to_owned(),
        );
    }
    // Require a real SKILL.md so we never rmtree a directory that merely
    // shares a lookup name with a skill.
    let skill_md = entry.dir.join("SKILL.md");
    let metadata = fs::symlink_metadata(&skill_md).map_err(|_| {
        format!(
            "Skill '{}' has no SKILL.md; refusing to delete.",
            entry.name
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(format!(
            "Skill '{}' SKILL.md is not a regular file; refusing.",
            entry.name
        ));
    }
    fs::remove_dir_all(&entry.dir)
        .map_err(|error| format!("cannot delete {}: {error}", entry.dir.display()))?;
    // Prune the now-empty category parent when one remains.
    if let Some(parent) = entry.dir.parent() {
        if parent != root {
            let _ = fs::remove_dir(parent);
        }
    }
    Ok(json!({
        "success": true,
        "action": "delete",
        "name": entry.name,
        "message": format!("Skill '{}' deleted.", entry.name),
        "path": posix_rel(root, &entry.dir),
    }))
}
