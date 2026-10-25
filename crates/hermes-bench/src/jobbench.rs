//! JobBench: the `<profession>/task<N>` dataset and its adapter.
//!
//! The dataset is public on Hugging Face (`JobBench/job-bench`, `dataset/**`) and
//! is **not** vendored here — this module reads a checkout from disk and never
//! downloads. On disk a task is:
//!
//! ```text
//! <dataset>/<profession>/task<N>/task_folder/TASK_INSTRUCTIONS.txt
//! ```
//!
//! Two invariants this module enforces rather than assumes:
//!
//! - **A task id is untrusted input.** It arrives from a split file or a CLI, so
//!   `split_task_id` rejects traversal instead of joining it onto a root.
//! - **A missing instruction file is an error naming the path**, not an empty
//!   prompt that would silently grade an agent on nothing.

use crate::adapter::{AdapterError, BenchmarkAdapter};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Filename every task must carry.
pub const INSTRUCTIONS: &str = "TASK_INSTRUCTIONS.txt";

/// Directory inside a task holding the work.
pub const TASK_FOLDER: &str = "task_folder";

/// Paths that must never appear in an agent-editable tree: they are the answer key.
pub const LEAK_PATHS: &[&str] = &["RUBRICS.json", "eval_result", "expected", "reference"];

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
    if task_id.trim().is_empty() {
        return Err(AdapterError::Invalid("task id is empty".into()));
    }
    if task_id.contains("..") {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: contains `..`"
        )));
    }
    if task_id.contains('\\') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: contains a backslash"
        )));
    }
    if task_id.starts_with('/') || task_id.starts_with('~') || task_id.contains(':') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?}: must be relative"
        )));
    }
    let (profession, task) = task_id.split_once('/').ok_or_else(|| {
        AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?} (expected '<profession>/task<N>')"
        ))
    })?;
    if profession.is_empty() || task.is_empty() || task.contains('/') {
        return Err(AdapterError::Invalid(format!(
            "malformed JobBench task id {task_id:?} (expected exactly '<profession>/task<N>')"
        )));
    }
    Ok((profession.to_string(), task.to_string()))
}

/// Discover every task id under the dataset root, in stable sorted order.
pub fn discover(root: &Path) -> Result<Vec<String>, AdapterError> {
    let mut out = Vec::new();
    let professions = std::fs::read_dir(root).map_err(|err| {
        AdapterError::Invalid(format!(
            "cannot read dataset root {}: {err}",
            root.display()
        ))
    })?;
    for entry in professions.flatten() {
        if !entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            continue;
        }
        let profession = entry.file_name().to_string_lossy().to_string();
        let Ok(tasks) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for task in tasks.flatten() {
            if !task.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let task_name = task.file_name().to_string_lossy().to_string();
            let instructions = task.path().join(TASK_FOLDER).join(INSTRUCTIONS);
            if instructions.is_file() {
                out.push(format!("{profession}/{task_name}"));
            }
        }
    }
    out.sort();
    Ok(out)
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

    /// The directory holding one task's work.
    fn task_dir(&self, task_id: &str) -> Result<PathBuf, AdapterError> {
        let (profession, task) = split_task_id(task_id)?;
        Ok(self
            .roots
            .dataset
            .join(profession)
            .join(task)
            .join(TASK_FOLDER))
    }
}

