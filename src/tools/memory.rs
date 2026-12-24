//! `memory` tool: oracle-shaped add/patch/remove over the selected
//! profile's `memories/MEMORY.md` / `memories/USER.md` stores.
//!
//! Ported from the oracle's `tools/memory_tool.py` +
//! `tools/memory_tool_store.py` observable contract: entry delimiter
//! `"\n§\n"`, char budgets 2200 (memory) / 1375 (user) on the joined store,
//! batch-atomic application against the final budget, unique-span patch,
//! unique-entry remove, duplicate-add no-op, and the upstream removal of the
//! `replace` action (rejected with the upstream message). The oracle has no
//! read/search memory operation — entries are prompt-injected — so this port
//! has none either; read-back happens through a later patch/remove, overflow
//! errors echoing `current_entries`, or the files themselves.
//!
//! Deliberate fail-closed divergences from the oracle, documented in the
//! port result: secret-like payloads are rejected with the runtime redaction
//! shapes (the oracle additionally runs a prompt-injection threat scan that
//! has no Rust equivalent in this lane), and an
//! oversized-entry drifted file refuses writes instead of taking a `.bak`
//! snapshot. Typography-folded span locating is ported.
//!
//! Writes are gated by `memory.write_approval` via `write_approval`: when on,
//! the validated write is pinned and staged under `pending/memory/` for
//! `/memory pending|approve|reject` review instead of touching the store.

use super::profile::{
    atomic_write_private, bound_home, char_len, ensure_real_dir, read_bounded_text, secret_like,
};
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use crate::home::ProfileHome;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const ENTRY_DELIMITER: &str = "\n§\n";
const MEMORY_CHAR_LIMIT: usize = 2200;
const USER_CHAR_LIMIT: usize = 1375;
const MAX_STORE_FILE_BYTES: usize = 1_048_576;
const PATCH_DROP_HINT: &str = "To drop text inside an entry, patch a longer span that contains it; 'remove' deletes the whole entry.";

const REPLACE_REMOVED: &str =
    "'replace' is not available; use 'patch'. old_text is the exact span to change and \
content is its new text; the rest of the entry is kept. To rewrite a whole entry, \
set old_text to the whole entry. Nothing was written.";
const SAVE_NOTE: &str = "Write saved. This update is complete — do not repeat it.";
const MISSING_TARGET: &str = "Missing required target. Retry with target='memory' or target='user' at the top level. For a batch, remove target from every operation; use separate calls for different stores. Nothing was written or staged.";
const MISSING_OPERATIONS: &str = "Missing required parameter: 'operations', a list of {action: add/patch/remove, content?, old_text?} changes; a single change is a one-item list.";

pub(super) fn register_memory_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "memory",
        "Save durable facts across sessions in the bounded built-in memory store. \
         operations[]: add (content), patch (old_text span -> content), remove (old_text). \
         The 'replace' action is not available; use 'patch'.",
        memory_schema(),
        &[Scope::Local],
        memory_handler,
    )
}

fn memory_schema() -> ToolSchema {
    let operation_props = vec![
        ObjectProperty::new("action", PropertySchema::plain_string()),
        ObjectProperty::new("content", PropertySchema::plain_string()),
        ObjectProperty::new("old_text", PropertySchema::plain_string()),
        ObjectProperty::new("new_text", PropertySchema::plain_string()),
        ObjectProperty::new("matched_entry", PropertySchema::plain_string()),
        ObjectProperty::new("target", PropertySchema::plain_string()),
    ];
    ToolSchema::new()
        .property_documented(
            "target",
            PropertySchema::plain_string(),
            "Which store to write: 'memory' for facts about the environment/work, 'user' for facts about the user.",
        )
        .property_documented(
            "operations",
            PropertySchema::object_array(operation_props, &[]),
            "Batch of {action: add|patch|remove, content?, old_text?} changes, applied atomically.",
        )
        .property("action", PropertySchema::plain_string())
        .property("content", PropertySchema::plain_string())
        .property("old_text", PropertySchema::plain_string())
        .property("new_text", PropertySchema::plain_string())
}

fn limits_for(target: &str) -> usize {
    if target == "user" {
        USER_CHAR_LIMIT
    } else {
        MEMORY_CHAR_LIMIT
    }
}

fn store_path(home: &ProfileHome, target: &str) -> PathBuf {
    home.home.join("memories").join(if target == "user" {
        "USER.md"
    } else {
        "MEMORY.md"
    })
}

fn label_for(target: &str) -> &'static str {
    if target == "user" {
        "USER.md"
    } else {
        "MEMORY.md"
    }
}

fn join_entries(entries: &[String]) -> String {
    entries.join(ENTRY_DELIMITER)
}

fn entry_chars(entries: &[String]) -> usize {
    char_len(&join_entries(entries))
}

