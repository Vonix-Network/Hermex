//! Subagent scheduler for the `delegate_task` tool (PORT-CHECKLIST L5-10).
//!
//! The oracle's `agent.subagents` package builds one isolated child per task,
//! runs a batch under a bounded worker pool, and hands the parent a compact
//! result entry per task. This module ports that shape as a self-contained
//! scheduler: it validates a batch up front, isolates every child behind its
//! own session id and profile-home view, runs children through an executor
//! seam, and returns one [`TaskReport`] per input task in input order.
//!
//! The scheduler runs [`SubagentExecutor`] implementations. [`Executors::live`]
//! drives a real in-process child through the [`Agent`] API (resolving the
//! parent profile's provider route, or an injected provider factory for tests);
//! [`Executors::unavailable`] remains the fail-closed default for callers with
//! no runtime. Deterministic tests can still inject their own executor.
//!
//! Isolation contract:
//! - The parent scope exposes only a session id and a profile home; it has no
//!   transcript handle.
//! - A child receives a fresh [`ChildSession`] (unique session id and profile
//!   home) through its [`TaskSpec`]; it never receives parent messages.
//! - The parent receives [`TaskReport`] values only. There is no transcript,
//!   message list or session handle on the return contract.
//!
//! Cancellation is cooperative, matching the rest of the port: the scheduler
//! cancels the child's [`CancelToken`] and waits [`CANCEL_GRACE`] for the
//! executor to return its partial work. An executor that ignores the token is
//! detached after the grace window and reported as cancelled/timed out with
//! whatever progress it published, so a wedged child cannot stall the parent.

use crate::agent::{
    Agent, AgentToolOptions, MAX_TOOL_CALLS_LIMIT, MAX_TOOL_CALLS_PER_ROUND_LIMIT,
    MAX_TOOL_ROUNDS_LIMIT,
};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::provider::{catalog, default_provider_registry, resolve_route};
use crate::provider::{Provider, ProviderRoute, Usage};
use crate::tools::CancelToken;
use serde::Serialize;
use serde_json::{Map, Value};
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, LazyLock, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default bounded fan-out; the remainder queues FIFO.
pub const DEFAULT_MAX_CONCURRENCY: usize = 4;
/// Hard ceiling on concurrency accepted by [`DelegateLimits`].
pub const MAX_CONCURRENCY: usize = 16;
/// Default cap on the number of tasks in one batch.
pub const DEFAULT_MAX_TASKS: usize = 64;
/// Hard ceiling on the number of tasks in one batch.
pub const MAX_TASKS: usize = 256;
/// Default per-task deadline when a spec does not set one. L5-10 requires the
/// port to support a timeout of at least two hours.
pub const DEFAULT_TASK_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// Largest per-task deadline a spec may request.
pub const MAX_TASK_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);
/// Parent-visible summary budget, matching the oracle's `max_summary_chars`.
pub const MAX_SUMMARY_CHARS: usize = 24_000;
/// Maximum artifacts accepted from one child.
pub const MAX_ARTIFACTS: usize = 32;
/// Maximum characters in one artifact name.
pub const MAX_ARTIFACT_CHARS: usize = 512;
/// Maximum toolset names in an explicit child scope.
pub const MAX_TOOLSETS: usize = 32;
/// Maximum characters in a task id.
pub const MAX_TASK_ID_CHARS: usize = 128;

const CANCEL_GRACE: Duration = Duration::from_millis(100);
const SCHEDULER_TICK: Duration = Duration::from_millis(5);

/// Toolsets a child may never receive. Mirrors the oracle's
/// `DELEGATE_BLOCKED_TOOLS` plus the recursive/board bundles it strips.
const BLOCKED_TOOLSETS: &[&str] = &[
    "delegate_task",
    "delegation",
    "clarify",
    "memory",
    "cronjob_manage",
    "send_message",
    "desktop_project",
    "kanban",
];

/// The integration name carried by [`DelegateError::ExecutorUnavailable`].
pub const UNAVAILABLE_INTEGRATION: &str =
    "subagent provider execution is not wired in this lane (no SubagentExecutor configured)";

/// One scheduled child's specification.
///
/// Build with [`TaskSpec::new`] and the `with_*` methods. The scheduler
/// overwrites `isolation` and `progress` before running, so caller-supplied
/// values cannot leak one child's view of the parent into another.
#[derive(Debug, Clone)]
pub struct TaskSpec {
    /// Stable id used in the report and for cancellation.
    pub id: String,
    /// What the child must accomplish. Empty/whitespace goals are refused.
    pub goal: String,
    /// Background the child needs. Never inherited from the parent implicitly.
    pub context: String,
    /// Optional model override; the provider is inherited when omitted.
    pub model: Option<String>,
    /// Optional provider override; must name a catalog provider.
    pub provider: Option<String>,
    /// Toolset scope: inherit the parent's surface or request an explicit one.
    pub toolsets: ToolsetScope,
    /// `None` or [`Duration::ZERO`] selects [`DelegateLimits::default_timeout`].
    pub timeout: Option<Duration>,
    /// Artifact names this child is expected to produce.
    pub artifacts: Vec<String>,
    /// Caller manifest key echoed on the task's result entry (v1.1.1 queued fan-out).
    pub key: Option<String>,
    /// Delivery group used by fail-fast grouping.
    pub group: Option<String>,
    images: Vec<String>,
    isolation: Option<ChildSession>,
    progress: ProgressSink,
    steer_inbox: SteerInbox,
    history: Vec<TranscriptMessage>,
    resumed_session_id: Option<String>,
    resumed_profile_home: Option<PathBuf>,
}

impl TaskSpec {
    pub fn new(id: impl Into<String>, goal: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            goal: goal.into(),
            context: String::new(),
            model: None,
            provider: None,
            toolsets: ToolsetScope::InheritParent,
            timeout: None,
            artifacts: Vec::new(),
            key: None,
            group: None,
            images: Vec::new(),
            isolation: None,
            progress: ProgressSink::new(),
            steer_inbox: SteerInbox::new(),
            history: Vec::new(),
            resumed_session_id: None,
            resumed_profile_home: None,
        }
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub fn with_toolsets(mut self, toolsets: Vec<String>) -> Self {
        self.toolsets = ToolsetScope::Only(toolsets);
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_artifacts(mut self, artifacts: Vec<String>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub fn with_key(mut self, key: Option<String>) -> Self {
        self.key = key;
        self
    }

    pub fn with_group(mut self, group: Option<String>) -> Self {
        self.group = group;
        self
    }

    /// Local paths or http(s) URLs the child must see on its first turn.
    pub fn with_images(mut self, images: Vec<String>) -> Self {
        self.images = images;
        self
    }

    pub fn images(&self) -> &[String] {
        &self.images
    }

    pub fn with_artifact(mut self, artifact: impl Into<String>) -> Self {
        self.artifacts.push(artifact.into());
        self
    }

    /// The scheduler-assigned child session, present inside the executor.
    pub fn child_session(&self) -> Option<&ChildSession> {
        self.isolation.as_ref()
    }

    /// Partial-output channel for this task. The executor publishes progress
    /// here so a timeout or cancellation can return real partial work.
    pub fn progress(&self) -> &ProgressSink {
        &self.progress
    }

    /// Steering text queued for a live child. The executor drains it at a
    /// delivery boundary; steering never cuts an in-flight tool call.
    pub fn steer_inbox(&self) -> &SteerInbox {
        &self.steer_inbox
    }

    /// Conversation history restored when this task is a `continue` of a
    /// finished child. Empty for a fresh spawn.
    pub fn history(&self) -> &[TranscriptMessage] {
        &self.history
    }

    /// The preserved child session id for a continuation, if any.
    pub fn resumed_session_id(&self) -> Option<&str> {
        self.resumed_session_id.as_deref()
    }

    /// Attach restored history and preserve the child's original session id.
    /// Public so callers using the scheduler directly can exercise the
    /// continuation seam the same way `delegate_task(action='continue')` does.
    pub fn with_continuation(
        mut self,
        session_id: impl Into<String>,
        history: Vec<TranscriptMessage>,
    ) -> Self {
        self.resumed_session_id = Some(session_id.into());
        self.history = history;
        self
    }

    /// Profile home of the continued child's original session.
    pub fn with_resumed_profile_home(mut self, home: impl Into<PathBuf>) -> Self {
        self.resumed_profile_home = Some(home.into());
        self
    }
}

/// Which tools a child may use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolsetScope {
    /// Inherit the parent's enabled toolsets (still minus blocked tools).
    InheritParent,
    /// Request an explicit surface. Unknown names are passed through; blocked
    /// names are refused during validation.
    Only(Vec<String>),
}

/// The parent's delegation identity. It deliberately contains no transcript
/// or message access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParentScope {
    pub session_id: String,
    pub profile_home: PathBuf,
}

impl ParentScope {
    pub fn new(
        session_id: impl Into<String>,
        profile_home: impl Into<PathBuf>,
    ) -> Result<Self, DelegateError> {
        let session_id = session_id.into();
        let profile_home = profile_home.into();
        if session_id.trim().is_empty() {
            return Err(DelegateError::InvalidParent(
                "session_id must not be empty".into(),
            ));
        }
        if profile_home.as_os_str().is_empty() {
            return Err(DelegateError::InvalidParent(
                "profile_home must not be empty".into(),
            ));
        }
        Ok(Self {
            session_id,
            profile_home,
        })
    }
}

/// A child's isolated view: unique session id plus its own profile home.
///
/// Both values are private so a child cannot be repointed at the parent's
/// session or home after the scheduler assigns them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSession {
    session_id: String,
    profile_home: PathBuf,
}

impl ChildSession {
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn profile_home(&self) -> &Path {
        &self.profile_home
    }

