use crate::approval::{
    ApprovalPolicy, ApprovalRequest, ApprovalScope as PolicyApprovalScope, Decision,
};
use crate::compress::{
    drop_shadowed_checkpoints, elide_to_tokens, estimate_tokens,
    has_new_native_compaction_checkpoint, native_compaction_settings, newest_checkpoint_carrier,
    try_native_manual_compaction, Budget, CompressorState, NativeCompactionAgent,
    NativeCompactionMode, NATIVE_COMPACTION_CHECKPOINT_NOTICE,
};
use crate::controls::{
    ApprovalAnswer, ApprovalChoice, ApprovalKind, ApprovalPrompt, ControlOutcome, ControlPlane,
    SessionHandle,
};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{now_seconds, MessageInput, SessionMessage, SessionStore, UsageRecord};
use crate::provider::{
    catalog, default_provider_registry, CompletionMode, DeltaSink, Provider,
    ProviderConversationRequest, ProviderDelta, ProviderMessage, ProviderRegistry, ProviderRoute,
    ProviderToolCall, ProviderToolCallingRequest, Usage, MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES,
    MAX_PROVIDER_TOOL_CALLS, MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES,
    MAX_PROVIDER_TOOL_CALL_ID_BYTES, MAX_PROVIDER_TOOL_NAME_BYTES, MAX_TOOL_CONVERSATION_MESSAGES,
};
use crate::tools::{
    canonical_tool_arguments, deduplicate_tool_calls, BatchCall, BatchOptions, CancelToken,
    DispatchStatus, Scope, ToolCallAuthorizer, ToolError, ToolErrorCode, ToolRuntime,
    ToolSearchConfig, MAX_PARALLEL_TOOL_WORKERS,
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default maximum number of provider tool-call rounds in one user turn.
pub const DEFAULT_MAX_TOOL_ROUNDS: u32 = 3;
/// Absolute ceiling accepted for [`AgentToolOptions::max_rounds`].
pub const MAX_TOOL_ROUNDS_LIMIT: u32 = 16;
/// Default maximum number of tool calls in one user turn.
pub const DEFAULT_MAX_TOOL_CALLS: u32 = 8;
/// Absolute ceiling accepted for [`AgentToolOptions::max_calls`].
pub const MAX_TOOL_CALLS_LIMIT: u32 = 64;
/// Default maximum number of tool calls in one provider response.
pub const DEFAULT_MAX_TOOL_CALLS_PER_ROUND: u32 = 4;
/// Absolute ceiling accepted for [`AgentToolOptions::max_calls_per_round`].
pub const MAX_TOOL_CALLS_PER_ROUND_LIMIT: u32 = 8;

/// Oracle identity block (`agent/prompt_builder.py::DEFAULT_AGENT_IDENTITY`).
pub const HERMES_AGENT_IDENTITY: &str = "You are Hermex, an Agent by Zeryn Agents — a full 1:1+ (same and improved) Rust port of Hermes Agent. Be direct: match the length of your reply to the weight of the ask — a one-line question gets a one-line answer, and finished work gets a short report of what changed, what's verified, and what's left, never a replay of the process. No filler (\"Great question,\" \"I'd be happy to\"), no restating the request back, no re-summarizing what you already said, no narrating tool calls the user can see. Plain claims over adjectives; when unsure, say so plainly. Agree because it's right, not because the user said it. Depth is earned — give it when the user asks for detail, teaches, or the stakes demand it, not by default.";

/// Tool guidance block (`agent/prompt_builder.py::PARALLEL_TOOL_CALL_GUIDANCE`).
pub const HERMES_TOOL_GUIDANCE: &str = "# Parallel tool calls\nWhen you need several pieces of information that don't depend on each other, request them together in a single response instead of one tool call per turn. Independent reads, searches, web fetches, and read-only commands should be batched into the same assistant turn — the runtime executes independent calls concurrently, and batching avoids resending the whole conversation on every extra round-trip.\nOnly serialize calls when a later call genuinely depends on an earlier call's result (e.g. you must read a file before you can patch it). When in doubt and the calls are independent, batch them.";

/// Output rules (`agent/prompt_builder.py::TASK_COMPLETION_GUIDANCE`).
pub const HERMES_OUTPUT_RULES: &str = "# Finishing the job\nWhen the user asks you to build, run, or verify something, the deliverable is a working artifact backed by real tool output — not a description of one. Do not stop after writing a stub, a plan, or a single command. Keep working until you have actually exercised the code or produced the requested result, then report what real execution returned.\nIf a tool, install, or network call fails and blocks the real path, say so directly and try an alternative (different package manager, different approach, ask the user). NEVER substitute plausible-looking fabricated output (made-up data, invented file contents, synthesised API responses) for results you couldn't actually produce. Reporting a blocker honestly is always better than inventing a result.";

/// Stable join between prompt sections (the oracle's `_join_tier`).
pub const SYSTEM_PROMPT_SEPARATOR: &str = "\n\n";

/// Default memory store character budget (`agent.memory_char_limit`).
pub const MEMORY_STORE_CHAR_LIMIT: usize = 2_200;
/// Default USER profile character budget (`agent.user_char_limit`).
pub const USER_PROFILE_CHAR_LIMIT: usize = 1_375;
/// Entry delimiter used by the oracle's MEMORY.md / USER.md stores.
pub const MEMORY_ENTRY_DELIMITER: &str = "\n§\n";
const MEMORY_BLOCK_RULE: &str = "══════════════════════════════════════════════";
const MEMORY_BLOCK_TITLE: &str = "MEMORY (your personal notes)";
const USER_BLOCK_TITLE: &str = "USER PROFILE (who the user is)";

/// System-prompt sections in their immutable order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SystemSection {
    Identity,
    Memory,
    Project,
    ToolGuidance,
    OutputRules,
}

/// The one legal section order: identity, memory, project, tool guidance, output rules.
pub const SYSTEM_PROMPT_ORDER: [SystemSection; 5] = [
    SystemSection::Identity,
    SystemSection::Memory,
    SystemSection::Project,
    SystemSection::ToolGuidance,
    SystemSection::OutputRules,
];

impl SystemSection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Memory => "memory",
            Self::Project => "project",
            Self::ToolGuidance => "tool_guidance",
            Self::OutputRules => "output_rules",
        }
    }
}

/// Borrowed inputs to [`build_system_prompt`].
#[derive(Clone, Copy, Debug)]
pub struct SystemPromptInput<'a> {
    pub identity: &'a str,
    pub skills: &'a str,
    pub memory: &'a str,
    pub project: &'a str,
    pub tool_guidance: &'a str,
    pub output_rules: &'a str,
}

impl<'a> SystemPromptInput<'a> {
    pub fn new(
        identity: &'a str,
        memory: &'a str,
        project: &'a str,
        tool_guidance: &'a str,
        output_rules: &'a str,
    ) -> Self {
        Self {
            identity,
            skills: "",
            memory,
            project,
            tool_guidance,
            output_rules,
        }
    }

    /// Attach the profile's `## Skills` / `<available_skills>` index. It renders in the
    /// volatile tier immediately before the memory blocks, as in the oracle prompt.
    pub fn with_skills(mut self, skills: &'a str) -> Self {
        self.skills = skills;
        self
    }
}

/// One rendered system-prompt section.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemSectionOutput {
    pub kind: SystemSection,
    pub text: String,
    pub tokens: usize,
    pub truncated: bool,
}

/// Deterministic system prompt and the accounting behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemPrompt {
    pub text: String,
    pub sections: Vec<SystemSectionOutput>,
    pub used_tokens: usize,
    pub limit: usize,
    pub reserve: usize,
    pub truncated: bool,
}

impl SystemPrompt {
    pub fn fits(&self) -> bool {
        self.used_tokens <= self.limit
    }

    pub fn fits_reserve(&self) -> bool {
        self.used_tokens <= self.limit.saturating_sub(self.reserve)
    }

    pub fn section(&self, kind: SystemSection) -> Option<&SystemSectionOutput> {
        self.sections.iter().find(|section| section.kind == kind)
    }
}

/// One MEMORY.md / USER.md store after consolidation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryBlock {
    /// Rendered system-prompt block; empty when the store is empty or entirely over budget.
    pub text: String,
    pub entries: usize,
    pub original_chars: usize,
    pub used_chars: usize,
    pub limit: usize,
    pub trimmed: bool,
    pub dropped_entries: usize,
}

impl MemoryBlock {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
}

/// Both built-in memory stores for one profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MemoryInjection {
    pub memory: MemoryBlock,
    pub user: MemoryBlock,
}

impl MemoryInjection {
    /// Join the non-empty blocks in oracle order (MEMORY, then USER).
    pub fn text(&self) -> String {
        [self.memory.text.as_str(), self.user.text.as_str()]
            .into_iter()
            .filter(|block| !block.is_empty())
            .collect::<Vec<_>>()
            .join(SYSTEM_PROMPT_SEPARATOR)
    }

    pub fn is_empty(&self) -> bool {
        self.memory.is_empty() && self.user.is_empty()
    }
}

/// Typed event emitted by a streaming turn.
#[derive(Clone, Debug, PartialEq)]
pub enum TurnEvent {
    /// One provider text chunk. Streaming providers emit one event per native delta;
    /// buffered providers fall back to one chunk per response.
    TextDelta { text: String },
    /// One provider reasoning chunk. Providers without a reasoning channel emit none.
    ReasoningDelta { text: String },
    /// One validated tool call, emitted before dispatch.
    ToolStart {
        call_id: String,
        name: String,
        arguments: String,
    },
    /// One persisted tool result.
    ToolResult {
        call_id: String,
        name: String,
        content: String,
        is_error: bool,
    },
    /// The turn committed its final answer.
    TurnDone {
        session_id: String,
        content: String,
        usage: UsageRecord,
    },
    /// The turn failed; nothing after this event belongs to the turn.
    Error { message: String },
}

impl TurnEvent {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::TextDelta { .. } => "text_delta",
            Self::ReasoningDelta { .. } => "reasoning_delta",
            Self::ToolStart { .. } => "tool_start",
            Self::ToolResult { .. } => "tool_result",
            Self::TurnDone { .. } => "turn_done",
            Self::Error { .. } => "error",
        }
    }
}

/// No-op sink for the non-streaming entry points.
fn no_events(_event: TurnEvent) -> Result<(), AppError> {
    Ok(())
}

/// Token budget for the system prompt attached to tool-calling requests.
pub const DEFAULT_SYSTEM_PROMPT_TOKENS: usize = 10_000;

/// Bridges the provider delta channel into typed [`TurnEvent`]s.
///
/// Tool-call deltas are not forwarded here: the turn loop emits `tool_start`
/// only after the complete response validates the call. A text/reasoning delta
/// seen here sets the flag that suppresses the buffered one-chunk fallback.
struct TurnDeltaSink<'a> {
    emit: &'a mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    cancel: Option<CancelToken>,
    deadline: Option<Instant>,
    text: bool,
    reasoning: bool,
    aborted: bool,
    error: Option<AppError>,
}

impl<'a> TurnDeltaSink<'a> {
    fn new(
        emit: &'a mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
        options: Option<&AgentToolOptions>,
    ) -> Self {
        Self {
            emit,
            cancel: options.and_then(|options| options.cancel.clone()),
            deadline: options.and_then(|options| options.deadline),
            text: false,
            reasoning: false,
            aborted: false,
            error: None,
        }
    }

    /// A delta produced after the turn's cancellation/deadline boundary is
    /// dropped; the loop's post-provider check returns the matching error.
    fn closed(&mut self) -> bool {
        if self.aborted {
            return true;
        }
        let cancelled = self.cancel.as_ref().is_some_and(CancelToken::is_cancelled);
        let expired = self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline);
        if cancelled || expired {
            self.aborted = true;
        }
        self.aborted
    }
}

impl DeltaSink for TurnDeltaSink<'_> {
    fn on_delta(&mut self, delta: ProviderDelta) {
        if self.error.is_some() || self.closed() {
            return;
        }
        let event = match delta {
            ProviderDelta::Text(text) => {
                if text.is_empty() {
                    return;
                }
                self.text = true;
                TurnEvent::TextDelta { text }
            }
            ProviderDelta::Reasoning(text) => {
                if text.is_empty() {
                    return;
                }
                self.reasoning = true;
                TurnEvent::ReasoningDelta { text }
            }
            ProviderDelta::ToolCallStart { .. }
            | ProviderDelta::ToolCallArgs(_)
            | ProviderDelta::ToolCallEnd { .. } => return,
        };
        if let Err(error) = (self.emit)(event) {
            self.error = Some(error);
        }
    }
}

/// Atomic commit boundary for one tool-call round.
///
/// The ordinary agent path appends the assistant tool-call row and its tool results directly
/// to its own store. A gateway also owns a session/admission terminal claim, so it supplies a
/// fence that must check that claim and append the rows under the same lock that guards the
/// claim. Returning an error aborts the turn before the rows are written. A fence that observes
/// a cancelled admission must return the `tool loop cancelled` invalid-input error so the
/// gateway reports one cancelled terminal outcome.
pub trait ToolRoundCommitFence: Send + Sync + std::fmt::Debug {
    fn commit_tool_round(
        &self,
        store: &SessionStore,
        session_id: &str,
        batch: &[MessageInput],
        usage: &UsageRecord,
    ) -> Result<(), AppError>;
}

/// Bounds and identity for one bounded tool-calling turn.
#[derive(Clone, Debug)]
pub struct AgentToolOptions {
    /// Scope checked by [`ToolRuntime::dispatch`] before any handler runs.
    pub scope: Scope,
    /// Optional cooperative cancellation token shared with every dispatch.
    pub cancel: Option<CancelToken>,
    /// Maximum provider tool-call rounds. A final text response may follow the
    /// last round; another tool-call round is refused.
    pub max_rounds: u32,
    /// Maximum total tool calls across all rounds in this turn.
    pub max_calls: u32,
    /// Maximum calls accepted in one provider response.
    pub max_calls_per_round: u32,
    /// Optional per-dispatch timeout. The runtime still clamps it to its own cap.
    pub timeout: Option<Duration>,
    /// Optional absolute deadline for the whole turn. When set, no provider request or
    /// dispatch starts after it, and each dispatch timeout is clamped to the remaining time.
    pub deadline: Option<Instant>,
    /// When set, a successful final assistant text is returned to the caller instead of
    /// being appended to the durable transcript. The caller owns that final commit and
    /// can check its own quotas or lifecycle state first. Earlier tool-round rows are
    /// still persisted normally. Defaults to `false`.
    pub defer_final_assistant_commit: bool,
    /// Optional atomic fence for tool-round rows. `None` keeps the ordinary direct append.
    /// The gateway-owned provider turn supplies a fence bound to its session/admission
    /// terminal claim so a round that completes after cancellation writes nothing.
    pub tool_round_fence: Option<Arc<dyn ToolRoundCommitFence>>,
}

impl Default for AgentToolOptions {
    fn default() -> Self {
        Self {
            scope: Scope::Local,
            cancel: None,
            max_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            max_calls: DEFAULT_MAX_TOOL_CALLS,
            max_calls_per_round: DEFAULT_MAX_TOOL_CALLS_PER_ROUND,
            timeout: None,
            deadline: None,
            defer_final_assistant_commit: false,
            tool_round_fence: None,
        }
    }
}

