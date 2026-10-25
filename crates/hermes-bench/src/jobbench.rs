//! JobBench: the `<profession>/task<N>` dataset and its adapter.
//!
//! The dataset is public on Hugging Face (`JobBench/job-bench`, `dataset/**`).
//! This module reads it from disk; it never downloads on its own.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use std::path::{Path, PathBuf};

/// Where a JobBench checkout lives.
#[derive(Debug, Clone)]
pub struct JobBenchRoots {
    /// Directory holding `<profession>/task<N>/task_folder/`.
    pub dataset: PathBuf,
}

impl JobBenchRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self {
            dataset: dataset.into(),
        }
    }
}

/// Split a task id into `(profession, task)`. Rejects path traversal.
pub fn split_task_id(task_id: &str) -> Result<(String, String), AdapterError> {
    let _ = task_id;
    todo!("split_task_id")
}

/// Discover every task id under the dataset root, in stable sorted order.
pub fn discover(root: &Path) -> Result<Vec<String>, AdapterError> {
    let _ = root;
    todo!("discover")
}

/// JobBench behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct JobBenchAdapter {
    pub roots: JobBenchRoots,
}

impl JobBenchAdapter {
    pub fn new(roots: JobBenchRoots) -> Self {
        Self { roots }
    }
}

impl BenchmarkAdapter for JobBenchAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let _ = split;
        todo!("JobBenchAdapter::tasks")
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("JobBenchAdapter::domain_of")
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("JobBenchAdapter::task_prompt")
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        todo!("JobBenchAdapter::base_harness")
    }

    fn validate_tree(
        &self,
        tree: &std::collections::BTreeMap<String, String>,
    ) -> Result<(), AdapterError> {
        let _ = tree;
        todo!("JobBenchAdapter::validate_tree")
    }
}
