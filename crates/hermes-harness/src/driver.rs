//! The wiring that makes the harness runnable: Proposer -> Recursion -> Judge.
//!
//! Every other module in this crate exists. This is the one that connects them,
//! so a real task can execute end to end instead of a caller hand-feeding a probe
//! closure.
//!
//! The flow, per the method:
//!
//! 1. **Propose** — ask the [`Proposer`] for an `invariant` edit and a `domain`
//!    edit. Both are allowed to decline; a run with no proposals at all is
//!    [`DriverError::NoProposals`], not a silent success.
//! 2. **Probe** — materialise each candidate harness on disk and let the
//!    [`Judge`] score it. A judge failure is a typed error, never a zero score.
//! 3. **Compose** — [`Recursion`] folds the adopted edits into one harness and
//!    asserts the budget identity before returning.
//!
//! The driver owns no policy of its own; it is a connector.

use crate::judge::Judge;
use crate::prompts::ProposeJob;
use crate::proposer::Proposer;
use crate::recursion::{Mode, Proposal, Recursion, RecursionResult};
use crate::surface::opencode_like;
use crate::treeio::write_tree;
use crate::{ComponentId, ComponentTree};
use std::path::{Path, PathBuf};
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
    #[error("could not materialise a candidate harness at {path}: {message}")]
    Materialise { path: PathBuf, message: String },
}

/// A harness-improvement run over one task, fully wired.
///
/// Holds borrowed trait objects so the caller keeps ownership of the concrete
/// proposer and judge — including their credentials and cost accounting.
pub struct Driver<'a> {
    pub proposer: &'a dyn Proposer,
    pub judge: &'a dyn Judge,
    pub mode: Mode,
    pub k: usize,
}

impl<'a> Driver<'a> {
    pub fn new(proposer: &'a dyn Proposer, judge: &'a dyn Judge, mode: Mode, k: usize) -> Self {
        Self {
            proposer,
            judge,
            mode,
            k,
        }
    }