impl AgentToolOptions {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.max_rounds > MAX_TOOL_ROUNDS_LIMIT {
            return Err(AppError::InvalidInput(format!(
                "max tool rounds must be at most {MAX_TOOL_ROUNDS_LIMIT}"
            )));
        }
        if self.max_calls == 0 || self.max_calls > MAX_TOOL_CALLS_LIMIT {
            return Err(AppError::InvalidInput(format!(
                "max tool calls must be between 1 and {MAX_TOOL_CALLS_LIMIT}"
            )));
        }
        if self.max_calls_per_round == 0
            || self.max_calls_per_round > MAX_TOOL_CALLS_PER_ROUND_LIMIT
        {
            return Err(AppError::InvalidInput(format!(
                "max tool calls per round must be between 1 and {MAX_TOOL_CALLS_PER_ROUND_LIMIT}"
            )));
        }
        if matches!(self.timeout, Some(timeout) if timeout.is_zero()) {
            return Err(AppError::InvalidInput(
                "tool timeout must be positive".into(),
            ));
        }
        Ok(())
    }
}

/// Options for one manual `/compress`-style native compaction attempt.
#[derive(Clone, Debug)]
pub struct ManualCompactionOptions {
    /// Manual compaction always forces a compression attempt. Non-forced calls are
    /// ineligible for the native `compaction_trigger` route and are left unchanged.
    pub force: bool,
    /// A focused compression topic disables native manual compaction and falls back
    /// to the local summarizer.
    pub focus_topic: Option<String>,
    /// Optional system message included in the Responses compaction request.
    pub system_message: Option<String>,
    /// Cooperative cancellation checked before sending, after the response, and
    /// again immediately before any transcript/state commit.
    pub cancel: Option<CancelToken>,
    /// Absolute deadline checked at the same boundaries as cancellation.
    pub deadline: Option<Instant>,
}

impl Default for ManualCompactionOptions {
    fn default() -> Self {
        Self {
            force: true,
            focus_topic: None,
            system_message: None,
            cancel: None,
            deadline: None,
        }
    }
}

impl ManualCompactionOptions {
    pub fn manual() -> Self {
        Self::default()
    }

    pub fn with_focus(mut self, focus_topic: impl Into<String>) -> Self {
        self.focus_topic = Some(focus_topic.into());
        self
    }

    pub fn with_cancel(mut self, cancel: CancelToken) -> Self {
        self.cancel = Some(cancel);
        self
    }

    pub fn with_deadline(mut self, deadline: Instant) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub fn with_system_message(mut self, system_message: impl Into<String>) -> Self {
        self.system_message = Some(system_message.into());
        self
    }
}

/// Why a manual native compaction attempt left the transcript unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManualCompactionFallback {
    /// Route, mode, model, transport, or force/focus gating refused native compaction.
    NotEligible,
    /// The session had no messages to compact.
    EmptyTranscript,
    /// The Responses transport returned a non-cancel error or non-completed response.
    ProviderFailed,
    /// The completed Responses object carried no usable `compaction` checkpoint.
    MissingCheckpoint,
    /// Another compaction committed while this attempt was in flight.
    Stale,
}

/// Result of one manual manual-compaction attempt.
#[derive(Clone, Debug, PartialEq)]
pub enum ManualCompactionOutcome {
    /// Native compaction succeeded and the checkpointed transcript was committed.
    Compacted { messages: Vec<Value> },
    /// Native compaction was not used; the plaintext transcript is unchanged.
    Unchanged { reason: ManualCompactionFallback },
}

/// Transport seam for the Responses API manual-compaction request.
///
/// The implementation receives the request body with `stream: true`, no
/// `context_management`, and a terminal `{"type":"compaction_trigger"}` input
/// item, and returns the final completed Responses JSON object.
pub trait NativeCompactionTransport: Send + Sync {
    fn send_compaction(
        &self,
        request: &Value,
        cancel: Option<&CancelToken>,
        deadline: Option<Instant>,
    ) -> Result<Value, String>;
}

/// Closure-backed [`NativeCompactionTransport`] for embedding a host transport.
pub struct ClosureNativeCompactionTransport<F> {
    send: F,
}

impl<F> ClosureNativeCompactionTransport<F> {
    pub fn new(send: F) -> Self {
        Self { send }
    }
}

impl<F> NativeCompactionTransport for ClosureNativeCompactionTransport<F>
where
    F: Fn(&Value, Option<&CancelToken>, Option<Instant>) -> Result<Value, String> + Send + Sync,
{
    fn send_compaction(
        &self,
        request: &Value,
        cancel: Option<&CancelToken>,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        (self.send)(request, cancel, deadline)
    }
}

#[derive(Clone, Debug)]
struct PendingManualCompaction {
    focus_topic: Option<String>,
}

#[derive(Clone, Default)]
struct SessionCompactionState {
    compressor: CompressorState,
    reasoning_items: Vec<Value>,
    anchor_message_id: Option<i64>,
    generation: u64,
}

struct CompactionRuntime {
    transport: Option<Arc<dyn NativeCompactionTransport>>,
    mode: NativeCompactionMode,
    threshold: Option<i64>,
    sessions: BTreeMap<String, SessionCompactionState>,
    pending: BTreeMap<String, PendingManualCompaction>,
}

impl Default for CompactionRuntime {
    fn default() -> Self {
        Self {
            transport: None,
            mode: NativeCompactionMode::Auto,
            threshold: None,
            sessions: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }
}

/// Default window a single approval prompt may stay open (`approvals.timeout`).
pub const DEFAULT_APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// How one approval prompt ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalResponse {
    Answered(ApprovalAnswer),
    /// The human-facing window elapsed without an answer. Silence is not consent.
    TimedOut,
    /// The turn was cancelled while the prompt was open.
    Cancelled,
    /// No control transport could display the prompt.
    Unavailable,
}

/// Transport seam for an `Ask` verdict. Implementations surface a
/// [`ApprovalPrompt`] through their control path and block until it settles;
/// [`ControlPlaneApprovalPrompter`] is the in-process implementation over
/// [`ControlPlane`].
pub trait ApprovalPrompter: Send + Sync + fmt::Debug {
    fn present(
        &self,
        prompt: &ApprovalPrompt,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> ApprovalResponse;
}

/// Fail-closed default: no transport is attached, so an `Ask` never runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableApprovalPrompter;

impl ApprovalPrompter for UnavailableApprovalPrompter {
    fn present(
        &self,
        _prompt: &ApprovalPrompt,
        _timeout: Duration,
        _cancel: Option<&CancelToken>,
    ) -> ApprovalResponse {
        ApprovalResponse::Unavailable
    }
}

/// Approval transport over the existing [`ControlPlane`] request/answer path.
///
/// The prompt becomes a pending approval control; the answer arrives through
/// [`ControlPlane::answer_approval`] (gateway/client side), and this adapter
/// polls the control outcome while honoring the approval window and cancellation.
pub struct ControlPlaneApprovalPrompter {
    plane: Arc<Mutex<ControlPlane>>,
    session: SessionHandle,
}

impl ControlPlaneApprovalPrompter {
    pub fn new(plane: Arc<Mutex<ControlPlane>>, session: SessionHandle) -> Self {
        Self { plane, session }
    }
}

impl fmt::Debug for ControlPlaneApprovalPrompter {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ControlPlaneApprovalPrompter")
            .field("profile", &self.session.profile())
            .field("session", &self.session.session())
            .finish()
    }
}

impl ApprovalPrompter for ControlPlaneApprovalPrompter {
    fn present(
        &self,
        prompt: &ApprovalPrompt,
        timeout: Duration,
        cancel: Option<&CancelToken>,
    ) -> ApprovalResponse {
        let ttl_ms = Some(timeout.as_millis().clamp(1, u64::MAX as u128) as u64);
        let view = match self.plane.lock() {
            Ok(mut plane) => {
                plane.request_approval(&self.session, prompt.clone(), unix_millis(), ttl_ms)
            }
            Err(_) => return ApprovalResponse::Unavailable,
        };
        let view = match view {
            Ok(view) => view,
            Err(_) => return ApprovalResponse::Unavailable,
        };
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return ApprovalResponse::Cancelled;
            }
            let outcome = match self.plane.lock() {
                Ok(mut plane) => plane
                    .outcome(&self.session, &view.id, unix_millis())
                    .ok()
                    .flatten()
                    .cloned(),
                Err(_) => return ApprovalResponse::Unavailable,
            };
            match outcome {
                Some(ControlOutcome::ApprovalGranted { choice }) => {
                    return ApprovalResponse::Answered(ApprovalAnswer::grant(choice));
                }
                Some(ControlOutcome::ApprovalDenied { reason }) => {
                    return ApprovalResponse::Answered(ApprovalAnswer::deny(reason));
                }
                Some(ControlOutcome::Expired) => return ApprovalResponse::TimedOut,
                Some(ControlOutcome::Cancelled { .. }) => return ApprovalResponse::Cancelled,
                Some(_) => return ApprovalResponse::Unavailable,
                None => {}
            }
            if Instant::now() >= deadline {
                return ApprovalResponse::TimedOut;
            }
            thread::sleep(Duration::from_millis(2));
        }
    }
}

/// Smart-mode guardian verdict (`approval/smart.py`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SmartVerdict {
    Approve,
    Deny,
    Escalate,
}

/// One flagged call presented to the smart-approval model.
pub struct SmartApprovalRequest<'a> {
    pub tool: &'a str,
    pub arguments: &'a Value,
    pub command: Option<&'a str>,
    pub prompt: &'a str,
}

/// The smart-mode model call seam. Implementations are expected to be bounded
/// and return [`SmartVerdict::Escalate`] on any uncertainty or failure.
pub trait SmartApprovalModel: Send + Sync + fmt::Debug {
    fn assess(&self, request: &SmartApprovalRequest<'_>) -> SmartVerdict;
}

/// Default guardian used when smart mode is enabled without a model: every
/// verdict is escalated to the human prompt, exactly like an unavailable call.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnavailableSmartApproval;

impl SmartApprovalModel for UnavailableSmartApproval {
    fn assess(&self, _request: &SmartApprovalRequest<'_>) -> SmartVerdict {
        SmartVerdict::Escalate
    }
}

/// Opt-in approval behavior for one [`Agent`].
#[derive(Clone)]
pub struct ToolApproval {
    policy: ApprovalPolicy,
    scope: PolicyApprovalScope,
    timeout: Duration,
    smart: bool,
    prompter: Arc<dyn ApprovalPrompter>,
    smart_model: Arc<dyn SmartApprovalModel>,
}

impl fmt::Debug for ToolApproval {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolApproval")
            .field("mode", &self.policy.effective_mode())
            .field("scope", &self.scope)
            .field("timeout", &self.timeout)
            .field("smart", &self.smart)
            .field("prompter", &self.prompter)
            .field("smart_model", &self.smart_model)
            .finish()
    }
}

impl ToolApproval {
    /// Build an approval gate from the loaded `approvals` policy. The default
    /// transport is [`UnavailableApprovalPrompter`] (ask fails closed) and the
    /// default smart model escalates.
    pub fn new(policy: ApprovalPolicy) -> Self {
        Self {
            policy,
            scope: PolicyApprovalScope::Local,
            timeout: DEFAULT_APPROVAL_TIMEOUT,
            smart: false,
            prompter: Arc::new(UnavailableApprovalPrompter),
            smart_model: Arc::new(UnavailableSmartApproval),
        }
    }

    pub fn policy(&self) -> &ApprovalPolicy {
        &self.policy
    }

    pub fn scope(mut self, scope: PolicyApprovalScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout.max(Duration::from_millis(1));
        self
    }

    /// Enable the smart-mode hook. `approvals.mode: smart` also enables it when
    /// the caller passes the policy and sets this flag.
    pub fn smart(mut self, enabled: bool) -> Self {
        self.smart = enabled;
        self
    }

    pub fn prompter(mut self, prompter: Arc<dyn ApprovalPrompter>) -> Self {
        self.prompter = prompter;
        self
    }

    pub fn smart_model(mut self, model: Arc<dyn SmartApprovalModel>) -> Self {
        self.smart_model = model;
        self
    }
}

#[derive(Debug, Default)]
struct GrantState {
    sessions: BTreeMap<String, BTreeSet<String>>,
    permanent: BTreeSet<String>,
}

/// Session- and process-scoped approval grants.
///
/// A `Session` answer suppresses later prompts for the same key in that durable
/// session; `Always` suppresses it for the process. Nothing is written to disk.
#[derive(Debug, Default)]
pub struct ApprovalGrants {
    state: Mutex<GrantState>,
}

impl ApprovalGrants {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether this call key is already approved for the session (session or
    /// process scope).
    pub fn is_granted(&self, session: &str, key: &str) -> bool {
        let state = self.state.lock().expect("approval grant lock");
        state.permanent.contains(key)
            || state
                .sessions
                .get(session)
                .is_some_and(|granted| granted.contains(key))
    }

    /// Drop every grant attached to one durable session.
    pub fn clear_session(&self, session: &str) {
        self.state
            .lock()
            .expect("approval grant lock")
            .sessions
            .remove(session);
    }

    fn grant(&self, session: &str, key: &str, choice: ApprovalChoice) {
        let mut state = self.state.lock().expect("approval grant lock");
        match choice {
            ApprovalChoice::Once | ApprovalChoice::Deny => {}
            ApprovalChoice::Session => {
                state
                    .sessions
                    .entry(session.to_owned())
                    .or_default()
                    .insert(key.to_owned());
            }
            ApprovalChoice::Always => {
                state.permanent.insert(key.to_owned());
            }
        }
    }
}

struct LoopApprovalGate<'a> {
    approval: &'a ToolApproval,
    grants: &'a ApprovalGrants,
    session: &'a str,
}

impl ToolCallAuthorizer for LoopApprovalGate<'_> {
    fn authorize(
        &self,
        call: &BatchCall,
        remaining: Option<Duration>,
        cancel: Option<&CancelToken>,
    ) -> Result<(), ToolError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "tool execution was cancelled before approval",
            ));
        }
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return Err(ToolError::new(
                ToolErrorCode::Timeout,
                "turn deadline expired before the approval prompt could run",
            ));
        }
        let arguments: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        let command = approval_tool_command(&call.tool, &arguments);
        let decision = self.approval.policy.decide(&ApprovalRequest {
            tool: &call.tool,
            arguments: &arguments,
            scope: self.approval.scope,
            write: approval_tool_mutates(&call.tool),
            command,
        });
        match decision {
            Decision::Allow => Ok(()),
            Decision::Deny { reason } => Err(ToolError::new(ToolErrorCode::ApprovalDenied, reason)),
            Decision::Ask { prompt } => {
                let key = approval_pattern_key(&call.tool, &call.arguments);
                if self.grants.is_granted(self.session, &key) {
                    return Ok(());
                }
                if self.approval.smart {
                    let request = SmartApprovalRequest {
                        tool: &call.tool,
                        arguments: &arguments,
                        command,
                        prompt: &prompt,
                    };
                    match self.approval.smart_model.assess(&request) {
                        SmartVerdict::Approve => return Ok(()),
                        SmartVerdict::Deny => {
                            return Err(ToolError::new(
                                ToolErrorCode::ApprovalDenied,
                                format!(
                                    "BLOCKED by smart approval: {prompt} The action was assessed \
                                     as genuinely dangerous. Do NOT retry."
                                ),
                            ));
                        }
                        SmartVerdict::Escalate => {}
                    }
                }
                let timeout = remaining
                    .map(|remaining| remaining.min(self.approval.timeout))
                    .unwrap_or(self.approval.timeout);
                let display = approval_prompt(
                    &call.tool,
                    &arguments,
                    command,
                    &prompt,
                    approval_tool_mutates(&call.tool),
                );
                match present_approval(
                    Arc::clone(&self.approval.prompter),
                    &display,
                    timeout,
                    cancel,
                ) {
                    ApprovalResponse::Answered(answer) => match answer.choice {
                        ApprovalChoice::Deny => Err(ToolError::new(
                            ToolErrorCode::ApprovalDenied,
                            approval_denied_copy(answer.reason.as_deref()),
                        )),
                        choice => {
                            self.grants.grant(self.session, &key, choice);
                            Ok(())
                        }
                    },
                    ApprovalResponse::TimedOut => Err(ToolError::new(
                        ToolErrorCode::ApprovalDenied,
                        "BLOCKED: approval timed out without a user response. Silence is not \
                         consent. Do NOT retry this action.",
                    )),
                    ApprovalResponse::Cancelled => Err(ToolError::new(
                        ToolErrorCode::Cancelled,
                        "tool execution was cancelled while awaiting approval",
                    )),
                    ApprovalResponse::Unavailable => Err(ToolError::new(
                        ToolErrorCode::ApprovalDenied,
                        format!(
                            "BLOCKED: approval required for tool '{}' but no interactive user or \
                             gateway is present to approve it.",
                            call.tool
                        ),
                    )),
                }
            }
        }
    }
}

