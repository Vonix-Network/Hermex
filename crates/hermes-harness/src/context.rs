//! Improver context assembly: what an editor session is allowed to see.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{ComponentTree, SurfaceSpec};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ContextError {
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("tree text is not clean: {0}")]
    Dirty(String),
}

use std::path::PathBuf;

/// One assembled context directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Context {
    /// Directory handed to the improver session.
    pub dir: PathBuf,
    /// Files written, relative to `dir`, sorted.
    pub files: Vec<String>,
}

/// Reject tree text carrying something that must never reach an editor prompt.
pub fn assert_tree_text_clean(tree: &ComponentTree) -> Result<(), ContextError> {
    let _ = tree;
    todo!("assert_tree_text_clean")
}

/// Assemble the context directory for one improver session.
pub fn assemble(
    surface: &SurfaceSpec,
    base: &ComponentTree,
    candidates: &[(String, ComponentTree)],
    dest: &Path,
) -> Result<Context, ContextError> {
    let _ = (surface, base, candidates, dest);
    todo!("context::assemble")
}
