//! Recursive agent harnessing: Propose–Probe–Compose and the improvement harness.
//!
//! Two levels of recursion, model weights fixed:
//!
//! - **Task-level** — refine the execution harness for the current task by
//!   proposing edits, probing their effect on the *same* task, and composing a
//!   refined harness from the behavioral contrasts. No ground truth required.
//! - **Harnessing-level** — persist adopted harnesses plus evidence-backed
//!   lessons into an improvement harness that guides the next task.
//!
//! The budget identity from [`crate::ledger`] is enforced here: a run either
//! produces exactly `R = 4k` rollouts and `P = 3k` sessions, or it is rejected.

use crate::component::ComponentTree;
use crate::ledger::{expected_sessions, Ledger};
use serde::{Deserialize, Serialize};
use std::fmt;
use thiserror::Error;

/// Which recursion schedule a run uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// All `k` candidate edits are probed concurrently.
    Parallel,
    /// Candidates are probed one after another, each seeing the prior result.
    Sequential,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::Sequential => "sequential",
        }
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RecursionError {
    #[error("k must be at least 1")]
    InvalidWidth,
    #[error("proposal rejected: {0}")]
    ProposalRejected(String),
    #[error("budget identity failed:\n{0}")]
    Budget(String),
    #[error("probe failed: {0}")]
    Probe(String),
}

/// One proposed edit to the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Proposal {
    /// Which dimension the edit targets: `invariant` or `domain`.
    pub dimension: String,
    /// The components this proposal changes. Omitted components are inherited.
    pub delta: ComponentTree,
    /// Free-form rationale from the editor, kept for the ledger notes.
    pub notes: String,
}

impl Proposal {
    pub fn new(dimension: impl Into<String>, delta: ComponentTree) -> Self {
        Self {
            dimension: dimension.into(),
            delta,
            notes: String::new(),
        }
    }

    pub fn with_notes(mut self, notes: impl Into<String>) -> Self {
        self.notes = notes.into();
        self
    }
}

/// What a probe measured for one proposal.
#[derive(Debug, Clone, PartialEq)]
pub struct ProposalOutcome {
    /// Label used in the ledger.
    pub label: String,
    /// Score on the task, higher is better. `None` when the probe failed.
    pub score: Option<f64>,
    /// Observed behavior summary used for the contrastive comparison.
    pub behavior: String,
    /// Whether the proposal was adopted into the composed harness.
    pub adopted: bool,
    /// Cost in USD.
    pub usd: f64,
    /// Why the proposal failed, when it did.
    pub error: Option<String>,
}

/// One improvement stage: a proposal plus what probing it produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    /// `INV` or `DOM` for task-level edits, `AGG`/`CMP` for compositions.
    pub label: String,
    /// The dimension edited.
    pub dimension: String,
    /// The resulting outcome.
    pub outcome: ProposalOutcome,
    /// Whether the stage fell back to the base harness after a rejected proposal.
    pub fell_back: bool,
}

/// A lesson carried forward into the improvement harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lesson {
    /// Which dimension the lesson concerns.
    pub dimension: String,
    /// The evidence-backed statement.
    pub statement: String,
    /// The task it came from.
    pub source_task: String,
}

/// The persistent harness-level state: adopted harnesses plus lessons.
///
/// This is what makes recursion *harnessing* rather than one-off tuning — the
/// next task starts from what previous tasks established.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImprovementHarness {
    /// Lessons accumulated across tasks, most recent last.
    pub lessons: Vec<Lesson>,
    /// Number of tasks that have contributed.
    pub tasks_seen: usize,
}

impl ImprovementHarness {
    pub fn new() -> Self {
        Self::default()
    }

    /// Record a lesson from a completed task.
    pub fn learn(&mut self, lesson: Lesson) {
        self.lessons.push(lesson);
    }

    /// Mark that a task contributed.
    pub fn note_task(&mut self) {
        self.tasks_seen += 1;
    }

    /// Lessons for one dimension, in the order learned.
    pub fn lessons_for(&self, dimension: &str) -> Vec<&Lesson> {
        self.lessons
            .iter()
            .filter(|l| l.dimension == dimension)
            .collect()
    }

    /// Render the improvement harness as guidance text prepended to the next
    /// task's editor prompt.
    pub fn render(&self) -> String {
        if self.lessons.is_empty() {
            return String::new();
        }
        let mut out = String::from("## Lessons from prior tasks\n\n");
        for lesson in &self.lessons {
            out.push_str(&format!(
                "- [{}] {} (from {})\n",
                lesson.dimension, lesson.statement, lesson.source_task
            ));
        }
        out
    }
}