fn grouped(mut value: usize) -> String {
    let mut out = String::new();
    loop {
        if value >= 1000 {
            out = format!(",{:03}{}", value % 1000, out);
            value /= 1000;
        } else {
            out = format!("{value}{out}");
            break;
        }
    }
    out
}

/// Raw `current/limit` (no spaces) used in error payloads.
fn usage_raw(entries: &[String], limit: usize) -> String {
    format!("{}/{}", grouped(entry_chars(entries)), grouped(limit))
}

/// Human usage line used in successful payloads: truncated percent.
fn usage_pct(entries: &[String], limit: usize) -> String {
    let current = entry_chars(entries);
    let percent = if limit == 0 {
        0
    } else {
        ((current as f64 / limit as f64) * 100.0).floor() as usize
    }
    .min(100);
    format!("{percent}% — {}/{} chars", grouped(current), grouped(limit))
}

fn truthy(value: Option<&serde_yaml::Value>) -> bool {
    match value {
        None | Some(serde_yaml::Value::Null) => false,
        Some(serde_yaml::Value::Bool(flag)) => *flag,
        Some(serde_yaml::Value::Number(number)) => number.as_f64().unwrap_or(0.0) != 0.0,
        Some(serde_yaml::Value::String(text)) => {
            let lower = text.trim().to_ascii_lowercase();
            !matches!(lower.as_str(), "" | "false" | "0" | "no" | "off")
        }
        Some(_) => true,
    }
}

fn store_enabled(home: &ProfileHome, target: &str) -> bool {
    let Ok(config) = crate::config::load(home, false) else {
        return true;
    };
    let Some(section) = crate::config::get(&config, "memory") else {
        return true;
    };
    let key = if target == "user" {
        "user_profile_enabled"
    } else {
        "memory_enabled"
    };
    truthy(section.get(key))
}

/// Load, strip, non-empty-filter, and first-wins dedupe the on-disk entries.
/// Any read/shape problem is an error: the caller must not write over a store
/// it could not read back faithfully (fail closed, never treat as empty).
fn load_entries(home: &ProfileHome, target: &str) -> Result<Vec<String>, String> {
    let path = store_path(home, target);
    let text = match read_bounded_text(&path, MAX_STORE_FILE_BYTES)? {
        Some(text) => text,
        None => return Ok(Vec::new()),
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in text.split(ENTRY_DELIMITER) {
        let entry = part.trim();
        if !entry.is_empty() && seen.insert(entry.to_owned()) {
            entries.push(entry.to_owned());
        }
    }
    Ok(entries)
}

fn scan_error(content: &str) -> Option<String> {
    if secret_like(content) {
        Some(
            "Content blocked: secret-like payload detected (credential-shaped token or assignment). \
             Store a reference to where the secret lives, not the secret itself. Nothing was written."
                .to_owned(),
        )
    } else {
        None
    }
}

fn closest_entries(entries: &[String], old_text: &str) -> Vec<String> {
    fn words(text: &str) -> BTreeSet<String> {
        text.split(|c: char| !(c.is_alphanumeric() || c == '_'))
            .filter(|word| !word.is_empty())
            .map(|word| word.to_lowercase())
            .collect()
    }
    let needle = words(old_text);
    if needle.is_empty() {
        return Vec::new();
    }
    let mut scored: Vec<(usize, usize)> = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            let overlap = needle.intersection(&words(entry)).count();
            (overlap * 1000 / needle.len(), index)
        })
        .filter(|(score, _)| *score >= 300)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(3)
        .map(|(_, index)| entries[index].clone())
        .collect()
}

fn span_occurrences(text: &str, span: &str) -> usize {
    if span.is_empty() || span.len() > text.len() {
        return 0;
    }
    let mut count = 0;
    let mut start = 0;
    while start + span.len() <= text.len() {
        if text[start..].starts_with(span) {
            count += 1;
        }
        match text[start..].char_indices().nth(1) {
            Some((next, _)) => start += next,
            None => break,
        }
    }
    count
}

fn normalize_for_match(text: &str) -> String {
    let replaced = text.replace("\\n", " ");
    let translated: String = replaced
        .chars()
        .map(|c| match c {
            '"' | '`' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' | '\u{201c}'
            | '\u{201d}' | '\u{201e}' | '\u{201f}' => '\'',
            '\u{2010}' | '\u{2011}' | '\u{2012}' | '\u{2013}' | '\u{2014}' | '\u{2015}'
            | '\u{2212}' => '-',
            other => other,
        })
        .collect();
    translated.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Indices of entries containing old_text: exact substring first, then typography-folded.
fn substring_matches(entries: &[String], old_text: &str) -> Vec<usize> {
    let exact: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.contains(old_text))
        .map(|(index, _)| index)
        .collect();
    if !exact.is_empty() {
        return exact;
    }
    let needle = normalize_for_match(old_text);
    if !needle.chars().any(char::is_alphanumeric) {
        return Vec::new();
    }
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| normalize_for_match(entry).contains(&needle))
        .map(|(index, _)| index)
        .collect()
}

