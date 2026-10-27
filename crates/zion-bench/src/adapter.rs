//! Benchmark adapter protocol.
//!
//! Methods this crate can implement honestly are required. Methods that need a
//! judge, a rollout store, or an artifact extractor return
//! [`AdapterError::Unimplemented`] from the trait default. Those defaults are
//! `Err` values, not panics.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

/// Failure from a benchmark adapter. `Unimplemented` is not a score of zero.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum AdapterError {
    /// The request or the dataset is not usable. The message lists every problem found.
    #[error("{0}")]
    Invalid(String),
    /// This adapter does not implement the operation.
    #[error("unimplemented: {0}")]
    Unimplemented(String),
}

/// What the harness method needs from a benchmark.
///
/// `tasks`, `domain_of`, `task_prompt`, `base_harness`, and `validate_tree` are
/// required. The remaining methods default to [`AdapterError::Unimplemented`].
pub trait BenchmarkAdapter {
    /// Task ids for a split, in stable order.
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError>;

    /// Grouping unit for a task: practice area, occupation, role, or sector.
    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError>;

    /// The task as the agent received it, with answer keys removed where the dataset has them.
    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError>;

    /// Source material the work was done against, or `Ok(None)` when the task has none.
    fn task_files(&self, task_id: &str) -> Result<Option<PathBuf>, AdapterError> {
        let _ = task_id;
        Err(AdapterError::Unimplemented(
            "task_files: this adapter does not expose source-material directories".to_string(),
        ))
    }

    /// Run one rollout. The task-list adapter does not launch processes.
    fn execute(
        &self,
        task_id: &str,
        harness_dir: Option<&Path>,
        run_id: &str,
        timeout: Option<Duration>,
    ) -> Result<PathBuf, AdapterError> {
        let _ = (task_id, harness_dir, run_id, timeout);
        Err(AdapterError::Unimplemented(
            "execute: the task-list adapter does not run rollouts".to_string(),
        ))
    }

    /// Whether this rollout produced the artifact the task asked for.
    fn delivered(&self, run_dir: &Path) -> Result<bool, AdapterError> {
        let _ = run_dir;
        Err(AdapterError::Unimplemented(
            "delivered: artifact checks are not implemented for this adapter".to_string(),
        ))
    }

    /// Trajectory rendered in the shared action/observation grammar.
    fn trajectory(&self, run_dir: &Path, obs_trunc: usize) -> Result<String, AdapterError> {
        let _ = (run_dir, obs_trunc);
        Err(AdapterError::Unimplemented(
            "trajectory: no trajectory renderer is wired for this adapter".to_string(),
        ))
    }

    /// Filename to extracted text, one entry per artifact.
    fn deliverable_files(&self, run_dir: &Path) -> Result<BTreeMap<String, String>, AdapterError> {
        let _ = run_dir;
        Err(AdapterError::Unimplemented(
            "deliverable_files: artifact extraction is not implemented".to_string(),
        ))
    }

    /// The artifact as text, from agent-authored bytes only.
    fn deliverable_text(&self, run_dir: &Path) -> Result<String, AdapterError> {
        let _ = run_dir;
        Err(AdapterError::Unimplemented(
            "deliverable_text: artifact extraction is not implemented".to_string(),
        ))
    }

    /// Directory holding the unmodified tree this benchmark starts from.
    fn base_harness(&self) -> Result<PathBuf, AdapterError>;

    /// Benchmark harness invariants. On failure, the error lists every problem.
    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError>;

    /// Judge one run. This default is an error, not `Ok(None)`, so it cannot be cached as zero.
    fn score(
        &self,
        run_dir: &Path,
        task_id: &str,
    ) -> Result<Option<BTreeMap<String, Value>>, AdapterError> {
        let _ = (run_dir, task_id);
        Err(AdapterError::Unimplemented(
            "score: judging is not implemented; a missing judge is not a zero and must not be cached as one"
                .to_string(),
        ))
    }
}
