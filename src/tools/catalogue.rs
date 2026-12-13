//! Read-only inventory of the pinned oracle's registered built-in tools.
//!
//! Extracted from the v1.0.2 oracle by importing `tools.registry`, running
//! `discover_builtin_tools()`, and reading `registry.get_all_entries()`. The
//! upstream plugin/MCP layers were not loaded, so this is the built-in
//! catalogue only. Each row records the registered name, toolset, required
//! arguments, and the oracle's dispatch route: `Registry` tools go through
//! `registry.dispatch`; `AgentLoop` tools are refused by
//! `tools.calls.handle_function_call` because `run_agent` owns them.
//!
//! `todo_list`, the file tools (`read_file`, `write_file`, `patch`,
//! `search_files`), `web_search`, `web_extract`, and `jina_extract`, plus
//! the local-scope `process_manage` lane and the background-only `terminal`
//! spawner, the profile-backed lane (`memory`, `skills_list`, `skill_view`,
//! `skill_manage`, `session_search`, and the bounded `cronjob_manage` store —
//! these require a profile-bound runtime via [`ToolRuntime::production_for_home`]
//! and fail closed on an unbound one), plus the desktop-bridge state tools
//! (`set_theme`, `show_tip`, `desktop_preview`) and the kanban board tools (all
//! fifteen `kanban_*` tools over the profile's `<home>/kanban.db`) are
//! `CatalogueClass::UserPathIntegrated`. The other eight desktop-bridge tools
//! and the eight external-host integration tools (`browser_cdp`,
//! `browser_dialog`, `browser_exec`, `browser_vault`, `discord`,
//! `discord_admin`, `manage_catalog`, `manage_connections`) are
//! `CatalogueClass::ContractCompleteHostUnavailable`: their handlers validate
//! the oracle schema and semantics, then fail closed without their host. The
//! remaining 36 entries record the upstream identity and schema surface but
//! register no handler. `execute_code` is `CatalogueClass::Dispatchable`: it
//! has a bounded handler but is absent from the default registry and reachable
//! only after an authenticated gateway session negotiates the explicit
//! `code_execution` capability. `clarify` additionally has a tool-layer
//! contract in [`crate::clarify`] and an opt-in interactive turn seam; it is
//! registered only for the explicit `clarify` capability.

use super::{CatalogueClass, OracleRoute, OracleTool};
use std::collections::BTreeMap;

/// Built-in tools registered when the pinned oracle imports its tool modules.
pub const ORACLE_TOOL_COUNT: usize = 85;

/// Pinned oracle tag.
pub const ORACLE_TAG: &str = "v1.0.2";

/// Pinned oracle commit.
pub const ORACLE_COMMIT: &str = "750c82d8c6ea29fe0d431cd71d4baef86692eb64";

