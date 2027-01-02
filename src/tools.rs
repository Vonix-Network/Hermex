//! Deterministic tool catalogue and bounded dispatch seam.
//!
//! This module is the first executable tools/runtime lane of the Rust port. It
//! records the pinned oracle's built-in catalogue read-only (see
//! [`catalogue`]), implements an explicit schema registry with fail-closed
//! validation, and exposes a production-callable dispatcher with bounded
//! arguments, results, timeouts, cancellation, and redaction.
//!
//! Boundary: `todo_list` (in-memory store in [`todo`]), the file tools
//! (`read_file`, `write_file`, `patch`, `search_files` in [`filesystem`],
//! confined to one canonical workspace root captured at registry
//! construction — `HERMES_WORKSPACE`, else the process working directory;
//! see [`production_registry_with_workspace`]), the web tools
//! (`web_search`, `web_extract`, `jina_extract` in [`web`], running only
//! against explicitly configured provider seams — `SEARXNG_URL`,
//! `JINA_READER_URL` — or direct fetches under SSRF policy), the local-scope
//! `process_manage` lane, background-only `terminal`, the bounded profile-local
//! `cronjob_manage` store, the profile lane (`memory`, `skills_list`,
//! `skill_view`, `skill_manage`, `session_search`), desktop-bridge state tools,
//! the fifteen kanban board tools, and the external-host integration tools
//! (`browser_cdp`, `browser_dialog`, `browser_exec`, `browser_vault`,
//! `discord`, `discord_admin`, `manage_catalog`, `manage_connections`) are
//! registered with explicit classifications. Desktop and external-host tools
//! validate their contracts then fail closed when their host is unavailable;
//! no credential, browser, connector portal, catalog card, Discord, network,
//! MCP, or other external execution is claimed. `execute_code` remains opt-in
//! behind the explicit authenticated `code_execution` capability, and
//! `clarify` remains opt-in behind its interactive capability.
//!
//! Timeouts and cancellation are cooperative: dispatch stops waiting and cancels
//! the shared token at the deadline, but a handler that never checks its
//! [`ToolContext`] can outlive the call in a detached worker. `execute_code`
//! opts into `cleanup_join`, so its deadline-unwindable worker is joined before
//! the timeout/cancellation outcome is returned. The caller's
//! result remains bounded either way.

mod a2a;
mod browser;
mod catalogue;
mod code_execution;
mod connectors;
mod cron;
mod date;
mod deferral;
mod delegate;
mod desktop_bridge;
mod discord;
mod filesystem;
mod kanban;
mod media;
mod memory;
mod mobile;
mod onboarding;
mod process;
mod profile;
mod project;
mod react;
mod session_search;
mod skills;
mod todo;
mod web;

pub(crate) use filesystem::unified_diff;
pub(crate) use memory::apply_memory_pending;
pub(crate) use skills::{apply_skill_pending, installed_skill_dir};

pub use catalogue::{
    catalogue_class_counts, oracle_tool, oracle_tools, ORACLE_COMMIT, ORACLE_TAG, ORACLE_TOOLS,
    ORACLE_TOOL_COUNT,
};
pub use code_execution::{
    register_code_execution_tool, CodeExecutionConfig, CODE_EXECUTION_TOOLSET,
    EXECUTE_CODE_LOCAL_TOOLS, EXECUTE_CODE_TIMEOUT, MAX_EXECUTE_CODE_SCRIPT_BYTES,
    MAX_EXECUTE_CODE_STDERR_BYTES, MAX_EXECUTE_CODE_STDOUT_BYTES, MAX_EXECUTE_CODE_TOOL_CALLS,
};
pub use deferral::{
    agent_tool_surface, assemble_tool_defs, bridge_tool_schemas, build_catalog,
    build_catalog_listing_with_form, classify_tools, dispatch_tool_describe, dispatch_tool_search,
    estimate_tokens_from_schemas, is_bridge_tool, is_deferrable_tool_name, listing_token_budget,
    normalize_tool_call_entries, out_of_scope_reason, resolve_toolset, resolve_underlying_call,
    scope_block_reason, scoped_deferrable_names, search_catalog, select_tool_names,
    session_platform_tool_drops, should_activate, tool_def_name, validate_toolset, AssemblyResult,
    CatalogEntry, ToolSearchConfig, TriState, BRIDGE_TOOL_NAMES, CHARS_PER_TOKEN,
    CLIENT_SURFACE_TOOLSETS, CONNECTOR_BATCH_SENTINEL, DEFAULT_DEFERRED_TOOLS, HERMES_CORE_TOOLS,
    MAX_DESCRIBE_NAMES_PER_CALL, MAX_QUERIES_PER_CALL, TOOL_CALL_NAME, TOOL_DESCRIBE_NAME,
    TOOL_SEARCH_NAME,
};
pub use desktop_bridge::DesktopBridgeConfig;
pub use filesystem::{
    DEFAULT_READ_LIMIT, MAX_READ_CHARS, MAX_READ_FILE_BYTES, MAX_SEARCH_LIMIT, MAX_WRITE_BYTES,
};

pub use web::{
    WebProviderConfig, DEFAULT_EXTRACT_CHAR_LIMIT, MAX_EXTRACT_CHAR_LIMIT, MAX_SEARCH_QUERY_CHARS,
    MAX_SEARCH_RESULTS, MAX_WEB_BODY_BYTES, MIN_EXTRACT_CHAR_LIMIT,
};

use crate::controls::ControlOutcome;
use crate::turns::{
    ClarifyAsk, InteractiveToolHost, DEFAULT_INTERACTIVE_TIMEOUT, MAX_INTERACTIVE_TIMEOUT,
};
use serde_json::{json, Map, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::{Display, Formatter};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Default cap on the raw JSON argument bytes accepted by one call.
pub const DEFAULT_MAX_ARGUMENT_BYTES: usize = 16 * 1024;
/// Default cap on the result bytes returned by one call.
pub const DEFAULT_MAX_RESULT_BYTES: usize = 64 * 1024;
/// Default per-call deadline. Upstream tools are bounded by their own budgets (terminal 600s,
/// web/HTTP clients, code execution), not by a 2s runtime cap; a tight default turned ordinary
/// filesystem and SQLite-backed tools into spurious `timeout` results under any machine load.
pub const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(30);
/// Hard upper bound a per-call deadline may request without a per-tool ceiling.
pub const MAX_TOOL_TIMEOUT: Duration = Duration::from_secs(300);
/// Extra wall time the asynchronous interactive executor allows its worker to report a
/// deadline-driven result before the runtime itself gives up.
const INTERACTIVE_SETTLE_GRACE: Duration = Duration::from_millis(250);
/// Absolute ceiling accepted by [`DispatchLimits::new`].
const ABSOLUTE_MAX_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_ERROR_BYTES: usize = 2048;
const TRUNCATION_MARKER: &str = "\n... [TRUNCATED tool result]";
const REDACTED_VALUE: &str = "[REDACTED]";
const MIN_SECRET_CHARS: usize = 8;
const POLL_INTERVAL: Duration = Duration::from_millis(2);
const MAX_TOOL_NAME_BYTES: usize = 64;
/// Worker cap for one parallel tool batch (`agent/tool_executor.py::_MAX_TOOL_WORKERS`).
pub const MAX_PARALLEL_TOOL_WORKERS: usize = 8;

/// Tools that are never executed concurrently; any occurrence is a batch barrier.
const NEVER_PARALLEL_TOOLS: &[&str] = &[
    "clarify",
    "manage_catalog",
    "manage_connections",
    "setup_beat",
];

/// Read-only tools with no shared mutable session state.
const PARALLEL_SAFE_TOOLS: &[&str] = &[
    "image_generate",
    "jina_extract",
    "read_file",
    "search_files",
    "session_search",
    "skill_view",
    "skills_list",
    "video_analyze",
    "vision_analyze",
    "web_extract",
    "web_search",
];

/// Filesystem readers whose path reservations may share a subtree.
const PATH_SCOPED_READERS: &[&str] = &["read_file", "search_files"];
/// Filesystem writers whose reservation conflicts with any overlapping call.
const PATH_SCOPED_WRITERS: &[&str] = &["patch", "write_file"];

/// The deterministic probe tools registered by [`production_registry`].
pub const PRODUCTION_PROBE_TOOLS: &[&str] = &[
    "port_probe_big",
    "port_probe_echo",
    "port_probe_fail",
    "port_probe_panic",
    "port_probe_secret",
    "port_probe_slow",
];

/// The interactive clarify gateway session capability. It is separate from
/// [`CODE_EXECUTION_TOOLSET`] and never implies it.
pub const CLARIFY_TOOLSET: &str = "clarify";

/// Optional secure-input plugin toolset (`request_secret`, `list_secrets`). Registered under a
/// gateway turn when the plugin is installed in the profile, or explicitly negotiated.
pub const SECURE_INPUT_TOOLSET: &str = "secure_input";

/// Oracle-named tools that have a real handler only behind the explicit
/// [`CODE_EXECUTION_TOOLSET`] capability. They are absent from
/// [`production_registry`] and from the `clarify` surface.
pub const CAPABILITY_GATED_ORACLE_TOOLS: &[&str] = &["execute_code"];

/// Oracle-named tools with a real handler in [`production_registry`].
pub const PRODUCTION_IMPLEMENTED_ORACLE_TOOLS: &[&str] = &[
    "a2a_call",
    "a2a_discover",
    "a2a_history",
    "a2a_list",
    "a2a_orchestrate",
    "cronjob_manage",
    "delegate_task",
    "desktop_preview",
    "desktop_project",
    "jina_extract",
    "kanban_attach",
    "kanban_attach_url",
    "kanban_attachments",
    "kanban_block",
    "kanban_comment",
    "kanban_complete",
    "kanban_create",
    "kanban_heartbeat",
    "kanban_link",
    "kanban_list",
    "kanban_request_changes",
    "kanban_request_review",
    "kanban_schedule",
    "kanban_show",
    "kanban_unblock",
    "memory",
    "patch",
    "process_manage",
    "react_to_message",
    "read_file",
    "setup_beat",
    "search_files",
    "session_search",
    "set_theme",
    "show_tip",
    "skill_manage",
    "skill_view",
    "skills_list",
    "terminal",
    "todo_list",
    "web_extract",
    "web_search",
    "write_file",
];

/// Desktop-bridge tools registered with a real handler whose oracle
/// semantics need a live desktop host. They validate arguments, probe for a
/// desktop-host bridge socket, and fail closed with `unsupported_host` when
/// none is reachable; they never synthesize desktop input or UI success.
pub const DESKTOP_HOST_CONTRACT_TOOLS: &[&str] = &[
    "annotate_preview",
    "close_terminal",
    "computer_use",
    "drive_preview",
    "focus_pane",
    "gui_tour",
    "read_terminal",
    "read_window_below",
];

/// External-service contract tools registered with a real handler whose
/// oracle semantics need a live host outside this runtime: a browser/CDP
/// transport, the desktop catalog card, the connector gateway, or the
/// Discord REST API with a bot token. They validate the oracle's schema and
/// semantic arguments, then fail closed with an explicit `unsupported_host`,
/// `handler_error`, or oracle-shaped unavailable result. They never read
/// credentials, open a network connection, or mutate external state.
pub const EXTERNAL_HOST_CONTRACT_TOOLS: &[&str] = &[
    "browser_cdp",
    "browser_dialog",
    "browser_exec",
    "browser_vault",
    "discord",
    "discord_admin",
    "manage_catalog",
    "manage_connections",
];

pub const EXTERNAL_CONTRACT_TOOLS: &[&str] = &[
    "image_generate",
    "video_generate",
    "vision_analyze",
    "video_analyze",
    "text_to_speech",
    "x_search",
    "xai_video_edit",
    "xai_video_extend",
    "mobile_alarm_cancel",
    "mobile_alarm_create",
    "mobile_alarms_list",
    "mobile_calendar_create",
    "mobile_calendar_events",
    "mobile_contacts_search",
    "mobile_devices",
    "mobile_health_log",
    "mobile_health_summary",
    "mobile_location",
    "mobile_reminder_complete",
    "mobile_reminder_create",
    "mobile_reminder_update",
    "mobile_reminders_list",
    "mobile_request_result",
    "mobile_timer_start",
];

// ── Oracle catalogue ────────────────────────────────────────────────────────

/// Port-state classification for one catalogue entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogueClass {
    /// Recorded in the port catalogue, with no dispatchable handler.
    CatalogOnly,
    /// Registered with a handler and reachable through [`ToolRuntime::dispatch`].
    Dispatchable,
    /// Dispatchable and reached from a user-facing agent/CLI execution path.
    UserPathIntegrated,
    /// Handler registered and reachable, but its oracle semantics need a
    /// live external host: a desktop renderer/OS desktop, browser/CDP
    /// transport, credential vault, connector portal, catalog card, or
    /// Discord REST client. Calls validate, then fail closed with an
    /// explicit unavailable/refusal result without that host.
    ContractCompleteHostUnavailable,
    /// Handler registered for mobile/device or media semantics but no
    /// external device/media bridge is available in this runtime.
    ContractCompleteExternalUnavailable,
    /// Known to exist upstream but absent from this port's catalogue.
    Unimplemented,
}

impl CatalogueClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CatalogOnly => "catalog_only",
            Self::Dispatchable => "dispatchable",
            Self::UserPathIntegrated => "user_path_integrated",
            Self::ContractCompleteHostUnavailable => "contract_complete_host_unavailable",
            Self::ContractCompleteExternalUnavailable => "contract_complete_external_unavailable",
            Self::Unimplemented => "unimplemented",
        }
    }
}