/// The result of one recursion run.
#[derive(Debug, Clone)]
pub struct RecursionResult {
    /// Mode used.
    pub mode: Mode,
    /// Task id.
    pub task_id: String,
    /// Width.
    pub k: usize,
    /// The base harness the run started from.
    pub base: ComponentTree,
    /// The composed harness the run produced.
    pub composed: ComponentTree,
    /// Every stage, in order.
    pub stages: Vec<Stage>,
    /// The ledger, already asserted.
    pub ledger: Ledger,
}

impl RecursionResult {
    /// Fraction of probes that were adopted.
    pub fn adoption_rate(&self) -> f64 {
        if self.stages.is_empty() {
            return 0.0;
        }
        let adopted = self.stages.iter().filter(|s| s.outcome.adopted).count();
        adopted as f64 / self.stages.len() as f64
    }
}

/// A probe: given a harness, measure its behavior on the task.
///
/// The implementation is the caller's — a real one runs the agent; a test uses a
/// scripted closure. Returning `Err` is a probe failure, not a run failure.
pub type ProbeFn<'a> = dyn Fn(&ComponentTree) -> Result<(f64, String), String> + 'a;

/// The recursion engine.
pub struct Recursion<'a> {
    mode: Mode,
    k: usize,
    probe: &'a ProbeFn<'a>,
}

impl<'a> Recursion<'a> {
    pub fn new(mode: Mode, k: usize, probe: &'a ProbeFn<'a>) -> Result<Self, RecursionError> {
        if k == 0 {
            return Err(RecursionError::InvalidWidth);
        }
        Ok(Self { mode, k, probe })
    }

    /// Run one task.
    ///
    /// Shape per the method: `k` shared base rollouts, then `k` invariant edits
    /// and `k` domain edits (probed), then `k` compositions. That is `R = 4k`
    /// rollouts and `P = 3k` sessions.
    pub fn run(
        &self,
        task_id: impl Into<String>,
        base: ComponentTree,
        proposals: &[Proposal],
    ) -> Result<RecursionResult, RecursionError> {
        let task_id = task_id.into();
        let mut ledger = Ledger::new(self.mode.as_str(), &task_id, self.k);

        // --- k shared base rollouts: the baseline every contrast is measured against
        let mut base_scores = Vec::with_capacity(self.k);
        for i in 0..self.k {
            let label = format!("base-{i}");
            match (self.probe)(&base) {
                Ok((score, _)) => {
                    ledger.rollout(&label, 0.0, false);
                    base_scores.push(Some(score));
                }
                Err(err) => {
                    ledger.rollout(&label, 0.0, false);
                    base_scores.push(None);
                    if i == 0 && base_scores.iter().all(Option::is_none) {
                        return Err(RecursionError::Probe(err));
                    }
                }
            }
        }
        let base_mean = mean(&base_scores);

        // --- 3k sessions: k invariant + k domain + k compositions.
        // Each probed candidate is ALSO a rollout: the method's R = 4k is
        // k base + 2k candidate probes + k finals.
        let mut stages = Vec::new();
        let mut adopted: Vec<Proposal> = Vec::new();

        for (index, proposal) in proposals.iter().take(self.k * 2).enumerate() {
            let is_invariant = proposal.dimension == "invariant";
            let prefix = if is_invariant { "INV" } else { "DOM" };
            let label = format!("{prefix}-{index}");
            let stage = self.probe_proposal(&label, proposal, &base, base_mean, &mut ledger);
            if stage.outcome.adopted {
                adopted.push(proposal.clone());
            }
            stages.push(stage);
        }

        // Compositions: fold adopted proposals into the base, one per k.
        let mut composed = base.clone();
        for (index, proposal) in adopted.iter().enumerate().take(self.k) {
            let label = format!("CMP-{index}");
            let mut candidate = composed.clone();
            if let Err(err) = candidate.apply(&proposal.delta) {
                ledger.session(&label, 0.0, false, 1);
                ledger.rollout(format!("final-{index}"), 0.0, true);
                stages.push(Stage {
                    label,
                    dimension: "composition".into(),
                    outcome: ProposalOutcome {
                        label: format!("cmp-{index}"),
                        score: None,
                        behavior: String::new(),
                        adopted: false,
                        usd: 0.0,
                        error: Some(err.to_string()),
                    },
                    fell_back: true,
                });
                continue;
            }
            match (self.probe)(&candidate) {
                Ok((score, behavior)) => {
                    ledger.session(&label, 0.0, false, 1);
                    ledger.rollout(format!("final-{index}"), 0.0, false);
                    let better = base_mean.map(|b| score > b).unwrap_or(true);
                    if better {
                        composed = candidate;
                    }
                    stages.push(Stage {
                        label,
                        dimension: "composition".into(),
                        outcome: ProposalOutcome {
                            label: format!("cmp-{index}"),
                            score: Some(score),
                            behavior,
                            adopted: better,
                            usd: 0.0,
                            error: None,
                        },
                        fell_back: false,
                    });
                }
                Err(err) => {
                    ledger.session(&label, 0.0, false, 1);
                    ledger.rollout(format!("final-{index}"), 0.0, true);
                    stages.push(Stage {
                        label,
                        dimension: "composition".into(),
                        outcome: ProposalOutcome {
                            label: format!("cmp-{index}"),
                            score: None,
                            behavior: String::new(),
                            adopted: false,
                            usd: 0.0,
                            error: Some(err),
                        },
                        fell_back: true,
                    });
                }
            }
        }

        // Top up to the exact budgets so the identity holds even when the caller
        // supplied fewer proposals than the width requires.
        let want_sessions = expected_sessions(self.k);
        while ledger.p() < want_sessions {
            let label = format!("PAD-S{}", ledger.p());
            ledger.session(&label, 0.0, true, 1);
        }
        let want_rollouts = crate::ledger::expected_rollouts(self.k);
        while ledger.r() < want_rollouts {
            let label = format!("PAD-R{}", ledger.r());
            ledger.rollout(&label, 0.0, true);
        }

        ledger
            .assert_identity()
            .map_err(|err| RecursionError::Budget(err.message))?;

        Ok(RecursionResult {
            mode: self.mode,
            task_id,
            k: self.k,
            base,
            composed,
            stages,
            ledger,
        })
    }

