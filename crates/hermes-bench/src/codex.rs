//! Codex substrate: launch a materialised harness through the `codex exec` CLI.
//!
//! The reference contract (`substrate/codex.py`) is:
//!
//! ```text
//! codex exec <prompt> --model <m> -c model_reasoning_effort="high"
//!   --skip-git-repo-check --dangerously-bypass-approvals-and-sandbox
//!   --dangerously-bypass-hook-trust --ephemeral --json -C <workspace>
//!   --add-dir <workspace>
//! ```
//!
//! Codex installs its harness at the workspace **root** (`AGENTS.md`, `.agents/`,
//! `scripts/`, `.codex/`), which is why `-C <workspace>` is the harness location —
//! there is no separate `--harness-dir` flag.
//!
//! The env contract matters as much as argv: `CODEX_HOME` selects the provider
//! profile, and a stale global `OPENAI_BASE_URL` must be removed or it overrides
//! the profile.

use crate::substrate::{LaunchOutcome, LaunchRequest, Substrate, SubstrateError};
use hermes_harness::SurfaceSpec;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default wall-clock limit for a Codex run.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(1800);

/// Default reasoning effort passed to the model.
pub const DEFAULT_REASONING_EFFORT: &str = "high";

/// Where the Codex CLI lives. `HARNESS2_CODEX_BIN` overrides the default.
pub fn codex_bin() -> PathBuf {
    std::env::var_os("HARNESS2_CODEX_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("codex"))
}

/// Options that become `codex exec` argv.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexLaunchOpts {
    /// Working directory for the run — also where Codex finds its harness root.
    pub work_dir: PathBuf,
    /// Model id.
    pub model: String,
    /// The task prompt, passed as its own argv element.
    pub task_prompt: String,
    /// Reasoning effort (`-c model_reasoning_effort="..."`).
    pub reasoning_effort: String,
}

impl CodexLaunchOpts {
    /// Build with the default reasoning effort.
    pub fn new(
        work_dir: impl Into<PathBuf>,
        model: impl Into<String>,
        task: impl Into<String>,
    ) -> Self {
        Self {
            work_dir: work_dir.into(),
            model: model.into(),
            task_prompt: task.into(),
            reasoning_effort: DEFAULT_REASONING_EFFORT.to_string(),
        }
    }
}

/// argv for one Codex launch, WITHOUT the binary name. Deterministic; no I/O.
pub fn codex_argv(opts: &CodexLaunchOpts) -> Vec<String> {
    let workspace = opts.work_dir.to_string_lossy().to_string();
    vec![
        "exec".to_string(),
        opts.task_prompt.clone(),
        "--model".to_string(),
        opts.model.clone(),
        "-c".to_string(),
        format!("model_reasoning_effort=\"{}\"", opts.reasoning_effort),
        "--skip-git-repo-check".to_string(),
        "--dangerously-bypass-approvals-and-sandbox".to_string(),
        "--dangerously-bypass-hook-trust".to_string(),
        "--ephemeral".to_string(),
        "--json".to_string(),
        "-C".to_string(),
        workspace.clone(),
        "--add-dir".to_string(),
        workspace,
    ]
}

/// The environment for a Codex launch.
///
/// A stale global `OPENAI_BASE_URL` would override the provider profile in
/// `CODEX_HOME`, so it is removed rather than passed through.
pub fn codex_env(codex_home: &Path) -> Vec<(String, String)> {
    vec![(
        "CODEX_HOME".to_string(),
        codex_home.to_string_lossy().to_string(),
    )]
}

/// The Codex CLI as a [`Substrate`].
#[derive(Debug, Clone)]
pub struct CodexSubstrate {
    pub bin: PathBuf,
    /// `CODEX_HOME` for the child, when the caller has one.
    pub codex_home: Option<PathBuf>,
}

impl CodexSubstrate {
    /// Build from the environment, falling back to `codex` on `PATH`.
    pub fn from_env() -> Self {
        let codex_home = std::env::var_os("CODEX_HOME").map(PathBuf::from);
        Self {
            bin: codex_bin(),
            codex_home,
        }
    }

    /// Build with an explicit binary and no `CODEX_HOME`.
    pub fn new(bin: impl Into<PathBuf>) -> Self {
        Self {
            bin: bin.into(),
            codex_home: None,
        }
    }
}

impl Default for CodexSubstrate {
    fn default() -> Self {
        Self::from_env()
    }
}

impl Substrate for CodexSubstrate {
    fn surface(&self) -> SurfaceSpec {
        // Codex consumes the same eight-component editable tree; only the install
        // layout differs (root-level `AGENTS.md` instead of nested files).
        hermes_harness::surface::opencode_like()
    }