/// How the pinned oracle reaches one registered tool.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OracleRoute {
    /// Executed by `tools.registry.ToolRegistry.dispatch`.
    Registry,
    /// Refused at the dispatch boundary and handled by the agent loop.
    AgentLoop,
}

impl OracleRoute {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Registry => "registry",
            Self::AgentLoop => "agent_loop",
        }
    }
}

/// One row of the pinned oracle's built-in tool catalogue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OracleTool {
    pub name: &'static str,
    pub toolset: &'static str,
    pub required: &'static [&'static str],
    pub class: CatalogueClass,
    pub oracle_route: OracleRoute,
}

// ── Schema model ────────────────────────────────────────────────────────────

/// One documented property of an object item inside an array property.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectProperty {
    name: String,
    schema: PropertySchema,
    description: Option<String>,
}

impl ObjectProperty {
    pub fn new(name: &str, schema: PropertySchema) -> Self {
        Self {
            name: name.to_owned(),
            schema,
            description: None,
        }
    }

    pub fn described(name: &str, schema: PropertySchema, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            schema,
            description: Some(description.to_owned()),
        }
    }

    fn to_json(&self) -> Value {
        let mut value = self.schema.to_json();
        if let (Some(object), Some(description)) = (value.as_object_mut(), &self.description) {
            object.insert("description".to_owned(), json!(description));
        }
        value
    }
}

/// Explicit property schema. Every registered property is validated before a
/// handler runs; undeclared argument names are always refused.
#[derive(Clone, Debug, PartialEq)]
pub enum PropertySchema {
    String {
        min_len: usize,
        max_len: usize,
        allowed: Option<Vec<String>>,
    },
    /// A string with no advertised length bounds; the dispatch argument cap
    /// still bounds the whole call.
    PlainString {
        allowed: Option<Vec<String>>,
    },
    Integer {
        minimum: i64,
        maximum: i64,
    },
    /// An integer with a lower bound and no advertised upper bound, matching
    /// oracle schemas such as `process_manage.timeout`.
    IntegerAtLeast {
        minimum: i64,
    },
    /// An integer with no advertised bounds, matching oracle schemas such as
    /// `process_manage.offset`.
    IntegerUnbounded,
    Boolean {
        allowed: Option<Vec<bool>>,
    },
    StringArray {
        min_items: usize,
        max_items: usize,
        max_item_len: usize,
        allowed: Option<Vec<String>>,
    },
    /// An array whose item shape is advertised for the model but normalized by
    /// the handler, matching upstream handlers that tolerate malformed items
    /// and turn them into deterministic placeholders instead of failing the
    /// whole call. Only the array type itself is enforced here.
    ObjectArray {
        properties: Vec<ObjectProperty>,
        required: Vec<String>,
        min_items: usize,
        max_items: usize,
    },
    /// Either a boolean or an array of bounded strings, matching the oracle's
    /// `terminal.notify` `anyOf` schema.
    BooleanOrStringArray {
        max_items: usize,
        max_item_len: usize,
    },
    /// A bounded number (int or float), advertised with a range and
    /// enforced by the JSON numeric value.
    Number {
        minimum: f64,
        maximum: f64,
    },
    NumberAbove {
        minimum: f64,
    },
    /// An array of integers of an exact advertised length (e.g. a 2-item
    /// pixel coordinate). Callers use `integer_array_bounded(min, max)`;
    /// equal bounds mean an exact length. Item values are normalized by
    /// the handler.
    IntegerArray {
        min_items: usize,
        max_items: usize,
    },
    /// A free-form JSON object whose shape is normalized by the handler
    /// (e.g. kanban `metadata`). Only the object type itself is enforced
    /// here; the dispatch argument cap bounds the payload.
    Object,
    /// An array whose item shape is normalized by the handler (e.g.
    /// `manage_connections.connectors`, which accepts bare slug strings and
    /// target objects). Only the array type itself is enforced here; item
    /// semantics and the dispatch argument cap bound the payload.
    JsonArray,
}

impl PropertySchema {
    pub fn string(min_len: usize, max_len: usize) -> Self {
        Self::String {
            min_len,
            max_len,
            allowed: None,
        }
    }

    pub fn string_enum(values: &[&str]) -> Self {
        Self::String {
            min_len: 0,
            max_len: 256,
            allowed: Some(values.iter().map(|value| (*value).to_owned()).collect()),
        }
    }

    pub fn plain_string() -> Self {
        Self::PlainString { allowed: None }
    }

    pub fn plain_string_enum(values: &[&str]) -> Self {
        Self::PlainString {
            allowed: Some(values.iter().map(|value| (*value).to_owned()).collect()),
        }
    }

    pub fn integer(minimum: i64, maximum: i64) -> Self {
        Self::Integer { minimum, maximum }
    }

    /// An integer with the oracle's lower bound and no advertised maximum.
    pub fn integer_at_least(minimum: i64) -> Self {
        Self::IntegerAtLeast { minimum }
    }

    /// An integer with no advertised bounds.
    pub fn integer_unbounded() -> Self {
        Self::IntegerUnbounded
    }

    pub fn boolean() -> Self {
        Self::Boolean { allowed: None }
    }

    pub fn string_array(max_items: usize, max_item_len: usize) -> Self {
        Self::StringArray {
            min_items: 0,
            max_items,
            max_item_len,
            allowed: None,
        }
    }

    pub fn string_array_bounded(min_items: usize, max_items: usize, max_item_len: usize) -> Self {
        Self::StringArray {
            min_items,
            max_items,
            max_item_len,
            allowed: None,
        }
    }

    pub fn string_array_enum(
        min_items: usize,
        max_items: usize,
        max_item_len: usize,
        values: &[&str],
    ) -> Self {
        Self::StringArray {
            min_items,
            max_items,
            max_item_len,
            allowed: Some(values.iter().map(|value| (*value).to_owned()).collect()),
        }
    }

    pub fn boolean_enum(values: &[bool]) -> Self {
        Self::Boolean {
            allowed: Some(values.to_vec()),
        }
    }

    pub fn object_array(properties: Vec<ObjectProperty>, required: &[&str]) -> Self {
        Self::ObjectArray {
            properties,
            required: required.iter().map(|name| (*name).to_owned()).collect(),
            min_items: 0,
            max_items: 0,
        }
    }

    pub fn object_array_bounded(
        properties: Vec<ObjectProperty>,
        required: &[&str],
        min_items: usize,
        max_items: usize,
    ) -> Self {
        debug_assert!(min_items <= max_items);
        Self::ObjectArray {
            properties,
            required: required.iter().map(|name| (*name).to_owned()).collect(),
            min_items,
            max_items,
        }
    }

    pub fn object_array_passthrough(properties: Vec<ObjectProperty>, required: &[&str]) -> Self {
        Self::object_array(properties, required)
    }

    pub fn boolean_or_string_array(max_items: usize, max_item_len: usize) -> Self {
        Self::BooleanOrStringArray {
            max_items,
            max_item_len,
        }
    }

    pub fn number(minimum: f64, maximum: f64) -> Self {
        Self::Number { minimum, maximum }
    }

    pub fn number_above(minimum: f64) -> Self {
        Self::NumberAbove { minimum }
    }

    pub fn integer_array(exact_len: usize) -> Self {
        Self::IntegerArray {
            min_items: exact_len,
            max_items: exact_len,
        }
    }

    /// Bounded integer array: at least `min_items` and at most `max_items`
    /// items; advertises both bounds. Equal bounds mean an exact length.
    pub fn integer_array_bounded(min_items: usize, max_items: usize) -> Self {
        debug_assert!(min_items <= max_items);
        Self::IntegerArray {
            min_items,
            max_items,
        }
    }

    pub fn object() -> Self {
        Self::Object
    }

    pub fn json_array() -> Self {
        Self::JsonArray
    }

    fn to_json(&self) -> Value {
        match self {
            Self::String {
                min_len,
                max_len,
                allowed,
            } => {
                let mut schema = Map::new();
                schema.insert("type".to_owned(), json!("string"));
                schema.insert("minLength".to_owned(), json!(min_len));
                schema.insert("maxLength".to_owned(), json!(max_len));
                if let Some(values) = allowed {
                    schema.insert("enum".to_owned(), json!(values));
                }
                Value::Object(schema)
            }
            Self::PlainString { allowed } => {
                let mut schema = Map::new();
                schema.insert("type".to_owned(), json!("string"));
                if let Some(values) = allowed {
                    schema.insert("enum".to_owned(), json!(values));
                }
                Value::Object(schema)
            }
            Self::Integer { minimum, maximum } => json!({
                "type": "integer",
                "minimum": minimum,
                "maximum": maximum,
            }),
            Self::IntegerAtLeast { minimum } => json!({
                "type": "integer",
                "minimum": minimum,
            }),
            Self::IntegerUnbounded => json!({"type": "integer"}),
            Self::Boolean { allowed } => {
                let mut schema = json!({"type": "boolean"});
                if let Some(values) = allowed {
                    schema["enum"] = json!(values);
                }
                schema
            }
            Self::StringArray {
                min_items,
                max_items,
                max_item_len,
                allowed,
            } => {
                let mut schema = json!({
                    "type": "array",
                    "items": {"type": "string", "maxLength": max_item_len},
                    "minItems": min_items,
                    "maxItems": max_items,
                });
                if let Some(values) = allowed {
                    schema["items"]["enum"] = json!(values);
                }
                schema
            }
            Self::ObjectArray {
                properties,
                required,
                min_items,
                max_items,
            } => {
                let item_properties = properties
                    .iter()
                    .map(|property| (property.name.clone(), property.to_json()))
                    .collect::<Map<_, _>>();
                let mut schema = json!({
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": item_properties,
                        "required": required,
                    },
                });
                if *min_items > 0 || *max_items > 0 {
                    schema["minItems"] = json!(min_items);
                    schema["maxItems"] = json!(max_items);
                }
                schema
            }
            Self::BooleanOrStringArray {
                max_items,
                max_item_len,
            } => json!({
                "anyOf": [
                    {"type": "boolean"},
                    {
                        "type": "array",
                        "items": {"type": "string", "maxLength": max_item_len},
                        "maxItems": max_items,
                    },
                ],
            }),
            Self::Number { minimum, maximum } => json!({
                "type": "number",
                "minimum": minimum,
                "maximum": maximum,
            }),
            Self::NumberAbove { minimum } => json!({
                "type": "number",
                "exclusiveMinimum": minimum,
            }),
            Self::IntegerArray {
                min_items,
                max_items,
            } => json!({
                "type": "array",
                "items": {"type": "integer"},
                "minItems": min_items,
                "maxItems": max_items,
            }),
            Self::Object => json!({"type": "object"}),
            Self::JsonArray => json!({"type": "array"}),
        }
    }

    fn validate(&self, field: &str, value: &Value) -> Result<(), ToolError> {
        match self {
            Self::String {
                min_len,
                max_len,
                allowed,
            } => {
                let Some(text) = value.as_str() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a string"),
                    ));
                };
                let length = text.chars().count();
                if length < *min_len || length > *max_len {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' is outside the allowed string length"),
                    ));
                }
                if let Some(values) = allowed {
                    if !values.iter().any(|candidate| candidate == text) {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentRange,
                            format!("argument '{field}' is not an allowed value"),
                        ));
                    }
                }
            }
            Self::PlainString { allowed } => {
                let Some(text) = value.as_str() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a string"),
                    ));
                };
                if let Some(values) = allowed {
                    if !values.iter().any(|candidate| candidate == text) {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentRange,
                            format!("argument '{field}' is not an allowed value"),
                        ));
                    }
                }
            }
            Self::Integer { minimum, maximum } => {
                let Some(number) = value.as_i64() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an integer"),
                    ));
                };
                if number < *minimum || number > *maximum {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' is outside the allowed integer range"),
                    ));
                }
            }
            Self::IntegerAtLeast { minimum } => {
                let Some(number) = value.as_i64() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an integer"),
                    ));
                };
                if number < *minimum {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' is outside the allowed integer range"),
                    ));
                }
            }
            Self::IntegerUnbounded => {
                if value.as_i64().is_none() {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an integer"),
                    ));
                }
            }
            Self::Boolean { allowed } => {
                let Some(boolean) = value.as_bool() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a boolean"),
                    ));
                };
                if allowed
                    .as_ref()
                    .is_some_and(|values| !values.contains(&boolean))
                {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' is not an allowed value"),
                    ));
                }
            }
            Self::StringArray {
                min_items,
                max_items,
                max_item_len,
                allowed,
            } => {
                let Some(items) = value.as_array() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an array of strings"),
                    ));
                };
                if items.len() < *min_items || items.len() > *max_items {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' has an invalid item count"),
                    ));
                }
                for item in items {
                    let Some(text) = item.as_str() else {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentType,
                            format!("argument '{field}' must be an array of strings"),
                        ));
                    };
                    if text.chars().count() > *max_item_len
                        || allowed
                            .as_ref()
                            .is_some_and(|values| !values.iter().any(|value| value == text))
                    {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentRange,
                            format!("argument '{field}' contains an invalid item"),
                        ));
                    }
                }
            }
            Self::ObjectArray {
                properties,
                required,
                min_items,
                max_items,
            } => {
                let Some(items) = value.as_array() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an array"),
                    ));
                };
                if *max_items > 0 && items.len() < *min_items {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' has too few items"),
                    ));
                }
                if *max_items > 0 && items.len() > *max_items {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' has too many items"),
                    ));
                }
                if *max_items > 0 {
                    for (index, item) in items.iter().enumerate() {
                        let Some(object) = item.as_object() else {
                            return Err(ToolError::new(
                                ToolErrorCode::ArgumentType,
                                format!("argument '{field}[{index}]' must be an object"),
                            ));
                        };
                        for name in required {
                            if !object.contains_key(name) {
                                return Err(ToolError::new(
                                    ToolErrorCode::MissingArgument,
                                    format!(
                                        "argument '{field}[{index}]' is missing required field '{name}'"
                                    ),
                                ));
                            }
                        }
                        for property in properties {
                            if let Some(value) = object.get(&property.name) {
                                property.schema.validate(
                                    &format!("{field}[{index}].{}", property.name),
                                    value,
                                )?;
                            }
                        }
                    }
                }
            }

            Self::BooleanOrStringArray {
                max_items,
                max_item_len,
            } => {
                if value.is_boolean() {
                    return Ok(());
                }
                let Some(items) = value.as_array() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a boolean or an array of strings"),
                    ));
                };
                if items.len() > *max_items {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' has too many items"),
                    ));
                }
                for item in items {
                    let Some(text) = item.as_str() else {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentType,
                            format!("argument '{field}' must be a boolean or an array of strings"),
                        ));
                    };
                    if text.chars().count() > *max_item_len {
                        return Err(ToolError::new(
                            ToolErrorCode::ArgumentRange,
                            format!("argument '{field}' contains an over-long item"),
                        ));
                    }
                }
            }
            Self::Number { minimum, maximum } => {
                let Some(number) = value.as_f64() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a number"),
                    ));
                };
                if !(number >= *minimum && number <= *maximum) {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' is outside the allowed number range"),
                    ));
                }
            }
            Self::NumberAbove { minimum } => {
                let Some(number) = value.as_f64() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be a number"),
                    ));
                };
                if number <= *minimum {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!("argument '{field}' must be greater than {minimum}"),
                    ));
                }
            }
            Self::IntegerArray {
                min_items,
                max_items,
            } => {
                let Some(items) = value.as_array() else {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an array of integers"),
                    ));
                };
                if items.len() < *min_items || items.len() > *max_items {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentRange,
                        format!(
                            "argument '{field}' must have between {min_items} and {max_items} item(s)"
                        ),
                    ));
                }
                if items.iter().any(|item| item.as_i64().is_none()) {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must contain only integers"),
                    ));
                }
            }
            Self::Object => {
                if !value.is_object() {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an object"),
                    ));
                }
            }
            Self::JsonArray => {
                if !value.is_array() {
                    return Err(ToolError::new(
                        ToolErrorCode::ArgumentType,
                        format!("argument '{field}' must be an array"),
                    ));
                }
            }
        }
        Ok(())
    }
}