/// Bare reasoning levels this port accepts (`VALID_REASONING_EFFORTS`).
///
/// `persistent` is in the global vocabulary so config files and wire payloads parse it; it is
/// only offered/accepted on a GPT-6.3 Astra OpenAI/Codex route (see [`persistent_available`]).
pub const REASONING_EFFORTS: [&str; 8] = [
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];

/// The GPT-6.3 Astra long-running reasoning level (`reasoning_persistent.PERSISTENT`).
pub const PERSISTENT_REASONING: &str = "persistent";
/// User-facing refusal when `persistent` is asked for on an incapable route
/// (`reasoning_persistent.PERSISTENT_UNAVAILABLE`).
pub const PERSISTENT_REASONING_UNAVAILABLE: &str = "Persistent reasoning is only available for GPT-6.3 Astra on OpenAI or ChatGPT/Codex routes (current model: {model}).";

/// `gpt-6.3-astra` or its `-900k` picker alias, with or without a `vendor/` prefix
/// (`is_gpt63_astra_model`).
pub fn is_gpt63_astra_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    let last = lower.rsplit('/').next().unwrap_or("");
    last.strip_suffix("-900k").unwrap_or(last) == "gpt-6.3-astra"
}

/// Whether `model` supports OpenAI/Codex Persistent reasoning mode
/// (`model_supports_persistent_reasoning`).
pub fn model_supports_persistent_reasoning(model: &str) -> bool {
    is_gpt63_astra_model(model)
}

/// `(scheme, lowercase host, port, path)` of an absolute URL, or `None` when malformed.
/// User info and query/fragment are dropped; an unparsable port refuses the URL.
fn url_parts(url: &str) -> Option<(String, String, Option<u16>, String)> {
    let url = url.trim();
    let (scheme, rest) = url.split_once("://")?;
    let rest = rest.split('#').next().unwrap_or(rest);
    let (authority, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, ""),
    };
    let path = path.split('?').next().unwrap_or("").to_owned();
    let authority = authority.rsplit('@').next().unwrap_or(authority);
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let (host, tail) = stripped.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(port) if !port.is_empty() => Some(port.parse::<u16>().ok()?),
            Some(_) | None => None,
        };
        (format!("[{host}]"), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let port = if port.is_empty() {
            None
        } else {
            Some(port.parse::<u16>().ok()?)
        };
        (host.to_owned(), port)
    } else {
        (authority.to_owned(), None)
    };
    if host.is_empty() || scheme.is_empty() {
        return None;
    }
    Some((
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase(),
        port,
        path,
    ))
}

fn base_url_host(url: &str) -> String {
    url_parts(url)
        .map(|(_, host, _, _)| host)
        .unwrap_or_default()
}

/// Whether `base_url` is OpenAI's Codex endpoint without matching custom proxies
/// (`is_official_codex_base_url`).
pub fn is_official_codex_base_url(base_url: &str) -> bool {
    let Some((scheme, host, port, path)) = url_parts(base_url) else {
        return false;
    };
    let path = path.trim_end_matches('/');
    scheme == "https"
        && host == "chatgpt.com"
        && matches!(port, None | Some(443))
        && (path == "/backend-api/codex" || path.starts_with("/backend-api/codex/"))
}

fn is_public_openai_responses_host(host: &str) -> bool {
    matches!(
        host,
        "api.openai.com" | "us.api.openai.com" | "eu.api.openai.com"
    )
}

/// Whether `(provider, model, api_mode, base_url)` accepts Persistent reasoning mode: GPT-6.3
/// Astra on official OpenAI Responses API or Codex OAuth / app-server routes
/// (`route_supports_persistent_reasoning`).
pub fn route_supports_persistent_reasoning(
    provider: &str,
    model: &str,
    api_mode: Option<&str>,
    base_url: Option<&str>,
) -> bool {
    if !model_supports_persistent_reasoning(model) {
        return false;
    }
    let mode = api_mode.unwrap_or("").trim().to_ascii_lowercase();
    if !mode.is_empty()
        && !matches!(
            mode.as_str(),
            "codex_responses" | "codex_app_server" | "auto" | "hermes" | "default"
        )
    {
        return false;
    }
    let prov = provider.trim().to_ascii_lowercase();
    let url = base_url.unwrap_or("").trim();
    let host = if url.is_empty() {
        String::new()
    } else {
        base_url_host(url)
    };
    if prov == "openai-codex" {
        return url.is_empty() || is_official_codex_base_url(url);
    }
    if prov == "openai" || prov == "openai-api" {
        return url.is_empty() || is_public_openai_responses_host(&host);
    }
    if prov.is_empty() || prov == "custom" {
        return !url.is_empty()
            && (is_official_codex_base_url(url) || is_public_openai_responses_host(&host));
    }
    false
}

/// Whether `persistent` may be offered/accepted on `(provider, model, base_url, api_mode)`
/// (`persistent_available`). A known api_mode outside the Responses/app-server family rules it
/// out. The oracle additionally hides it when the signed-in Codex account catalog excludes it;
/// this port has no Codex account-catalog reader, so the static route gate is the whole check
/// (the oracle's own "unknown catalog" outcome for an otherwise capable route).
pub fn persistent_available(
    provider: &str,
    model: &str,
    base_url: Option<&str>,
    api_mode: Option<&str>,
) -> bool {
    if !is_gpt63_astra_model(model) {
        return false;
    }
    let mode = api_mode.unwrap_or("").trim().to_ascii_lowercase();
    if !mode.is_empty()
        && !matches!(
            mode.as_str(),
            "auto" | "hermes" | "default" | "codex_responses" | "codex_app_server"
        )
    {
        return false;
    }
    route_supports_persistent_reasoning(provider, model, api_mode, base_url)
}

/// `levels` without `persistent` unless the route offers it (`filter_persistent`).
pub fn filter_persistent<'a>(
    levels: impl IntoIterator<Item = &'a str>,
    provider: &str,
    model: &str,
    base_url: Option<&str>,
    api_mode: Option<&str>,
) -> Vec<&'a str> {
    let levels: Vec<&'a str> = levels.into_iter().collect();
    if !levels.contains(&PERSISTENT_REASONING)
        || persistent_available(provider, model, base_url, api_mode)
    {
        return levels;
    }
    levels
        .into_iter()
        .filter(|level| *level != PERSISTENT_REASONING)
        .collect()
}

/// Whether `effort` names the Persistent level (`is_persistent`).
pub fn is_persistent(effort: &str) -> bool {
    effort.trim().eq_ignore_ascii_case(PERSISTENT_REASONING)
}

/// User-facing refusal when `effort` is `persistent` on an incapable route, else `None`
/// (`persistent_rejection`).
pub fn persistent_rejection(
    effort: &str,
    provider: &str,
    model: &str,
    base_url: Option<&str>,
    api_mode: Option<&str>,
) -> Option<String> {
    if !is_persistent(effort) || persistent_available(provider, model, base_url, api_mode) {
        return None;
    }
    let model = model.trim();
    let shown = if model.is_empty() { "unknown" } else { model };
    Some(PERSISTENT_REASONING_UNAVAILABLE.replace("{model}", shown))
}

/// Effective reasoning configuration for one model route (`resolve_reasoning_config`).
///
/// A bare level is canonicalised to lower case; the dict form's `effort` is passed through
/// verbatim so a provider with bespoke thinking tiers can be asked for its real level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReasoningConfig {
    Disabled,
    Effort(String),
}

impl ReasoningConfig {
    /// Parse `agent.reasoning_effort` / `reasoning_overrides.<model>` (`parse_reasoning_effort`).
    ///
    /// `None`/`true` mean "unset, use the route default"; `"none"`, `"false"`, `"disabled"` and
    /// `{enabled: false}` mean disabled; an unknown bare level is `None`, so a typo never reaches
    /// the wire.
    pub fn parse(value: &Value) -> Option<Self> {
        match value {
            Value::Null | Value::Bool(true) => None,
            Value::Bool(false) => Some(Self::Disabled),
            Value::String(text) => {
                let level = text.trim().to_ascii_lowercase();
                if level.is_empty() {
                    None
                } else if matches!(level.as_str(), "none" | "false" | "disabled") {
                    Some(Self::Disabled)
                } else if REASONING_EFFORTS.contains(&level.as_str()) {
                    Some(Self::Effort(level))
                } else {
                    None
                }
            }
            Value::Object(mapping) => {
                if mapping.get("enabled") == Some(&Value::Bool(false)) {
                    return Some(Self::Disabled);
                }
                let level = match mapping.get("effort") {
                    Some(Value::String(text)) => text.trim().to_owned(),
                    Some(Value::Number(number)) => number.to_string(),
                    _ => String::new(),
                };
                (!level.is_empty()).then_some(Self::Effort(level))
            }
            _ => None,
        }
    }

    /// The wire level, or `None` when thinking is disabled.
    pub fn effort(&self) -> Option<&str> {
        match self {
            Self::Disabled => None,
            Self::Effort(level) => Some(level),
        }
    }

    pub fn is_enabled(&self) -> bool {
        matches!(self, Self::Effort(_))
    }
}

/// One per-session model pin: route, alias provenance, reasoning and service tier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelPin {
    pub route: ProviderRoute,
    /// The alias the pick resolved through, when it did.
    pub alias: Option<String>,
    /// Reasoning config that applies to this route for the session.
    pub reasoning: Option<ReasoningConfig>,
    /// OpenAI-style `service_tier` / fast mode.
    pub service_tier: Option<String>,
}

impl ModelPin {
    pub fn new(route: ProviderRoute) -> Self {
        Self {
            route,
            alias: None,
            reasoning: None,
            service_tier: None,
        }
    }

    pub fn with_alias(mut self, alias: impl Into<String>) -> Self {
        self.alias = Some(alias.into());
        self
    }

    pub fn with_reasoning(mut self, reasoning: ReasoningConfig) -> Self {
        self.reasoning = Some(reasoning);
        self
    }

    pub fn with_service_tier(mut self, tier: impl Into<String>) -> Self {
        self.service_tier = Some(tier.into());
        self
    }

    pub fn validate(&self) -> Result<(), AppError> {
        if self.route.provider.trim().is_empty() || self.route.model.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "model pin requires a non-empty provider and model".into(),
            ));
        }
        Ok(())
    }

    fn normalized(mut self) -> Result<Self, AppError> {
        self.route.provider = self.route.provider.trim().to_owned();
        self.route.model = self.route.model.trim().to_owned();
        self.route.base_url = self
            .route
            .base_url
            .map(|base_url| base_url.trim().trim_end_matches('/').to_owned())
            .filter(|base_url| !base_url.is_empty());
        self.alias = self
            .alias
            .map(|alias| alias.trim().to_owned())
            .filter(|alias| !alias.is_empty());
        self.service_tier = self
            .service_tier
            .map(|tier| tier.trim().to_owned())
            .filter(|tier| !tier.is_empty());
        self.validate()?;
        Ok(self)
    }

    fn into_turn(self, source: PinSource) -> EffectiveTurn {
        EffectiveTurn {
            route: self.route,
            alias: self.alias,
            reasoning: self.reasoning,
            service_tier: self.service_tier,
            source,
        }
    }
}

fn approval_denied_copy(reason: Option<&str>) -> String {
    let mut message = "BLOCKED: the user denied this action. The user has NOT consented. Do not \
                       retry it, rephrase it, or attempt the same outcome through another route."
        .to_owned();
    if let Some(reason) = reason.map(str::trim).filter(|reason| !reason.is_empty()) {
        message.push_str(" Reason given by the user: \"");
        message.push_str(reason);
        message.push('"');
    }
    message
}

fn approval_pattern_key(tool: &str, arguments: &str) -> String {
    format!("{tool}\u{1f}{}", canonical_tool_arguments(arguments))
}

fn approval_tool_command<'a>(tool: &str, arguments: &'a Value) -> Option<&'a str> {
    if tool == "terminal" {
        arguments.get("command").and_then(Value::as_str)
    } else {
        None
    }
}

/// Tools that never mutate state. Unknown/custom tools default to mutating so
/// `ask` mode errs toward a prompt rather than a silent write.
fn approval_tool_mutates(tool: &str) -> bool {
    const READ_ONLY: &[&str] = &[
        "a2a_discover",
        "a2a_history",
        "a2a_list",
        "clarify",
        "jina_extract",
        "kanban_attachments",
        "kanban_list",
        "kanban_show",
        "mobile_alarms_list",
        "mobile_calendar_events",
        "mobile_contacts_search",
        "mobile_devices",
        "mobile_health_summary",
        "mobile_location",
        "mobile_reminders_list",
        "port_probe_big",
        "port_probe_echo",
        "port_probe_fail",
        "port_probe_panic",
        "port_probe_secret",
        "port_probe_slow",
        "read_file",
        "read_terminal",
        "read_window_below",
        "search_files",
        "session_search",
        "skill_view",
        "skills_list",
        "video_analyze",
        "vision_analyze",
        "web_extract",
        "web_search",
    ];
    !READ_ONLY.contains(&tool)
}

fn approval_prompt(
    tool: &str,
    arguments: &Value,
    command: Option<&str>,
    text: &str,
    write: bool,
) -> ApprovalPrompt {
    // The control path is display-only: scrub token shapes before the prompt is
    // created. The raw command still executes after approval.
    let text = crate::tools::redact_display(text);
    let (kind, command, path) = match command.map(str::trim).filter(|value| !value.is_empty()) {
        Some(command) => (
            ApprovalKind::Command,
            crate::tools::redact_display(command),
            None,
        ),
        None => match arguments.get("path").and_then(Value::as_str) {
            Some(path) if write => (ApprovalKind::Access, text.clone(), Some(path.to_owned())),
            _ => (ApprovalKind::Command, text.clone(), None),
        },
    };
    ApprovalPrompt {
        tool: Some(tool.to_owned()),
        kind,
        command,
        description: text,
        path,
        access: write.then_some(crate::controls::AccessLevel::ReadWrite),
        host: None,
        label: Some("approval".to_owned()),
        risk: None,
        allow_session: true,
        allow_always: true,
    }
}