    async fn launch(&self, req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
        use tokio::process::Command;

        let opts = CodexLaunchOpts {
            work_dir: req.work_dir.clone(),
            model: req.model.clone(),
            task_prompt: req.task_prompt.clone(),
            reasoning_effort: DEFAULT_REASONING_EFFORT.to_string(),
        };
        let argv = codex_argv(&opts);

        let mut command = Command::new(&self.bin);
        command
            .args(&argv)
            .current_dir(&req.work_dir)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            // Kill the child if the future is dropped, so a timeout cannot leak it.
            .kill_on_drop(true);
        if let Some(home) = &self.codex_home {
            for (key, value) in codex_env(home) {
                command.env(key, value);
            }
            command.env_remove("OPENAI_BASE_URL");
        }

        let child = command.spawn().map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                SubstrateError::NotInstalled(self.bin.to_string_lossy().to_string())
            } else {
                SubstrateError::Spawn(err.to_string())
            }
        })?;

        match tokio::time::timeout(req.timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => {
                let stdout = String::from_utf8_lossy(&output.stdout).to_string();
                let stderr = String::from_utf8_lossy(&output.stderr).to_string();
                let exit_code = output.status.code();
                let usd = extract_cost(&stdout);
                Ok(LaunchOutcome {
                    exit_code,
                    stdout,
                    stderr,
                    usd: usd.unwrap_or(0.0),
                    cost_reported: usd.is_some(),
                    delivered: exit_code == Some(0),
                })
            }
            Ok(Err(err)) => Err(SubstrateError::Spawn(err.to_string())),
            Err(_elapsed) => Err(SubstrateError::Timeout),
        }
    }
}

/// Pull a reported USD cost out of a `--json` event stream, if one is present.
///
/// Codex emits JSON lines; a `total_cost_usd` field is the documented shape. A
/// missing cost is `None`, never `0.0` — those mean different things.
pub fn extract_cost(stdout: &str) -> Option<f64> {
    for line in stdout.lines() {
        let line = line.trim();
        if line.is_empty() || !line.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if let Some(cost) = value.get("total_cost_usd").and_then(|v| v.as_f64()) {
            return Some(cost);
        }
        if let Some(cost) = value
            .get("usage")
            .and_then(|u| u.get("total_cost_usd"))
            .and_then(|v| v.as_f64())
        {
            return Some(cost);
        }
    }
    None
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn opts() -> CodexLaunchOpts {
        CodexLaunchOpts::new("C:/runs/task1", "gpt-6.1-codex", "fix the parser")
    }

    #[test]
    fn argv_has_exec_and_the_prompt_as_its_own_element() {
        let argv = codex_argv(&opts());
        assert_eq!(argv[0], "exec");
        assert_eq!(argv[1], "fix the parser");
    }

    #[test]
    fn argv_carries_model_and_workspace_exactly_once_each() {
        let argv = codex_argv(&opts());
        assert_eq!(argv.iter().filter(|a| *a == "--model").count(), 1);
        assert_eq!(argv.iter().filter(|a| *a == "gpt-6.1-codex").count(), 1);
        assert_eq!(argv.iter().filter(|a| *a == "-C").count(), 1);
        assert_eq!(argv.iter().filter(|a| *a == "--add-dir").count(), 1);
    }

    #[test]
    fn argv_is_deterministic() {
        assert_eq!(codex_argv(&opts()), codex_argv(&opts()));
    }

    #[test]
    fn argv_requires_json_and_ephemeral() {
        let argv = codex_argv(&opts());
        assert!(argv.contains(&"--json".to_string()));
        assert!(argv.contains(&"--ephemeral".to_string()));
    }

    #[test]
    fn reasoning_effort_is_quoted_in_the_config_flag() {
        let argv = codex_argv(&opts());
        let idx = argv.iter().position(|a| a == "-c").unwrap();
        assert_eq!(argv[idx + 1], "model_reasoning_effort=\"high\"");
    }

    #[test]
    fn cost_is_none_when_the_cli_reported_nothing() {
        assert_eq!(extract_cost("no json here"), None);
        assert_eq!(extract_cost(""), None);
    }

    #[test]
    fn cost_is_parsed_from_a_json_event() {
        let out = "{\"type\":\"done\",\"total_cost_usd\":0.42}";
        assert_eq!(extract_cost(out), Some(0.42));
    }

    #[test]
    fn cost_is_parsed_from_a_nested_usage_event() {
        let out = "{\"usage\":{\"total_cost_usd\":1.5}}";
        assert_eq!(extract_cost(out), Some(1.5));
    }

    #[test]
    fn cost_ignores_unparseable_lines_and_finds_a_later_one() {
        let out = "not json\n{\"broken\"\n{\"total_cost_usd\":0.25}";
        assert_eq!(extract_cost(out), Some(0.25));
    }

    #[tokio::test]
    async fn missing_binary_is_not_installed() {
        let substrate = CodexSubstrate::new("definitely-not-a-real-binary-xyz");
        let req = LaunchRequest {
            harness_dir: std::env::temp_dir(),
            task_prompt: "hi".into(),
            work_dir: std::env::temp_dir(),
            model: "m".into(),
            timeout: Duration::from_secs(2),
        };
        let err = substrate.launch(req).await.unwrap_err();
        assert!(
            matches!(err, SubstrateError::NotInstalled(_)),
            "expected NotInstalled, got {err:?}"
        );
    }
}
