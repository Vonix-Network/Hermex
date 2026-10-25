//! Candidate selection: rank rollouts, anonymise ids, reflect adoption.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SelectionError {
    #[error("no candidates to select from")]
    Empty,
    #[error("selection failed: {0}")]
    Failed(String),
}

/// One anonymised candidate offered to the selector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub anon_id: String,
    pub label: String,
    pub score: Option<f64>,
    pub behavior: String,
}

/// Which candidate was adopted and why.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub adopted: Option<String>,
    pub ranked: Vec<String>,
    pub rationale: String,
}

/// Assign stable anonymised ids, ordered graded-first.
pub fn assign_ids(labels: &[String], task_id: &str, k: usize, mode: &str) -> Vec<Candidate> {
    let _ = (labels, task_id, k, mode);
    todo!("assign_ids")
}

/// Build the selection pool: graded candidates first, then ungraded.
pub fn selection_pool(candidates: Vec<Candidate>) -> Vec<Candidate> {
    let _ = candidates;
    todo!("selection_pool")
}

/// Render the pool for a selector prompt.
pub fn render_pool(pool: &[Candidate]) -> String {
    let _ = pool;
    todo!("render_pool")
}

/// Fall back to the highest-scoring candidate when selection cannot run.
pub fn trivial_selection(pool: &[Candidate]) -> Result<Selection, SelectionError> {
    let _ = pool;
    todo!("trivial_selection")
}

/// Record that a selection was adopted, for the improvement library.
pub fn reflect_adoption(sel: &Selection, task_id: &str) -> String {
    let _ = (sel, task_id);
    todo!("reflect_adoption")
}