    /// This child's own transcript location. Never part of the parent-visible
    /// report.
    pub fn transcript_path(&self) -> PathBuf {
        self.profile_home.join("transcript.jsonl")
    }

    fn resumed(session_id: String, profile_home: PathBuf) -> Self {
        Self {
            session_id,
            profile_home,
        }
    }

    fn derive(parent: &ParentScope, index: usize, task_id: &str) -> Self {
        let mut slug = String::new();
        for character in task_id.chars() {
            if character.is_ascii_alphanumeric() || character == '-' || character == '_' {
                slug.push(character.to_ascii_lowercase());
            } else if !slug.ends_with('_') {
                slug.push('_');
            }
            if slug.len() >= 48 {
                break;
            }
        }
        let slug = slug.trim_matches('_');
        let slug = if slug.is_empty() { "task" } else { slug };
        Self {
            session_id: format!("{}:subagent:{index}:{slug}", parent.session_id),
            profile_home: parent
                .profile_home
                .join("subagents")
                .join(format!("{index:03}-{slug}")),
        }
    }
}

/// Counters reported by one child. Presented in the parent-visible report as
/// plain integers, with cost omitted when the executor did not price the run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct TaskUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

impl From<Usage> for TaskUsage {
    fn from(usage: Usage) -> Self {
        Self {
            prompt_tokens: usage.prompt_tokens.unwrap_or(0),
            completion_tokens: usage.completion_tokens.unwrap_or(0),
            cached_tokens: usage.cached_tokens.unwrap_or(0),
            cache_creation_tokens: usage.cache_creation_tokens.unwrap_or(0),
            reasoning_tokens: usage.reasoning_tokens.unwrap_or(0),
            cost_usd: usage.cost_usd,
        }
    }
}

/// Partial work published by a child before it finishes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PartialOutput {
    pub summary: String,
    pub artifacts: Vec<String>,
    pub usage: TaskUsage,
}

/// Shared, cloneable progress slot. The executor may publish at any point;
/// the scheduler snapshots it if the child times out or is cancelled.
#[derive(Debug, Clone, Default)]
pub struct ProgressSink {
    inner: Arc<Mutex<PartialOutput>>,
}

impl ProgressSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn publish(&self, output: PartialOutput) {
        *lock(&self.inner) = output;
    }

    pub fn publish_summary(&self, summary: impl Into<String>) {
        lock(&self.inner).summary = summary.into();
    }

    pub fn publish_usage(&self, usage: TaskUsage) {
        lock(&self.inner).usage = usage;
    }

    pub fn add_artifact(&self, artifact: impl Into<String>) {
        let artifact = artifact.into().trim().to_owned();
        if artifact.is_empty() {
            return;
        }
        let mut output = lock(&self.inner);
        if !output.artifacts.contains(&artifact) && output.artifacts.len() < MAX_ARTIFACTS {
            output.artifacts.push(artifact);
        }
    }

    pub fn snapshot(&self) -> PartialOutput {
        lock(&self.inner).clone()
    }
}

/// A successful child run. Status is assigned by the scheduler from this
/// outcome plus cancellation/timeout state, never by the executor.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TaskOutcome {
    pub summary: String,
    pub artifacts: Vec<String>,
    pub usage: TaskUsage,
}

/// Final per-task status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Completed,
    Failed,
    Cancelled,
    TimedOut,
}

impl TaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::TimedOut => "timed_out",
        }
    }
}

/// The parent-visible return contract for one child.
///
/// Exactly these fields cross the isolation boundary: a status, the child's
/// self-reported summary, its artifacts, an optional error, and usage.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskReport {
    pub id: String,
    pub status: TaskStatus,
    pub summary: String,
    pub artifacts: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub usage: TaskUsage,
    /// Caller manifest key echoed on the model-facing result entry.
    #[serde(skip)]
    pub key: Option<String>,
    /// True when the child never started (queued work stopped by fail-fast or cost ceiling).
    #[serde(skip)]
    pub not_started: bool,
    /// Task index whose fail-fast failure stopped this child.
    #[serde(skip)]
    pub cancel_requested_by: Option<usize>,
}

// ── Live control plane (delegate_task action=list/steer/stop/continue) ──────

/// Cap on finished children retained for `action='continue'`.
pub const RECENT_SUBAGENTS_CAP: usize = 200;

const LIST_EMPTY_NOTE: &str = "No live subagents right now. Children that already finished have delivered (or will deliver) their results as normal completion messages — there is nothing to steer or stop.";
const STOP_NOTE: &str = "The subagent stops at its next iteration boundary (in-flight tool calls are asked to cancel). Its partial result still re-enters the conversation as a completion message — do not wait or poll.";
const STEER_NOTE: &str = "Steering text queued. The subagent sees it as a user message after its current tool calls, which are never cut. If the child finishes before a delivery boundary remains, the text is reported back as missed_steer in its completion entry.";
const STEER_CLOSED: &str = "Subagent '{sid}' is no longer accepting steering (finishing or already finished). Its result arrives as a normal completion message; once it has, action='continue' with this subagent_id gives it a follow-up.";
const STOP_FAILED: &str = "Could not interrupt '{sid}' — it likely finished in the last moment. Its result arrives as a normal completion message.";
const NO_LIVE: &str = "No live subagent '{sid}' in this conversation's spawn tree. It may have already finished (its result arrives as a normal completion message). Use action='list' to see live children.";
const CONTINUE_NOT_FOUND: &str = "No finished subagent '{sid}' in this conversation's spawn tree can be continued (unknown id, not yours, or no longer retained). Spawn a new task instead.";
const CONTINUE_RUNNING: &str =
    "Subagent '{sid}' is still running: use action='steer' to send it this message.";
const CONTINUE_STOPPING: &str = "Subagent '{sid}' is still stopping: its previous run has not exited yet. Try again shortly; if this persists, spawn a new task.";
const CONTINUE_NO_TRANSCRIPT: &str =
    "Subagent '{sid}' has no saved transcript to continue from. Spawn a new task instead.";
const CONTINUE_REQUIRED: &str = "action='continue' requires subagent_id (a finished child of yours) and a non-empty 'message' (its next instruction).";

/// One turn in a child's retained conversation transcript.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranscriptMessage {
    pub role: String,
    pub content: String,
}

impl TranscriptMessage {
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: "user".into(),
            content: content.into(),
        }
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
        }
    }
}

/// Steering text queued for a live child. Drain happens at an iteration
/// boundary; accepted text is never dropped mid-tool-call.
#[derive(Clone, Debug, Default)]
pub struct SteerInbox {
    pending: Arc<Mutex<Vec<String>>>,
}

impl SteerInbox {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&self, message: impl Into<String>) {
        lock(&self.pending).push(message.into());
    }

    pub fn drain(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.pending))
    }

    pub fn is_empty(&self) -> bool {
        lock(&self.pending).is_empty()
    }

    pub fn len(&self) -> usize {
        lock(&self.pending).len()
    }
}

/// What `action='continue'` needs to rebuild a finished child: its original
/// prompt inputs, preserved session, saved transcript, and executor seam.
#[derive(Clone, Debug)]
pub struct ResumeSpec {
    pub goal: String,
    pub context: String,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub toolsets: ToolsetScope,
    pub timeout: Option<Duration>,
    pub artifacts: Vec<String>,
    pub images: Vec<String>,
    pub profile_home: PathBuf,
    pub session_id: String,
    pub transcript: Vec<TranscriptMessage>,
}

impl ResumeSpec {
    fn initial_user_turn(context: &str, goal: &str) -> TranscriptMessage {
        let context = context.trim();
        let content = if context.is_empty() {
            format!("TASK:\n{goal}")
        } else {
            format!("CONTEXT:\n{context}\n\nTASK:\n{goal}")
        };
        TranscriptMessage::user(content)
    }
}

/// A live child registered for control actions. Executors and scheduler tests
/// can register one directly; the scheduler populates the resume/executor
/// fields for `action='continue'`.
pub struct LiveSubagent {
    pub subagent_id: String,
    pub parent_id: Option<String>,
    pub owner_session_id: String,
    pub ancestor_owner_session_ids: Vec<String>,
    pub goal: String,
    pub model: Option<String>,
    pub status: String,
    pub accepting_steer: bool,
    pub live_transcript: Option<String>,
    pub started_at: Option<f64>,
    pub cancel: CancelToken,
    pub inbox: SteerInbox,
    executor: Option<Arc<dyn SubagentExecutor>>,
    resume: Option<ResumeSpec>,
    seq: u64,
}

impl LiveSubagent {
    pub fn new(
        subagent_id: impl Into<String>,
        owner_session_id: impl Into<String>,
        goal: impl Into<String>,
    ) -> Self {
        Self {
            subagent_id: subagent_id.into(),
            parent_id: None,
            owner_session_id: owner_session_id.into(),
            ancestor_owner_session_ids: Vec::new(),
            goal: goal.into(),
            model: None,
            status: "running".into(),
            accepting_steer: true,
            live_transcript: None,
            started_at: Some(now_epoch_secs()),
            cancel: CancelToken::new(),
            inbox: SteerInbox::new(),
            executor: None,
            resume: None,
            seq: 0,
        }
    }
}

struct RecentSubagent {
    goal: String,
    delegation_id: Option<String>,
    owner_agent_session_id: String,
    ancestor_owner_session_ids: BTreeSet<String>,
    state: &'static str,
    resume: Option<ResumeSpec>,
    executor: Option<Arc<dyn SubagentExecutor>>,
    seq: u64,
}

#[derive(Default)]
struct SubagentRegistryState {
    active: BTreeMap<String, LiveSubagent>,
    recent: BTreeMap<String, RecentSubagent>,
    lineage: BTreeMap<String, String>,
    next_seq: u64,
}

