//! The orchestrator: run_task / run_domain / run_sweep / resume.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{ComponentTree, Mode, RecursionResult};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ScheduleError {
    #[error("no tasks to run")]
    NoTasks,
    #[error("budget identity failed: {0}")]
    Budget(String),
    #[error("run failed: {0}")]
    Run(String),
}

/// Status of one task's run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Pending,
    Running,
    Merged,
    Dead,
    Skipped,
}

/// Result of one task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub domain: String,
    pub status: TaskStatus,
    pub mode: String,
    pub k: usize,
    pub usd: f64,
}

/// Namespace describing a sweep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Namespace {
    pub benchmark: String,
    pub k: usize,
    pub variant: String,
    pub tag: String,
}

/// Validate a tag: lowercase alnum plus `-`/`_`, non-empty.
pub fn validate_tag(tag: &str) -> Result<(), ScheduleError> {
    let _ = tag;
    todo!("validate_tag")
}

/// Canonical mode token (`agg` / `seq`).
pub fn mode_token(mode: Mode) -> &'static str {
    let _ = mode;
    todo!("mode_token")
}

/// Run one task end to end: base rollouts, recursion, selection, adoption.
pub fn run_task(
    ns: &Namespace,
    task_id: &str,
    base: &ComponentTree,
    mode: Mode,
) -> Result<RecursionResult, ScheduleError> {
    let _ = (ns, task_id, base, mode);
    todo!("run_task")
}

/// Run every task in a domain, carrying the library forward.
pub fn run_domain(
    ns: &Namespace,
    domain: &str,
    task_ids: &[String],
    mode: Mode,
) -> Result<Vec<TaskResult>, ScheduleError> {
    let _ = (ns, domain, task_ids, mode);
    todo!("run_domain")
}

/// Run a whole sweep across domains.
pub fn run_sweep(
    ns: &Namespace,
    by_domain: &[(String, Vec<String>)],
    mode: Mode,
) -> Result<Vec<TaskResult>, ScheduleError> {
    let _ = (ns, by_domain, mode);
    todo!("run_sweep")
}

/// Order tasks so resumed runs continue where they stopped.
pub fn task_stream(done: &[String], all: &[String]) -> Vec<String> {
    let _ = (done, all);
    todo!("task_stream")
}

/// Merge a finished ledger into a prior summary without double-counting.
pub fn merged_status(prior: &[TaskResult], fresh: &[TaskResult]) -> Vec<TaskResult> {
    let _ = (prior, fresh);
    todo!("merged_status")
}

/// Total spend across results.
pub fn total_usd(results: &[TaskResult]) -> f64 {
    let _ = results;
    todo!("total_usd")
}