enum MatchOutcome {
    Found(usize),
    Ambiguous,
    None,
}

/// Whole-entry exact match wins; otherwise substring matches (with
/// typography-fold fallback). Distinct matches are ambiguous; duplicates
/// collapse to the first.
fn find_unique_match(entries: &[String], old_text: &str) -> MatchOutcome {
    let exact: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.as_str() == old_text)
        .map(|(index, _)| index)
        .collect();
    let matches = if exact.is_empty() {
        substring_matches(entries, old_text)
    } else {
        exact
    };
    let distinct: BTreeSet<&str> = matches
        .iter()
        .map(|index| entries[*index].as_str())
        .collect();
    if distinct.len() > 1 {
        return MatchOutcome::Ambiguous;
    }
    match matches.first() {
        Some(index) => MatchOutcome::Found(*index),
        None => MatchOutcome::None,
    }
}

fn ambiguous_matches(entries: &[String], old_text: &str) -> Vec<String> {
    substring_matches(entries, old_text)
        .into_iter()
        .map(|index| {
            let entry = &entries[index];
            let clipped: String = entry.chars().take(80).collect();
            if char_len(entry) > 80 {
                format!("{clipped}...")
            } else {
                clipped
            }
        })
        .collect()
}

fn no_match_message(entries: &[String], old_text: &str, verb: &str) -> (String, Vec<String>) {
    let closest = closest_entries(entries, old_text);
    let hint = if old_text.contains('§') {
        " old_text must come from ONE entry ('§' separates entries); use one op per entry."
    } else {
        ""
    };
    let suffix = if closest.is_empty() {
        "."
    } else {
        " (closest_entries below)."
    };
    (
        format!(
            "No entry matched '{old_text}'.{hint} Retry the {verb} with old_text copied verbatim from the intended entry{suffix}"
        ),
        closest,
    )
}

struct Op {
    action: String,
    content: String,
    old_text: String,
    matched_entry: Option<String>,
}

fn parse_op(object: &Map<String, Value>) -> Result<Op, String> {
    let string_field = |field: &str| -> Result<String, String> {
        match object.get(field) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(format!("'{field}' must be a string.")),
        }
    };
    let content = {
        let content = string_field("content")?;
        if content.is_empty() {
            string_field("new_text")?
        } else {
            content
        }
    };
    let matched_entry = match object.get("matched_entry") {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(_) => return Err("'matched_entry' must be a string.".to_owned()),
    };
    Ok(Op {
        action: string_field("action")?,
        content,
        old_text: string_field("old_text")?,
        matched_entry,
    })
}

fn error_payload(error: &str) -> Value {
    json!({ "success": false, "error": error })
}

fn batch_failure(
    message: &str,
    current: &[String],
    limit: usize,
    closest: Option<Vec<String>>,
) -> Value {
    let mut payload = json!({
        "success": false,
        "error": format!("{message} No operations were applied (batch is all-or-nothing)."),
        "usage": usage_raw(current, limit),
    });
    if let Some(closest) = closest.filter(|list| !list.is_empty()) {
        payload["closest_entries"] = json!(closest);
    }
    payload
}

fn add_overflow_payload(
    current: &[String],
    limit: usize,
    content: &str,
    message_prefix: &str,
) -> Value {
    let mut next = current.to_vec();
    next.push(content.to_owned());
    let over = entry_chars(&next).saturating_sub(limit);
    let error = format!(
        "{}Memory at {}/{} chars; adding this entry ({} chars) would exceed the limit by {} chars. Retry as ONE 'operations' batch that removes or shortens (patch) stale entries from current_entries below to free at least {} chars AND adds this entry — the limit is checked only on the batch result.",
        message_prefix,
        grouped(entry_chars(current)),
        grouped(limit),
        char_len(content),
        grouped(over),
        grouped(over),
    );
    json!({
        "success": false,
        "error": error,
        "current_entries": current,
        "usage": usage_raw(current, limit),
    })
}

fn legacy_missing_old_text(action: &str, current: &[String], limit: usize) -> Value {
    json!({
        "success": false,
        "error": format!(
            "'{action}' needs old_text -- a short unique substring of the entry to {action}. None was provided. Reissue the {action} with old_text set to part of one of the current_entries below."
        ),
        "current_entries": current,
        "usage": usage_raw(current, limit),
    })
}