static SUBAGENT_REGISTRY: LazyLock<Mutex<SubagentRegistryState>> =
    LazyLock::new(|| Mutex::new(SubagentRegistryState::default()));

fn subagent_registry() -> &'static Mutex<SubagentRegistryState> {
    &SUBAGENT_REGISTRY
}

fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

/// Record a parent-session compression rotation so a child dispatched under
/// the old session id stays owned by the rotated conversation.
pub fn register_session_lineage(previous_session_id: &str, current_session_id: &str) {
    if previous_session_id.is_empty() || current_session_id.is_empty() {
        return;
    }
    lock(subagent_registry()).lineage.insert(
        previous_session_id.to_owned(),
        current_session_id.to_owned(),
    );
}

fn lineage_tip(state: &SubagentRegistryState, session_id: &str) -> String {
    let mut current = session_id.to_owned();
    for _ in 0..32 {
        let Some(next) = state.lineage.get(&current) else {
            break;
        };
        if next == &current {
            break;
        }
        current = next.clone();
    }
    current
}

fn owners_match(
    state: &SubagentRegistryState,
    owner_session_id: &str,
    ancestor_owner_session_ids: &[String],
    parent_session_id: &str,
) -> bool {
    let mut owners: BTreeSet<String> = ancestor_owner_session_ids
        .iter()
        .filter(|owner| !owner.is_empty())
        .cloned()
        .collect();
    if !owner_session_id.is_empty() {
        owners.insert(owner_session_id.to_owned());
    }
    if owners.contains(parent_session_id) {
        return true;
    }
    if parent_session_id.is_empty() || owners.is_empty() {
        return false;
    }
    let parent_tip = lineage_tip(state, parent_session_id);
    owners.iter().any(|owner| {
        let tip = lineage_tip(state, owner);
        tip == parent_session_id || tip == parent_tip
    })
}

fn record_owned(
    state: &SubagentRegistryState,
    record: &LiveSubagent,
    parent_session_id: &str,
) -> bool {
    owners_match(
        state,
        &record.owner_session_id,
        &record.ancestor_owner_session_ids,
        parent_session_id,
    )
}

fn recent_owned(
    state: &SubagentRegistryState,
    record: &RecentSubagent,
    parent_session_id: &str,
) -> bool {
    let ancestors: Vec<String> = record.ancestor_owner_session_ids.iter().cloned().collect();
    owners_match(
        state,
        &record.owner_agent_session_id,
        &ancestors,
        parent_session_id,
    )
}

/// Register a live child. A re-used id replaces the previous live record.
pub fn register_live_subagent(mut record: LiveSubagent) {
    if record.subagent_id.is_empty() {
        return;
    }
    let mut state = lock(subagent_registry());
    state.next_seq = state.next_seq.wrapping_add(1);
    record.seq = state.next_seq;
    state.active.insert(record.subagent_id.clone(), record);
}

/// Remove a live record without creating a continuable recent record (used
/// when a child never started).
pub fn abandon_live_subagent(subagent_id: &str) {
    lock(subagent_registry()).active.remove(subagent_id);
}

/// Number of live subagents owned by `parent_session_id` whose result the parent has not been
/// handed yet (`owed_result_count` in `agent/subagents/background.py`). A finished child leaves
/// the live registry in the same step its report is returned to the parent, so the turn that
/// consumes the result sees zero and resumes the goal; abandoning or removing a record clears
/// its debt too.
pub fn owed_result_count(parent_session_id: &str) -> usize {
    let state = lock(subagent_registry());
    state
        .active
        .values()
        .filter(|record| record_owned(&state, record, parent_session_id))
        .count()
}

/// Whether any subagent owned by `parent_session_id` is still live (`has_live_for_session`).
pub fn has_live_for_session(parent_session_id: &str) -> bool {
    let state = lock(subagent_registry());
    state
        .active
        .values()
        .any(|record| record_owned(&state, record, parent_session_id))
}

/// Retain a finished child as resumable (`summary` is appended to the saved
/// conversation when present).
pub fn finish_live_subagent(subagent_id: &str, summary: Option<&str>) {
    let mut state = lock(subagent_registry());
    let Some(mut record) = state.active.remove(subagent_id) else {
        return;
    };
    if let Some(resume) = record.resume.as_mut() {
        if let Some(summary) = summary {
            if !summary.trim().is_empty() {
                resume
                    .transcript
                    .push(TranscriptMessage::assistant(summary));
            }
        }
    }
    let mut ancestors: BTreeSet<String> = record
        .ancestor_owner_session_ids
        .into_iter()
        .filter(|owner| !owner.is_empty())
        .collect();
    if let Some(previous) = state.recent.get(subagent_id) {
        ancestors.extend(previous.ancestor_owner_session_ids.iter().cloned());
        if !previous.owner_agent_session_id.is_empty() {
            ancestors.insert(previous.owner_agent_session_id.clone());
        }
    }
    state.next_seq = state.next_seq.wrapping_add(1);
    let recent = RecentSubagent {
        goal: record.goal,
        delegation_id: None,
        owner_agent_session_id: record.owner_session_id,
        ancestor_owner_session_ids: ancestors,
        state: "resumable",
        resume: record.resume,
        executor: record.executor,
        seq: state.next_seq,
    };
    state.recent.insert(subagent_id.to_owned(), recent);
    while state.recent.len() > RECENT_SUBAGENTS_CAP {
        let Some(oldest) = state
            .recent
            .iter()
            .min_by_key(|(_, record)| record.seq)
            .map(|(id, _)| id.clone())
        else {
            break;
        };
        state.recent.remove(&oldest);
    }
}

/// Test/cleanup helper: forget both live and recent records for one id.
pub fn remove_subagent_record(subagent_id: &str) {
    let mut state = lock(subagent_registry());
    state.active.remove(subagent_id);
    state.recent.remove(subagent_id);
}

fn template_note(template: &str, sid: &str) -> String {
    template.replace("{sid}", sid)
}

/// `action='list'` payload scoped to the caller's conversation.
pub fn list_subagents(parent_session_id: &str) -> Value {
    let state = lock(subagent_registry());
    let now = now_epoch_secs();
    let mut active: Vec<&LiveSubagent> = state.active.values().collect();
    active.sort_by_key(|record| record.seq);
    let entries: Vec<Value> = active
        .into_iter()
        .filter(|record| record_owned(&state, record, parent_session_id))
        .map(|record| {
            let running_seconds = record
                .started_at
                .map(|started| ((now - started).max(0.0) * 10.0).round() / 10.0);
            serde_json::json!({
                "subagent_id": record.subagent_id,
                "parent_id": record.parent_id,
                "goal": record.goal,
                "model": record.model,
                "status": record.status,
                "running_seconds": running_seconds,
                "accepting_steer": record.accepting_steer,
                "live_transcript": record.live_transcript,
            })
        })
        .collect();
    let count = entries.len();
    let mut payload = serde_json::json!({
        "action": "list",
        "count": count,
        "subagents": entries,
    });
    if count == 0 {
        if let Some(object) = payload.as_object_mut() {
            object.insert("note".into(), Value::String(LIST_EMPTY_NOTE.into()));
        }
    }
    payload
}

fn normalize_control_action(action: &str) -> String {
    action.trim().to_ascii_lowercase()
}

fn require_control_sid(
    state: &SubagentRegistryState,
    action: &str,
    subagent_id: Option<&str>,
    parent_session_id: &str,
) -> Result<(String, String), String> {
    let sid = subagent_id.unwrap_or("").trim();
    if sid.is_empty() {
        return Err(format!(
            "action='{action}' requires subagent_id (from the spawn dispatch response or action='list')."
        ));
    }
    let Some(record) = state.active.get(sid) else {
        return Err(template_note(NO_LIVE, sid));
    };
    if !record_owned(state, record, parent_session_id) {
        return Err(template_note(NO_LIVE, sid));
    }
    Ok((sid.to_owned(), record.owner_session_id.clone()))
}

/// `action='steer'`: queue text into a live owned child.
pub fn steer_subagent(
    parent_session_id: &str,
    subagent_id: Option<&str>,
    message: Option<&str>,
) -> Result<Value, String> {
    let state = lock(subagent_registry());
    let (sid, _) = require_control_sid(&state, "steer", subagent_id, parent_session_id)?;
    let text = message.unwrap_or("").trim();
    if text.is_empty() {
        return Err(
            "action='steer' requires a non-empty 'message' describing the course correction."
                .into(),
        );
    }
    let record = state
        .active
        .get(&sid)
        .expect("require_control_sid found the live record");
    if !record.accepting_steer {
        return Err(template_note(STEER_CLOSED, &sid));
    }
    record.inbox.push(text);
    Ok(serde_json::json!({
        "action": "steer",
        "subagent_id": sid,
        "status": "queued",
        "note": STEER_NOTE,
    }))
}

/// `action='stop'`: request cooperative cancellation of a live owned child.
pub fn stop_subagent(parent_session_id: &str, subagent_id: Option<&str>) -> Result<Value, String> {
    let state = lock(subagent_registry());
    let (sid, _) = require_control_sid(&state, "stop", subagent_id, parent_session_id)?;
    let record = state
        .active
        .get(&sid)
        .expect("require_control_sid found the live record");
    record.cancel.cancel();
    Ok(serde_json::json!({
        "action": "stop",
        "subagent_id": sid,
        "status": "interrupt_requested",
        "note": STOP_NOTE,
    }))
}