/// One top-level property: its schema plus the model-facing metadata the
/// pinned oracle advertises.
#[derive(Clone, Debug, PartialEq)]
struct PropertyDefinition {
    schema: PropertySchema,
    description: Option<String>,
    default: Option<Value>,
}

impl PropertyDefinition {
    fn to_json(&self) -> Value {
        let mut value = self.schema.to_json();
        if let Some(object) = value.as_object_mut() {
            if let Some(description) = &self.description {
                object.insert("description".to_owned(), json!(description));
            }
            if let Some(default) = &self.default {
                object.insert("default".to_owned(), default.clone());
            }
        }
        value
    }
}

/// Validated object schema for one tool call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ToolSchema {
    properties: BTreeMap<String, PropertyDefinition>,
    required: BTreeSet<String>,
    passthrough: bool,
}

impl ToolSchema {
    pub fn new() -> Self {
        Self::default()
    }

    /// Accept any JSON object arguments; used by MCP tools whose schemas are
    /// validated by their server. The exact wire schema travels in the raw
    /// definition registered alongside this schema.
    pub fn passthrough() -> Self {
        Self {
            passthrough: true,
            ..Self::default()
        }
    }

    pub fn property(mut self, name: &str, schema: PropertySchema) -> Self {
        self.properties.insert(
            name.to_owned(),
            PropertyDefinition {
                schema,
                description: None,
                default: None,
            },
        );
        self
    }

    pub fn property_documented(
        mut self,
        name: &str,
        schema: PropertySchema,
        description: &str,
    ) -> Self {
        self.properties.insert(
            name.to_owned(),
            PropertyDefinition {
                schema,
                description: Some(description.to_owned()),
                default: None,
            },
        );
        self
    }

    pub fn property_default(
        mut self,
        name: &str,
        schema: PropertySchema,
        description: &str,
        default: Value,
    ) -> Self {
        self.properties.insert(
            name.to_owned(),
            PropertyDefinition {
                schema,
                description: Some(description.to_owned()),
                default: Some(default),
            },
        );
        self
    }

    pub fn require(mut self, name: &str) -> Self {
        self.required.insert(name.to_owned());
        self
    }

    pub fn merge(mut self, other: ToolSchema) -> Self {
        self.properties.extend(other.properties);
        self.required.extend(other.required);
        self
    }

    fn validate(&self, arguments: &Map<String, Value>) -> Result<(), ToolError> {
        if self.passthrough {
            return Ok(());
        }
        let missing = self
            .required
            .iter()
            .filter(|name| !arguments.contains_key(*name))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !missing.is_empty() {
            return Err(ToolError::new(
                ToolErrorCode::MissingArgument,
                format!("missing required argument(s): {}", missing.join(", ")),
            ));
        }
        let mut unknown = arguments
            .keys()
            .filter(|name| !self.properties.contains_key(*name))
            .map(String::as_str)
            .collect::<Vec<_>>();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            return Err(ToolError::new(
                ToolErrorCode::UnknownArgument,
                format!("unknown argument(s): {}", unknown.join(", ")),
            ));
        }
        for (name, property) in &self.properties {
            if let Some(value) = arguments.get(name) {
                property.schema.validate(name, value)?;
            }
        }
        Ok(())
    }

    fn parameters_json(&self) -> Value {
        let properties = self
            .properties
            .iter()
            .map(|(name, property)| (name.clone(), property.to_json()))
            .collect::<Map<_, _>>();
        json!({
            "type": "object",
            "properties": properties,
            "required": self.required.iter().cloned().collect::<Vec<_>>(),
            "additionalProperties": false,
        })
    }
}

// ── Errors ──────────────────────────────────────────────────────────────────

/// Stable error code carried by a rejected, cancelled, timed-out, or failed call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolErrorCode {
    UnknownTool,
    NotImplemented,
    InvalidArguments,
    MissingArgument,
    UnknownArgument,
    ArgumentType,
    ArgumentRange,
    ArgumentLimit,
    UnauthorizedScope,
    Cancelled,
    Timeout,
    HandlerError,
    Internal,
    /// The call was refused by the approval gate before the handler ran.
    ApprovalDenied,
    /// Another call in the same batch had the same tool name and canonical arguments.
    DuplicateCall,
    /// A provider/media backend is unavailable; the request was not executed.
    ProviderUnavailable,
    /// A required persisted-state slice is absent (e.g. the desktop-bridge
    /// state file has no entry for the requested surface). Distinct from a
    /// handler failure so callers can tell "nothing stored yet" apart.
    MissingState,
    /// The handler is real but its oracle semantics need a live desktop
    /// host that is not reachable in this runtime (headless CLI).
    UnsupportedHost,
}

impl ToolErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UnknownTool => "unknown_tool",
            Self::NotImplemented => "not_implemented",
            Self::InvalidArguments => "invalid_arguments",
            Self::MissingArgument => "missing_argument",
            Self::UnknownArgument => "unknown_argument",
            Self::ArgumentType => "argument_type",
            Self::ArgumentRange => "argument_range",
            Self::ArgumentLimit => "argument_limit",
            Self::UnauthorizedScope => "unauthorized_scope",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::HandlerError => "handler_error",
            Self::Internal => "internal",
            Self::ApprovalDenied => "approval_denied",
            Self::DuplicateCall => "duplicate_call",
            Self::ProviderUnavailable => "provider_unavailable",
            Self::MissingState => "missing_state",
            Self::UnsupportedHost => "unsupported_host",
        }
    }
}

/// Tool failure carried across the registry/dispatch boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolError {
    pub code: ToolErrorCode,
    pub message: String,
}

impl ToolError {
    pub fn new(code: ToolErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }

    /// A handler-reported failure; the runtime redacts and bounds the message.
    pub fn handler(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::HandlerError, message)
    }

    /// An invalid-argument failure for handlers that validate their own
    /// arguments (schema validation normally catches these first).
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::InvalidArguments, message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(ToolErrorCode::Internal, message)
    }
}

impl Display for ToolError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.message)
    }
}

impl std::error::Error for ToolError {}

/// Registration-time failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistryError {
    DuplicateTool(String),
    InvalidToolName,
    EmptyScopeSet(String),
    InvalidSchema { tool: String, reason: String },
    InvalidLimits(String),
    UnsupportedToolset(String),
}

impl Display for RegistryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateTool(name) => write!(formatter, "tool '{name}' is already registered"),
            Self::InvalidToolName => write!(formatter, "invalid tool name"),
            Self::EmptyScopeSet(name) => write!(formatter, "tool '{name}' declares no scopes"),
            Self::InvalidSchema { tool, reason } => {
                write!(formatter, "tool '{tool}' has an invalid schema: {reason}")
            }
            Self::InvalidLimits(reason) => write!(formatter, "invalid dispatch limits: {reason}"),
            Self::UnsupportedToolset(toolset) => {
                write!(
                    formatter,
                    "toolset '{toolset}' is not available to this runtime"
                )
            }
        }
    }
}

impl std::error::Error for RegistryError {}

// ── Tool registry ───────────────────────────────────────────────────────────

/// Callable body for a registered tool. It receives only validated arguments
/// and must be synchronous and racing-free; the runtime supplies the deadline
/// and cancellation token through [`ToolContext`].
pub type ToolHandler =
    Arc<dyn Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static>;

/// One validated tool registration.
#[derive(Clone)]
pub struct RegisteredTool {
    name: String,
    description: String,
    schema: ToolSchema,
    allowed_scopes: BTreeSet<Scope>,
    timeout: Option<Duration>,
    /// Per-tool ceiling for a synchronous call. `None` uses the runtime's
    /// [`DispatchLimits::max_timeout`]. Only tools with their own bounded
    /// long-running work (currently `execute_code`) raise it.
    timeout_ceiling: Option<Duration>,
    handler: ToolHandler,
    interactive: bool,
    raw_definition: Option<Value>,
    /// A deadline-unwindable handler whose dispatch worker must be joined
    /// before the runtime returns a timeout/cancellation outcome. This keeps
    /// the sandbox child, RPC dirs, and pipes owned by the worker from
    /// outliving the tool deadline.
    cleanup_join: bool,
}

impl RegisteredTool {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn description(&self) -> &str {
        &self.description
    }

    pub fn schema(&self) -> &ToolSchema {
        &self.schema
    }

    pub fn allowed_scopes(&self) -> &BTreeSet<Scope> {
        &self.allowed_scopes
    }

    pub fn supports_scope(&self, scope: Scope) -> bool {
        self.allowed_scopes.contains(&scope)
    }

    /// Whether this tool may only run through the asynchronous interactive executor.
    pub fn is_interactive(&self) -> bool {
        self.interactive
    }

    /// The OpenAI-format definition served for this tool. A tool registered with an exact
    /// oracle definition (currently `clarify`) serves those bytes unchanged.
    pub fn definition(&self) -> Value {
        if let Some(definition) = &self.raw_definition {
            return definition.clone();
        }
        json!({
            "type": "function",
            "function": {
                "name": self.name,
                "description": self.description,
                "parameters": self.schema.parameters_json(),
            },
        })
    }
}