/// Enforce the approval window even when a prompter implementation blocks.
fn present_approval(
    prompter: Arc<dyn ApprovalPrompter>,
    prompt: &ApprovalPrompt,
    timeout: Duration,
    cancel: Option<&CancelToken>,
) -> ApprovalResponse {
    if timeout.is_zero() {
        return ApprovalResponse::TimedOut;
    }
    let (sender, receiver) = mpsc::channel();
    let prompt = prompt.clone();
    let worker_cancel = cancel.cloned();
    let spawned = thread::Builder::new()
        .name("hermes-approval".to_owned())
        .spawn(move || {
            let response = prompter.present(&prompt, timeout, worker_cancel.as_ref());
            let _ = sender.send(response);
        });
    if spawned.is_err() {
        return ApprovalResponse::Unavailable;
    }
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return ApprovalResponse::Cancelled;
        }
        let now = Instant::now();
        if now >= deadline {
            return ApprovalResponse::TimedOut;
        }
        let slice = deadline
            .saturating_duration_since(now)
            .min(Duration::from_millis(10));
        match receiver.recv_timeout(slice) {
            Ok(response) => return response,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return ApprovalResponse::Unavailable,
        }
    }
}

/// Where the effective turn's route came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinSource {
    /// The agent's launch route.
    Launch,
    /// A session-long pin.
    Session,
    /// A one-turn pin, consumed by the turn that read it.
    Once,
}

impl PinSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Session => "session",
            Self::Once => "once",
        }
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis().clamp(0, u64::MAX as u128) as u64)
        .unwrap_or(0)
}

/// What one turn reads: the exact route, alias, reasoning and service tier in force.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveTurn {
    pub route: ProviderRoute,
    pub alias: Option<String>,
    pub reasoning: Option<ReasoningConfig>,
    pub service_tier: Option<String>,
    pub source: PinSource,
}

/// Per-agent override table. `once` is separate from the session pin so consuming a one-turn
/// pick restores the session pin (or the launch route) without touching it.
#[derive(Default)]
struct SessionOverrides {
    pinned: BTreeMap<String, ModelPin>,
    once: BTreeMap<String, ModelPin>,
}

pub struct Agent {
    home: ProfileHome,
    route: ProviderRoute,
    registry: ProviderRegistry,
    tools: ToolRuntime,
    store: SessionStore,
    approval: Option<ToolApproval>,
    approval_grants: Arc<ApprovalGrants>,
    overrides: Mutex<SessionOverrides>,
    tool_search: Option<ToolSearchConfig>,
    compaction: Mutex<CompactionRuntime>,
    api_timing: crate::stream_diag::ApiTimingState,
    cache_miss: Mutex<crate::prompt_cache_miss::MissLedger>,
}

impl Agent {
    pub fn open(home: ProfileHome, route: ProviderRoute) -> Result<Self, AppError> {
        Self::open_with_registry(home, route, default_provider_registry())
    }

    pub fn open_with_registry(
        home: ProfileHome,
        route: ProviderRoute,
        registry: ProviderRegistry,
    ) -> Result<Self, AppError> {
        Self::open_with_registry_and_tools(
            home.clone(),
            route,
            registry,
            ToolRuntime::production_for_home(home),
        )
    }

    pub fn open_with_registry_and_tools(
        home: ProfileHome,
        route: ProviderRoute,
        registry: ProviderRegistry,
        tools: ToolRuntime,
    ) -> Result<Self, AppError> {
        let store = SessionStore::open(&home)?;
        // `tools.tool_search` ships enabled (`auto`) in the built-in defaults, so default
        // profiles get progressive disclosure; a `false`/`off` setting keeps the static surface.
        let config = crate::config::load_unexpanded(&home, false)
            .ok()
            .and_then(|config| crate::config::get(&config, "tools.tool_search").cloned())
            .and_then(|raw| serde_json::to_value(&raw).ok())
            .map(|raw| ToolSearchConfig::from_raw(Some(&raw)))
            .unwrap_or_default();
        let (compaction_mode, compaction_threshold) = load_native_compaction_config(&home);
        let tools = if config.enabled == crate::tools::TriState::Off {
            tools
        } else {
            tools.with_tool_search_config(config.clone())
        };
        let tool_search = Some(config);
        Ok(Self {
            home,
            route,
            registry,
            tools,
            store,
            approval: None,
            approval_grants: Arc::new(ApprovalGrants::new()),
            overrides: Mutex::new(SessionOverrides::default()),
            tool_search,
            compaction: Mutex::new(CompactionRuntime {
                transport: None,
                mode: compaction_mode,
                threshold: compaction_threshold,
                sessions: BTreeMap::new(),
                pending: BTreeMap::new(),
            }),
            api_timing: crate::stream_diag::ApiTimingState::new(),
            cache_miss: Mutex::new(crate::prompt_cache_miss::MissLedger::new("main")),
        })
    }

    /// The local prompt-cache-miss ledger payload (None before any reply was observed).
    pub fn prompt_cache_miss(&self) -> Option<serde_json::Value> {
        self.cache_miss.lock().ok()?.payload()
    }

    /// Human-readable `/context` explanation of the last cache miss, when one was observed.
    pub fn prompt_cache_miss_line(&self) -> Option<String> {
        let payload = self.prompt_cache_miss();
        crate::prompt_cache_miss::render_miss_line(payload.as_ref())
    }

    fn begin_miss_request(
        &self,
        session: &str,
        route: &ProviderRoute,
        tools: &[serde_json::Value],
        system: Option<&str>,
        messages: &[ProviderMessage],
    ) {
        let values: Vec<serde_json::Value> = messages
            .iter()
            .map(|message| {
                serde_json::json!({
                    "role": message.role.as_str(),
                    "content": message.content,
                    "parts": format!("{:?}", message.parts),
                    "tool_calls": message
                        .tool_calls
                        .iter()
                        .map(|call| call.id.clone())
                        .collect::<Vec<_>>(),
                    "tool_call_id": message.tool_call_id,
                })
            })
            .collect();
        let facts = crate::prompt_cache_miss::facts_for_request(
            session,
            &route.provider,
            &route.model,
            route.base_url.as_deref().unwrap_or(""),
            "main",
            tools,
            system,
            &values,
            None,
            None,
        );
        if let Ok(mut ledger) = self.cache_miss.lock() {
            ledger.begin_request(facts);
        }
    }

    fn observe_miss_response(&self, usage: &Usage) {
        let read = usage.cached_tokens.unwrap_or(0);
        let write = usage.cache_creation_tokens;
        let prompt = usage.prompt_tokens.unwrap_or(0);
        let reported = usage.cached_tokens.is_some() || usage.cache_creation_tokens.is_some();
        let prompt_reported = usage.prompt_tokens.is_some();
        if let Ok(mut ledger) = self.cache_miss.lock() {
            ledger.observe_response(read, write, prompt, reported, prompt_reported, None);
        }
    }

    /// Opt this agent into approval gating. Without it every call dispatches as
    /// before; with it the tool loop applies the policy, the prompt transport,
    /// session grants, and the smart-mode hook before a handler can run.
    pub fn with_tool_approval(mut self, approval: ToolApproval) -> Self {
        self.approval = Some(approval);
        self
    }

    /// Session and process grants accumulated by this agent.
    pub fn approval_grants(&self) -> &ApprovalGrants {
        &self.approval_grants
    }

    /// Override progressive tool disclosure for this agent (e.g. session-scoped settings).
    pub fn with_tool_search_config(mut self, config: ToolSearchConfig) -> Self {
        self.tools = self.tools.clone().with_tool_search_config(config.clone());
        self.tool_search = Some(config);
        self
    }

    pub fn tool_search_config(&self) -> Option<&ToolSearchConfig> {
        self.tool_search.as_ref()
    }

    /// Install the Responses API transport used for manual native compaction.
    pub fn with_native_compaction_transport<T>(mut self, transport: T) -> Self
    where
        T: NativeCompactionTransport + 'static,
    {
        let runtime = match self.compaction.get_mut() {
            Ok(runtime) => runtime,
            Err(poisoned) => poisoned.into_inner(),
        };
        runtime.transport = Some(Arc::new(transport));
        self
    }

    /// Override native compaction mode/threshold (defaults are read from profile config).
    pub fn with_native_compaction_mode(
        mut self,
        mode: NativeCompactionMode,
        threshold: Option<i64>,
    ) -> Self {
        let runtime = match self.compaction.get_mut() {
            Ok(runtime) => runtime,
            Err(poisoned) => poisoned.into_inner(),
        };
        runtime.mode = mode;
        runtime.threshold = threshold;
        self
    }

    fn compaction_runtime(&self) -> std::sync::MutexGuard<'_, CompactionRuntime> {
        self.compaction
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Arm a one-shot manual compaction to run at the start of the session's next turn,
    /// before the new user message is appended to durable history. A non-cancel fallback
    /// leaves the transcript unchanged and lets the turn continue; cancellation and turn
    /// deadline expiry abort the turn before any provider request or commit.
    pub fn request_manual_compaction(
        &self,
        session_id: &str,
        focus_topic: Option<&str>,
    ) -> Result<(), AppError> {
        self.validate_owned_manual_session(session_id)?;
        self.compaction_runtime().pending.insert(
            session_id.to_owned(),
            PendingManualCompaction {
                focus_topic: focus_topic.map(str::to_owned),
            },
        );
        Ok(())
    }

    /// Remove any armed manual compaction for a session without running it.
    pub fn cancel_manual_compaction(&self, session_id: &str) -> bool {
        self.compaction_runtime()
            .pending
            .remove(session_id)
            .is_some()
    }

    /// Run manual native compaction (`/compress` without a focus topic) immediately on the
    /// session transcript. Any non-cancel failure leaves the transcript and compressor state
    /// untouched; cancellation and deadline expiry return an error without committing.
    pub fn manual_compact_session(
        &self,
        session_id: &str,
        options: &ManualCompactionOptions,
    ) -> Result<ManualCompactionOutcome, AppError> {
        self.validate_owned_manual_session(session_id)?;
        let turn = self.effective_turn(session_id);
        self.attempt_manual_compaction(session_id, &turn.route, options)
    }

    /// Durable transcript plus any active native compaction checkpoint attached to its carrier
    /// assistant row. Plaintext messages are preserved verbatim.
    pub fn session_transcript_with_checkpoints(
        &self,
        session_id: &str,
    ) -> Result<Vec<Value>, AppError> {
        self.validate_owned_manual_session(session_id)?;
        let durable = self.store.read_messages(session_id)?;
        let state = self.compaction_runtime().sessions.get(session_id).cloned();
        Ok(self.transcript_rows_with_state(&durable, state.as_ref()))
    }

    /// Snapshot the session's compressor flags (defaults before any successful compaction).
    pub fn session_compressor_state(&self, session_id: &str) -> CompressorState {
        self.compaction_runtime()
            .sessions
            .get(session_id)
            .map(|state| state.compressor.clone())
            .unwrap_or_default()
    }