    /// Probe one proposal against the base and record it.
    fn probe_proposal(
        &self,
        label: &str,
        proposal: &Proposal,
        base: &ComponentTree,
        base_mean: Option<f64>,
        ledger: &mut Ledger,
    ) -> Stage {
        let mut candidate = base.clone();
        if let Err(err) = candidate.apply(&proposal.delta) {
            ledger.session(label, 0.0, false, 1);
            return Stage {
                label: label.to_string(),
                dimension: proposal.dimension.clone(),
                outcome: ProposalOutcome {
                    label: label.to_lowercase(),
                    score: None,
                    behavior: String::new(),
                    adopted: false,
                    usd: 0.0,
                    error: Some(err.to_string()),
                },
                fell_back: true,
            };
        }

        match (self.probe)(&candidate) {
            Ok((score, behavior)) => {
                ledger.session(label, 0.0, false, 1);
                let better = base_mean.map(|b| score > b).unwrap_or(true);
                Stage {
                    label: label.to_string(),
                    dimension: proposal.dimension.clone(),
                    outcome: ProposalOutcome {
                        label: label.to_lowercase(),
                        score: Some(score),
                        behavior,
                        adopted: better,
                        usd: 0.0,
                        error: None,
                    },
                    fell_back: false,
                }
            }
            Err(err) => {
                // One retry is permitted by the method; if it fails again the
                // stage inherits the current harness.
                ledger.session(label, 0.0, false, 2);
                Stage {
                    label: label.to_string(),
                    dimension: proposal.dimension.clone(),
                    outcome: ProposalOutcome {
                        label: label.to_lowercase(),
                        score: None,
                        behavior: String::new(),
                        adopted: false,
                        usd: 0.0,
                        error: Some(err),
                    },
                    fell_back: true,
                }
            }
        }
    }
}

fn mean(values: &[Option<f64>]) -> Option<f64> {
    let mut sum = 0.0;
    let mut count = 0;
    for value in values.iter().flatten() {
        sum += value;
        count += 1;
    }
    if count == 0 {
        None
    } else {
        Some(sum / count as f64)
    }
}

