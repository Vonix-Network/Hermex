//! The synergy layer: benchmark x harness x substrate x report, in one run.
//!
//! Every other module in this crate answers one question. This one composes them:
//!
//! ```text
//! BenchmarkAdapter -> tasks -> Substrate::launch -> Judge -> SweepRow
//!                                                        -> summarise -> SweepSummary
//! ```
//!
//! The sweep is where the pieces stop being a library and start being a system:
//! one call runs a benchmark's tasks through a real substrate, scores each run,
//! and returns rows plus an aggregate that states its own failure count.
//!
//! Two rules this module exists to enforce:
//!
//! - **A launch failure is a row, not an abort.** One dead task must not discard
//!   the results of the tasks that ran.
//! - **A judge failure is never a zero score.** The row records `score: None` and
//!   the summary counts it as failed rather than averaging in a fake 0.

use crate::adapter::BenchmarkAdapter;
use crate::report::{render_summary, summarise, SweepRow, SweepSummary};
use crate::substrate::{LaunchRequest, Substrate};
use hermes_harness::judge::{Judge, JudgeError, Score};
use hermes_harness::recursion::Mode;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SweepError {
    #[error("adapter error: {0}")]
    Adapter(String),
    #[error("no tasks matched split {split:?} for benchmark {benchmark}")]
    NoTasks { benchmark: String, split: String },
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
}

/// One sweep: a benchmark, a substrate, a judge, and a run root.
///
/// Generic over the substrate because `Substrate::launch` is an `async fn` in a
/// trait, which is not dyn compatible. The adapter and judge are `dyn` because
/// they are `#[async_trait]` and already object safe.
pub struct Sweep<'a, S: Substrate> {
    pub benchmark: String,
    pub adapter: &'a dyn BenchmarkAdapter,
    pub substrate: &'a S,
    pub judge: &'a dyn Judge,
    pub run_root: PathBuf,
    pub mode: Mode,
    pub k: usize,
    pub model: String,
    pub timeout: Duration,
}

/// Per-task outcome before it becomes a row.
#[derive(Debug, Clone, PartialEq)]
pub struct TaskRun {
    pub task_id: String,
    pub domain: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub score: Option<Score>,
    pub error: Option<String>,
}

impl<'a, S: Substrate> Sweep<'a, S> {
    /// Run every task in `split`, returning rows and their aggregate.
    ///
    /// Task-level failures are captured per row; only a failure that makes the
    /// whole sweep meaningless (no tasks, unreadable dataset) is an error.
    pub async fn run(&self, split: &str) -> Result<(Vec<SweepRow>, SweepSummary), SweepError> {
        let tasks = self
            .adapter
            .tasks(split)
            .map_err(|err| SweepError::Adapter(err.to_string()))?;
        if tasks.is_empty() {
            return Err(SweepError::NoTasks {
                benchmark: self.benchmark.clone(),
                split: split.to_string(),
            });
        }

        let mut runs: Vec<TaskRun> = Vec::with_capacity(tasks.len());
        for task_id in &tasks {
            runs.push(self.run_one(task_id).await);
        }

        let rows: Vec<SweepRow> = runs.iter().map(|run| self.row_for(run)).collect();
        let summary = summarise(&self.benchmark, &rows);
        Ok((rows, summary))
    }

    /// Run and score one task. Never panics; every failure becomes a field.
    pub async fn run_one(&self, task_id: &str) -> TaskRun {
        let domain = self
            .adapter
            .domain_of(task_id)
            .unwrap_or_else(|_| "unknown".into());

        let prompt = match self.adapter.task_prompt(task_id) {
            Ok(prompt) => prompt,
            Err(err) => {
                return TaskRun {
                    task_id: task_id.to_string(),
                    domain,
                    exit_code: None,
                    timed_out: false,
                    score: None,
                    error: Some(format!("task_prompt: {err}")),
                }
            }
        };

        let work_dir = self.run_root.join(sanitize(task_id));
        if let Err(err) = std::fs::create_dir_all(&work_dir) {
            return TaskRun {
                task_id: task_id.to_string(),
                domain,
                exit_code: None,
                timed_out: false,
                score: None,
                error: Some(format!("create run dir: {err}")),
            };
        }

        let harness_dir = work_dir.join("harness");
        let surface = self.substrate.surface();
        let base = hermes_harness::ComponentTree::new();
        if let Err(err) = hermes_harness::treeio::write_tree(&surface, &base, &harness_dir, true) {
            return TaskRun {
                task_id: task_id.to_string(),
                domain,
                exit_code: None,
                timed_out: false,
                score: None,
                error: Some(format!("write_tree: {err}")),
            };
        }

        let request = LaunchRequest {
            harness_dir,
            task_prompt: prompt,
            work_dir: work_dir.clone(),
            model: self.model.clone(),
            timeout: self.timeout,
        };

        let outcome = match self.substrate.launch(request).await {
            Ok(outcome) => outcome,
            Err(err) => {
                return TaskRun {
                    task_id: task_id.to_string(),
                    domain,
                    exit_code: None,
                    timed_out: false,
                    score: None,
                    error: Some(format!("launch: {err}")),
                }
            }
        };

        // A non-zero exit is a failed run, but it is still a scored attempt: the
        // judge sees whatever the agent left behind.
        let score = match self.judge.score(&work_dir, task_id).await {
            Ok(score) => Some(score),
            Err(err) => {
                let mut error = format!("judge: {err}");
                if outcome.exit_code != Some(0) {
                    error.push_str(&format!(" (launch exit {:?})", outcome.exit_code));
                }
                return TaskRun {
                    task_id: task_id.to_string(),
                    domain,
                    exit_code: outcome.exit_code,
                    timed_out: false,
                    score: None,
                    error: Some(error),
                };
            }
        };

        TaskRun {
            task_id: task_id.to_string(),
            domain,
            exit_code: outcome.exit_code,
            timed_out: false,
            score,
            error: None,
        }
    }