/// Deterministic, insertion-independent tool registry.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, RegisteredTool>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Keep only registered tools whose names satisfy `predicate`. Used by per-process
    /// `--toolsets` filtering without changing the production registry defaults.
    pub fn retain(&mut self, predicate: impl Fn(&str) -> bool) {
        self.tools.retain(|name, _| predicate(name));
    }

    pub fn register<F>(
        &mut self,
        name: &str,
        description: &str,
        schema: ToolSchema,
        scopes: &[Scope],
        handler: F,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        self.register_with_timeout(name, description, schema, scopes, handler, None)
    }

    /// Register a tool with a per-call deadline. The dispatch limit still
    /// clamps it, so this only raises a slow handler's ceiling when the
    /// runtime was built with a matching maximum.
    pub fn register_with_timeout<F>(
        &mut self,
        name: &str,
        description: &str,
        schema: ToolSchema,
        scopes: &[Scope],
        handler: F,
        timeout: Option<Duration>,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        self.insert_tool(
            name,
            description,
            schema,
            scopes,
            handler,
            timeout,
            false,
            None,
        )
    }

    pub fn register_with_extended_deadline<F>(
        &mut self,
        name: &str,
        description: &str,
        schema: ToolSchema,
        scopes: &[Scope],
        handler: F,
        timeout: Duration,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        self.register_with_timeout(name, description, schema, scopes, handler, Some(timeout))
    }

    /// Raise (or lower) the synchronous deadline ceiling for one registered
    /// tool. The runtime's global `max_timeout` would otherwise clamp a
    /// deliberately long-running handler to the per-call default.
    pub fn set_timeout_ceiling(
        &mut self,
        name: &str,
        ceiling: Duration,
    ) -> Result<(), RegistryError> {
        if ceiling.is_zero() || ceiling > ABSOLUTE_MAX_TIMEOUT {
            return Err(RegistryError::InvalidLimits(format!(
                "timeout ceiling for '{name}' must be positive and at most {} seconds",
                ABSOLUTE_MAX_TIMEOUT.as_secs()
            )));
        }
        let Some(tool) = self.tools.get_mut(name) else {
            return Err(RegistryError::InvalidLimits(format!(
                "cannot set a timeout ceiling for unregistered tool '{name}'"
            )));
        };
        tool.timeout_ceiling = Some(ceiling);
        Ok(())
    }

    /// Require the synchronous dispatcher to join the handler worker after a
    /// timeout or cancellation. Only deadline-unwindable handlers (currently
    /// `execute_code`) set this.
    pub fn set_cleanup_join(&mut self, name: &str) -> Result<(), RegistryError> {
        let Some(tool) = self.tools.get_mut(name) else {
            return Err(RegistryError::InvalidLimits(format!(
                "cannot enable cleanup join for unregistered tool '{name}'"
            )));
        };
        tool.cleanup_join = true;
        Ok(())
    }

    /// Register a non-interactive tool with an exact OpenAI-format definition
    /// (used for MCP tools). Argument validation is delegated to the server.
    pub fn register_with_definition<F>(
        &mut self,
        name: &str,
        description: &str,
        definition: Value,
        scopes: &[Scope],
        handler: F,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        if definition
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            != Some(name)
        {
            return Err(RegistryError::InvalidSchema {
                tool: name.to_owned(),
                reason: "exact definition does not describe this tool name".to_owned(),
            });
        }
        self.insert_tool(
            name,
            description,
            ToolSchema::passthrough(),
            scopes,
            handler,
            None,
            false,
            Some(definition),
        )
    }

    /// Register a tool that may only run through [`ToolRuntime::dispatch_interactive`].
    /// `definition` is the exact OpenAI-format definition served to the provider; it must
    /// describe `name`.
    pub fn register_interactive_with_definition<F>(
        &mut self,
        name: &str,
        description: &str,
        schema: ToolSchema,
        scopes: &[Scope],
        definition: Value,
        handler: F,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        if definition
            .get("function")
            .and_then(|function| function.get("name"))
            .and_then(Value::as_str)
            != Some(name)
        {
            return Err(RegistryError::InvalidSchema {
                tool: name.to_owned(),
                reason: "exact definition does not describe this tool name".to_owned(),
            });
        }
        self.insert_tool(
            name,
            description,
            schema,
            scopes,
            handler,
            None,
            true,
            Some(definition),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_tool<F>(
        &mut self,
        name: &str,
        description: &str,
        schema: ToolSchema,
        scopes: &[Scope],
        handler: F,
        timeout: Option<Duration>,
        interactive: bool,
        raw_definition: Option<Value>,
    ) -> Result<(), RegistryError>
    where
        F: Fn(&ToolContext, &Value) -> Result<Value, ToolError> + Send + Sync + 'static,
    {
        if !valid_tool_name(name) {
            return Err(RegistryError::InvalidToolName);
        }
        if self.tools.contains_key(name) {
            return Err(RegistryError::DuplicateTool(name.to_owned()));
        }
        if scopes.is_empty() {
            return Err(RegistryError::EmptyScopeSet(name.to_owned()));
        }
        if let Some(missing) = schema
            .required
            .iter()
            .find(|required| !schema.properties.contains_key(*required))
        {
            return Err(RegistryError::InvalidSchema {
                tool: name.to_owned(),
                reason: format!("required argument '{missing}' is not declared"),
            });
        }
        self.tools.insert(
            name.to_owned(),
            RegisteredTool {
                name: name.to_owned(),
                description: description.to_owned(),
                schema,
                allowed_scopes: scopes.iter().copied().collect(),
                timeout,
                timeout_ceiling: None,
                handler: Arc::new(handler),
                interactive,
                raw_definition,
                cleanup_join: false,
            },
        );
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&RegisteredTool> {
        self.tools.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.tools.keys().map(String::as_str)
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools
            .values()
            .map(RegisteredTool::definition)
            .collect()
    }

    /// OpenAI-format definitions after progressive disclosure (`tools.tool_search`):
    /// deferrable tools are replaced by the bridge tools unless `tools.tool_search.enabled` is off.
    pub fn definitions_with_tool_search(
        &self,
        context_length: Option<usize>,
        config: &ToolSearchConfig,
    ) -> AssemblyResult {
        assemble_tool_defs(&self.definitions(), context_length, config)
    }

    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

// ── Scopes, cancellation, and context ───────────────────────────────────────

/// Caller scope checked before a handler is selected or invoked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Scope {
    Local,
    Hosted,
}

impl Scope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Hosted => "hosted",
        }
    }
}

/// Shareable cooperative cancellation flag.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }
}

/// Execution context handed to a tool handler.
#[derive(Clone)]
pub struct ToolContext {
    cancel: CancelToken,
    deadline: Instant,
    max_result_bytes: usize,
    profile_home: Option<Arc<crate::home::ProfileHome>>,
    owner_id: String,
    background_processes: bool,
    interactive: Option<Arc<InteractiveToolHost>>,
    session: Option<String>,
}

impl ToolContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn is_expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    /// Result-size cap for this call; handlers budget output against it.
    pub fn max_result_bytes(&self) -> usize {
        self.max_result_bytes
    }

    /// The profile bound to this runtime, when the runtime was built for a
    /// home (`ToolRuntime::production_for_home`); `None` for an unbound
    /// runtime built with [`ToolRuntime::production`].
    pub fn profile_home(&self) -> Option<Arc<crate::home::ProfileHome>> {
        self.profile_home.clone()
    }

    pub(crate) fn session_key(&self) -> Option<&str> {
        self.session.as_deref()
    }

    /// Opaque identity of the runtime that owns this call. Process records are
    /// stamped with it and filtered on it; it is never accepted from the caller.
    pub(crate) fn owner_id(&self) -> &str {
        &self.owner_id
    }

    /// Whether this runtime outlives a single dispatch. One-call CLI runtimes
    /// report false so `terminal` cannot start an unmanageable child.
    pub(crate) fn background_processes_allowed(&self) -> bool {
        self.background_processes
    }

    /// The session-bound interactive host, present only on
    /// [`ToolRuntime::dispatch_interactive`]. Synchronous dispatch never exposes it.
    pub fn interactive(&self) -> Option<&InteractiveToolHost> {
        self.interactive.as_deref()
    }

    /// Clone of the cooperative cancellation flag, for a handler that parks a worker.
    pub fn cancel_token(&self) -> CancelToken {
        self.cancel.clone()
    }

    /// Fail with [`ToolErrorCode::Cancelled`] or [`ToolErrorCode::Timeout`].
    pub fn check(&self) -> Result<(), ToolError> {
        if self.is_cancelled() {
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "tool execution was cancelled",
            ));
        }
        if self.is_expired() {
            return Err(ToolError::new(
                ToolErrorCode::Timeout,
                "tool execution deadline expired",
            ));
        }
        Ok(())
    }

    /// Sleep cooperatively, waking on cancellation or deadline.
    pub fn interruptible_sleep(&self, duration: Duration) -> Result<(), ToolError> {
        let end = Instant::now() + duration;
        loop {
            self.check()?;
            let now = Instant::now();
            if now >= end {
                return Ok(());
            }
            let slice = end.saturating_duration_since(now).min(POLL_INTERVAL);
            if !slice.is_zero() {
                thread::sleep(slice);
            }
        }
    }
}

// ── Dispatch ────────────────────────────────────────────────────────────────

/// Bounds applied to every call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DispatchLimits {
    pub max_argument_bytes: usize,
    pub max_result_bytes: usize,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
}

impl Default for DispatchLimits {
    fn default() -> Self {
        Self {
            max_argument_bytes: DEFAULT_MAX_ARGUMENT_BYTES,
            max_result_bytes: DEFAULT_MAX_RESULT_BYTES,
            default_timeout: DEFAULT_TOOL_TIMEOUT,
            max_timeout: MAX_TOOL_TIMEOUT,
        }
    }
}

impl DispatchLimits {
    pub fn new(
        max_argument_bytes: usize,
        max_result_bytes: usize,
        default_timeout: Duration,
        max_timeout: Duration,
    ) -> Result<Self, RegistryError> {
        let limits = Self {
            max_argument_bytes,
            max_result_bytes,
            default_timeout,
            max_timeout,
        };
        limits.validate()?;
        Ok(limits)
    }

    fn validate(&self) -> Result<(), RegistryError> {
        if self.max_argument_bytes == 0 {
            return Err(RegistryError::InvalidLimits(
                "max_argument_bytes must be positive".to_owned(),
            ));
        }
        if self.max_result_bytes <= TRUNCATION_MARKER.len() {
            return Err(RegistryError::InvalidLimits(
                "max_result_bytes must exceed the truncation marker".to_owned(),
            ));
        }
        if self.default_timeout.is_zero() || self.max_timeout.is_zero() {
            return Err(RegistryError::InvalidLimits(
                "timeouts must be positive".to_owned(),
            ));
        }
        if self.default_timeout > self.max_timeout {
            return Err(RegistryError::InvalidLimits(
                "default_timeout exceeds max_timeout".to_owned(),
            ));
        }
        if self.max_timeout > ABSOLUTE_MAX_TIMEOUT {
            return Err(RegistryError::InvalidLimits(
                "max_timeout exceeds the absolute ceiling".to_owned(),
            ));
        }
        Ok(())
    }

    fn effective_timeout_with_ceiling(
        &self,
        requested: Option<Duration>,
        tool_ceiling: Option<Duration>,
    ) -> Duration {
        let ceiling = tool_ceiling
            .unwrap_or(self.max_timeout)
            .min(ABSOLUTE_MAX_TIMEOUT);
        requested
            .unwrap_or(self.default_timeout)
            .min(ceiling)
            .max(Duration::from_millis(1))
    }
}

/// One production-callable tool invocation. Raw JSON is deliberately accepted
/// so malformed input is rejected at the dispatch boundary.
pub struct DispatchRequest<'a> {
    tool: &'a str,
    arguments: &'a str,
    scope: Scope,
    cancel: Option<CancelToken>,
    timeout: Option<Duration>,
    session: Option<String>,
}

impl<'a> DispatchRequest<'a> {
    pub fn new(tool: &'a str, arguments: &'a str) -> Self {
        Self {
            tool,
            arguments,
            scope: Scope::Local,
            cancel: None,
            timeout: None,
            session: None,
        }
    }

    pub fn scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }

    pub fn cancel(mut self, token: CancelToken) -> Self {
        self.cancel = Some(token);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn session(mut self, session: impl Into<String>) -> Self {
        self.session = Some(session.into());
        self
    }
}

impl std::fmt::Debug for DispatchRequest<'_> {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DispatchRequest")
            .field("tool", &self.tool)
            .field("argument_bytes", &self.arguments.len())
            .field("scope", &self.scope)
            .field("has_cancel_token", &self.cancel.is_some())
            .field("timeout", &self.timeout)
            .finish()
    }
}

/// High-level outcome of one dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DispatchStatus {
    Ok,
    Rejected,
    Cancelled,
    Timeout,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DispatchMode {
    Synchronous,
    Interactive,
}

struct PreparedDispatch {
    tool: String,
    handler: ToolHandler,
    arguments: Value,
    timeout: Duration,
    cancel: CancelToken,
    context: ToolContext,
    cleanup_join: bool,
}

fn interactive_timeout(requested: Option<Duration>) -> Duration {
    requested.unwrap_or(DEFAULT_INTERACTIVE_TIMEOUT).clamp(
        crate::turns::MIN_INTERACTIVE_TIMEOUT,
        MAX_INTERACTIVE_TIMEOUT,
    )
}

impl DispatchStatus {
    /// Stable lowercase name for CLI and log output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Rejected => "rejected",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Failed => "failed",
        }
    }
}

/// Bounded result returned to the caller. `content` is already redacted and
/// capped; `truncated` reports whether the cap rewrote it. A truncated result
/// is a bounded head, so it may no longer parse as JSON.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DispatchOutcome {
    pub tool: String,
    pub status: DispatchStatus,
    pub code: Option<ToolErrorCode>,
    pub content: String,
    pub truncated: bool,
    pub redacted: bool,
}

/// One call in a parallel-capable tool batch.
///
/// `call_id` is the provider/pairing identity; the runtime never parses it. The
/// returned [`ToolBatchEntry`]s always preserve the input order, regardless of
/// which worker finished first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchCall {
    pub call_id: String,
    pub tool: String,
    pub arguments: String,
}

impl BatchCall {
    pub fn new(
        call_id: impl Into<String>,
        tool: impl Into<String>,
        arguments: impl Into<String>,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool: tool.into(),
            arguments: arguments.into(),
        }
    }
}

/// Bounds and identity applied to every call in one batch.
#[derive(Clone, Debug)]
pub struct BatchOptions {
    pub scope: Scope,
    pub cancel: Option<CancelToken>,
    /// Per-call deadline requested by the caller; the runtime still clamps it.
    pub timeout: Option<Duration>,
    /// Absolute turn deadline. Calls that cannot start before it are reported as
    /// timeouts without reaching a handler, and a running call's timeout is clamped
    /// to the remainder.
    pub deadline: Option<Instant>,
    pub session: Option<String>,
    pub max_workers: usize,
}

impl Default for BatchOptions {
    fn default() -> Self {
        Self {
            scope: Scope::Local,
            cancel: None,
            timeout: None,
            deadline: None,
            session: None,
            max_workers: MAX_PARALLEL_TOOL_WORKERS,
        }
    }
}

