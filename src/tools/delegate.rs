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
use serde_json::Value;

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
    ]
}

fn delegate_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "tasks",
            PropertySchema::object_array(task_properties(), &["goal"]),
            "One entry per subagent; several run in parallel. The user sets the entry limit with delegation.max_concurrent_children. Required when spawning.",
        )
        .property_documented(
            "action",
            PropertySchema::string_enum(&["spawn", "list", "steer", "stop", "continue"]),
            "Live control of running children: 'list' = ids/goals/status/transcripts; 'steer' = queue course-correction text into one child without stopping it; 'stop' = end one child early (partial result still returns); 'continue' = give a FINISHED child a follow-up: it resumes its own conversation and returns like a spawn. Control actions return immediately; tasks are ignored unless spawning.",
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
}

fn handle_delegate(_context: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    Err(ToolError::handler(NO_PARENT))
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
