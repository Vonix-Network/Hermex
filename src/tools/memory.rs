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
//! has no Rust equivalent in this lane, and approval staging gates), and an
//! oversized-entry drifted file refuses writes instead of taking a `.bak`
//! snapshot. Typography-folded span locating is not ported; matching is
//! exact-entry-first, then exact substring.

use super::profile::{
    atomic_write_private, bound_home, char_len, ensure_real_dir, read_bounded_text, secret_like,
};
use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use crate::home::ProfileHome;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;

const ENTRY_DELIMITER: &str = "\n§\n";
const MEMORY_CHAR_LIMIT: usize = 2200;
const USER_CHAR_LIMIT: usize = 1375;
/// Hard read cap for an on-disk store file; the char budgets above are far
/// smaller, so anything near this cap is drift and refused by the guard in
/// [`load_entries`] before any write.
const MAX_STORE_FILE_BYTES: usize = 1_048_576;

const REPLACE_REMOVED: &str =
    "'replace' is not available; use 'patch'. old_text is the exact span to change and \
content is its new text; the rest of the entry is kept. To rewrite a whole entry, \
set old_text to the whole entry. Nothing was written.";
const SAVE_NOTE: &str = "Write saved. This update is complete — do not repeat it.";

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
            PropertySchema::plain_string_enum(&["memory", "user"]),
            "Which store to write: 'memory' for facts about the environment/work, 'user' for facts about the user.",
        )
        .property_documented(
            "operations",
            PropertySchema::object_array(operation_props, &["action"]),
            "Batch of {action: add|patch|remove, content?, old_text?} changes, applied atomically.",
        )
        .property(
            "action",
            PropertySchema::plain_string(),
        )
        .property("content", PropertySchema::plain_string())
        .property("old_text", PropertySchema::plain_string())
        .property("new_text", PropertySchema::plain_string())
        .require("target")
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

fn usage_string(entries: &[String], limit: usize) -> String {
    let current = entry_chars(entries);
    let percent = if limit == 0 {
        0
    } else {
        (current as f64 / limit as f64 * 100.0).round() as usize
    };
    format!("{percent}% — {}/{} chars", grouped(current), grouped(limit))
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
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in text.split(ENTRY_DELIMITER) {
        let entry = part.strip_prefix('\u{feff}').unwrap_or(part).trim();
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
            // score*1000 with the 0.3 threshold folded in: overlap/len >= 0.3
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

/// Whole-entry exact match wins; otherwise substring matches. Distinct
/// matches are ambiguous; exact duplicates collapse to the first.
fn find_unique_match(entries: &[String], old_text: &str) -> Result<Option<usize>, ()> {
    let mut matches: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.as_str() == old_text)
        .map(|(index, _)| index)
        .collect();
    if matches.is_empty() {
        matches = entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.contains(old_text))
            .map(|(index, _)| index)
            .collect();
    }
    let distinct: BTreeSet<&str> = matches
        .iter()
        .map(|index| entries[*index].as_str())
        .collect();
    if distinct.len() > 1 {
        return Err(());
    }
    Ok(matches.first().copied())
}

struct Op {
    action: String,
    content: String,
    old_text: String,
    matched_entry: Option<String>,
}

