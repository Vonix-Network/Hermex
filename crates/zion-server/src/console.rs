//! The console API: typed request/response contracts for every panel.
//!
//! One rule decides what is allowed in here: **a field is present only when the
//! server produced it.** Where the answer is unknown the field is `null` with a
//! sibling `*_reason`, or the whole endpoint answers with the error envelope. A
//! plausible default is worse than an explicit gap, because the UI cannot tell
//! the difference and the operator will trust it.
//!
//! Route table (all under the server's auth + rate limit):
//!
//! | method | path | body |
//! |---|---|---|
//! | GET | `/api/overview` | — |
//! | GET | `/api/sessions` | — |
//! | POST | `/api/session/new` | — |
//! | POST | `/api/session/clear` | `{session_id}` |
//! | POST | `/api/session/rename` | `{session_id, name}` |
//! | POST | `/api/session/pin` | `{session_id, pinned}` |
//! | POST | `/api/session/tags` | `{session_id, add[], remove[]}` |
//! | GET | `/api/tags` | — |
//! | POST | `/api/tags/create` | `{name, color}` |
//! | POST | `/api/tags/update` | `{id, name?, color?}` |
//! | POST | `/api/tags/delete` | `{id}` |
//! | GET | `/api/tools` | — |
//! | GET | `/api/approvals` | — |
//! | POST | `/api/approvals/request` | `{path, content, overwrite?, session_id?}` |
//! | POST | `/api/approvals/resolve` | `{request_id, choice, session_id?}` |
//! | GET | `/api/audit?limit=` | — |
//! | POST | `/api/command/check` | `{command}` |
//! | GET | `/api/workspace/tree?path=` | — |
//! | GET | `/api/workspace/file?path=` | — |
//! | POST | `/api/workspace/search` | `{path, query, limit?}` |
//! | GET | `/api/harness` | — |
//! | GET | `/api/harness/library` | — |
//! | GET | `/api/models` | — |
//! | GET | `/api/config` | — |
//! | GET | `/api/diagnostics` | — |
//! | GET | `/api/agents` | — |
//! | GET | `/api/vision` | — |
//! | GET | `/api/missions` | — |
//!
//! Every route answers with either its documented body or
//! `{"error": "<message>", "code": "<machine_code>"}`. Nothing answers 200 with an
//! empty object.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use zion_core::tool_contract::ToolDefinition;

use crate::approvals::{AuditEntry, PendingEffect};
use crate::config::ServerRuntimeConfig;
use crate::diagnostics::{self, Counters, EventLog};
use crate::harness_state;
use crate::redact;
use crate::sessions::{
    now_s, SessionMeta, Sessions, Tag, ToolEvent, TurnTelemetry, MAX_SESSION_NAME_CHARS,
    MAX_TAGS_PER_SESSION, TAG_COLORS,
};

/// A visible error. Serialised as `{"error", "code", "reason"}` so the UI can
/// branch on `code` and show `error` verbatim.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ErrorBody {
    pub error: String,
    pub code: String,
    /// Optional extra line for a refusal that has a policy reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl ErrorBody {
    pub fn new(code: impl Into<String>, error: impl Into<String>) -> Self {
        Self {
            error: error.into(),
            code: code.into(),
            reason: None,
        }
    }

    pub fn with_reason(mut self, reason: impl Into<String>) -> Self {
        self.reason = Some(redact::preview(&reason.into(), 400));
        self
    }
}

