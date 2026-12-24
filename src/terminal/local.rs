//! Local terminal backend: spawn one shell per command, capture both streams, enforce the
//! deadline by killing the child's process group, and map the exit status.
//!
//! The child environment is built from scratch (`env_clear`): only `PATH` (with a safe fallback)
//! plus names on [`TerminalSpec::env_allowlist`] are copied from the gateway process. Values are
//! never recorded; the spec stores names only.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::process::Signal;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;

use super::streams::{lock_mutex, spawn_reader, BoundedCapture, StreamStats};
use super::{BackendKind, TerminalBackend, TerminalError, TerminalOutcome, TerminalSpec};

#[cfg(not(windows))]
const PATH_FALLBACK: &str = "/usr/local/bin:/usr/bin:/bin";
#[cfg(windows)]
const PATH_FALLBACK: &str = r"C:\Windows\System32;C:\Windows";
const MIN_POLL: Duration = Duration::from_millis(2);
const MAX_POLL: Duration = Duration::from_millis(100);
/// Grace between SIGTERM and SIGKILL when a process group is being torn down.
const TERM_GRACE: Duration = Duration::from_millis(300);
/// How long to wait for pipe readers after the child is reaped before detaching them.
const DRAIN_GRACE: Duration = Duration::from_millis(250);
/// Commands that have not exited by this point are treated as timed out even if the caller
/// supplied a longer deadline; the check exists only to keep the loop arithmetic finite.
const MAX_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// Local backend. Stateless; every `run` is an independent spawn.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalBackend;

impl LocalBackend {
    pub const fn new() -> Self {
        Self
    }
}

impl TerminalBackend for LocalBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Local
    }

    fn run(&self, spec: &TerminalSpec) -> Result<TerminalOutcome, TerminalError> {
        if spec.tty {
            return Err(TerminalError::Unsupported {
                backend: BackendKind::Local,
                feature: "tty",
                reason: "local pseudo-terminal allocation is not ported in this build; the command was not run with pipes instead"
                    .to_owned(),
            });
        }
        validate_spec(spec)?;

        let started = Instant::now();
        let deadline = started + spec.timeout;
        let mut spawned = spawn_process(spec)?;
        let mut pause = MIN_POLL;
        let mut timed_out = false;

        let status = loop {
            match spawned.child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {}
                Err(error) => {
                    terminate_group(spawned.pid);
                    #[cfg(not(unix))]
                    let _ = spawned.child.kill();
                    let _ = spawned.child.wait();
                    drain_readers(spawned.readers);
                    return Err(TerminalError::Io(error));
                }
            }

            let now = Instant::now();
            if now >= deadline {
                timed_out = true;
                terminate_group(spawned.pid);
                #[cfg(not(unix))]
                let _ = spawned.child.kill();
                let status = spawned.child.wait().map_err(TerminalError::Io)?;
                break status;
            }

            let remaining = deadline.saturating_duration_since(now);
            thread::sleep(pause.min(remaining));
            pause = (pause * 2).min(MAX_POLL);
        };

        drain_readers(spawned.readers);
        let (exit_code, signal) = map_status(&status);
        let (stdout, stdout_stats) = capture(&spawned.stdout);
        let (stderr, stderr_stats) = capture(&spawned.stderr);

        Ok(TerminalOutcome {
            stdout,
            stderr,
            exit_code: if timed_out { 124 } else { exit_code },
            signal,
            timed_out,
            stdout_truncated: stdout_stats.truncated,
            stderr_truncated: stderr_stats.truncated,
            stdout_bytes: stdout_stats.total_bytes,
            stderr_bytes: stderr_stats.total_bytes,
            duration: started.elapsed(),
        })
    }
}

/// Default shell program for an OS family (`windows` is a parameter so both branches are
/// testable on any host): `cmd.exe` on Windows, `/bin/sh` on Unix.
pub const fn default_shell_program(windows: bool) -> &'static str {
    if windows {
        "cmd.exe"
    } else {
        "/bin/sh"
    }
}

/// Shell arguments (flag plus command text) for an OS family.
/// Unix: `-c <command>`; Windows: `/C <command>`.
pub fn shell_args(windows: bool, command: &str) -> Vec<OsString> {
    let flag = if windows { "/C" } else { "-c" };
    vec![OsString::from(flag), OsString::from(command)]
}