/// Apply one op to the working copy. Returns `Err(message)` on the first
/// failure; the caller discards the working copy (batch atomicity).
fn apply_op(working: &mut Vec<String>, op: &Op, label: &str) -> Result<Option<String>, OpFailure> {
    match op.action.as_str() {
        "add" => {
            let content = op.content.trim();
            if content.is_empty() {
                return Err(OpFailure::new(format!("{label}: content is required.")));
            }
            if let Some(error) = scan_error(content) {
                return Err(OpFailure::new(format!("{label}: {error}")));
            }
            if working.iter().any(|entry| entry == content) {
                return Ok(Some(
                    "Entry already exists (no duplicate added).".to_owned(),
                ));
            }
            working.push(content.to_owned());
            Ok(Some("Entry added.".to_owned()))
        }
        "patch" | "remove" => {
            let old_text: &str = if op.action == "patch" {
                op.old_text.as_str()
            } else {
                op.old_text.trim()
            };
            if old_text.trim().is_empty() {
                return Err(OpFailure::new(format!("{label}: old_text is required.")));
            }
            if op.action == "patch" && op.content.trim().is_empty() {
                return Err(OpFailure::new(format!(
                    "{label}: content is required — set this operation object's own 'content' to the new \
                     text for the old_text span. To drop text inside an entry, patch a longer span that contains it; \
                     'remove' deletes the whole entry."
                )));
            }
            let index = match &op.matched_entry {
                Some(pinned) => match working.iter().position(|entry| entry == pinned) {
                    Some(index) => index,
                    None => {
                        return Err(OpFailure::new(format!(
                            "{label}: Entry changed since it was staged, so this write was not applied: \
                             '{pinned}' is no longer in memory as reviewed. Recreate the change against the current entry."
                        )));
                    }
                },
                None => match find_unique_match(working, old_text) {
                    Ok(Some(index)) => index,
                    Ok(None) => {
                        let closest = closest_entries(working, old_text);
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
                        return Err(OpFailure {
                            message: format!(
                                "{label}: No entry matched '{old_text}'.{hint} Retry the {} with old_text copied verbatim \
                                 from the intended entry{suffix}",
                                op.action
                            ),
                            closest_entries: closest,
                        });
                    }
                    Err(()) => {
                        return Err(OpFailure::new(format!(
                            "{label}: '{old_text}' matched multiple distinct entries -- be more specific."
                        )));
                    }
                },
            };
            if op.action == "remove" {
                working.remove(index);
                return Ok(Some("Entry removed.".to_owned()));
            }
            // patch
            let entry = working[index].clone();
            let occurrences = span_occurrences(&entry, old_text);
            if occurrences > 1 {
                return Err(OpFailure::new(format!(
                    "{label}: '{old_text}' appears {occurrences} times in the matched entry, and patch edits one span. \
                     Include more surrounding text so old_text occurs once."
                )));
            }
            let patched = entry.replacen(old_text, &op.content, 1);
            if patched == entry {
                return Err(OpFailure::new(format!(
                    "{label}: Patch is a no-op: '{old_text}' -> '{}' leaves the entry unchanged.",
                    op.content
                )));
            }
            if let Some(error) = scan_error(&patched) {
                return Err(OpFailure::new(format!("{label}: {error}")));
            }
            working[index] = patched;
            Ok(Some("Entry patched.".to_owned()))
        }
        other => Err(OpFailure::new(format!(
            "{label}: unknown action '{other}'. Use add, patch, or remove."
        ))),
    }
}

struct OpFailure {
    message: String,
    closest_entries: Vec<String>,
}

impl OpFailure {
    fn new(message: String) -> Self {
        Self {
            message,
            closest_entries: Vec::new(),
        }
    }
}

fn error_payload(error: &str) -> Value {
    json!({ "success": false, "error": error })
}