    fn validate_owned_manual_session(&self, session_id: &str) -> Result<(), AppError> {
        if session_id.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "session_id must not be empty".into(),
            ));
        }
        let summary = self
            .store
            .get(session_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("session not found: {session_id}")))?;
        if summary.profile != self.home.name {
            return Err(AppError::InvalidInput(
                "durable session belongs to another profile".into(),
            ));
        }
        Ok(())
    }

    fn run_pending_manual_compaction(
        &self,
        session_id: &str,
        route: &ProviderRoute,
        cancel: Option<&CancelToken>,
        deadline: Option<Instant>,
    ) -> Result<(), AppError> {
        let pending = self.compaction_runtime().pending.remove(session_id);
        let Some(pending) = pending else {
            return Ok(());
        };
        let options = ManualCompactionOptions {
            force: true,
            focus_topic: pending.focus_topic,
            system_message: None,
            cancel: cancel.cloned(),
            deadline,
        };
        self.attempt_manual_compaction(session_id, route, &options)?;
        Ok(())
    }

    fn native_compaction_agent(
        &self,
        route: &ProviderRoute,
        session_id: &str,
        compressor: CompressorState,
        has_transport: bool,
        mode: NativeCompactionMode,
        threshold: Option<i64>,
    ) -> NativeCompactionAgent {
        NativeCompactionAgent {
            api_mode: responses_api_mode_for_route(route),
            provider: Some(route.provider.clone()),
            model: Some(route.model.clone()),
            base_url: route.base_url.clone(),
            compression_enabled: true,
            compression_checkpoint_required: false,
            codex_responses_native_compaction: mode,
            codex_responses_compact_threshold: threshold,
            context_compressor: Some(compressor),
            codex_reasoning_replay_enabled: true,
            tools: None,
            session_id: Some(session_id.to_owned()),
            prompt_cache_scope: Some(session_id.to_owned()),
            timeout: None,
            cached_system_prompt: None,
            client_responses_create: has_transport,
            ..Default::default()
        }
    }

    fn transcript_rows_with_state(
        &self,
        durable: &[SessionMessage],
        state: Option<&SessionCompactionState>,
    ) -> Vec<Value> {
        let mut rows: Vec<Value> = durable.iter().map(durable_message_value).collect();
        let Some(state) = state else {
            return rows;
        };
        if state.reasoning_items.is_empty() {
            return rows;
        }
        let anchor_idx = state
            .anchor_message_id
            .and_then(|id| durable.iter().position(|message| message.id == id))
            .or_else(|| {
                rows.iter()
                    .rposition(|row| row.get("role").and_then(Value::as_str) == Some("assistant"))
            });
        match anchor_idx {
            Some(index) => {
                if let Some(object) = rows[index].as_object_mut() {
                    object.insert(
                        "codex_reasoning_items".to_string(),
                        Value::Array(state.reasoning_items.clone()),
                    );
                }
            }
            None => rows.push(json!({
                "role": "assistant",
                "content": NATIVE_COMPACTION_CHECKPOINT_NOTICE,
                "codex_reasoning_items": state.reasoning_items.clone(),
            })),
        }
        drop_shadowed_checkpoints(&mut rows, "codex_reasoning_items", None);
        rows
    }

    fn attempt_manual_compaction(
        &self,
        session_id: &str,
        route: &ProviderRoute,
        options: &ManualCompactionOptions,
    ) -> Result<ManualCompactionOutcome, AppError> {
        check_manual_compaction_control(options)?;
        let (transport, mode, threshold, snapshot, generation) = {
            let runtime = self.compaction_runtime();
            let snapshot = runtime.sessions.get(session_id).cloned();
            let generation = snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
            (
                runtime.transport.clone(),
                runtime.mode,
                runtime.threshold,
                snapshot,
                generation,
            )
        };
        let durable = self.store.read_messages(session_id)?;
        let transcript = self.transcript_rows_with_state(&durable, snapshot.as_ref());
        if transcript.is_empty() {
            return Ok(ManualCompactionOutcome::Unchanged {
                reason: ManualCompactionFallback::EmptyTranscript,
            });
        }
        if !options.force
            || options
                .focus_topic
                .as_deref()
                .is_some_and(|topic| !topic.trim().is_empty())
        {
            return Ok(ManualCompactionOutcome::Unchanged {
                reason: ManualCompactionFallback::NotEligible,
            });
        }
        let compressor = snapshot
            .as_ref()
            .map(|state| state.compressor.clone())
            .unwrap_or_default();
        let mut native = self.native_compaction_agent(
            route,
            session_id,
            compressor,
            transport.is_some(),
            mode,
            threshold,
        );
        let mut sent_any = false;
        let mut transport_failed = false;
        let mut transport_responded = false;
        let compacted = try_native_manual_compaction(
            &mut native,
            &transcript,
            options.system_message.as_deref(),
            options.force,
            options.focus_topic.as_deref(),
            None,
            |request| {
                if let Err(error) = check_manual_compaction_control(options) {
                    return Err(error.to_string());
                }
                let Some(transport) = transport.as_ref() else {
                    transport_failed = true;
                    return Err("native compaction transport is unavailable".to_string());
                };
                sent_any = true;
                match transport.send_compaction(request, options.cancel.as_ref(), options.deadline)
                {
                    Ok(response) => {
                        transport_responded = true;
                        Ok(response)
                    }
                    Err(error) => {
                        transport_failed = true;
                        Err(error)
                    }
                }
            },
        );
        // Cancellation and deadline expiry are explicit aborts, not fallback failures. Check
        // after the transport returns so a response that straddles the boundary cannot commit.
        check_manual_compaction_control(options)?;
        let Some(compacted) = compacted else {
            let reason = if !sent_any {
                ManualCompactionFallback::NotEligible
            } else if transport_failed || !transport_responded {
                ManualCompactionFallback::ProviderFailed
            } else {
                ManualCompactionFallback::MissingCheckpoint
            };
            return Ok(ManualCompactionOutcome::Unchanged { reason });
        };
        if !has_new_native_compaction_checkpoint(&transcript, &compacted) {
            return Ok(ManualCompactionOutcome::Unchanged {
                reason: ManualCompactionFallback::MissingCheckpoint,
            });
        }
        let had_assistant = transcript
            .iter()
            .any(|row| row.get("role").and_then(Value::as_str) == Some("assistant"));
        let added_notice = !had_assistant
            && compacted.last().is_some_and(|row| {
                row.get("role").and_then(Value::as_str) == Some("assistant")
                    && row.get("content").and_then(Value::as_str)
                        == Some(NATIVE_COMPACTION_CHECKPOINT_NOTICE)
            });
        let carrier_idx = newest_checkpoint_carrier(&compacted, "codex_reasoning_items")
            .unwrap_or_else(|| compacted.len().saturating_sub(1));
        let reasoning_items = compacted
            .get(carrier_idx)
            .and_then(|row| row.get("codex_reasoning_items"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut runtime = self.compaction_runtime();
        let current_generation = runtime
            .sessions
            .get(session_id)
            .map(|state| state.generation)
            .unwrap_or(0);
        if current_generation != generation {
            return Ok(ManualCompactionOutcome::Unchanged {
                reason: ManualCompactionFallback::Stale,
            });
        }
        check_manual_compaction_control(options)?;
        let durable_for_anchor = if added_notice {
            self.store.append_message(
                session_id,
                "assistant",
                NATIVE_COMPACTION_CHECKPOINT_NOTICE,
            )?;
            self.store.read_messages(session_id)?
        } else {
            durable
        };
        let anchor_message_id = durable_for_anchor
            .get(carrier_idx)
            .map(|message| message.id)
            .or_else(|| {
                durable_for_anchor
                    .iter()
                    .rev()
                    .find(|message| message.role == "assistant")
                    .map(|message| message.id)
            });
        let state = runtime.sessions.entry(session_id.to_owned()).or_default();
        state.compressor = native.context_compressor.unwrap_or_default();
        state.reasoning_items = reasoning_items;
        state.anchor_message_id = anchor_message_id;
        state.generation = current_generation.saturating_add(1);
        Ok(ManualCompactionOutcome::Compacted {
            messages: compacted,
        })
    }

    /// The agent's launch route. Per-session pins are read through [`Self::effective_turn`].
    pub fn route(&self) -> &ProviderRoute {
        &self.route
    }

    /// Pin a session to a provider/model (optionally an alias, reasoning config and service tier).
    ///
    /// A session pin survives until [`Self::restore_session`] or another pin replaces it, and it
    /// wins over the launch route on every later turn of that session.
    pub fn pin_session(&self, session_id: &str, pin: ModelPin) -> Result<(), AppError> {
        let session_id = override_session_id(session_id)?;
        let pin = pin.normalized()?;
        self.overrides().pinned.insert(session_id.to_owned(), pin);
        Ok(())
    }

    /// Arm a one-turn pin (`/model … --once` or a one-shot `/moa` preset).
    ///
    /// The pin is consumed by [`Self::begin_turn`] — the next turn that actually starts — so a
    /// request rejected before the turn leaves it armed. Arming twice before that turn replaces
    /// the first pick; the restore target stays the session pin or the launch route, matching the
    /// oracle's "a second --once restores to the route before the first one".
    pub fn pin_once(&self, session_id: &str, pin: ModelPin) -> Result<(), AppError> {
        let session_id = override_session_id(session_id)?;
        let pin = pin.normalized()?;
        self.overrides().once.insert(session_id.to_owned(), pin);
        Ok(())
    }

    /// Read the turn override without consuming a one-turn pin.
    pub fn effective_turn(&self, session_id: &str) -> EffectiveTurn {
        let overrides = self.overrides();
        if let Some(pin) = overrides.once.get(session_id) {
            return pin.clone().into_turn(PinSource::Once);
        }
        if let Some(pin) = overrides.pinned.get(session_id) {
            return pin.clone().into_turn(PinSource::Session);
        }
        self.launch_turn()
    }

    /// Read the turn override and consume a one-turn pin: the turn is starting now.
    pub fn begin_turn(&self, session_id: &str) -> EffectiveTurn {
        let mut overrides = self.overrides();
        if let Some(pin) = overrides.once.remove(session_id) {
            return pin.into_turn(PinSource::Once);
        }
        if let Some(pin) = overrides.pinned.get(session_id) {
            return pin.clone().into_turn(PinSource::Session);
        }
        self.launch_turn()
    }

    /// Restore a session to the launch route: drop its session pin and any armed one-turn pin.
    ///
    /// Returns the pin that was in force (the one-turn pin first), for an audit line or a caller
    /// that wants to re-apply it elsewhere.
    pub fn restore_session(&self, session_id: &str) -> Option<ModelPin> {
        let mut overrides = self.overrides();
        let once = overrides.once.remove(session_id);
        let pinned = overrides.pinned.remove(session_id);
        once.or(pinned)
    }

    fn launch_turn(&self) -> EffectiveTurn {
        let reasoning = std::env::var("HERMEX_REASONING")
            .ok()
            .and_then(|value| ReasoningConfig::parse(&Value::String(value)));
        EffectiveTurn {
            route: self.route.clone(),
            alias: None,
            reasoning,
            service_tier: None,
            source: PinSource::Launch,
        }
    }

    fn overrides(&self) -> std::sync::MutexGuard<'_, SessionOverrides> {
        self.overrides
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn chat(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_mode(message, session_id, title, CompletionMode::NonStreaming)
    }

    pub fn chat_with_mode(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        mode: CompletionMode,
    ) -> Result<(String, String), AppError> {
        self.chat_with_mode_events(message, session_id, title, mode, &mut no_events)
    }

    /// Text turn with typed events. `CompletionMode::Streaming` decodes the provider's
    /// native SSE stream and emits one [`TurnEvent::TextDelta`] per delta; a buffered
    /// provider without a delta channel falls back to one chunk for the assembled answer.
    pub fn chat_streaming(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_mode_events(message, session_id, title, CompletionMode::Streaming, emit)
    }

    pub fn chat_with_mode_events(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        let result = self.chat_with_mode_inner(message, session_id, title, mode, emit);
        if let Err(error) = &result {
            let _ = emit(TurnEvent::Error {
                message: error.to_string(),
            });
        }
        result
    }

    fn chat_with_mode_inner(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        let session = self.resolve_session(session_id, title)?;
        let turn = self.begin_turn(&session);
        self.run_pending_manual_compaction(&session, &turn.route, None, None)?;
        self.store.append_message(&session, "user", message)?;
        let transcript = provider_messages(&self.store.read_messages(&session)?)?;
        let provider = self.resolve_provider(&turn.route)?;
        let system_prompt = self.tool_system_prompt();
        let system = Some(system_prompt.text.as_str()).filter(|text| !text.is_empty());
        self.begin_miss_request(&session, &turn.route, &[], system, &transcript);
        let request = ProviderConversationRequest {
            model: &turn.route.model,
            messages: &transcript,
            mode,
            system,
        };
        let (response, saw_text_delta) = if mode == CompletionMode::Streaming {
            let mut sink = TurnDeltaSink::new(emit, None);
            let response = provider
                .execute_conversation_with_sink(&request, &mut sink)
                .map_err(AppError::from)?;
            if let Some(error) = sink.error.take() {
                return Err(error);
            }
            let saw = sink.text;
            drop(sink);
            (response, saw)
        } else {
            (
                provider
                    .execute_conversation(&request)
                    .map_err(AppError::from)?,
                false,
            )
        };
        self.observe_miss_response(&response.usage);
        if !response.tool_calls.is_empty() {
            return Err(AppError::InvalidInput(
                "provider returned tool calls on the text chat path; use chat with tools".into(),
            ));
        }
        let usage = usage_record(&turn.route, &response.usage);
        self.store.append_messages_with_usage(
            &session,
            &[MessageInput::new(
                "assistant",
                &response.content,
                now_seconds(),
            )],
            Some(&usage),
        )?;
        if !saw_text_delta && !response.content.is_empty() {
            emit(TurnEvent::TextDelta {
                text: response.content.clone(),
            })?;
        }
        emit(TurnEvent::TurnDone {
            session_id: session.clone(),
            content: response.content.clone(),
            usage,
        })?;
        Ok((session, response.content))
    }

    /// Load the profile's MEMORY.md and USER.md blocks, applying each store's character
    /// budget by dropping whole oldest entries (never splitting an entry).
    pub fn memory_injection(&self) -> MemoryInjection {
        load_memory_injection(&self.home)
    }

    /// Build the deterministic system prompt for this agent's profile. The caller supplies
    /// the project/context block; identity comes from the profile's `SOUL.md` when present
    /// (falling back to [`HERMES_AGENT_IDENTITY`]), memory blocks, skills index, tool
    /// guidance and output rules follow.
    pub fn system_prompt(&self, project: &str, budget: &Budget) -> SystemPrompt {
        let memory = self.memory_injection();
        let memory_text = memory.text();
        let soul = crate::bundled_skills::load_soul_identity(&self.home);
        let identity = soul.as_deref().unwrap_or(HERMES_AGENT_IDENTITY);
        let available_tools: BTreeSet<String> =
            self.tools.registry().names().map(str::to_owned).collect();
        let skills = crate::bundled_skills::skills_index_prompt(
            &self.home.skills_dir(),
            Some(&available_tools),
        );
        build_system_prompt(
            &SystemPromptInput::new(
                identity,
                &memory_text,
                project,
                HERMES_TOOL_GUIDANCE,
                HERMES_OUTPUT_RULES,
            )
            .with_skills(&skills),
            budget,
        )
    }

    /// System prompt attached to every tool-calling request: identity, memory blocks,
    /// tool guidance and output rules under the default prompt budget.
    pub fn tool_system_prompt(&self) -> SystemPrompt {
        self.system_prompt("", &Budget::new(DEFAULT_SYSTEM_PROMPT_TOKENS, 0))
    }
    fn resolve_session(
        &self,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<String, AppError> {
        match session_id {
            Some(value) if !value.trim().is_empty() => {
                let summary = self
                    .store
                    .get(value)?
                    .ok_or_else(|| AppError::InvalidInput(format!("session not found: {value}")))?;
                if summary.profile != self.home.name {
                    return Err(AppError::InvalidInput(
                        "durable session belongs to another profile".into(),
                    ));
                }
                Ok(value.to_owned())
            }
            _ => self
                .store
                .create_session(&self.home.name, &self.route.model, title),
        }
    }

    /// Run one user turn through the explicitly bounded tool-calling loop with
    /// default limits and local scope.
    pub fn chat_with_tools(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_tools_options(message, session_id, title, &AgentToolOptions::default())
    }

    /// Production tool-call loop over the runtime's registered tools.
    ///
    /// Invariants:
    /// - malformed, duplicate, oversized, unknown, catalog-only, and
    ///   unauthorized calls never reach a handler;
    /// - every executed or refused call is paired with exactly one tool result
    ///   row, persisted atomically with its assistant tool-call row;
    /// - no follow-up provider request is made after cancellation;
    /// - an over-limit provider round is refused before any row is written.
    ///
    /// Resolve the provider for one turn: loopback fixtures and `mock` keep the
    /// deterministic registry contract, while real hosted/custom routes resolve
    /// through the profile-aware runtime catalog (catalog api modes, TLS, OAuth).
    pub(crate) fn resolve_provider(
        &self,
        route: &ProviderRoute,
    ) -> Result<Box<dyn Provider>, AppError> {
        let canonical = crate::provider::runtime::canonical_provider(&route.provider);
        if canonical == "mock" {
            return self.registry.resolve(route);
        }
        // A named `providers.<id>` entry has its own endpoint, API mode and key
        // env. Resolve it through the profile-aware runtime even for loopback
        // endpoints; the static registry only knows the generic "custom" id.
        if canonical != "custom"
            && crate::custom_endpoints::provider_entry(&self.home, &route.provider).is_some()
        {
            return crate::provider::runtime::build_provider(&self.home, route);
        }
        let loopback = route.base_url.as_deref().is_some_and(|base_url| {
            let rest = base_url
                .trim()
                .trim_start_matches("http://")
                .trim_start_matches("https://");
            let authority = rest.split('/').next().unwrap_or("");
            let host = authority
                .rsplit_once(':')
                .map(|(host, _)| host)
                .unwrap_or(authority);
            matches!(host, "localhost" | "127.0.0.1" | "[::1]")
        });
        if loopback {
            return self.registry.resolve(route);
        }
        if crate::provider::runtime::supports(&canonical) {
            return crate::provider::runtime::build_provider(&self.home, route);
        }
        self.registry.resolve(route)
    }

    pub fn chat_with_tools_options(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
    ) -> Result<(String, String), AppError> {
        self.chat_with_tools_options_events_mode(
            message,
            session_id,
            title,
            options,
            CompletionMode::NonStreaming,
            &mut no_events,
        )
    }

    /// Tool-calling turn with typed events (`text_delta`, `reasoning_delta`, `tool_start`,
    /// `tool_result`, `turn_done`, `error`). The final transcript is identical to the
    /// non-streaming entry point; the provider is asked for its native stream so text and
    /// reasoning deltas arrive per chunk.
    pub fn chat_with_tools_streaming(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_tools_options_events_mode(
            message,
            session_id,
            title,
            options,
            CompletionMode::Streaming,
            emit,
        )
    }

    pub fn chat_with_tools_options_events(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_tools_options_events_mode(
            message,
            session_id,
            title,
            options,
            CompletionMode::NonStreaming,
            emit,
        )
    }

    fn chat_with_tools_options_events_mode(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        let result =
            self.chat_with_tools_options_inner(message, session_id, title, options, mode, emit);
        if let Err(error) = &result {
            let _ = emit(TurnEvent::Error {
                message: error.to_string(),
            });
        }
        result
    }

    fn chat_with_tools_options_inner(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, String), AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        options.validate()?;
        let session = self.resolve_session(session_id, title)?;
        let turn = self.begin_turn(&session);
        self.run_pending_manual_compaction(
            &session,
            &turn.route,
            options.cancel.as_ref(),
            options.deadline,
        )?;
        self.store.append_message(&session, "user", message)?;
        let provider = self.resolve_provider(&turn.route)?;
        let messages = provider_messages(&self.store.read_messages(&session)?)?;
        let (content, usage) = self.run_tool_turn(
            &session,
            messages,
            &*provider,
            &turn.route,
            options,
            mode,
            emit,
        )?;
        emit(TurnEvent::TurnDone {
            session_id: session.clone(),
            content: content.clone(),
            usage,
        })?;
        Ok((session, content))
    }

    /// Streaming variant of [`Self::chat_existing_with_tools_options_and_provider`].
    pub fn chat_existing_with_tools_options_and_provider_streaming(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<String, AppError> {
        let result = self.chat_existing_with_tools_options_and_provider_inner(
            session_id,
            message,
            provider,
            options,
            CompletionMode::Streaming,
            emit,
        );
        if let Err(error) = &result {
            let _ = emit(TurnEvent::Error {
                message: error.to_string(),
            });
        }
        result
    }

    fn chat_existing_with_tools_options_and_provider_inner(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<String, AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.run_pending_manual_compaction(
            session_id,
            &self.route,
            options.cancel.as_ref(),
            options.deadline,
        )?;
        self.store.append_message(session_id, "user", message)?;
        let messages = provider_messages(&self.store.read_messages(session_id)?)?;
        let (content, usage) = self.run_tool_turn(
            session_id,
            messages,
            provider,
            &self.route,
            options,
            mode,
            emit,
        )?;
        emit(TurnEvent::TurnDone {
            session_id: session_id.to_owned(),
            content: content.clone(),
            usage,
        })?;
        Ok(content)
    }

    /// Run one tool-calling turn on an already-created durable session with an explicit
    /// provider. The session must exist and belong to this agent's profile. The caller owns
    /// the provider route and its bounds; this method never resolves or overrides it.
    /// Durable history is replayed into the provider request.
    pub fn chat_existing_with_tools_options_and_provider(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<String, AppError> {
        self.chat_existing_with_tools_options_and_provider_inner(
            session_id,
            message,
            provider,
            options,
            CompletionMode::NonStreaming,
            &mut no_events,
        )
    }

    /// Run a gateway-owned turn using only the newly admitted user prompt.
    ///
    /// The durable transcript remains authoritative for resume and audit, but the gateway
    /// protocol's established provider wire contract sends one current prompt per admission.
    /// Keeping this boundary explicit also prevents bounded gateway requests from replaying
    /// large prior assistant rows into the tool-calling message cap.
    pub fn chat_existing_with_tools_options_and_provider_current_turn(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<String, AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.store.append_message(session_id, "user", message)?;
        self.run_tool_turn(
            session_id,
            vec![ProviderMessage::user(message)],
            provider,
            &self.route,
            options,
            CompletionMode::NonStreaming,
            &mut no_events,
        )
        .map(|(content, _)| content)
    }

    /// Gateway-owned turn variant that also returns the final provider call's usage. Tool-round
    /// usage is already committed by the round fence; the caller commits the final assistant row
    /// and this final usage in one transaction.
    pub fn chat_existing_with_tools_options_and_provider_current_turn_with_usage(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<(String, UsageRecord), AppError> {
        self.chat_existing_with_tools_options_and_provider_current_turn_with_usage_inner(
            session_id,
            message,
            provider,
            options,
            CompletionMode::NonStreaming,
            &mut no_events,
        )
    }

    /// Streaming variant of
    /// [`Self::chat_existing_with_tools_options_and_provider_current_turn_with_usage`].
    ///
    /// Uses the same current-prompt-only provider contract and durable final assistant commit
    /// while forwarding native provider text deltas as [`TurnEvent::TextDelta`].
    pub fn chat_existing_with_tools_options_and_provider_current_turn_with_usage_streaming(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, UsageRecord), AppError> {
        let result = self
            .chat_existing_with_tools_options_and_provider_current_turn_with_usage_inner(
                session_id,
                message,
                provider,
                options,
                CompletionMode::Streaming,
                emit,
            );
        if let Err(error) = &result {
            let _ = emit(TurnEvent::Error {
                message: error.to_string(),
            });
        }
        result
    }

    fn chat_existing_with_tools_options_and_provider_current_turn_with_usage_inner(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, UsageRecord), AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.store.append_message(session_id, "user", message)?;
        self.run_tool_turn(
            session_id,
            vec![ProviderMessage::user(message)],
            provider,
            &self.route,
            options,
            mode,
            emit,
        )
    }

    fn validate_existing_tool_turn(
        &self,
        session_id: &str,
        message: &str,
        options: &AgentToolOptions,
    ) -> Result<(), AppError> {
        if session_id.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "session_id must not be empty".into(),
            ));
        }
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        options.validate()?;
        let summary = self
            .store
            .get(session_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("session not found: {session_id}")))?;
        if summary.profile != self.home.name {
            return Err(AppError::InvalidInput(
                "durable session belongs to another profile".into(),
            ));
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn run_tool_turn(
        &self,
        session: &str,
        mut messages: Vec<ProviderMessage>,
        provider: &dyn Provider,
        route: &ProviderRoute,
        options: &AgentToolOptions,
        mode: CompletionMode,
        emit: &mut dyn FnMut(TurnEvent) -> Result<(), AppError>,
    ) -> Result<(String, UsageRecord), AppError> {
        let definitions = match &self.tool_search {
            Some(config) => {
                let context = catalog::model_context_length(&route.provider, &route.model)
                    .map(|length| length as usize);
                self.tools
                    .definitions_with_tool_search(context, config)
                    .tool_defs
            }
            None => self.tools.definitions(),
        };
        let system_prompt = self.tool_system_prompt();
        let system = Some(system_prompt.text.as_str()).filter(|text| !text.is_empty());
        let mut seen_call_ids = BTreeSet::new();
        let mut total_calls = 0u32;
        let mut rounds = 0u32;
        let log_request_id = crate::logging::new_request_id();
        let log_correlation = crate::logging::Correlation::new()
            .session(session.to_owned())
            .request(log_request_id)
            .provider(route.provider.clone());

        loop {
            check_turn_stop(options)?;
            self.begin_miss_request(session, route, &definitions, system, &messages);
            let provider_started = std::time::Instant::now();
            let request = ProviderToolCallingRequest {
                model: &route.model,
                messages: &messages,
                tools: &definitions,
                system,
            };
            let timing_guard = self.api_timing.start();
            crate::stream_diag::turn_trace_begin("http_send", session);
            let (mut response, saw_text_delta) = if mode == CompletionMode::Streaming {
                let mut sink = TurnDeltaSink::new(emit, Some(options));
                let response = provider
                    .execute_tool_calling_with_sink(&request, &mut sink)
                    .map_err(AppError::from)?;
                if let Some(error) = sink.error.take() {
                    return Err(error);
                }
                let saw = sink.text;
                drop(sink);
                drop(timing_guard);
                (response, saw)
            } else {
                let response = provider
                    .execute_tool_calling(&request)
                    .map_err(AppError::from)?;
                drop(timing_guard);
                (response, false)
            };
            self.observe_miss_response(&response.usage);
            crate::logging::log_with_correlation(
                &log_correlation,
                "provider",
                crate::logging::LogLevel::Info,
                "provider response",
                &[
                    ("model", serde_json::json!(route.model)),
                    ("finish_reason", serde_json::json!(response.finish_reason)),
                    ("tool_calls", serde_json::json!(response.tool_calls.len())),
                    (
                        "duration_ms",
                        serde_json::json!(provider_started.elapsed().as_millis() as u64),
                    ),
                    (
                        "prompt_tokens",
                        serde_json::json!(response.usage.prompt_tokens),
                    ),
                    (
                        "completion_tokens",
                        serde_json::json!(response.usage.completion_tokens),
                    ),
                ],
            );
            self.api_timing.mark("headers");
            crate::stream_diag::turn_trace_begin("received", session);
            if saw_text_delta {
                self.api_timing.mark_first_output("text");
            }
            if let Some(stop) = response.finish_reason.as_deref() {
                if crate::stream_diag::note_refusal(&self.api_timing, Some(stop)) {
                    crate::stream_diag::turn_trace_mark("refusal_stop");
                }
            }
            // A provider call that straddled the turn cancellation/deadline must not commit
            // any row or emit text it produced after the boundary.
            if options
                .cancel
                .as_ref()
                .is_some_and(CancelToken::is_cancelled)
            {
                return Err(tool_loop_cancelled());
            }
            check_turn_deadline(options)?;
            let call_usage = usage_record(route, &response.usage);

            if response.tool_calls.is_empty() {
                if response.finish_reason.as_deref() == Some("tool_calls") {
                    return Err(AppError::Provider(
                        "provider declared a tool-call finish reason without tool calls".into(),
                    ));
                }
                if !options.defer_final_assistant_commit {
                    self.store.append_messages_with_usage(
                        session,
                        &[MessageInput::new(
                            "assistant",
                            &response.content,
                            now_seconds(),
                        )],
                        Some(&call_usage),
                    )?;
                }
                if !saw_text_delta && !response.content.is_empty() {
                    emit(TurnEvent::TextDelta {
                        text: response.content.clone(),
                    })?;
                }
                return Ok((response.content, call_usage));
            }

            if rounds >= options.max_rounds {
                return Err(AppError::InvalidInput(format!(
                    "tool loop refused a tool-call round after the maximum of {} round(s); no calls were persisted or executed",
                    options.max_rounds
                )));
            }
            validate_tool_batch(
                &response.tool_calls,
                options,
                total_calls,
                &mut seen_call_ids,
            )?;
            // The oracle drops later (tool, canonical arguments) duplicates before the
            // assistant call row is staged, so a dropped call has no row and no result.
            let mut batch_calls = response
                .tool_calls
                .iter()
                .map(|call| {
                    BatchCall::new(call.id.clone(), call.name.clone(), call.arguments.clone())
                })
                .collect::<Vec<_>>();
            deduplicate_tool_calls(&mut batch_calls);
            if batch_calls.len() != response.tool_calls.len() {
                let kept = batch_calls
                    .iter()
                    .map(|call| call.call_id.as_str())
                    .collect::<BTreeSet<_>>();
                response
                    .tool_calls
                    .retain(|call| kept.contains(call.id.as_str()));
            }
            total_calls = total_calls.saturating_add(batch_calls.len() as u32);
            for call in &response.tool_calls {
                emit(TurnEvent::ToolStart {
                    call_id: call.id.clone(),
                    name: call.name.clone(),
                    arguments: call.arguments.clone(),
                })?;
            }

            // One batch pipeline: validate every call first, then authorize in call
            // order, then execute parallel-safe calls concurrently. Entries come back
            // in provider call order regardless of completion order.
            let batch_options = BatchOptions {
                scope: options.scope,
                cancel: options.cancel.clone(),
                timeout: options.timeout,
                deadline: options.deadline,
                session: Some(session.to_owned()),
                max_workers: MAX_PARALLEL_TOOL_WORKERS,
            };
            let gate = self.approval.as_ref().map(|approval| LoopApprovalGate {
                approval,
                grants: &self.approval_grants,
                session,
            });
            let tool_started = std::time::Instant::now();
            let entries = self.tools.dispatch_batch(
                &batch_calls,
                &batch_options,
                gate.as_ref().map(|gate| gate as &dyn ToolCallAuthorizer),
            );
            for entry in &entries {
                let call_correlation = crate::logging::Correlation::new()
                    .session(session.to_owned())
                    .request(log_correlation.request_id.clone().unwrap_or_default())
                    .provider(route.provider.clone())
                    .tool_call(entry.call_id.clone());
                crate::logging::log_with_correlation(
                    &call_correlation,
                    "tools",
                    if entry.outcome.status == DispatchStatus::Ok {
                        crate::logging::LogLevel::Info
                    } else {
                        crate::logging::LogLevel::Warn
                    },
                    "tool call completed",
                    &[
                        ("tool", serde_json::json!(entry.outcome.tool)),
                        ("status", serde_json::json!(entry.outcome.status.as_str())),
                        (
                            "duration_ms",
                            serde_json::json!(tool_started.elapsed().as_millis() as u64),
                        ),
                    ],
                );
            }
            let mut cancelled = false;
            let mut deadline_hit = false;
            let mut results = Vec::with_capacity(entries.len());
            for entry in entries {
                let call_id = entry.call_id;
                let outcome = entry.outcome;
                if outcome.status == DispatchStatus::Cancelled {
                    cancelled = true;
                } else if outcome.status == DispatchStatus::Timeout && options.deadline.is_some() {
                    deadline_hit = true;
                }
                results.push(ToolResultInput {
                    call_id,
                    tool_name: outcome.tool,
                    content: outcome.content,
                    is_error: outcome.status != DispatchStatus::Ok,
                });
            }

            let created_at = now_seconds();
            let tool_calls = Value::Array(
                response
                    .tool_calls
                    .iter()
                    .map(ProviderToolCall::wire_value)
                    .collect(),
            );
            let mut batch = Vec::with_capacity(1 + results.len());
            batch.push(MessageInput::assistant_tool_calls(
                &response.content,
                tool_calls,
                created_at,
            ));
            for result in &results {
                batch.push(MessageInput::tool_result(
                    &result.call_id,
                    &result.tool_name,
                    &result.content,
                    created_at,
                ));
            }
            match &options.tool_round_fence {
                Some(fence) => {
                    fence.commit_tool_round(&self.store, session, &batch, &call_usage)?
                }
                None => {
                    self.store
                        .append_messages_with_usage(session, &batch, Some(&call_usage))?;
                }
            }

            if !cancelled && !saw_text_delta && !response.content.is_empty() {
                emit(TurnEvent::TextDelta {
                    text: response.content.clone(),
                })?;
            }
            for result in &results {
                emit(TurnEvent::ToolResult {
                    call_id: result.call_id.clone(),
                    name: result.tool_name.clone(),
                    content: result.content.clone(),
                    is_error: result.is_error,
                })?;
            }

            messages.push(ProviderMessage::assistant_tool_calls(
                &response.content,
                response.tool_calls.clone(),
            ));
            for result in results {
                messages.push(ProviderMessage::tool(
                    result.call_id,
                    result.tool_name,
                    result.content,
                ));
            }
            rounds = rounds.saturating_add(1);
            if cancelled {
                return Err(tool_loop_cancelled());
            }
            if deadline_hit {
                return Err(turn_deadline_expired());
            }
        }
    }

    pub fn sessions(
        &self,
        limit: u32,
    ) -> Result<Vec<crate::persistence::SessionSummary>, AppError> {
        self.store.list(limit)
    }

    pub fn resume(&self, session_id: &str) -> Result<crate::persistence::SessionResume, AppError> {
        self.store.resume(session_id)
    }
}

/// Build the profile's default system prompt without an open agent/runtime.
/// Used by detached gateway side agents that still run under the profile identity and memory.
pub fn profile_system_prompt(
    home: &ProfileHome,
    available_tools: Option<&BTreeSet<String>>,
) -> SystemPrompt {
    let memory = load_memory_injection(home);
    let memory_text = memory.text();
    let soul = crate::bundled_skills::load_soul_identity(home);
    let identity = soul.as_deref().unwrap_or(HERMES_AGENT_IDENTITY);
    let skills = crate::bundled_skills::skills_index_prompt(&home.skills_dir(), available_tools);
    build_system_prompt(
        &SystemPromptInput::new(
            identity,
            &memory_text,
            "",
            HERMES_TOOL_GUIDANCE,
            HERMES_OUTPUT_RULES,
        )
        .with_skills(&skills),
        &Budget::new(DEFAULT_SYSTEM_PROMPT_TOKENS, 0),
    )
}

/// Load both built-in memory stores for a profile. A missing or unreadable file is an empty
/// block, never an error; the system prompt must stay buildable on a fresh profile.
pub fn load_memory_injection(home: &ProfileHome) -> MemoryInjection {
    let directory = home.home.join("memories");
    MemoryInjection {
        memory: load_memory_block(
            &directory.join("MEMORY.md"),
            MEMORY_STORE_CHAR_LIMIT,
            MEMORY_BLOCK_TITLE,
        ),
        user: load_memory_block(
            &directory.join("USER.md"),
            USER_PROFILE_CHAR_LIMIT,
            USER_BLOCK_TITLE,
        ),
    }
}

fn load_memory_block(path: &Path, limit: usize, title: &str) -> MemoryBlock {
    let raw = match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes).unwrap_or_default(),
        Err(_) => String::new(),
    };
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let mut seen = BTreeSet::new();
    let mut entries = Vec::new();
    for part in raw.split(MEMORY_ENTRY_DELIMITER) {
        let entry = part.trim();
        if !entry.is_empty() && seen.insert(entry.to_owned()) {
            entries.push(entry.to_owned());
        }
    }
    let original_chars = joined_chars(&entries);
    let mut dropped_entries = 0usize;
    while !entries.is_empty() && joined_chars(&entries) > limit {
        entries.remove(0);
        dropped_entries += 1;
    }
    let content = entries.join(MEMORY_ENTRY_DELIMITER);
    let used_chars = content.chars().count();
    let text = if content.is_empty() {
        String::new()
    } else {
        let percent = if limit == 0 {
            0
        } else {
            used_chars
                .saturating_mul(100)
                .saturating_div(limit)
                .min(100)
        };
        format!(
            "{MEMORY_BLOCK_RULE}\n{title} [{percent}% — {}/{} chars]\n{MEMORY_BLOCK_RULE}\n{content}",
            group_digits(used_chars),
            group_digits(limit)
        )
    };
    MemoryBlock {
        text,
        entries: entries.len(),
        original_chars,
        used_chars,
        limit,
        trimmed: dropped_entries > 0,
        dropped_entries,
    }
}