    /// Turn a task run into a report row.
    fn row_for(&self, run: &TaskRun) -> SweepRow {
        let status = if run.error.is_some() {
            "failed"
        } else if run.exit_code == Some(0) {
            "merged"
        } else {
            "failed"
        };
        SweepRow {
            benchmark: self.benchmark.clone(),
            task_id: run.task_id.clone(),
            domain: run.domain.clone(),
            mode: self.mode.as_str().to_string(),
            k: self.k,
            status: status.to_string(),
            usd: 0.0,
            score: run.score.as_ref().map(|score| score.total),
        }
    }

    /// Rows and a rendered summary, for a caller that just wants text.
    pub async fn run_text(&self, split: &str) -> Result<String, SweepError> {
        let (rows, summary) = self.run(split).await?;
        let mut out = render_summary(&summary);
        out.push_str(&format!("\n{} rows\n", rows.len()));
        Ok(out)
    }
}

/// Make a task id safe as a directory name on every platform.
pub fn sanitize(task_id: &str) -> String {
    task_id
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c => c,
        })
        .collect()
}

/// A judge that scores nothing and says so. Useful for a smoke sweep that must
/// not pretend it measured quality.
pub struct NullJudge;

#[async_trait::async_trait]
impl Judge for NullJudge {
    async fn score(&self, _run_dir: &std::path::Path, _task_id: &str) -> Result<Score, JudgeError> {
        Err(JudgeError::Empty)
    }
}

