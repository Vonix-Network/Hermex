//! WorkBuddy rendering: turn a task directory into an agent-readable tree.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RenderError {
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("task has no {0}")]
    Missing(String),
}

/// What one render produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendered {
    /// Directory the tree was written to.
    pub dir: PathBuf,
    /// Files written, relative to `dir`, sorted.
    pub files: Vec<String>,
}

/// Render `task_dir` into `dest`. Deterministic; no network.
pub fn render_task(task_dir: &Path, dest: &Path) -> Result<Rendered, RenderError> {
    let _ = (task_dir, dest);
    todo!("render_task")
}