/// Program plus shell arguments used to execute `command` for an OS family.
pub fn shell_command_for(windows: bool, command: &str) -> (PathBuf, Vec<OsString>) {
    (
        PathBuf::from(default_shell_program(windows)),
        shell_args(windows, command),
    )
}

/// The shell the local backend will use: on Unix `$SHELL` when it is an absolute executable
/// file, otherwise `/bin/sh`; on Windows `%COMSPEC%` when it is an absolute executable file,
/// otherwise `cmd.exe`.
pub fn shell_path() -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(value) = env::var_os("COMSPEC") {
            let candidate = PathBuf::from(value);
            if candidate.is_absolute() && is_executable_file(&candidate) {
                return candidate;
            }
        }
        return PathBuf::from(default_shell_program(true));
    }
    #[cfg(not(windows))]
    {
        if let Some(value) = env::var_os("SHELL") {
            let candidate = PathBuf::from(value);
            if candidate.is_absolute() && is_executable_file(&candidate) {
                return candidate;
            }
        }
        PathBuf::from(default_shell_program(false))
    }
}

/// Build the shell invocation. Unix passes the command as one argv entry; Windows hands cmd.exe
/// one raw command line because Rust's default Windows argv quoting escapes inner `"` with
/// backslashes, which cmd.exe does not understand.
fn shell_command(shell: &Path, command_text: &str) -> Command {
    let mut command = Command::new(shell);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let line = format!("/D /S /C \"{command_text}\"");
        command.raw_arg(line.as_str());
    }
    #[cfg(not(windows))]
    {
        command.args(shell_args(false, command_text));
    }
    command
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn validate_spec(spec: &TerminalSpec) -> Result<(), TerminalError> {
    if spec.command.trim().is_empty() {
        return Err(TerminalError::InvalidSpec(
            "command must not be empty".to_owned(),
        ));
    }
    if spec.timeout > MAX_TIMEOUT {
        return Err(TerminalError::InvalidSpec(format!(
            "timeout exceeds the {} second ceiling",
            MAX_TIMEOUT.as_secs()
        )));
    }
    if spec.timeout.is_zero() {
        return Err(TerminalError::InvalidSpec(
            "timeout must be greater than zero".to_owned(),
        ));
    }
    if spec.output_limit_bytes == 0 {
        return Err(TerminalError::InvalidSpec(
            "output_limit_bytes must be greater than zero".to_owned(),
        ));
    }
    for name in &spec.env_allowlist {
        if name.is_empty() || name.contains('=') || name.contains('\0') {
            return Err(TerminalError::InvalidSpec(format!(
                "environment name {name:?} is not a valid allowlist entry"
            )));
        }
    }
    if let Some(cwd) = &spec.cwd {
        match fs::metadata(cwd) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => {
                return Err(TerminalError::InvalidCwd {
                    path: cwd.clone(),
                    reason: "not a directory".to_owned(),
                })
            }
            Err(error) => {
                return Err(TerminalError::InvalidCwd {
                    path: cwd.clone(),
                    reason: error.to_string(),
                })
            }
        }
    }
    Ok(())
}

fn child_environment(spec: &TerminalSpec) -> Vec<(OsString, OsString)> {
    let mut names: Vec<&str> = Vec::with_capacity(spec.env_allowlist.len() + 1);
    names.push("PATH");
    for name in &spec.env_allowlist {
        let name = name.as_str();
        if name != "PATH" && !names.contains(&name) {
            names.push(name);
        }
    }

    let mut pairs = Vec::with_capacity(names.len());
    for name in names {
        if let Some(value) = env::var_os(name) {
            pairs.push((OsString::from(name), value));
        }
    }
    if !pairs.iter().any(|(name, _)| name == "PATH") {
        pairs.push((OsString::from("PATH"), OsString::from(PATH_FALLBACK)));
    }
    pairs
}

/// A locally spawned child plus its live stream captures.
pub(crate) struct SpawnedProcess {
    pub child: Child,
    pub pid: u32,
    pub stdout: Arc<Mutex<BoundedCapture>>,
    pub stderr: Arc<Mutex<BoundedCapture>>,
    pub readers: Vec<JoinHandle<()>>,
}

