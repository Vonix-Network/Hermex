//! `delegate_task` — the agent-loop boundary, registered but not re-implemented.
//!
//! Ported shape from the pinned oracle's `tools/delegate_task_tool.py` and
//! `tools/delegate_tool_tasks.py` at commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`: the advertised batch schema
//! plus the legacy single-goal aliases the registry handler accepts.
//!
//! Boundary rule: in the oracle, `delegate_task` is an `AgentLoop` route —
//! `tools.calls.handle_function_call` refuses it because `run_agent` owns it,
//! and `agent.subagents.spawn.delegate_task` immediately returns
//! `delegate_task requires a parent agent context.` when invoked without
//! one. This runtime has no parent-agent/subagent dispatcher, so the
//! registered handler performs the same boundary check and fails closed with
//! that exact message. It does not spawn a process, call a provider, or
//! invent a second dispatch loop.

use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use crate::config;
use crate::delegate::{
    continue_subagent, list_subagents, report_result_entry, steer_subagent, stop_subagent,
    DelegateLimits, DelegateScheduler, Executors, ParentScope, SubagentExecutor, TaskSpec,
};
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const DESCRIPTION: &str = "Spawn isolated subagents. Each gets its own conversation, terminal session, and toolset, and only its final summary returns to you.\n\nSessions without a later-result consumer (including one-shot CLI and cron) join parallel children and return results in this tool call. Otherwise runs in the background: dispatch returns live transcript paths and results re-enter as a new message when subagents finish (one message per call). Background results are delivered only BETWEEN your turns: finish whatever does not depend on them, then give a one-line status and END YOUR TURN. Never wait or poll on transcripts, artifact files, or CI for a child.\n\nUSE FOR: reasoning-heavy subtasks, work that would flood your context, or independent parallel workstreams.\nDO NOT USE FOR (use these instead):\n- Mechanical multi-step work with no reasoning needed -> execute_code\n- A single tool call -> call the tool directly\n- Tasks needing user interaction -> subagents cannot ask questions\n- Durable work that must survive this session -> cronjob or terminal(background=True, notify=True, persist_on_release=True); /stop, /new, or process exit halts running subagents (whole tree); each returns an 'interrupted' completion with partial output.\n\nRULES:\n- Children know nothing of this conversation: pass everything needed via 'context', including any required output language, tone, or style (e.g. \"respond in Chinese\").\n- Child summaries are SELF-REPORTS, not verified facts: a child claiming \"uploaded successfully\" or \"file written\" may be wrong. For external side effects (uploads, remote writes, publishing), require a verifiable handle (URL, ID, absolute path) and verify it yourself before telling the user the operation succeeded.\n- Children cannot close tracked work: a child asked to close it returns findings instead; the parent applies the transition.\n- Children cannot call delegate_task, clarify, memory, or cronjob.\n- Children inherit the parent model unless pinned via delegation.provider / delegation.model in config.yaml.";

/// The oracle's immediate no-parent response, before any task validation.
const NO_PARENT: &str = "delegate_task requires a parent agent context.";

fn task_properties() -> Vec<ObjectProperty> {
    vec![
        ObjectProperty::described(
            "goal",
            PropertySchema::plain_string(),
            "What this subagent should accomplish. Be specific and self-contained.",
        ),
        ObjectProperty::described(
            "context",
            PropertySchema::plain_string(),
            "Background THIS child needs: file paths, error messages, constraints. Each child sees only its own context — repeat shared background in every task that needs it.",
        ),
        ObjectProperty::described(
            "output_schema",
            PropertySchema::object(),
            "JSON Schema this child's final answer must validate against (told to the child up front; parent validates with one bounded correction retry; result gains schema_valid, plus schema_errors on failure — the child's raw text is still returned as summary, never discarded). Keep it forgiving — require only fields you will read.",
        ),
        ObjectProperty::described(
            "images",
            PropertySchema::string_array(8, 4096),
            "Images this child must SEE: local file paths or http(s) URLs — e.g. a screenshot the user sent, a design mock, a chart. Vision-capable children receive the pixels on their first turn; non-vision children get path hints for vision_analyze. Text files do NOT belong here — put paths in 'context' instead.",
        ),
        ObjectProperty::described(
            "group",
            PropertySchema::plain_string(),
            "Result-delivery bucket. Tasks sharing a group return together in ONE message once all of them finish; a task with its own group returns alone when it finishes. Does not order execution; if B needs A's output, dispatch B after A returns.",
        ),
        ObjectProperty::described(
            "key",
            PropertySchema::plain_string(),
            "Optional unique id for this item (e.g. a file path); its result carries it. Duplicate keys are refused.",
        ),
    ]
}