/// Approval (or any other pre-execution policy) seam for a batch.
///
/// `authorize` is called once per call, in input order, after that call's
/// arguments passed validation and before any call in the batch executes.
/// `remaining` is the turn budget still available when the prompt starts.
pub trait ToolCallAuthorizer: Send + Sync {
    fn authorize(
        &self,
        call: &BatchCall,
        remaining: Option<Duration>,
        cancel: Option<&CancelToken>,
    ) -> Result<(), ToolError>;
}

/// One call's result, paired with the id the caller supplied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolBatchEntry {
    pub call_id: String,
    pub outcome: DispatchOutcome,
}

/// Canonical argument identity for deduplication: valid JSON is re-serialized
/// with sorted keys and no whitespace so key order and spacing cannot evade the
/// comparison. Invalid JSON falls back to its raw bytes.
pub fn canonical_tool_arguments(arguments: &str) -> String {
    match serde_json::from_str::<Value>(arguments) {
        Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| arguments.to_owned()),
        Err(_) => arguments.to_owned(),
    }
}

/// Drop later calls with the same `(tool, canonical arguments)` pair, keeping
/// the first occurrence. The oracle applies this before an assistant tool-call
/// row is staged, so a dropped call has neither an assistant row nor a result.
pub fn deduplicate_tool_calls(calls: &mut Vec<BatchCall>) {
    let mut seen = BTreeSet::new();
    calls
        .retain(|call| seen.insert((call.tool.clone(), canonical_tool_arguments(&call.arguments))));
}

/// Registry plus limits and secret values used by one production runtime.
#[derive(Clone)]
struct DeferredRuntimeState {
    config: ToolSearchConfig,
    full_defs: Vec<Value>,
    full_names: BTreeSet<String>,
}

#[derive(Clone)]
pub struct ToolRuntime {
    registry: Arc<ToolRegistry>,
    limits: DispatchLimits,
    secret_values: Arc<Vec<String>>,
    profile_home: Option<Arc<crate::home::ProfileHome>>,
    owner: Arc<process::ProcessOwner>,
    background_processes: bool,
    interactive: Option<Arc<InteractiveToolHost>>,
    deferred: Option<Arc<DeferredRuntimeState>>,
}

impl ToolRuntime {
    /// Production runtime with the deterministic probe registry, the in-memory
    /// `todo_list` store, the file tools confined to the workspace root
    /// resolved by [`production_registry`] (`HERMES_WORKSPACE`, else the
    /// process working directory), the env-configured web tools, and default
    /// limits.
    pub fn production() -> Self {
        Self::from_registry_with_limits(production_registry(), DispatchLimits::default())
            .expect("production registry and limits are valid")
    }

    /// Production runtime whose filesystem tools are confined to `root`
    /// (`None` registers them fail-closed with no workspace root).
    pub fn production_with_root(root: Option<PathBuf>) -> Self {
        Self::from_registry_with_limits(
            production_registry_with_root(root),
            DispatchLimits::default(),
        )
        .expect("production registry and limits are valid")
    }

    /// Production runtime whose filesystem tools are confined to `root`.
    pub fn production_with_workspace(root: impl Into<PathBuf>) -> Self {
        Self::production_with_root(Some(root.into()))
    }

    /// Production runtime bound to a selected profile home. Profile-backed
    /// tools (`memory`, `skills_list`, `skill_view`, `skill_manage`,
    /// `session_search`) read the home from the dispatch context and fail
    /// closed on an unbound runtime. The filesystem workspace root uses the
    /// default resolution (`HERMES_WORKSPACE`, else the process working
    /// directory).
    pub fn production_for_home(home: crate::home::ProfileHome) -> Self {
        let arc = Arc::new(home);
        let desktop = DesktopBridgeConfig::new(arc.home.join("desktop-bridge"));
        let mut registry = production_registry_with_root_and_web_and_desktop(
            filesystem::resolve_production_root(),
            WebProviderConfig::from_env(),
            desktop,
        );
        crate::secure_input::register_if_installed(&mut registry, &arc.home)
            .expect("secure-input plugin registrations are valid");
        crate::mcp_runtime::register_profile_tools(&mut registry, &arc)
            .expect("MCP tool registrations are valid");
        apply_profile_toolset_config(&mut registry, &arc);
        if let Ok(filter) = std::env::var("HERMEX_TOOLSETS") {
            let tokens: Vec<String> = filter
                .split(',')
                .map(|value| value.trim().to_ascii_lowercase())
                .filter(|value| !value.is_empty())
                .collect();
            if tokens.is_empty() {
                // `-t ""` / `--toolsets ""` is an explicit empty pick (upstream v1.1.3):
                // the agent must not act in the world; it is not the profile default.
                registry.retain(|_| false);
            } else if !tokens
                .iter()
                .any(|value| value == "*" || value == "all" || value == "hermes-cli")
            {
                registry.retain(|name| {
                    tokens
                        .iter()
                        .any(|toolset| toolset_allows_tool(toolset, name))
                });
            }
        }
        let runtime = Self::from_registry_with_limits(registry, DispatchLimits::default())
            .expect("production registry and limits are valid");
        let mut runtime = runtime;
        runtime.profile_home = Some(arc);
        runtime
    }

    pub fn from_registry(registry: ToolRegistry) -> Result<Self, RegistryError> {
        Self::from_registry_with_limits(registry, DispatchLimits::default())
    }

    pub fn from_registry_with_limits(
        registry: ToolRegistry,
        limits: DispatchLimits,
    ) -> Result<Self, RegistryError> {
        limits.validate()?;
        Ok(Self {
            registry: Arc::new(registry),
            limits,
            secret_values: Arc::new(Vec::new()),
            profile_home: None,
            owner: Arc::new(process::ProcessOwner::generate()),
            background_processes: true,
            interactive: None,
            deferred: None,
        })
    }

