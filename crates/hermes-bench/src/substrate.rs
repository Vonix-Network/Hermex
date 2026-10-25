//! Launcher abstraction shared by agent substrates.
//!
//! The reference Python protocol materialises a tree and then calls a
//! benchmark-supplied launcher. This crate's `launch` is that launcher: argv
//! in, captured process out. It never reports success when the CLI is absent.

use std::path::PathBuf;
use std::time::Duration;

use hermes_harness::SurfaceSpec;

/// What an agent framework can launch, benchmark-free.
pub trait Substrate: Send + Sync {
    /// Editable surface for this substrate.
    fn surface(&self) -> SurfaceSpec;

    /// Run one task prompt. A missing binary is [`SubstrateError::NotInstalled`].
    ///
    /// Kept as `async fn` so the trait matches the launcher contract. The future
    /// is `Send` because every captured value is `Send`.
    #[allow(async_fn_in_trait)]
    async fn launch(&self, req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError>;
}

/// One launch of a materialised harness against a task prompt.
#[derive(Debug, Clone)]
pub struct LaunchRequest {
    /// Materialised component tree. Must exist. The caller stages it; argv does not embed it.
    pub harness_dir: PathBuf,
    /// Task text passed as its own argv element.
    pub task_prompt: String,
    /// Workspace passed to the CLI as `--dir` and used as the process working directory.
    pub work_dir: PathBuf,
    /// Model id passed as `--model`.
    pub model: String,
    /// Wall-clock limit. Enforced with `tokio::time::timeout`; expiry kills the child.
    pub timeout: Duration,
}

/// Process result. `delivered` is process success (`exit_code == Some(0)`).
/// Artifact delivery is an adapter concern and is not inferred here.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchOutcome {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Spend reported by the CLI. `0.0` when the CLI did not report a cost.
    pub usd: f64,
    /// `false` means the CLI output had no numeric cost. `usd` is then not a measured spend.
    pub cost_reported: bool,
    /// `true` only when the process exited 0.
    pub delivered: bool,
}

impl LaunchOutcome {
    /// States whether `usd` came from the CLI.
    pub fn cost_note(&self) -> String {
        if self.cost_reported {
            format!("usd {} (reported by the CLI)", self.usd)
        } else {
            "usd 0.0 (CLI did not report cost; this is not a measured spend)".to_string()
        }
    }

    /// Convert a finished process into [`SubstrateError::NonZero`] when it did not exit 0.
    pub fn require_success(self) -> Result<Self, SubstrateError> {
        match self.exit_code {
            Some(0) => Ok(self),
            Some(code) => Err(SubstrateError::NonZero(code)),
            None => Err(SubstrateError::Spawn(
                "process ended without an exit code".to_string(),
            )),
        }
    }
}

/// Failure to start or interpret a substrate process.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum SubstrateError {
    /// The CLI binary is not on disk. This is never a successful launch.
    #[error("not installed: {0}")]
    NotInstalled(String),
    /// The process could not be started, or its pipes failed.
    #[error("spawn: {0}")]
    Spawn(String),
    /// The timeout elapsed and the child was killed.
    #[error("timed out waiting for the substrate process")]
    Timeout,
    /// The process exited with a non-zero status. See [`LaunchOutcome::require_success`].
    #[error("substrate process exited with status {0}")]
    NonZero(i32),
    /// A cost field was present but was not a number.
    #[error("parse: {0}")]
    Parse(String),
}

impl SubstrateError {
    /// Whether this error is a missing CLI.
    pub fn is_not_installed(&self) -> bool {
        matches!(self, Self::NotInstalled(_))
    }
}