/// The oracle's built-in catalogue, sorted by tool name.
pub const ORACLE_TOOLS: &[OracleTool] = &[
    OracleTool {
        name: "a2a_call",
        toolset: "a2a",
        required: &["agent", "message"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "a2a_discover",
        toolset: "a2a",
        required: &["url"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "a2a_history",
        toolset: "a2a",
        required: &["context_id"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "a2a_list",
        toolset: "a2a",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "a2a_orchestrate",
        toolset: "a2a",
        required: &["capability", "message"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "annotate_preview",
        toolset: "desktop_ui",
        required: &[],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "browser_cdp",
        toolset: "browser-cdp",
        required: &["method"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "browser_dialog",
        toolset: "browser-cdp",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "browser_exec",
        toolset: "browser-use",
        required: &["code"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "browser_vault",
        toolset: "browser",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "clarify",
        toolset: "clarify",
        required: &["questions"],
        class: CatalogueClass::CatalogOnly,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "close_terminal",
        toolset: "desktop_ui",
        required: &["process_id"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "computer_use",
        toolset: "computer_use",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "cronjob_manage",
        toolset: "cronjob",
        required: &["action"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "delegate_task",
        toolset: "delegation",
        required: &[],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::AgentLoop,
    },
    OracleTool {
        name: "desktop_preview",
        toolset: "desktop_ui",
        required: &["action"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "desktop_project",
        toolset: "project",
        required: &["action"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "discord",
        toolset: "discord",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "discord_admin",
        toolset: "discord_admin",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "drive_preview",
        toolset: "desktop_ui",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "execute_code",
        toolset: "code_execution",
        required: &["code"],
        class: CatalogueClass::Dispatchable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "focus_pane",
        toolset: "desktop_ui",
        required: &["pane"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "gui_tour",
        toolset: "desktop_ui",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "image_generate",
        toolset: "image_gen",
        required: &["prompt"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "jina_extract",
        toolset: "web",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_attach",
        toolset: "kanban",
        required: &["filename", "content_base64"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_attach_url",
        toolset: "kanban",
        required: &["url"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_attachments",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_block",
        toolset: "kanban",
        required: &["reason"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_comment",
        toolset: "kanban",
        required: &["task_id", "body"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_complete",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_create",
        toolset: "kanban",
        required: &["title", "assignee"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_heartbeat",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_link",
        toolset: "kanban",
        required: &["parent_id", "child_id"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_list",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_request_changes",
        toolset: "kanban",
        required: &["reason"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_request_review",
        toolset: "kanban",
        required: &["summary"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_schedule",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_show",
        toolset: "kanban",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "kanban_unblock",
        toolset: "kanban",
        required: &["task_id"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "manage_catalog",
        toolset: "catalog",
        required: &["action"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "manage_connections",
        toolset: "connections",
        required: &[],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "memory",
        toolset: "memory",
        required: &["target", "operations"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::AgentLoop,
    },
    OracleTool {
        name: "mobile_alarm_cancel",
        toolset: "mobile_device",
        required: &["id", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_alarm_create",
        toolset: "mobile_device",
        required: &["idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_alarms_list",
        toolset: "mobile_device",
        required: &[],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_calendar_create",
        toolset: "mobile_device",
        required: &["title", "start", "end", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_calendar_events",
        toolset: "mobile_device",
        required: &["start", "end"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_contacts_search",
        toolset: "mobile_device",
        required: &["query"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_devices",
        toolset: "mobile_device",
        required: &[],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_health_log",
        toolset: "mobile_device",
        required: &["entries", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_health_summary",
        toolset: "mobile_device",
        required: &["start", "end"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_location",
        toolset: "mobile_device",
        required: &[],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_reminder_complete",
        toolset: "mobile_device",
        required: &["id", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_reminder_create",
        toolset: "mobile_device",
        required: &["title", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_reminder_update",
        toolset: "mobile_device",
        required: &["id", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_reminders_list",
        toolset: "mobile_device",
        required: &[],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_request_result",
        toolset: "mobile_device",
        required: &["request_id"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "mobile_timer_start",
        toolset: "mobile_device",
        required: &["duration_seconds", "idempotency_key"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "patch",
        toolset: "file",
        required: &["path", "old_string", "new_string"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "process_manage",
        toolset: "terminal",
        required: &["action"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "react_to_message",
        toolset: "desktop_ui",
        required: &["emoji"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "read_file",
        toolset: "file",
        required: &["path"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "read_terminal",
        toolset: "desktop_ui",
        required: &[],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "read_window_below",
        toolset: "desktop_ui",
        required: &[],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "search_files",
        toolset: "file",
        required: &["pattern"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "session_search",
        toolset: "session_search",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::AgentLoop,
    },
    OracleTool {
        name: "set_theme",
        toolset: "desktop_ui",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "setup_beat",
        toolset: "onboarding",
        required: &["beat"],
        class: CatalogueClass::ContractCompleteHostUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "show_tip",
        toolset: "desktop_ui",
        required: &["text", "selector"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "skill_manage",
        toolset: "skills",
        required: &["operations"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "skill_view",
        toolset: "skills",
        required: &["name"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "skills_list",
        toolset: "skills",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "terminal",
        toolset: "terminal",
        required: &["command"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "text_to_speech",
        toolset: "tts",
        required: &["text"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "todo_list",
        toolset: "todo",
        required: &[],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::AgentLoop,
    },
    OracleTool {
        name: "video_analyze",
        toolset: "video",
        required: &["video_url", "question"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "video_generate",
        toolset: "video_gen",
        required: &["prompt"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "vision_analyze",
        toolset: "vision",
        required: &["image_url", "question"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "web_extract",
        toolset: "web",
        required: &["urls"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "web_search",
        toolset: "web",
        required: &["query"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "write_file",
        toolset: "file",
        required: &["path", "content"],
        class: CatalogueClass::UserPathIntegrated,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "x_search",
        toolset: "x_search",
        required: &["query"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "xai_video_edit",
        toolset: "video_gen",
        required: &["prompt", "video_url"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
    OracleTool {
        name: "xai_video_extend",
        toolset: "video_gen",
        required: &["prompt", "video_url"],
        class: CatalogueClass::ContractCompleteExternalUnavailable,
        oracle_route: OracleRoute::Registry,
    },
];

/// The pinned oracle's built-in catalogue, sorted by tool name.
pub fn oracle_tools() -> &'static [OracleTool] {
    ORACLE_TOOLS
}

/// Look up one catalogued oracle tool by exact name.
pub fn oracle_tool(name: &str) -> Option<&'static OracleTool> {
    ORACLE_TOOLS
        .binary_search_by(|entry| entry.name.cmp(name))
        .ok()
        .map(|index| &ORACLE_TOOLS[index])
}

/// Counts by port classification. This candidate has 16
/// user-path-integrated tools, one capability-gated dispatchable tool
/// (`execute_code`), and 68 catalog-only entries.
pub fn catalogue_class_counts() -> BTreeMap<&'static str, usize> {
    let mut counts = BTreeMap::new();
    for tool in ORACLE_TOOLS {
        *counts.entry(tool.class.as_str()).or_insert(0) += 1;
    }
    counts
}