    /// Enable progressive tool disclosure (`tools.tool_search`) on this runtime: the three
    /// bridge tools (`tool_search`, `tool_describe`, `tool_call`) become dispatchable over the
    /// registry's full tool set under `config`.
    pub fn with_tool_search_config(mut self, config: ToolSearchConfig) -> Self {
        if config.enabled == TriState::Off {
            self.deferred = None;
            return self;
        }
        let full_defs = self.registry.definitions();
        let full_names = full_defs
            .iter()
            .filter_map(|def| def.pointer("/function/name").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        self.deferred = Some(Arc::new(DeferredRuntimeState {
            config,
            full_defs,
            full_names,
        }));
        self
    }

    pub fn tool_search_config(&self) -> Option<&ToolSearchConfig> {
        self.deferred.as_ref().map(|state| &state.config)
    }

    /// Attach one authenticated session-bound interactive host. Only a runtime with a host can
    /// park a turn; a registered interactive tool without one reports the oracle's
    /// `not available in this execution context` error without blocking.
    pub fn with_interactive_host(mut self, host: InteractiveToolHost) -> Self {
        self.interactive = Some(Arc::new(host));
        self
    }

    /// Bind this runtime to a profile home without building the full production registry.
    /// Gateway capability turns use this so profile-scoped plugin tools (secure_input) resolve
    /// their store from the session's profile.
    pub fn with_profile_home(mut self, home: Arc<crate::home::ProfileHome>) -> Self {
        self.profile_home = Some(home);
        self
    }

    /// Whether `name` is registered as an interactive tool.
    pub fn is_interactive_tool(&self, name: &str) -> bool {
        self.registry
            .get(name)
            .is_some_and(RegisteredTool::is_interactive)
    }

    /// Mark this runtime as one that is torn down when a single call returns
    /// (`hermes tools call`). `terminal` refuses a background spawn instead of
    /// starting a child that no later call could reach.
    pub fn without_background_processes(mut self) -> Self {
        self.background_processes = false;
        self
    }

    pub fn registry(&self) -> &ToolRegistry {
        &self.registry
    }

    pub fn limits(&self) -> DispatchLimits {
        self.limits
    }

    /// Add an exact value the runtime must scrub from results and errors.
    /// Empty values and the redaction placeholder itself are ignored.
    pub fn with_secret_value(mut self, value: impl Into<String>) -> Self {
        let value = value.into();
        if value.is_empty() || value == REDACTED_VALUE || value.len() > 4096 {
            return self;
        }
        let mut values = (*self.secret_values).clone();
        if !values.contains(&value) {
            values.push(value);
        }
        self.secret_values = Arc::new(values);
        self
    }

    /// OpenAI-format definitions for every registered tool, sorted by name.
    pub fn definitions(&self) -> Vec<Value> {
        self.registry.definitions()
    }

    /// Definitions this turn exposes after progressive tool disclosure.
    pub fn definitions_with_tool_search(
        &self,
        context_length: Option<usize>,
        config: &ToolSearchConfig,
    ) -> AssemblyResult {
        self.registry
            .definitions_with_tool_search(context_length, config)
    }

    /// Execute one call through schema validation, scope checks, the handler,
    /// and the bounded result pipeline. Interactive tools are refused here: they must use
    /// [`Self::dispatch_interactive`] so the synchronous 5 s deadline can never park a tool
    /// turn that is waiting for a human.
    pub fn dispatch(&self, request: DispatchRequest<'_>) -> DispatchOutcome {
        if let Some(state) = &self.deferred {
            if is_bridge_tool(request.tool) {
                return self.dispatch_bridge(&request, state);
            }
        }
        match self.prepare(&request, DispatchMode::Synchronous) {
            Ok(prepared) => self.run_prepared(prepared, Duration::ZERO),
            Err((tool, error)) => self.error_outcome(&tool, error),
        }
    }

    fn bridge_arguments(&self, tool: &str, arguments: &str) -> Result<Value, ToolError> {
        if arguments.len() > self.limits.max_argument_bytes {
            return Err(ToolError::new(
                ToolErrorCode::ArgumentLimit,
                format!(
                    "tool '{tool}' arguments exceed the {} byte limit",
                    self.limits.max_argument_bytes
                ),
            ));
        }
        let parsed = serde_json::from_str::<Value>(arguments).map_err(|_| {
            ToolError::new(
                ToolErrorCode::InvalidArguments,
                format!("tool '{tool}' arguments must be a valid JSON object; the tool was not executed"),
            )
        })?;
        if !parsed.is_object() {
            return Err(ToolError::new(
                ToolErrorCode::InvalidArguments,
                format!("tool '{tool}' arguments must be a valid JSON object; the tool was not executed"),
            ));
        }
        Ok(parsed)
    }

    fn bridge_json_outcome(&self, tool: &str, encoded: String) -> DispatchOutcome {
        match serde_json::from_str::<Value>(&encoded) {
            Ok(value) => {
                if let Some(message) = value.get("error").and_then(Value::as_str) {
                    if value.get("code").is_none() {
                        return self.error_outcome(tool, ToolError::invalid_argument(message));
                    }
                }
                self.success_outcome(tool, &value)
            }
            Err(_) => self.success_outcome(tool, &Value::String(encoded)),
        }
    }

    fn dispatch_bridge(
        &self,
        request: &DispatchRequest<'_>,
        state: &DeferredRuntimeState,
    ) -> DispatchOutcome {
        let args = match self.bridge_arguments(request.tool, request.arguments) {
            Ok(args) => args,
            Err(error) => return self.error_outcome(request.tool, error),
        };
        match request.tool {
            TOOL_SEARCH_NAME => {
                let encoded = dispatch_tool_search(&args, &state.full_defs, &state.config);
                self.bridge_json_outcome(request.tool, encoded)
            }
            TOOL_DESCRIBE_NAME => {
                let encoded = dispatch_tool_describe(&args, &state.full_defs, &state.config);
                self.bridge_json_outcome(request.tool, encoded)
            }
            TOOL_CALL_NAME => {
                let session_names: BTreeSet<&str> =
                    state.full_names.iter().map(String::as_str).collect();
                match resolve_underlying_call(&args, Some(&session_names), &state.config) {
                    Ok((name, arguments)) if name != CONNECTOR_BATCH_SENTINEL => {
                        let serialized = arguments.to_string();
                        let mut sub = DispatchRequest::new(&name, &serialized).scope(request.scope);
                        if let Some(cancel) = &request.cancel {
                            sub = sub.cancel(cancel.clone());
                        }
                        if let Some(timeout) = request.timeout {
                            sub = sub.timeout(timeout);
                        }
                        if let Some(session) = &request.session {
                            sub = sub.session(session.clone());
                        }
                        if self.is_interactive_tool(&name) {
                            self.dispatch_interactive(sub)
                        } else {
                            self.dispatch(sub)
                        }
                    }
                    Ok((name, _)) => self.error_outcome(
                        request.tool,
                        ToolError::new(
                            ToolErrorCode::InvalidArguments,
                            format!(
                                "tool_call connector batch '{name}' is not available in this runtime"
                            ),
                        ),
                    ),
                    Err(message) => self.error_outcome(
                        request.tool,
                        ToolError::invalid_argument(message),
                    ),
                }
            }
            other => self.error_outcome(
                other,
                ToolError::new(
                    ToolErrorCode::UnknownTool,
                    format!("unknown tool '{other}'"),
                ),
            ),
        }
    }

    /// Execute one interactive tool turn on its own explicit deadline. The handler runs on a
    /// detached worker and may park that worker on the session-bound turn executor; the
    /// caller's thread blocks, but no gateway worker is held. A registered interactive tool
    /// without an attached host reports the oracle's unavailable error and never fabricates a
    /// result.
    pub fn dispatch_interactive(&self, request: DispatchRequest<'_>) -> DispatchOutcome {
        match self.prepare(&request, DispatchMode::Interactive) {
            Ok(prepared) => self.run_prepared(prepared, INTERACTIVE_SETTLE_GRACE),
            Err((tool, error)) => self.error_outcome(&tool, error),
        }
    }

    /// Execute a batch of calls with per-call validation, optional pre-execution
    /// authorization, and deterministic result ordering.
    ///
    /// Order contracts:
    /// - every call is validated before any handler runs;
    /// - authorization runs in input order, before the first execution;
    /// - parallel segments run admitted read-only calls concurrently;
    /// - entries are returned in input order no matter which worker finished first.
    ///
    /// Duplicate `(tool, canonical arguments)` pairs after the first are refused
    /// as `duplicate_call` and never reach a handler. `call_id` uniqueness is the
    /// caller's concern: the agent rejects a repeated provider id before this seam.
    pub fn dispatch_batch(
        &self,
        calls: &[BatchCall],
        options: &BatchOptions,
        authorizer: Option<&dyn ToolCallAuthorizer>,
    ) -> Vec<ToolBatchEntry> {
        let mut outcomes: Vec<Option<DispatchOutcome>> = vec![None; calls.len()];

        // 1. Preflight every call. A malformed call is reported without execution.
        let mut seen = BTreeSet::new();
        for (index, call) in calls.iter().enumerate() {
            let key = (call.tool.clone(), canonical_tool_arguments(&call.arguments));
            if !seen.insert(key) {
                outcomes[index] = Some(self.error_outcome(
                    &call.tool,
                    ToolError::new(
                        ToolErrorCode::DuplicateCall,
                        "duplicate tool call; an identical call earlier in this batch already ran",
                    ),
                ));
                continue;
            }
            if let Err(error) = self.preflight(call, options.scope) {
                outcomes[index] = Some(self.error_outcome(&call.tool, error));
            }
        }

        // 2. Stop the whole batch before it starts when cancellation/deadline already fired.
        let cancel = options.cancel.as_ref();
        if cancel.is_some_and(CancelToken::is_cancelled) {
            self.fill_unstarted(&mut outcomes, calls, BatchStop::Cancelled);
            return self.entries(calls, outcomes);
        }
        if options
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.fill_unstarted(&mut outcomes, calls, BatchStop::Deadline);
            return self.entries(calls, outcomes);
        }

        // 3. Authorize valid calls in input order, before the first execution.
        for (index, call) in calls.iter().enumerate() {
            if outcomes[index].is_some() {
                continue;
            }
            if cancel.is_some_and(CancelToken::is_cancelled) {
                self.fill_unstarted(&mut outcomes, calls, BatchStop::Cancelled);
                return self.entries(calls, outcomes);
            }
            let remaining = options
                .deadline
                .map(|deadline| deadline.saturating_duration_since(Instant::now()));
            if remaining.is_some_and(|remaining| remaining.is_zero()) {
                self.fill_unstarted(&mut outcomes, calls, BatchStop::Deadline);
                return self.entries(calls, outcomes);
            }
            let Some(authorizer) = authorizer else {
                continue;
            };
            if let Err(error) = authorizer.authorize(call, remaining, cancel) {
                if error.code == ToolErrorCode::Cancelled {
                    outcomes[index] = Some(self.error_outcome(&call.tool, error));
                    self.fill_unstarted(&mut outcomes, calls, BatchStop::Cancelled);
                    return self.entries(calls, outcomes);
                }
                outcomes[index] = Some(self.error_outcome(&call.tool, error));
            }
        }

        // 4. Execute the calls that survived validation and authorization.
        let pending = (0..calls.len())
            .filter(|index| outcomes[*index].is_none())
            .collect::<Vec<_>>();
        let segments = plan_batch_segments(calls, &pending);
        let mut stop = None;
        let max_workers = options.max_workers.clamp(1, MAX_PARALLEL_TOOL_WORKERS);
        for segment in segments {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                stop = Some(BatchStop::Cancelled);
                break;
            }
            if options
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                stop = Some(BatchStop::Deadline);
                break;
            }
            match segment {
                PlannedSegment::Sequential(indices) => {
                    for index in indices {
                        if cancel.is_some_and(CancelToken::is_cancelled) {
                            stop = Some(BatchStop::Cancelled);
                            break;
                        }
                        if options
                            .deadline
                            .is_some_and(|deadline| Instant::now() >= deadline)
                        {
                            stop = Some(BatchStop::Deadline);
                            break;
                        }
                        let outcome = self.dispatch_one(&calls[index], options);
                        let outcome_stop = batch_stop_for(&outcome, options);
                        outcomes[index] = Some(outcome);
                        if let Some(outcome_stop) = outcome_stop {
                            stop = Some(outcome_stop);
                            break;
                        }
                    }
                }
                PlannedSegment::Parallel(indices) => {
                    for chunk in indices.chunks(max_workers) {
                        let mut chunk_outcomes = Vec::with_capacity(chunk.len());
                        thread::scope(|scope| {
                            let mut workers = Vec::with_capacity(chunk.len());
                            for index in chunk {
                                let call = &calls[*index];
                                workers.push(scope.spawn(move || self.dispatch_one(call, options)));
                            }
                            for worker in workers {
                                chunk_outcomes.push(worker.join().unwrap_or_else(|_| {
                                    self.error_outcome(
                                        "",
                                        ToolError::internal("tool batch worker panicked"),
                                    )
                                }));
                            }
                        });
                        let mut chunk_stop = None;
                        for (index, outcome) in chunk.iter().zip(chunk_outcomes) {
                            let outcome_stop = batch_stop_for(&outcome, options);
                            outcomes[*index] = Some(outcome);
                            chunk_stop = chunk_stop.or(outcome_stop);
                        }
                        if chunk_stop.is_some() {
                            stop = chunk_stop;
                            break;
                        }
                    }
                }
            }
            if stop.is_some() {
                break;
            }
        }

        if let Some(stop) = stop {
            self.fill_unstarted(&mut outcomes, calls, stop);
        }
        self.entries(calls, outcomes)
    }

    fn preflight(&self, call: &BatchCall, scope: Scope) -> Result<(), ToolError> {
        if let Some(state) = &self.deferred {
            if is_bridge_tool(&call.tool) {
                let args = self.bridge_arguments(&call.tool, &call.arguments)?;
                if call.tool == TOOL_CALL_NAME {
                    let session_names: BTreeSet<&str> =
                        state.full_names.iter().map(String::as_str).collect();
                    resolve_underlying_call(&args, Some(&session_names), &state.config)
                        .map_err(ToolError::invalid_argument)?;
                }
                return Ok(());
            }
        }
        let mode = match self.registry.get(&call.tool) {
            Some(tool) if tool.is_interactive() => DispatchMode::Interactive,
            _ => DispatchMode::Synchronous,
        };
        let request = DispatchRequest::new(&call.tool, &call.arguments).scope(scope);
        self.prepare(&request, mode)
            .map(|_| ())
            .map_err(|(_, error)| error)
    }

    fn dispatch_one(&self, call: &BatchCall, options: &BatchOptions) -> DispatchOutcome {
        let mut request = DispatchRequest::new(&call.tool, &call.arguments).scope(options.scope);
        if let Some(session) = &options.session {
            request = request.session(session.clone());
        }
        if let Some(cancel) = &options.cancel {
            request = request.cancel(cancel.clone());
        }
        if let Some(deadline) = options.deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let timeout = options
                .timeout
                .map_or(remaining, |configured| configured.min(remaining));
            request = request.timeout(timeout);
        } else if let Some(timeout) = options.timeout {
            request = request.timeout(timeout);
        }
        if self.is_interactive_tool(&call.tool) {
            self.dispatch_interactive(request)
        } else {
            self.dispatch(request)
        }
    }

    fn fill_unstarted(
        &self,
        outcomes: &mut [Option<DispatchOutcome>],
        calls: &[BatchCall],
        stop: BatchStop,
    ) {
        for (index, call) in calls.iter().enumerate() {
            if outcomes[index].is_none() {
                outcomes[index] = Some(self.unstarted_outcome(&call.tool, stop));
            }
        }
    }

    fn unstarted_outcome(&self, tool: &str, stop: BatchStop) -> DispatchOutcome {
        let (code, message) = match stop {
            BatchStop::Cancelled => (
                ToolErrorCode::Cancelled,
                "tool not executed: the batch was cancelled before this call started",
            ),
            BatchStop::Deadline => (
                ToolErrorCode::Timeout,
                "tool not executed: the turn deadline expired before this call started",
            ),
        };
        self.error_outcome(tool, ToolError::new(code, message))
    }

    fn entries(
        &self,
        calls: &[BatchCall],
        outcomes: Vec<Option<DispatchOutcome>>,
    ) -> Vec<ToolBatchEntry> {
        calls
            .iter()
            .zip(outcomes)
            .map(|(call, outcome)| ToolBatchEntry {
                call_id: call.call_id.clone(),
                outcome: outcome.unwrap_or_else(|| {
                    self.error_outcome(
                        &call.tool,
                        ToolError::internal("tool batch ended without a result"),
                    )
                }),
            })
            .collect()
    }

    fn prepare(
        &self,
        request: &DispatchRequest<'_>,
        mode: DispatchMode,
    ) -> Result<PreparedDispatch, (String, ToolError)> {
        if request
            .cancel
            .as_ref()
            .is_some_and(CancelToken::is_cancelled)
        {
            return Err((
                request.tool.to_owned(),
                ToolError::new(ToolErrorCode::Cancelled, "tool execution was cancelled"),
            ));
        }
        let Some(tool) = self.registry.get(request.tool) else {
            let error = if oracle_tool(request.tool).is_some() {
                ToolError::new(
                    ToolErrorCode::NotImplemented,
                    format!(
                        "tool '{}' is catalogued but not implemented in this runtime lane",
                        request.tool
                    ),
                )
            } else {
                ToolError::new(
                    ToolErrorCode::UnknownTool,
                    format!("unknown tool '{}'", request.tool),
                )
            };
            return Err((request.tool.to_owned(), error));
        };
        let tool_name = tool.name().to_owned();
        if tool.is_interactive() != matches!(mode, DispatchMode::Interactive) {
            let message = if tool.is_interactive() {
                "interactive tool requires the asynchronous turn executor"
            } else {
                "tool is not an interactive turn"
            };
            return Err((
                tool_name,
                ToolError::new(ToolErrorCode::NotImplemented, message),
            ));
        }
        if !tool.supports_scope(request.scope) {
            return Err((
                tool_name,
                ToolError::new(
                    ToolErrorCode::UnauthorizedScope,
                    format!(
                        "tool '{}' is not available in {} scope",
                        tool.name(),
                        request.scope.as_str()
                    ),
                ),
            ));
        }
        if request.arguments.len() > self.limits.max_argument_bytes {
            return Err((
                tool_name,
                ToolError::new(
                    ToolErrorCode::ArgumentLimit,
                    format!(
                        "tool '{}' arguments exceed the {} byte limit",
                        tool.name(),
                        self.limits.max_argument_bytes
                    ),
                ),
            ));
        }
        let mut arguments = match serde_json::from_str::<Map<String, Value>>(request.arguments) {
            Ok(arguments) => arguments,
            Err(_) => {
                return Err((
                    tool_name,
                    ToolError::new(
                        ToolErrorCode::InvalidArguments,
                        format!(
                            "tool '{}' arguments must be a valid JSON object; the tool was not executed",
                            tool.name()
                        ),
                    ),
                ));
            }
        };
        if let Some(home) = self.profile_home.as_ref() {
            if let Err(message) = crate::secure_input::intercept_arguments(
                &tool_name,
                &mut arguments,
                &home.home,
                request.session.as_deref(),
            ) {
                return Err((
                    tool_name,
                    ToolError::new(ToolErrorCode::HandlerError, message),
                ));
            }
        }
        if let Err(error) = tool.schema.validate(&arguments) {
            return Err((
                tool_name,
                ToolError::new(
                    error.code,
                    format!("tool '{}': {}", tool.name(), error.message),
                ),
            ));
        }
        let cancel = request.cancel.clone().unwrap_or_default();
        if cancel.is_cancelled() {
            return Err((
                tool_name,
                ToolError::new(ToolErrorCode::Cancelled, "tool execution was cancelled"),
            ));
        }
        let timeout = match mode {
            DispatchMode::Synchronous => self.limits.effective_timeout_with_ceiling(
                request.timeout.or(tool.timeout),
                tool.timeout_ceiling,
            ),
            DispatchMode::Interactive => interactive_timeout(request.timeout),
        };
        let context = ToolContext {
            cancel: cancel.clone(),
            deadline: Instant::now() + timeout,
            max_result_bytes: self.limits.max_result_bytes,
            profile_home: self.profile_home.clone(),
            owner_id: self.owner.id().to_owned(),
            background_processes: self.background_processes,
            interactive: match mode {
                DispatchMode::Synchronous => None,
                DispatchMode::Interactive => self.interactive.clone(),
            },
            session: request.session.clone(),
        };
        Ok(PreparedDispatch {
            tool: tool_name,
            handler: Arc::clone(&tool.handler),
            arguments: Value::Object(arguments),
            timeout,
            cancel,
            context,
            cleanup_join: tool.cleanup_join,
        })
    }

    fn run_prepared(&self, prepared: PreparedDispatch, grace: Duration) -> DispatchOutcome {
        let PreparedDispatch {
            tool,
            handler,
            arguments,
            timeout,
            cancel,
            context,
            cleanup_join,
        } = prepared;
        let worker_context = context.clone();
        let (sender, receiver) = mpsc::channel::<Result<Value, ToolError>>();
        let worker = match thread::Builder::new()
            .name("hermes-tool-dispatch".to_owned())
            .spawn(move || {
                let result =
                    catch_unwind(AssertUnwindSafe(|| handler(&worker_context, &arguments)));
                let normalized = match result {
                    Ok(result) => result,
                    Err(_) => Err(ToolError::internal("tool handler panicked")),
                };
                let _ = sender.send(normalized);
            }) {
            Ok(worker) => worker,
            Err(_) => {
                return self.error_outcome(
                    &tool,
                    ToolError::internal("could not start tool execution worker"),
                )
            }
        };
        let hard_deadline = context
            .deadline
            .checked_add(grace)
            .unwrap_or(context.deadline);
        let mut outcome = loop {
            if cancel.is_cancelled() {
                context.cancel.cancel();
                break self.error_outcome(
                    &tool,
                    ToolError::new(ToolErrorCode::Cancelled, "tool execution was cancelled"),
                );
            }
            let now = Instant::now();
            if now >= hard_deadline {
                context.cancel.cancel();
                break self.error_outcome(
                    &tool,
                    ToolError::new(
                        ToolErrorCode::Timeout,
                        format!("tool exceeded its {} ms deadline", timeout.as_millis()),
                    ),
                );
            }
            let slice = hard_deadline
                .saturating_duration_since(now)
                .min(POLL_INTERVAL);
            match receiver.recv_timeout(slice) {
                Ok(Ok(value)) => break self.success_outcome(&tool, &value),
                Ok(Err(error)) => break self.error_outcome(&tool, error),
                Err(RecvTimeoutError::Disconnected) => {
                    break self.error_outcome(
                        &tool,
                        ToolError::internal("tool worker ended without a result"),
                    );
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
        };
        if let Some(home) = context.profile_home.as_ref() {
            let clean = crate::secure_input::scrub_text(&home.home, &outcome.content, None);
            if clean != outcome.content {
                outcome.content = clean;
                outcome.redacted = true;
            }
        }
        if cleanup_join {
            // The handler contract for these tools is deadline-unwindable:
            // every wait polls the shared cancellation token/remaining
            // deadline and capture pipes are nonblocking. Joining here keeps
            // the sandbox child, RPC dirs, and pipes from outliving the tool
            // deadline on a detached worker.
            let _ = worker.join();
        }
        outcome
    }

    fn success_outcome(&self, tool: &str, value: &Value) -> DispatchOutcome {
        let raw = match serde_json::to_string(value) {
            Ok(raw) => raw,
            Err(_) => {
                return self.error_outcome(
                    tool,
                    ToolError::internal("tool result could not be serialized"),
                );
            }
        };
        let (redacted_content, redacted) = redact_text(&raw, &self.secret_values);
        let (content, truncated) = truncate_result(redacted_content, self.limits.max_result_bytes);
        let (tool, label_redacted) = self.safe_label(tool);
        DispatchOutcome {
            tool,
            status: DispatchStatus::Ok,
            code: None,
            content,
            truncated,
            redacted: redacted || label_redacted,
        }
    }

    fn error_outcome(&self, tool: &str, error: ToolError) -> DispatchOutcome {
        let (message, redacted) = redact_text(&error.message, &self.secret_values);
        let message = bound_text(message, MAX_ERROR_BYTES);
        let payload = json!({
            "error": message,
            "code": error.code.as_str(),
        });
        let raw = serde_json::to_string(&payload).unwrap_or_else(|_| {
            "{\"error\":\"internal encoding failure\",\"code\":\"internal\"}".to_owned()
        });
        let (content, truncated) = truncate_result(raw, self.limits.max_result_bytes);
        let (tool, label_redacted) = self.safe_label(tool);
        DispatchOutcome {
            tool,
            status: dispatch_status(error.code),
            code: Some(error.code),
            content,
            truncated,
            redacted: redacted || label_redacted,
        }
    }

    fn safe_label(&self, label: &str) -> (String, bool) {
        let (redacted, changed) = redact_text(label, &self.secret_values);
        (truncate_label(redacted, MAX_TOOL_NAME_BYTES), changed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BatchStop {
    Cancelled,
    Deadline,
}

fn batch_stop_for(outcome: &DispatchOutcome, options: &BatchOptions) -> Option<BatchStop> {
    match outcome.status {
        DispatchStatus::Cancelled => Some(BatchStop::Cancelled),
        DispatchStatus::Timeout
            if options
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline) =>
        {
            Some(BatchStop::Deadline)
        }
        _ => None,
    }
}

#[derive(Debug)]
enum PlannedSegment {
    Parallel(Vec<usize>),
    Sequential(Vec<usize>),
}

/// Split the executable calls into ordered parallel and sequential segments.
///
/// Call order is preserved: a later call never crosses an earlier barrier. The
/// admission mirrors the oracle planner: explicit never-parallel tools, calls
/// with unparseable arguments, and anything not read-only start a sequential
/// segment. Filesystem readers may share a subtree; any overlap involving a
/// writer closes the parallel run.
fn plan_batch_segments(calls: &[BatchCall], pending: &[usize]) -> Vec<PlannedSegment> {
    let mut segments = Vec::new();
    let mut current = Vec::new();
    let mut reserved: Vec<(PathBuf, bool)> = Vec::new();

    fn close_parallel(
        segments: &mut Vec<PlannedSegment>,
        current: &mut Vec<usize>,
        reserved: &mut Vec<(PathBuf, bool)>,
    ) {
        if current.len() >= 2 {
            segments.push(PlannedSegment::Parallel(std::mem::take(current)));
        } else if let Some(index) = current.pop() {
            extend_sequential(segments, vec![index]);
        }
        reserved.clear();
    }

    fn extend_sequential(segments: &mut Vec<PlannedSegment>, mut calls: Vec<usize>) {
        if let Some(PlannedSegment::Sequential(existing)) = segments.last_mut() {
            existing.append(&mut calls);
        } else {
            segments.push(PlannedSegment::Sequential(calls));
        }
    }

    for index in pending {
        let Some((paths, is_writer)) = parallel_admission(&calls[*index]) else {
            close_parallel(&mut segments, &mut current, &mut reserved);
            extend_sequential(&mut segments, vec![*index]);
            continue;
        };
        let conflicts = paths.iter().any(|path| {
            reserved.iter().any(|(existing, existing_writer)| {
                (is_writer || *existing_writer) && paths_overlap(path, existing)
            })
        });
        if conflicts {
            close_parallel(&mut segments, &mut current, &mut reserved);
        }
        reserved.extend(paths.into_iter().map(|path| (path, is_writer)));
        current.push(*index);
    }
    close_parallel(&mut segments, &mut current, &mut reserved);
    segments
}

/// `None` means sequential barrier; otherwise the reserved paths and whether
/// this call writes them.
fn parallel_admission(call: &BatchCall) -> Option<(Vec<PathBuf>, bool)> {
    if NEVER_PARALLEL_TOOLS.contains(&call.tool.as_str()) {
        return None;
    }
    let arguments = serde_json::from_str::<Value>(&call.arguments).ok()?;
    let object = arguments.as_object()?;
    let is_writer = PATH_SCOPED_WRITERS.contains(&call.tool.as_str());
    if is_writer || PATH_SCOPED_READERS.contains(&call.tool.as_str()) {
        let mut paths = Vec::new();
        let raw = object
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_else(|| if call.tool == "search_files" { "." } else { "" });
        if !raw.trim().is_empty() {
            if let Some(path) = canonical_scope_path(raw) {
                paths.push(path);
            }
        }
        return if paths.is_empty() {
            None
        } else {
            Some((paths, is_writer))
        };
    }
    if PARALLEL_SAFE_TOOLS.contains(&call.tool.as_str()) {
        return Some((Vec::new(), false));
    }
    None
}

fn canonical_scope_path(raw: &str) -> Option<PathBuf> {
    let path = Path::new(raw);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    Some(normalized)
}

fn paths_overlap(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

fn dispatch_status(code: ToolErrorCode) -> DispatchStatus {
    match code {
        ToolErrorCode::Cancelled => DispatchStatus::Cancelled,
        ToolErrorCode::Timeout => DispatchStatus::Timeout,
        ToolErrorCode::HandlerError | ToolErrorCode::Internal => DispatchStatus::Failed,
        _ => DispatchStatus::Rejected,
    }
}

// ── Production probe registry ───────────────────────────────────────────────

/// Build the deterministic production registry without wrapping it in a runtime.
///
/// The six `port_probe_*` tools are synthetic runtime witnesses. `todo_list`
/// and the four file tools are oracle-named tools with real offline
/// handlers. The file tools' workspace root is resolved from
/// `HERMES_WORKSPACE` when set and non-empty, otherwise the process
/// working directory (canonicalized); with no usable root they fail closed.
/// The web lane ([`web`]) is configured from the environment (`SEARXNG_URL`,
/// `JINA_READER_URL`, `JINA_API_KEY`) at registration time.
pub fn production_registry() -> ToolRegistry {
    production_registry_with_root_and_web(
        filesystem::resolve_production_root(),
        WebProviderConfig::from_env(),
    )
}

/// Production registry with the file tools confined to `root` (`None`
/// registers them fail-closed with no workspace root) and the web lane
/// configured from the environment.
pub fn production_registry_with_root(root: Option<PathBuf>) -> ToolRegistry {
    production_registry_with_root_and_web(root, WebProviderConfig::from_env())
}

/// Production registry with the file tools confined to `root`.
pub fn production_registry_with_workspace(root: impl Into<PathBuf>) -> ToolRegistry {
    production_registry_with_root(Some(root.into()))
}

/// Build the production registry with an explicit web-provider configuration
/// and an explicit filesystem workspace root. Deterministic tests use this
/// to point the web lane at loopback fixtures (see
/// [`WebProviderConfig::for_fixtures`]) and the file tools at temp roots
/// without mutating process environment.
pub fn production_registry_with_root_and_web(
    root: Option<PathBuf>,
    web_config: WebProviderConfig,
) -> ToolRegistry {
    production_registry_with_root_and_web_and_desktop(
        root,
        web_config,
        DesktopBridgeConfig::from_env(),
    )
}

/// Build the production registry with explicit filesystem, web, and
/// desktop-bridge configurations. A profile-bound runtime supplies a
/// desktop config rooted at `<profile>/desktop-bridge`; the env-resolved
/// constructor above is used for standalone registries.
pub fn production_registry_with_root_and_web_and_desktop(
    root: Option<PathBuf>,
    web_config: WebProviderConfig,
    desktop_config: DesktopBridgeConfig,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    register_probe_tools(&mut registry).expect("built-in probe registrations are valid");
    todo::register_todo_tool(&mut registry).expect("todo_list registration is valid");
    filesystem::register_filesystem_tools(&mut registry, root)
        .expect("filesystem tool registrations are valid");
    process::register_process_tool(&mut registry).expect("process_manage registration is valid");
    process::register_terminal_tool(&mut registry).expect("terminal registration is valid");
    web::register_web_tools(&mut registry, web_config).expect("web tool registrations are valid");
    cron::register_cronjob_tool(&mut registry).expect("cronjob_manage registration is valid");
    onboarding::register_setup_beat_tool(&mut registry).expect("setup_beat registration is valid");
    memory::register_memory_tool(&mut registry).expect("memory tool registration is valid");
    skills::register_skills_tools(&mut registry).expect("skills tool registrations are valid");
    desktop_bridge::register_desktop_tools(&mut registry, &desktop_config)
        .expect("desktop-bridge tool registrations are valid");
    a2a::register_a2a_tools(&mut registry).expect("a2a tool registrations are valid");
    browser::register_browser_tools(&mut registry).expect("browser tool registrations are valid");
    connectors::register_connector_tools(&mut registry)
        .expect("connector tool registrations are valid");
    discord::register_discord_tools(&mut registry).expect("discord tool registrations are valid");
    delegate::register_delegate_tool(&mut registry).expect("delegate_task registration is valid");
    project::register_project_tool(&mut registry).expect("desktop_project registration is valid");
    react::register_react_tool(&mut registry).expect("react_to_message registration is valid");
    kanban::register_kanban_tools(&mut registry).expect("kanban tool registrations are valid");
    session_search::register_session_search_tool(&mut registry)
        .expect("session_search registration is valid");
    mobile::register_mobile_tools(&mut registry)
        .expect("mobile device tool registrations are valid");
    media::register_media_tools(&mut registry).expect("media tool registrations are valid");
    registry
}

/// Build the production registry with an explicit web-provider configuration
/// and the default filesystem workspace root.
pub fn production_registry_with_web_config(config: WebProviderConfig) -> ToolRegistry {
    production_registry_with_root_and_web(filesystem::resolve_production_root(), config)
}

/// Build the complete tool surface for one gateway-owned provider turn from the
/// session capabilities negotiated at `session.create`.
///
/// The capability list is the whole surface: nothing from
/// [`production_registry`] is registered implicitly, so a `clarify`-only
/// session exposes exactly the `clarify` definition and a `code_execution`
/// session exposes exactly `execute_code`. An unknown capability fails closed.
/// This constructor never reads the web/filesystem/process registry
/// environment or a credential-bearing variable, so no ambient `SEARXNG_URL`,
/// `JINA_READER_URL`, or `JINA_API_KEY` is loaded for a capability turn. The
/// code capability reads only its explicit non-secret `HERMES_EXECUTE_CODE_*`
/// path seams.
fn toolset_allows_tool(toolset: &str, name: &str) -> bool {
    let prefix = |values: &[&str]| values.iter().any(|value| name.starts_with(value));
    match toolset {
        "web" => matches!(
            name,
            "web_search" | "web_extract" | "web_fetch" | "web_crawl"
        ),
        "terminal" | "shell" => matches!(name, "terminal" | "process" | "execute_code"),
        "files" | "file" | "fs" => matches!(
            name,
            "read_file" | "write_file" | "patch" | "search_files" | "list_dir" | "apply_patch"
        ),
        "browser" => prefix(&["browser"]),
        "memory" => name == "memory",
        "session_search" => name == "session_search",
        "skills" | "skill" => matches!(name, "skills_list" | "skill_view" | "skill_manage"),
        "todo" | "planning" => matches!(name, "todo_list" | "todo"),
        "delegate" | "delegation" | "agents" => matches!(name, "delegate_task" | "agents"),
        "code_execution" => name == "execute_code",
        "vision" => name == "vision_analyze",
        "video" => name == "video_analyze",
        "image_gen" => name == "image_generate",
        "video_gen" => name == "video_generate",
        "x_search" => name == "x_search",
        "tts" => name == "text_to_speech",
        "stt" => false,
        "kanban" => prefix(&["kanban_"]),
        "context_engine" => false,
        "connections" => name == "manage_connections",
        "clarify" => name == "clarify",
        "cronjob" => name == "cronjob_manage",
        "mcp" => prefix(&["mcp_"]),
        "secure_input" | "secure-input" => matches!(name, "request_secret" | "list_secrets"),
        "computer-use" | "computer_use" => prefix(&["computer_use"]),
        other if other.starts_with("mcp-") => {
            let server = &other[4..];
            let prefix = format!("mcp__{}__", crate::mcp_runtime::sanitize_component(server));
            let legacy = format!("mcp_{}_", crate::mcp_runtime::sanitize_component(server));
            name.starts_with(&prefix) || name.starts_with(&legacy)
        }
        other => name == other || name.starts_with(other),
    }
}

/// Apply persisted `platform_toolsets.cli` (configurator selection) and
/// `agent.disabled_toolsets` to a production registry. Absent/empty platform
/// selection keeps the existing default production surface; an explicitly
/// saved list restricts to its toolsets.
fn apply_profile_toolset_config(registry: &mut ToolRegistry, home: &crate::home::ProfileHome) {
    let config = crate::web_common::config_file(home);
    let disabled = config
        .get("agent")
        .and_then(|agent| agent.get("disabled_toolsets"))
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(Value::as_str)
                .map(|value| value.to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let platform = config
        .get("platform_toolsets")
        .and_then(|value| value.get("cli"))
        .and_then(Value::as_array);
    if let Some(selected) = platform {
        if !selected.is_empty() {
            let tokens = selected
                .iter()
                .filter_map(Value::as_str)
                .map(|value| value.to_ascii_lowercase())
                .collect::<Vec<_>>();
            let all = tokens
                .iter()
                .any(|value| value == "*" || value == "all" || value == "hermes-cli");
            if !all {
                let known = crate::toolset_catalog::builtin_names();
                registry.retain(|name| {
                    if name.starts_with("mcp__") {
                        return true;
                    }
                    if !known
                        .iter()
                        .any(|toolset| toolset_allows_tool(toolset, name))
                    {
                        // Tools outside the configurable groups (desktop UI,
                        // plugins, provider lanes) are not removed by a builtin
                        // selection; `agent.disabled_toolsets` still applies.
                        return true;
                    }
                    tokens
                        .iter()
                        .any(|toolset| toolset_allows_tool(toolset, name))
                });
            }
        }
    }
    if !disabled.is_empty() {
        let tokens = disabled
            .into_iter()
            .map(|value| value.to_ascii_lowercase())
            .collect::<Vec<_>>();
        registry.retain(|name| {
            !tokens
                .iter()
                .any(|toolset| toolset_allows_tool(toolset, name))
        });
    }
}

pub fn gateway_registry_for_toolsets(toolsets: &[String]) -> Result<ToolRegistry, RegistryError> {
    gateway_registry_for_toolsets_with_code_config(toolsets, CodeExecutionConfig::from_env())
}

/// [`gateway_registry_for_toolsets`] with an explicit execute_code
/// configuration. Deterministic tests use this instead of mutating process
/// environment.
pub fn gateway_registry_for_toolsets_with_code_config(
    toolsets: &[String],
    code_config: CodeExecutionConfig,
) -> Result<ToolRegistry, RegistryError> {
    let mut registry = ToolRegistry::new();
    for toolset in toolsets {
        if toolset == CLARIFY_TOOLSET {
            register_clarify_tool(&mut registry)?;
        } else if toolset == CODE_EXECUTION_TOOLSET {
            register_code_execution_tool(&mut registry, code_config.clone())?;
        } else if toolset == SECURE_INPUT_TOOLSET {
            crate::secure_input::register_interactive_tools(&mut registry)?;
        } else {
            return Err(RegistryError::UnsupportedToolset(toolset.clone()));
        }
    }
    Ok(registry)
}

/// Register the pinned `clarify` tool as an interactive turn. It is deliberately not part of
/// [`production_registry`]: a caller must attach a session-bound
/// [`crate::turns::InteractiveToolHost`] and dispatch it through
/// [`ToolRuntime::dispatch_interactive`]. Without that host the handler reports the oracle's
/// `Clarify tool is not available in this execution context.` and never synthesizes answers.
pub fn register_clarify_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let schema = ToolSchema::new()
        .property(
            "questions",
            PropertySchema::object_array(
                vec![
                    ObjectProperty::new("question", PropertySchema::plain_string()),
                    ObjectProperty::new("choices", PropertySchema::string_array(4, 8000)),
                    ObjectProperty::new("multi_select", PropertySchema::boolean()),
                ],
                &["question"],
            ),
        )
        .require("questions");
    registry.register_interactive_with_definition(
        "clarify",
        crate::clarify::description(),
        schema,
        &[Scope::Local],
        crate::clarify::definition(),
        clarify_handler,
    )
}

fn clarify_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let normalized = crate::clarify::normalize_arguments(arguments)
        .map_err(|error| ToolError::invalid_argument(error.message()))?;
    let host = context
        .interactive()
        .ok_or_else(|| ToolError::handler(crate::clarify::UNAVAILABLE))?;
    let timeout = context.remaining();
    if timeout.is_zero() {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "clarify turn has no remaining deadline",
        ));
    }
    let cancel = context.cancel_token();
    let (shown, ask) = host
        .ask_clarify(&normalized, timeout, Some(&cancel))
        .map_err(|error| ToolError::handler(error.to_string()))?;
    let reply = match ask {
        ClarifyAsk::Settled(ControlOutcome::ClarifyAnswered { answers }) => {
            json!({"answers": answers, "outcome": "submitted"})
        }
        ClarifyAsk::Settled(ControlOutcome::Expired) | ClarifyAsk::TimedOut => {
            json!({"answers": {}, "outcome": "timed_out"})
        }
        ClarifyAsk::Settled(ControlOutcome::Cancelled { .. }) | ClarifyAsk::Cancelled(_) => {
            json!({"answers": {}, "outcome": "cancelled"})
        }
        ClarifyAsk::Unavailable => json!({"answers": {}, "outcome": "undelivered"}),
        ClarifyAsk::Settled(_) => {
            return Err(ToolError::handler(
                "clarify control settled with a non-clarify outcome",
            ))
        }
    };
    let result = crate::clarify::result_with_shown(&normalized, &shown, &reply)
        .map_err(|error| ToolError::handler(error.message()))?;
    serde_json::from_str(&result)
        .map_err(|_| ToolError::internal("clarify result could not be encoded"))
}

/// Conservative display redactor for interactive prompts. It masks high-signal token shapes
/// and Bearer values; the full oracle `agent.redact` prose sanitizer is not ported, so a
/// surface that needs it must supply its own [`crate::turns::DisplayRedactor`].
pub fn redact_display(text: &str) -> String {
    redact_token_shapes(text).0
}
fn register_probe_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let echo_schema = ToolSchema::new()
        .property("message", PropertySchema::string(0, 4096))
        .property("uppercase", PropertySchema::boolean())
        .require("message");
    registry.register(
        "port_probe_echo",
        "Echo a message. Deterministic local probe with no external effects.",
        echo_schema,
        &[Scope::Local, Scope::Hosted],
        probe_echo,
    )?;

    let secret_schema = ToolSchema::new()
        .property("token", PropertySchema::string(0, 256))
        .require("token");
    registry.register(
        "port_probe_secret",
        "Return a caller token and a fixed fake key for redaction checks. Local scope only.",
        secret_schema,
        &[Scope::Local],
        probe_secret,
    )?;

    let slow_schema = ToolSchema::new()
        .property("millis", PropertySchema::integer(0, 5000))
        .require("millis");
    registry.register(
        "port_probe_slow",
        "Sleep cooperatively for cancellation and deadline checks. No external effects.",
        slow_schema,
        &[Scope::Local, Scope::Hosted],
        probe_slow,
    )?;

    registry.register(
        "port_probe_panic",
        "Panic deliberately. Verifies that handler panics are contained by dispatch.",
        ToolSchema::new(),
        &[Scope::Local, Scope::Hosted],
        probe_panic,
    )?;

    registry.register(
        "port_probe_fail",
        "Return a fixed handler error containing a fake key for redaction checks.",
        ToolSchema::new(),
        &[Scope::Local, Scope::Hosted],
        probe_fail,
    )?;

    let big_schema = ToolSchema::new()
        .property("size", PropertySchema::integer(1, 100_000))
        .require("size");
    registry.register(
        "port_probe_big",
        "Return a deterministic oversized payload for result-cap checks.",
        big_schema,
        &[Scope::Local, Scope::Hosted],
        probe_big,
    )?;

    Ok(())
}