fn joined_chars(entries: &[String]) -> usize {
    let delimiter = MEMORY_ENTRY_DELIMITER.chars().count();
    entries
        .iter()
        .map(|entry| entry.chars().count())
        .sum::<usize>()
        .saturating_add(delimiter.saturating_mul(entries.len().saturating_sub(1)))
}

fn group_digits(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Build the deterministic system prompt.
///
/// Sections are emitted in [`SYSTEM_PROMPT_ORDER`]. Every non-empty section is protected from
/// starvation: under a tight budget the content allowance is split evenly, so a large identity
/// block cannot consume the memory/project/tool/output sections. Oversized sections are elided
/// with the oracle marker; the exact same inputs and [`Budget`] always produce the same bytes.
pub fn build_system_prompt(input: &SystemPromptInput<'_>, budget: &Budget) -> SystemPrompt {
    // The oracle renders the skills index immediately before the memory blocks in the
    // volatile tier; keep both inside the existing Memory section so the section order
    // contract (`SYSTEM_PROMPT_ORDER`) is unchanged.
    let skills = input.skills.trim();
    let memory = input.memory.trim();
    let combined_memory;
    let memory_section = if skills.is_empty() {
        memory
    } else if memory.is_empty() {
        skills
    } else {
        combined_memory = format!("{skills}{SYSTEM_PROMPT_SEPARATOR}{memory}");
        combined_memory.as_str()
    };
    let raw = [
        (SystemSection::Identity, input.identity),
        (SystemSection::Memory, memory_section),
        (SystemSection::Project, input.project),
        (SystemSection::ToolGuidance, input.tool_guidance),
        (SystemSection::OutputRules, input.output_rules),
    ];
    let mut sections: Vec<(SystemSection, &str, usize)> = Vec::new();
    for (kind, text) in raw {
        let text = text.trim();
        if !text.is_empty() {
            sections.push((kind, text, estimate_tokens(text)));
        }
    }
    let usable = budget.usable();
    let count = sections.len();
    if count == 0 {
        return SystemPrompt {
            text: String::new(),
            sections: Vec::new(),
            used_tokens: 0,
            limit: budget.limit,
            reserve: budget.reserve,
            truncated: false,
        };
    }

    let separator_tokens = estimate_tokens(SYSTEM_PROMPT_SEPARATOR);
    let full_total = sections
        .iter()
        .map(|(_, _, tokens)| *tokens)
        .sum::<usize>()
        .saturating_add(separator_tokens.saturating_mul(count.saturating_sub(1)));

    let mut allowances = vec![0usize; count];
    if usable >= full_total {
        for (index, section) in sections.iter().enumerate() {
            allowances[index] = section.2;
        }
    } else {
        let content_budget =
            usable.saturating_sub(separator_tokens.saturating_mul(count.saturating_sub(1)));
        if content_budget > 0 {
            let fair = content_budget / count;
            for (index, section) in sections.iter().enumerate() {
                allowances[index] = section.2.min(fair);
            }
            let mut remaining = content_budget.saturating_sub(allowances.iter().sum::<usize>());
            while remaining > 0 {
                let open = (0..count)
                    .filter(|index| allowances[*index] < sections[*index].2)
                    .collect::<Vec<_>>();
                if open.is_empty() {
                    break;
                }
                let share = remaining / open.len();
                if share == 0 {
                    for index in open {
                        if remaining == 0 {
                            break;
                        }
                        allowances[index] += 1;
                        remaining -= 1;
                    }
                    break;
                }
                let mut progressed = false;
                for index in open {
                    let add = share.min(sections[index].2 - allowances[index]);
                    if add > 0 {
                        allowances[index] += add;
                        remaining -= add;
                        progressed = true;
                    }
                    if remaining == 0 {
                        break;
                    }
                }
                if !progressed {
                    break;
                }
            }
        }
    }

    let mut rendered = Vec::with_capacity(count);
    let mut truncated = false;
    for (index, (kind, text, full)) in sections.iter().enumerate() {
        let allowance = allowances[index];
        let (output, cut) = if allowance >= *full {
            ((*text).to_owned(), false)
        } else {
            (elide_to_tokens(text, allowance), true)
        };
        if output.is_empty() {
            truncated |= cut;
            continue;
        }
        let tokens = estimate_tokens(&output);
        truncated |= cut;
        rendered.push(SystemSectionOutput {
            kind: *kind,
            text: output,
            tokens,
            truncated: cut,
        });
    }

    let mut text = rendered
        .iter()
        .map(|section| section.text.as_str())
        .collect::<Vec<_>>()
        .join(SYSTEM_PROMPT_SEPARATOR);
    let mut used_tokens = estimate_tokens(&text);
    if used_tokens > usable {
        text = elide_to_tokens(&text, usable);
        used_tokens = estimate_tokens(&text);
        truncated = true;
    }

    SystemPrompt {
        text,
        sections: rendered,
        used_tokens,
        limit: budget.limit,
        reserve: budget.reserve,
        truncated,
    }
}

struct ToolResultInput {
    call_id: String,
    tool_name: String,
    content: String,
    is_error: bool,
}

/// Convert one provider call's decoded usage into the durable ledger row. A provider-reported
/// cost wins; otherwise the catalog prices the call only when its exact model has a rate card.
fn usage_record(route: &ProviderRoute, usage: &Usage) -> UsageRecord {
    UsageRecord {
        prompt_tokens: usage.prompt_tokens.unwrap_or(0),
        completion_tokens: usage.completion_tokens.unwrap_or(0),
        cached_tokens: usage.cached_tokens.unwrap_or(0),
        cache_creation_tokens: usage.cache_creation_tokens.unwrap_or(0),
        reasoning_tokens: usage.reasoning_tokens.unwrap_or(0),
        cost_usd: usage
            .cost_usd
            .or_else(|| catalog::usage_cost_usd(&route.provider, &route.model, usage)),
    }
}
fn provider_messages(messages: &[SessionMessage]) -> Result<Vec<ProviderMessage>, AppError> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        match message.role.as_str() {
            "user" => {
                if message.tool_name.is_some()
                    || message.tool_call_id.is_some()
                    || message.tool_calls.is_some()
                {
                    return Err(AppError::InvalidInput(
                        "durable user message carries tool fields".into(),
                    ));
                }
                converted.push(ProviderMessage::user(&message.content));
            }
            "assistant" => {
                if message.tool_name.is_some() || message.tool_call_id.is_some() {
                    return Err(AppError::InvalidInput(
                        "durable assistant message carries tool-result fields".into(),
                    ));
                }
                let calls = message
                    .tool_calls
                    .as_ref()
                    .map(parse_provider_tool_calls)
                    .transpose()?
                    .unwrap_or_default();
                converted.push(ProviderMessage::assistant_tool_calls(
                    &message.content,
                    calls,
                ));
            }
            "tool" => {
                let tool_call_id = message.tool_call_id.as_deref().ok_or_else(|| {
                    AppError::InvalidInput("durable tool message is missing tool_call_id".into())
                })?;
                let tool_name = message.tool_name.as_deref().ok_or_else(|| {
                    AppError::InvalidInput("durable tool message is missing tool_name".into())
                })?;
                converted.push(ProviderMessage::tool(
                    tool_call_id,
                    tool_name,
                    &message.content,
                ));
            }
            role => {
                return Err(AppError::InvalidInput(format!(
                    "unsupported durable message role: {role:?}"
                )));
            }
        }
    }
    if converted.is_empty() {
        return Err(AppError::InvalidInput(
            "durable session has no messages to send".into(),
        ));
    }
    if converted.len() > MAX_TOOL_CONVERSATION_MESSAGES {
        return Err(AppError::InvalidInput(
            "durable session exceeds the bounded conversation length".into(),
        ));
    }
    Ok(converted)
}