fn stage_legacy_write(
    home: &ProfileHome,
    target: &str,
    action: &str,
    content: &str,
    old_text: &str,
    matched_entry: Option<&str>,
) -> Option<Value> {
    let decision = crate::write_approval::evaluate_gate(home, crate::write_approval::MEMORY);
    if decision.allow {
        return None;
    }
    if decision.blocked {
        return Some(error_payload(&decision.message));
    }
    let label = if target == "user" {
        "user profile"
    } else {
        "memory"
    };
    let (summary, detail) = match action {
        "add" => (format!("add to {label}"), content.trim().to_owned()),
        "remove" => (format!("remove from {label}"), old_text.trim().to_owned()),
        "patch" => (
            format!("patch in {label}"),
            format!(
                "entry matching: {old_text}\nspan '{old_text}' becomes: {content} (rest of the entry is kept)"
            ),
        ),
        _ => (
            format!("{action} in {label}"),
            if old_text.trim().is_empty() {
                content.trim().to_owned()
            } else {
                format!(
                    "entry matching: {old_text}\nwhole entry becomes: {content}"
                )
            },
        ),
    };
    let clipped: String = detail.chars().take(120).collect();
    let stage_summary = format!("{summary}: {clipped}");
    let mut payload = json!({
        "action": action,
        "target": target,
        "content": content,
        "old_text": old_text,
    });
    if let Some(entry) = matched_entry {
        payload["matched_entry"] = json!(entry);
    }
    let record = crate::write_approval::stage_write(
        home,
        crate::write_approval::MEMORY,
        payload,
        &stage_summary,
        &crate::write_approval::current_origin(home),
    );
    Some(crate::write_approval::staged_response(&record, &decision))
}