/// `action='continue'`: run `message` as the next user turn of a finished
/// owned child, preserving its subagent id, session id, route inputs and
/// transcript. Returns the scheduler report for the continued run.
pub fn continue_subagent(
    parent_session_id: &str,
    subagent_id: Option<&str>,
    message: Option<&str>,
) -> Result<TaskReport, String> {
    let sid = subagent_id.unwrap_or("").trim();
    let text = message.unwrap_or("").trim();
    if sid.is_empty() || text.is_empty() {
        return Err(CONTINUE_REQUIRED.into());
    }
    let (spec, executor, restored) = {
        let mut state = lock(subagent_registry());
        if let Some(live) = state.active.get(sid) {
            if record_owned(&state, live, parent_session_id) {
                return Err(template_note(CONTINUE_RUNNING, sid));
            }
        }
        let Some(record) = state.recent.get(sid) else {
            return Err(template_note(CONTINUE_NOT_FOUND, sid));
        };
        if !recent_owned(&state, record, parent_session_id) {
            return Err(template_note(CONTINUE_NOT_FOUND, sid));
        }
        if record.state != "resumable" {
            return Err(template_note(CONTINUE_STOPPING, sid));
        }
        let Some(spec) = record.resume.clone() else {
            return Err(template_note(CONTINUE_NOT_FOUND, sid));
        };
        if spec.transcript.is_empty() {
            return Err(template_note(CONTINUE_NO_TRANSCRIPT, sid));
        }
        let executor = record.executor.clone();
        // Claim the resume slot so a second concurrent continue sees no spec.
        if let Some(record) = state.recent.get_mut(sid) {
            record.state = "stopping";
            record.resume = None;
        }
        (spec, executor, true)
    };
    let mut history = spec.transcript.clone();
    history.push(TranscriptMessage::user(text));
    let mut task = TaskSpec::new(sid, spec.goal.clone())
        .with_context(spec.context.clone())
        .with_toolsets(match &spec.toolsets {
            ToolsetScope::InheritParent => Vec::new(),
            ToolsetScope::Only(names) => names.clone(),
        })
        .with_artifacts(spec.artifacts.clone())
        .with_images(spec.images.clone())
        .with_continuation(spec.session_id.clone(), history)
        .with_resumed_profile_home(spec.profile_home.clone());
    if matches!(spec.toolsets, ToolsetScope::InheritParent) {
        task.toolsets = ToolsetScope::InheritParent;
    }
    if let Some(model) = spec.model.clone() {
        task = task.with_model(model);
    }
    if let Some(provider) = spec.provider.clone() {
        task = task.with_provider(provider);
    }
    if let Some(timeout) = spec.timeout {
        task = task.with_timeout(timeout);
    }
    let parent = ParentScope::new(parent_session_id, spec.profile_home.clone())
        .map_err(|error| format!("Could not continue subagent '{sid}': {error}"))?;
    let executor = executor.unwrap_or_else(|| Arc::new(Executors::unavailable()));
    let scheduler = DelegateScheduler::new(parent, executor).with_control_registry();
    match scheduler.run(vec![task]) {
        Ok(mut reports) => Ok(reports.remove(0)),
        Err(error) => {
            if restored {
                if let Some(record) = lock(subagent_registry()).recent.get_mut(sid) {
                    if record.state == "stopping" {
                        record.state = "resumable";
                        record.resume = Some(spec);
                    }
                }
            }
            Err(format!("Could not continue subagent '{sid}': {error}"))
        }
    }
}

fn resolve_control_action(action: &str) -> String {
    normalize_control_action(action)
}

/// Dispatch a control action (`list`, `steer`, `stop`, `continue`) for one
/// parent conversation. Used by the `delegate_task` handler.
pub fn control_delegate_action(
    parent_session_id: &str,
    action: &str,
    subagent_id: Option<&str>,
    message: Option<&str>,
) -> Result<Value, String> {
    match resolve_control_action(action).as_str() {
        "list" => Ok(list_subagents(parent_session_id)),
        "steer" => steer_subagent(parent_session_id, subagent_id, message),
        "stop" => stop_subagent(parent_session_id, subagent_id),
        "continue" => continue_subagent(parent_session_id, subagent_id, message).map(|report| {
            let entry = report_result_entry(0, &report, 0.0);
            serde_json::json!({
                "results": [entry],
                "total_duration_seconds": 0.0,
            })
        }),
        other => Err(format!(
            "Unknown action '{other}'. Use spawn (default), list, steer, stop, or continue."
        )),
    }
}

/// Convert one scheduler report into the model-facing per-task result entry.
pub fn report_result_entry(index: usize, report: &TaskReport, duration_seconds: f64) -> Value {
    let mut map = Map::new();
    map.insert("task_index".into(), serde_json::json!(index));
    map.insert("subagent_id".into(), serde_json::json!(report.id));
    map.insert("status".into(), serde_json::json!(report.status.as_str()));
    map.insert("summary".into(), serde_json::json!(report.summary));
    map.insert("artifacts".into(), serde_json::json!(report.artifacts));
    map.insert("error".into(), serde_json::json!(report.error));
    map.insert(
        "duration_seconds".into(),
        serde_json::json!(duration_seconds),
    );
    if let Some(key) = &report.key {
        map.insert("key".into(), serde_json::json!(key));
    }
    if report.not_started {
        map.insert("not_started".into(), serde_json::json!(true));
    }
    if let Some(by) = report.cancel_requested_by {
        map.insert("cancel_requested_by".into(), serde_json::json!(by));
    }
    Value::Object(map)
}

/// Validation and executor failures.
#[derive(Debug, Clone, PartialEq)]
pub enum DelegateError {
    /// The batch contained no tasks.
    EmptyBatch,
    /// The batch exceeded [`DelegateLimits::max_tasks`].
    TooManyTasks { provided: usize, max: usize },
    /// The configured limits violate the hard caps.
    InvalidLimits(String),
    /// The parent scope is malformed.
    InvalidParent(String),
    /// One task's specification is malformed.
    InvalidTask { task_id: String, message: String },
    /// Two tasks used the same id.
    DuplicateTaskId(String),
    /// A provider override is not in the static catalog.
    UnknownProvider(String),
    /// A per-task deadline exceeds [`DelegateLimits::max_timeout`].
    TaskTimeout {
        task_id: String,
        requested_ms: u128,
        max_ms: u128,
    },
    /// No executor is wired for this runtime.
    ExecutorUnavailable { integration: &'static str },
    /// The child was stopped cooperatively.
    Cancelled(String),
    /// The child failed before producing a usable summary.
    Failed(String),
}

impl Display for DelegateError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyBatch => write!(formatter, "delegate_task requires at least one task"),
            Self::TooManyTasks { provided, max } => write!(
                formatter,
                "too many subagent tasks: {provided} provided, maximum is {max}"
            ),
            Self::InvalidLimits(message) => {
                write!(formatter, "invalid delegation limits: {message}")
            }
            Self::InvalidParent(message) => {
                write!(formatter, "invalid parent delegation scope: {message}")
            }
            Self::InvalidTask { task_id, message } => {
                write!(formatter, "task {task_id:?}: {message}")
            }
            Self::DuplicateTaskId(id) => {
                write!(formatter, "duplicate subagent task id {id:?}")
            }
            Self::UnknownProvider(provider) => {
                write!(formatter, "unknown subagent provider {provider:?}")
            }
            Self::TaskTimeout {
                task_id,
                requested_ms,
                max_ms,
            } => write!(
                formatter,
                "task {task_id:?}: timeout {requested_ms}ms exceeds the {max_ms}ms limit"
            ),
            Self::ExecutorUnavailable { integration } => {
                write!(formatter, "subagent executor unavailable: {integration}")
            }
            Self::Cancelled(message) if message.trim().is_empty() => {
                write!(formatter, "subagent cancelled")
            }
            Self::Cancelled(message) => write!(formatter, "subagent cancelled: {message}"),
            Self::Failed(message) => write!(formatter, "subagent failed: {message}"),
        }
    }
}

impl std::error::Error for DelegateError {}

/// The executor seam. Implementations own model/provider integration; the
/// scheduler owns validation, fan-out, deadlines, cancellation and reporting.
pub trait SubagentExecutor: Send + Sync {
    fn run(&self, spec: &TaskSpec, cancel: &CancelToken) -> Result<TaskOutcome, DelegateError>;
}

/// Namespace for the executor implementations this lane provides.
pub struct Executors;

impl Executors {
    /// Fail-closed executor for a runtime with no provider integration.
    pub fn unavailable() -> UnavailableExecutor {
        UnavailableExecutor
    }

    /// Production executor: runs each child as an isolated in-process agent
    /// turn under its own child profile home and session.
    pub fn live(parent_home: ProfileHome) -> LiveExecutor {
        LiveExecutor::new(parent_home)
    }
}

type ProviderFactory = Arc<dyn Fn() -> Box<dyn Provider> + Send + Sync>;

/// In-process executor that drives a real child agent for each delegated task.
///
/// Route resolution follows the parent profile's `model` configuration with
/// optional `delegation.provider` / `delegation.model` overrides; provider and
/// model fields on the task spec take precedence. A test can bypass config
/// resolution with [`LiveExecutor::with_provider_factory`].
pub struct LiveExecutor {
    parent_home: ProfileHome,
    route_override: Option<ProviderRoute>,
    provider_factory: Option<ProviderFactory>,
}

impl LiveExecutor {
    pub fn new(parent_home: ProfileHome) -> Self {
        Self {
            parent_home,
            route_override: None,
            provider_factory: None,
        }
    }

    /// Use a fixed route and provider factory instead of resolving config and
    /// the default registry. The factory runs on the worker thread.
    pub fn with_provider_factory<F>(mut self, route: ProviderRoute, factory: F) -> Self
    where
        F: Fn() -> Box<dyn Provider> + Send + Sync + 'static,
    {
        self.route_override = Some(route);
        self.provider_factory = Some(Arc::new(factory));
        self
    }

