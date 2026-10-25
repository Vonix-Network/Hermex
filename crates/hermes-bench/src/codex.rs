//! Codex substrate: launch a materialised harness through the Codex CLI.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use crate::substrate::{LaunchOutcome, LaunchRequest, Substrate, SubstrateError};
use hermes_harness::SurfaceSpec;
use std::path::PathBuf;
use std::time::Duration;

/// Where the Codex CLI lives. `HARNESS2_CODEX_BIN` overrides the default.
pub fn codex_bin() -> PathBuf {
    std::env::var_os("HARNESS2_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("codex"))
}

/// argv for one Codex launch. Deterministic; no I/O.
pub fn codex_argv(opts: &CodexLaunchOpts) -> Vec<String> {
    let _ = opts;
    todo!("codex_argv")
}

/// Options that become Codex argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexLaunchOpts {
    /// Harness directory the CLI should read its instructions from.
    pub harness_dir: PathBuf,
    /// Working directory for the run.
    pub work_dir: PathBuf,
    /// Model id.
    pub model: String,
    /// The task prompt, passed as its own argv element.
    pub task_prompt: String,
}

/// The Codex CLI as a [`Substrate`].
#[derive(Debug, Clone)]
pub struct CodexSubstrate {
    pub bin: PathBuf,
}

impl CodexSubstrate {
    /// Build from the environment, falling back to `codex` on `PATH`.
    pub fn from_env() -> Self {
        Self { bin: codex_bin() }
    }
}

impl Substrate for CodexSubstrate {
    fn surface(&self) -> SurfaceSpec {
        todo!("CodexSubstrate::surface")
    }

    async fn launch(&self, req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
        let _ = req;
        todo!("CodexSubstrate::launch")
    }
}

/// Default wall-clock limit for a Codex run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1800);