/// Convenience: a sweep over an `Arc<dyn Judge>`.
pub fn judge_arc(judge: Arc<dyn Judge>) -> Arc<dyn Judge> {
    judge
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::adapter::AdapterError;
    use crate::substrate::{LaunchOutcome, SubstrateError};
    use hermes_harness::SurfaceSpec;
    use std::collections::BTreeMap;

    /// A substrate that always "succeeds" without spawning anything.
    struct FakeSubstrate;

    impl Substrate for FakeSubstrate {
        fn surface(&self) -> SurfaceSpec {
            hermes_harness::surface::opencode_like()
        }

        async fn launch(&self, _req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
            Ok(LaunchOutcome {
                exit_code: Some(0),
                stdout: "done".into(),
                stderr: String::new(),
                usd: 0.0,
                cost_reported: false,
                delivered: true,
            })
        }
    }

    /// A substrate that reports the CLI as missing.
    struct MissingSubstrate;

    impl Substrate for MissingSubstrate {
        fn surface(&self) -> SurfaceSpec {
            hermes_harness::surface::opencode_like()
        }

        async fn launch(&self, _req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
            Err(SubstrateError::NotInstalled("codex".into()))
        }
    }

    /// Scores a fixed value so the aggregate is predictable.
    struct FixedJudge(f64);

    #[async_trait::async_trait]
    impl Judge for FixedJudge {
        async fn score(
            &self,
            _run_dir: &std::path::Path,
            _task_id: &str,
        ) -> Result<Score, JudgeError> {
            Ok(Score {
                total: self.0,
                components: BTreeMap::new(),
                rationale: "fixed".into(),
            })
        }
    }

    /// A judge that always fails, to prove failures are not zeroes.
    struct BrokenJudge;

    #[async_trait::async_trait]
    impl Judge for BrokenJudge {
        async fn score(
            &self,
            _run_dir: &std::path::Path,
            _task_id: &str,
        ) -> Result<Score, JudgeError> {
            Err(JudgeError::Empty)
        }
    }

    /// Minimal adapter over a fixed task list.
    struct FixedAdapter {
        tasks: Vec<String>,
    }

    impl BenchmarkAdapter for FixedAdapter {
        fn tasks(&self, split: &str) -> Result<Vec<String>, AdapterError> {
            if split == "all" {
                Ok(self.tasks.clone())
            } else {
                Ok(self
                    .tasks
                    .iter()
                    .filter(|id| id.split('/').next() == Some(split))
                    .cloned()
                    .collect())
            }
        }

        fn domain_of(&self, task_id: &str) -> Result<String, AdapterError> {
            Ok(task_id.split('/').next().unwrap_or("unknown").to_string())
        }

        fn task_prompt(&self, task_id: &str) -> Result<String, AdapterError> {
            Ok(format!("do {task_id}"))
        }

        fn base_harness(&self) -> Result<PathBuf, AdapterError> {
            Ok(PathBuf::from("base"))
        }

        fn validate_tree(&self, _tree: &BTreeMap<String, String>) -> Result<(), AdapterError> {
            Ok(())
        }
    }

    fn run_root(name: &str) -> PathBuf {
        // Unique per process AND per call. A fixed name lets two concurrent test
        // processes delete each other's fixtures, which shows up as a flaky
        // `os error 32` / `NotFound` that looks like a logic bug.
        let unique = format!(
            "hermes-sweep-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn sweep<'a, S: Substrate>(
        adapter: &'a FixedAdapter,
        substrate: &'a S,
        judge: &'a dyn Judge,
        root: PathBuf,
    ) -> Sweep<'a, S> {
        Sweep {
            benchmark: "jb".into(),
            adapter,
            substrate,
            judge,
            run_root: root,
            mode: Mode::Parallel,
            k: 1,
            model: "test".into(),
            timeout: Duration::from_secs(5),
        }
    }

    #[tokio::test]
    async fn sweep_runs_every_task_and_summarises() {
        let adapter = FixedAdapter {
            tasks: vec!["law/task1".into(), "law/task2".into()],
        };
        let substrate = FakeSubstrate;
        let judge = FixedJudge(2.0);
        let s = sweep(&adapter, &substrate, &judge, run_root("basic"));

        let (rows, summary) = s.run("all").await.unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(summary.tasks, 2);
        assert_eq!(summary.merged, 2);
        assert_eq!(summary.failed, 0);
        assert_eq!(summary.mean_score, Some(2.0));
    }

    #[tokio::test]
    async fn missing_substrate_is_a_row_not_an_abort() {
        let adapter = FixedAdapter {
            tasks: vec!["law/task1".into()],
        };
        let substrate = MissingSubstrate;
        let judge = FixedJudge(1.0);
        let s = sweep(&adapter, &substrate, &judge, run_root("missing"));

        let (rows, summary) = s.run("all").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "failed");
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.merged, 0);
    }

    #[tokio::test]
    async fn judge_failure_is_none_not_zero() {
        let adapter = FixedAdapter {
            tasks: vec!["law/task1".into()],
        };
        let substrate = FakeSubstrate;
        let judge = BrokenJudge;
        let s = sweep(&adapter, &substrate, &judge, run_root("brokenjudge"));

        let (rows, summary) = s.run("all").await.unwrap();
        assert_eq!(rows[0].score, None, "a failed judge must not become 0.0");
        assert_eq!(summary.mean_score, None);
        assert_eq!(summary.failed, 1);
    }

    #[tokio::test]
    async fn empty_split_is_an_error() {
        let adapter = FixedAdapter { tasks: vec![] };
        let substrate = FakeSubstrate;
        let judge = FixedJudge(1.0);
        let s = sweep(&adapter, &substrate, &judge, run_root("empty"));

        let err = s.run("all").await.unwrap_err();
        assert!(matches!(err, SweepError::NoTasks { .. }), "got {err:?}");
    }

    #[tokio::test]
    async fn split_filters_tasks() {
        let adapter = FixedAdapter {
            tasks: vec!["law/task1".into(), "med/task1".into()],
        };
        let substrate = FakeSubstrate;
        let judge = FixedJudge(1.0);
        let s = sweep(&adapter, &substrate, &judge, run_root("split"));

        let (rows, _) = s.run("law").await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].task_id, "law/task1");
    }

    #[test]
    fn sanitize_makes_safe_dirs() {
        assert_eq!(sanitize("law/task1"), "law_task1");
        assert_eq!(sanitize("a\\b:c"), "a_b_c");
        assert_eq!(sanitize("plain"), "plain");
    }

    #[tokio::test]
    async fn run_text_includes_the_summary() {
        let adapter = FixedAdapter {
            tasks: vec!["law/task1".into()],
        };
        let substrate = FakeSubstrate;
        let judge = FixedJudge(3.5);
        let s = sweep(&adapter, &substrate, &judge, run_root("text"));

        let text = s.run_text("all").await.unwrap();
        assert!(text.contains("tasks: 1"), "got: {text}");
        assert!(text.contains("merged: 1"), "got: {text}");
    }
}