impl BenchmarkAdapter for JobBenchAdapter {
    fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
        let all = discover(&self.roots.dataset)?;
        if split == "all" || split.is_empty() {
            return Ok(all);
        }
        let filtered: Vec<String> = all
            .into_iter()
            .filter(|id| id.split('/').next() == Some(split))
            .collect();
        if filtered.is_empty() {
            let available: Vec<String> = discover(&self.roots.dataset)?
                .into_iter()
                .filter_map(|id| id.split('/').next().map(str::to_string))
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();
            return Err(AdapterError::Invalid(format!(
                "unknown split {split:?}; available professions: {available:?}"
            )));
        }
        Ok(filtered)
    }

    fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
        Ok(split_task_id(task_id)?.0)
    }

    fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
        let path = self.task_dir(task_id)?.join(INSTRUCTIONS);
        std::fs::read_to_string(&path).map_err(|err| {
            AdapterError::Invalid(format!(
                "task instructions missing: {}: {err}",
                path.display()
            ))
        })
    }

    fn base_harness(&self) -> Result<PathBuf, AdapterError> {
        let candidate = self.roots.dataset.join("base_harness");
        if candidate.is_dir() {
            return Ok(candidate);
        }
        Err(AdapterError::Invalid(format!(
            "this JobBench checkout has no base harness at {}; the dataset must ship one",
            candidate.display()
        )))
    }

    fn validate_tree(&self, tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
        let mut problems = Vec::new();
        for path in tree.keys() {
            let normalized = path.replace('\\', "/");
            for leak in LEAK_PATHS {
                if normalized == *leak
                    || normalized.starts_with(&format!("{leak}/"))
                    || normalized.contains(&format!("/{leak}/"))
                {
                    problems.push(format!("answer key leaked into the tree: {path}"));
                }
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(AdapterError::Invalid(problems.join("; ")))
        }
    }
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Build a fixture dataset: two professions, three tasks, one stray dir.
    fn fixture(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("hermes-jb-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        for (profession, task, body) in [
            ("law", "task1", "draft a contract"),
            ("law", "task2", "review a filing"),
            ("med", "task1", "summarise a chart"),
        ] {
            let dir = root.join(profession).join(task).join(TASK_FOLDER);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(INSTRUCTIONS), body).unwrap();
        }
        // A directory with no instructions must be ignored by discover.
        std::fs::create_dir_all(root.join("law").join("empty")).unwrap();
        root
    }

    #[test]
    fn split_task_id_accepts_the_documented_shape() {
        assert_eq!(
            split_task_id("law/task1").unwrap(),
            ("law".to_string(), "task1".to_string())
        );
    }

    #[test]
    fn split_task_id_rejects_traversal() {
        for bad in ["../etc/passwd", "law/../task1", "a/..", "..", "law\\task1"] {
            assert!(split_task_id(bad).is_err(), "{bad} should be rejected");
        }
    }

    #[test]
    fn split_task_id_rejects_absolute_and_empty() {
        for bad in ["/law/task1", "", "law", "law/", "/task1"] {
            assert!(split_task_id(bad).is_err(), "{bad:?} should be rejected");
        }
    }

    #[test]
    fn discover_finds_tasks_in_stable_order() {
        let root = fixture("discover");
        let found = discover(&root).unwrap();
        assert_eq!(found, vec!["law/task1", "law/task2", "med/task1"]);
    }

    #[test]
    fn discover_ignores_dirs_without_instructions() {
        let root = fixture("ignore");
        let found = discover(&root).unwrap();
        assert!(!found.iter().any(|id| id.contains("empty")));
    }

    #[test]
    fn tasks_all_returns_everything() {
        let root = fixture("all");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(adapter.tasks("all").unwrap().len(), 3);
    }

    #[test]
    fn tasks_filters_by_profession() {
        let root = fixture("filter");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(adapter.tasks("med").unwrap(), vec!["med/task1"]);
    }

    #[test]
    fn unknown_split_lists_what_is_available() {
        let root = fixture("unknown");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.tasks("nope").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("law"), "should name law: {msg}");
        assert!(msg.contains("med"), "should name med: {msg}");
    }

    #[test]
    fn domain_of_is_the_profession() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        assert_eq!(adapter.domain_of("law/task1").unwrap(), "law");
    }

    #[test]
    fn task_prompt_reads_the_instructions() {
        let root = fixture("prompt");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        assert_eq!(
            adapter.task_prompt("law/task1").unwrap(),
            "draft a contract"
        );
    }

    #[test]
    fn missing_instructions_names_the_path() {
        let root = fixture("missing");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.task_prompt("law/task9").unwrap_err();
        assert!(err.to_string().contains("task9"), "got {err}");
    }

    #[test]
    fn base_harness_absent_is_an_error_not_an_invented_path() {
        let root = fixture("base");
        let adapter = JobBenchAdapter::new(JobBenchRoots::new(&root));
        let err = adapter.base_harness().unwrap_err();
        assert!(err.to_string().contains("base_harness"), "got {err}");
    }

    #[test]
    fn validate_tree_rejects_a_leaked_answer_key() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("RUBRICS.json".to_string(), "{}".to_string());
        let err = adapter.validate_tree(&tree).unwrap_err();
        assert!(err.to_string().contains("RUBRICS.json"), "got {err}");
    }

    #[test]
    fn validate_tree_rejects_nested_expected_dirs() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("sub/expected/answer.txt".to_string(), "x".to_string());
        assert!(adapter.validate_tree(&tree).is_err());
    }

    #[test]
    fn validate_tree_accepts_a_clean_tree() {
        let adapter = JobBenchAdapter::new(JobBenchRoots::new("unused"));
        let mut tree = BTreeMap::new();
        tree.insert("systemprompt.md".to_string(), "hi".to_string());
        adapter.validate_tree(&tree).unwrap();
    }
}