fn probe_echo(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let message = arguments
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let text = if arguments
        .get("uppercase")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        message.to_uppercase()
    } else {
        message.to_owned()
    };
    Ok(json!({"echo": text}))
}

fn probe_secret(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let token = arguments
        .get("token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok(json!({
        "token": token,
        "fixture": "sk-probe-000000000000000000000000",
    }))
}

fn probe_slow(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let millis = arguments
        .get("millis")
        .and_then(Value::as_u64)
        .unwrap_or_default();
    context.interruptible_sleep(Duration::from_millis(millis))?;
    Ok(json!({"slept_ms": millis}))
}

fn probe_panic(_context: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    panic!("port_probe_panic executed");
}

fn probe_fail(_context: &ToolContext, _arguments: &Value) -> Result<Value, ToolError> {
    Err(ToolError::handler(
        "synthetic handler failure: sk-fail-000000000000000000000000",
    ))
}

fn probe_big(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let size = arguments
        .get("size")
        .and_then(Value::as_u64)
        .unwrap_or_default() as usize;
    Ok(json!({
        "payload": "x".repeat(size),
        "fixture": "sk-big-000000000000000000000000",
    }))
}

// ── Bounded text pipeline ───────────────────────────────────────────────────

/// Redact configured exact values first, then high-signal token shapes. The
/// bounded head-only truncation runs after this pass so a cut cannot expose a
/// value the scrubber would otherwise have matched whole.
fn redact_text(input: &str, secrets: &[String]) -> (String, bool) {
    let mut text = input.to_owned();
    let mut redacted = false;
    let mut ordered = secrets
        .iter()
        .filter(|value| !value.is_empty() && value.as_str() != REDACTED_VALUE)
        .collect::<Vec<_>>();
    ordered.sort_by_key(|value| Reverse(value.len()));
    for secret in ordered {
        if text.contains(secret.as_str()) {
            text = text.replace(secret.as_str(), REDACTED_VALUE);
            redacted = true;
        }
    }
    let (shaped, shaped_redacted) = redact_token_shapes(&text);
    (shaped, redacted || shaped_redacted)
}