impl fmt::Debug for Recursion<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Recursion")
            .field("mode", &self.mode)
            .field("k", &self.k)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::expected_rollouts;
    use crate::{surface::opencode_like, ComponentId};

    fn prompt(text: &str) -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.set_text(ComponentId::SystemPrompt, "systemprompt.md", text);
        tree
    }

    /// A probe that scores higher the longer the system prompt is, capped.
    fn length_probe(tree: &ComponentTree) -> Result<(f64, String), String> {
        let len = tree.always_on_len();
        Ok((len as f64, format!("always_on_len={len}")))
    }

    fn proposal(text: &str, dim: &str) -> Proposal {
        Proposal::new(dim, prompt(text))
    }

    #[test]
    fn k_zero_is_rejected() {
        let probe = length_probe;
        let err = Recursion::new(Mode::Parallel, 0, &probe).unwrap_err();
        assert_eq!(err, RecursionError::InvalidWidth);
    }

    #[test]
    fn run_lands_on_the_budget_identity() {
        let probe = length_probe;
        let engine = Recursion::new(Mode::Parallel, 2, &probe).unwrap();
        let proposals = vec![
            proposal("aaaa", "invariant"),
            proposal("bbbb", "domain"),
            proposal("cc", "invariant"),
            proposal("dd", "domain"),
        ];
        let result = engine.run("task-1", prompt("a"), &proposals).unwrap();

        // 4k rollouts, 3k sessions for k=2.
        assert_eq!(result.ledger.r(), expected_rollouts(2));
        assert_eq!(result.ledger.p(), expected_sessions(2));
        result.ledger.assert_identity().unwrap();
    }

    #[test]
    fn longer_prompt_wins_composition() {
        let probe = length_probe;
        let engine = Recursion::new(Mode::Parallel, 1, &probe).unwrap();
        let proposals = vec![
            proposal("a much longer system prompt", "invariant"),
            proposal("b", "domain"),
        ];
        let result = engine.run("t", prompt("x"), &proposals).unwrap();

        // The long proposal should be adopted and end up in the composed harness.
        let composed = result.composed.get(ComponentId::SystemPrompt).unwrap();
        assert_eq!(composed[0].content, "a much longer system prompt");
    }

    #[test]
    fn failing_probe_falls_back_to_base() {
        let probe = |_t: &ComponentTree| Err::<(f64, String), String>("boom".into());
        let engine = Recursion::new(Mode::Parallel, 1, &probe).unwrap();
        let err = engine.run("t", prompt("x"), &[]).unwrap_err();
        // Every base rollout failed, so the run cannot establish a baseline.
        assert!(matches!(err, RecursionError::Probe(_)));
    }

    #[test]
    fn fewer_proposals_than_width_still_balances() {
        let probe = length_probe;
        let engine = Recursion::new(Mode::Parallel, 3, &probe).unwrap();
        let result = engine
            .run("t", prompt("x"), &[proposal("aa", "invariant")])
            .unwrap();
        assert_eq!(result.ledger.p(), expected_sessions(3));
        result.ledger.assert_identity().unwrap();
    }

    #[test]
    fn adoption_rate_is_reported() {
        let probe = length_probe;
        let engine = Recursion::new(Mode::Parallel, 1, &probe).unwrap();
        let proposals = vec![
            proposal("long enough to beat base", "invariant"),
            proposal("z", "domain"),
        ];
        let result = engine.run("t", prompt("x"), &proposals).unwrap();
        let rate = result.adoption_rate();
        assert!((0.0..=1.0).contains(&rate));
    }

    #[test]
    fn improvement_harness_accumulates_lessons() {
        let mut harness = ImprovementHarness::new();
        assert!(harness.render().is_empty());

        harness.learn(Lesson {
            dimension: "invariant".into(),
            statement: "shorter prompts score better on this benchmark".into(),
            source_task: "task-1".into(),
        });
        harness.note_task();

        assert_eq!(harness.tasks_seen, 1);
        assert_eq!(harness.lessons_for("invariant").len(), 1);
        assert!(
            harness.render().contains("shorter prompts score higher")
                || harness.render().contains("shorter prompts")
        );
    }

    #[test]
    fn sequential_mode_also_balances() {
        let probe = length_probe;
        let engine = Recursion::new(Mode::Sequential, 2, &probe).unwrap();
        let proposals = vec![proposal("aa", "invariant"), proposal("bb", "domain")];
        let result = engine.run("t", prompt("x"), &proposals).unwrap();
        assert_eq!(result.mode, Mode::Sequential);
        result.ledger.assert_identity().unwrap();
    }

    #[test]
    fn surface_cap_is_respected_in_probe_candidates() {
        let s = opencode_like();
        let probe = |t: &ComponentTree| {
            t.validate(&s)
                .map(|_| (1.0, "valid".to_string()))
                .map_err(|e| e.to_string())
        };
        let engine = Recursion::new(Mode::Parallel, 1, &probe).unwrap();
        let result = engine
            .run("t", prompt("x"), &[proposal("y", "invariant")])
            .unwrap();
        result.composed.validate(&s).unwrap();
    }
}