    fn resolve_route(&self, spec: &TaskSpec) -> Result<ProviderRoute, DelegateError> {
        if let Some(route) = &self.route_override {
            let mut route = route.clone();
            if let Some(provider) = &spec.provider {
                route.provider = provider.clone();
            }
            if let Some(model) = &spec.model {
                route.model = model.clone();
            }
            return Ok(route);
        }
        let config = crate::config::load(&self.parent_home, false)
            .map_err(|error| DelegateError::Failed(format!("load delegation config: {error}")))?;
        let delegation_provider = crate::config::get(&config, "delegation.provider")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let delegation_model = crate::config::get(&config, "delegation.model")
            .and_then(|value| value.as_str())
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let registry = default_provider_registry();
        resolve_route(
            &registry,
            &config,
            spec.provider.as_deref().or(delegation_provider),
            spec.model.as_deref().or(delegation_model),
        )
        .map_err(|error| DelegateError::Failed(format!("resolve child provider route: {error}")))
    }

    fn max_rounds(&self) -> u32 {
        let configured = crate::config::load_unexpanded(&self.parent_home, false)
            .ok()
            .and_then(|config| crate::config::get(&config, "delegation.max_iterations").cloned())
            .and_then(|value| value.as_u64());
        match configured {
            Some(iterations) if iterations > 0 => {
                iterations.min(u64::from(MAX_TOOL_ROUNDS_LIMIT)) as u32
            }
            _ => MAX_TOOL_ROUNDS_LIMIT,
        }
    }

    fn build_provider(&self, route: &ProviderRoute) -> Result<Box<dyn Provider>, DelegateError> {
        if let Some(factory) = &self.provider_factory {
            return Ok(factory());
        }
        let canonical = crate::provider::runtime::canonical_provider(&route.provider);
        if canonical == "custom"
            || crate::provider::runtime::supports(&canonical)
            || crate::custom_endpoints::provider_entry(&self.parent_home, &route.provider).is_some()
        {
            return crate::provider::runtime::build_provider(&self.parent_home, route)
                .map_err(|error| DelegateError::Failed(format!("build child provider: {error}")));
        }
        let registry = default_provider_registry();
        registry
            .resolve(route)
            .map_err(|error| DelegateError::Failed(format!("build child provider: {error}")))
    }
}

impl SubagentExecutor for LiveExecutor {
    fn run(&self, spec: &TaskSpec, cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        if cancel.is_cancelled() {
            return Err(DelegateError::Cancelled("cancelled before start".into()));
        }
        let child = spec.child_session().ok_or_else(|| {
            DelegateError::Failed("live executor requires an isolated child session".into())
        })?;
        let route = self.resolve_route(spec)?;
        let child_home = ProfileHome {
            root: self.parent_home.root.clone(),
            home: child.profile_home().to_path_buf(),
            name: self.parent_home.name.clone(),
        };
        child_home.ensure().map_err(|error| {
            DelegateError::Failed(format!("prepare child profile home: {error}"))
        })?;
        let store = SessionStore::open(&child_home)
            .map_err(|error| DelegateError::Failed(format!("open child session store: {error}")))?;
        let session_id = child.session_id();
        if store
            .get(session_id)
            .map_err(|error| DelegateError::Failed(format!("read child session: {error}")))?
            .is_none()
        {
            let title: String = spec.goal.chars().take(80).collect();
            let started_at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs() as i64)
                .unwrap_or(0);
            store
                .create_session_with_id(
                    session_id,
                    &child_home.name,
                    &route.model,
                    Some(&title),
                    started_at,
                )
                .map_err(|error| DelegateError::Failed(format!("create child session: {error}")))?;
            if spec.history.len() > 1 {
                for message in &spec.history[..spec.history.len() - 1] {
                    store
                        .append_message(session_id, &message.role, &message.content)
                        .map_err(|error| {
                            DelegateError::Failed(format!("seed child history: {error}"))
                        })?;
                }
            }
        }
        let turn_message = if let Some(last) = spec.history.last() {
            last.content.clone()
        } else {
            ResumeSpec::initial_user_turn(&spec.context, &spec.goal).content
        };
        let agent = Agent::open(child_home.clone(), route.clone())
            .map_err(|error| DelegateError::Failed(format!("open child agent: {error}")))?;
        let provider = self.build_provider(&route)?;
        let mut options = AgentToolOptions::default();
        options.cancel = Some(cancel.clone());
        options.max_rounds = self.max_rounds();
        options.max_calls = MAX_TOOL_CALLS_LIMIT;
        options.max_calls_per_round = MAX_TOOL_CALLS_PER_ROUND_LIMIT;
        options.deadline = spec.timeout.map(|timeout| Instant::now() + timeout);

        let mut pending_message = Some(turn_message);
        let mut last_summary = String::new();
        let artifacts = collect_requested_artifacts(spec);
        let mut usage = TaskUsage::default();
        loop {
            let Some(message) = pending_message.take() else {
                break;
            };
            if cancel.is_cancelled() {
                return Err(DelegateError::Cancelled("cancelled".into()));
            }
            match agent.chat_existing_with_tools_options_and_provider(
                session_id,
                &message,
                provider.as_ref(),
                &options,
            ) {
                Ok(content) => {
                    last_summary = content;
                    usage = session_task_usage(&store, session_id);
                    spec.progress().publish_summary(last_summary.clone());
                    spec.progress().publish_usage(usage);
                    for artifact in &artifacts {
                        spec.progress().add_artifact(artifact.clone());
                    }
                    write_child_transcript(child, &store, session_id);
                }
                Err(error) => {
                    if cancel.is_cancelled() {
                        return Err(DelegateError::Cancelled("cancelled".into()));
                    }
                    if matches!(error, AppError::Deadline(_)) {
                        cancel.cancel();
                        return Err(DelegateError::Cancelled(
                            "child turn deadline expired".into(),
                        ));
                    }
                    return Err(DelegateError::Failed(format!("child turn failed: {error}")));
                }
            }
            if cancel.is_cancelled() {
                return Err(DelegateError::Cancelled("cancelled".into()));
            }
            let steers = spec.steer_inbox().drain();
            if !steers.is_empty() {
                pending_message = Some(steers.join("\n\n"));
            }
        }
        Ok(TaskOutcome {
            summary: last_summary,
            artifacts,
            usage,
        })
    }
}

fn session_task_usage(store: &SessionStore, session_id: &str) -> TaskUsage {
    let totals = store.usage(session_id).unwrap_or_default();
    TaskUsage {
        prompt_tokens: totals.prompt_tokens,
        completion_tokens: totals.output_tokens,
        cached_tokens: totals.cached_tokens,
        cache_creation_tokens: totals.cache_creation_tokens,
        reasoning_tokens: totals.reasoning_tokens,
        cost_usd: totals.cost_usd,
    }
}

fn collect_requested_artifacts(spec: &TaskSpec) -> Vec<String> {
    let cwd = std::env::current_dir().ok();
    spec.artifacts
        .iter()
        .filter(|artifact| {
            let path = Path::new(artifact);
            let resolved = if path.is_absolute() {
                path.to_path_buf()
            } else if let Some(cwd) = &cwd {
                cwd.join(path)
            } else {
                path.to_path_buf()
            };
            resolved.exists()
        })
        .cloned()
        .collect()
}

fn write_child_transcript(child: &ChildSession, store: &SessionStore, session_id: &str) {
    let Ok(resumed) = store.resume(session_id) else {
        return;
    };
    let mut lines = String::new();
    for message in &resumed.messages {
        if let Ok(line) = serde_json::to_string(&serde_json::json!({
            "role": message.role,
            "content": message.content,
        })) {
            lines.push_str(&line);
            lines.push('\n');
        }
    }
    let _ = std::fs::write(child.transcript_path(), lines);
}

/// Executor that always returns [`DelegateError::ExecutorUnavailable`].
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableExecutor;

impl SubagentExecutor for UnavailableExecutor {
    fn run(&self, _spec: &TaskSpec, _cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        Err(DelegateError::ExecutorUnavailable {
            integration: UNAVAILABLE_INTEGRATION,
        })
    }
}

/// Scheduler bounds. Defaults are 4 concurrent children, 64 tasks per batch,
/// a two-hour default deadline and a 24-hour maximum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegateLimits {
    pub max_concurrency: usize,
    pub max_tasks: usize,
    pub default_timeout: Duration,
    pub max_timeout: Duration,
}

impl Default for DelegateLimits {
    fn default() -> Self {
        Self {
            max_concurrency: DEFAULT_MAX_CONCURRENCY,
            max_tasks: DEFAULT_MAX_TASKS,
            default_timeout: DEFAULT_TASK_TIMEOUT,
            max_timeout: MAX_TASK_TIMEOUT,
        }
    }
}

impl DelegateLimits {
    /// Validate against the hard caps. Invalid configuration is refused, not
    /// silently clamped.
    pub fn validated(self) -> Result<Self, DelegateError> {
        if self.max_concurrency == 0 || self.max_concurrency > MAX_CONCURRENCY {
            return Err(DelegateError::InvalidLimits(format!(
                "max_concurrency must be 1..={MAX_CONCURRENCY}, got {}",
                self.max_concurrency
            )));
        }
        if self.max_tasks == 0 || self.max_tasks > MAX_TASKS {
            return Err(DelegateError::InvalidLimits(format!(
                "max_tasks must be 1..={MAX_TASKS}, got {}",
                self.max_tasks
            )));
        }
        if self.default_timeout.is_zero() {
            return Err(DelegateError::InvalidLimits(
                "default_timeout must be greater than zero".into(),
            ));
        }
        if self.max_timeout.is_zero() || self.max_timeout > MAX_TASK_TIMEOUT {
            return Err(DelegateError::InvalidLimits(format!(
                "max_timeout must be 1ms..={}ms, got {}ms",
                MAX_TASK_TIMEOUT.as_millis(),
                self.max_timeout.as_millis()
            )));
        }
        if self.default_timeout > self.max_timeout {
            return Err(DelegateError::InvalidLimits(format!(
                "default_timeout ({}ms) exceeds max_timeout ({}ms)",
                self.default_timeout.as_millis(),
                self.max_timeout.as_millis()
            )));
        }
        Ok(self)
    }
}

