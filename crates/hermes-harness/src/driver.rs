//! The wiring that makes the harness runnable: Proposer -> Recursion -> Judge.
//!
//! This is the decisive gap. Every other module exists; this connects them so a
//! real task can execute end to end.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{ComponentTree, Judge, Mode, Proposer, RecursionResult};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DriverError {
    #[error("proposer failed: {0}")]
    Proposer(String),
    #[error("judge failed: {0}")]
    Judge(String),
    #[error("recursion failed: {0}")]
    Recursion(String),
    #[error("no proposals produced for task {0}")]
    NoProposals(String),
}

/// A harness-improvement run over one task, fully wired.
pub struct Driver<'a> {
    pub proposer: &'a dyn Proposer,
    pub judge: &'a dyn Judge,
    pub mode: Mode,
    pub k: usize,
}

impl<'a> Driver<'a> {
    pub fn new(proposer: &'a dyn Proposer, judge: &'a dyn Judge, mode: Mode, k: usize) -> Self {
        Self { proposer, judge, mode, k }
    }

    /// Run one task end to end and return the recursion result.
    ///
    /// Steps: propose INV and DOM edits via the proposer, probe each candidate by
    /// judging it, compose the best, and return a result whose ledger satisfies
    /// the budget identity.
    pub fn run(&self, task_id: &str, base: &ComponentTree, run_dir: &Path) -> Result<RecursionResult, DriverError> {
        let _ = (task_id, base, run_dir);
        todo!("Driver::run")
    }
}