fn delegate_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "tasks",
            PropertySchema::object_array(task_properties(), &["goal"]),
            "One entry per subagent; several run in parallel. The user sets the entry limit with delegation.max_concurrent_children. Required when spawning.",
        )
        .property_default(
            "action",
            PropertySchema::string_enum(&["spawn", "list", "steer", "stop", "continue"]),
            "Live control of running children: 'list' = ids/goals/status/transcripts; 'steer' = queue course-correction text into one child without stopping it; 'stop' = end one child early (partial result still returns); 'continue' = give a FINISHED child a follow-up: it resumes its own conversation and returns like a spawn. Control actions return immediately; tasks are ignored unless spawning.",
            json!("spawn"),
        )
        .property_documented(
            "subagent_id",
            PropertySchema::plain_string(),
            "Required for action='steer'/'stop'/'continue' (ids from the spawn response or action='list').",
        )
        .property_documented(
            "message",
            PropertySchema::plain_string(),
            "Required for action='steer': the course correction, delivered to the child as a user message after its current tool calls. Be directive and specific. For 'continue': the child's next instruction.",
        )
        // Legacy single-task shape kept by the oracle's registry handler for
        // old transcripts; unadvertised upstream but accepted here so those
        // calls reach the same boundary error instead of an unknown-argument
        // rejection.
        .property("goal", PropertySchema::plain_string())
        .property("context", PropertySchema::plain_string())
        .property("output_schema", PropertySchema::object())
        .property("images", PropertySchema::string_array(8, 4096))
        .property("max_iterations", PropertySchema::integer(i64::MIN, i64::MAX))
        .property("role", PropertySchema::plain_string())
        .property("background", PropertySchema::boolean())
        .property_documented(
            "fail_fast",
            PropertySchema::boolean(),
            "Set true only when every task is required: the first failure cancels the not-yet-started tasks that return in the same result message and asks the running ones to stop. Finished results are kept; tasks returning in other messages keep running.",
        )
}

/// Oracle `delegation.max_concurrent_children` default.
const MAX_CONCURRENT_CHILDREN: usize = 10;
const MAX_TASK_IMAGES: usize = 8;
const MIN_BATCH_GOAL_LEN: usize = 10;

#[derive(Debug, Clone, Copy)]
struct DelegationConfig {
    max_concurrent: usize,
    max_tasks_per_call: usize,
    max_cost_usd_per_call: Option<f64>,
}

impl Default for DelegationConfig {
    fn default() -> Self {
        Self {
            max_concurrent: MAX_CONCURRENT_CHILDREN,
            max_tasks_per_call: MAX_CONCURRENT_CHILDREN,
            max_cost_usd_per_call: None,
        }
    }
}