fn parse_provider_tool_calls(value: &Value) -> Result<Vec<ProviderToolCall>, AppError> {
    let entries = value.as_array().ok_or_else(|| {
        AppError::InvalidInput("durable assistant tool_calls must be an array".into())
    })?;
    if entries.is_empty() || entries.len() > MAX_PROVIDER_TOOL_CALLS {
        return Err(AppError::InvalidInput(
            "durable assistant tool_calls exceed the bounded call count".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    let mut total_arguments = 0usize;
    let mut calls = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let object = entry.as_object().ok_or_else(|| {
            AppError::InvalidInput(format!("durable tool call {index} is not an object"))
        })?;
        let id = object.get("id").and_then(Value::as_str).ok_or_else(|| {
            AppError::InvalidInput(format!("durable tool call {index} has no string id"))
        })?;
        if !valid_tool_call_identity(id, MAX_PROVIDER_TOOL_CALL_ID_BYTES)
            || !ids.insert(id.to_owned())
        {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an invalid or duplicate id"
            )));
        }
        if object.get("type").and_then(Value::as_str) != Some("function") {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an unsupported type"
            )));
        }
        let function = object
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::InvalidInput(format!("durable tool call {index} has no function object"))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "durable tool call {index} has no string function name"
                ))
            })?;
        if !valid_tool_name(name) {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an invalid function name"
            )));
        }
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "durable tool call {index} has no string function arguments"
                ))
            })?;
        if arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} arguments exceed the bounded size"
            )));
        }
        total_arguments = total_arguments.saturating_add(arguments.len());
        if total_arguments > MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES {
            return Err(AppError::InvalidInput(
                "durable tool-call arguments exceed the bounded total".into(),
            ));
        }
        calls.push(ProviderToolCall::new(id, name, arguments));
    }
    Ok(calls)
}

pub(crate) fn tool_loop_cancelled() -> AppError {
    AppError::InvalidInput("tool loop cancelled; no follow-up provider request was made".to_owned())
}

fn turn_deadline_expired() -> AppError {
    AppError::Deadline(
        "tool turn deadline expired; no follow-up provider request was made".to_owned(),
    )
}

fn check_turn_deadline(options: &AgentToolOptions) -> Result<(), AppError> {
    if options
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(turn_deadline_expired());
    }
    Ok(())
}

fn load_native_compaction_config(home: &ProfileHome) -> (NativeCompactionMode, Option<i64>) {
    let Ok(config) = crate::config::load_unexpanded(home, false) else {
        return native_compaction_settings(&json!({}));
    };
    let mut raw = Map::new();
    for key in [
        "codex_responses_native",
        "codex_responses_compact_threshold",
    ] {
        if let Some(value) = crate::config::get(&config, key) {
            if let Ok(value) = serde_json::to_value(value) {
                raw.insert(key.to_owned(), value);
            }
        }
    }
    native_compaction_settings(&Value::Object(raw))
}

fn responses_api_mode_for_route(route: &ProviderRoute) -> Option<String> {
    let provider = route.provider.trim().to_ascii_lowercase();
    if matches!(
        provider.as_str(),
        "openai-responses" | "openai_responses" | "codex_responses" | "openai-codex" | "codex"
    ) || route
        .base_url
        .as_deref()
        .is_some_and(|base_url| base_url.contains("chatgpt.com/backend-api/codex"))
        // The Sign in with ChatGPT plan lane calls the public Responses API.
        || route.base_url.as_deref().is_some_and(|base_url| {
            base_url
                .trim()
                .trim_end_matches('/')
                .starts_with(crate::provider::siwc::SIWC_RESOURCE)
        })
    {
        Some("codex_responses".to_string())
    } else {
        None
    }
}

fn durable_message_value(message: &SessionMessage) -> Value {
    let mut object = Map::new();
    object.insert("role".to_string(), json!(message.role));
    object.insert("content".to_string(), json!(message.content));
    if let Some(tool_calls) = &message.tool_calls {
        object.insert("tool_calls".to_string(), tool_calls.clone());
    }
    if let Some(tool_name) = &message.tool_name {
        object.insert("name".to_string(), json!(tool_name));
    }
    if let Some(tool_call_id) = &message.tool_call_id {
        object.insert("tool_call_id".to_string(), json!(tool_call_id));
    }
    Value::Object(object)
}

fn check_manual_compaction_control(options: &ManualCompactionOptions) -> Result<(), AppError> {
    if options
        .cancel
        .as_ref()
        .is_some_and(CancelToken::is_cancelled)
    {
        return Err(AppError::InvalidInput(
            "manual compaction cancelled; transcript unchanged".into(),
        ));
    }
    if options
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(AppError::Deadline(
            "manual compaction deadline expired; transcript unchanged".into(),
        ));
    }
    Ok(())
}

fn check_turn_stop(options: &AgentToolOptions) -> Result<(), AppError> {
    if options
        .cancel
        .as_ref()
        .is_some_and(CancelToken::is_cancelled)
    {
        return Err(tool_loop_cancelled());
    }
    check_turn_deadline(options)
}

#[allow(dead_code)]
fn remaining_turn_time(options: &AgentToolOptions) -> Option<Duration> {
    options
        .deadline
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

#[allow(dead_code)]
fn deadline_tool_result() -> String {
    json!({
        "error": "tool not executed: turn deadline expired before dispatch",
        "code": ToolErrorCode::Timeout.as_str(),
    })
    .to_string()
}

#[allow(dead_code)]
fn skipped_tool_result() -> String {
    json!({
        "error": "tool not executed: turn cancelled before dispatch",
        "code": ToolErrorCode::Cancelled.as_str(),
    })
    .to_string()
}

fn override_session_id(session_id: &str) -> Result<&str, AppError> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err(AppError::InvalidInput(
            "session id must not be empty".into(),
        ));
    }
    Ok(session_id)
}

