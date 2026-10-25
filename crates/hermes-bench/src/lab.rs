//! LAB benchmark adapter.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use std::collections::BTreeMap;
use std::path::PathBuf;

/// Where a LAB checkout lives.
#[derive(Debug, Clone)]
pub struct LabRoots {
    pub dataset: PathBuf,
}

impl LabRoots {
    pub fn new(dataset: impl Into<PathBuf>) -> Self {
        Self { dataset: dataset.into() }
    }
}

/// Discover LAB task ids under `root`, stable sorted.
pub fn discover(root: &std::path::Path) -> Result<Vec<String>, AdapterError> {
    let _ = root;
    todo!("lab::discover")
}

/// LAB behind the [`BenchmarkAdapter`] protocol.
#[derive(Debug, Clone)]
pub struct LabAdapter {
    pub roots: LabRoots,
}

impl LabAdapter {
    pub fn new(roots: LabRoots) -> Self {
        Self { roots }
    }
}

impl BenchmarkAdapter for LabAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let _ = split;
        todo!("LabAdapter::tasks")
    }
    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("LabAdapter::domain_of")
    }
    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let _ = task_id;
        todo!("LabAdapter::task_prompt")
    }
    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        todo!("LabAdapter::base_harness")
    }
    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let _ = tree;
        todo!("LabAdapter::validate_tree")
    }
}