impl DelegationConfig {
    fn from_context(context: &ToolContext) -> Self {
        let value = context
            .profile_home()
            .and_then(|home| config::load(home.as_ref(), false).ok())
            .unwrap_or(serde_yaml::Value::Null);
        let section = config::get(&value, "delegation");
        let as_int = |key: &str, default: i64| -> i64 {
            section
                .and_then(|section| section.get(key))
                .and_then(|value| match value {
                    serde_yaml::Value::Number(number) => number.as_i64(),
                    serde_yaml::Value::String(text) => text.trim().parse::<i64>().ok(),
                    _ => None,
                })
                .unwrap_or(default)
        };
        let max_concurrent =
            as_int("max_concurrent_children", MAX_CONCURRENT_CHILDREN as i64).max(1) as usize;
        let max_tasks_raw = as_int("max_tasks_per_call", 0);
        let max_tasks_per_call = if max_tasks_raw > 0 {
            (max_tasks_raw as usize).max(max_concurrent)
        } else {
            max_concurrent
        };
        let cost_raw = section
            .and_then(|section| section.get("max_cost_usd_per_call"))
            .and_then(|value| match value {
                serde_yaml::Value::Number(number) => number.as_f64(),
                serde_yaml::Value::String(text) => text.trim().parse::<f64>().ok(),
                _ => None,
            })
            .unwrap_or(0.0);
        let max_cost_usd_per_call = (cost_raw.is_finite() && cost_raw > 0.0).then_some(cost_raw);
        Self {
            max_concurrent,
            max_tasks_per_call,
            max_cost_usd_per_call,
        }
    }
}
const NO_TASKS: &str = "No tasks provided. Pass tasks=[{goal: '...', context: '...'}, ...] — one entry per subagent (a single task is a one-entry array).";

static CHILD_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

fn python_type_name(value: &Value) -> &'static str {
    match value {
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
    }
}

fn generated_id(prefix: &str, index: usize) -> String {
    let counter = CHILD_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let mixed = nanos
        .wrapping_mul(0x9e37_79b9_7f4a_7c15)
        .wrapping_add(counter.wrapping_mul(0xbf58_476d_1ce4_e5b9))
        ^ (std::process::id() as u64).wrapping_mul(0x94d0_49bb_1331_11eb);
    format!("{prefix}-{index}-{:08x}", (mixed ^ (mixed >> 32)) as u32)
}

fn is_placeholder_goal(goal: &str) -> bool {
    let normalized = goal
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase();
    if normalized == "todo" {
        return true;
    }
    let Some(rest) = normalized.strip_prefix("task") else {
        return false;
    };
    let rest = rest.trim_start();
    !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit())
}

fn python_str_value(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn python_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn python_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::with_capacity(text.len() + 2);
    out.push(quote);
    for ch in text.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

fn is_template_marker_inner(inner: &str) -> bool {
    let mut chars = inner.chars().peekable();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphabetic() {
        return false;
    }
    while chars.peek().is_some_and(|ch| ch.is_ascii_alphanumeric()) {
        chars.next();
    }
    // One or more groups of single separator + alphanumerics.
    let mut groups = 0usize;
    while chars.peek().is_some() {
        let Some(separator) = chars.next() else {
            break;
        };
        if !matches!(separator, ' ' | '_' | '-') {
            return false;
        }
        let mut has_alphanumeric = false;
        while chars.peek().is_some_and(|ch| ch.is_ascii_alphanumeric()) {
            chars.next();
            has_alphanumeric = true;
        }
        if !has_alphanumeric {
            return false;
        }
        groups += 1;
    }
    groups >= 1
}

fn find_template_marker(goal: &str) -> Option<String> {
    let bytes = goal.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let (open, close) = match bytes[i] {
            b'<' => ('<', '>'),
            b'{' => ('{', '}'),
            _ => {
                i += 1;
                continue;
            }
        };
        if let Some(offset) = goal[i + 1..].find(close) {
            let end = i + 1 + offset;
            let inner = &goal[i + 1..end];
            if is_template_marker_inner(inner) {
                return Some(format!("{open}{inner}{close}"));
            }
        }
        i += 1;
    }
    None
}

fn validate_batch_goal(index: usize, goal: &str, total: usize) -> Result<(), String> {
    if is_placeholder_goal(goal) {
        return Err(format!(
            "Task {index} has a placeholder goal ({}). Replace it with a specific, self-contained description of what the subagent should accomplish.",
            python_repr(goal)
        ));
    }
    if let Some(marker) = find_template_marker(goal) {
        return Err(format!(
            "Task {index} goal contains an unexpanded template marker ({}). Substitute the real value before calling delegate_task — subagents cannot resolve placeholders.",
            python_repr(&marker)
        ));
    }
    if goal.chars().count() < MIN_BATCH_GOAL_LEN && total >= 2 {
        return Err(format!(
            "Task {index} goal is too short ({}). Write a specific, self-contained goal of at least {MIN_BATCH_GOAL_LEN} characters so the subagent knows exactly what to do.",
            python_repr(goal)
        ));
    }
    Ok(())
}