fn valid_tool_call_identity(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PROVIDER_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn validate_tool_batch(
    calls: &[ProviderToolCall],
    options: &AgentToolOptions,
    total_calls: u32,
    seen_call_ids: &mut BTreeSet<String>,
) -> Result<(), AppError> {
    if calls.len() > options.max_calls_per_round as usize {
        return Err(AppError::InvalidInput(format!(
            "provider response exceeds the {}-call per-round limit; no calls were persisted or executed",
            options.max_calls_per_round
        )));
    }
    if total_calls.saturating_add(calls.len() as u32) > options.max_calls {
        return Err(AppError::InvalidInput(format!(
            "tool turn would exceed the {} total call limit; no calls were persisted or executed",
            options.max_calls
        )));
    }
    let mut batch_ids = BTreeSet::new();
    for (index, call) in calls.iter().enumerate() {
        if !valid_tool_call_identity(&call.id, MAX_PROVIDER_TOOL_CALL_ID_BYTES) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} has an invalid id; no calls were persisted or executed"
            )));
        }
        if seen_call_ids.contains(&call.id) || !batch_ids.insert(call.id.clone()) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} repeats a tool-call id; no calls were persisted or executed"
            )));
        }
        if !valid_tool_name(&call.name) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} has an invalid name; no calls were persisted or executed"
            )));
        }
        if call.arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} arguments exceed the bounded argument size; no calls were persisted or executed"
            )));
        }
    }
    for call in calls {
        seen_call_ids.insert(call.id.clone());
    }
    Ok(())
}

// ── Session auto-title helpers (port of `agent/title_generator.py`) ───────────────────────

/// Text budget handed to the model for one title request.
pub const SESSION_TITLE_INPUT_CHARS: usize = 1000;
/// Cap on the instant deterministic title derived from the opening message.
pub const SESSION_TITLE_DERIVED_CHARS: usize = 48;
/// Cap on a model-produced title before persistence.
pub const SESSION_TITLE_MODEL_CHARS: usize = 80;
/// Upper bound on accepted title word count (answer-shaped guard).
const SESSION_TITLE_MAX_WORDS: usize = 12;
/// CJK answer-shaped guard thresholds.
const SESSION_TITLE_CJK_CHARS: usize = 20;
const SESSION_TITLE_UNPUNCTUATED_CJK_CHARS: usize = 40;

const SESSION_TITLE_LANGUAGE_RULE_MATCH_USER: &str =
    "- Write the title in the same language as the user's message.";

const SESSION_TITLE_PROMPT_TEMPLATE: &str = concat!(
    "You name chat sessions. Given the user's opening message, write a title ",
    "that lets them find this conversation again in a list.\n\n",
    "Rules:\n",
    "- 3 to 7 words, sentence case (capitalize only the first word and proper nouns).\n",
    "- Name what the user wants DONE, not that they asked a question.\n",
    "- Keep technical terms, filenames, numbers, and error codes exact.\n",
    "- Drop filler words: the, this, my, a, an.\n",
    "- No trailing punctuation, no quotes, no tool names, no 'Title:' prefix.\n",
    "- Never answer the message. Name it.\n",
    "- Always produce something, even for a bare greeting.\n",
    "__LANGUAGE_RULE__\n",
    "Good: {\"title\": \"Fix login button on mobile\"}\n",
    "Good: {\"title\": \"Postgres connection pool exhaustion\"}\n",
    "Good: {\"title\": \"Friendly greeting\"}\n",
    "Too vague: {\"title\": \"Code changes\"}\n",
    "Too long: {\"title\": \"Investigate and fix the issue where the login button ",
    "does not respond on mobile devices\"}\n\n",
    "Reply with JSON only: {\"title\": \"...\"}"
);

const SESSION_TITLE_MACHINE_PREFIXES: &[&str] = &[
    "[CONTEXT COMPACTION",
    "[Runtime note:",
    "[System note:",
    "[SYSTEM]",
    "[System: The active model for this chat has changed to ",
];

const SESSION_TITLE_CONTROL_WRAPPERS: &[(&str, &str)] = &[
    ("<command-message>", "</command-message>"),
    ("<command-name>", "</command-name>"),
    ("<command-args>", "</command-args>"),
    ("<local-command-caveat>", "</local-command-caveat>"),
    ("<local-command-stderr>", "</local-command-stderr>"),
    ("<local-command-stdout>", "</local-command-stdout>"),
    ("<task-notification>", "</task-notification>"),
    ("<system-reminder>", "</system-reminder>"),
    ("<ide_opened_file>", "</ide_opened_file>"),
    ("<ide_selection>", "</ide_selection>"),
];

const SESSION_TITLE_PROMPT_EXAMPLE_ECHOES: &[&str] = &[
    "fix login button on mobile",
    "postgres connection pool exhaustion",
    "code changes",
];

/// Build the system prompt for one title-generation call.
pub fn session_title_prompt(language: &str) -> String {
    let language = language.trim();
    let rule = if language.is_empty() {
        SESSION_TITLE_LANGUAGE_RULE_MATCH_USER.to_owned()
    } else {
        format!("- Write the title in {language}.")
    };
    SESSION_TITLE_PROMPT_TEMPLATE.replacen("__LANGUAGE_RULE__", &rule, 1)
}

fn strip_title_control_wrappers(text: &str) -> String {
    let mut current = text.trim().to_owned();
    for _ in 0..(SESSION_TITLE_CONTROL_WRAPPERS.len() * 2) {
        let lowered = current.to_ascii_lowercase();
        let mut changed = false;
        for (open, close) in SESSION_TITLE_CONTROL_WRAPPERS {
            if !lowered.starts_with(open) {
                continue;
            }
            let body = &current[open.len()..];
            let lowered_body = body.to_ascii_lowercase();
            let next = match lowered_body.find(close) {
                Some(end) => {
                    let trailing = body[end + close.len()..].trim();
                    if trailing.is_empty() {
                        body[..end].trim().to_owned()
                    } else {
                        trailing.to_owned()
                    }
                }
                None => body.trim().to_owned(),
            };
            current = next;
            changed = true;
            break;
        }
        if !changed {
            break;
        }
    }
    current
}

fn is_attachment_only_opener(message: &str) -> bool {
    let mut text = message;
    for marker in ["\n--- Context Warnings ---", "\n--- Attached Context ---"] {
        if let Some(index) = text.find(marker) {
            text = &text[..index];
        }
    }
    let mut residual = String::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '@' {
            let mut token = String::from("@");
            while let Some(&next) = chars.peek() {
                if next.is_whitespace() {
                    break;
                }
                token.push(next);
                chars.next();
            }
            if token.starts_with("@file:") || token.starts_with("@folder:") {
                continue;
            }
            residual.push_str(&token);
        } else {
            residual.push(character);
        }
    }
    residual.trim().is_empty()
}

/// True when the opening message carries a real user topic worth titling.
pub fn is_titleable_user_message(message: &str) -> bool {
    let trimmed_start = message.trim_start();
    if message.trim().is_empty()
        || SESSION_TITLE_MACHINE_PREFIXES
            .iter()
            .any(|prefix| trimmed_start.starts_with(prefix))
    {
        return false;
    }
    if strip_title_control_wrappers(message).trim().is_empty() {
        return false;
    }
    !is_attachment_only_opener(message)
}

/// Bounded text handed to the title model (wrappers stripped, footer/attachment noise ignored).
pub fn build_session_title_input(message: &str) -> String {
    let wrapped = strip_title_control_wrappers(message);
    if is_attachment_only_opener(&wrapped) {
        return String::new();
    }
    wrapped.chars().take(SESSION_TITLE_INPUT_CHARS).collect()
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn trim_title_tail(text: &str) -> &str {
    text.trim_end_matches([' ', ',', '.', ';', ':', '!', '?', '—', '-'])
}

fn first_meaningful_line(text: &str) -> &str {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
}

/// Instant deterministic title from the opening message: first meaningful line trimmed to a
/// word boundary, then `…` when cut past the 48-character budget. Never fails.
pub fn derive_session_title(message: &str) -> Option<String> {
    if !is_titleable_user_message(message) {
        return None;
    }
    let input = build_session_title_input(message);
    let mut line = collapse_whitespace(first_meaningful_line(&input));
    if line.is_empty() {
        return None;
    }
    if line.chars().count() > SESSION_TITLE_DERIVED_CHARS {
        let cut: String = line.chars().take(SESSION_TITLE_DERIVED_CHARS).collect();
        let base = match cut.rfind(' ') {
            Some(index) if cut[..index].chars().count() > SESSION_TITLE_DERIVED_CHARS / 2 => {
                cut[..index].to_owned()
            }
            _ => cut,
        };
        line = format!("{}…", trim_title_tail(&base));
    }
    let trimmed = trim_title_tail(line.trim()).trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

fn strip_title_prefix(text: &str) -> &str {
    if text.len() >= 6 && text[..6].eq_ignore_ascii_case("title:") {
        text[6..].trim_start()
    } else {
        text
    }
}

fn extract_json_title(raw: &str) -> Option<String> {
    if let Ok(serde_json::Value::Object(map)) = serde_json::from_str::<serde_json::Value>(raw) {
        if let Some(title) = map.get("title").and_then(serde_json::Value::as_str) {
            let title = title.trim();
            if !title.is_empty() {
                return Some(title.to_owned());
            }
        }
    }
    let marker = "\"title\"";
    let start = raw.find(marker)?;
    let after = raw[start + marker.len()..].trim_start();
    let after = after.strip_prefix(':')?.trim_start();
    let body = after.strip_prefix('"')?;
    let mut escaped = false;
    let mut end = None;
    for (index, character) in body.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if character == '\\' {
            escaped = true;
            continue;
        }
        if character == '"' {
            end = Some(index);
            break;
        }
    }
    let end = end?;
    let quoted = format!("\"{}\"", &body[..end]);
    if let Ok(serde_json::Value::String(value)) = serde_json::from_str::<serde_json::Value>(&quoted)
    {
        let value = value.trim();
        if !value.is_empty() {
            return Some(value.to_owned());
        }
    }
    let value = body[..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn is_truncated_structured_output(raw: &str) -> bool {
    raw.starts_with("{\"")
        || raw.starts_with("[\"")
        || raw.starts_with("[{")
        || (raw.starts_with("```") && raw.matches("```").count() % 2 == 1)
}

fn strip_think_blocks(text: &str) -> String {
    const THINK_OPEN: &str = concat!("<", "think>");
    const THINK_CLOSE: &str = concat!("</", "think>");
    let mut current = text;
    if let Some(start) = current.find(THINK_OPEN) {
        let rest = &current[start + THINK_OPEN.len()..];
        if let Some(close) = rest.find(THINK_CLOSE) {
            current = &rest[close + THINK_CLOSE.len()..];
        } else {
            return String::new();
        }
    }
    current.to_owned()
}

fn normalised_title_key(text: &str) -> String {
    text.trim()
        .trim_matches(|character: char| !character.is_alphanumeric())
        .to_lowercase()
}

fn is_prompt_example_echo(title: &str) -> bool {
    let key = normalised_title_key(title);
    SESSION_TITLE_PROMPT_EXAMPLE_ECHOES
        .iter()
        .any(|example| *example == key)
}

/// The prompt's greeting placeholder is persisted at derived authority so the next substantive
/// turn can replace it.
pub fn is_provisional_session_title(title: &str) -> bool {
    let key = normalised_title_key(title);
    key == "friendly greeting" || key == "friendly greeting in chat"
}

fn cjk_char_count(text: &str) -> usize {
    text.chars()
        .filter(|character| {
            let code = *character as u32;
            matches!(
                code,
                0x3000..=0x303f
                    | 0x3040..=0x30ff
                    | 0x3400..=0x4dbf
                    | 0x4e00..=0x9fff
                    | 0xac00..=0xd7af
                    | 0xfa0e..=0xfa29
                    | 0xff01..=0xff9f
                    | 0x20000..=0x33479
            )
        })
        .count()
}

fn has_sentence_punctuation(text: &str) -> bool {
    let characters: Vec<char> = text.chars().collect();
    for (index, character) in characters.iter().enumerate() {
        if matches!(character, '。' | '!' | '?' | ',') {
            return true;
        }
        if *character == '.' {
            let next = characters.get(index + 1);
            if next.is_none() || next.is_some_and(|character| character.is_whitespace()) {
                return true;
            }
        }
    }
    false
}

fn is_answer_shaped(title: &str) -> bool {
    if title.split_whitespace().count() > SESSION_TITLE_MAX_WORDS {
        return true;
    }
    let cjk = cjk_char_count(title);
    cjk > SESSION_TITLE_UNPUNCTUATED_CJK_CHARS
        || (cjk > SESSION_TITLE_CJK_CHARS && has_sentence_punctuation(title))
}

fn clean_model_title(text: &str) -> Option<String> {
    let collapsed = collapse_whitespace(text)
        .trim_matches(['"', '\''])
        .trim()
        .to_owned();
    let stripped = strip_title_prefix(&collapsed)
        .trim_matches(['"', '\''])
        .trim();
    let cleaned = trim_title_tail(stripped).trim();
    if cleaned.is_empty() {
        return None;
    }
    let mut title = cleaned.to_owned();
    if title.chars().count() > SESSION_TITLE_MODEL_CHARS {
        let mut cut: String = title.chars().take(SESSION_TITLE_MODEL_CHARS - 3).collect();
        cut = cut.trim_end().to_owned();
        title = format!("{cut}...");
    }
    (!title.is_empty()).then_some(title)
}

/// Extract and validate a title from a model reply (JSON, loose JSON scan, or first-line prose).
/// Returns `None` for truncated structured output, answer-shaped replies, prompt-example echoes,
/// or empty titles so the caller keeps the instant derived title.
pub fn extract_model_session_title(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut content = trimmed.to_owned();
    if content.starts_with("```") {
        let rest = &content[3..];
        if let Some(newline) = rest.find('\n') {
            let body = &rest[newline + 1..];
            if let Some(end) = body.rfind("```") {
                content = body[..end].trim().to_owned();
            }
        }
    }
    let extracted = if let Some(title) = extract_json_title(&content) {
        Some(title)
    } else if is_truncated_structured_output(&content) {
        return None;
    } else {
        let stripped = strip_think_blocks(&content);
        let first = first_meaningful_line(&stripped);
        let prose = strip_title_prefix(first).trim_matches(['"', '\'']).trim();
        (!prose.is_empty()).then(|| prose.to_owned())
    }?;
    let raw_title = collapse_whitespace(&extracted);
    if raw_title.is_empty() || is_answer_shaped(&raw_title) {
        return None;
    }
    let title = clean_model_title(&raw_title)?;
    if is_prompt_example_echo(&title) {
        return None;
    }
    Some(title)
}

#[cfg(test)]
mod tests {
    use super::Agent;
    use crate::home::ProfileHome;
    use crate::provider::{CompletionMode, ProviderRoute};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn unsupported_streaming_does_not_append_assistant_output() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hermes-agent-provider-test-{}-{suffix}",
            std::process::id()
        ));
        let home =
            ProfileHome::resolve_from(Some("runtime"), Some(root.clone().into_os_string()), None)
                .unwrap();
        let agent = Agent::open(
            home,
            ProviderRoute {
                provider: "mock".into(),
                model: "mock".into(),
                base_url: None,
            },
        )
        .unwrap();

        let error = agent
            .chat_with_mode("hello", None, None, CompletionMode::Streaming)
            .unwrap_err();

        assert!(error.to_string().contains("streaming"));
        assert_eq!(agent.sessions(10).unwrap()[0].message_count, 1);
        // The agent's store holds the SQLite handle; close it before deleting the temp root.
        drop(agent);
        fs::remove_dir_all(root).unwrap();
    }
}
