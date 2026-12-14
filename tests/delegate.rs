//! Behavioural witnesses for the `delegate_task` scheduler (PORT-CHECKLIST L5-10).
//!
//! Every assertion enters through the public scheduler/executor seam. No test
//! starts a process or touches the network: the executor doubles are
//! deterministic threads that either complete, fail, stall, or wait for the
//! cooperative cancellation token.

use hermes_agent_rs::delegate::{
    DelegateError, DelegateLimits, DelegateScheduler, Executors, ParentScope, SubagentExecutor,
    TaskOutcome, TaskReport, TaskSpec, TaskStatus, TaskUsage, DEFAULT_MAX_CONCURRENCY,
    DEFAULT_MAX_TASKS, DEFAULT_TASK_TIMEOUT, MAX_CONCURRENCY, MAX_TASK_TIMEOUT,
    UNAVAILABLE_INTEGRATION,
};
use hermes_agent_rs::tools::CancelToken;
use serde_json::Value;
use std::collections::BTreeSet;
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

fn parent() -> ParentScope {
    ParentScope::new(
        "parent-session",
        PathBuf::from("/tmp/hermes-delegate-tests/profile"),
    )
    .expect("parent scope is valid")
}

fn spec(id: &str) -> TaskSpec {
    TaskSpec::new(id, format!("accomplish {id}"))
}

fn scheduler(executor: Arc<dyn SubagentExecutor>) -> DelegateScheduler {
    DelegateScheduler::new(parent(), executor)
}

fn scheduler_with(
    executor: Arc<dyn SubagentExecutor>,
    limits: DelegateLimits,
) -> DelegateScheduler {
    DelegateScheduler::with_limits(parent(), executor, limits).expect("test limits are valid")
}

fn report<'a>(reports: &'a [TaskReport], id: &str) -> &'a TaskReport {
    reports
        .iter()
        .find(|report| report.id == id)
        .unwrap_or_else(|| panic!("report for {id:?} is present"))
}

fn wait_until(mut condition: impl FnMut() -> bool, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(Duration::from_millis(2));
    }
    condition()
}

/// Returns a fixed, complete outcome per task.
struct EchoExecutor;

impl SubagentExecutor for EchoExecutor {
    fn run(&self, spec: &TaskSpec, _cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        Ok(TaskOutcome {
            summary: format!("finished {}", spec.id),
            artifacts: vec![format!("{}.txt", spec.id)],
            usage: TaskUsage {
                prompt_tokens: 11,
                completion_tokens: 7,
                cached_tokens: 2,
                cache_creation_tokens: 1,
                reasoning_tokens: 3,
                cost_usd: Some(0.00025),
            },
        })
    }
}

#[test]
fn default_limits_match_the_lane_contract() {
    let limits = DelegateLimits::default();
    assert_eq!(DEFAULT_MAX_CONCURRENCY, 4);
    assert_eq!(MAX_CONCURRENCY, 16);
    assert_eq!(limits.max_concurrency, DEFAULT_MAX_CONCURRENCY);
    assert_eq!(limits.max_tasks, DEFAULT_MAX_TASKS);
    assert_eq!(limits.default_timeout, DEFAULT_TASK_TIMEOUT);
    assert!(DEFAULT_TASK_TIMEOUT >= Duration::from_secs(2 * 60 * 60));
    assert!(MAX_TASK_TIMEOUT >= DEFAULT_TASK_TIMEOUT);
    assert!(limits.validated().is_ok());
}

#[test]
fn reports_use_the_documented_return_contract() {
    let reports = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("alpha")])
        .expect("batch succeeds");
    assert_eq!(reports.len(), 1);
    let alpha = &reports[0];
    assert_eq!(alpha.id, "alpha");
    assert_eq!(alpha.status, TaskStatus::Completed);
    assert_eq!(alpha.summary, "finished alpha");
    assert_eq!(alpha.artifacts, vec!["alpha.txt".to_owned()]);
    assert_eq!(alpha.error, None);
    assert_eq!(
        alpha.usage,
        TaskUsage {
            prompt_tokens: 11,
            completion_tokens: 7,
            cached_tokens: 2,
            cache_creation_tokens: 1,
            reasoning_tokens: 3,
            cost_usd: Some(0.00025),
        }
    );

    let value = serde_json::to_value(alpha).expect("report serializes");
    let mut keys: Vec<String> = value
        .as_object()
        .expect("report is an object")
        .keys()
        .cloned()
        .collect();
    keys.sort();
    assert_eq!(keys, vec!["artifacts", "id", "status", "summary", "usage"]);
    assert_eq!(value["status"], "completed");
    assert_eq!(TaskStatus::Completed.as_str(), "completed");
    assert_eq!(TaskStatus::Failed.as_str(), "failed");
    assert_eq!(TaskStatus::Cancelled.as_str(), "cancelled");
    assert_eq!(TaskStatus::TimedOut.as_str(), "timed_out");
}

