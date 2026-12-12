//! `process_manage` — the pinned oracle's terminal-background process control.
//!
//! Ported from `tools/process_manage_tool.py` and
//! `terminal_backends/process_registry.py` at oracle commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
//!
//! Scope: this candidate has no `terminal(background=true)` spawner, no
//! process handles, no stdin pipes, no retained-receipt reader, and no
//! ownership context (`task_id` / gateway `session_key`). It therefore
//! implements exactly the one action that is meaningful without those
//! subsystems: `list`, which reports the (empty) managed-process set. The
//! schema and description are the oracle's, and every session-scoped action
//! (`poll`, `log`, `wait`, `kill`, `write`, `submit`, `close`, `handoff`) is
//! refused with the runtime's `not_implemented` envelope before any process
//! lookup, signal, stdin write, or filesystem access. Nothing here spawns,
//! signals, or otherwise controls a host process, and nothing reads the host
//! PID table.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use serde_json::{json, Value};

/// Exact model-facing description from the pinned oracle.
const PROCESS_DESCRIPTION: &str = concat!(
    "Poll, wait on, send input to, or kill terminal(background=true) processes. ",
    "Completed results remain retrievable by session_id when resuming their owning conversation ",
    "(up to 7 days, newest 64 results per profile; rolling output tail). ",
    "poll: status + new output. log: full output, paged. wait: block ",
    "until exit or timeout (partial output on timeout). write vs ",
    "submit: submit appends Enter — use it to answer prompts; write ",
    "sends raw bytes, no newline. close: EOF stdin. kill: terminate. ",
    "handoff (subagents only): transfer a running process you started to your parent agent, which then ",
    "receives its completion; `data` = one sentence on its purpose. Subagent-owned processes are otherwise ",
    "killed when the subagent finishes and their notifications never reach the parent."
);

/// Oracle action enum, in oracle order.
const PROCESS_ACTIONS: &[&str] = &[
    "list", "poll", "log", "wait", "kill", "write", "submit", "close", "handoff",
];

/// Only `list` is safe and meaningful without a process registry.
const IMPLEMENTED_ACTIONS: &[&str] = &["list"];

/// Longest accepted session identifier. The oracle's ids are
/// `proc_<hex>` and its prefix queries are drawn from the same alphabet.
const MAX_SESSION_ID_BYTES: usize = 256;

/// Register the local-scope `process_manage` lane.
pub(super) fn register_process_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "process_manage",
        PROCESS_DESCRIPTION,
        process_schema(),
        &[Scope::Local],
        process_handler,
    )
}

fn process_schema() -> ToolSchema {
    ToolSchema::new()
        .property("action", PropertySchema::plain_string_enum(PROCESS_ACTIONS))
        .property_documented(
            "session_id",
            PropertySchema::plain_string(),
            "From terminal background output; any unique prefix works ('4dae' for proc_4dae56ca81f6). Required except for 'list'.",
        )
        .property_documented(
            "data",
            PropertySchema::plain_string(),
            "Stdin text for write/submit; purpose sentence for handoff.",
        )
        .property_documented(
            "timeout",
            PropertySchema::integer_at_least(1),
            "Max seconds for 'wait'.",
        )
        .property_documented(
            "offset",
            PropertySchema::integer_unbounded(),
            "Log line offset (default: last 200).",
        )
        .property_documented(
            "acknowledge",
            PropertySchema::boolean(),
            "'poll' on an exited process: you handled its result, so skip its notify_on_complete turn.",
        )
        .property_documented(
            "limit",
            PropertySchema::integer_at_least(1),
            "Max log lines.",
        )
        .require("action")
}

fn process_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    // Schema validation guarantees the enum, but the handler stays fail-closed
    // if it is ever called through a different registration seam.
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if action == "list" {
        // No process registry, spawner, or retained-receipt reader exists in
        // this lane, so the managed set is exactly empty. Extra oracle
        // properties (session_id, timeout, offset, limit, acknowledge) are
        // accepted and ignored, as they are by the oracle's list path.
        context.check()?;
        return Ok(json!({ "processes": [] }));
    }
    // The identifier is never used by a supported action, but validating it
    // here keeps a malformed process handle out of the handler's refusal path
    // instead of echoing it or trusting it for a future action.
    if let Some(session_id) = arguments.get("session_id").and_then(Value::as_str) {
        validate_session_id(session_id)?;
    }
    Err(ToolError::new(
        ToolErrorCode::NotImplemented,
        format!(
            "process_manage action '{action}' is not implemented in this runtime lane; supported: {}",
            IMPLEMENTED_ACTIONS.join(", ")
        ),
    ))
}

fn validate_session_id(session_id: &str) -> Result<(), ToolError> {
    let valid = !session_id.is_empty()
        && session_id.len() <= MAX_SESSION_ID_BYTES
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if !valid {
        return Err(ToolError::invalid_argument(
            "session_id must be 1-256 ASCII alphanumeric, '_' or '-' characters",
        ));
    }
    Ok(())
}