fn validate_output_schema(index: usize, raw: &Value) -> Result<(), String> {
    let prefix = format!("Task {index} output_schema invalid: ");
    match raw {
        Value::Null => Ok(()),
        Value::Object(_) => Ok(()),
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(Value::Object(_)) => Ok(()),
            Ok(_) => Err(format!(
                "{prefix}output_schema must be a JSON Schema object."
            )),
            Err(_) => Err(format!(
                "{prefix}output_schema must be a JSON Schema object, got a non-JSON string."
            )),
        },
        other => Err(format!(
            "{prefix}output_schema must be a JSON Schema object, got {}.",
            python_type_name(other)
        )),
    }
}

fn normalize_task_images(index: usize, raw: &Value) -> Result<Vec<String>, String> {
    let as_list: Vec<&Value> = match raw {
        Value::Null => return Ok(Vec::new()),
        Value::String(_) => vec![raw],
        Value::Array(items) => items.iter().collect(),
        _ => {
            return Err(format!(
                "Task {index} 'images' must be an array of local file paths or http(s) URLs."
            ))
        }
    };
    let mut cleaned = Vec::with_capacity(as_list.len());
    for item in as_list {
        let Some(text) = item.as_str() else {
            return Err(format!(
                "Task {index} 'images' entries must be non-empty strings (local file paths or http(s) URLs)."
            ));
        };
        let text = text.trim();
        if text.is_empty() {
            return Err(format!(
                "Task {index} 'images' entries must be non-empty strings (local file paths or http(s) URLs)."
            ));
        }
        cleaned.push(text.to_owned());
    }
    if cleaned.len() > MAX_TASK_IMAGES {
        return Err(format!(
            "Task {index} has {} images; the per-task limit is {MAX_TASK_IMAGES}. Trim to the images the child actually needs to see.",
            cleaned.len()
        ));
    }
    Ok(cleaned)
}

#[derive(Debug)]
struct ParsedTask {
    goal: String,
    context: String,
    images: Vec<String>,
    key: Option<String>,
    group: Option<String>,
}

