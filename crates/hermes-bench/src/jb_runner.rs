//! JobBench opencode runner: drive the JobBench eval through opencode.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("runner is not installed: {0}")]
    NotInstalled(String),
}

/// What one runner invocation produced.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// argv for the JobBench runner. Deterministic; no I/O.
pub fn runner_argv(run_dir: &Path, task_dir: &Path) -> Vec<String> {
    let _ = (run_dir, task_dir);
    todo!("runner_argv")
}

/// Invoke the runner against one task.
pub async fn run_task(run_dir: &Path, task_dir: &Path) -> Result<RunResult, RunnerError> {
    let _ = (run_dir, task_dir);
    todo!("jb_runner::run_task")
}