/// Cancellation control for one scheduler. Clone it into the parent loop;
/// [`CancelHandle::cancel`] stops one registered child and
/// [`CancelHandle::cancel_all`] stops every current and subsequent child.
#[derive(Debug, Clone, Default)]
pub struct CancelHandle {
    all: CancelToken,
    children: Arc<Mutex<BTreeMap<String, CancelToken>>>,
}

impl CancelHandle {
    /// Cancel one child. Returns false when no such task is registered.
    pub fn cancel(&self, task_id: &str) -> bool {
        let children = lock(&self.children);
        match children.get(task_id) {
            Some(token) => {
                token.cancel();
                true
            }
            None => false,
        }
    }

    /// Cancel every registered child and make cancellation sticky for tasks
    /// registered later by this scheduler.
    pub fn cancel_all(&self) {
        self.all.cancel();
        for token in lock(&self.children).values() {
            token.cancel();
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.all.is_cancelled()
    }

    fn register(&self, task_id: String, token: CancelToken) {
        if self.all.is_cancelled() {
            token.cancel();
        }
        lock(&self.children).insert(task_id, token);
    }

    fn unregister(&self, task_id: &str) {
        lock(&self.children).remove(task_id);
    }
}

/// Runs one validated batch of subagent tasks.
pub struct DelegateScheduler {
    parent: ParentScope,
    limits: DelegateLimits,
    executor: Arc<dyn SubagentExecutor>,
    cancellation: CancelHandle,
    run_lock: Mutex<()>,
    control_registry: bool,
    cost_cap: Option<f64>,
}

impl DelegateScheduler {
    pub fn new(parent: ParentScope, executor: Arc<dyn SubagentExecutor>) -> Self {
        Self::with_limits(parent, executor, DelegateLimits::default())
            .expect("default delegate limits are valid")
    }

    pub fn with_limits(
        parent: ParentScope,
        executor: Arc<dyn SubagentExecutor>,
        limits: DelegateLimits,
    ) -> Result<Self, DelegateError> {
        Ok(Self {
            parent,
            limits: limits.validated()?,
            executor,
            cancellation: CancelHandle::default(),
            run_lock: Mutex::new(()),
            control_registry: false,
            cost_cap: None,
        })
    }

    /// Publish live/finished records into the control registry so
    /// `delegate_task(action='list'|'steer'|'stop'|'continue')` can reach
    /// this scheduler's children.
    pub fn with_control_registry(mut self) -> Self {
        self.control_registry = true;
        self
    }

    /// Spend ceiling for queued starts (delegation.max_cost_usd_per_call).
    pub fn with_cost_cap(mut self, cost_cap: Option<f64>) -> Self {
        self.cost_cap = cost_cap.filter(|cap| cap.is_finite() && *cap > 0.0);
        self
    }

    pub fn limits(&self) -> &DelegateLimits {
        &self.limits
    }

    pub fn parent(&self) -> &ParentScope {
        &self.parent
    }

    pub fn cancellation(&self) -> CancelHandle {
        self.cancellation.clone()
    }

    /// Validate, isolate, schedule and join one batch. Validation failures
    /// return `Err` before any child starts; per-child failures are reported
    /// in the returned vector. Reports are ordered by task index.
    pub fn run(&self, tasks: Vec<TaskSpec>) -> Result<Vec<TaskReport>, DelegateError> {
        self.run_waved(tasks, false).map(|(reports, _)| reports)
    }

    /// Run a batch with v1.1.1 rolling-window controls (queued fan-out, spend ceiling, fail-fast groups).
    /// Returns the reports plus the fail-fast trigger JSON when a failure cancelled its group.
    pub fn run_waved(
        &self,
        tasks: Vec<TaskSpec>,
        fail_fast: bool,
    ) -> Result<(Vec<TaskReport>, Option<Value>), DelegateError> {
        let _run = lock(&self.run_lock);
        let prepared = self.validate_and_prepare(tasks)?;
        if self.control_registry {
            for item in &prepared {
                register_prepared_live(&self.parent, &self.executor, item);
            }
        }
        let task_count = prepared.len();
        let task_ids: Vec<String> = prepared
            .iter()
            .map(|prepared| prepared.spec.id.clone())
            .collect();
        let task_keys: Vec<Option<String>> = prepared
            .iter()
            .map(|prepared| prepared.spec.key.clone())
            .collect();
        let mut wave = WaveState {
            fail_fast,
            cost_cap: self.cost_cap,
            ..WaveState::default()
        };
        let mut queue: VecDeque<PreparedTask> = prepared.into();
        let mut active: BTreeMap<usize, ActiveTask> = BTreeMap::new();
        let mut handles: BTreeMap<usize, thread::JoinHandle<()>> = BTreeMap::new();
        let mut reports: Vec<Option<TaskReport>> = (0..task_count).map(|_| None).collect();
        let (sender, receiver) = mpsc::channel::<Completion>();

        while reports.iter().any(Option::is_none) {
            drain_completions(
                &receiver,
                &mut active,
                &mut handles,
                &mut reports,
                &self.cancellation,
                self.control_registry,
                &mut wave,
            );

            while active.len() < self.limits.max_concurrency {
                let Some(item) = queue.pop_front() else {
                    break;
                };
                if let Some(reason) = wave.skip_reason() {
                    reports[item.index] = Some(not_started_report(
                        &item.spec.id,
                        reason,
                        item.spec.key.clone(),
                    ));
                    if self.control_registry {
                        abandon_live_subagent(&item.spec.id);
                    }
                    self.cancellation.unregister(&item.spec.id);
                    continue;
                }
                if item.cancel.is_cancelled() {
                    let mut report = cancelled_before_start(&item.spec.id);
                    report.key = item.spec.key.clone();
                    reports[item.index] = Some(report);
                    if self.control_registry {
                        abandon_live_subagent(&item.spec.id);
                    }
                    self.cancellation.unregister(&item.spec.id);
                    continue;
                }

                let PreparedTask {
                    index,
                    spec,
                    timeout,
                    cancel,
                } = item;
                let id = spec.id.clone();
                let progress = spec.progress().clone();
                let key = spec.key.clone();
                let goal = spec.goal.clone();
                let executor = Arc::clone(&self.executor);
                let sender = sender.clone();
                let worker_cancel = cancel.clone();
                let worker = thread::Builder::new()
                    .name(format!("subagent-{index}"))
                    .spawn(move || {
                        let result = match catch_unwind(AssertUnwindSafe(|| {
                            executor.run(&spec, &worker_cancel)
                        })) {
                            Ok(result) => result,
                            Err(payload) => Err(DelegateError::Failed(format!(
                                "executor panicked: {}",
                                panic_text(payload)
                            ))),
                        };
                        let _ = sender.send(Completion { index, result });
                    });

                match worker {
                    Ok(handle) => {
                        handles.insert(index, handle);
                        active.insert(
                            index,
                            ActiveTask {
                                id,
                                progress,
                                cancel,
                                deadline: Instant::now() + timeout,
                                timeout,
                                stop: None,
                                stop_at: None,
                                key,
                                goal,
                            },
                        );
                    }
                    Err(error) => {
                        let mut report = worker_start_failure(&id, &error);
                        report.key = key;
                        wave.charge(index, &report);
                        reports[index] = Some(report);
                        if self.control_registry {
                            abandon_live_subagent(&id);
                        }
                        self.cancellation.unregister(&id);
                    }
                }
            }

            if active.is_empty() && queue.is_empty() {
                for (index, report) in reports
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, report)| report.is_none())
                {
                    *report = Some(TaskReport {
                        id: task_ids[index].clone(),
                        status: TaskStatus::Failed,
                        summary: String::new(),
                        artifacts: Vec::new(),
                        error: Some("scheduler produced no result for this task".into()),
                        usage: TaskUsage::default(),
                        key: task_keys[index].clone(),
                        not_started: false,
                        cancel_requested_by: None,
                    });
                }
                break;
            }

            match receiver.recv_timeout(next_wait(&active)) {
                Ok(completion) => finish_completion(
                    completion,
                    &mut active,
                    &mut handles,
                    &mut reports,
                    &self.cancellation,
                    self.control_registry,
                    &mut wave,
                ),
                Err(_) => {}
            }
            drain_completions(
                &receiver,
                &mut active,
                &mut handles,
                &mut reports,
                &self.cancellation,
                self.control_registry,
                &mut wave,
            );
            sweep_stops(
                &mut active,
                &mut reports,
                &self.cancellation,
                self.control_registry,
                &mut wave,
            );
        }