/// Apply the legacy (flat single-op) call. Returns the final response payload.
fn run_legacy(
    home: &ProfileHome,
    target: &str,
    action: &str,
    content: &str,
    old_text: &str,
    gated: bool,
    matched_entry: Option<&str>,
) -> Value {
    if action.is_empty() {
        return error_payload(MISSING_OPERATIONS);
    }
    if action == "replace" {
        return error_payload(REPLACE_REMOVED);
    }
    if !matches!(action, "add" | "patch" | "remove") {
        return error_payload(&format!(
            "Unknown action '{action}'. Use: add, patch, remove"
        ));
    }
    let limit = limits_for(target);
    let current = match load_entries(home, target) {
        Ok(entries) => entries,
        Err(error) => {
            return json!({
                "success": false,
                "error": format!("Refusing to write: the existing {target} store could not be read back safely ({error}). Nothing was written."),
                "usage": usage_raw(&[], limit),
            });
        }
    };
    if let Some(entry) = current.iter().find(|entry| char_len(entry) > limit) {
        let _ = entry;
        return json!({
            "success": false,
            "error": format!(
                "Refusing to write: an existing entry exceeds the {limit}-char budget, so the store file has drifted from the memory contract. Nothing was written."
            ),
            "usage": usage_raw(&current, limit),
        });
    }

    // _validate_single_op
    if action == "add" && content.is_empty() {
        return error_payload("Content is required for 'add' action.");
    }
    if matches!(action, "remove" | "patch") && old_text.is_empty() {
        return legacy_missing_old_text(action, &current, limit);
    }
    if action == "patch" && content.is_empty() {
        return error_payload(&format!(
            "content (the new text for the old_text span) is required for 'patch' action. {PATCH_DROP_HINT}"
        ));
    }

    let mut working = current.clone();
    let mut message = String::new();
    let mut extra = Map::new();
    let mut staged_pin: Option<String> = matched_entry.map(str::to_owned);
    match action {
        "add" => {
            let content = content.trim();
            if content.is_empty() {
                return error_payload("Content cannot be empty.");
            }
            if let Some(error) = scan_error(content) {
                return error_payload(&error);
            }
            if working.iter().any(|entry| entry == content) {
                message = "Entry already exists (no duplicate added).".to_owned();
            } else if entry_chars(&working)
                + if working.is_empty() {
                    0
                } else {
                    char_len(ENTRY_DELIMITER)
                }
                + char_len(content)
                > limit
            {
                return add_overflow_payload(&current, limit, content, "");
            } else {
                working.push(content.to_owned());
                message = "Entry added.".to_owned();
            }
        }
        "patch" | "remove" => {
            let lookup = if action == "patch" {
                old_text
            } else {
                old_text.trim()
            };
            if lookup.trim().is_empty() {
                return error_payload("old_text cannot be empty.");
            }
            let index = if let Some(pin) = matched_entry {
                match working.iter().position(|entry| entry == pin) {
                    Some(found) => found,
                    None => {
                        return error_payload(&format!(
                            "Entry changed since it was staged, so this write was not applied: '{pin}' is no longer in memory as reviewed. Recreate the change against the current entry or reject it; the pending record has been preserved."
                        ));
                    }
                }
            } else {
                match find_unique_match(&current, lookup) {
                    MatchOutcome::Found(index) => index,
                    MatchOutcome::Ambiguous => {
                        return json!({
                            "success": false,
                            "error": format!("Multiple entries matched '{lookup}'. Be more specific."),
                            "matches": ambiguous_matches(&current, lookup),
                        });
                    }
                    MatchOutcome::None => {
                        let (error, closest) = no_match_message(&current, lookup, action);
                        let mut payload = json!({
                            "success": false,
                            "error": error,
                            "current_entries": current,
                        });
                        if !closest.is_empty() {
                            payload["closest_entries"] = json!(closest);
                        }
                        return payload;
                    }
                }
            };
            if action == "remove" {
                let removed = working.remove(index);
                if staged_pin.is_none() {
                    staged_pin = Some(removed.clone());
                }
                message = "Entry removed.".to_owned();
                extra.insert("removed_entry".to_owned(), json!(removed));
            } else {
                if content.trim().is_empty() {
                    return error_payload(&format!("new_text cannot be empty. {PATCH_DROP_HINT}"));
                }
                let entry = current[index].clone();
                if staged_pin.is_none() {
                    staged_pin = Some(entry.clone());
                }
                let occurrences = span_occurrences(&entry, lookup);
                if occurrences > 1 {
                    return error_payload(&format!(
                        "'{lookup}' appears {occurrences} times in the matched entry, and patch edits one span. Include more surrounding text so old_text occurs once."
                    ));
                }
                let patched = entry.replacen(lookup, content, 1);
                if patched == entry {
                    return error_payload(&format!(
                        "Patch is a no-op: '{lookup}' -> '{content}' leaves the entry unchanged."
                    ));
                }
                if let Some(error) = scan_error(&patched) {
                    return error_payload(&error);
                }
                working[index] = patched.clone();
                let new_total = entry_chars(&working);
                if new_total > limit {
                    return json!({
                        "success": false,
                        "error": format!(
                            "Patch would put memory at {}/{} chars. Shorten the new text, or 'remove' other stale or less important entries to make room (see current_entries below), then retry — all in this turn.",
                            grouped(new_total), grouped(limit)
                        ),
                        "current_entries": current,
                        "usage": usage_raw(&current, limit),
                    });
                }
                message = "Entry patched.".to_owned();
                extra.insert("patched_entry_before".to_owned(), json!(entry));
                extra.insert("patched_entry_after".to_owned(), json!(patched));
            }
        }
        _ => unreachable!(),
    }

    if working != current {
        if gated {
            if let Some(staged) = stage_legacy_write(
                home,
                target,
                action,
                content,
                old_text,
                staged_pin.as_deref(),
            ) {
                return staged;
            }
        }
        let dir = home.home.join("memories");
        if let Err(error) = ensure_real_dir(&dir) {
            return error_payload(&format!("Refusing to write: {error}. Nothing was written."));
        }
        let path = store_path(home, target);
        if let Err(error) = atomic_write_private(&path, &join_entries(&working)) {
            return error_payload(&format!("Write failed: {error}. Nothing was changed."));
        }
    }
    let mut payload = json!({
        "success": true,
        "done": true,
        "target": target,
        "usage": usage_pct(&working, limit),
        "entry_count": working.len(),
        "message": message,
    });
    for (key, value) in extra {
        payload[key] = value;
    }
    payload["note"] = json!(SAVE_NOTE);
    payload
}

/// Apply a non-empty batch atomically against the final budget.
fn stage_batch_write(
    home: &ProfileHome,
    target: &str,
    raw_ops: &[Value],
    ops: &[Op],
    matched: &[Option<String>],
) -> Option<Value> {
    let decision = crate::write_approval::evaluate_gate(home, crate::write_approval::MEMORY);
    if decision.allow {
        return None;
    }
    if decision.blocked {
        return Some(error_payload(&decision.message));
    }
    let label = if target == "user" {
        "user profile"
    } else {
        "memory"
    };
    let summary = format!("apply {} op(s) to {label}", ops.len());
    let mut detail_lines: Vec<String> = Vec::with_capacity(ops.len());
    let mut payload_ops: Vec<Value> = Vec::with_capacity(ops.len());
    for (index, (raw, op)) in raw_ops.iter().zip(ops.iter()).enumerate() {
        let mut object = raw.as_object().cloned().unwrap_or_default();
        let action = op.action.as_str();
        match action {
            "replace" | "remove" | "patch" => {
                if let Some(Some(entry)) = matched.get(index) {
                    object.insert("matched_entry".to_owned(), json!(entry));
                }
                if action == "remove" {
                    detail_lines.push(format!("- remove: {}", op.old_text.trim()));
                } else if action == "patch" {
                    detail_lines.push(format!(
                        "- patch span '{}' -> '{}' (rest of the entry is kept)",
                        op.old_text.trim(),
                        op.content.trim()
                    ));
                } else {
                    detail_lines.push(format!("- {}: {}", action, op.content.trim()));
                }
            }
            _ => detail_lines.push(format!("- {action}: {}", op.content.trim())),
        }
        payload_ops.push(Value::Object(object));
    }
    let detail = detail_lines.join("\n");
    let clipped: String = detail.chars().take(120).collect();
    let stage_summary = format!("{summary}: {clipped}");
    let payload = json!({
        "action": "batch",
        "target": target,
        "operations": payload_ops,
    });
    let record = crate::write_approval::stage_write(
        home,
        crate::write_approval::MEMORY,
        payload,
        &stage_summary,
        &crate::write_approval::current_origin(home),
    );
    Some(crate::write_approval::staged_response(&record, &decision))
}