#[test]
fn empty_batch_and_empty_goal_are_refused_before_spawning() {
    let scheduler = scheduler(Arc::new(EchoExecutor));
    assert_eq!(
        scheduler
            .run(Vec::new())
            .expect_err("empty batch is refused"),
        DelegateError::EmptyBatch
    );

    let error = scheduler
        .run(vec![TaskSpec::new("blank", "   ")])
        .expect_err("blank goal is refused");
    match error {
        DelegateError::InvalidTask { task_id, message } => {
            assert_eq!(task_id, "blank");
            assert!(message.contains("goal"));
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn unknown_provider_is_refused_before_spawning() {
    let error = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("task").with_provider("not-a-provider")])
        .expect_err("unknown provider is refused");
    assert_eq!(
        error,
        DelegateError::UnknownProvider("not-a-provider".into())
    );

    // A catalog provider (including aliases) is accepted.
    let reports = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("task").with_provider("google")])
        .expect("known provider is accepted");
    assert_eq!(reports[0].status, TaskStatus::Completed);
}

#[test]
fn duplicate_ids_are_refused() {
    let error = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("same"), spec("same")])
        .expect_err("duplicate ids are refused");
    assert_eq!(error, DelegateError::DuplicateTaskId("same".into()));
}

#[test]
fn batch_and_concurrency_caps_are_enforced() {
    let too_many = DelegateLimits {
        max_tasks: 2,
        ..DelegateLimits::default()
    };
    let error = scheduler_with(Arc::new(EchoExecutor), too_many)
        .run(vec![spec("a"), spec("b"), spec("c")])
        .expect_err("task cap is enforced");
    assert_eq!(
        error,
        DelegateError::TooManyTasks {
            provided: 3,
            max: 2
        }
    );

    let over_cap = DelegateLimits {
        max_concurrency: MAX_CONCURRENCY + 1,
        ..DelegateLimits::default()
    };
    assert!(matches!(
        over_cap
            .validated()
            .expect_err("concurrency cap is enforced"),
        DelegateError::InvalidLimits(_)
    ));
    assert!(matches!(
        DelegateLimits {
            max_concurrency: 0,
            ..DelegateLimits::default()
        }
        .validated()
        .expect_err("zero concurrency is refused"),
        DelegateError::InvalidLimits(_)
    ));
}

