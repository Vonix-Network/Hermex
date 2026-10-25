//! Recursive agent harnessing for the Hermes runtime.
//!
//! A **harness** is the system around a model that lets it act as an agent:
//! prompts, guardrails, memory, tool guidance, subagents, skills, scripts, and
//! plugins. **Harnessing** is optimizing that system with the model weights held
//! fixed.
//!
//! This crate ports the Harness² method (google-research/harness2, Apache-2.0)
//! into the Rust runtime. It provides three things:
//!
//! 1. [`ComponentTree`] — the eight editable components (c1..c8) as a validated,
//!    diffable map, parameterized by a [`SurfaceSpec`] so one implementation
//!    serves every agent surface.
//! 2. [`Ledger`] — the budget identity that makes a recursion run auditable:
//!    exactly `R = 4k` rollouts and `P = 3k` improvement sessions per task.
//! 3. [`Recursion`] — the Propose–Probe–Compose loop in parallel and sequential
//!    modes, plus the improvement harness.
//! 4. [`prompts`] — INV, DOM, aggregate, selection, reflection, and distillation
//!    prompts, including the surface inventory the editor is allowed to emit.
//! 5. [`proposer`] — the model-backed editor that turns one of those prompts
//!    into a harness delta.
//! 6. [`Judge`] — scoring. A judge failure is a typed error, never a silent zero.
//! 7. [`Library`] — durable, per-domain persistence for adopted harnesses.
//! 8. [`RunReport`] — a run report that states the ledger identity outcome.
//!
//! The method is *contrastive*: it compares behavior across executions of the
//! same task and needs no ground-truth feedback.

pub mod atomic;
pub mod component;
pub mod context;
pub mod driver;
pub mod judge;
pub mod ledger;
pub mod library;
pub mod prompts;
pub mod proposer;
pub mod recursion;
pub mod report;
pub mod runmark;
pub mod schedule;
pub mod selection;
pub mod surface;
pub mod treeio;

pub use component::{Component, ComponentTree, TreeError};
pub use judge::{CliJudge, DeterministicJudge, Judge, JudgeError, RubricJudge, Score};
pub use ledger::{expected_rollouts, expected_sessions, BudgetError, Entry, Ledger};
pub use library::{slug, Library, LibraryError};
pub use prompts::{
    aggregate, distil, inventory, propose, reflect, select, surface_inventory, BenchPrompts,
    PromptError, ProposeJob,
};
pub use proposer::{parse_reply, CliProposer, MockProposer, Proposer, ProposerError, Reply};
pub use recursion::{
    ImprovementHarness, Lesson, Mode, Proposal, ProposalOutcome, Recursion, RecursionError,
    RecursionResult, Stage,
};
pub use report::RunReport;
pub use runmark::run_mark;
pub use surface::{opencode_like, opencode_like_surface, SurfaceSpec};

/// One harness component id. The eight components are fixed by the method.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ComponentId {
    /// c1 — the always-on system prompt.
    SystemPrompt,
    /// c2 — always-on guardrails and trigger lines.
    Guardrails,
    /// c3 — always-on long-term memory.
    Memory,
    /// c4 — always-on tool guidance.
    ToolGuidance,
    /// c5 — delegated subagents, each in its own context.
    Subagents,
    /// c6 — skills loaded on demand.
    Skills,
    /// c7 — deterministic helper scripts.
    Scripts,
    /// c8 — plugins acting inside the tool loop.
    Plugins,
}

impl ComponentId {
    /// Stable wire name, used in the tree map and in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SystemPrompt => "system_prompt",
            Self::Guardrails => "guardrails",
            Self::Memory => "memory",
            Self::ToolGuidance => "tool_guidance",
            Self::Subagents => "subagents",
            Self::Skills => "skills",
            Self::Scripts => "scripts",
            Self::Plugins => "plugins",
        }
    }

    /// The `c1..c8` label used in evidence and reports.
    pub fn label(self) -> &'static str {
        match self {
            Self::SystemPrompt => "c1",
            Self::Guardrails => "c2",
            Self::Memory => "c3",
            Self::ToolGuidance => "c4",
            Self::Subagents => "c5",
            Self::Skills => "c6",
            Self::Scripts => "c7",
            Self::Plugins => "c8",
        }
    }

    /// Whether this component is always-on (counts against the token cap).
    pub fn is_always_on(self) -> bool {
        matches!(
            self,
            Self::SystemPrompt | Self::Guardrails | Self::Memory | Self::ToolGuidance
        )
    }

    /// All eight components, in `c1..c8` order.
    pub fn all() -> [Self; 8] {
        [
            Self::SystemPrompt,
            Self::Guardrails,
            Self::Memory,
            Self::ToolGuidance,
            Self::Subagents,
            Self::Skills,
            Self::Scripts,
            Self::Plugins,
        ]
    }
}
