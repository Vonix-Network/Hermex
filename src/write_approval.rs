//! Write-approval gate and pending store for memory and skill writes.
//!
//! Ported from the v1.0.8 oracle's `approval/write_approval.py` and
//! `hermes_cli/write_approval_commands.py`: a per-subsystem
//! `<subsystem>.write_approval` boolean holds cross-session writes under
//! `<profile>/pending/<subsystem>/<8-hex-id>.json` for out-of-band review via
//! `/memory` and `/skills`. The gate only delays a write, never drops it: when
//! enabled, the owning tool validates the request, pins destructive memory ops
//! to the full entry they matched, stages the replay payload, and returns
//! `{success: true, staged: true, pending_id, message}`.
//!
//! The gate carries the oracle's inline memory decision mapping, but Rust has
//! no interactive inline-approval callback wired into the tool dispatcher yet:
//! `evaluate_gate` passes no choice, so a gated foreground memory write stages
//! (the oracle prompts inline on an interactive CLI and stages everywhere
//! else). Even with a choice, turns where no user can answer — single-query
//! (`HERMES_SINGLE_QUERY_SESSION`), cron (`HERMES_CRON_SESSION`), and
//! unattended platforms — always stage, matching the oracle's
//! `_no_user_can_answer` guard. Skill writes always stage, matching the oracle.
//! Write-origin provenance (`foreground` vs `background_review`) is tracked
//! per profile so background-review writes keep their distinct pending tag.

use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::tools::{apply_memory_pending, apply_skill_pending, installed_skill_dir, unified_diff};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MEMORY: &str = "memory";
pub const SKILLS: &str = "skills";
pub const FOREGROUND: &str = "foreground";
pub const BACKGROUND_REVIEW: &str = "background_review";
const SUBSYSTEMS: [&str; 2] = [MEMORY, SKILLS];
const CONFIG_KEY: &str = "write_approval";
const TRUTHY_STRINGS: [&str; 6] = ["on", "true", "yes", "1", "approve", "enabled"];
const ENV_TRUTHY_STRINGS: [&str; 4] = ["1", "true", "yes", "on"];
const UNATTENDED_PLATFORMS: [&str; 3] = ["webhook", "msgraph_webhook", "api_server"];
const DESTRUCTIVE_ACTIONS: [&str; 3] = ["replace", "remove", "patch"];

// --- Config resolution ---

/// Read `<subsystem>.write_approval`; any unset/invalid value means gate off.
pub fn write_approval_enabled(home: &ProfileHome, subsystem: &str) -> bool {
    if !SUBSYSTEMS.contains(&subsystem) {
        return false;
    }
    let Ok(loaded) = config::load(home, false) else {
        return false;
    };
    config::get(&loaded, &format!("{subsystem}.{CONFIG_KEY}"))
        .map(normalize_enabled)
        .unwrap_or(false)
}

/// Coerce a config value to bool; unknown values mean gate off.
pub fn normalize_enabled(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Bool(flag) => *flag,
        serde_yaml::Value::String(text) => {
            TRUTHY_STRINGS.contains(&text.trim().to_ascii_lowercase().as_str())
        }
        _ => false,
    }
}

/// Persist `<subsystem>.write_approval` (`/memory approval on`, `/skills approval off`).
pub fn set_write_approval(
    home: &ProfileHome,
    subsystem: &str,
    enabled: bool,
) -> Result<(), AppError> {
    if !SUBSYSTEMS.contains(&subsystem) {
        return Err(AppError::InvalidInput(format!(
            "unknown write-approval subsystem '{subsystem}'"
        )));
    }
    config::set(
        home,
        &format!("{subsystem}.{CONFIG_KEY}"),
        if enabled { "true" } else { "false" },
    )
    .map(|_| ())
}

// --- Pending store ---

pub fn pending_dir(home: &ProfileHome, subsystem: &str) -> PathBuf {
    home.home.join("pending").join(subsystem)
}