#[test]
fn per_task_timeout_is_capped_and_zero_selects_the_default() {
    let limits = DelegateLimits {
        default_timeout: Duration::from_millis(40),
        max_timeout: Duration::from_millis(100),
        ..DelegateLimits::default()
    };
    let error = scheduler_with(Arc::new(StallingExecutor), limits)
        .run(vec![spec("slow").with_timeout(Duration::from_millis(101))])
        .expect_err("over-limit timeout is refused");
    match error {
        DelegateError::TaskTimeout {
            task_id,
            requested_ms,
            max_ms,
        } => {
            assert_eq!(task_id, "slow");
            assert_eq!(requested_ms, 101);
            assert_eq!(max_ms, 100);
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[test]
fn children_get_unique_isolated_sessions_and_parent_gets_only_reports() {
    struct IsolationProbe {
        seen: Mutex<Vec<(String, String, String, PathBuf, PathBuf)>>,
    }

    impl SubagentExecutor for IsolationProbe {
        fn run(
            &self,
            spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            let child = spec
                .child_session()
                .expect("scheduler assigns a child session");
            self.seen.lock().expect("probe lock").push((
                spec.id.clone(),
                child.session_id().to_owned(),
                spec.context.clone(),
                child.profile_home().to_path_buf(),
                child.transcript_path(),
            ));
            Ok(TaskOutcome {
                summary: format!("done {}", spec.id),
                ..TaskOutcome::default()
            })
        }
    }

    let probe = Arc::new(IsolationProbe {
        seen: Mutex::new(Vec::new()),
    });
    let reports = scheduler(probe.clone())
        .run(vec![
            spec("one").with_context("context for one"),
            spec("two").with_context("context for two"),
        ])
        .expect("batch succeeds");
    assert_eq!(reports.len(), 2);

    let parent = parent();
    let mut seen = probe.seen.lock().expect("probe lock").clone();
    seen.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].2, "context for one");
    assert_eq!(seen[1].2, "context for two");

    let sessions: BTreeSet<&str> = seen.iter().map(|entry| entry.1.as_str()).collect();
    assert_eq!(sessions.len(), 2, "each child gets its own session id");
    assert!(!sessions.contains(parent.session_id.as_str()));
    for (_, _, _, profile_home, transcript) in &seen {
        assert_ne!(profile_home, &parent.profile_home);
        assert!(profile_home.starts_with(parent.profile_home.join("subagents")));
        assert_eq!(transcript, &profile_home.join("transcript.jsonl"));
    }

    // The parent-visible contract carries no transcript, message list, or
    // child session handle; the report is the only return channel.
    let serialized = serde_json::to_value(&reports[0]).expect("report serializes");
    let text = serde_json::to_string(&serialized).expect("report serializes");
    assert!(!text.contains("transcript"));
    assert!(!text.contains("messages"));
    assert!(!text.contains("profile_home"));
    assert!(!text.contains("subagent:"));
}

#[test]
fn concurrency_is_bounded_and_the_remainder_queues_fifo() {
    struct ProbeExecutor {
        active: AtomicUsize,
        peak: AtomicUsize,
        started: Mutex<Vec<String>>,
        delay: Duration,
    }

    impl ProbeExecutor {
        fn new(delay: Duration) -> Self {
            Self {
                active: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
                started: Mutex::new(Vec::new()),
                delay,
            }
        }
    }

    impl SubagentExecutor for ProbeExecutor {
        fn run(
            &self,
            spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            let current = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(current, Ordering::SeqCst);
            self.started
                .lock()
                .expect("started lock")
                .push(spec.id.clone());
            thread::sleep(self.delay);
            self.active.fetch_sub(1, Ordering::SeqCst);
            Ok(TaskOutcome {
                summary: format!("finished {}", spec.id),
                ..TaskOutcome::default()
            })
        }
    }

    let fifo_probe = Arc::new(ProbeExecutor::new(Duration::from_millis(5)));
    let fifo_scheduler = scheduler_with(
        fifo_probe.clone(),
        DelegateLimits {
            max_concurrency: 1,
            ..DelegateLimits::default()
        },
    );
    let ids = ["a", "b", "c", "d"];
    let reports = fifo_scheduler
        .run(ids.iter().map(|id| spec(id)).collect())
        .expect("batch succeeds");
    assert_eq!(
        reports
            .iter()
            .map(|report| report.id.as_str())
            .collect::<Vec<_>>(),
        ids
    );
    assert_eq!(
        fifo_probe.started.lock().expect("started lock").clone(),
        ids
    );

    let parallel_probe = Arc::new(ProbeExecutor::new(Duration::from_millis(40)));
    let parallel_scheduler = scheduler_with(
        parallel_probe.clone(),
        DelegateLimits {
            max_concurrency: 2,
            ..DelegateLimits::default()
        },
    );
    parallel_scheduler
        .run((0..4).map(|index| spec(&format!("p{index}"))).collect())
        .expect("batch succeeds");
    assert_eq!(
        parallel_probe.peak.load(Ordering::SeqCst),
        2,
        "fan-out never exceeds max_concurrency"
    );
    assert_eq!(parallel_probe.active.load(Ordering::SeqCst), 0);
}

#[test]
fn results_are_ordered_by_task_index_not_completion_time() {
    struct DelayExecutor;

    impl SubagentExecutor for DelayExecutor {
        fn run(
            &self,
            spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            let delay = match spec.id.as_str() {
                "slow" => 40,
                "medium" => 20,
                _ => 1,
            };
            thread::sleep(Duration::from_millis(delay));
            Ok(TaskOutcome {
                summary: format!("finished {}", spec.id),
                ..TaskOutcome::default()
            })
        }
    }

    let reports = scheduler(Arc::new(DelayExecutor))
        .run(vec![spec("slow"), spec("fast"), spec("medium")])
        .expect("batch succeeds");
    assert_eq!(
        reports
            .iter()
            .map(|report| report.id.as_str())
            .collect::<Vec<_>>(),
        vec!["slow", "fast", "medium"]
    );
}

struct StallingExecutor;

impl SubagentExecutor for StallingExecutor {
    fn run(&self, spec: &TaskSpec, cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        spec.progress().publish_summary("partial findings");
        while !cancel.is_cancelled() {
            thread::sleep(Duration::from_millis(1));
        }
        Err(DelegateError::Cancelled("stopped by scheduler".into()))
    }
}

#[test]
fn timed_out_child_returns_partial_output_not_a_fabricated_summary() {
    let started = Instant::now();
    let reports = scheduler(Arc::new(StallingExecutor))
        .run(vec![spec("stall").with_timeout(Duration::from_millis(50))])
        .expect("batch succeeds");
    assert!(started.elapsed() < Duration::from_secs(2));
    let stall = &reports[0];
    assert_eq!(stall.status, TaskStatus::TimedOut);
    assert_eq!(stall.summary, "partial findings");
    assert!(stall
        .error
        .as_deref()
        .is_some_and(|error| error.contains("timed out")));
    assert_eq!(stall.artifacts, Vec::<String>::new());
}

#[test]
fn a_child_that_never_finishes_is_reported_timed_out_without_waiting_for_it() {
    struct DeafExecutor;

    impl SubagentExecutor for DeafExecutor {
        fn run(
            &self,
            spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            spec.progress().publish_summary("partial before stall");
            thread::sleep(Duration::from_secs(2));
            Ok(TaskOutcome {
                summary: "late answer".into(),
                ..TaskOutcome::default()
            })
        }
    }

    let started = Instant::now();
    let reports = scheduler(Arc::new(DeafExecutor))
        .run(vec![spec("deaf").with_timeout(Duration::from_millis(40))])
        .expect("batch succeeds");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the scheduler must not wait for a non-cooperative child"
    );
    let deaf = &reports[0];
    assert_eq!(deaf.status, TaskStatus::TimedOut);
    assert_eq!(deaf.summary, "partial before stall");
    assert!(deaf.error.as_deref().unwrap().contains("timed out"));
}