fn parse_task_objects(
    arguments: &Map<String, Value>,
    limits: DelegationConfig,
) -> Result<Vec<ParsedTask>, String> {
    let top_goal = arguments.get("goal").and_then(Value::as_str);
    let top_context = arguments
        .get("context")
        .and_then(Value::as_str)
        .unwrap_or("");
    let top_output_schema = arguments.get("output_schema");
    let top_images = arguments.get("images");

    let tasks_value = arguments.get("tasks");
    let mut recovered: Vec<Value> = Vec::new();
    let mut recovered_from_string = false;
    match tasks_value {
        None | Some(Value::Null) => {}
        Some(Value::String(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err("Provide either 'goal' (single task) or 'tasks' (batch).".into());
            }
            let parsed: Result<Value, _> = serde_json::from_str(trimmed);
            let parsed = match parsed {
                Ok(value) => value,
                Err(_) => {
                    return Err(
                        "tasks must be a JSON array of task objects; received a string that could not be parsed as JSON (invalid JSON).".into(),
                    )
                }
            };
            match parsed {
                Value::Array(items) => {
                    recovered = items;
                    recovered_from_string = true;
                }
                other => {
                    return Err(format!(
                        "tasks must be a JSON array of task objects; parsed {} instead.",
                        python_type_name(&other)
                    ))
                }
            }
        }
        Some(Value::Array(_)) => {}
        Some(_) => {
            // Scalar/null-like values are not a batch: oracle ignores them and
            // falls back to the legacy goal (or NO_TASKS).
        }
    }
    let input_entries: Option<&[Value]> = if recovered_from_string {
        if recovered.is_empty() {
            None
        } else {
            Some(recovered.as_slice())
        }
    } else {
        tasks_value
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
            .map(Vec::as_slice)
    };
    if let Some(entries) = input_entries {
        let queues = limits.max_tasks_per_call > limits.max_concurrent;
        if queues && entries.len() > limits.max_tasks_per_call {
            return Err(format!(
                "Too many tasks: {} provided, but delegation.max_tasks_per_call is {}. Split the list across several delegate_task calls.",
                entries.len(),
                limits.max_tasks_per_call
            ));
        }
        if !queues && entries.len() > limits.max_concurrent {
            return Err(format!(
                "Too many tasks: {} provided, but max_concurrent_children is {}. Either reduce the task count, split into multiple delegate_task calls, or increase delegation.max_concurrent_children in config.yaml.",
                entries.len(),
                limits.max_concurrent
            ));
        }
        // Pass 1: every entry must be an object with a non-empty goal.
        let mut raw_tasks: Vec<(&Map<String, Value>, String)> = Vec::with_capacity(entries.len());
        for (index, entry) in entries.iter().enumerate() {
            let Some(object) = entry.as_object() else {
                return Err(format!(
                    "Task {index} must be an object, got {}.",
                    python_type_name(entry)
                ));
            };
            let goal = match object.get("goal") {
                Some(value) => python_str_value(value).trim().to_owned(),
                None => String::new(),
            };
            if goal.is_empty() {
                return Err(format!("Task {index} is missing a 'goal'."));
            }
            raw_tasks.push((object, goal));
        }
        let mut seen_keys: Vec<(String, usize)> = Vec::new();
        for (index, (object, _)) in raw_tasks.iter().enumerate() {
            let Some(key_value) = object.get("key").filter(|value| !value.is_null()) else {
                continue;
            };
            let Some(key) = key_value
                .as_str()
                .map(str::trim)
                .filter(|key| !key.is_empty())
            else {
                return Err(format!("Task {index} 'key' must be a non-empty string."));
            };
            if let Some((_, previous)) = seen_keys.iter().find(|(seen, _)| seen == key) {
                return Err(format!(
                    "Duplicate task key {} (tasks {previous} and {index}): give each task its own key.",
                    python_repr(key)
                ));
            }
            seen_keys.push((key.to_owned(), index));
        }
        // Pass 2: batch-only goal quality gate.
        for (index, (_, goal)) in raw_tasks.iter().enumerate() {
            validate_batch_goal(index, goal, entries.len())?;
        }
        // Pass 3: output schemas, then images, for every task before any spawn.
        for (index, (object, _)) in raw_tasks.iter().enumerate() {
            let schema_raw = object
                .get("output_schema")
                .filter(|value| !value.is_null())
                .or_else(|| {
                    if entries.len() == 1 {
                        top_output_schema.filter(|value| !value.is_null())
                    } else {
                        None
                    }
                });
            if let Some(raw) = schema_raw {
                validate_output_schema(index, raw)?;
            }
        }
        let mut tasks = Vec::with_capacity(raw_tasks.len());
        for (index, (object, goal)) in raw_tasks.into_iter().enumerate() {
            let context = match object.get("context") {
                Some(value) if python_truthy(value) => python_str_value(value),
                _ => String::new(),
            };
            let images_raw = object
                .get("images")
                .filter(|value| !value.is_null())
                .or_else(|| {
                    if entries.len() == 1 {
                        top_images.filter(|value| !value.is_null())
                    } else {
                        None
                    }
                });
            let images = match images_raw {
                Some(raw) => normalize_task_images(index, raw)?,
                None => Vec::new(),
            };
            let key = object
                .get("key")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|key| !key.is_empty())
                .map(str::to_owned);
            let group = object
                .get("group")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|group| !group.is_empty())
                .map(str::to_owned);
            tasks.push(ParsedTask {
                goal,
                context,
                images,
                key,
                group,
            });
        }
        return Ok(tasks);
    }

    let Some(goal) = top_goal.filter(|goal| !goal.trim().is_empty()) else {
        return Err(NO_TASKS.into());
    };
    if let Some(raw) = top_output_schema.filter(|value| !value.is_null()) {
        validate_output_schema(0, raw)?;
    }
    let images = match top_images.filter(|value| !value.is_null()) {
        Some(raw) => normalize_task_images(0, raw)?,
        None => Vec::new(),
    };
    Ok(vec![ParsedTask {
        goal: goal.to_owned(),
        context: top_context.to_owned(),
        images,
        key: None,
        group: None,
    }])
}

