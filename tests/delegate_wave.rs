//! v1.1.1 delegated fan-out wave controls: keys, queued starts, spend ceiling and fail-fast groups.

use hermes_agent_rs::delegate::{
    DelegateError, DelegateLimits, DelegateScheduler, ParentScope, SubagentExecutor, TaskOutcome,
    TaskReport, TaskSpec, TaskStatus, TaskUsage,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::CancelToken;
use std::sync::Arc;
use std::time::Duration;

struct ScriptedExecutor;

impl SubagentExecutor for ScriptedExecutor {
    fn run(&self, spec: &TaskSpec, cancel: &CancelToken) -> Result<TaskOutcome, DelegateError> {
        match spec.id.as_str() {
            "fail" => Err(DelegateError::Failed("boom".into())),
            "spend" => Ok(TaskOutcome {
                summary: "spent".into(),
                artifacts: Vec::new(),
                usage: TaskUsage {
                    cost_usd: Some(0.10),
                    ..TaskUsage::default()
                },
            }),
            "slow" => {
                let start = std::time::Instant::now();
                while !cancel.is_cancelled() && start.elapsed() < Duration::from_secs(3) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(TaskOutcome {
                    summary: "slow".into(),
                    artifacts: Vec::new(),
                    usage: TaskUsage::default(),
                })
            }
            other => Ok(TaskOutcome {
                summary: format!("done {other}"),
                artifacts: Vec::new(),
                usage: TaskUsage::default(),
            }),
        }
    }
}

fn scheduler(max_concurrency: usize, max_tasks: usize, cost_cap: Option<f64>) -> DelegateScheduler {
    let home = std::env::temp_dir().join(format!("delegate-wave-{}", std::process::id()));
    let parent = ParentScope::new("parent-wave", home).expect("parent scope");
    let limits = DelegateLimits {
        max_concurrency,
        max_tasks,
        ..DelegateLimits::default()
    };
    DelegateScheduler::with_limits(parent, Arc::new(ScriptedExecutor), limits)
        .expect("limits")
        .with_cost_cap(cost_cap)
}

fn report<'a>(reports: &'a [TaskReport], id: &str) -> &'a TaskReport {
    reports
        .iter()
        .find(|report| report.id == id)
        .expect("report present")
}

#[test]
fn fail_fast_cancels_queued_and_running_siblings_with_trigger() {
    let scheduler = scheduler(2, 3, None);
    let specs = vec![
        TaskSpec::new("fail", "first task fails immediately").with_key(Some("k-fail".into())),
        TaskSpec::new("slow", "second task is still running").with_key(Some("k-slow".into())),
        TaskSpec::new("queued", "third task is waiting for a slot")
            .with_key(Some("k-queued".into())),
    ];
    let (reports, trigger) = scheduler.run_waved(specs, true).expect("batch");
    assert_eq!(reports.len(), 3);
    assert_eq!(report(&reports, "fail").status, TaskStatus::Failed);
    assert_eq!(report(&reports, "fail").key.as_deref(), Some("k-fail"));

    let slow = report(&reports, "slow");
    assert_eq!(slow.status, TaskStatus::Cancelled);
    assert_eq!(slow.cancel_requested_by, Some(0), "{slow:?}");

    let queued = report(&reports, "queued");
    assert_eq!(queued.status, TaskStatus::Cancelled);
    assert!(queued.not_started, "{queued:?}");
    assert_eq!(queued.key.as_deref(), Some("k-queued"));
    let error = queued.error.as_deref().unwrap_or("");
    assert!(
        error.contains("task 1 in this group failed") && error.contains("fail_fast"),
        "{error}"
    );

    let trigger = trigger.expect("fail-fast trigger");
    assert_eq!(trigger["trigger_task_index"], 0);
    assert_eq!(trigger["trigger_status"], "failed");
    assert_eq!(trigger["trigger_key"], "k-fail");
    assert_eq!(trigger["trigger_goal"], "first task fails immediately");
}

#[test]
fn spend_ceiling_blocks_queued_starts_and_reports_not_started() {
    let scheduler = scheduler(1, 2, Some(0.10));
    let specs = vec![
        TaskSpec::new("spend", "first task spends the whole ceiling")
            .with_key(Some("k-spend".into())),
        TaskSpec::new("queued", "second task must not start after cap")
            .with_key(Some("k-next".into())),
    ];
    let (reports, trigger) = scheduler.run_waved(specs, false).expect("batch");
    assert!(trigger.is_none());
    assert_eq!(report(&reports, "spend").status, TaskStatus::Completed);
    let queued = report(&reports, "queued");
    assert_eq!(queued.status, TaskStatus::Cancelled);
    assert!(queued.not_started, "{queued:?}");
    let error = queued.error.as_deref().unwrap_or("");
    assert!(
        error.contains("spent $0.10") && error.contains("max_cost_usd_per_call ($0.10)"),
        "{error}"
    );
}

#[test]
fn keys_echo_without_fail_fast_and_queue_runs_all_tasks() {
    let scheduler = scheduler(1, 3, None);
    let specs = vec![
        TaskSpec::new("a", "first task in queue").with_key(Some("one".into())),
        TaskSpec::new("b", "second task in queue").with_key(Some("two".into())),
        TaskSpec::new("c", "third task in queue").with_key(Some("three".into())),
    ];
    let (reports, trigger) = scheduler.run_waved(specs, false).expect("batch");
    assert!(trigger.is_none());
    assert_eq!(reports.len(), 3);
    for (id, key) in [("a", "one"), ("b", "two"), ("c", "three")] {
        let entry = report(&reports, id);
        assert_eq!(entry.status, TaskStatus::Completed);
        assert_eq!(entry.key.as_deref(), Some(key));
        assert!(!entry.not_started);
        assert_eq!(entry.cancel_requested_by, None);
    }
}

#[test]
fn profile_home_placeholder_is_unused_by_scripted_executor() {
    // Keep the ProfileHome type referenced so the import documents the parent boundary.
    let _ = std::mem::size_of::<ProfileHome>();
}