fn run_batch(home: &ProfileHome, target: &str, raw_ops: &[Value], gated: bool) -> Value {
    let limit = limits_for(target);
    let current = match load_entries(home, target) {
        Ok(entries) => entries,
        Err(error) => {
            return json!({
                "success": false,
                "error": format!("Refusing to write: the existing {target} store could not be read back safely ({error}). Nothing was written."),
                "usage": usage_raw(&[], limit),
            });
        }
    };
    if current.iter().any(|entry| char_len(entry) > limit) {
        return json!({
            "success": false,
            "error": format!(
                "Refusing to write: an existing entry exceeds the {limit}-char budget, so the store file has drifted from the memory contract. Nothing was written."
            ),
            "usage": usage_raw(&current, limit),
        });
    }
    let mut ops: Vec<Op> = Vec::with_capacity(raw_ops.len());
    for (index, item) in raw_ops.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return error_payload(&format!(
                "Operation {}: operation must be an object.",
                index + 1
            ));
        };
        match parse_op(object) {
            Ok(op) => ops.push(op),
            Err(error) => {
                return error_payload(&format!("Operation {}: {error}", index + 1));
            }
        }
    }
    // Pre-scan add content before touching the store.
    for (index, op) in ops.iter().enumerate() {
        if op.action == "add" && !op.content.is_empty() {
            let content = op.content.trim();
            if !content.is_empty() {
                if let Some(error) = scan_error(content) {
                    return error_payload(&format!("Operation {}: {error}", index + 1));
                }
            }
        }
    }

    let mut working = current.clone();
    let mut matched: Vec<Option<String>> = Vec::with_capacity(ops.len());
    let mut produced: BTreeMap<usize, String> = BTreeMap::new();
    for (index, op) in ops.iter().enumerate() {
        let pos = format!(
            "Operation {} ({})",
            index + 1,
            if op.action.is_empty() {
                "unknown"
            } else {
                op.action.as_str()
            }
        );
        let action = op.action.as_str();
        let (content, old_text) = if action == "patch" {
            (op.content.as_str(), op.old_text.as_str())
        } else {
            (op.content.trim(), op.old_text.trim())
        };
        match action {
            "add" => {
                if content.is_empty() {
                    return batch_failure(
                        &format!("{pos}: content is required."),
                        &current,
                        limit,
                        None,
                    );
                }
                if !working.iter().any(|entry| entry == content) {
                    working.push(content.to_owned());
                }
                matched.push(None);
                continue;
            }
            "replace" | "remove" | "patch" => {}
            _ => {
                return batch_failure(
                    &format!("{pos}: unknown action. Use add, patch, or remove."),
                    &current,
                    limit,
                    None,
                );
            }
        }
        if old_text.trim().is_empty() {
            return batch_failure(
                &format!("{pos}: old_text is required."),
                &current,
                limit,
                None,
            );
        }
        if action == "replace" && content.is_empty() {
            return batch_failure(
                &format!(
                    "{pos}: content is required — set this operation object's own 'content' to the COMPLETE new entry (or use action='remove' to delete)."
                ),
                &current,
                limit,
                None,
            );
        }
        if action == "patch" && content.trim().is_empty() {
            return batch_failure(
                &format!(
                    "{pos}: content is required — set this operation object's own 'content' to the new text for the old_text span. {PATCH_DROP_HINT}"
                ),
                &current,
                limit,
                None,
            );
        }
        let index_in_working = if let Some(pinned) = &op.matched_entry {
            match working.iter().position(|entry| entry == pinned) {
                Some(found) => found,
                None => {
                    return batch_failure(
                        &format!(
                            "{pos}: Entry changed since it was staged, so this write was not applied: '{pinned}' is no longer in memory as reviewed. Recreate the change against the current entry or reject it; the pending record has been preserved."
                        ),
                        &current,
                        limit,
                        None,
                    );
                }
            }
        } else {
            match find_unique_match(&working, old_text) {
                MatchOutcome::Found(found) => found,
                MatchOutcome::Ambiguous => {
                    return batch_failure(
                        &format!(
                            "{pos}: '{old_text}' matched multiple distinct entries -- be more specific."
                        ),
                        &current,
                        limit,
                        None,
                    );
                }
                MatchOutcome::None => {
                    let (message, closest) = no_match_message(&working, old_text, action);
                    return batch_failure(
                        &format!("{pos}: {message}"),
                        &current,
                        limit,
                        Some(closest),
                    );
                }
            }
        };
        let previous = working[index_in_working].clone();
        if action != "patch" {
            if action == "replace" {
                working[index_in_working] = content.to_owned();
            } else {
                working.remove(index_in_working);
            }
            matched.push(Some(previous));
            continue;
        }
        let occurrences = span_occurrences(&previous, old_text);
        if occurrences > 1 {
            return batch_failure(
                &format!(
                    "{pos}: '{old_text}' appears {occurrences} times in the matched entry, and patch edits one span. Include more surrounding text so old_text occurs once."
                ),
                &current,
                limit,
                None,
            );
        }
        let patched = previous.replacen(old_text, content, 1);
        if patched == previous {
            return batch_failure(
                &format!(
                    "{pos}: Patch is a no-op: '{old_text}' -> '{content}' leaves the entry unchanged."
                ),
                &current,
                limit,
                None,
            );
        }
        if let Some(error) = scan_error(&patched) {
            return batch_failure(&format!("{pos}: {error}"), &current, limit, None);
        }
        working[index_in_working] = patched.clone();
        matched.push(Some(previous));
        produced.insert(index + 1, patched);
    }

    if !current.is_empty() && working.is_empty() && !(ops.len() == 1 && ops[0].action == "remove") {
        let label = label_for(target);
        return batch_failure(
            &format!(
                "Refusing to empty {label}: this batch would remove every entry from a previously non-empty store. Keep at least one entry — merge overlapping entries into a shorter one instead of removing the last one. To delete the final entry deliberately, remove it alone in a one-item batch."
            ),
            &current,
            limit,
            None,
        );
    }

    let new_total = entry_chars(&working);
    let all_remove = ops.iter().all(|op| op.action == "remove");
    let lone_noop = ops.len() == 1 && working == current;
    let grows = !(all_remove || lone_noop);
    if grows && new_total > limit {
        if ops.len() == 1 && ops[0].action == "add" {
            let content = ops[0].content.trim();
            return add_overflow_payload(&current, limit, content, "");
        }
        return batch_failure(
            &format!(
                "Applying all {} operations would put memory at {}/{} chars: free at least {} chars more. Add removes or shortening patches of other stale entries to the same batch, then retry.",
                raw_ops.len(),
                grouped(new_total),
                grouped(limit),
                grouped(new_total.saturating_sub(limit))
            ),
            &current,
            limit,
            None,
        );
    }

    if working != current {
        if gated {
            if let Some(staged) = stage_batch_write(home, target, raw_ops, &ops, &matched) {
                return staged;
            }
        }
        let dir = home.home.join("memories");
        if let Err(error) = ensure_real_dir(&dir) {
            return error_payload(&format!("Refusing to write: {error}. Nothing was written."));
        }
        let path = store_path(home, target);
        if let Err(error) = atomic_write_private(&path, &join_entries(&working)) {
            return error_payload(&format!("Write failed: {error}. Nothing was changed."));
        }
    }

    let mut replaced: Map<String, Value> = Map::new();
    let mut patched: Map<String, Value> = Map::new();
    let mut patched_after: Map<String, Value> = Map::new();
    let mut removed: Map<String, Value> = Map::new();
    for (index, (op, previous)) in ops.iter().zip(matched.iter()).enumerate() {
        let Some(previous) = previous else { continue };
        match op.action.as_str() {
            "replace" => {
                replaced.insert((index + 1).to_string(), json!(previous));
            }
            "patch" => {
                patched.insert((index + 1).to_string(), json!(previous));
                if let Some(after) = produced.get(&(index + 1)) {
                    patched_after.insert((index + 1).to_string(), json!(after));
                }
            }
            "remove" => {
                removed.insert((index + 1).to_string(), json!(previous));
            }
            _ => {}
        }
    }
    let mut payload = json!({
        "success": true,
        "done": true,
        "target": target,
        "usage": usage_pct(&working, limit),
        "entry_count": working.len(),
        "message": format!("Applied {} operation(s).", ops.len()),
    });
    if !replaced.is_empty() {
        payload["replaced_entries"] = Value::Object(replaced);
    }
    if !patched.is_empty() {
        payload["patched_entries"] = Value::Object(patched);
        payload["patched_entries_after"] = Value::Object(patched_after);
    }
    if !removed.is_empty() {
        payload["removed_entries"] = Value::Object(removed);
    }
    payload["note"] = json!(SAVE_NOTE);
    payload
}