fn handle_delegate(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let Some(parent_session) = context.session_key() else {
        return Err(ToolError::handler(NO_PARENT));
    };
    if parent_session.contains(":subagent:") {
        return Err(ToolError::handler(
            "delegate_task is not available to subagents.",
        ));
    }
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("spawn")
        .to_ascii_lowercase();
    let subagent_id = arguments.get("subagent_id").and_then(Value::as_str);
    let message = arguments.get("message").and_then(Value::as_str);
    match action.as_str() {
        "list" => Ok(list_subagents(parent_session)),
        "steer" => steer_subagent(parent_session, subagent_id, message).map_err(ToolError::handler),
        "stop" => stop_subagent(parent_session, subagent_id).map_err(ToolError::handler),
        "continue" => {
            let started = Instant::now();
            match continue_subagent(parent_session, subagent_id, message) {
                Ok(report) => {
                    let elapsed = started.elapsed().as_secs_f64();
                    Ok(json!({
                        "results": [report_result_entry(0, &report, elapsed)],
                        "total_duration_seconds": elapsed,
                    }))
                }
                Err(error) => Err(ToolError::handler(error)),
            }
        }
        "spawn" => handle_spawn(context, parent_session, arguments),
        other => Err(ToolError::handler(format!(
            "Unknown action '{other}'. Use spawn (default), list, steer, stop, or continue."
        ))),
    }
}

fn handle_spawn(
    context: &ToolContext,
    parent_session: &str,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let Some(map) = arguments.as_object() else {
        return Err(ToolError::handler(NO_TASKS));
    };
    let config_limits = DelegationConfig::from_context(context);
    let parsed = parse_task_objects(map, config_limits).map_err(ToolError::handler)?;
    let fail_fast = arguments.get("fail_fast").is_some_and(python_truthy);
    let profile_home = context.profile_home();
    let parent_profile_home = profile_home
        .as_ref()
        .map(|home| home.home.clone())
        .unwrap_or_else(|| std::env::temp_dir().join("hermes-delegation"));
    let parent = ParentScope::new(parent_session, parent_profile_home)
        .map_err(|error| ToolError::handler(error.to_string()))?;
    let executor: Arc<dyn SubagentExecutor> = match profile_home {
        Some(home) => Arc::new(Executors::live(home.as_ref().clone())),
        None => Arc::new(Executors::unavailable()),
    };
    let limits = DelegateLimits {
        max_concurrency: config_limits
            .max_concurrent
            .min(crate::delegate::MAX_CONCURRENCY),
        max_tasks: config_limits
            .max_tasks_per_call
            .min(crate::delegate::MAX_TASKS),
        ..DelegateLimits::default()
    };
    let scheduler = DelegateScheduler::with_limits(parent, executor, limits)
        .map_err(|error| ToolError::handler(error.to_string()))?
        .with_control_registry()
        .with_cost_cap(config_limits.max_cost_usd_per_call);
    let specs = parsed
        .into_iter()
        .enumerate()
        .map(|(index, task)| {
            TaskSpec::new(generated_id("sa", index), task.goal)
                .with_context(task.context)
                .with_key(task.key)
                .with_group(task.group)
                .with_images(task.images)
        })
        .collect::<Vec<_>>();
    let started = Instant::now();
    let (reports, trigger) = scheduler
        .run_waved(specs, fail_fast)
        .map_err(|error| ToolError::handler(error.to_string()))?;
    let elapsed = started.elapsed().as_secs_f64();
    let results = reports
        .iter()
        .enumerate()
        .map(|(index, report)| report_result_entry(index, report, elapsed))
        .collect::<Vec<_>>();
    let mut payload = json!({
        "results": results,
        "total_duration_seconds": elapsed,
    });
    if let Some(trigger) = trigger {
        payload
            .as_object_mut()
            .expect("delegate payload is an object")
            .insert("fail_fast".into(), trigger);
    }
    Ok(payload)
}

