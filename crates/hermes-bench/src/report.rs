//! Sweep reporting: per-task and aggregate rows, with honest failure counts.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use serde::{Deserialize, Serialize};

/// One task's outcome in a sweep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepRow {
    pub benchmark: String,
    pub task_id: String,
    pub domain: String,
    pub mode: String,
    pub k: usize,
    pub status: String,
    pub usd: f64,
    pub score: Option<f64>,
}

/// Aggregate over a sweep. `failed` counts rows that did not merge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SweepSummary {
    pub benchmark: String,
    pub tasks: usize,
    pub merged: usize,
    pub failed: usize,
    pub usd: f64,
    pub mean_score: Option<f64>,
}

/// Summarise rows. Mean score ignores `None` and is `None` when nothing scored.
pub fn summarise(benchmark: &str, rows: &[SweepRow]) -> SweepSummary {
    let _ = (benchmark, rows);
    todo!("summarise")
}

/// Render a summary as human-readable text, one field per line.
pub fn render_summary(summary: &SweepSummary) -> String {
    let _ = summary;
    todo!("render_summary")
}

/// Render rows as CSV with a header. Fields are comma-separated, no quoting.
pub fn render_csv(rows: &[SweepRow]) -> String {
    let _ = rows;
    todo!("render_csv")
}
