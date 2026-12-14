//! Subagent scheduler for the `delegate_task` tool (PORT-CHECKLIST L5-10).
//!
//! The oracle's `agent.subagents` package builds one isolated child per task,
//! runs a batch under a bounded worker pool, and hands the parent a compact
//! result entry per task. This module ports that shape as a self-contained
//! scheduler: it validates a batch up front, isolates every child behind its
//! own session id and profile-home view, runs children through an executor
//! seam, and returns one [`TaskReport`] per input task in input order.
//!
//! Deliberate boundary: there is no provider/agent integration here. The
//! scheduler runs [`SubagentExecutor`] implementations; [`Executors::unavailable`]
//! is the fail-closed default that names the missing integration. This keeps
//! the fan-out, timeout, cancellation and return-contract behaviour testable
//! with deterministic executors and no network or subprocess.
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

use crate::provider::catalog;
use crate::provider::Usage;
use crate::tools::CancelToken;
use serde::Serialize;
use std::any::Any;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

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
    isolation: Option<ChildSession>,
    progress: ProgressSink,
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
            isolation: None,
            progress: ProgressSink::new(),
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
        })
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
        let _run = lock(&self.run_lock);
        let prepared = self.validate_and_prepare(tasks)?;
        let task_count = prepared.len();
        let task_ids: Vec<String> = prepared
            .iter()
            .map(|prepared| prepared.spec.id.clone())
            .collect();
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
            );

            while active.len() < self.limits.max_concurrency {
                let Some(item) = queue.pop_front() else {
                    break;
                };
                if item.cancel.is_cancelled() {
                    reports[item.index] = Some(cancelled_before_start(&item.spec.id));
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
                            },
                        );
                    }
                    Err(error) => {
                        reports[index] = Some(worker_start_failure(&id, &error));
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
                ),
                Err(_) => {}
            }
            drain_completions(
                &receiver,
                &mut active,
                &mut handles,
                &mut reports,
                &self.cancellation,
            );
            sweep_stops(&mut active, &mut reports, &self.cancellation);
        }

        Ok(reports
            .into_iter()
            .map(|report| report.expect("every report slot is filled before returning"))
            .collect())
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
            spec.isolation = Some(ChildSession::derive(&self.parent, index, &spec.id));
            spec.progress = ProgressSink::new();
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
) {
    while let Ok(completion) = receiver.try_recv() {
        finish_completion(completion, active, handles, reports, cancellation);
    }
}

fn finish_completion(
    completion: Completion,
    active: &mut BTreeMap<usize, ActiveTask>,
    handles: &mut BTreeMap<usize, thread::JoinHandle<()>>,
    reports: &mut [Option<TaskReport>],
    cancellation: &CancelHandle,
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

    let report = match stop {
        Some(stop) => stopped_report(&task, stop, completion.result),
        None => match completion.result {
            Ok(outcome) => completed_report(&task.id, outcome),
            Err(error) => errored_report(&task.id, error, &task.progress),
        },
    };

    cancellation.unregister(&task.id);
    reports[index] = Some(report);
    if let Some(handle) = handles.remove(&index) {
        let _ = handle.join();
    }
}

fn sweep_stops(
    active: &mut BTreeMap<usize, ActiveTask>,
    reports: &mut [Option<TaskReport>],
    cancellation: &CancelHandle,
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
        reports[index] = Some(stopped_report(
            &task,
            stop,
            Err(DelegateError::Cancelled(String::new())),
        ));
        cancellation.unregister(&task.id);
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
        },
        Err(message) => TaskReport {
            id: id.to_owned(),
            status: TaskStatus::Failed,
            summary: bound_summary(summary),
            artifacts: Vec::new(),
            error: Some(message),
            usage,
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