fn memory_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    Ok(memory_request(&home, arguments, true))
}

/// Core memory tool body. `gated` is false only when replaying an approved
/// pending write (`apply_memory_pending`) so the gate is not re-entered.
fn memory_request(home: &ProfileHome, arguments: &Value, gated: bool) -> Value {
    // Target validation happens before any store access or operation checks.
    let target_value = arguments.get("target");
    if target_value.is_none() || matches!(target_value, Some(Value::Null)) {
        return error_payload(MISSING_TARGET);
    }
    let target = match target_value.and_then(Value::as_str) {
        Some(target) if matches!(target, "memory" | "user") => target.to_owned(),
        Some(target) => {
            return error_payload(&format!(
                "Invalid memory target '{target}'. Use 'memory' or 'user'."
            ));
        }
        None => {
            let rendered = target_value
                .map(|value| value.to_string().trim_matches('"').to_owned())
                .unwrap_or_default();
            return error_payload(&format!(
                "Invalid memory target '{rendered}'. Use 'memory' or 'user'."
            ));
        }
    };

    // Nested op targets may be absent/null/equal; any different one is two stores in one call.
    if let Some(Value::Array(list)) = arguments.get("operations") {
        for (index, op) in list.iter().enumerate() {
            if let Some(object) = op.as_object() {
                if let Some(nested) = object.get("target") {
                    if !nested.is_null() && nested.as_str() != Some(target.as_str()) {
                        return error_payload(&format!(
                            "Operation {} names a different target than the one at the top level. One call writes one store: retry with separate calls for different stores. Nothing was written or staged.",
                            index + 1
                        ));
                    }
                }
            }
        }
    }

    if !store_enabled(home, &target) {
        return json!({
            "success": false,
            "error": format!("Built-in {} writes are disabled in memory config.", label_for(&target)),
            "target": target,
        });
    }

    // Decide batch vs legacy the way Python truthiness does: an empty `operations`
    // list falls through to the legacy shape (and the missing-parameter guard).
    let operations_value = arguments.get("operations");
    let batch_list: Option<&Vec<Value>> = match operations_value {
        Some(Value::Array(list)) if !list.is_empty() => Some(list),
        Some(Value::Array(_)) => None,
        Some(Value::Null) | Some(Value::Bool(false)) => None,
        Some(Value::String(s)) if s.is_empty() => None,
        Some(Value::Number(n)) if n.as_f64() == Some(0.0) => None,
        Some(_) => {
            return error_payload(
                "operations must be a list of {action, content?, old_text?} objects.",
            );
        }
        _ => None,
    };

    if let Some(list) = batch_list {
        if list.iter().any(|op| {
            op.as_object()
                .and_then(|object| object.get("action"))
                .and_then(Value::as_str)
                == Some("replace")
        }) {
            return error_payload(REPLACE_REMOVED);
        }
        return run_batch(home, &target, list, gated);
    }

    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let mut content = arguments
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let new_text = arguments
        .get("new_text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if content.is_empty() && !new_text.is_empty() {
        content = new_text.to_owned();
    }
    let old_text = arguments
        .get("old_text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let matched_entry = arguments
        .get("matched_entry")
        .and_then(Value::as_str)
        .filter(|entry| !entry.is_empty());
    run_legacy(
        home,
        &target,
        &action,
        &content,
        &old_text,
        gated,
        matched_entry,
    )
}

fn payload_destructive_ops(payload: &Value) -> Vec<&Value> {
    if payload.get("action").and_then(Value::as_str) == Some("batch") {
        payload
            .get("operations")
            .and_then(Value::as_array)
            .map(|ops| {
                ops.iter()
                    .filter(|op| {
                        op.get("action")
                            .and_then(Value::as_str)
                            .map(|action| matches!(action, "replace" | "remove" | "patch"))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        payload
            .get("action")
            .and_then(Value::as_str)
            .filter(|action| matches!(*action, "replace" | "remove" | "patch"))
            .map(|_| vec![payload])
            .unwrap_or_default()
    }
}

/// Replay an approved pending payload without re-entering the gate. Destructive
/// operations must carry a pinned `matched_entry`; pre-pinning records are
/// refused rather than applied against potentially different entries.
pub(crate) fn apply_memory_pending(home: &ProfileHome, payload: &Value) -> Value {
    let unpinned = payload_destructive_ops(payload).into_iter().any(|op| {
        op.get("matched_entry")
            .and_then(Value::as_str)
            .map(str::is_empty)
            .unwrap_or(true)
    });
    if unpinned {
        return error_payload(
            "This destructive pending write predates entry pinning and cannot be verified; nothing was applied. Reject it and recreate the change.",
        );
    }
    memory_request(home, payload, false)
}