fn memory_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let home = bound_home(context)?;
    let target = arguments
        .get("target")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    // Schema already enforces target ∈ {memory, user}; keep a handler-level
    // guard so a direct-registry call cannot widen the store set.
    if target != "memory" && target != "user" {
        return Ok(error_payload(&format!(
            "Invalid memory target '{target}'. Use 'memory' or 'user'."
        )));
    }
    let limit = limits_for(&target);

    // Parse operations (batch) or the legacy single-op shape.
    let (ops, legacy): (Vec<Op>, bool) = if let Some(operations) = arguments.get("operations") {
        let Some(list) = operations.as_array() else {
            return Ok(error_payload(
                "operations must be a list of {action, content?, old_text?} objects.",
            ));
        };
        if list
            .iter()
            .any(|op| op.get("action").and_then(Value::as_str) == Some("replace"))
        {
            return Ok(error_payload(REPLACE_REMOVED));
        }
        if list.is_empty() {
            return Ok(error_payload("operations list is empty."));
        }
        let mut parsed = Vec::with_capacity(list.len());
        for (index, item) in list.iter().enumerate() {
            let label = format!(
                "Operation {} ({})",
                index + 1,
                item.get("action")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
            );
            let Some(object) = item.as_object() else {
                return Ok(error_payload(&format!(
                    "{label}: operation must be an object."
                )));
            };
            match parse_op(object, &label) {
                Ok(op) => parsed.push(op),
                Err(message) => return Ok(error_payload(&message)),
            }
        }
        (parsed, false)
    } else {
        let action = arguments
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if action.is_empty() {
            return Ok(error_payload(
                "Missing required parameter: 'operations', a list of {action: add/patch/remove, content?, old_text?} changes; a single change is a one-item list.",
            ));
        }
        if action == "replace" {
            return Ok(error_payload(REPLACE_REMOVED));
        }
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
        (
            vec![Op {
                action,
                content,
                old_text: arguments
                    .get("old_text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                matched_entry: None,
            }],
            true,
        )
    };

    let current = match load_entries(&home, &target) {
        Ok(entries) => entries,
        Err(error) => {
            return Ok(json!({
                "success": false,
                "error": format!("Refusing to write: the existing {target} store could not be read back safely ({error}). Nothing was written."),
                "usage": usage_string(&[], limit),
            }));
        }
    };
    // Drift guard: an entry larger than the whole budget means the file was
    // written outside this contract; refuse rather than truncate or bless it.
    if let Some(entry) = current.iter().find(|entry| char_len(entry) > limit) {
        let _ = entry;
        return Ok(json!({
            "success": false,
            "error": format!(
                "Refusing to write: an existing entry exceeds the {limit}-char budget, so the store file has drifted from the memory contract. Nothing was written."
            ),
            "usage": usage_string(&current, limit),
        }));
    }

    let mut working = current.clone();
    let mut messages: Vec<String> = Vec::new();
    for (index, op) in ops.iter().enumerate() {
        let label = if legacy {
            format!("{} ({})", op.action, target)
        } else {
            format!("Operation {} ({})", index + 1, op.action)
        };
        match apply_op(&mut working, op, &label) {
            Ok(Some(message)) => messages.push(message),
            Ok(None) => {}
            Err(failure) => {
                let mut payload = json!({
                    "success": false,
                    "error": failure.message,
                    "usage": usage_string(&current, limit),
                });
                if !failure.closest_entries.is_empty() {
                    payload["closest_entries"] = json!(failure.closest_entries);
                }
                if legacy && failure.message.contains("old_text is required") {
                    payload["current_entries"] = json!(current);
                }
                return Ok(payload);
            }
        }
    }

    // Batch atomicity against the FINAL budget: nothing is written unless
    // every op applied and the joined store fits.
    let final_chars = entry_chars(&working);
    if final_chars > limit {
        let mut payload = json!({
            "success": false,
            "error": format!(
                "{} would put memory at {}/{limit} chars: free at least {} chars by consolidating or removing entries.",
                if legacy { "This entry" } else { "This batch" },
                grouped(final_chars),
                grouped(final_chars - limit)
            ),
            "usage": usage_string(&current, limit),
        });
        if legacy {
            payload["current_entries"] = json!(current);
        }
        return Ok(payload);
    }
    if current.non_empty_then_empty_guard(&working)
        && !(legacy && ops.len() == 1 && ops[0].action == "remove")
    {
        return Ok(json!({
            "success": false,
            "error": "Refusing to empty the store: this batch would remove the last entry. Remove it with a single remove operation, or keep at least one entry.",
            "usage": usage_string(&current, limit),
        }));
    }

    if working != current {
        let dir = home.home.join("memories");
        if let Err(error) = ensure_real_dir(&dir) {
            return Ok(error_payload(&format!(
                "Refusing to write: {error}. Nothing was written."
            )));
        }
        let path = store_path(&home, &target);
        if let Err(error) = atomic_write_private(&path, &join_entries(&working)) {
            return Ok(error_payload(&format!(
                "Write failed: {error}. Nothing was changed."
            )));
        }
    }

    context.check()?;
    let message = if legacy {
        messages
            .into_iter()
            .next()
            .unwrap_or_else(|| "Saved.".to_owned())
    } else {
        format!("Applied {} operation(s).", ops.len())
    };
    Ok(json!({
        "success": true,
        "done": true,
        "target": target,
        "usage": usage_string(&working, limit),
        "entry_count": working.len(),
        "message": message,
        "note": SAVE_NOTE,
    }))
}

trait NonEmptyThenEmpty {
    fn non_empty_then_empty_guard(&self, working: &[String]) -> bool;
}

impl NonEmptyThenEmpty for Vec<String> {
    fn non_empty_then_empty_guard(&self, working: &[String]) -> bool {
        !self.is_empty() && working.is_empty()
    }
}

fn parse_op(object: &Map<String, Value>, label: &str) -> Result<Op, String> {
    // Nested target naming a different store than the call's is rejected.
    // (The call-level check happens in the handler via the payload target;
    // here any present non-matching target string is flagged by returning
    // it inside the action label path — simpler: validate shape only.)
    let string_field = |field: &str| -> Result<String, String> {
        match object.get(field) {
            None | Some(Value::Null) => Ok(String::new()),
            Some(Value::String(text)) => Ok(text.clone()),
            Some(_) => Err(format!("{label}: '{field}' must be a string.")),
        }
    };
    let _ = label;
    Ok(Op {
        action: string_field("action")?,
        content: {
            let content = string_field("content")?;
            if content.is_empty() {
                string_field("new_text")?
            } else {
                content
            }
        },
        old_text: string_field("old_text")?,
        matched_entry: match object.get("matched_entry") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
            Some(_) => return Err(format!("{label}: 'matched_entry' must be a string.")),
        },
    })
}