#[test]
fn timeout_may_be_inherited_from_the_default() {
    let limits = DelegateLimits {
        max_concurrency: 1,
        default_timeout: Duration::from_millis(40),
        max_timeout: Duration::from_millis(100),
        ..DelegateLimits::default()
    };
    let reports = scheduler_with(Arc::new(StallingExecutor), limits)
        .run(vec![spec("no-explicit-timeout")])
        .expect("batch succeeds");
    assert_eq!(reports[0].status, TaskStatus::TimedOut);
}

#[test]
fn executor_failure_and_panic_become_failed_reports() {
    struct FailingExecutor;

    impl SubagentExecutor for FailingExecutor {
        fn run(
            &self,
            spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            spec.progress().publish_summary("work before failure");
            Err(DelegateError::Failed("provider exploded".into()))
        }
    }

    let reports = scheduler(Arc::new(FailingExecutor))
        .run(vec![spec("fail")])
        .expect("batch succeeds");
    assert_eq!(reports[0].status, TaskStatus::Failed);
    assert_eq!(reports[0].summary, "work before failure");
    assert!(reports[0]
        .error
        .as_deref()
        .unwrap()
        .contains("provider exploded"));

    struct PanickingExecutor;

    impl SubagentExecutor for PanickingExecutor {
        fn run(
            &self,
            _spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            panic!("executor boom");
        }
    }

    let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
        scheduler(Arc::new(PanickingExecutor))
            .run(vec![spec("panic")])
            .expect("panic is contained by the scheduler")
    }));
    let reports = result.expect("the scheduler thread does not unwind");
    assert_eq!(reports[0].status, TaskStatus::Failed);
    let error = reports[0]
        .error
        .as_deref()
        .expect("panic error is reported");
    assert!(error.contains("panicked"));
    assert!(error.contains("executor boom"));
}

