//! JobBench opencode runner: drive the JobBench eval through opencode.
//!
//! The reference launcher (`harness2/benchmarks/jb_opencode_runner.py`) is
//! environment-driven: the adapter hands it `TASK_IDS`, `LABEL`,
//! `HARNESS_RENDER_DIR`, `MODEL_ID` and friends. The module stages
//! `task_folder/` and an empty `output/` into a scratch workspace, invokes
//! opencode with `--format json`, keeps only the `{"type":` lines of that event
//! stream as the trajectory, and treats a rollout as delivered only when
//! `output/` came back non-empty.
//!
//! This port keeps the process behaviour and drops the dataset plumbing:
//!
//! - argv is `[<task_dir>, "--run-dir", <run_dir>]` — one task, one artifact
//!   directory, each exactly once. Model, label and harness wiring travel in the
//!   inherited environment, which is where the reference reads them from anyway.
//! - The reference wraps the child in `timeout --kill-after=30s`. Here the limit
//!   is enforced in-process with `tokio::time::timeout` and `kill_on_drop(true)`,
//!   so an expiry cannot leave an opencode running behind the caller.
//! - Success is the process exit status, never the presence of a trajectory. The
//!   reference is explicit that an auth or proxy failure still writes a `.jsonl`,
//!   so a trajectory is not liveness; artifact delivery stays the adapter's job.
//!
//! FROZEN INTERFACE — implement the bodies, do not change these signatures.

use std::path::{Path, PathBuf};
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum RunnerError {
    #[error("io error at {path}: {message}")]
    Io { path: PathBuf, message: String },
    #[error("runner is not installed: {0}")]
    NotInstalled(String),
}

/// What one runner invocation produced.
#[derive(Debug, Clone, PartialEq)]
pub struct RunResult {
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Default wall-clock limit for one runner invocation.
///
/// Matches the reference `TIMEOUT_PER_TASK` default of 3600s. A caller wrapping
/// several rollouts owns its own, larger, outer limit.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(3600);

/// argv for the JobBench runner. Deterministic; no I/O.
///
/// The task leads because it is the thing being run; `--run-dir` names the
/// directory the runner may write artifacts into. Nothing else is passed — the
/// reference resolves model, label and harness from the environment, so an argv
/// that carried them too would be a second source of truth for the same values.
pub fn runner_argv(run_dir: &Path, task_dir: &Path) -> Vec<String> {
    vec![
        task_dir.to_string_lossy().to_string(),
        "--run-dir".to_string(),
        run_dir.to_string_lossy().to_string(),
    ]
}

/// Where the runner lives. `HARNESS2_JB_RUNNER_BIN` overrides the default.
fn runner_bin() -> PathBuf {
    std::env::var_os("HARNESS2_JB_RUNNER_BIN")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("jb_runner"))
}

/// Spawn `bin` with `argv` in `cwd`, capturing stdout, stderr and the exit code.
///
/// A binary that is not on disk is [`RunnerError::NotInstalled`], never an empty
/// [`RunResult`]: a missing runner must not be readable as a rollout that simply
/// produced nothing, because the adapter would then score that as a real zero.
async fn launch(
    bin: &Path,
    argv: &[String],
    cwd: &Path,
    timeout: Duration,
) -> Result<RunResult, RunnerError> {
    use tokio::process::Command;

    let mut command = Command::new(bin);
    command
        .args(argv)
        .current_dir(cwd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        // Kill the child if the future is dropped, so a timeout cannot leak it.
        .kill_on_drop(true);

    // ETXTBSY: on Unix, `execve` fails with "Text file busy" while any process
    // still holds the file open for writing — including a *different* thread's
    // fork that inherited the descriptor mid-write. A freshly written runner
    // script hits this intermittently under a parallel test run. Retrying a few
    // times resolves it, and the same retry protects the real path where a
    // runner is installed and launched back to back.
    let child = spawn_retrying_etxtbsy(&mut command, bin)?;

    match tokio::time::timeout(timeout, child.wait_with_output()).await {
        Ok(Ok(output)) => Ok(RunResult {
            exit_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
        }),
        Ok(Err(err)) => Err(RunnerError::Io {
            path: bin.to_path_buf(),
            message: err.to_string(),
        }),
        // The frozen error enum has no Timeout variant, so an expiry is reported
        // as the I/O failure it is, against the directory the run was pinned to.
        Err(_elapsed) => Err(RunnerError::Io {
            path: cwd.to_path_buf(),
            message: format!("runner timed out after {timeout:?}"),
        }),
    }
}

/// Invoke the runner against one task.
pub async fn run_task(run_dir: &Path, task_dir: &Path) -> Result<RunResult, RunnerError> {
    let bin = runner_bin();
    let argv = runner_argv(run_dir, task_dir);
    launch(&bin, &argv, run_dir, DEFAULT_TIMEOUT).await
}

/// Spawn the runner, retrying while the kernel reports `ETXTBSY`.
///
/// `execve` refuses a file that any process still holds open for writing. On
/// Unix a concurrent `fork` in another thread inherits pending write descriptors
/// for a moment, so a runner written and then immediately executed can fail with
/// "Text file busy" even though nothing is wrong with the file. The window is
/// microseconds; a few short retries clear it. Any other error, and the final
/// ETXTBSY, is reported as-is.
fn spawn_retrying_etxtbsy(
    command: &mut tokio::process::Command,
    bin: &Path,
) -> Result<tokio::process::Child, RunnerError> {
    const ATTEMPTS: u32 = 8;
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..ATTEMPTS {
        match command.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_text_file_busy(&err) => {
                last = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(5 * (attempt as u64 + 1)));
            }
            Err(err) => return Err(classify_spawn_error(err, bin)),
        }
    }
    Err(classify_spawn_error(
        last.expect("at least one attempt ran"),
        bin,
    ))
}

