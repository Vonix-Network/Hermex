//! Harness-tree disk I/O and repair: read, write, autotrigger, hooks, diversity.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::{ComponentTree, SurfaceSpec};
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum TreeIoError {
    #[error("io error at {path}: {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("tree validation failed: {0}")]
    Invalid(String),
}

/// Read every file on the editable surface from `dir`.
pub fn read_tree(
    surface: &SurfaceSpec,
    dir: &Path,
    rejected: &mut Vec<String>,
) -> Result<ComponentTree, TreeIoError> {
    let _ = (surface, dir, rejected);
    todo!("read_tree")
}

/// Materialise an exact editable tree at `dest`.
pub fn write_tree(
    surface: &SurfaceSpec,
    tree: &ComponentTree,
    dest: &Path,
    stubs: bool,
) -> Result<PathBuf, TreeIoError> {
    let _ = (surface, tree, dest, stubs);
    todo!("write_tree")
}

/// Give every skill a trigger line in always-on text; return names repaired.
pub fn autotrigger(
    surface: &SurfaceSpec,
    tree: &mut ComponentTree,
    always_on_max: Option<usize>,
) -> Vec<String> {
    let _ = (surface, tree, always_on_max);
    todo!("autotrigger")
}

/// Validate a hooks file against the dispatch schema. `errs` is appended to.
pub fn check_hooks(surface: &SurfaceSpec, src: &str, errs: &mut Vec<String>) {
    let _ = (surface, src, errs);
    todo!("check_hooks")
}

/// Pairwise line-Jaccard over candidate trees, so collapse to one body is visible.
pub fn diversity(trees: &[(String, ComponentTree)]) -> Vec<(String, String, f64)> {
    let _ = trees;
    todo!("diversity")
}

/// Added / removed / modified paths between two trees.
pub fn diff_summary(
    before: &ComponentTree,
    after: &ComponentTree,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let _ = (before, after);
    todo!("diff_summary")
}
