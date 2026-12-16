//! `todo_list` — the pinned oracle's in-memory revisioned task list.
//!
//! Ported from `tools/todo_tool.py` at oracle commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`. State is one [`TodoStore`]
//! per [`ToolRuntime`](super::ToolRuntime): the oracle keeps one `TodoStore`
//! per `AIAgent`, and a runtime is this port's per-agent tool seam. Nothing is
//! persisted, read from disk, or sent over the network.
//!
//! The handler mirrors the upstream normalization rules exactly for the
//! differential fixtures: dedupe by id (last occurrence wins), the
//! `in_progress` lift ahead of an earlier pending item, the 256-item and
//! 4000-character caps, dangling/cyclic parent repair, merge-by-id, and the
//! rejected-write rollback. Malformed item values become the same
//! deterministic placeholders the oracle produces.

use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// Maximum characters kept from one todo description.
pub const MAX_TODO_CONTENT_CHARS: usize = 4000;
/// Maximum items kept in one store.
pub const MAX_TODO_ITEMS: usize = 256;
/// Max single todo tool-result payload accepted during history hydration.
pub const MAX_TODO_RESULT_CHARS: usize = 512_000;
/// Persisted header marking a synthetic post-compaction task-list row.
pub const TODO_INJECTION_HEADER: &str =
    "[Your active task list was preserved across context compression]";
/// Closes a folded snapshot block so stale blocks can be stripped cleanly.
pub const TODO_INJECTION_FOOTER: &str = "[End of preserved task list]";
const TRUNCATION_MARKER: &str = "… [truncated]";