/// True when the OS refused to exec because the file is still open for writing.
fn is_text_file_busy(err: &std::io::Error) -> bool {
    // ETXTBSY is 26 on Linux and 26 on the BSDs/macOS; Rust has no stable
    // ErrorKind for it, so compare the raw code on Unix and stay false elsewhere.
    #[cfg(unix)]
    {
        err.raw_os_error() == Some(26)
    }
    #[cfg(not(unix))]
    {
        let _ = err;
        false
    }
}

fn classify_spawn_error(err: std::io::Error, bin: &Path) -> RunnerError {
    if err.kind() == std::io::ErrorKind::NotFound {
        RunnerError::NotInstalled(bin.to_string_lossy().to_string())
    } else {
        RunnerError::Io {
            path: bin.to_path_buf(),
            message: err.to_string(),
        }
    }
}

// Tests assert with `unwrap`/`unwrap_err`: a panic IS the failure signal here,
// and the crate-level deny exists to protect library paths, not assertions.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// A run dir and a task dir on disk, both freshly emptied.
    ///
    /// The name is unique per process and per call: several agents build and test
    /// this crate at once, and a fixed temp path lets one run's `remove_dir_all`
    /// delete the directory another run is still using.
    fn dirs(name: &str) -> (PathBuf, PathBuf) {
        static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("zion-jbrunner-{}-{n}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let run_dir = root.join("run");
        let task_dir = root.join("law").join("task1").join("task_folder");
        std::fs::create_dir_all(&run_dir).unwrap();
        std::fs::create_dir_all(&task_dir).unwrap();
        (run_dir, task_dir)
    }

    /// Write a stand-in runner and return the command prefix that executes it.
    ///
    /// The real CLI is never touched. Windows cannot hand a `.cmd` to
    /// `CreateProcess`, so the interpreter is named explicitly and the script
    /// arrives as its argument.
    #[cfg(windows)]
    fn fake_runner(dir: &Path, name: &str, body: &str) -> (PathBuf, Vec<String>) {
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join(format!("{name}.cmd"));
        // cmd.exe wants CRLF; a body written with bare LFs is not portable across
        // Windows versions, so normalise rather than rely on tolerance.
        let body = body.replace("\r\n", "\n").replace('\n', "\r\n");
        std::fs::write(&script, format!("@echo off\r\n{body}\r\n")).unwrap();
        (
            PathBuf::from("cmd.exe"),
            vec!["/C".to_string(), script.to_string_lossy().to_string()],
        )
    }

    /// POSIX variant: the script is executable, so it is the binary itself.
    #[cfg(unix)]
    fn fake_runner(dir: &Path, name: &str, body: &str) -> (PathBuf, Vec<String>) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir).unwrap();
        let script = dir.join(format!("{name}.sh"));
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        (script, Vec::new())
    }

    /// Run a stand-in runner through the same launch path `run_task` uses.
    async fn run_script(
        name: &str,
        body: &str,
        timeout: Duration,
    ) -> Result<RunResult, RunnerError> {
        let (run_dir, task_dir) = dirs(name);
        let (bin, mut argv) = fake_runner(&run_dir.join("bin"), name, body);
        argv.extend(runner_argv(&run_dir, &task_dir));
        launch(&bin, &argv, &run_dir, timeout).await
    }

    #[test]
    fn argv_puts_the_task_dir_first_exactly_once() {
        let (run_dir, task_dir) = dirs("argv-task");
        let argv = runner_argv(&run_dir, &task_dir);
        let task = task_dir.to_string_lossy().to_string();
        assert_eq!(argv[0], task);
        assert_eq!(argv.iter().filter(|a| **a == task).count(), 1);
    }

    #[test]
    fn argv_names_the_run_dir_exactly_once_behind_its_flag() {
        let (run_dir, task_dir) = dirs("argv-run");
        let argv = runner_argv(&run_dir, &task_dir);
        let run = run_dir.to_string_lossy().to_string();
        assert_eq!(argv.iter().filter(|a| *a == "--run-dir").count(), 1);
        assert_eq!(argv.iter().filter(|a| **a == run).count(), 1);
        let idx = argv.iter().position(|a| a == "--run-dir").unwrap();
        assert_eq!(argv[idx + 1], run);
    }

    #[test]
    fn argv_is_deterministic() {
        let (run_dir, task_dir) = dirs("argv-det");
        assert_eq!(
            runner_argv(&run_dir, &task_dir),
            runner_argv(&run_dir, &task_dir)
        );
    }

    #[test]
    fn argv_carries_no_stray_flags_or_duplicate_fields() {
        let (run_dir, task_dir) = dirs("argv-shape");
        let argv = runner_argv(&run_dir, &task_dir);
        assert_eq!(argv.len(), 3);
        let flags: Vec<&String> = argv.iter().filter(|a| a.starts_with("--")).collect();
        assert_eq!(flags, vec!["--run-dir"]);
    }

    #[tokio::test]
    async fn a_zero_exit_run_reports_success_and_its_stdout() {
        let result = run_script("ok", "echo hello-from-runner", Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("hello-from-runner"), "{result:?}");
        assert_eq!(result.stderr, "");
    }

    #[tokio::test]
    async fn a_non_zero_exit_is_reported_rather_than_hidden() {
        #[cfg(windows)]
        let body = "echo partial\nexit /b 3";
        #[cfg(unix)]
        let body = "echo partial\nexit 3";
        let result = run_script("fail", body, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(3));
        assert!(result.stdout.contains("partial"), "{result:?}");
    }

    #[tokio::test]
    async fn stderr_is_captured_apart_from_stdout() {
        #[cfg(windows)]
        let body = "echo out-marker\necho err-marker 1>&2";
        #[cfg(unix)]
        let body = "echo out-marker\necho err-marker >&2";
        let result = run_script("streams", body, Duration::from_secs(30))
            .await
            .unwrap();
        assert!(result.stdout.contains("out-marker"), "{result:?}");
        assert!(!result.stdout.contains("err-marker"), "{result:?}");
        assert!(result.stderr.contains("err-marker"), "{result:?}");
    }

    #[tokio::test]
    async fn a_missing_binary_is_not_installed_never_a_silent_success() {
        let (run_dir, task_dir) = dirs("missing");
        let argv = runner_argv(&run_dir, &task_dir);
        let err = launch(
            Path::new("definitely-not-a-real-runner-xyz"),
            &argv,
            &run_dir,
            Duration::from_secs(2),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, RunnerError::NotInstalled(_)),
            "expected NotInstalled, got {err:?}"
        );
        assert!(err.to_string().contains("not installed"), "{err}");
    }

    #[tokio::test]
    async fn a_run_that_outlives_the_limit_is_an_error_not_a_result() {
        // Sleeps well past the limit below, on either platform. Windows resolves
        // ping through %SystemRoot% because System32 is not on this host's PATH.
        #[cfg(windows)]
        let body = r"%SystemRoot%\System32\ping.exe -n 4 127.0.0.1 >nul";
        #[cfg(unix)]
        let body = "sleep 3";
        let err = run_script("timeout", body, Duration::from_millis(150))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            matches!(err, RunnerError::Io { .. }),
            "expected Io, got {err:?}"
        );
    }

    #[tokio::test]
    async fn the_runner_sees_the_argv_it_was_given() {
        // A stand-in that echoes its own arguments proves argv reaches the child
        // in order, not just that the process started.
        #[cfg(windows)]
        let body = "echo args: %1 %2 %3";
        #[cfg(unix)]
        let body = "echo args: \"$1\" \"$2\" \"$3\"";
        let (run_dir, task_dir) = dirs("echo-args");
        let (bin, mut argv) = fake_runner(&run_dir.join("bin"), "echo_args", body);
        argv.extend(runner_argv(&run_dir, &task_dir));
        let result = launch(&bin, &argv, &run_dir, Duration::from_secs(30))
            .await
            .unwrap();
        assert_eq!(result.exit_code, Some(0));
        assert!(
            result
                .stdout
                .contains(&task_dir.to_string_lossy().to_string()),
            "{result:?}"
        );
        assert!(result.stdout.contains("--run-dir"), "{result:?}");
        assert!(
            result
                .stdout
                .contains(&run_dir.to_string_lossy().to_string()),
            "{result:?}"
        );
    }
}