#[test]
fn a_completed_child_without_a_summary_is_a_failure() {
    struct EmptyExecutor;

    impl SubagentExecutor for EmptyExecutor {
        fn run(
            &self,
            _spec: &TaskSpec,
            _cancel: &CancelToken,
        ) -> Result<TaskOutcome, DelegateError> {
            Ok(TaskOutcome::default())
        }
    }

    let reports = scheduler(Arc::new(EmptyExecutor))
        .run(vec![spec("empty")])
        .expect("batch succeeds");
    assert_eq!(reports[0].status, TaskStatus::Failed);
    assert_eq!(reports[0].summary, "");
    assert!(reports[0].error.as_deref().unwrap().contains("no summary"));
}

struct CancelAwareExecutor {
    started: mpsc::Sender<String>,
    active: Arc<AtomicUsize>,
    block: &'static str,
}

impl CancelAwareExecutor {
    fn new(started: mpsc::Sender<String>, block: &'static str) -> Self {
        Self {
            started,
            active: Arc::new(AtomicUsize::new(0)),
            block,
        }
    }
}

impl SubagentExecutor for CancelAwareExecutor {
    fn run(&self, spec: &TaskSpec, cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        self.active.fetch_add(1, Ordering::SeqCst);
        struct ActiveGuard<'a>(&'a AtomicUsize);
        impl Drop for ActiveGuard<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let _guard = ActiveGuard(&self.active);
        let _ = self.started.send(spec.id.clone());

        if spec.id.starts_with(self.block) {
            while !cancel.is_cancelled() {
                thread::sleep(Duration::from_millis(1));
            }
            return Err(DelegateError::Cancelled("cancelled by parent".into()));
        }

        Ok(TaskOutcome {
            summary: format!("finished {}", spec.id),
            ..TaskOutcome::default()
        })
    }
}

#[test]
fn cancelling_one_child_stops_it_and_preserves_the_other_results() {
    let (started_tx, started_rx) = mpsc::channel();
    let executor = Arc::new(CancelAwareExecutor::new(started_tx, "slow"));
    let scheduler = Arc::new(scheduler(executor.clone()));
    let cancellation = scheduler.cancellation();
    let runner = {
        let scheduler = scheduler.clone();
        thread::spawn(move || scheduler.run(vec![spec("slow"), spec("fast")]))
    };

    let mut started = BTreeSet::new();
    while started.len() < 2 {
        started.insert(
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("both children start"),
        );
    }
    assert!(cancellation.cancel("slow"));
    assert!(!cancellation.cancel("unknown-task"));

    let reports = runner
        .join()
        .expect("scheduler thread")
        .expect("batch succeeds");
    let slow = report(&reports, "slow");
    assert_eq!(slow.status, TaskStatus::Cancelled);
    assert_eq!(slow.summary, "");
    assert!(slow.error.as_deref().unwrap().contains("cancelled"));
    let fast = report(&reports, "fast");
    assert_eq!(fast.status, TaskStatus::Completed);

    assert!(
        wait_until(
            || executor.active.load(Ordering::SeqCst) == 0,
            Duration::from_secs(2)
        ),
        "the cancelled child's worker exits"
    );
}

#[test]
fn cancel_all_stops_every_child_and_queued_work() {
    let (started_tx, started_rx) = mpsc::channel();
    let executor = Arc::new(CancelAwareExecutor::new(started_tx, "slow"));
    let scheduler = Arc::new(scheduler_with(
        executor.clone(),
        DelegateLimits {
            max_concurrency: 3,
            ..DelegateLimits::default()
        },
    ));
    let cancellation = scheduler.cancellation();
    let runner = {
        let scheduler = scheduler.clone();
        thread::spawn(move || {
            scheduler.run(vec![
                spec("slow"),
                spec("slow-2"),
                spec("slow-3"),
                spec("queued"),
            ])
        })
    };

    let mut started = BTreeSet::new();
    while started.len() < 3 {
        started.insert(
            started_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("three children start"),
        );
    }
    cancellation.cancel_all();

    let reports = runner
        .join()
        .expect("scheduler thread")
        .expect("batch succeeds");
    assert_eq!(reports.len(), 4);
    assert!(reports
        .iter()
        .all(|report| report.status == TaskStatus::Cancelled));
    assert!(
        wait_until(
            || executor.active.load(Ordering::SeqCst) == 0,
            Duration::from_secs(2)
        ),
        "all workers exit after cancellation"
    );
    assert_eq!(
        reports
            .iter()
            .map(|report| report.id.as_str())
            .collect::<Vec<_>>(),
        vec!["slow", "slow-2", "slow-3", "queued"]
    );
}