pub(super) fn register_delegate_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "delegate_task",
        DESCRIPTION,
        delegate_schema(),
        &[Scope::Local],
        handle_delegate,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: Value, limits: DelegationConfig) -> Result<Vec<ParsedTask>, String> {
        let map = value.as_object().expect("object");
        parse_task_objects(map, limits)
    }

    #[test]
    fn duplicate_and_empty_task_keys_are_refused() {
        let limits = DelegationConfig::default();
        let err = parse(
            json!({"tasks": [
                {"goal": "Inspect subsystem alpha", "key": "a"},
                {"goal": "Inspect subsystem beta", "key": "a"}
            ]}),
            limits,
        )
        .unwrap_err();
        assert_eq!(
            err,
            "Duplicate task key 'a' (tasks 0 and 1): give each task its own key."
        );
        let err = parse(
            json!({"tasks": [{"goal": "Inspect subsystem alpha", "key": "  "}]}),
            limits,
        )
        .unwrap_err();
        assert_eq!(err, "Task 0 'key' must be a non-empty string.");
        let err = parse(
            json!({"tasks": [{"goal": "Inspect subsystem alpha", "key": 7}]}),
            limits,
        )
        .unwrap_err();
        assert_eq!(err, "Task 0 'key' must be a non-empty string.");
        let parsed = parse(
            json!({"tasks": [
                {"goal": "Inspect subsystem alpha", "key": "a", "group": "g1"},
                {"goal": "Inspect subsystem beta", "key": "b"}
            ]}),
            limits,
        )
        .expect("valid keys");
        assert_eq!(parsed[0].key.as_deref(), Some("a"));
        assert_eq!(parsed[0].group.as_deref(), Some("g1"));
        assert_eq!(parsed[1].key.as_deref(), Some("b"));
        assert!(parsed[1].group.is_none());
    }

    #[test]
    fn queued_fan_out_limit_and_default_limit_messages() {
        let default_limits = DelegationConfig::default();
        let tasks: Vec<Value> = (0..11)
            .map(|i| json!({"goal": format!("Investigate subsystem number {i}")}))
            .collect();
        let err = parse(json!({"tasks": tasks}), default_limits).unwrap_err();
        assert!(
            err.contains("Too many tasks: 11 provided, but max_concurrent_children is 10."),
            "{err}"
        );

        let queued = DelegationConfig {
            max_concurrent: 2,
            max_tasks_per_call: 3,
            max_cost_usd_per_call: Some(1.5),
        };
        let tasks: Vec<Value> = (0..3)
            .map(|i| json!({"goal": format!("Investigate subsystem number {i}")}))
            .collect();
        assert_eq!(
            parse(json!({"tasks": tasks.clone()}), queued)
                .unwrap()
                .len(),
            3
        );
        let mut four = tasks;
        four.push(json!({"goal": "Investigate subsystem number 3"}));
        let err = parse(json!({"tasks": four}), queued).unwrap_err();
        assert_eq!(
            err,
            "Too many tasks: 4 provided, but delegation.max_tasks_per_call is 3. Split the list across several delegate_task calls."
        );
    }

    #[test]
    fn schema_advertises_keys_and_fail_fast() {
        let schema = delegate_schema().parameters_json();
        let task_props = &schema["properties"]["tasks"]["items"]["properties"];
        assert!(task_props.get("key").is_some(), "{schema}");
        assert!(schema["properties"].get("fail_fast").is_some());
    }
}