/// Spawn a command for the local backend or the process registry.
///
/// The caller owns `child`; on any error path here the child is killed and reaped before the
/// error is returned, so a failed reader-thread start cannot leave a running process behind.
pub(crate) fn spawn_process(spec: &TerminalSpec) -> Result<SpawnedProcess, TerminalError> {
    validate_spec(spec)?;
    let shell = shell_path();
    let mut command = shell_command(&shell, &spec.command);
    command
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    for (name, value) in child_environment(spec) {
        command.env(name, value);
    }
    #[cfg(unix)]
    command.process_group(0);

    let mut child = command.spawn().map_err(|source| TerminalError::Spawn {
        shell: shell.clone(),
        source,
    })?;
    let pid = child.id();
    let limit = spec.output_limit_bytes.max(1);
    let stdout = Arc::new(Mutex::new(BoundedCapture::new(limit)));
    let stderr = Arc::new(Mutex::new(BoundedCapture::new(limit)));

    let mut readers = Vec::with_capacity(2);
    let reader_result = (|| -> std::io::Result<()> {
        if let Some(stream) = child.stdout.take() {
            readers.push(spawn_reader(
                stream,
                Arc::clone(&stdout),
                format!("hermes-terminal-out-{pid}"),
            )?);
        }
        if let Some(stream) = child.stderr.take() {
            readers.push(spawn_reader(
                stream,
                Arc::clone(&stderr),
                format!("hermes-terminal-err-{pid}"),
            )?);
        }
        Ok(())
    })();

    if let Err(error) = reader_result {
        terminate_group(pid);
        #[cfg(not(unix))]
        let _ = child.kill();
        let _ = child.wait();
        drain_readers(readers);
        return Err(TerminalError::Io(error));
    }

    Ok(SpawnedProcess {
        child,
        pid,
        stdout,
        stderr,
        readers,
    })
}

fn capture(capture: &Arc<Mutex<BoundedCapture>>) -> (String, StreamStats) {
    let capture = lock_mutex(capture);
    (capture.render(), capture.stats())
}

pub(crate) fn map_status(status: &ExitStatus) -> (i32, Option<i32>) {
    if let Some(code) = status.code() {
        return (code, None);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        let signal = status.signal().unwrap_or(0);
        (128 + signal, Some(signal))
    }
    #[cfg(not(unix))]
    {
        (1, None)
    }
}

/// Give pipe readers a bounded chance to reach EOF, then detach the stragglers.
///
/// A backgrounded descendant that escaped the process group can keep a pipe open; blocking the
/// caller on it would turn a completed command into an unkillable hang.
pub(crate) fn drain_readers(readers: Vec<JoinHandle<()>>) {
    let deadline = Instant::now() + DRAIN_GRACE;
    for reader in readers {
        while !reader.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if reader.is_finished() {
            let _ = reader.join();
        }
    }
}

/// SIGTERM the process group, wait briefly, then SIGKILL it. A zombie leader still holds its
/// pid, so the group id cannot be reused before the caller reaps the child.
pub(crate) fn terminate_group(pid: u32) {
    #[cfg(unix)]
    {
        signal_group(pid, Signal::TERM);
        thread::sleep(TERM_GRACE);
        signal_group(pid, Signal::KILL);
    }
    #[cfg(windows)]
    {
        let _ = thread::sleep(TERM_GRACE);
        taskkill_tree(pid);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// SIGKILL the process group without a graceful phase.
pub(crate) fn kill_group_now(pid: u32) {
    #[cfg(unix)]
    signal_group(pid, Signal::KILL);
    #[cfg(windows)]
    taskkill_tree(pid);
    #[cfg(not(any(unix, windows)))]
    let _ = pid;
}

/// Terminate a Windows process tree (the closest safe equivalent of a POSIX process group).
#[cfg(windows)]
fn taskkill_tree(pid: u32) {
    let _ = crate::util::hidden_command("taskkill")
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(unix)]
fn signal_group(pid: u32, signal: Signal) {
    use rustix::process::{kill_process_group, Pid};
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    if let Some(pid) = Pid::from_raw(pid) {
        let _ = kill_process_group(pid, signal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_is_absolute_and_exists() {
        let shell = shell_path();
        assert!(shell.is_absolute(), "{shell:?}");
        assert!(is_executable_file(&shell), "{shell:?}");
    }

    #[test]
    fn environment_is_allowlist_only() {
        let spec = TerminalSpec::new("true").with_env_allowlist(Vec::<String>::new());
        let names: Vec<String> = child_environment(&spec)
            .into_iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["PATH".to_owned()]);
    }
}