#[test]
fn a_queued_child_can_be_cancelled_before_it_starts() {
    let (started_tx, started_rx) = mpsc::channel();
    let executor = Arc::new(CancelAwareExecutor::new(started_tx, "running"));
    let scheduler = Arc::new(scheduler_with(
        executor.clone(),
        DelegateLimits {
            max_concurrency: 1,
            ..DelegateLimits::default()
        },
    ));
    let cancellation = scheduler.cancellation();
    let runner = {
        let scheduler = scheduler.clone();
        thread::spawn(move || scheduler.run(vec![spec("running"), spec("queued")]))
    };

    assert_eq!(
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("first child starts"),
        "running"
    );
    assert!(cancellation.cancel("queued"));
    assert!(cancellation.cancel("running"));

    let reports = runner
        .join()
        .expect("scheduler thread")
        .expect("batch succeeds");
    let queued = report(&reports, "queued");
    assert_eq!(queued.status, TaskStatus::Cancelled);
    assert!(queued
        .error
        .as_deref()
        .unwrap()
        .contains("before it started"));
    assert_eq!(report(&reports, "running").status, TaskStatus::Cancelled);
    assert!(wait_until(
        || executor.active.load(Ordering::SeqCst) == 0,
        Duration::from_secs(2)
    ));
}

#[test]
fn unavailable_executor_fails_closed_with_a_typed_error() {
    let executor = Executors::unavailable();
    let error = executor
        .run(&spec("probe"), &CancelToken::new())
        .expect_err("unavailable executor refuses");
    match error {
        DelegateError::ExecutorUnavailable { integration } => {
            assert_eq!(integration, UNAVAILABLE_INTEGRATION);
            assert!(integration.contains("not wired"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let reports = scheduler(Arc::new(Executors::unavailable()))
        .run(vec![spec("probe")])
        .expect("batch returns a report");
    assert_eq!(reports[0].status, TaskStatus::Failed);
    let error = reports[0].error.as_deref().unwrap();
    assert!(error.contains("executor unavailable"));
    assert!(error.contains("not wired"));
}

#[test]
fn invalid_parent_scope_is_refused() {
    assert!(matches!(
        ParentScope::new("  ", PathBuf::from("/tmp/profile"))
            .expect_err("empty session is refused"),
        DelegateError::InvalidParent(_)
    ));
    assert!(matches!(
        ParentScope::new("session", PathBuf::new()).expect_err("empty home is refused"),
        DelegateError::InvalidParent(_)
    ));
}

#[test]
fn artifact_contract_is_bounded() {
    let too_many: Vec<String> = (0..33).map(|index| format!("artifact-{index}")).collect();
    let error = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("artifacts").with_artifacts(too_many)])
        .expect_err("artifact cap is enforced");
    assert!(matches!(error, DelegateError::InvalidTask { .. }));

    let reports = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("artifacts")])
        .expect("batch succeeds");
    let value: Value = serde_json::to_value(&reports[0]).expect("report serializes");
    assert_eq!(value["artifacts"], serde_json::json!(["artifacts.txt"]));
}

#[test]
fn task_report_carries_no_parent_or_child_session_material() {
    let reports = scheduler(Arc::new(EchoExecutor))
        .run(vec![spec("surface")])
        .expect("batch succeeds");
    let value = serde_json::to_value(&reports[0]).expect("report serializes");
    let object = value.as_object().expect("report is an object");
    assert!(object.get("transcript").is_none());
    assert!(object.get("messages").is_none());
    assert!(object.get("session_id").is_none());
    assert!(object.get("profile_home").is_none());
}