/// Exact model-facing description from the pinned oracle.
const TODO_DESCRIPTION: &str = "Track a task list for multi-step work (3+ steps). Use for complex tasks \
with 3+ steps or when the user provides multiple tasks. For 'all N items' tasks, enumerate every instance \
as its own checklist item so none are silently dropped. Call with no parameters to read the current list.\n\
List order is priority. Only ONE item in_progress at a time. Break large phases into subtasks via parent. \
Mark an item completed only after the work is verified done, never based on intent. If something fails, \
cancel it and add a revised item. Always returns the full current list.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl TodoStatus {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "pending" => Some(Self::Pending),
            "in_progress" => Some(Self::InProgress),
            "completed" => Some(Self::Completed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TodoItem {
    id: String,
    content: String,
    status: TodoStatus,
    parent: Option<String>,
}

impl TodoItem {
    fn to_json(&self) -> Value {
        let mut value = json!({
            "id": self.id,
            "content": self.content,
            "status": self.status.as_str(),
        });
        if let (Some(parent), Some(object)) = (&self.parent, value.as_object_mut()) {
            object.insert("parent".to_owned(), json!(parent));
        }
        value
    }
}

/// One in-memory task list with a monotonic revision.
#[derive(Debug, Default)]
struct TodoStore {
    items: Vec<TodoItem>,
    revision: u64,
}

impl TodoStore {
    fn read(&self) -> Vec<TodoItem> {
        self.items.clone()
    }

    fn has_items(&self) -> bool {
        !self.items.is_empty()
    }

    fn snapshot(&self) -> Value {
        json!({
            "todos": self.read().iter().map(TodoItem::to_json).collect::<Vec<_>>(),
            "revision": self.revision,
        })
    }

    /// Restore a trusted snapshot without manufacturing a new revision.
    fn restore(&mut self, todos: &[Value], revision: Option<u64>) -> Result<Vec<TodoItem>, String> {
        self.items = Self::fresh_items(todos)?;
        self.settle();
        self.revision = revision.unwrap_or(0);
        Ok(self.read())
    }

    /// Render active items for post-compression injection, or `None` when
    /// nothing is active. Only pending/in_progress items are injected; a
    /// parent is kept when any descendant is active.
    fn format_for_injection(&self) -> Option<String> {
        if self.items.is_empty() {
            return None;
        }
        let mut by_parent: BTreeMap<&str, Vec<&TodoItem>> = BTreeMap::new();
        for item in &self.items {
            if let Some(parent) = item.parent.as_deref() {
                by_parent.entry(parent).or_default().push(item);
            }
        }
        fn marker(status: TodoStatus) -> &'static str {
            match status {
                TodoStatus::Completed => "[x]",
                TodoStatus::InProgress => "[>]",
                TodoStatus::Pending => "[ ]",
                TodoStatus::Cancelled => "[~]",
            }
        }
        fn render(
            item: &TodoItem,
            depth: usize,
            by_parent: &BTreeMap<&str, Vec<&TodoItem>>,
            out: &mut Vec<String>,
        ) -> bool {
            let mut kid_lines: Vec<String> = Vec::new();
            let mut has_active_kid = false;
            if let Some(kids) = by_parent.get(item.id.as_str()) {
                for kid in kids {
                    has_active_kid |= render(kid, depth + 1, by_parent, &mut kid_lines);
                }
            }
            let keep = matches!(item.status, TodoStatus::Pending | TodoStatus::InProgress)
                || has_active_kid;
            if keep {
                out.push(format!(
                    "{}- {} {}. {} ({})",
                    "  ".repeat(depth),
                    marker(item.status),
                    item.id,
                    item.content,
                    item.status.as_str()
                ));
                out.extend(kid_lines);
            }
            keep
        }
        let mut lines = vec![TODO_INJECTION_HEADER.to_owned()];
        for item in &self.items {
            if item.parent.is_none() {
                render(item, 0, &by_parent, &mut lines);
            }
        }
        if lines.len() > 1 {
            Some(lines.join("\n"))
        } else {
            None
        }
    }

    /// Replace the list, or merge by id. A rejected write leaves the previous
    /// list untouched; the revision advances only when the settled list changed.
    fn write(&mut self, todos: &[Value], merge: bool) -> Result<Vec<TodoItem>, String> {
        let before = self.items.clone();
        if merge {
            if let Err(error) = self.merge(todos) {
                self.items = before;
                return Err(error);
            }
        } else {
            match Self::fresh_items(todos) {
                Ok(items) => self.items = items,
                Err(error) => {
                    self.items = before;
                    return Err(error);
                }
            }
        }
        self.settle();
        if self.items != before {
            self.revision = self.revision.saturating_add(1);
        }
        Ok(self.read())
    }

    fn settle(&mut self) {
        self.items.truncate(MAX_TODO_ITEMS);
        sanitize_parents(&mut self.items);
    }

    fn merge(&mut self, todos: &[Value]) -> Result<(), String> {
        for value in dedupe_by_id(todos) {
            let Some(object) = value.as_object() else {
                return Err("todo merge items must be objects".to_owned());
            };
            let item_id = object
                .get("id")
                .map(python_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            if item_id.is_empty() {
                continue;
            }
            if let Some(index) = self.items.iter().position(|item| item.id == item_id) {
                let current = &mut self.items[index];
                if let Some(content) = object.get("content").filter(|value| is_truthy(value)) {
                    current.content = cap_content(python_str(content).trim());
                }
                if let Some(status) = object.get("status").filter(|value| is_truthy(value)) {
                    if let Some(parsed) = TodoStatus::parse(&python_str(status)) {
                        current.status = parsed;
                    }
                }
                if object.contains_key("parent") {
                    let parent = object
                        .get("parent")
                        .filter(|value| is_truthy(value))
                        .map(python_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    current.parent = if parent.is_empty() {
                        None
                    } else {
                        Some(parent)
                    };
                }
                continue;
            }
            self.items.push(validate(value)?);
        }
        self.items = normalize_order(std::mem::take(&mut self.items));
        Ok(())
    }

    fn fresh_items(todos: &[Value]) -> Result<Vec<TodoItem>, String> {
        let mut items = Vec::with_capacity(todos.len());
        for value in dedupe_by_id(todos) {
            items.push(validate(value)?);
        }
        Ok(normalize_order(items))
    }
}

fn cap_content(content: &str) -> String {
    if content.chars().count() <= MAX_TODO_CONTENT_CHARS {
        return content.to_owned();
    }
    let keep = MAX_TODO_CONTENT_CHARS - TRUNCATION_MARKER.chars().count();
    let mut capped = content.chars().take(keep).collect::<String>();
    capped.push_str(TRUNCATION_MARKER);
    capped
}

fn validate(value: &Value) -> Result<TodoItem, String> {
    let Some(object) = value.as_object() else {
        return Ok(TodoItem {
            id: "?".to_owned(),
            content: "(invalid item)".to_owned(),
            status: TodoStatus::Pending,
            parent: None,
        });
    };
    let id = object
        .get("id")
        .map(python_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let id = if id.is_empty() { "?".to_owned() } else { id };
    let content = object
        .get("content")
        .map(python_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    if content.is_empty() {
        return Err(format!(
            "Todo item '{id}' has empty or missing content. Each item must have a non-empty description."
        ));
    }
    let status = TodoStatus::parse(
        &object
            .get("status")
            .map(python_str)
            .unwrap_or_else(|| "pending".to_owned()),
    )
    .unwrap_or(TodoStatus::Pending);
    let parent = object
        .get("parent")
        .filter(|value| is_truthy(value))
        .map(python_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    Ok(TodoItem {
        id: id.clone(),
        content: cap_content(&content),
        status,
        parent: if parent.is_empty() || parent == id {
            None
        } else {
            Some(parent)
        },
    })
}

/// Upstream `bool(value)` for the JSON values a merge update can carry.
fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Python `str(value)` for the scalar values seen in todo arguments.
fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        Value::Array(_) | Value::Object(_) => value.to_string(),
    }
}

fn dedupe_by_id(todos: &[Value]) -> Vec<&Value> {
    let mut last_index: BTreeMap<String, usize> = BTreeMap::new();
    for (index, value) in todos.iter().enumerate() {
        let key = match value.as_object() {
            Some(object) => {
                let id = object
                    .get("id")
                    .map(python_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned();
                if id.is_empty() {
                    "?".to_owned()
                } else {
                    id
                }
            }
            None => format!("__invalid_{index}"),
        };
        last_index.insert(key, index);
    }
    let mut indices = last_index.into_values().collect::<Vec<_>>();
    indices.sort_unstable();
    indices
        .into_iter()
        .filter_map(|index| todos.get(index))
        .collect()
}

fn normalize_order(mut items: Vec<TodoItem>) -> Vec<TodoItem> {
    if items.iter().any(|item| item.parent.is_some()) {
        return items;
    }
    let Some(active) = items
        .iter()
        .position(|item| item.status == TodoStatus::InProgress)
    else {
        return items;
    };
    let Some(pending) = items.get(..active).and_then(|head| {
        head.iter()
            .position(|item| item.status == TodoStatus::Pending)
    }) else {
        return items;
    };
    let active_item = items.remove(active);
    items.insert(pending, active_item);
    items
}

/// Drop dangling parent references and cut cycles in place; such items become
/// roots, exactly as the oracle's `_sanitize_parents` does.
fn sanitize_parents(items: &mut [TodoItem]) {
    let by_id = items
        .iter()
        .enumerate()
        .map(|(index, item)| (item.id.clone(), index))
        .collect::<BTreeMap<_, _>>();
    for item in items.iter_mut() {
        if let Some(parent) = &item.parent {
            if !by_id.contains_key(parent) {
                item.parent = None;
            }
        }
    }
    for start in 0..items.len() {
        let mut walked = BTreeMap::from([(items[start].id.clone(), start)]);
        let mut node = start;
        while let Some(parent) = items[node].parent.clone() {
            if let Some(&parent_index) = walked.get(&parent) {
                items[parent_index].parent = None;
                break;
            }
            let Some(&next) = by_id.get(&parent) else {
                break;
            };
            walked.insert(items[next].id.clone(), next);
            node = next;
        }
    }
}

fn result_json(items: &[TodoItem], revision: u64) -> Value {
    let mut summary = Map::new();
    summary.insert("total".to_owned(), json!(items.len()));
    for status in [
        TodoStatus::Pending,
        TodoStatus::InProgress,
        TodoStatus::Completed,
        TodoStatus::Cancelled,
    ] {
        let count = items.iter().filter(|item| item.status == status).count();
        summary.insert(status.as_str().to_owned(), json!(count));
    }
    json!({
        "todos": items.iter().map(TodoItem::to_json).collect::<Vec<_>>(),
        "revision": revision,
        "summary": summary,
    })
}

fn todo_schema() -> ToolSchema {
    let items = vec![
        ObjectProperty::new("id", PropertySchema::plain_string()),
        ObjectProperty::described(
            "content",
            PropertySchema::plain_string(),
            "Task description",
        ),
        ObjectProperty::new(
            "status",
            PropertySchema::plain_string_enum(&[
                "pending",
                "in_progress",
                "completed",
                "cancelled",
            ]),
        ),
        ObjectProperty::described(
            "parent",
            PropertySchema::plain_string(),
            "Optional id of another item, making this a nested subtask. Omit for top-level.",
        ),
    ];
    ToolSchema::new()
        .property_documented(
            "todos",
            PropertySchema::object_array_passthrough(items, &["id", "content", "status"]),
            "Task items to write.",
        )
        .property_default(
            "merge",
            PropertySchema::boolean(),
            "true: update existing items by id, add new ones. false: replace the entire list with a fresh plan.",
            json!(false),
        )
}

/// Register `todo_list` with the one in-memory store shared by every call on
/// the resulting runtime.
pub(super) fn register_todo_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let store = Arc::new(Mutex::new(TodoStore::default()));
    registry.register(
        "todo_list",
        TODO_DESCRIPTION,
        todo_schema(),
        &[Scope::Local, Scope::Hosted],
        move |context, arguments| todo_handler(&store, context, arguments),
    )
}

fn todo_handler(
    store: &Arc<Mutex<TodoStore>>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let merge = arguments
        .get("merge")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut store = store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let items = match arguments.get("todos") {
        None => store.read(),
        Some(value) => {
            let Some(todos) = value.as_array() else {
                let type_name = match value {
                    Value::Null => "NoneType",
                    Value::Bool(_) => "bool",
                    Value::Number(number) => {
                        if number.is_i64() || number.is_u64() {
                            "int"
                        } else {
                            "float"
                        }
                    }
                    Value::String(_) => "str",
                    Value::Array(_) => "list",
                    Value::Object(_) => "dict",
                };
                return Err(ToolError::handler(format!(
                    "todos must be a list, got {type_name}"
                )));
            };
            store.write(todos, merge).map_err(ToolError::handler)?
        }
    };
    context.check()?;
    Ok(result_json(&items, store.revision))
}