// ============================================================================
// Overview
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct OverviewBody {
    /// Whether the server is answering at all. Always true when this body is sent.
    pub live: bool,
    pub uptime_s: u64,
    pub build: diagnostics::BuildIdentity,
    pub route: RouteView,
    /// Which lanes are wired on this process. Read from the same flags the routes
    /// branch on, so the overview cannot advertise a panel that will 404.
    pub capabilities: CapabilityView,
    pub config_valid: bool,
    pub config_errors: Vec<String>,
    pub session: Option<SessionView>,
    pub activity: ActivityView,
    pub limits: LimitsView,
    /// Fields this server cannot answer, with the reason. The overview renders
    /// these as red rows rather than omitting them.
    pub unavailable: Vec<Unavailable>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RouteView {
    pub provider_route: String,
    pub base_url: String,
    /// The environment variable that holds the credential. Never the value.
    pub api_key_env: String,
    pub api_key_present: bool,
    pub model: String,
    /// `unverified`: this process has not called the provider to prove the route
    /// works, and it will not do so just to paint a badge.
    pub reachability: &'static str,
    pub reachability_reason: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionView {
    pub id: String,
    pub name: String,
    pub pinned: bool,
    pub tags: Vec<String>,
    pub messages: usize,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub created_s: u64,
    pub updated_s: u64,
    pub last: Option<TurnView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TurnView {
    pub at_s: u64,
    pub iterations: usize,
    pub tool_calls: usize,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_ms: u64,
    pub stop_reason: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CapabilityView {
    pub auth_mode: String,
    pub graph: bool,
    pub harness_library: bool,
    pub tool_writes: bool,
    pub write_policy: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ActivityView {
    pub requests_served: u64,
    pub turns_completed: u64,
    pub turns_failed: u64,
    /// `idle`, `ready`, or `degraded`.
    pub state: &'static str,
    /// Null cost: the provider wire carries no price, and inventing one would make
    /// the number unauditable.
    pub cost_usd: Option<f64>,
    pub cost_reason: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LimitsView {
    pub max_iterations: usize,
    pub max_tool_calls: usize,
    pub max_turn_duration_s: u64,
    pub tool_timeout_s: u64,
    pub max_sessions: usize,
    pub max_transcript_messages: usize,
    pub max_request_bytes: usize,
    pub rate_limit_per_window: usize,
    pub rate_window_s: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Unavailable {
    pub field: &'static str,
    pub reason: &'static str,
}

// ============================================================================
// Sessions and tags
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionsBody {
    pub count: usize,
    pub max: usize,
    /// Longest accepted session name, so the UI can refuse before the round trip.
    pub rename_max_chars: usize,
    pub sessions: Vec<SessionEntry>,
    /// Total live transcripts, which can exceed `sessions` only if a slot is held
    /// outside the map. Kept for compatibility with the previous contract.
    pub capacity: usize,
    pub tags: Vec<TagView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionEntry {
    pub id: String,
    pub name: String,
    pub named: bool,
    pub pinned: bool,
    pub tags: Vec<TagView>,
    pub messages: usize,
    pub turns: u64,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub created_s: u64,
    pub updated_s: u64,
    pub last: Option<TurnView>,
    pub tool_events: Vec<ToolEventView>,
    /// Newest message text, redacted and clipped. Lets the list show what a
    /// session is about without opening it.
    pub preview: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TagView {
    pub id: String,
    pub name: String,
    pub color: String,
    pub seq: u64,
    pub usage: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolEventView {
    pub call_id: String,
    pub name: String,
    pub arguments_preview: String,
    pub status: String,
    pub result_preview: Option<String>,
    pub at_s: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TagCatalogBody {
    pub count: usize,
    pub max: usize,
    pub max_per_session: usize,
    pub colors: Vec<&'static str>,
    pub tags: Vec<TagView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RenameBody {
    pub session: SessionEntry,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ClearBody {
    pub cleared: bool,
    pub session_id: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct NewSessionBody {
    pub session_id: String,
}

// ============================================================================
// Tools
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolsBody {
    pub count: usize,
    pub tools: Vec<ToolView>,
    pub write_allowed: bool,
    pub write_policy: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct ToolView {
    pub name: String,
    pub description: String,
    pub category: String,
    pub effect: String,
    pub mutating: bool,
    pub requires_approval: bool,
    pub enabled: bool,
    pub disabled_reason: Option<String>,
    pub required_parameters: Vec<String>,
    pub parameters: Vec<String>,
    pub schema: Value,
    pub last_result: Option<ToolResultView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolResultView {
    pub session_id: String,
    pub call_id: String,
    pub status: String,
    pub result_preview: Option<String>,
    pub at_s: u64,
}

// ============================================================================
// Approvals and audit
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ApprovalsBody {
    pub pending_count: usize,
    pub pending: Vec<PendingView>,
    pub deny_patterns: Vec<String>,
    pub effect_ttl_s: u64,
    pub max_pending: usize,
    /// The write lane's own limits, so the console can refuse before the server
    /// does.
    pub max_effect_bytes: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PendingView {
    pub request_id: String,
    pub kind: String,
    pub target: String,
    pub preview: String,
    pub digest: String,
    pub replaces: bool,
    pub reason: String,
    pub actor: String,
    pub session_id: Option<String>,
    pub created_s: u64,
    pub expires_s: u64,
    pub seconds_left: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ResolutionBody {
    /// `applied`, `denied`, `expired`, or `unknown`.
    pub outcome: String,
    pub request_id: String,
    pub detail: String,
    pub path: Option<String>,
    pub bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuditBody {
    pub count: usize,
    pub dropped: u64,
    pub max: usize,
    pub entries: Vec<AuditView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuditView {
    pub seq: u64,
    pub at_s: u64,
    pub kind: String,
    pub decision: String,
    pub actor: String,
    pub session_id: Option<String>,
    pub target: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct CommandCheckBody {
    pub class: String,
    pub rule: Option<String>,
    pub requires_approval: bool,
    pub denied_outright: bool,
    pub preview: String,
    pub execution: &'static str,
    pub execution_reason: &'static str,
}

// ============================================================================
// Workspace
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct TreeBody {
    pub root: String,
    pub path: String,
    pub parent: Option<String>,
    pub entries: Vec<EntryView>,
    pub truncated: bool,
    pub hidden: usize,
    pub max_entries: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct EntryView {
    pub name: String,
    pub kind: String,
    pub size: u64,
    pub ext: String,
    pub modified_s: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct FileBody {
    pub path: String,
    pub bytes: u64,
    pub total_lines: u64,
    pub truncated: bool,
    pub text: String,
    pub modified_s: Option<u64>,
    pub max_bytes: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SearchBody {
    pub query: String,
    pub path: String,
    pub hits: Vec<HitView>,
    pub files_scanned: usize,
    pub truncated: bool,
    pub max_hits: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HitView {
    pub path: String,
    pub line: u64,
    pub text: String,
}

// ============================================================================
// Harness
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HarnessBody {
    /// Kept flat and first-class: the existing `/api/harness` consumers read
    /// `surface`, `always_on_max`, `always_on`, and the three directory fields at
    /// the top level. Extending the body must not break them.
    pub surface: &'static str,
    pub always_on_max: usize,
    pub always_on: Vec<&'static str>,
    pub skill_dir: &'static str,
    pub subagent_dir: &'static str,
    pub script_dir: &'static str,
    pub plugin_dir: Option<&'static str>,
    pub always_on_cap_reason: String,
    pub trigger_line: &'static str,
    pub components: Vec<ComponentView>,
    pub library: HarnessLibraryView,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ComponentView {
    pub id: &'static str,
    pub label: &'static str,
    pub always_on: bool,
    /// `always_on` components are injected whole into every turn; the rest are
    /// loaded on demand.
    pub loading: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct HarnessLibraryView {
    /// `ok`, `unconfigured`, or `unreadable`.
    pub state: &'static str,
    pub reason: String,
    pub root: Option<String>,
    pub total_entries: usize,
    pub total_lessons: usize,
    pub truncated: bool,
    pub domains: Vec<DomainView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DomainView {
    pub name: String,
    pub dir: String,
    pub index_preview: Option<String>,
    pub truncated: bool,
    pub error: Option<String>,
    pub entries: Vec<LibraryEntryView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LibraryEntryView {
    pub slug: String,
    pub task_id: String,
    pub seq: u64,
    pub lesson: Option<LessonView>,
    pub components: Vec<String>,
    pub always_on_chars: Option<usize>,
    pub has_experience: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LessonView {
    pub dimension: String,
    pub statement: String,
    pub source_task: String,
}

// ============================================================================
// Config, models, diagnostics
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ConfigBody {
    pub base_url: String,
    pub api_key_env: String,
    pub api_key_present: bool,
    pub model: String,
    pub workspace: String,
    pub workspace_exists: bool,
    pub auth_mode: String,
    pub max_iterations: usize,
    pub max_tool_calls: usize,
    pub bind: String,
    pub profile: String,
    pub write_allowed: bool,
    pub graph_enabled: bool,
    pub harness_library_enabled: bool,
    pub deny_patterns: Vec<String>,
    pub sections: Vec<SectionView>,
}

/// One settings group, so the UI never hardcodes the grouping.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SectionView {
    pub id: &'static str,
    pub title: &'static str,
    /// `live`, `read_only`, or `unavailable`.
    pub state: &'static str,
    pub detail: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ModelsBody {
    pub current: String,
    /// Only the configured model. The server cannot serve an id it was not started
    /// with, so listing more would be a menu of broken choices.
    pub available: Vec<String>,
    pub note: &'static str,
    pub route: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiagnosticsBody {
    pub build: diagnostics::BuildIdentity,
    pub auth_mode: String,
    pub runtime: diagnostics::Runtime,
    pub features: Vec<diagnostics::FeatureFlag>,
    pub limits: Vec<diagnostics::Limit>,
    pub events: Vec<diagnostics::Event>,
    pub config_valid: bool,
    pub config_errors: Vec<String>,
    pub credential_env: String,
    pub credential_present: bool,
    pub workspace: String,
    pub workspace_readable: bool,
    pub graph_root: Option<String>,
    pub harness_root: Option<String>,
}

// ============================================================================
// Agents, vision, missions
// ============================================================================

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentsBody {
    /// `unavailable` on this build: there is no spawn/stop API, so no fleet is
    /// invented. The sessions that do exist are listed because they are real.
    pub state: &'static str,
    pub reason: &'static str,
    pub sessions: Vec<AgentSessionView>,
    pub max_sessions: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AgentSessionView {
    pub id: String,
    pub name: String,
    pub turns: u64,
    pub updated_s: u64,
    pub last_stop_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct VisionBody {
    pub state: &'static str,
    pub reason: &'static str,
    /// What the browser side must report about itself. The server cannot inspect a
    /// client's devices, so these are requirements, not values.
    pub client_requirements: Vec<&'static str>,
    pub upload_endpoint: Option<&'static str>,
    pub max_upload_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MissionsBody {
    pub state: &'static str,
    pub reason: &'static str,
    pub recursion_modes: Vec<RecursionModeView>,
    pub ledger_identity: LedgerIdentityView,
    pub library: HarnessLibraryView,
    pub runs: Vec<MissionRunView>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct RecursionModeView {
    pub mode: &'static str,
    pub token: &'static str,
    pub detail: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LedgerIdentityView {
    pub rollouts_per_task: &'static str,
    pub sessions_per_task: &'static str,
    pub detail: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct MissionRunView {
    pub task_id: String,
    pub domain: String,
    pub seq: u64,
    pub state: String,
    pub lesson: Option<LessonView>,
    pub always_on_chars: Option<usize>,
}

// ============================================================================
// Request bodies
// ============================================================================

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ClearRequest {
    pub session_id: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RenameRequest {
    pub session_id: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PinRequest {
    pub session_id: String,
    pub pinned: bool,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TagsRequest {
    pub session_id: String,
    #[serde(default)]
    pub add: Vec<String>,
    #[serde(default)]
    pub remove: Vec<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CreateTagRequest {
    pub name: String,
    pub color: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct UpdateTagRequest {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DeleteTagRequest {
    pub id: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WriteRequest {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    pub request_id: String,
    pub choice: String,
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CommandCheckRequest {
    pub command: String,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    #[serde(default = "default_root")]
    pub path: String,
    pub query: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

fn default_root() -> String {
    ".".to_string()
}

// ============================================================================
// View construction
// ============================================================================

fn turn_view(telemetry: &TurnTelemetry) -> TurnView {
    TurnView {
        at_s: telemetry.at_s,
        iterations: telemetry.iterations,
        tool_calls: telemetry.tool_calls,
        input_tokens: telemetry.input_tokens,
        output_tokens: telemetry.output_tokens,
        duration_ms: telemetry.duration_ms,
        stop_reason: telemetry.stop_reason.clone(),
        error: telemetry
            .error
            .as_ref()
            .map(|error| redact::preview(error, 400)),
    }
}

fn tool_event_view(event: &ToolEvent) -> ToolEventView {
    ToolEventView {
        call_id: event.call_id.clone(),
        name: event.name.clone(),
        arguments_preview: event.arguments_preview.clone(),
        status: event.status.to_string(),
        result_preview: event.result_preview.clone(),
        at_s: event.at_s,
    }
}

fn tag_view(tag: &Tag, usage: usize) -> TagView {
    TagView {
        id: tag.id.clone(),
        name: tag.name.clone(),
        color: tag.color.clone(),
        seq: tag.seq,
        usage,
    }
}

fn meta_tags(sessions: &Sessions, meta: &SessionMeta) -> Vec<TagView> {
    let catalog: BTreeMap<String, Tag> = sessions
        .tags()
        .into_iter()
        .map(|tag| (tag.id.clone(), tag))
        .collect();
    meta.tags
        .iter()
        .filter_map(|id| catalog.get(id))
        .map(|tag| tag_view(tag, 0))
        .collect()
}

fn session_entry(sessions: &Sessions, meta: &SessionMeta, messages: usize) -> SessionEntry {
    let slot = sessions.slot(&meta.id);
    let preview = slot.and_then(|slot| {
        let transcript = slot.messages.try_lock().ok()?;
        transcript
            .iter()
            .rev()
            .find(|message| {
                matches!(
                    message.role,
                    zion_transport::provider_wire::MessageRole::Assistant
                        | zion_transport::provider_wire::MessageRole::User
                )
            })
            .and_then(|message| match &message.content {
                zion_transport::provider_wire::JsonValue::String(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        None
                    } else {
                        Some(redact::preview(trimmed, 160))
                    }
                }
                _ => None,
            })
    });
    SessionEntry {
        id: meta.id.clone(),
        name: meta.display_name(),
        named: meta.name.is_some(),
        pinned: meta.pinned,
        tags: meta_tags(sessions, meta),
        messages,
        turns: meta.turns,
        input_tokens: meta.input_tokens,
        output_tokens: meta.output_tokens,
        created_s: meta.created_s,
        updated_s: meta.updated_s,
        last: meta.last.as_ref().map(turn_view),
        tool_events: meta.tool_events.iter().map(tool_event_view).collect(),
        preview,
    }
}

pub fn sessions_body(sessions: &Sessions) -> SessionsBody {
    let snapshot: BTreeMap<String, usize> = sessions.snapshot().into_iter().collect();
    let entries: Vec<SessionEntry> = sessions
        .metas()
        .iter()
        .map(|meta| {
            let messages = snapshot.get(&meta.id).copied().unwrap_or(0);
            session_entry(sessions, meta, messages)
        })
        .collect();
    SessionsBody {
        count: entries.len(),
        max: sessions.capacity(),
        rename_max_chars: MAX_SESSION_NAME_CHARS,
        capacity: sessions.capacity(),
        sessions: entries,
        tags: sessions
            .tags()
            .iter()
            .map(|tag| tag_view(tag, sessions.tag_usage(&tag.id)))
            .collect(),
    }
}

pub fn tags_body(sessions: &Sessions) -> TagCatalogBody {
    let tags = sessions
        .tags()
        .iter()
        .map(|tag| tag_view(tag, sessions.tag_usage(&tag.id)))
        .collect::<Vec<_>>();
    TagCatalogBody {
        count: tags.len(),
        max: crate::sessions::MAX_TAGS,
        max_per_session: MAX_TAGS_PER_SESSION,
        colors: TAG_COLORS.to_vec(),
        tags,
    }
}

pub fn tools_body(
    definitions: &[ToolDefinition],
    write_allowed: bool,
    sessions: &Sessions,
) -> ToolsBody {
    let infos = zion_tools::catalog::describe(definitions, write_allowed);
    // Last observed result per tool, from the live transcripts. Newest wins.
    let mut last: BTreeMap<String, ToolResultView> = BTreeMap::new();
    for meta in sessions.metas() {
        for event in &meta.tool_events {
            let candidate = ToolResultView {
                session_id: meta.id.clone(),
                call_id: event.call_id.clone(),
                status: event.status.to_string(),
                result_preview: event.result_preview.clone(),
                at_s: event.at_s,
            };
            match last.get(&event.name) {
                Some(existing) if existing.at_s >= candidate.at_s => {}
                _ => {
                    last.insert(event.name.clone(), candidate);
                }
            }
        }
    }
    let tools: Vec<ToolView> = infos
        .into_iter()
        .map(|info| {
            let last_result = last.get(&info.name).cloned();
            ToolView {
                name: info.name,
                description: info.description,
                category: info.category.to_string(),
                effect: info.effect.as_str().to_string(),
                mutating: info.mutating,
                requires_approval: info.requires_approval,
                enabled: info.enabled,
                disabled_reason: info.disabled_reason.map(str::to_string),
                required_parameters: info.required_parameters,
                parameters: info.parameters,
                schema: info.schema,
                last_result,
            }
        })
        .collect();
    ToolsBody {
        count: tools.len(),
        tools,
        write_allowed,
        write_policy: if write_allowed {
            "writes are enabled for this context; mutating tools require an approval"
        } else {
            "writes are disabled for this context: mutating tools refuse before touching anything"
        },
    }
}

pub fn pending_view(pending: &PendingEffect) -> PendingView {
    let now = now_s();
    let kind = pending.effect.kind();
    let (target, digest, replaces) = match &pending.effect {
        crate::approvals::Effect::WriteFile {
            path,
            replaces,
            digest,
            ..
        } => (path.clone(), digest.clone(), *replaces),
    };
    PendingView {
        request_id: pending.request_id.clone(),
        kind: kind.to_string(),
        target,
        preview: pending.effect.preview(),
        digest,
        replaces,
        reason: pending.reason.clone(),
        actor: pending.actor.clone(),
        session_id: pending.session_id.clone(),
        created_s: pending.created_s,
        expires_s: pending.expires_s,
        seconds_left: pending.expires_s.saturating_sub(now),
    }
}

pub fn audit_view(entry: &AuditEntry) -> AuditView {
    AuditView {
        seq: entry.seq,
        at_s: entry.at_s,
        kind: entry.kind.to_string(),
        decision: entry.decision.to_string(),
        actor: entry.actor.clone(),
        session_id: entry.session_id.clone(),
        target: entry.target.clone(),
        detail: entry.detail.clone(),
    }
}

pub fn harness_body(root: Option<&std::path::Path>) -> HarnessBody {
    let surface = zion_harness::surface::opencode_like();
    let components = zion_harness::ComponentId::all()
        .into_iter()
        .map(|id| ComponentView {
            id: id.as_str(),
            label: id.label(),
            always_on: id.is_always_on(),
            loading: if id.is_always_on() {
                "every turn"
            } else {
                "on demand"
            },
        })
        .collect();
    let library = harness_library_view(root);
    HarnessBody {
        surface: surface.name,
        always_on_max: surface.always_on_max,
        always_on: surface.always_on.to_vec(),
        skill_dir: surface.skill_dir,
        subagent_dir: surface.subagent_dir,
        script_dir: surface.script_dir,
        plugin_dir: surface.plugin_dir,
        always_on_cap_reason: surface.always_on_cap_reason.clone(),
        trigger_line: surface.trigger_line,
        components,
        library,
    }
}

pub fn harness_library_view(root: Option<&std::path::Path>) -> HarnessLibraryView {
    let Some(root) = root else {
        return HarnessLibraryView {
            state: "unconfigured",
            reason: "ZION_HARNESS_ROOT is not set, so there is no improvement library to read"
                .to_string(),
            root: None,
            total_entries: 0,
            total_lessons: 0,
            truncated: false,
            domains: Vec::new(),
        };
    };
    match harness_state::read(root) {
        Some(library) => HarnessLibraryView {
            state: "ok",
            reason: format!(
                "{} domains, {} stored harnesses, {} lessons",
                library.domains.len(),
                library.total_entries,
                library.total_lessons
            ),
            root: Some(library.root),
            total_entries: library.total_entries,
            total_lessons: library.total_lessons,
            truncated: library.truncated,
            domains: library
                .domains
                .into_iter()
                .map(|domain| DomainView {
                    name: domain.name,
                    dir: domain.dir,
                    index_preview: domain.index_preview,
                    truncated: domain.truncated,
                    error: domain.error,
                    entries: domain
                        .entries
                        .into_iter()
                        .map(|entry| LibraryEntryView {
                            slug: entry.slug,
                            task_id: entry.task_id,
                            seq: entry.seq,
                            lesson: entry.lesson_statement.map(|statement| LessonView {
                                dimension: entry.lesson_dimension.unwrap_or_default(),
                                statement,
                                source_task: entry.lesson_source_task.unwrap_or_default(),
                            }),
                            components: entry.components,
                            always_on_chars: entry.always_on_chars,
                            has_experience: entry.has_experience,
                        })
                        .collect(),
                })
                .collect(),
        },
        None => HarnessLibraryView {
            state: "unreadable",
            reason: format!(
                "{} is configured but is not a readable directory",
                root.display()
            ),
            root: Some(root.display().to_string()),
            total_entries: 0,
            total_lessons: 0,
            truncated: false,
            domains: Vec::new(),
        },
    }
}

/// Everything the overview and diagnostics builders read.
///
/// A struct rather than a long argument list: `overview_body` needs fourteen
/// distinct facts, and three of them are booleans. Positional booleans are how a
/// caller passes `write_allowed` where `graph_enabled` was meant, and the result
/// still compiles and still looks plausible on screen.
pub struct ConsoleState<'a> {
    pub runtime: &'a ServerRuntimeConfig,
    pub auth_mode: &'a str,
    pub provider_route: &'a str,
    pub counters: &'a Counters,
    pub events: &'a EventLog,
    pub sessions: &'a Sessions,
    pub profile: &'a str,
    pub graph_root: Option<&'a std::path::Path>,
    pub harness_root: Option<&'a std::path::Path>,
    pub rate: (usize, u64),
    pub tool_timeout_s: u64,
    pub max_turn_duration_s: u64,
    pub write_allowed: bool,
    pub config_valid: bool,
    pub config_errors: &'a [String],
}

impl<'a> ConsoleState<'a> {
    fn credential_present(&self) -> bool {
        std::env::var(&self.runtime.api_key_env)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    }
}

pub fn overview_body(state: &ConsoleState<'_>) -> OverviewBody {
    let snapshot = state.counters.snapshot();
    let key_present = state.credential_present();
    let runtime = state.runtime;

    // The "current" session is the most recently updated one, which is what the
    // operator last worked on. `metas()` is already sorted that way.
    let current = state.sessions.metas().into_iter().next();
    let session = current.as_ref().map(|meta| {
        let messages = state
            .sessions
            .snapshot()
            .into_iter()
            .find(|(id, _)| id == &meta.id)
            .map(|(_, len)| len)
            .unwrap_or(0);
        SessionView {
            id: meta.id.clone(),
            name: meta.display_name(),
            pinned: meta.pinned,
            tags: meta_tags(state.sessions, meta)
                .into_iter()
                .map(|tag| tag.id)
                .collect(),
            messages,
            turns: meta.turns,
            input_tokens: meta.input_tokens,
            output_tokens: meta.output_tokens,
            created_s: meta.created_s,
            updated_s: meta.updated_s,
            last: meta.last.as_ref().map(turn_view),
        }
    });

    let mut unavailable = Vec::new();
    unavailable.push(Unavailable {
        field: "provider_reachability",
        reason: "this process has not called the provider; a reachability probe would spend a \
                 request and is not performed to paint a status badge",
    });
    if !key_present {
        unavailable.push(Unavailable {
            field: "credentials",
            reason: "the credential environment variable is not set, so no turn can succeed",
        });
    }
    if !state.config_valid {
        unavailable.push(Unavailable {
            field: "config",
            reason: "the loaded configuration failed validation; see diagnostics",
        });
    }

    OverviewBody {
        live: true,
        uptime_s: snapshot.uptime_s,
        build: diagnostics::build_identity(state.profile),
        capabilities: CapabilityView {
            auth_mode: state.auth_mode.to_string(),
            graph: state.graph_root.is_some(),
            harness_library: state.harness_root.is_some(),
            tool_writes: state.write_allowed,
            write_policy: if state.write_allowed {
                "mutating tools run only with an approval"
            } else {
                "mutating tools refuse before touching anything"
            },
        },
        config_valid: state.config_valid,
        config_errors: state.config_errors.to_vec(),
        route: RouteView {
            provider_route: state.provider_route.to_string(),
            base_url: runtime.base_url.clone(),
            api_key_env: runtime.api_key_env.clone(),
            api_key_present: key_present,
            model: runtime.model.clone(),
            reachability: "unverified",
            reachability_reason:
                "reported from startup configuration; this process does not probe the provider \
                 to avoid spending a request on a status badge",
        },
        session,
        activity: ActivityView {
            requests_served: snapshot.requests_served,
            turns_completed: snapshot.turns_completed,
            turns_failed: snapshot.turns_failed,
            state: if !state.config_valid || !key_present {
                "degraded"
            } else {
                "ready"
            },
            cost_usd: None,
            cost_reason:
                "the provider wire reports token counts but no price; a cost figure would have \
                 to be invented",
        },
        limits: LimitsView {
            max_iterations: crate::service::MAX_ITERATIONS,
            max_tool_calls: crate::service::MAX_TOOL_CALLS,
            max_turn_duration_s: state.max_turn_duration_s,
            tool_timeout_s: state.tool_timeout_s,
            max_sessions: state.sessions.capacity(),
            max_transcript_messages: crate::sessions::MAX_TRANSCRIPT_MESSAGES,
            max_request_bytes: crate::service::MAX_BODY_BYTES,
            rate_limit_per_window: state.rate.0,
            rate_window_s: state.rate.1,
        },
        unavailable,
    }
}

pub fn diagnostics_body(state: &ConsoleState<'_>) -> DiagnosticsBody {
    let key_present = state.credential_present();
    let workspace_readable = state.runtime.workspace.is_dir();
    let (limit, window) = state.rate;

    let features = vec![
        diagnostics::FeatureFlag::on("chat", "POST /v1/chat is served"),
        diagnostics::FeatureFlag::on(
            "sessions",
            "in-memory transcripts with metadata and tags",
        ),
        diagnostics::FeatureFlag::on(
            "tools",
            "registry definitions are served; execution is bounded",
        ),
        diagnostics::FeatureFlag::on(
            "approvals",
            "console writes are a two-step approved effect",
        ),
        diagnostics::FeatureFlag::on(
            "audit",
            "append-only ring with redaction at the boundary",
        ),
        diagnostics::FeatureFlag::on("workspace", "jail-scoped tree, read and search"),
        diagnostics::FeatureFlag::on("harness_surface", "editable surface and component tree"),
        match state.graph_root {
            Some(root) => diagnostics::FeatureFlag::on(
                "graph",
                format!("indexing {}", root.display()),
            ),
            None => diagnostics::FeatureFlag::off("graph", "ZION_GRAPH_ROOT is not set"),
        },
        match state.harness_root {
            Some(root) => diagnostics::FeatureFlag::on(
                "harness_library",
                format!("reading {}", root.display()),
            ),
            None => {
                diagnostics::FeatureFlag::off("harness_library", "ZION_HARNESS_ROOT is not set")
            }
        },
        if state.write_allowed {
            diagnostics::FeatureFlag::on(
                "tool_writes",
                "the loop's tool context allows mutating tools",
            )
        } else {
            diagnostics::FeatureFlag::off(
                "tool_writes",
                "the loop's tool context refuses mutating tools before they touch anything",
            )
        },
        diagnostics::FeatureFlag::off(
            "agent_fleet",
            "no spawn/stop API exists on this build, so no fleet is reported",
        ),
        diagnostics::FeatureFlag::off(
            "vision",
            "no image upload or capture endpoint exists on this build",
        ),
        diagnostics::FeatureFlag::off(
            "mission_runner",
            "runs are launched from the CLI; the server reads their library but does not start them",
        ),
        if key_present {
            diagnostics::FeatureFlag::on("credentials", format!("{} is set", state.runtime.api_key_env))
        } else {
            diagnostics::FeatureFlag::degraded(
                "credentials",
                format!(
                    "{} is not set; turns will fail",
                    state.runtime.api_key_env
                ),
            )
        },
    ];

    let limits = vec![
        diagnostics::Limit {
            name: "max_iterations",
            value: crate::service::MAX_ITERATIONS as u64,
            unit: "provider calls per turn",
            detail: "checked before every provider call",
        },
        diagnostics::Limit {
            name: "max_tool_calls",
            value: crate::service::MAX_TOOL_CALLS as u64,
            unit: "dispatches per turn",
            detail: "checked before every dispatch",
        },
        diagnostics::Limit {
            name: "max_turn_duration",
            value: crate::service::MAX_TURN_DURATION_S,
            unit: "seconds",
            detail: "wall clock for one turn",
        },
        diagnostics::Limit {
            name: "tool_timeout",
            value: state.tool_timeout_s,
            unit: "seconds",
            detail: "one tool invocation, including process kill on overrun",
        },
        diagnostics::Limit {
            name: "max_request_bytes",
            value: crate::service::MAX_BODY_BYTES as u64,
            unit: "bytes",
            detail: "read with a hard cap, independent of Content-Length",
        },
        diagnostics::Limit {
            name: "max_sessions",
            value: crate::sessions::MAX_SESSIONS as u64,
            unit: "sessions",
            detail: "oldest id is evicted past this",
        },
        diagnostics::Limit {
            name: "max_transcript_messages",
            value: crate::sessions::MAX_TRANSCRIPT_MESSAGES as u64,
            unit: "messages",
            detail: "trimmed to keep the transcript provider-valid",
        },
        diagnostics::Limit {
            name: "max_transcript_bytes",
            value: crate::sessions::MAX_TRANSCRIPT_BYTES as u64,
            unit: "bytes",
            detail: "serialised ceiling per session",
        },
        diagnostics::Limit {
            name: "max_audit_entries",
            value: crate::approvals::MAX_AUDIT as u64,
            unit: "entries",
            detail: "ring; the dropped count is reported",
        },
        diagnostics::Limit {
            name: "max_pending_approvals",
            value: crate::approvals::MAX_PENDING as u64,
            unit: "requests",
            detail: "each pending request pins its payload in memory",
        },
        diagnostics::Limit {
            name: "rate_limit",
            value: limit as u64,
            unit: "requests per window",
            detail: "per client key",
        },
        diagnostics::Limit {
            name: "rate_window",
            value: window,
            unit: "seconds",
            detail: "sliding window for the rate limiter",
        },
    ];

    DiagnosticsBody {
        build: diagnostics::build_identity(state.profile),
        auth_mode: state.auth_mode.to_string(),
        runtime: state.counters.snapshot(),
        features,
        limits,
        events: state.events.recent(60),
        config_valid: state.config_valid,
        config_errors: state.config_errors.to_vec(),
        credential_env: state.runtime.api_key_env.clone(),
        credential_present: key_present,
        workspace: state.runtime.workspace.display().to_string(),
        workspace_readable,
        graph_root: state.graph_root.map(|path| path.display().to_string()),
        harness_root: state.harness_root.map(|path| path.display().to_string()),
    }
}

pub fn agents_body(sessions: &Sessions) -> AgentsBody {
    AgentsBody {
        state: "unavailable",
        reason:
            "this build has no agent spawn/stop API. The sessions below are real conversations; \
                 presenting them as a controllable fleet would be an invention",
        sessions: sessions
            .metas()
            .into_iter()
            .map(|meta| AgentSessionView {
                id: meta.id.clone(),
                name: meta.display_name(),
                turns: meta.turns,
                updated_s: meta.updated_s,
                last_stop_reason: meta.last.as_ref().map(|last| last.stop_reason.clone()),
            })
            .collect(),
        max_sessions: sessions.capacity(),
    }
}

pub fn vision_body() -> VisionBody {
    VisionBody {
        state: "unavailable",
        reason: "no image upload, capture, or analysis endpoint exists on this build. \
                 The client reports its own device capabilities; the server cannot inspect them",
        client_requirements: vec![
            "getUserMedia({video:true}) must resolve before a capture is offered",
            "a capture is only useful once an upload endpoint exists",
        ],
        upload_endpoint: None,
        max_upload_bytes: None,
    }
}

pub fn missions_body(root: Option<&std::path::Path>) -> MissionsBody {
    let library = harness_library_view(root);
    let mut runs = Vec::new();
    for domain in &library.domains {
        for entry in &domain.entries {
            runs.push(MissionRunView {
                task_id: entry.task_id.clone(),
                domain: domain.name.clone(),
                seq: entry.seq,
                state: if domain.error.is_some() {
                    "inconsistent".to_string()
                } else {
                    "stored".to_string()
                },
                lesson: entry.lesson.clone(),
                always_on_chars: entry.always_on_chars,
            });
        }
    }
    let state = match library.state {
        "ok" => "library_only",
        _ => "unavailable",
    };
    MissionsBody {
        state,
        reason: if library.state == "ok" {
            "the library is readable; runs are launched from the CLI, so live queue state is not \
             reported here"
        } else {
            "no improvement library is configured, so there is no mission state to show"
        },
        recursion_modes: vec![
            RecursionModeView {
                mode: "parallel",
                token: zion_harness::Mode::Parallel.as_str(),
                detail: "all k candidate edits are probed concurrently",
            },
            RecursionModeView {
                mode: "sequential",
                token: zion_harness::Mode::Sequential.as_str(),
                detail: "candidates are probed in order, each seeing the prior result",
            },
        ],
        ledger_identity: LedgerIdentityView {
            rollouts_per_task: "R = 4k",
            sessions_per_task: "P = 3k",
            detail: "a run that does not land exactly on the identity is refused, not reported as a pass",
        },
        library,
        runs,
    }
}

/// Process-level facts the settings panel reports.
///
/// Grouped rather than passed positionally: they are read together, and a call
/// site of seven positional booleans is a defect waiting to happen.
#[derive(Debug, Clone)]
pub struct ConfigFlags<'a> {
    pub write_allowed: bool,
    pub graph_enabled: bool,
    pub harness_enabled: bool,
    pub deny_patterns: &'a [String],
    pub bind: &'a str,
}

pub fn config_body(
    runtime: &ServerRuntimeConfig,
    auth_mode: &str,
    profile: &str,
    flags: &ConfigFlags<'_>,
) -> ConfigBody {
    let key_present = std::env::var(&runtime.api_key_env)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false);
    let workspace_exists = runtime.workspace.is_dir();
    ConfigBody {
        base_url: runtime.base_url.clone(),
        api_key_env: runtime.api_key_env.clone(),
        api_key_present: key_present,
        model: runtime.model.clone(),
        workspace: runtime.workspace.display().to_string(),
        workspace_exists,
        auth_mode: auth_mode.to_string(),
        max_iterations: crate::service::MAX_ITERATIONS,
        max_tool_calls: crate::service::MAX_TOOL_CALLS,
        bind: flags.bind.to_string(),
        profile: profile.to_string(),
        write_allowed: flags.write_allowed,
        graph_enabled: flags.graph_enabled,
        harness_library_enabled: flags.harness_enabled,
        deny_patterns: flags.deny_patterns.to_vec(),
        sections: vec![
            SectionView {
                id: "provider",
                title: "Provider and model",
                state: if key_present { "live" } else { "unavailable" },
                detail: "route, base URL, model id and credential presence (never the value)",
            },
            SectionView {
                id: "runtime",
                title: "Runtime and session",
                state: "live",
                detail: "turn ceilings, session cap, transcript bounds, rate limit",
            },
            SectionView {
                id: "tools",
                title: "Tools",
                state: "live",
                detail: "registered definitions with effect class and approval requirement",
            },
            SectionView {
                id: "approvals",
                title: "Approvals and security",
                state: "live",
                detail: "pending effects, deny globs, append-only audit",
            },
            SectionView {
                id: "workspace",
                title: "Workspace",
                state: if workspace_exists {
                    "live"
                } else {
                    "unavailable"
                },
                detail: "jail-scoped tree, read and search; writes go through approval",
            },
            SectionView {
                id: "voice",
                title: "Voice",
                state: "read_only",
                detail: "browser capability state only; the server has no speech endpoint",
            },
            SectionView {
                id: "appearance",
                title: "Appearance and orb",
                state: "read_only",
                detail: "orb variant and motion are client-side; no server state to change",
            },
            SectionView {
                id: "missions",
                title: "Missions and harnessing",
                state: if flags.harness_enabled {
                    "live"
                } else {
                    "unavailable"
                },
                detail: "improvement library contents, recursion modes, ledger identity",
            },
            SectionView {
                id: "privacy",
                title: "Privacy and audit",
                state: "live",
                detail: "redaction at the boundary; audit ring with dropped count",
            },
            SectionView {
                id: "diagnostics",
                title: "Advanced diagnostics",
                state: "live",
                detail: "build identity, feature flags, limits, recent events",
            },
        ],
    }
}

pub fn models_body(runtime: &ServerRuntimeConfig, provider_route: &str) -> ModelsBody {
    ModelsBody {
        current: runtime.model.clone(),
        available: vec![runtime.model.clone()],
        note: "only the configured model is listed; the server cannot serve an id it was not started with",
        route: provider_route.to_string(),
    }
}

pub fn tree_body(
    workspace: &std::path::Path,
    listing: zion_tools::workspace::Listing,
    max_entries: usize,
) -> TreeBody {
    let path = listing.path.clone();
    let parent = if path == "." {
        None
    } else {
        let mut parts: Vec<&str> = path.split('/').collect();
        parts.pop();
        Some(if parts.is_empty() {
            ".".to_string()
        } else {
            parts.join("/")
        })
    };
    TreeBody {
        root: workspace.display().to_string(),
        path,
        parent,
        entries: listing
            .entries
            .into_iter()
            .map(|entry| EntryView {
                name: entry.name,
                kind: entry.kind.to_string(),
                size: entry.size,
                ext: entry.ext,
                modified_s: entry.modified_s,
            })
            .collect(),
        truncated: listing.truncated,
        hidden: listing.hidden,
        max_entries,
    }
}

pub fn file_body(view: zion_tools::workspace::FileView, max_bytes: usize) -> FileBody {
    FileBody {
        path: view.path,
        bytes: view.bytes,
        total_lines: view.total_lines,
        truncated: view.truncated,
        text: view.text,
        modified_s: view.modified_s,
        max_bytes,
    }
}

pub fn search_body(
    path: String,
    query: String,
    search: zion_tools::workspace::Search,
    max_hits: usize,
) -> SearchBody {
    SearchBody {
        query,
        path,
        hits: search
            .hits
            .into_iter()
            .map(|hit| HitView {
                path: hit.path,
                line: hit.line,
                text: hit.text,
            })
            .collect(),
        files_scanned: search.files_scanned,
        truncated: search.truncated,
        max_hits,
    }
}

pub fn command_check_body(verdict: crate::approvals::CommandVerdict) -> CommandCheckBody {
    CommandCheckBody {
        class: verdict.class.to_string(),
        rule: verdict.rule.map(str::to_string),
        requires_approval: verdict.requires_approval,
        denied_outright: verdict.denied_outright,
        preview: verdict.preview,
        execution: "not_available",
        execution_reason:
            "this server never runs a shell command on behalf of the console; exec is only reachable \
             from the agent loop with writes enabled, and this build runs with writes disabled",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zion_tools::ExecShell;

    fn sessions() -> Sessions {
        let mut sessions = Sessions::production();
        let (id, slot) = sessions.open(Some("s-alpha"));
        sessions.rename(&id, Some("Deploy audit")).unwrap();
        slot.record_turn(
            TurnTelemetry {
                at_s: 1_700_000_000,
                session_id: id.clone(),
                iterations: 2,
                tool_calls: 1,
                input_tokens: 11,
                output_tokens: 7,
                duration_ms: 640,
                stop_reason: "completed".into(),
                error: None,
            },
            vec![ToolEvent {
                call_id: "call-1".into(),
                name: "read_file".into(),
                arguments_preview: "{\"path\":\"README.md\"}".into(),
                status: "ok",
                result_preview: Some("body".into()),
                at_s: 1_700_000_000,
            }],
        );
        sessions
    }

    #[test]
    fn sessions_body_carries_names_tags_telemetry_and_tool_events() {
        let mut sessions = sessions();
        let tag = sessions.create_tag("Ops", "teal").unwrap();
        sessions
            .assign_tags("s-alpha", std::slice::from_ref(&tag.id), &[])
            .unwrap();
        let body = sessions_body(&sessions);
        assert_eq!(body.count, 1);
        let entry = &body.sessions[0];
        assert_eq!(entry.name, "Deploy audit");
        assert!(entry.named);
        assert_eq!(entry.tags.len(), 1);
        assert_eq!(entry.tags[0].name, "Ops");
        assert_eq!(entry.turns, 1);
        assert_eq!(entry.input_tokens, 11);
        assert_eq!(entry.last.as_ref().unwrap().duration_ms, 640);
        assert_eq!(entry.tool_events.len(), 1);
        assert_eq!(entry.tool_events[0].status, "ok");
        assert_eq!(body.tags[0].usage, 1);
    }

    #[test]
    fn tools_body_reports_effect_class_and_disabled_reason() {
        let registry = zion_tools::standard_registry(ExecShell::cmd());
        let sessions = sessions();
        let body = tools_body(&registry.definitions(), false, &sessions);
        assert_eq!(body.count, 4);
        assert!(!body.write_allowed);
        let read = body.tools.iter().find(|t| t.name == "read_file").unwrap();
        assert_eq!(read.effect, "read_only");
        assert!(read.enabled);
        assert_eq!(
            read.last_result.as_ref().map(|r| r.session_id.as_str()),
            Some("s-alpha")
        );
        let exec = body.tools.iter().find(|t| t.name == "exec").unwrap();
        assert_eq!(exec.effect, "destructive");
        assert!(!exec.enabled);
        assert!(exec.disabled_reason.is_some());
    }

    #[test]
    fn harness_body_reads_the_surface_and_reports_an_unconfigured_library() {
        let body = harness_body(None);
        assert_eq!(body.surface, "opencode-like");
        assert_eq!(body.always_on_max, 24_000);
        assert_eq!(body.always_on.len(), 4);
        assert_eq!(body.components.len(), 8);
        assert!(body.components[0].always_on);
        assert_eq!(body.library.state, "unconfigured");
        assert!(body.library.domains.is_empty());
    }

    #[test]
    fn missions_reports_library_only_state_and_the_identity() {
        let body = missions_body(None);
        assert_eq!(body.state, "unavailable");
        assert_eq!(body.recursion_modes.len(), 2);
        assert_eq!(body.ledger_identity.rollouts_per_task, "R = 4k");
        assert!(body.runs.is_empty());
    }

    #[test]
    fn agents_and_vision_are_honestly_unavailable() {
        let sessions = sessions();
        let agents = agents_body(&sessions);
        assert_eq!(agents.state, "unavailable");
        assert_eq!(agents.sessions.len(), 1);
        assert!(agents.reason.contains("no agent spawn"));

        let vision = vision_body();
        assert_eq!(vision.state, "unavailable");
        assert!(vision.upload_endpoint.is_none());
        assert!(!vision.client_requirements.is_empty());
    }

    fn state_for<'a>(
        runtime: &'a ServerRuntimeConfig,
        sessions: &'a Sessions,
        counters: &'a Counters,
        events: &'a EventLog,
    ) -> ConsoleState<'a> {
        ConsoleState {
            runtime,
            auth_mode: "loopback",
            provider_route: "test-route",
            counters,
            events,
            sessions,
            profile: "venix",
            graph_root: None,
            harness_root: None,
            rate: (30, 60),
            tool_timeout_s: 30,
            max_turn_duration_s: 180,
            write_allowed: false,
            config_valid: true,
            config_errors: &[],
        }
    }

    #[test]
    fn overview_and_diagnostics_read_from_the_same_state() {
        let runtime = ServerRuntimeConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key_env: "ZION_TEST_KEY_NOT_SET".into(),
            model: "test".into(),
            workspace: std::env::temp_dir(),
        };
        let sessions = sessions();
        let counters = Counters::new();
        let events = EventLog::new();
        events.push("test", "one event");
        let state = state_for(&runtime, &sessions, &counters, &events);

        let overview = overview_body(&state);
        assert_eq!(overview.route.provider_route, "test-route");
        assert_eq!(overview.capabilities.auth_mode, "loopback");
        assert!(!overview.capabilities.graph);
        assert_eq!(overview.limits.rate_limit_per_window, 30);

        let diagnostics = diagnostics_body(&state);
        assert_eq!(diagnostics.auth_mode, "loopback");
        assert_eq!(diagnostics.events.len(), 1);
        assert!(diagnostics
            .features
            .iter()
            .any(|flag| flag.name == "graph" && flag.state == "off"));
    }

    #[test]
    fn config_body_lists_every_settings_section_with_a_state() {
        let runtime = ServerRuntimeConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            api_key_env: "ZION_TEST_KEY_NOT_SET".into(),
            model: "test".into(),
            workspace: std::env::temp_dir(),
        };
        let flags = ConfigFlags {
            write_allowed: false,
            graph_enabled: false,
            harness_enabled: false,
            deny_patterns: &[],
            bind: "127.0.0.1:8787",
        };
        let body = config_body(&runtime, "loopback", "venix", &flags);
        assert!(!body.api_key_present);
        assert_eq!(body.sections.len(), 10);
        assert!(body
            .sections
            .iter()
            .any(|s| s.id == "provider" && s.state == "unavailable"));
        assert!(body.sections.iter().all(|s| !s.detail.is_empty()));
    }

    #[test]
    fn error_body_redacts_its_reason() {
        let body = ErrorBody::new("denied", "no").with_reason("password=hunter2");
        assert!(!body.reason.unwrap().contains("hunter2"));
    }

    #[test]
    fn models_body_lists_only_the_configured_model() {
        let runtime = ServerRuntimeConfig {
            base_url: "http://x/v1".into(),
            api_key_env: "K".into(),
            model: "deepseek-v4.1-flash".into(),
            workspace: std::path::PathBuf::from("."),
        };
        let body = models_body(&runtime, "g0i_openai");
        assert_eq!(body.current, "deepseek-v4.1-flash");
        assert_eq!(body.available, vec!["deepseek-v4.1-flash".to_string()]);
        assert_eq!(body.route, "g0i_openai");
    }

    #[test]
    fn tree_body_derives_a_parent_without_leaving_the_root() {
        let workspace = std::env::temp_dir();
        let listing = zion_tools::workspace::list(&workspace, ".", 5).unwrap();
        let root = tree_body(&workspace, listing, 5);
        assert_eq!(root.path, ".");
        assert!(root.parent.is_none());
        assert!(root.max_entries == 5);
    }
}