        let reports = reports
            .into_iter()
            .map(|report| report.expect("every report slot is filled before returning"))
            .collect();
        Ok((reports, wave.trigger.as_ref().map(WaveTrigger::to_json)))
    }

    fn resume_child_session(&self, spec: &TaskSpec) -> Option<ChildSession> {
        let session_id = spec.resumed_session_id.clone()?;
        let profile_home = spec.resumed_profile_home.clone()?;
        Some(ChildSession::resumed(session_id, profile_home))
    }

    fn validate_and_prepare(
        &self,
        tasks: Vec<TaskSpec>,
    ) -> Result<Vec<PreparedTask>, DelegateError> {
        if tasks.is_empty() {
            return Err(DelegateError::EmptyBatch);
        }
        if tasks.len() > self.limits.max_tasks {
            return Err(DelegateError::TooManyTasks {
                provided: tasks.len(),
                max: self.limits.max_tasks,
            });
        }

        let mut seen_ids = BTreeSet::new();
        let mut checked: Vec<(TaskSpec, Duration)> = Vec::with_capacity(tasks.len());
        for mut spec in tasks {
            if spec.id.trim().is_empty() {
                return Err(DelegateError::InvalidTask {
                    task_id: "<empty>".into(),
                    message: "id must not be empty".into(),
                });
            }
            let id = spec.id.trim().to_owned();
            if id.chars().count() > MAX_TASK_ID_CHARS {
                return Err(DelegateError::InvalidTask {
                    task_id: id,
                    message: format!("id exceeds {MAX_TASK_ID_CHARS} characters"),
                });
            }
            if !seen_ids.insert(id.clone()) {
                return Err(DelegateError::DuplicateTaskId(id));
            }
            spec.id = id.clone();

            if spec.goal.trim().is_empty() {
                return Err(DelegateError::InvalidTask {
                    task_id: id,
                    message: "goal must not be empty".into(),
                });
            }

            if let Some(model) = spec.model.as_ref() {
                let model = model.trim();
                if model.is_empty() {
                    return Err(DelegateError::InvalidTask {
                        task_id: id,
                        message: "model override must not be empty".into(),
                    });
                }
                spec.model = Some(model.to_owned());
            }

            if let Some(provider) = spec.provider.as_ref() {
                let provider = provider.trim();
                if provider.is_empty() {
                    return Err(DelegateError::InvalidTask {
                        task_id: id,
                        message: "provider override must not be empty".into(),
                    });
                }
                let entry = catalog::find(provider)
                    .ok_or_else(|| DelegateError::UnknownProvider(provider.to_owned()))?;
                spec.provider = Some(entry.slug.clone());
            }

            spec.artifacts = normalize_artifacts(spec.artifacts).map_err(|message| {
                DelegateError::InvalidTask {
                    task_id: id.clone(),
                    message,
                }
            })?;
            spec.toolsets = normalize_toolsets(spec.toolsets).map_err(|message| {
                DelegateError::InvalidTask {
                    task_id: id.clone(),
                    message,
                }
            })?;

            let timeout = match spec.timeout {
                Some(requested) if requested.is_zero() => self.limits.default_timeout,
                Some(requested) if requested > self.limits.max_timeout => {
                    return Err(DelegateError::TaskTimeout {
                        task_id: id,
                        requested_ms: requested.as_millis(),
                        max_ms: self.limits.max_timeout.as_millis(),
                    });
                }
                Some(requested) => requested,
                None => self.limits.default_timeout,
            };
            checked.push((spec, timeout));
        }

        let mut prepared = Vec::with_capacity(checked.len());
        for (index, (mut spec, timeout)) in checked.into_iter().enumerate() {
            spec.isolation = Some(match self.resume_child_session(&spec) {
                Some(child) => child,
                None => ChildSession::derive(&self.parent, index, &spec.id),
            });
            spec.progress = ProgressSink::new();
            spec.steer_inbox = SteerInbox::new();
            let cancel = CancelToken::new();
            self.cancellation.register(spec.id.clone(), cancel.clone());
            prepared.push(PreparedTask {
                index,
                spec,
                timeout,
                cancel,
            });
        }
        Ok(prepared)
    }
}

fn register_prepared_live(
    parent: &ParentScope,
    executor: &Arc<dyn SubagentExecutor>,
    item: &PreparedTask,
) {
    let spec = &item.spec;
    let mut live = LiveSubagent::new(
        spec.id.clone(),
        parent.session_id.clone(),
        spec.goal.clone(),
    );
    live.model = spec.model.clone();
    live.cancel = item.cancel.clone();
    live.inbox = spec.steer_inbox.clone();
    live.live_transcript = spec
        .child_session()
        .map(|child| child.transcript_path().display().to_string());
    live.executor = Some(Arc::clone(executor));
    live.resume = spec.child_session().map(|child| ResumeSpec {
        goal: spec.goal.clone(),
        context: spec.context.clone(),
        model: spec.model.clone(),
        provider: spec.provider.clone(),
        toolsets: spec.toolsets.clone(),
        timeout: spec.timeout,
        artifacts: spec.artifacts.clone(),
        images: spec.images.clone(),
        profile_home: child.profile_home().to_path_buf(),
        session_id: child.session_id().to_owned(),
        transcript: if spec.history.is_empty() {
            vec![ResumeSpec::initial_user_turn(&spec.context, &spec.goal)]
        } else {
            spec.history.clone()
        },
    });
    register_live_subagent(live);
}

struct PreparedTask {
    index: usize,
    spec: TaskSpec,
    timeout: Duration,
    cancel: CancelToken,
}

struct ActiveTask {
    id: String,
    progress: ProgressSink,
    cancel: CancelToken,
    deadline: Instant,
    timeout: Duration,
    stop: Option<StopReason>,
    stop_at: Option<Instant>,
    key: Option<String>,
    goal: String,
}

#[derive(Debug, Clone)]
struct WaveTrigger {
    task_index: usize,
    status: String,
    key: Option<String>,
    goal: String,
}

impl WaveTrigger {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert(
            "trigger_task_index".into(),
            serde_json::json!(self.task_index),
        );
        map.insert("trigger_status".into(), serde_json::json!(self.status));
        if let Some(key) = &self.key {
            map.insert("trigger_key".into(), serde_json::json!(key));
        }
        map.insert(
            "trigger_goal".into(),
            serde_json::json!(self.goal.chars().take(120).collect::<String>()),
        );
        Value::Object(map)
    }
}

#[derive(Debug, Default)]
struct WaveState {
    fail_fast: bool,
    cost_cap: Option<f64>,
    spent_micros: i64,
    charged: BTreeMap<usize, i64>,
    trigger: Option<WaveTrigger>,
    stop_requested_by: BTreeMap<usize, usize>,
}

impl WaveState {
    fn charge(&mut self, index: usize, report: &TaskReport) {
        let micros = report
            .usage
            .cost_usd
            .map(|cost| (cost * 1_000_000.0).round() as i64)
            .unwrap_or(0)
            .max(0);
        let paid = self.charged.get(&index).copied().unwrap_or(0);
        if micros > paid {
            self.spent_micros += micros - paid;
            self.charged.insert(index, micros);
        }
    }