fn redact_token_shapes(input: &str) -> (String, bool) {
    let bytes = input.as_bytes();
    let mut output = String::with_capacity(input.len());
    let mut redacted = false;
    let mut index = 0;
    while index < input.len() {
        let rest = &input[index..];
        if rest.len() >= 7 && rest.as_bytes()[..7].eq_ignore_ascii_case(b"bearer ") {
            let token_start = index + 7;
            let token_end = token_end(bytes, token_start);
            if token_end.saturating_sub(token_start) >= MIN_SECRET_CHARS {
                output.push_str(&input[index..token_start]);
                output.push_str(REDACTED_VALUE);
                index = token_end;
                redacted = true;
                continue;
            }
        }
        let mut prefixed = false;
        for prefix in ["sk-", "ghp_", "xoxb-", "AKIA"] {
            if rest.starts_with(prefix) {
                let token_end = token_end(bytes, index + prefix.len());
                if token_end.saturating_sub(index + prefix.len()) >= MIN_SECRET_CHARS {
                    output.push_str(REDACTED_VALUE);
                    index = token_end;
                    redacted = true;
                    prefixed = true;
                    break;
                }
            }
        }
        if prefixed {
            continue;
        }
        let character = rest.chars().next().expect("rest is non-empty");
        output.push(character);
        index += character.len_utf8();
    }
    (output, redacted)
}

fn token_end(bytes: &[u8], start: usize) -> usize {
    let mut end = start;
    while end < bytes.len() && is_token_byte(bytes[end]) {
        end += 1;
    }
    end
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric()
        || matches!(byte, b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=' | b':')
}

fn bound_text(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str("... [truncated]");
    text
}

fn truncate_label(mut text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text
}

fn truncate_result(mut text: String, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text, false);
    }
    let mut end = limit.saturating_sub(TRUNCATION_MARKER.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.truncate(end);
    text.push_str(TRUNCATION_MARKER);
    (text, true)
}