fn valid_pending_id(pending_id: &str) -> bool {
    pending_id.len() == 8
        && pending_id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn pending_path(home: &ProfileHome, subsystem: &str, pending_id: &str) -> Option<PathBuf> {
    if !SUBSYSTEMS.contains(&subsystem) || !valid_pending_id(pending_id) {
        return None;
    }
    Some(pending_dir(home, subsystem).join(format!("{pending_id}.json")))
}

fn atomic_write_json_private(path: &Path, value: &Value) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pending path has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(
        ".{}.tmp-{}-{stamp}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "pending".to_owned()),
        std::process::id()
    ));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| -> std::io::Result<()> {
        let mut file = options.open(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Persist a pending write and return its record (`id` + metadata). Best-effort
/// on disk failure: the record is still returned, the write is not committed.
pub fn stage_write(
    home: &ProfileHome,
    subsystem: &str,
    payload: Value,
    summary: &str,
    origin: &str,
) -> Value {
    let dir = pending_dir(home, subsystem);
    let mut pending_id = String::new();
    for _ in 0..8 {
        let candidate = format!("{:08x}", rand::random::<u32>());
        if !dir.join(format!("{candidate}.json")).exists() {
            pending_id = candidate;
            break;
        }
    }
    if pending_id.is_empty() {
        pending_id = format!("{:08x}", now_seconds().to_bits() as u32);
    }
    let action = payload
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let record = json!({
        "id": pending_id,
        "subsystem": subsystem,
        "action": action,
        "summary": summary.trim(),
        "origin": if origin.is_empty() { "foreground" } else { origin },
        "created_at": now_seconds(),
        "payload": payload,
    });
    if let Some(path) = pending_path(home, subsystem, &pending_id) {
        let _ = atomic_write_json_private(&path, &record);
    }
    record
}

/// All pending records for `subsystem`, oldest `created_at` first.
pub fn list_pending(home: &ProfileHome, subsystem: &str) -> Vec<Value> {
    let dir = pending_dir(home, subsystem);
    let Ok(read) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut records: Vec<Value> = Vec::new();
    for entry in read.flatten() {
        let path = entry.path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        if let Some(record) = get_pending(home, subsystem, stem) {
            records.push(record);
        }
    }
    records.sort_by(|left, right| {
        let left = left
            .get("created_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let right = right
            .get("created_at")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        left.partial_cmp(&right)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    records
}

/// A single pending record by id, or `None` when absent/unreadable/invalid.
pub fn get_pending(home: &ProfileHome, subsystem: &str, pending_id: &str) -> Option<Value> {
    let path = pending_path(home, subsystem, pending_id)?;
    let raw = fs::read_to_string(&path).ok()?;
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let data: Value = serde_json::from_str(raw).ok()?;
    if data.is_object() && data.get("id").and_then(Value::as_str) == Some(pending_id) {
        Some(data)
    } else {
        None
    }
}

/// Delete a matching pending record; `true` when one was removed.
pub fn discard_pending(home: &ProfileHome, subsystem: &str, pending_id: &str) -> bool {
    if get_pending(home, subsystem, pending_id).is_none() {
        return false;
    }
    let Some(path) = pending_path(home, subsystem, pending_id) else {
        return false;
    };
    fs::remove_file(path).is_ok()
}

/// Cheap count of pending records (for notification badges).
pub fn pending_count(home: &ProfileHome, subsystem: &str) -> usize {
    let dir = pending_dir(home, subsystem);
    let Ok(read) = fs::read_dir(&dir) else {
        return 0;
    };
    read.flatten()
        .filter(|entry| entry.path().extension().and_then(|ext| ext.to_str()) == Some("json"))
        .count()
}

// --- Write origin ---

fn origin_registry() -> &'static Mutex<HashMap<PathBuf, String>> {
    static ORIGINS: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();
    ORIGINS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Restores the previous write origin for a profile when dropped.
pub struct WriteOriginGuard {
    home: PathBuf,
    previous: Option<String>,
}

impl Drop for WriteOriginGuard {
    fn drop(&mut self) {
        let mut origins = origin_registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.previous.take() {
            Some(previous) => {
                origins.insert(self.home.clone(), previous);
            }
            None => {
                origins.remove(&self.home);
            }
        }
    }
}

/// Mark writes for `home` as `foreground` or `background_review` until the
/// returned guard drops. The oracle uses a ContextVar in the review fork; the
/// Rust tool dispatcher runs handlers on worker threads, so provenance is keyed
/// by profile rather than thread-local and survives that hand-off.
pub fn set_write_origin(home: &ProfileHome, origin: &str) -> WriteOriginGuard {
    let key = home.home.clone();
    let origin = if origin.is_empty() {
        FOREGROUND
    } else {
        origin
    };
    let mut origins = origin_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let previous = origins.insert(key.clone(), origin.to_owned());
    WriteOriginGuard {
        home: key,
        previous,
    }
}

/// `foreground` or `background_review` for writes against this profile.
pub fn current_origin(home: &ProfileHome) -> String {
    origin_registry()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(&home.home)
        .cloned()
        .unwrap_or_else(|| FOREGROUND.to_owned())
}

/// True while the profile's provenance is the background review fork.
pub fn is_background_review(home: &ProfileHome) -> bool {
    current_origin(home) == BACKGROUND_REVIEW
}

// --- Gate decision ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GateDecision {
    pub allow: bool,
    pub blocked: bool,
    pub stage: bool,
    pub message: String,
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| ENV_TRUTHY_STRINGS.contains(&value.trim().to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

fn session_platform() -> String {
    std::env::var("HERMES_SESSION_PLATFORM")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| std::env::var("HERMES_PLATFORM").ok())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn unattended_platform() -> bool {
    UNATTENDED_PLATFORMS.contains(&session_platform().as_str())
}

/// Whether the active turn has a human who can type `/<subsystem> pending`.
/// Headless contexts (cron, kanban, unattended API/webhook platforms) name the
/// pending directory instead because nobody can deliver the slash command.
pub fn slash_review_surface() -> bool {
    if std::env::var("HERMES_KANBAN_TASK")
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return false;
    }
    if env_truthy("HERMES_CRON_SESSION") {
        return false;
    }
    !unattended_platform()
}

/// Whether an inline memory prompt would reach nobody: single-query (`-q`,
/// including the kanban workers it spawns), cron, and unattended programmatic
/// platforms. Mirrors the oracle's `approval.context._no_user_can_answer`;
/// gateway admission context is not tracked here, so the env markers are the
/// process-wide signal.
fn no_user_can_answer() -> bool {
    env_truthy("HERMES_SINGLE_QUERY_SESSION")
        || env_truthy("HERMES_CRON_SESSION")
        || unattended_platform()
}

fn staged(home: &ProfileHome, subsystem: &str) -> GateDecision {
    let command = format!("/{subsystem} pending");
    let where_ = if slash_review_surface() {
        format!("review with {command}")
    } else {
        format!(
            "pending records live in {} (review from an interactive CLI session with {command})",
            pending_dir(home, subsystem).display()
        )
    };
    GateDecision {
        stage: true,
        message: format!(
            "Staged for approval ({subsystem}.write_approval is on). Not yet saved — {where_}."
        ),
        ..GateDecision::default()
    }
}

/// Gate decision with the oracle's inline memory-approval mapping.
///
/// Gate off → allow regardless of `inline_choice`. Skills and background-review
/// writes always stage, even with `Some(true)`. When no user can answer
/// (single-query, cron, unattended platforms) a foreground memory write also
/// stages without consulting `inline_choice`: the oracle's prompt returns
/// `None` before calling any callback. Otherwise for gated foreground memory
/// writes, `Some(true)` (prompt answered once/session) allows, `Some(false)`
/// (deny) blocks, and `None` (no interactive answer) stages.
pub fn evaluate_gate_with_choice(
    home: &ProfileHome,
    subsystem: &str,
    inline_choice: Option<bool>,
) -> GateDecision {
    if !write_approval_enabled(home, subsystem) {
        return GateDecision {
            allow: true,
            ..GateDecision::default()
        };
    }
    if subsystem == SKILLS || is_background_review(home) || no_user_can_answer() {
        return staged(home, subsystem);
    }
    match inline_choice {
        Some(true) => GateDecision {
            allow: true,
            ..GateDecision::default()
        },
        Some(false) => GateDecision {
            blocked: true,
            message: "Memory write denied by user. The change was not saved.".to_owned(),
            ..GateDecision::default()
        },
        None => staged(home, subsystem),
    }
}

/// Tool-dispatcher gate entry point. The dispatcher has no interactive inline
/// memory-approval callback yet, so it supplies no choice and gated writes
/// stage.
pub fn evaluate_gate(home: &ProfileHome, subsystem: &str) -> GateDecision {
    evaluate_gate_with_choice(home, subsystem, None)
}

/// The JSON tool result a staged write returns.
pub fn staged_response(record: &Value, decision: &GateDecision) -> Value {
    json!({
        "success": true,
        "staged": true,
        "pending_id": record.get("id").cloned().unwrap_or(Value::Null),
        "message": decision.message,
    })
}

// --- Skill-specific helpers (gist + diff for the review affordances) ---

const GIST_TEMPLATES: [(&str, &str); 3] = [
    ("write_file", "write {file_path} in '{name}'"),
    ("remove_file", "remove {file_path} from '{name}'"),
    ("delete", "delete skill '{name}'"),
];

/// One-line heuristic gist (no model call) for a pending skill write.
pub fn skill_gist(
    action: &str,
    name: &str,
    content: &str,
    file_path: &str,
    old_string: &str,
    new_string: &str,
) -> String {
    if matches!(action, "create" | "edit") && !content.is_empty() {
        let desc = frontmatter_description(content);
        let chars = content.chars().count();
        let size = if chars >= 1024 {
            format!("{} KB", chars / 1024 + 1)
        } else {
            format!("{chars} chars")
        };
        let verb = if action == "create" {
            "create"
        } else {
            "rewrite"
        };
        let desc = if desc.is_empty() {
            String::new()
        } else {
            format!(" — {desc}")
        };
        return format!("{verb} '{name}'{desc} ({size})");
    }
    if action == "patch" {
        let removed = if old_string.is_empty() {
            0
        } else {
            old_string.matches('\n').count() + 1
        };
        let added = if new_string.is_empty() {
            0
        } else {
            new_string.matches('\n').count() + 1
        };
        let target = if file_path.is_empty() {
            "SKILL.md"
        } else {
            file_path
        };
        return format!("patch '{name}' {target} (+{added}/-{removed} lines)");
    }
    if let Some((_, template)) = GIST_TEMPLATES.iter().find(|(key, _)| *key == action) {
        return template
            .replace("{action}", action)
            .replace("{name}", name)
            .replace("{file_path}", file_path);
    }
    format!("{action} '{name}'")
}

fn frontmatter_description(content: &str) -> String {
    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("description:") {
            let value = rest.trim().trim_matches(['\'', '"']);
            if !value.is_empty() {
                return value.chars().take(140).collect();
            }
        }
    }
    String::new()
}

fn read_skill_base(home: &ProfileHome, name: &str, target_label: &str) -> String {
    if name.is_empty()
        || target_label.is_empty()
        || target_label.contains("..")
        || target_label.starts_with('/')
        || target_label.starts_with('\\')
    {
        return String::new();
    }
    let Some(skill_dir) = installed_skill_dir(home, name) else {
        return String::new();
    };
    let path = skill_dir.join(target_label);
    match fs::read(&path) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned()
        }
        Err(_) => String::new(),
    }
}

fn staged_base(
    home: &ProfileHome,
    name: &str,
    target_label: &str,
    staged: &HashMap<String, HashMap<String, String>>,
) -> String {
    if let Some(files) = staged.get(name) {
        if let Some(content) = files.get(target_label) {
            return content.clone();
        }
    }
    read_skill_base(home, name, target_label)
}

fn find_matches(content: &str, needle: &str) -> Vec<usize> {
    let mut out = Vec::new();
    if needle.is_empty() {
        return out;
    }
    let mut start = 0;
    while let Some(position) = content[start..].find(needle) {
        let absolute = start + position;
        out.push(absolute);
        start = absolute + needle.len();
    }
    out
}

fn fold_patch(
    base: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<String, String> {
    if old_string == new_string {
        return Err(
            "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string."
                .to_owned(),
        );
    }
    if old_string.trim().is_empty() {
        return Err(
            "old_string is only whitespace — provide non-blank text to match. Set it to the exact existing text the replacement should replace (read the file first if unsure). Do not re-send this call unchanged."
                .to_owned(),
        );
    }
    let matches = find_matches(base, old_string);
    if matches.is_empty() {
        return Err("Could not find a match for old_string in the file".to_owned());
    }
    if matches.len() > 1 && !replace_all {
        return Err(format!(
            "Found {} matches for old_string. Provide more context to make it unique, or use replace_all=True. Matches:\n{}",
            matches.len(),
            match_rows(base, &matches)
        ));
    }
    Ok(if replace_all {
        base.replace(old_string, new_string)
    } else {
        base.replacen(old_string, new_string, 1)
    })
}

fn match_rows(content: &str, matches: &[usize]) -> String {
    let mut rows = Vec::new();
    for start in matches.iter().take(5) {
        let line_no = content[..*start]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        let line_start = content[..*start]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let line_end = content[line_start..]
            .find('\n')
            .map(|index| line_start + index)
            .unwrap_or(content.len());
        let mut snippet = content[line_start..line_end].trim().to_owned();
        if snippet.chars().count() > 80 {
            snippet = snippet.chars().take(77).collect::<String>() + "...";
        }
        rows.push(format!("  L{line_no}: {snippet}"));
    }
    if matches.len() > 5 {
        rows.push(format!("  ... and {} more", matches.len() - 5));
    }
    rows.join("\n")
}

/// Full content (create) or unified diff vs. the base file (edit/patch/
/// write_file), rendered by `/skills diff <id>`.
pub fn skill_pending_diff(home: &ProfileHome, record: &Value) -> String {
    skill_pending_diff_with_staged(home, record, &HashMap::new())
}

fn skill_pending_diff_with_staged(
    home: &ProfileHome,
    record: &Value,
    staged: &HashMap<String, HashMap<String, String>>,
) -> String {
    let payload = record.get("payload").cloned().unwrap_or_else(|| json!({}));
    let action = payload.get("action").and_then(Value::as_str).unwrap_or("");
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    if action == "batch" {
        return batch_pending_diff(home, &payload);
    }
    if action == "create" {
        return payload
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    }
    if !matches!(action, "edit" | "patch" | "write_file") {
        return match action {
            "remove_file" => format!(
                "remove file: {} from skill '{name}'",
                payload
                    .get("file_path")
                    .and_then(Value::as_str)
                    .unwrap_or("")
            ),
            "delete" => format!("delete skill '{name}'"),
            _ => format!("({action} on '{name}')"),
        };
    }
    let target_label = if action == "edit" {
        "SKILL.md"
    } else {
        payload
            .get("file_path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("SKILL.md")
    };
    let current = staged_base(home, name, target_label, staged);
    let new_content = if action == "patch" {
        let old_string = payload
            .get("old_string")
            .and_then(Value::as_str)
            .unwrap_or("");
        let new_string = payload
            .get("new_string")
            .and_then(Value::as_str)
            .unwrap_or("");
        if current.is_empty() {
            format!("(patch {old_string:?} → {new_string:?})")
        } else {
            let replace_all = payload
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match fold_patch(&current, old_string, new_string, replace_all) {
                Ok(folded) => folded,
                Err(error) => return format!("(patch would fail: {error})"),
            }
        }
    } else {
        let key = if action == "edit" {
            "content"
        } else {
            "file_content"
        };
        payload
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let diff = unified_diff(&current, &new_content, target_label);
    // A pure header means no changed lines (matches unified diff on equal text).
    if diff
        .lines()
        .all(|line| line.starts_with("--- ") || line.starts_with("+++ ") || line.is_empty())
    {
        "(no textual change)".to_owned()
    } else {
        diff
    }
}

fn fold_staged(
    home: &ProfileHome,
    staged: &mut HashMap<String, HashMap<String, String>>,
    action: &str,
    name: &str,
    op: &Value,
) {
    if name.is_empty() {
        return;
    }
    if action == "delete" {
        staged.remove(name);
        return;
    }
    let label = if action == "edit" {
        "SKILL.md"
    } else {
        op.get("file_path")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or("SKILL.md")
    };
    match action {
        "create" | "edit" => {
            staged.entry(name.to_owned()).or_default().insert(
                "SKILL.md".to_owned(),
                op.get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        "write_file" => {
            staged.entry(name.to_owned()).or_default().insert(
                label.to_owned(),
                op.get("file_content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            );
        }
        "patch" => {
            let base = staged_base(home, name, label, staged);
            let old_string = op.get("old_string").and_then(Value::as_str).unwrap_or("");
            let new_string = op.get("new_string").and_then(Value::as_str).unwrap_or("");
            let replace_all = op
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let Ok(folded) = fold_patch(&base, old_string, new_string, replace_all) {
                staged
                    .entry(name.to_owned())
                    .or_default()
                    .insert(label.to_owned(), folded);
            }
        }
        "remove_file" => {
            if let Some(files) = staged.get_mut(name) {
                files.remove(label);
            }
        }
        _ => {}
    }
}

fn batch_pending_diff(home: &ProfileHome, payload: &Value) -> String {
    let ops: Vec<&Value> = payload
        .get("operations")
        .and_then(Value::as_array)
        .map(|list| list.iter().filter(|op| op.is_object()).collect())
        .unwrap_or_default();
    let total = ops.len();
    let mut staged: HashMap<String, HashMap<String, String>> = HashMap::new();
    let mut parts: Vec<String> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        let action = op.get("action").and_then(Value::as_str).unwrap_or("");
        let name = op.get("name").and_then(Value::as_str).unwrap_or("");
        let gist = skill_gist(
            action,
            name,
            op.get("content").and_then(Value::as_str).unwrap_or(""),
            op.get("file_path").and_then(Value::as_str).unwrap_or(""),
            op.get("old_string").and_then(Value::as_str).unwrap_or(""),
            op.get("new_string").and_then(Value::as_str).unwrap_or(""),
        );
        let mut single = (*op).clone();
        if let Some(object) = single.as_object_mut() {
            object.insert("name".to_owned(), json!(name));
        }
        let diff = skill_pending_diff_with_staged(home, &json!({"payload": single}), &staged);
        parts.push(format!("## op {}/{total}: {gist}\n\n{diff}", index + 1));
        fold_staged(home, &mut staged, action, name, op);
    }
    if parts.is_empty() {
        "(empty batch)".to_owned()
    } else {
        parts.join("\n\n")
    }
}

// --- /memory and /skills review subcommands ---

fn fmt_state(home: &ProfileHome, subsystem: &str) -> String {
    let on = write_approval_enabled(home, subsystem);
    format!(
        "{subsystem}.write_approval = {}",
        if on { "on" } else { "off" }
    )
}

fn destructive_ops(payload: &Value) -> Vec<&Value> {
    if payload.get("action").and_then(Value::as_str) == Some("batch") {
        payload
            .get("operations")
            .and_then(Value::as_array)
            .map(|ops| {
                ops.iter()
                    .filter(|op| {
                        op.get("action")
                            .and_then(Value::as_str)
                            .map(|action| DESTRUCTIVE_ACTIONS.contains(&action))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        payload
            .get("action")
            .and_then(Value::as_str)
            .filter(|action| DESTRUCTIVE_ACTIONS.contains(action))
            .map(|_| vec![payload])
            .unwrap_or_default()
    }
}

fn matched_entry_lines(payload: &Value) -> Vec<String> {
    destructive_ops(payload)
        .into_iter()
        .map(|op| {
            let action = op.get("action").and_then(Value::as_str).unwrap_or("");
            match op
                .get("matched_entry")
                .and_then(Value::as_str)
                .filter(|entry| !entry.is_empty())
            {
                Some(entry) => format!("{action}s entry: {entry}"),
                None => format!(
                    "{action}: unpinned legacy target \u{2014} reject and recreate before approving"
                ),
            }
        })
        .collect()
}

fn fmt_pending_list(home: &ProfileHome, subsystem: &str) -> String {
    let records = list_pending(home, subsystem);
    if records.is_empty() {
        return format!("No pending {subsystem} writes.");
    }
    let mut lines = vec![format!("Pending {subsystem} writes ({}):", records.len())];
    for record in &records {
        let id = record.get("id").and_then(Value::as_str).unwrap_or("");
        let origin = record
            .get("origin")
            .and_then(Value::as_str)
            .unwrap_or("foreground");
        let tag = if origin == "background_review" {
            " [auto]"
        } else {
            ""
        };
        let summary = record.get("summary").and_then(Value::as_str).unwrap_or("");
        lines.push(format!("  {id}{tag}  {summary}"));
        if subsystem == MEMORY {
            if let Some(payload) = record.get("payload") {
                for line in matched_entry_lines(payload) {
                    lines.push(format!("      {line}"));
                }
            }
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "Apply: /{subsystem} approve <id>   Reject: /{subsystem} reject <id>"
    ));
    if subsystem == SKILLS {
        lines.push("Review full diff: /skills diff <id>".to_owned());
    }
    lines.join("\n")
}

fn usage(subsystem: &str) -> String {
    format!("Usage: /{subsystem} approve|reject <id>  (or 'all')")
}

fn changed_entries(result: &Value, kind: &str) -> Vec<String> {
    let mut out = Vec::new();
    let single_key = format!("{kind}_entry");
    let mut single = result.get(&single_key).and_then(Value::as_str);
    if kind == "patched" && single.is_none() {
        single = result.get("patched_entry_before").and_then(Value::as_str);
    }
    if let Some(text) = single.filter(|text| !text.is_empty()) {
        out.push(text.to_owned());
    }
    let batch_key = format!("{kind}_entries");
    if let Some(Value::Object(batch)) = result.get(&batch_key) {
        let mut sorted: BTreeMap<usize, &str> = BTreeMap::new();
        for (key, value) in batch {
            if let Some(text) = value.as_str() {
                sorted.insert(key.parse::<usize>().unwrap_or(0), text);
            }
        }
        out.extend(sorted.into_values().map(str::to_owned));
    }
    out
}

fn apply_one(home: &ProfileHome, subsystem: &str, record: &Value) -> (bool, String, Value) {
    let payload = record.get("payload").cloned().unwrap_or_else(|| json!({}));
    let result = if subsystem == MEMORY {
        apply_memory_pending(home, &payload)
    } else {
        apply_skill_pending(home, &payload)
    };
    let ok = result
        .get("success")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let error = result
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    (ok, error, result)
}

fn approve(home: &ProfileHome, subsystem: &str, rest: &[&str]) -> String {
    if rest.is_empty() {
        return usage(subsystem);
    }
    let target = rest[0];
    let records = list_pending(home, subsystem);
    if records.is_empty() {
        return format!("No pending {subsystem} writes.");
    }
    let targets: Vec<Value> = if target.eq_ignore_ascii_case("all") {
        records
    } else {
        match get_pending(home, subsystem, target) {
            Some(record) => vec![record],
            None => return format!("No pending {subsystem} write with id '{target}'."),
        }
    };
    let mut applied = 0usize;
    let mut failed: Vec<String> = Vec::new();
    let mut overwritten: Vec<String> = Vec::new();
    let mut patched: Vec<String> = Vec::new();
    let mut removed: Vec<String> = Vec::new();
    for record in &targets {
        let id = record.get("id").and_then(Value::as_str).unwrap_or("");
        let (ok, message, result) = apply_one(home, subsystem, record);
        if ok {
            discard_pending(home, subsystem, id);
            applied += 1;
            for kind in [
                ("replaced", &mut overwritten),
                ("patched", &mut patched),
                ("removed", &mut removed),
            ] {
                for text in changed_entries(&result, kind.0) {
                    kind.1.push(format!("  {id}: {text}"));
                }
            }
        } else {
            failed.push(format!("{id}: {message}"));
        }
    }
    let mut out = vec![format!("Approved {applied} {subsystem} write(s).")];
    if !overwritten.is_empty() {
        out.push("Overwrote entire entry (re-add anything you still need):".to_owned());
        out.extend(overwritten);
    }
    if !patched.is_empty() {
        out.push("Patched entry (as it was before the edit):".to_owned());
        out.extend(patched);
    }
    if !removed.is_empty() {
        out.push("Removed entry (re-add anything you still need):".to_owned());
        out.extend(removed);
    }
    if !failed.is_empty() {
        out.push("Failed:".to_owned());
        out.extend(failed.into_iter().map(|line| format!("  {line}")));
    }
    out.join("\n")
}

fn reject(home: &ProfileHome, subsystem: &str, rest: &[&str]) -> String {
    if rest.is_empty() {
        return usage(subsystem);
    }
    let target = rest[0];
    if target.eq_ignore_ascii_case("all") {
        let n = list_pending(home, subsystem)
            .iter()
            .filter(|record| {
                record
                    .get("id")
                    .and_then(Value::as_str)
                    .map(|id| discard_pending(home, subsystem, id))
                    .unwrap_or(false)
            })
            .count();
        return format!("Rejected {n} pending {subsystem} write(s).");
    }
    if discard_pending(home, subsystem, target) {
        format!("Rejected pending {subsystem} write '{target}'.")
    } else {
        format!("No pending {subsystem} write with id '{target}'.")
    }
}

fn diff(home: &ProfileHome, rest: &[&str]) -> String {
    if rest.is_empty() {
        return "Usage: /skills diff <id>".to_owned();
    }
    let Some(record) = get_pending(home, SKILLS, rest[0]) else {
        return format!("No pending skill write with id '{}'.", rest[0]);
    };
    let id = record.get("id").and_then(Value::as_str).unwrap_or("");
    let summary = record.get("summary").and_then(Value::as_str).unwrap_or("");
    format!(
        "# Pending skill write {id}: {summary}\n\n{}",
        skill_pending_diff(home, &record)
    )
}

fn set_approval(home: &ProfileHome, subsystem: &str, rest: &[&str]) -> String {
    if rest.is_empty() {
        return format!(
            "{}\nSet with: /{subsystem} approval <on|off>",
            fmt_state(home, subsystem)
        );
    }
    let arg = rest[0].trim().to_ascii_lowercase();
    let enabled = match arg.as_str() {
        "on" | "true" | "yes" | "1" | "enable" | "enabled" => true,
        "off" | "false" | "no" | "0" | "disable" | "disabled" => false,
        _ => return format!("Invalid value '{arg}'. Use: on or off."),
    };
    match set_write_approval(home, subsystem, enabled) {
        Ok(_) => format!(
            "{subsystem}.write_approval set to '{}'.",
            if enabled { "on" } else { "off" }
        ),
        Err(error) => format!("Failed to set {subsystem}.write_approval: {error}"),
    }
}

/// Dispatch a `/memory` or `/skills` write-approval subcommand. Returns `None`
/// when the args are not a write-approval subcommand, so callers can fall
/// through to their other handling.
pub fn handle_pending_subcommand(
    home: &ProfileHome,
    subsystem: &str,
    args: &[&str],
) -> Option<String> {
    if !SUBSYSTEMS.contains(&subsystem) {
        return None;
    }
    if args.is_empty() {
        return Some(format!(
            "{}\n\n{}",
            fmt_state(home, subsystem),
            fmt_pending_list(home, subsystem)
        ));
    }
    let sub = args[0].to_ascii_lowercase();
    let rest = &args[1..];
    match sub.as_str() {
        "pending" => Some(fmt_pending_list(home, subsystem)),
        "approve" | "apply" => Some(approve(home, subsystem, rest)),
        "reject" | "deny" | "drop" => Some(reject(home, subsystem, rest)),
        "diff" if subsystem == SKILLS => Some(diff(home, rest)),
        "approval" | "mode" => Some(set_approval(home, subsystem, rest)),
        _ => None,
    }
}

/// Map payload keys retained for skill staging replay.
pub fn flat_skill_payload(action: &str, name: &str, arguments: &Value) -> Value {
    let mut payload: Map<String, Value> = Map::new();
    payload.insert("action".to_owned(), json!(action));
    payload.insert("name".to_owned(), json!(name));
    for key in [
        "content",
        "category",
        "file_path",
        "file_content",
        "old_string",
        "new_string",
        "absorbed_into",
    ] {
        if let Some(value) = arguments.get(key) {
            if !value.is_null() {
                payload.insert(key.to_owned(), value.clone());
            }
        }
    }
    payload.insert(
        "replace_all".to_owned(),
        json!(arguments
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false)),
    );
    Value::Object(payload)
}