    fn skip_reason(&self) -> Option<String> {
        if let Some(trigger) = &self.trigger {
            if self.fail_fast {
                return Some(format!(
                    "Not started: task {} in this group failed and the call set fail_fast, so the rest of the group was cancelled.",
                    trigger.task_index + 1
                ));
            }
        }
        if let Some(cap) = self.cost_cap {
            if (self.spent_micros as f64) >= (cap * 1_000_000.0).round() {
                return Some(format!(
                    "Not started: this call's finished subagents spent ${:.2}, which reached delegation.max_cost_usd_per_call (${cap:.2}).",
                    self.spent_micros as f64 / 1_000_000.0
                ));
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopReason {
    Cancelled,
    TimedOut,
}

struct Completion {
    index: usize,
    result: Result<TaskOutcome, DelegateError>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn next_wait(active: &BTreeMap<usize, ActiveTask>) -> Duration {
    let now = Instant::now();
    let mut wait = SCHEDULER_TICK;
    for task in active.values() {
        if let Some(stop_at) = task.stop_at {
            wait = wait.min((stop_at + CANCEL_GRACE).saturating_duration_since(now));
        } else if task.stop.is_none() {
            wait = wait.min(task.deadline.saturating_duration_since(now));
        }
    }
    if wait.is_zero() {
        Duration::from_millis(1)
    } else {
        wait
    }
}

fn drain_completions(
    receiver: &mpsc::Receiver<Completion>,
    active: &mut BTreeMap<usize, ActiveTask>,
    handles: &mut BTreeMap<usize, thread::JoinHandle<()>>,
    reports: &mut [Option<TaskReport>],
    cancellation: &CancelHandle,
    track_live: bool,
    wave: &mut WaveState,
) {
    while let Ok(completion) = receiver.try_recv() {
        finish_completion(
            completion,
            active,
            handles,
            reports,
            cancellation,
            track_live,
            wave,
        );
    }
}

fn finish_completion(
    completion: Completion,
    active: &mut BTreeMap<usize, ActiveTask>,
    handles: &mut BTreeMap<usize, thread::JoinHandle<()>>,
    reports: &mut [Option<TaskReport>],
    cancellation: &CancelHandle,
    track_live: bool,
    wave: &mut WaveState,
) {
    let index = completion.index;
    let Some(task) = active.remove(&index) else {
        return;
    };

    // A completion that races the sweep still carries the stop reason: a
    // cancelled token means the child was stopped even if its last publish
    // arrived before the scheduler observed the flag.
    let stop = task.stop.or_else(|| {
        if task.cancel.is_cancelled() {
            Some(if Instant::now() >= task.deadline {
                StopReason::TimedOut
            } else {
                StopReason::Cancelled
            })
        } else {
            None
        }
    });

    let mut report = match stop {
        Some(stop) => stopped_report(&task, stop, completion.result),
        None => match completion.result {
            Ok(outcome) => completed_report(&task.id, outcome),
            Err(error) => errored_report(&task.id, error, &task.progress),
        },
    };
    apply_wave_finish(index, &task, &mut report, active, wave);

    cancellation.unregister(&task.id);
    if track_live {
        finish_live_subagent(&task.id, Some(&report.summary));
    }
    reports[index] = Some(report);
    if let Some(handle) = handles.remove(&index) {
        let _ = handle.join();
    }
}

fn apply_wave_finish(
    index: usize,
    task: &ActiveTask,
    report: &mut TaskReport,
    active: &mut BTreeMap<usize, ActiveTask>,
    wave: &mut WaveState,
) {
    report.key = task.key.clone();
    wave.charge(index, report);
    if let Some(by) = wave.stop_requested_by.get(&index).copied() {
        report.cancel_requested_by = Some(by);
        return;
    }
    let failure = matches!(report.status, TaskStatus::Failed | TaskStatus::TimedOut);
    if wave.fail_fast && wave.trigger.is_none() && failure {
        wave.trigger = Some(WaveTrigger {
            task_index: index,
            status: report.status.as_str().to_owned(),
            key: task.key.clone(),
            goal: task.goal.clone(),
        });
        for (sibling_index, sibling) in active.iter_mut() {
            if *sibling_index == index || sibling.stop.is_some() {
                continue;
            }
            sibling.cancel.cancel();
            sibling.stop = Some(StopReason::Cancelled);
            sibling.stop_at = Some(Instant::now());
            wave.stop_requested_by.insert(*sibling_index, index);
        }
    }
}

fn sweep_stops(
    active: &mut BTreeMap<usize, ActiveTask>,
    reports: &mut [Option<TaskReport>],
    cancellation: &CancelHandle,
    track_live: bool,
    wave: &mut WaveState,
) {
    let now = Instant::now();
    let mut expired: Vec<(usize, StopReason)> = Vec::new();
    for (index, task) in active.iter_mut() {
        if task.stop.is_none() {
            if task.cancel.is_cancelled() {
                task.stop = Some(StopReason::Cancelled);
                task.stop_at = Some(now);
            } else if now >= task.deadline {
                task.cancel.cancel();
                task.stop = Some(StopReason::TimedOut);
                task.stop_at = Some(now);
            }
        }
        if let (Some(stop), Some(stop_at)) = (task.stop, task.stop_at) {
            if now >= stop_at + CANCEL_GRACE {
                expired.push((*index, stop));
            }
        }
    }

    for (index, stop) in expired {
        let Some(task) = active.remove(&index) else {
            continue;
        };
        let mut report = stopped_report(&task, stop, Err(DelegateError::Cancelled(String::new())));
        report.key = task.key.clone();
        wave.charge(index, &report);
        if let Some(by) = wave.stop_requested_by.get(&index).copied() {
            report.cancel_requested_by = Some(by);
        }
        reports[index] = Some(report);
        cancellation.unregister(&task.id);
        if track_live {
            let summary = reports[index]
                .as_ref()
                .map(|report| report.summary.clone())
                .unwrap_or_default();
            finish_live_subagent(&task.id, Some(&summary));
        }
        // A cooperative worker has already returned (its completion was
        // drained above) or is unwinding. Do not block the parent on it.
    }
}

fn completed_report(id: &str, outcome: TaskOutcome) -> TaskReport {
    let TaskOutcome {
        summary,
        artifacts,
        usage,
    } = outcome;
    if summary.trim().is_empty() {
        return TaskReport {
            id: id.to_owned(),
            status: TaskStatus::Failed,
            summary: String::new(),
            artifacts: lenient_artifacts(artifacts),
            error: Some("subagent returned no summary".into()),
            usage,
            key: None,
            not_started: false,
            cancel_requested_by: None,
        };
    }
    match normalize_artifacts(artifacts) {
        Ok(artifacts) => TaskReport {
            id: id.to_owned(),
            status: TaskStatus::Completed,
            summary: bound_summary(summary),
            artifacts,
            error: None,
            usage,
            key: None,
            not_started: false,
            cancel_requested_by: None,
        },
        Err(message) => TaskReport {
            id: id.to_owned(),
            status: TaskStatus::Failed,
            summary: bound_summary(summary),
            artifacts: Vec::new(),
            error: Some(message),
            usage,
            key: None,
            not_started: false,
            cancel_requested_by: None,
        },
    }
}

fn errored_report(id: &str, error: DelegateError, progress: &ProgressSink) -> TaskReport {
    let partial = progress.snapshot();
    let (status, message) = match error {
        DelegateError::Cancelled(message) => (TaskStatus::Cancelled, message),
        other => (TaskStatus::Failed, other.to_string()),
    };
    TaskReport {
        id: id.to_owned(),
        status,
        summary: bound_summary(partial.summary),
        artifacts: lenient_artifacts(partial.artifacts),
        error: Some(message),
        usage: partial.usage,
        key: None,
        not_started: false,
        cancel_requested_by: None,
    }
}

fn stopped_report(
    task: &ActiveTask,
    stop: StopReason,
    result: Result<TaskOutcome, DelegateError>,
) -> TaskReport {
    let partial = task.progress.snapshot();
    let (summary, artifacts, usage) = match result {
        Ok(outcome) => {
            let summary = if outcome.summary.trim().is_empty() {
                partial.summary
            } else {
                outcome.summary
            };
            let artifacts = if outcome.artifacts.is_empty() {
                lenient_artifacts(partial.artifacts)
            } else {
                lenient_artifacts(outcome.artifacts)
            };
            let usage = if outcome.usage == TaskUsage::default() {
                partial.usage
            } else {
                outcome.usage
            };
            (summary, artifacts, usage)
        }
        Err(_) => (
            partial.summary,
            lenient_artifacts(partial.artifacts),
            partial.usage,
        ),
    };

    let (status, error) = match stop {
        StopReason::Cancelled => (TaskStatus::Cancelled, "subagent cancelled".to_owned()),
        StopReason::TimedOut => (
            TaskStatus::TimedOut,
            format!("subagent timed out after {}", format_duration(task.timeout)),
        ),
    };
    TaskReport {
        id: task.id.clone(),
        status,
        summary: bound_summary(summary),
        artifacts,
        error: Some(error),
        usage,
        key: None,
        not_started: false,
        cancel_requested_by: None,
    }
}

fn cancelled_before_start(id: &str) -> TaskReport {
    TaskReport {
        id: id.to_owned(),
        status: TaskStatus::Cancelled,
        summary: String::new(),
        artifacts: Vec::new(),
        error: Some("subagent cancelled before it started".into()),
        usage: TaskUsage::default(),
        key: None,
        not_started: false,
        cancel_requested_by: None,
    }
}

fn not_started_report(id: &str, reason: String, key: Option<String>) -> TaskReport {
    TaskReport {
        id: id.to_owned(),
        status: TaskStatus::Cancelled,
        summary: String::new(),
        artifacts: Vec::new(),
        error: Some(reason),
        usage: TaskUsage::default(),
        key,
        not_started: true,
        cancel_requested_by: None,
    }
}

fn worker_start_failure(id: &str, error: &std::io::Error) -> TaskReport {
    TaskReport {
        id: id.to_owned(),
        status: TaskStatus::Failed,
        summary: String::new(),
        artifacts: Vec::new(),
        error: Some(format!("failed to start subagent worker: {error}")),
        usage: TaskUsage::default(),
        key: None,
        not_started: false,
        cancel_requested_by: None,
    }
}

fn normalize_artifacts(artifacts: Vec<String>) -> Result<Vec<String>, String> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for artifact in artifacts {
        let artifact = artifact.trim().to_owned();
        if artifact.is_empty() {
            return Err("artifact names must not be empty".into());
        }
        if artifact.chars().count() > MAX_ARTIFACT_CHARS {
            return Err(format!(
                "artifact name exceeds {MAX_ARTIFACT_CHARS} characters"
            ));
        }
        if seen.insert(artifact.clone()) {
            normalized.push(artifact);
            if normalized.len() > MAX_ARTIFACTS {
                return Err(format!("artifact list exceeds {MAX_ARTIFACTS} entries"));
            }
        }
    }
    Ok(normalized)
}

fn lenient_artifacts(artifacts: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::new();
    for artifact in artifacts {
        let artifact = artifact.trim();
        if artifact.is_empty() {
            continue;
        }
        let artifact: String = artifact.chars().take(MAX_ARTIFACT_CHARS).collect();
        if seen.insert(artifact.clone()) {
            normalized.push(artifact);
            if normalized.len() == MAX_ARTIFACTS {
                break;
            }
        }
    }
    normalized
}

fn normalize_toolsets(scope: ToolsetScope) -> Result<ToolsetScope, String> {
    match scope {
        ToolsetScope::InheritParent => Ok(ToolsetScope::InheritParent),
        ToolsetScope::Only(names) => {
            let mut seen = BTreeSet::new();
            let mut normalized = Vec::new();
            for name in names {
                let name = name.trim();
                if name.is_empty() {
                    return Err("toolset names must not be empty".into());
                }
                if name.chars().count() > 64 {
                    return Err(format!("toolset name {name:?} exceeds 64 characters"));
                }
                if BLOCKED_TOOLSETS.contains(&name) {
                    return Err(format!("toolset {name:?} is not available to subagents"));
                }
                if seen.insert(name.to_owned()) {
                    normalized.push(name.to_owned());
                    if normalized.len() > MAX_TOOLSETS {
                        return Err(format!("toolset scope exceeds {MAX_TOOLSETS} names"));
                    }
                }
            }
            Ok(ToolsetScope::Only(normalized))
        }
    }
}

fn bound_summary(summary: String) -> String {
    if summary.chars().count() <= MAX_SUMMARY_CHARS {
        return summary;
    }
    let mut bounded: String = summary.chars().take(MAX_SUMMARY_CHARS).collect();
    bounded.push_str("\n... [truncated subagent summary]");
    bounded
}

fn format_duration(duration: Duration) -> String {
    if duration.as_millis() < 1_000 {
        format!("{}ms", duration.as_millis())
    } else {
        format!("{}s", duration.as_secs())
    }
}

fn panic_text(payload: Box<dyn Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}