    /// Run one task end to end and return the recursion result.
    ///
    /// Owns a single current-thread runtime for the whole call. The proposer is
    /// async and is driven on it; the probe is synchronous from `Recursion`'s
    /// point of view and reaches the async judge through this same runtime's
    /// handle — never by starting a second runtime, which panics.
    pub fn run(
        &self,
        task_id: &str,
        base: &ComponentTree,
        run_dir: &Path,
    ) -> Result<RecursionResult, DriverError> {
        // Reuse an ambient runtime when the caller already has one (a CLI under
        // `#[tokio::main]`, the server, a test). Building a second runtime and
        // blocking on it from inside a running one panics, so this adapts rather
        // than assuming it owns the thread. `_owned` keeps a self-built runtime
        // alive for the duration of the call.
        let _owned;
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(_) => {
                _owned = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|err| DriverError::Recursion(format!("build runtime: {err}")))?;
                _owned.handle().clone()
            }
        };

        std::fs::create_dir_all(run_dir).map_err(|err| DriverError::Materialise {
            path: run_dir.to_path_buf(),
            message: err.to_string(),
        })?;

        // --- 1. Propose: one invariant edit, one domain edit.
        let mut proposals: Vec<Proposal> = Vec::new();
        for (index, dimension) in ["invariant", "domain"].iter().enumerate() {
            let job = ProposeJob {
                system: crate::prompts::surface_inventory(&opencode_like()),
                user: format!(
                    "Task `{task_id}`. Propose a {dimension} edit to the harness that would \
                     improve behavior on this task. Emit only the components you change."
                ),
                label: format!("{}-{index}", dimension[..3].to_uppercase()),
            };
            let reply = handle
                .block_on(self.proposer.propose(&job))
                .map_err(|err| DriverError::Proposer(err.to_string()))?;

            // A reply that declines to edit carries an empty delta.
            if reply.delta.is_empty() {
                continue;
            }
            proposals.push(Proposal::new(*dimension, reply.delta).with_notes(reply.notes));
        }

        if proposals.is_empty() {
            return Err(DriverError::NoProposals(task_id.to_string()));
        }

        // --- 2 + 3. Probe each candidate through the judge, then compose.
        // The probe is a sync closure: it materialises the tree and drives the
        // async judge on the runtime that already exists in this scope.
        let candidate_root = run_dir.join("candidates");
        let judge = self.judge;
        let probe = move |tree: &ComponentTree| -> Result<(f64, String), String> {
            let surface = opencode_like();
            let dir = candidate_root.join("probe");
            write_tree(&surface, tree, &dir, false).map_err(|err| err.to_string())?;
            let score = handle
                .block_on(judge.score(&dir, task_id))
                .map_err(|err| err.to_string())?;
            Ok((score.total, score.rationale))
        };

        let engine = Recursion::new(self.mode, self.k, &probe)
            .map_err(|err| DriverError::Recursion(err.to_string()))?;
        let result = engine
            .run(task_id, base.clone(), &proposals)
            .map_err(|err| DriverError::Recursion(err.to_string()))?;

        // The identity is the audit: refuse to hand back a run that did not land
        // on R = 4k / P = 3k.
        result
            .ledger
            .assert_identity()
            .map_err(|err| DriverError::Recursion(err.to_string()))?;

        Ok(result)
    }

    /// A minimal valid starting harness, for callers that have none.
    pub fn base_tree() -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.set_text(
            ComponentId::SystemPrompt,
            "systemprompt.md",
            "You are a careful coding agent. Read before you write.",
        );
        tree
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::judge::{JudgeError, Score};
    use crate::proposer::{ProposerError, Reply};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    /// Scores by total bytes written, so a larger candidate scores higher.
    /// Deterministic and filesystem-only — no clock, no randomness.
    struct LengthJudge;

    #[async_trait::async_trait]
    impl Judge for LengthJudge {
        async fn score(&self, run_dir: &Path, _task_id: &str) -> Result<Score, JudgeError> {
            let mut total = 0.0;
            if let Ok(entries) = std::fs::read_dir(run_dir) {
                for entry in entries.flatten() {
                    if let Ok(meta) = entry.metadata() {
                        if meta.is_file() {
                            total += meta.len() as f64;
                        }
                    }
                }
            }
            Ok(Score {
                total,
                components: BTreeMap::new(),
                rationale: format!("bytes={total}"),
            })
        }
    }

    struct FailingJudge;

    #[async_trait::async_trait]
    impl Judge for FailingJudge {
        async fn score(&self, _run_dir: &Path, _task_id: &str) -> Result<Score, JudgeError> {
            Err(JudgeError::Empty)
        }
    }

    /// Emits a fixed edit, and counts how many times it was asked.
    struct CountingProposer {
        calls: Arc<AtomicUsize>,
        decline: bool,
    }

    #[async_trait::async_trait]
    impl Proposer for CountingProposer {
        async fn propose(&self, job: &ProposeJob) -> Result<Reply, ProposerError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let mut delta = ComponentTree::new();
            if !self.decline {
                delta.set_text(
                    ComponentId::SystemPrompt,
                    "systemprompt.md",
                    format!("{} — a longer prompt for the probe", job.label),
                );
            }
            Ok(Reply {
                delta,
                notes: "test".into(),
                usd: 0.0,
            })
        }
    }

    fn run_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hermes-driver-test-{name}"));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn driver_runs_end_to_end_and_satisfies_the_identity() {
        let calls = Arc::new(AtomicUsize::new(0));
        let proposer = CountingProposer {
            calls: calls.clone(),
            decline: false,
        };
        let judge = LengthJudge;
        let driver = Driver::new(&proposer, &judge, Mode::Parallel, 1);

        let result = driver
            .run("task-1", &Driver::base_tree(), &run_dir("e2e"))
            .expect("driver should complete");

        assert_eq!(calls.load(Ordering::SeqCst), 2);
        result.ledger.assert_identity().unwrap();
        assert_eq!(result.ledger.r(), crate::ledger::expected_rollouts(1));
        assert_eq!(result.ledger.p(), crate::ledger::expected_sessions(1));
    }

    #[test]
    fn declining_proposer_is_a_typed_error_not_a_silent_success() {
        let calls = Arc::new(AtomicUsize::new(0));
        let proposer = CountingProposer {
            calls,
            decline: true,
        };
        let judge = LengthJudge;
        let driver = Driver::new(&proposer, &judge, Mode::Parallel, 1);

        let err = driver
            .run("task-2", &Driver::base_tree(), &run_dir("decline"))
            .unwrap_err();
        assert!(matches!(err, DriverError::NoProposals(_)), "got {err:?}");
    }

    #[test]
    fn judge_failure_surfaces_as_an_error_not_a_zero_score() {
        let calls = Arc::new(AtomicUsize::new(0));
        let proposer = CountingProposer {
            calls,
            decline: false,
        };
        let judge = FailingJudge;
        let driver = Driver::new(&proposer, &judge, Mode::Parallel, 1);

        let err = driver
            .run("task-3", &Driver::base_tree(), &run_dir("judgefail"))
            .unwrap_err();
        assert!(matches!(err, DriverError::Recursion(_)), "got {err:?}");
    }

    #[test]
    fn base_tree_is_valid_against_the_surface() {
        let surface = opencode_like();
        Driver::base_tree().validate(&surface).unwrap();
    }

    #[test]
    fn candidate_harnesses_are_materialised_on_disk() {
        let calls = Arc::new(AtomicUsize::new(0));
        let proposer = CountingProposer {
            calls,
            decline: false,
        };
        let judge = LengthJudge;
        let driver = Driver::new(&proposer, &judge, Mode::Parallel, 1);
        let dir = run_dir("materialise");

        driver.run("task-4", &Driver::base_tree(), &dir).unwrap();

        let probe = dir.join("candidates").join("probe");
        assert!(probe.is_dir(), "probe dir should exist at {probe:?}");
        assert!(
            probe.join("systemprompt.md").is_file(),
            "the always-on system prompt should have been written"
        );
    }
}
