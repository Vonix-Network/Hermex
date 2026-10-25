//! WorkBuddy benchmark adapter.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Where a WorkBuddy checkout lives.
#[derive(Debug, Clone)]
pub struct WorkBuddyRoots {
    pub dataset: PathBuf,
}

impl WorkBuddyRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self { dataset: dataset.into() }
    }
}

/// Discover WorkBuddy task ids under `root`, stable sorted.
pub fn discover(root: &std::path::Path) -> Result<Vec<String>, AdapterError> {
    let _ = root;
    todo!("workbuddy::discover")
}

/// WorkBuddy behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct WorkBuddyAdapter {
    pub roots: WorkBuddyRoots,
}

impl WorkBuddyAdapter {
    pub fn new(roots: WorkBuddyRoots) -> Self {
        Self { roots }
    }
}

impl BenchmarkAdapter for WorkBuddyAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let _ = split;
        todo!("WorkBuddyAdapter::tasks")
    }
    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("WorkBuddyAdapter::domain_of")
    }
    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("WorkBuddyAdapter::task_prompt")
    }
    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        todo!("WorkBuddyAdapter::base_harness")
    }
    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let _ = tree;
        todo!("WorkBuddyAdapter::validate_tree")
    }
}
