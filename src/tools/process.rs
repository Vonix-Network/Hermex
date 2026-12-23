//! `process_manage` plus the bounded `terminal` foreground/background runner.
//!
//! Ported from the pinned oracle's `tools/process_manage_tool.py`,
//! `tools/terminal_tool.py`, `tools/terminal_tool_background.py`,
//! `tools/terminal_tool_result.py`, and
//! `terminal_backends/process_registry.py` at oracle commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
//!
//! Scope and contract:
//!
//! - The registry is process-local and owned by one `ToolRuntime`. Every
//!   spawned record carries that runtime's opaque owner id; `list` and every
//!   session-scoped action filter on it. An id owned by another runtime is
//!   indistinguishable from a missing one (`not_found`), so a leaked handle is
//!   not a capability and there is no cross-runtime or cross-session control —
//!   except a deliberate `persist_on_release` job, whose exact id stays
//!   actionable after its spawning runtime is released.
//! - Process handles are generated (`proc_` plus 16 random hex digits) and
//!   resolved only against owned records. No action accepts or looks up a host
//!   PID. `kill`, timeout, and owner-release termination stop the managed
//!   process tree (its process group on Unix, `taskkill /F /T /PID` on Windows), so
//!   descendants cannot outlive the owned [`std::process::Child`] handle.
//! - Each command runs through `/bin/sh -c` (or `script -qefc` for a PTY) in a
//!   sanitized environment with a private `HOME`/`TMPDIR`; no parent secret
//!   environment entries are inherited. The child gets its own process group.
//! - Foreground commands are supervised under the tool's own deadline, capture
//!   a 40/60 head+tail window (50,000 bytes), strip ANSI, and return the
//!   oracle envelope (`output`/`exit_code`/`error` plus optional `cwd` and
//!   `exit_code_meaning`). A shell marker records the session cwd for the next
//!   call; `workdir` is per-command and never recorded. A timeout kills the
//!   child's process tree and returns `exit_code: 124`.
//! - Background output is a rolling 200,000-byte tail. Poll previews are 1,000
//!   bytes, wait/kill snapshots 2,000 bytes, and log pages at most 16,000
//!   bytes / 2,000 lines so a result stays inside the dispatch result cap. ANSI
//!   escape sequences are stripped from logs. The runtime's redaction pipeline
//!   runs over every result after the handler returns.
//! - Finished records stay readable for 30 minutes and the registry holds at
//!   most 64 records. Pruning happens on spawn and on list; a full registry
//!   refuses a new spawn rather than evicting a live process.
//! - `wait` is bounded to [`MAX_WAIT_SECONDS`] seconds and to the dispatch
//!   deadline minus a safety margin. The handler returns `status: "timeout"`
//!   before the dispatch deadline instead of letting the runtime cut the call.
//! - `write`/`submit` accept at most [`MAX_STDIN_BYTES`]; `submit` sends CR to
//!   a PTY and LF to a pipe; `close` sends PTY EOF (Ctrl-D) or drops the pipe
//!   without signalling the process.
//! - `pty=true` runs a local background command under the util-linux `script`
//!   pseudo-terminal. When no PTY can be allocated the command falls back to
//!   the pipe path and the result carries the oracle's `pty_fallback` reason.
//! - Dropping the last clone of the owning runtime kills its live children and
//!   removes its records, so a one-shot `hermes tools call` runtime cannot
//!   leave an unmanageable process behind. A `persist_on_release` spawn is
//!   exempt: it keeps running and stays addressable by exact id (and by
//!   `list` for the same session key). `terminal` still only spawns when the
//!   dispatch context reports a persistent runtime.
//! - Completion/watch notification delivery needs an async turn-delivery
//!   surface this runtime does not have, so a spawn that requests it succeeds
//!   with the oracle's unsupported-session note (`notify_unsupported`) and
//!   `heartbeat_ignored` for heartbeats. `handoff` is refused with the
//!   oracle's not-a-subagent error because no parent/child ownership context
//!   is modelled. Exported-environment snapshots and retained receipts remain
//!   unimplemented.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema, MAX_TOOL_TIMEOUT,
};
use crate::terminal::local::default_shell_program;
#[cfg(not(windows))]
use crate::terminal::local::shell_args;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Exact model-facing description from the pinned oracle.
const PROCESS_DESCRIPTION: &str = concat!(
    "Poll, wait on, send input to, or kill terminal(background=true) processes. ",
    "Completed results remain retrievable by session_id when resuming their owning conversation ",
    "(up to 7 days, newest 64 results per profile; rolling output tail). ",
    "poll: status + new output. log: full output, paged. wait: block ",
    "until exit or timeout (partial output on timeout). write vs ",
    "submit: submit appends Enter — use it to answer prompts; write ",
    "sends raw bytes, no newline. close: EOF stdin. kill: terminate. ",
    "handoff (subagents only): transfer a running process you started to your parent agent, which then ",
    "receives its completion; `data` = one sentence on its purpose. Subagent-owned processes are otherwise ",
    "killed when the subagent finishes and their notifications never reach the parent."
);

/// Exact model-facing description from the pinned oracle.
const TERMINAL_DESCRIPTION: &str = concat!(
    "Run shell commands on the OS/shell/backend named in your environment section. ",
    "The cwd and env persist between calls: activate a virtualenv or export once. ",
    "Output is truncated, full text saved to a file; never pipe through head/tail just ",
    "to shorten output.\n\nForeground (default) returns when done; to wait a fixed time, ",
    "sleep in the foreground, never a background or polling loop. Health-check background ",
    "servers separately; use process_manage for jobs. Trust the result's \"cwd\" after a cd."
);

/// Oracle foreground timeout default and ceiling (seconds).
const DEFAULT_FOREGROUND_TIMEOUT_SECONDS: u64 = 180;
const FOREGROUND_MAX_TIMEOUT_SECONDS: u64 = 600;
/// The tool supervises its own command deadline, so the dispatch worker gets
/// the oracle's foreground ceiling rather than the generic five-second cap.
const TERMINAL_DISPATCH_TIMEOUT: Duration = Duration::from_secs(FOREGROUND_MAX_TIMEOUT_SECONDS + 5);
/// Model-facing foreground capture window, matching `tools/results.py`
/// (`DEFAULT_MAX_BYTES` 50,000 with a 40/60 head/tail split).
const FOREGROUND_CAPTURE_BYTES: usize = 50_000;
const FOREGROUND_HEAD_BYTES: usize = FOREGROUND_CAPTURE_BYTES * 2 / 5;
const FOREGROUND_TAIL_BYTES: usize = FOREGROUND_CAPTURE_BYTES - FOREGROUND_HEAD_BYTES;
/// How long the supervisor polls a foreground child.
const FOREGROUND_POLL: Duration = Duration::from_millis(5);
/// Time reserved before the dispatch deadline to build and return a timeout
/// result instead of being cut off by the runtime.
const FOREGROUND_DEADLINE_MARGIN: Duration = Duration::from_millis(250);

/// Oracle's silent-background hint, verbatim.
const SILENT_BACKGROUND_HINT: &str = concat!(
    "background=true without notify_on_complete=true means this process runs SILENTLY — you ",
    "will not be told when it exits. If this is a bounded task (test suite, build, CI poller, ",
    "deploy, anything with a defined end), you almost certainly wanted notify_on_complete=true ",
    "so the system pings you on exit. Re-launch with notify_on_complete=true, or call ",
    "process_manage(action='poll') / process_manage(action='wait') yourself to learn the outcome. ",
    "Only ignore this hint for genuine long-lived processes that never exit (servers, watchers, ",
    "daemons)."
);

/// Oracle's unsupported-async-delivery note, verbatim. The candidate has no
/// surface that can inject a new agent turn after this one ends, so a spawn
/// that asks for a completion or watch notification returns this note (and
/// clears `notify_on_complete`) exactly as the oracle does for one-shot,
/// /bg, cron, Kanban, hosted, and stateless sessions.
const ASYNC_UNSUPPORTED_NOTE: &str = concat!(
    "notify_on_complete / watch_patterns are not available in this session — it cannot receive ",
    "an async completion after the turn ends (a one-shot runner such as `hermes -z`, a /bg ",
    "background task, a cron job, a Kanban worker, a hosted agent, or a stateless HTTP endpoint). The process is running in the ",
    "background; block on its result with process_manage(action='wait', session_id=..., timeout=120), ",
    "repeating the wait while it runs, instead of polling."
);

/// Oracle's forced-wait note for a foreground call promoted to background on
/// a session that cannot receive the completion.
const PROMOTED_WAIT_ONLY_NOTE: &str = concat!(
    "Requested foreground timeout {requested}s exceeds the {cap}s cap, so this command was started as a ",
    "tracked background process instead of being refused. Do NOT re-run it. This session cannot receive ",
    "completion notifications: block on it with process_manage(action=\"wait\", session_id=..., timeout=120), ",
    "repeating the wait while it runs, and never spin on action=\"poll\"."
);

/// Oracle's heartbeat-unsupported note, verbatim.
const HEARTBEAT_UNSUPPORTED_NOTE: &str =
    "heartbeat needs notify=true delivery, which this session cannot receive";

/// Oracle's handoff refusal for a caller that is not a live subagent.
const HANDOFF_SUBAGENT_ONLY_ERROR: &str =
    "handoff is only available to a running subagent with a live parent; you are not one.";

/// Oracle action enum, in oracle order.
const PROCESS_ACTIONS: &[&str] = &[
    "list", "poll", "log", "wait", "kill", "write", "submit", "close", "handoff",
];

/// Longest accepted session identifier.
const MAX_SESSION_ID_BYTES: usize = 256;
/// Shortest unique-prefix suffix, mirroring the oracle's `_MIN_PREFIX_CHARS`.
const MIN_PREFIX_CHARS: usize = 4;
/// Longest accepted shell command, in bytes.
const MAX_COMMAND_BYTES: usize = 8 * 1024;
/// Longest accepted stdin payload, in bytes. The dispatch argument cap (16 KiB)
/// is the outer bound; this keeps the handler's own contract explicit.
const MAX_STDIN_BYTES: usize = 8 * 1024;
/// Rolling output tail, matching the oracle's `MAX_OUTPUT_CHARS`.
const MAX_OUTPUT_BYTES: usize = 200_000;
/// `poll` preview size, matching the oracle.
const POLL_PREVIEW_BYTES: usize = 1_000;
/// `wait`/`kill` output snapshot size, matching the oracle.
const SNAPSHOT_BYTES: usize = 2_000;
/// Maximum log lines returned by one `log` call.
const MAX_LOG_LINES: usize = 2_000;
/// Maximum bytes of log text returned by one `log` call.
const MAX_LOG_BYTES: usize = 16_000;
/// Maximum tracked records, matching the oracle's `MAX_PROCESSES`.
const MAX_TRACKED_PROCESSES: usize = 64;
/// Finished-record retention, matching the oracle's `FINISHED_TTL_SECONDS`.
const FINISHED_TTL: Duration = Duration::from_secs(1_800);
/// Candidate wait cap. The dispatch deadline is five seconds, so four seconds
/// leaves room for the handler to return a `timeout` result instead of being
/// cut off by the runtime.
const MAX_WAIT_SECONDS: u64 = 4;
/// Bound on remembered per-session foreground working directories.
const MAX_CWD_RECORDS: usize = 256;
/// How often the supervisor polls the child for an exit.
const REAP_INTERVAL: Duration = Duration::from_millis(20);
/// Slice used while waiting on the exit condition so cancellation is observed.
const WAIT_SLICE: Duration = Duration::from_millis(25);

/// Opaque owner identity for one `ToolRuntime`. The last runtime clone owns
/// the record set; dropping it kills the live children it spawned.
pub(crate) struct ProcessOwner {
    id: String,
}

impl ProcessOwner {
    pub(crate) fn generate() -> Self {
        Self {
            id: format!("own_{:032x}", rand::random::<u128>()),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for ProcessOwner {
    fn drop(&mut self) {
        reap_owner(&self.id);
        clear_owner_cwds(&self.id);
    }
}

fn lock_mutex<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

struct RegistryState {
    processes: BTreeMap<String, Arc<Process>>,
}

fn registry() -> &'static Mutex<RegistryState> {
    static REGISTRY: OnceLock<Mutex<RegistryState>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        Mutex::new(RegistryState {
            processes: BTreeMap::new(),
        })
    })
}

struct ProcState {
    output: String,
    total_output_bytes: u64,
    exited: bool,
    exit_code: Option<i32>,
    completion_reason: String,
    termination_source: String,
    kill_requested: bool,
    freeze_output: bool,
    exited_at: Option<Instant>,
    exited_at_unix: Option<u64>,
}

struct Process {
    id: String,
    owner: String,
    /// Session that spawned the process, when the dispatch carried one.
    session_key: Option<String>,
    command: String,
    cwd: String,
    pid: u32,
    started_at: Instant,
    started_at_unix: u64,
    child: Mutex<Child>,
    stdin: Mutex<Option<ChildStdin>>,
    state: Mutex<ProcState>,
    changed: Condvar,
    home_dir: Option<PathBuf>,
    /// Opt out of the owner-release kill sweep; see [`reap_owner`].
    persist_on_release: bool,
    /// True when `stdin` feeds a pseudo-terminal (submit sends CR, close EOF).
    pty: bool,
}

impl Process {
    fn append_output(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut state = lock_mutex(&self.state);
        if state.freeze_output {
            return;
        }
        state.total_output_bytes = state.total_output_bytes.saturating_add(text.len() as u64);
        state.output.push_str(text);
        trim_output_tail(&mut state.output);
    }

    fn finish(&self, status: ExitStatus) {
        let mut state = lock_mutex(&self.state);
        if state.exited {
            return;
        }
        let killed = state.kill_requested;
        state.exited = true;
        state.exited_at = Some(Instant::now());
        state.exited_at_unix = Some(unix_now());
        state.completion_reason = if killed { "killed" } else { "exited" }.to_owned();
        state.exit_code = exit_code(status);
        if killed {
            state.termination_source = "process.kill".to_owned();
        }
        drop(state);
        self.changed.notify_all();
        // Releasing the pipe lets a command blocked on stdin observe EOF and
        // keeps the descriptor from outliving the process record.
        let _ = lock_mutex(&self.stdin).take();
    }

    fn finish_lost(&self) {
        let mut state = lock_mutex(&self.state);
        if state.exited {
            return;
        }
        state.exited = true;
        state.exited_at = Some(Instant::now());
        state.exited_at_unix = Some(unix_now());
        state.completion_reason = "lost".to_owned();
        state.exit_code = Some(-1);
        drop(state);
        self.changed.notify_all();
        let _ = lock_mutex(&self.stdin).take();
    }
}

/// Terminate the child and every descendant the shell wrapper spawned.
///
/// Unix children are already in their own process group (`process_group(0)`),
/// so the group is killed before the direct handle. Windows has no group to
/// signal through `Child::kill`; `taskkill /F /T /PID` walks the live
/// parent/child tree from the wrapper PID first (while the wrapper is still
/// alive) so grandchildren are not orphaned, then the handle kill is a safety
/// net.
#[cfg(not(windows))]
fn terminate_child(child: &mut Child) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        if let Ok(raw) = i32::try_from(child.id()) {
            if let Some(pid) = Pid::from_raw(raw) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
        }
    }
    child.kill()
}

#[cfg(windows)]
fn terminate_child(child: &mut Child) -> std::io::Result<()> {
    // Do not run taskkill against a PID that has already exited and may have
    // been reused; the supervisor reaps the child handle itself.
    if let Ok(Some(_)) = child.try_wait() {
        return Ok(());
    }
    let pid = child.id();
    // Invoke taskkill directly with argv (no shell wrapper, so nothing is
    // re-parsed or needs quoting). The documented tree-kill form is
    // `/F /T /PID <decimal pid>`.
    let tree = crate::util::hidden_command("taskkill")
        .args(["/F", "/T", "/PID", &pid.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    match tree {
        Ok(status) if status.success() => {
            let _ = child.kill();
            Ok(())
        }
        Ok(status) if status.code() == Some(128) => {
            // 128 is taskkill's "no running instance with that PID": the
            // wrapper exited between `try_wait` and taskkill (the supervisor
            // may not have reaped the handle yet). Confirm the child handle
            // actually signalled before treating the tree as terminated.
            let deadline = Instant::now() + Duration::from_millis(200);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return Ok(()),
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(None) => {
                        return Err(std::io::Error::other(format!(
                            "taskkill /F /T /PID {pid} exited with {status} but the owned child is still running"
                        )));
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        Ok(status) => child.kill().and_then(|()| {
            Err(std::io::Error::other(format!(
                "taskkill /F /T /PID {pid} exited with {status}"
            )))
        }),
        Err(error) => child.kill().and_then(|()| {
            Err(std::io::Error::other(format!(
                "taskkill /F /T /PID {pid} could not be started: {error}"
            )))
        }),
    }
}

fn terminate_process(process: &Process) -> std::io::Result<()> {
    let mut child = lock_mutex(&process.child);
    terminate_child(&mut child)
}

fn trim_output_tail(output: &mut String) {
    if output.len() <= MAX_OUTPUT_BYTES {
        return;
    }
    let mut cut = output.len() - MAX_OUTPUT_BYTES;
    while cut < output.len() && !output.is_char_boundary(cut) {
        cut += 1;
    }
    output.drain(..cut);
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn exit_code(status: ExitStatus) -> Option<i32> {
    if let Some(code) = status.code() {
        return Some(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal().map(|signal| -signal)
    }
    #[cfg(not(unix))]
    {
        Some(-1)
    }
}

fn wait_changed<'a>(
    process: &'a Process,
    guard: MutexGuard<'a, ProcState>,
    timeout: Duration,
) -> MutexGuard<'a, ProcState> {
    match process.changed.wait_timeout(guard, timeout) {
        Ok((guard, _)) => guard,
        Err(poisoned) => poisoned.into_inner().0,
    }
}

fn tail_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut start = text.len() - limit;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

fn bound_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = text[..end].to_owned();
    bounded.push_str("... [truncated]");
    bounded
}

#[allow(clippy::while_let_on_iterator)] // the OSC arm peeks one character ahead
fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(character) = chars.next() {
        if character != '\x1b' {
            output.push(character);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                // CSI: parameters/intermediates until a final byte in @..~.
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                // OSC: terminated by BEL or ST (ESC \).
                while let Some(next) = chars.next() {
                    if next == '\x07' {
                        break;
                    }
                    if next == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(_) => {
                // Two-character escape.
                chars.next();
            }
            None => {}
        }
    }
    output
}

fn decode_available(pending: &mut Vec<u8>) -> String {
    if pending.is_empty() {
        return String::new();
    }
    match std::str::from_utf8(pending) {
        Ok(text) => {
            let output = text.to_owned();
            pending.clear();
            output
        }
        Err(error) => {
            let valid = error.valid_up_to();
            if valid > 0 {
                let output = String::from_utf8_lossy(&pending[..valid]).into_owned();
                pending.drain(..valid);
                output
            } else if pending.len() >= 4 {
                let output = String::from_utf8_lossy(pending).into_owned();
                pending.clear();
                output
            } else {
                String::new()
            }
        }
    }
}

fn spawn_named<F>(name: String, task: F) -> std::io::Result<()>
where
    F: FnOnce() + Send + 'static,
{
    thread::Builder::new().name(name).spawn(task).map(|_| ())
}

fn spawn_reader(
    process: &Arc<Process>,
    mut stream: impl Read + Send + 'static,
) -> std::io::Result<()> {
    let process = Arc::clone(process);
    let name = format!("hermes-proc-{}-reader", process.id);
    spawn_named(name, move || {
        let mut buffer = [0u8; 8 * 1024];
        let mut pending = Vec::new();
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    pending.extend_from_slice(&buffer[..read]);
                    let text = decode_available(&mut pending);
                    process.append_output(&text);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !pending.is_empty() {
            process.append_output(&String::from_utf8_lossy(&pending));
        }
    })
}

fn spawn_supervisor(process: &Arc<Process>) -> std::io::Result<()> {
    let process = Arc::clone(process);
    let name = format!("hermes-proc-{}-supervisor", process.id);
    spawn_named(name, move || loop {
        thread::sleep(REAP_INTERVAL);
        let status = {
            let mut child = lock_mutex(&process.child);
            child.try_wait()
        };
        match status {
            Ok(Some(status)) => {
                process.finish(status);
                break;
            }
            Ok(None) => {}
            Err(_) => {
                process.finish_lost();
                break;
            }
        }
    })
}

fn create_private_home(id: &str) -> Result<PathBuf, ToolError> {
    let base = std::env::temp_dir();
    for _ in 0..8 {
        let path = base.join(format!("hermes-{id}-{}", rand::random::<u32>()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(ToolError::handler(format!(
                        "could not create the private process home: {error}"
                    )))
                }
            }
        }
        #[cfg(not(unix))]
        {
            match fs::create_dir(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(ToolError::handler(format!(
                        "could not create the private process home: {error}"
                    )))
                }
            }
        }
    }
    Err(ToolError::handler(
        "could not create a private process home after 8 attempts",
    ))
}

fn remove_home(home: &Path) {
    let _ = fs::remove_dir_all(home);
}

fn sanitized_command(home: &Path) -> Command {
    sanitized_program(default_shell_program(cfg!(windows)), home)
}

/// Run command text through the platform shell.
///
/// On Windows Rust's default argv quoting backslash-escapes inner quotes, which
/// `cmd.exe` does not understand; `/S` makes cmd strip the outer wrapping quotes
/// and preserve the command verbatim. `cmd.exe /C` stops at the first line break,
/// so multi-line text is written to a private `.cmd` batch file and invoked there.
fn apply_shell_command(
    command: &mut Command,
    command_text: &str,
    home: &Path,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        if command_text.contains('\r') || command_text.contains('\n') {
            let script = windows_batch_script(command_text);
            let path = write_windows_cmd_file(home, "command.cmd", &script)?;
            command.raw_arg(format!("/D /S /C \"\"{}\"\"", path.display()));
        } else {
            command.raw_arg(format!("/D /S /C \"{command_text}\""));
        }
        Ok(())
    }
    #[cfg(not(windows))]
    {
        let _ = home;
        command.args(shell_args(false, command_text));
        Ok(())
    }
}

#[cfg(windows)]
fn windows_batch_script(script: &str) -> String {
    let normalized = script.replace("\r\n", "\n").replace('\r', "\n");
    format!("@echo off\r\n{}\r\n", normalized.trim_end_matches('\n'))
}

#[cfg(windows)]
fn write_windows_cmd_file(home: &Path, name: &str, script: &str) -> std::io::Result<PathBuf> {
    let path = home.join(name);
    fs::write(&path, script)?;
    Ok(path)
}

fn sanitized_program(program: &str, home: &Path) -> Command {
    let mut command = Command::new(program);
    command.env_clear();
    let path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            if cfg!(windows) {
                r"C:\Windows\System32;C:\Windows".into()
            } else {
                "/usr/local/bin:/usr/bin:/bin".into()
            }
        });
    command.env("PATH", path);
    command.env("HOME", home);
    command.env("TMPDIR", home);
    #[cfg(windows)]
    {
        command.env("USERPROFILE", home);
        command.env("TEMP", home);
        command.env("TMP", home);
        // These are OS-required process environment entries, not profile
        // credentials: cmd.exe and Windows PowerShell fail to start or resolve
        // executables without them after env_clear().
        let system_root = std::env::var_os("SystemRoot")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| r"C:\Windows".into());
        let comspec = std::env::var_os("COMSPEC")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| {
                let mut path = PathBuf::from(system_root.as_os_str());
                path.push("System32");
                path.push("cmd.exe");
                path.into_os_string()
            });
        let path_ext = std::env::var_os("PATHEXT")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD;.VBS;.VBE;.JS;.JSE;.WSF;.WSH;.MSC".into());
        let system_drive = std::env::var_os("SystemDrive")
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| "C:".into());
        command.env("SystemRoot", &system_root);
        command.env("WINDIR", &system_root);
        command.env("COMSPEC", comspec);
        command.env("PATHEXT", path_ext);
        command.env("SystemDrive", system_drive);
    }
    for key in [
        "LANG", "LC_ALL", "LC_CTYPE", "TERM", "USER", "LOGNAME", "SHELL",
    ] {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    command.env("PYTHONUNBUFFERED", "1");
    command
}

/// Match the oracle's `os.path.isabs` semantics: on Windows a drive-rooted
/// path such as `/tmp/x` is absolute even without a drive prefix, while
/// `Path::is_absolute` requires one.
fn is_absolute_workdir(path: &Path) -> bool {
    path.is_absolute() || (cfg!(windows) && path.has_root())
}

fn resolve_workdir(context: &ToolContext, workdir: Option<&str>) -> Result<PathBuf, ToolError> {
    let candidate = match workdir {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !is_absolute_workdir(&path) {
                return Err(ToolError::invalid_argument(
                    "workdir must be an absolute path",
                ));
            }
            path
        }
        Some(_) => {
            return Err(ToolError::invalid_argument(
                "workdir must not be empty when supplied",
            ))
        }
        None => match std::env::current_dir() {
            Ok(path) => path,
            Err(_) => context
                .profile_home()
                .map(|home| home.home.clone())
                .unwrap_or_else(|| {
                    if cfg!(windows) {
                        std::env::var_os("USERPROFILE")
                            .map(PathBuf::from)
                            .unwrap_or_else(|| PathBuf::from(r"C:\"))
                    } else {
                        PathBuf::from("/")
                    }
                }),
        },
    };
    let canonical = fs::canonicalize(&candidate).map_err(|_| {
        ToolError::invalid_argument(format!("workdir {candidate:?} does not exist"))
    })?;
    if !canonical.is_dir() {
        return Err(ToolError::invalid_argument(format!(
            "workdir {canonical:?} is not a directory"
        )));
    }
    Ok(canonical)
}

fn generate_process_id() -> String {
    format!("proc_{:016x}", rand::random::<u64>())
}

struct SpawnedProcess {
    id: String,
    pid: u32,
    pty_fallback: Option<String>,
}

#[derive(Clone, Copy, Default)]
struct SpawnOptions {
    pty: bool,
    persist_on_release: bool,
}

fn pipe_command(home: &Path, command_text: &str, cwd: &Path) -> Result<Command, ToolError> {
    let mut command = sanitized_command(home);
    apply_shell_command(&mut command, command_text, home).map_err(|error| {
        ToolError::handler(format!(
            "could not prepare the background command script: {error}"
        ))
    })?;
    command
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    Ok(command)
}

/// Spawn under util-linux `script`, which allocates a real pseudo-terminal:
/// `-q` keeps the banner off stdout, `-e` returns the child's exit code, `-f`
/// flushes each write, and `/dev/null` discards the typescript file. Anything
/// the PTY cannot provide (no `script`, another platform) is reported as the
/// oracle's `pty_fallback` reason so the caller can fall back to pipes.
fn pty_command(home: &Path, command_text: &str, cwd: &Path) -> Result<Child, String> {
    #[cfg(target_os = "linux")]
    {
        let mut command = sanitized_program("script", home);
        command
            .env("SHELL", "/bin/sh")
            .env("GIT_PAGER", "cat")
            .env("PAGER", "cat");
        if std::env::var_os("TERM").is_none() {
            command.env("TERM", "xterm-256color");
        }
        command
            .arg("-qefc")
            .arg(command_text)
            .arg("/dev/null")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0);
        return command
            .spawn()
            .map_err(|error| format!("the PTY spawn failed ({error})"));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (home, command_text, cwd);
        Err("the PTY library (ptyprocess/pywinpty) is not installed".to_owned())
    }
}

fn spawn_background(
    context: &ToolContext,
    command_text: &str,
    workdir: Option<&str>,
    options: SpawnOptions,
) -> Result<SpawnedProcess, ToolError> {
    context.check()?;
    if command_text.trim().is_empty() {
        return Err(ToolError::invalid_argument("command must not be empty"));
    }
    if command_text.len() > MAX_COMMAND_BYTES {
        return Err(ToolError::new(
            ToolErrorCode::ArgumentLimit,
            format!("command exceeds the {MAX_COMMAND_BYTES} byte limit"),
        ));
    }
    let cwd = resolve_workdir(context, workdir)?;
    let id = {
        let mut state = lock_mutex(registry());
        prune_locked(&mut state);
        if state.processes.len() >= MAX_TRACKED_PROCESSES {
            return Err(ToolError::handler(format!(
                "process registry is full ({MAX_TRACKED_PROCESSES} tracked records); kill or wait for a finished process first"
            )));
        }
        loop {
            let id = generate_process_id();
            if !state.processes.contains_key(&id) {
                break id;
            }
        }
    };
    let home = create_private_home(&id)?;
    let mut pty_fallback = None;
    let mut pty_child = None;
    if options.pty {
        match pty_command(&home, command_text, &cwd) {
            Ok(child) => pty_child = Some(child),
            Err(reason) => pty_fallback = Some(reason),
        }
    }
    let mut child = match pty_child {
        Some(child) => child,
        None => {
            let mut command = match pipe_command(&home, command_text, &cwd) {
                Ok(command) => command,
                Err(error) => {
                    remove_home(&home);
                    return Err(error);
                }
            };
            match command.spawn() {
                Ok(child) => child,
                Err(error) => {
                    remove_home(&home);
                    return Err(ToolError::handler(format!(
                        "could not start background process: {error}"
                    )));
                }
            }
        }
    };
    let pty = options.pty && pty_fallback.is_none();
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = child.stdin.take();
    let process = Arc::new(Process {
        id: id.clone(),
        owner: context.owner_id().to_owned(),
        session_key: context.session_key().map(str::to_owned),
        command: command_text.to_owned(),
        cwd: cwd.to_string_lossy().into_owned(),
        pid,
        started_at: Instant::now(),
        started_at_unix: unix_now(),
        child: Mutex::new(child),
        stdin: Mutex::new(stdin),
        state: Mutex::new(ProcState {
            output: String::new(),
            total_output_bytes: 0,
            exited: false,
            exit_code: None,
            completion_reason: "exited".to_owned(),
            termination_source: String::new(),
            kill_requested: false,
            freeze_output: false,
            exited_at: None,
            exited_at_unix: None,
        }),
        changed: Condvar::new(),
        home_dir: Some(home.clone()),
        persist_on_release: options.persist_on_release,
        pty,
    });
    {
        let mut state = lock_mutex(registry());
        prune_locked(&mut state);
        if state.processes.len() >= MAX_TRACKED_PROCESSES || state.processes.contains_key(&id) {
            drop(state);
            let _ = terminate_process(&process);
            remove_home(&home);
            return Err(ToolError::handler(format!(
                "process registry is full ({MAX_TRACKED_PROCESSES} tracked records) or the generated id collided; kill or wait for a finished process first"
            )));
        }
        state.processes.insert(id.clone(), Arc::clone(&process));
    }
    let mut supervision_error = spawn_supervisor(&process).err();
    if supervision_error.is_none() {
        if let Some(stdout) = stdout {
            supervision_error = spawn_reader(&process, stdout).err();
        }
    }
    if supervision_error.is_none() {
        if let Some(stderr) = stderr {
            supervision_error = spawn_reader(&process, stderr).err();
        }
    }
    if let Some(error) = supervision_error {
        let _ = lock_mutex(registry()).processes.remove(&id);
        let _ = terminate_process(&process);
        remove_home(&home);
        return Err(ToolError::handler(format!(
            "could not start process supervision: {error}"
        )));
    }
    Ok(SpawnedProcess {
        id,
        pid,
        pty_fallback,
    })
}

fn prune_locked(state: &mut RegistryState) {
    let now = Instant::now();
    let expired = state
        .processes
        .iter()
        .filter_map(|(id, process)| {
            let process_state = lock_mutex(&process.state);
            let exited_at = process_state.exited_at?;
            (process_state.exited && now.duration_since(exited_at) >= FINISHED_TTL)
                .then(|| id.clone())
        })
        .collect::<Vec<_>>();
    for id in expired {
        remove_locked(state, &id);
    }
    if state.processes.len() < MAX_TRACKED_PROCESSES {
        return;
    }
    let mut finished = state
        .processes
        .iter()
        .filter_map(|(id, process)| {
            let process_state = lock_mutex(&process.state);
            if process_state.exited {
                process_state.exited_at.map(|at| (id.clone(), at))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    finished.sort_by_key(|(_, at)| *at);
    for (id, _) in finished {
        if state.processes.len() < MAX_TRACKED_PROCESSES {
            break;
        }
        remove_locked(state, &id);
    }
}

fn remove_locked(state: &mut RegistryState, id: &str) {
    if let Some(process) = state.processes.remove(id) {
        if let Some(home) = &process.home_dir {
            remove_home(home);
        }
    }
}

fn reap_owner(owner: &str) {
    let processes = {
        let mut state = lock_mutex(registry());
        let ids = state
            .processes
            .iter()
            .filter(|(_, process)| process.owner == owner && !process.persist_on_release)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        ids.into_iter()
            .filter_map(|id| state.processes.remove(&id))
            .collect::<Vec<_>>()
    };
    for process in &processes {
        let mut process_state = lock_mutex(&process.state);
        if !process_state.exited {
            process_state.kill_requested = true;
            process_state.freeze_output = true;
            drop(process_state);
            let _ = terminate_process(process);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    for process in &processes {
        let mut process_state = lock_mutex(&process.state);
        while !process_state.exited && Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            process_state = wait_changed(process, process_state, remaining.min(WAIT_SLICE));
        }
    }
    for process in &processes {
        if let Some(home) = &process.home_dir {
            remove_home(home);
        }
    }
}

fn resolve_process(owner: &str, session_id: &str) -> Option<Arc<Process>> {
    let mut state = lock_mutex(registry());
    prune_locked(&mut state);
    let query = if session_id.starts_with("proc_") {
        session_id.to_owned()
    } else {
        format!("proc_{session_id}")
    };
    // A `persist_on_release` process deliberately outlives its spawning runtime,
    // so an exact id remains addressable from a later runtime. Prefixes do not:
    // they stay owner-scoped, and an id owned by another runtime is otherwise
    // indistinguishable from a missing one.
    if let Some(process) = state.processes.get(&query) {
        return (process.owner == owner || process.persist_on_release).then(|| Arc::clone(process));
    }
    if query.len().saturating_sub("proc_".len()) < MIN_PREFIX_CHARS {
        return None;
    }
    let mut matches = state
        .processes
        .values()
        .filter(|process| process.owner == owner && process.id.starts_with(&query));
    let first = matches.next()?;
    if matches.next().is_some() {
        return None;
    }
    Some(Arc::clone(first))
}

fn not_found(session_id: &str) -> Value {
    json!({
        "status": "not_found",
        "error": format!("No process with ID {session_id}"),
    })
}

fn exit_fields(process_state: &ProcState) -> Value {
    json!({
        "exit_code": process_state.exit_code,
        "completion_reason": process_state.completion_reason,
        "termination_source": process_state.termination_source,
    })
}

fn exit_snapshot(process: &Process, process_state: &ProcState, status: &str) -> Value {
    let output = tail_bytes(&process_state.output, SNAPSHOT_BYTES);
    let cut = process_state
        .total_output_bytes
        .saturating_sub(output.len() as u64);
    let mut result = json!({
        "status": status,
        "session_id": process.id,
        "command": bound_bytes(&process.command, 200),
        "output": output,
    });
    if let Some(object) = result.as_object_mut() {
        if let Some(fields) = exit_fields(process_state).as_object() {
            for (key, value) in fields {
                object.insert(key.clone(), value.clone());
            }
        }
        if cut > 0 {
            object.insert("output_cut".to_owned(), json!(cut));
        }
    }
    result
}

fn status_head(process: &Process, process_state: &ProcState) -> Value {
    json!({
        "session_id": process.id,
        "command": bound_bytes(&process.command, 200),
        "status": if process_state.exited { "exited" } else { "running" },
        "pid": process.pid,
    })
}

fn poll_process(process: &Process) -> Value {
    let process_state = lock_mutex(&process.state);
    let mut result = status_head(process, &process_state);
    if let Some(object) = result.as_object_mut() {
        object.insert(
            "uptime_seconds".to_owned(),
            json!(process.started_at.elapsed().as_secs()),
        );
        object.insert(
            "output_preview".to_owned(),
            json!(tail_bytes(&process_state.output, POLL_PREVIEW_BYTES)),
        );
        if process_state.exited {
            if let Some(fields) = exit_fields(&process_state).as_object() {
                for (key, value) in fields {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
    }
    result
}

fn log_process(process: &Process, offset: Option<i64>, limit: i64) -> Result<Value, ToolError> {
    if limit <= 0 {
        return Err(ToolError::invalid_argument("limit must be positive"));
    }
    let limit = (limit as usize).min(MAX_LOG_LINES);
    let offset = match offset {
        Some(value) if value < 0 => {
            return Err(ToolError::invalid_argument("offset must not be negative"))
        }
        Some(value) => Some(value as usize),
        None => None,
    };
    let process_state = lock_mutex(&process.state);
    let stripped = strip_ansi(&process_state.output);
    let lines = stripped.lines().collect::<Vec<_>>();
    let total_lines = lines.len();
    let selected = match offset {
        None => {
            let start = total_lines.saturating_sub(limit);
            &lines[start..]
        }
        Some(offset) => {
            let start = offset.min(total_lines);
            let end = start.saturating_add(limit).min(total_lines);
            &lines[start..end]
        }
    };
    let mut output = selected.join("\n");
    let mut truncated = false;
    if output.len() > MAX_LOG_BYTES {
        output = bound_bytes(&output, MAX_LOG_BYTES);
        truncated = true;
    }
    let mut result = status_head(process, &process_state);
    if let Some(object) = result.as_object_mut() {
        object.insert("output".to_owned(), json!(output));
        object.insert("total_lines".to_owned(), json!(total_lines));
        object.insert(
            "showing".to_owned(),
            json!(format!("{} lines", selected.len())),
        );
        if truncated {
            object.insert("truncated".to_owned(), json!(true));
        }
        if process_state.exited {
            if let Some(fields) = exit_fields(&process_state).as_object() {
                for (key, value) in fields {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
    }
    Ok(result)
}

fn wait_process(
    process: &Process,
    context: &ToolContext,
    requested: Option<i64>,
) -> Result<Value, ToolError> {
    if matches!(requested, Some(timeout) if timeout <= 0) {
        return Err(ToolError::invalid_argument("timeout must be positive"));
    }
    let requested_seconds = requested.unwrap_or(MAX_WAIT_SECONDS as i64);
    let clamped = requested_seconds > MAX_WAIT_SECONDS as i64;
    let requested_window =
        Duration::from_secs(requested_seconds.min(MAX_WAIT_SECONDS as i64).max(1) as u64);
    let deadline_limited = context
        .remaining()
        .saturating_sub(Duration::from_millis(100));
    let budget = requested_window.min(deadline_limited);
    let started = Instant::now();
    let mut process_state = lock_mutex(&process.state);
    loop {
        if process_state.exited {
            return Ok(exit_snapshot(process, &process_state, "exited"));
        }
        let elapsed = started.elapsed();
        if elapsed >= budget {
            break;
        }
        context.check()?;
        let remaining = budget.saturating_sub(elapsed);
        process_state = wait_changed(process, process_state, remaining.min(WAIT_SLICE));
    }
    let output = tail_bytes(&process_state.output, SNAPSHOT_BYTES);
    let cut = process_state
        .total_output_bytes
        .saturating_sub(output.len() as u64);
    let mut result = json!({
        "status": "timeout",
        "session_id": process.id,
        "command": bound_bytes(&process.command, 200),
        "output": output,
        "process_running": true,
    });
    if let Some(object) = result.as_object_mut() {
        if cut > 0 {
            object.insert("output_cut".to_owned(), json!(cut));
        }
        let mut notes = Vec::new();
        if clamped {
            notes.push(format!(
                "Requested wait of {requested_seconds}s was clamped to the candidate limit of {MAX_WAIT_SECONDS}s."
            ));
        }
        if budget < requested_window {
            notes.push(format!(
                "The dispatch deadline limited this call to {} ms.",
                budget.as_millis()
            ));
        }
        notes.push(
            "The process is still running. This is not an error; poll again later or kill it when done."
                .to_owned(),
        );
        object.insert("timeout_note".to_owned(), json!(notes.join(" ")));
    }
    drop(process_state);
    Ok(result)
}

fn write_stdin(process: &Process, data: &str) -> Value {
    {
        let process_state = lock_mutex(&process.state);
        if process_state.exited {
            return already_exited(process, &process_state);
        }
    }
    let mut guard = lock_mutex(&process.stdin);
    let Some(stdin) = guard.as_mut() else {
        return json!({
            "status": "error",
            "error": "stdin is closed; it was closed with process_manage(action='close')",
        });
    };
    match stdin
        .write_all(data.as_bytes())
        .and_then(|()| stdin.flush())
    {
        Ok(()) => json!({"status": "ok", "bytes_written": data.len()}),
        Err(error) => {
            drop(guard);
            let process_state = lock_mutex(&process.state);
            if process_state.exited {
                already_exited(process, &process_state)
            } else {
                json!({
                    "status": "error",
                    "error": format!("could not write to stdin: {error}"),
                })
            }
        }
    }
}

fn submit_stdin(process: &Process, data: &str) -> Value {
    let mut payload = String::with_capacity(data.len() + 1);
    payload.push_str(data);
    // A PTY's Enter is the CR a keyboard sends; pipes keep LF.
    payload.push(if process.pty { '\r' } else { '\n' });
    write_stdin(process, &payload)
}

fn close_stdin(process: &Process) -> Value {
    {
        let process_state = lock_mutex(&process.state);
        if process_state.exited {
            return already_exited(process, &process_state);
        }
    }
    if !process.pty {
        let _ = lock_mutex(&process.stdin).take();
        return json!({"status": "ok", "message": "stdin closed"});
    }
    let mut guard = lock_mutex(&process.stdin);
    let Some(stdin) = guard.as_mut() else {
        return json!({"status": "ok", "message": "stdin closed"});
    };
    // Ctrl-D at the start of a line is EOF; after a partial line it only
    // flushes that line, so two bytes cover both states. They go to the PTY
    // in one write so a reader that exits on the first cannot turn the second
    // into an error for an already-successful close.
    match stdin.write_all(&[0x04, 0x04]).and_then(|()| stdin.flush()) {
        Ok(()) => json!({"status": "ok", "message": "stdin closed"}),
        Err(error) => {
            drop(guard);
            let process_state = lock_mutex(&process.state);
            if process_state.exited {
                already_exited(process, &process_state)
            } else {
                json!({
                    "status": "error",
                    "error": format!("could not close stdin: {error}"),
                })
            }
        }
    }
}

fn already_exited(process: &Process, _process_state: &ProcState) -> Value {
    json!({
        "status": "already_exited",
        "error": format!(
            "Process {} has already exited; stdin is no longer available",
            process.id
        ),
    })
}

fn kill_process(process: &Process, context: &ToolContext) -> Result<Value, ToolError> {
    {
        let process_state = lock_mutex(&process.state);
        if process_state.exited {
            return Ok(exit_snapshot(process, &process_state, "already_exited"));
        }
    }
    {
        let mut process_state = lock_mutex(&process.state);
        if process_state.exited {
            return Ok(exit_snapshot(process, &process_state, "already_exited"));
        }
        process_state.kill_requested = true;
        process_state.freeze_output = true;
    }
    let kill_error = terminate_process(process).err();
    if let Some(error) = kill_error {
        let process_state = lock_mutex(&process.state);
        if !process_state.exited {
            return Ok(json!({
                "status": "error",
                "error": format!("could not kill the owned child: {error}"),
                "session_id": process.id,
                "process_running": true,
            }));
        }
    }
    let deadline = Instant::now()
        + Duration::from_secs(2).min(
            context
                .remaining()
                .saturating_sub(Duration::from_millis(50)),
        );
    let mut process_state = lock_mutex(&process.state);
    loop {
        if process_state.exited {
            return Ok(exit_snapshot(process, &process_state, "killed"));
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(json!({
                "status": "error",
                "error": "kill signal was sent but the child did not exit within the bounded window",
                "session_id": process.id,
                "process_running": true,
            }));
        }
        context.check()?;
        let remaining = deadline.saturating_duration_since(now);
        process_state = wait_changed(process, process_state, remaining.min(WAIT_SLICE));
    }
}

fn list_owned(owner: &str, session: Option<&str>) -> Vec<Value> {
    let processes = {
        let mut state = lock_mutex(registry());
        prune_locked(&mut state);
        state
            .processes
            .values()
            .filter(|process| {
                process.owner == owner
                    || (process.persist_on_release
                        && session.is_some()
                        && process.session_key.as_deref() == session)
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    processes
        .iter()
        .map(|process| {
            let process_state = lock_mutex(&process.state);
            let mut entry = json!({
                "session_id": process.id,
                "command": bound_bytes(&process.command, 120),
                "cwd": bound_bytes(&process.cwd, 300),
                "pid": process.pid,
                "started_at": process.started_at_unix,
                "uptime_seconds": process.started_at.elapsed().as_secs(),
                "status": if process_state.exited { "exited" } else { "running" },
                "output_preview": tail_bytes(&process_state.output, 200),
            });
            if let Some(object) = entry.as_object_mut() {
                if process.persist_on_release {
                    object.insert("persist_on_release".to_owned(), json!(true));
                }
                if process_state.exited {
                    object.insert("exit_code".to_owned(), json!(process_state.exit_code));
                    object.insert("exited_at".to_owned(), json!(process_state.exited_at_unix));
                    object.insert(
                        "completion_reason".to_owned(),
                        json!(process_state.completion_reason),
                    );
                }
            }
            entry
        })
        .collect()
}

fn process_schema() -> ToolSchema {
    ToolSchema::new()
        .property("action", PropertySchema::plain_string_enum(PROCESS_ACTIONS))
        .property_documented(
            "session_id",
            PropertySchema::plain_string(),
            "From terminal background output; any unique prefix works ('4dae' for proc_4dae56ca81f6). Required except for 'list'.",
        )
        .property_documented(
            "data",
            PropertySchema::plain_string(),
            "Stdin text for write/submit; purpose sentence for handoff.",
        )
        .property_documented(
            "timeout",
            PropertySchema::integer_at_least(1),
            "Max seconds for 'wait'.",
        )
        .property_documented(
            "offset",
            PropertySchema::integer_unbounded(),
            "Log line offset (default: last 200).",
        )
        .property_documented(
            "acknowledge",
            PropertySchema::boolean(),
            "'poll' on an exited process: you handled its result, so skip its notify_on_complete turn.",
        )
        .property_documented(
            "limit",
            PropertySchema::integer_at_least(1),
            "Max log lines.",
        )
        .require("action")
}

fn terminal_schema() -> ToolSchema {
    ToolSchema::new()
        .property("command", PropertySchema::plain_string())
        .property_default(
            "background",
            PropertySchema::boolean(),
            "Only for commands that must keep running after this call returns; returns a session_id.",
            json!(false),
        )
        .property_documented(
            "timeout",
            PropertySchema::integer_at_least(1),
            "Max seconds (default 180, foreground max 600). Finishing early returns at once, so set it generously. Above 600s the command runs as a tracked background process with notify_on_complete=true (the result says so; do not re-run it).",
        )
        .property_documented(
            "workdir",
            PropertySchema::plain_string(),
            "Absolute working directory for this command only.",
        )
        .property_default(
            "pty",
            PropertySchema::boolean(),
            "With background=true: pseudo-terminal for interactive CLIs (REPLs, coding agents); drive it with process_manage write/submit. Local backend only.",
            json!(false),
        )
        .property_default(
            "notify",
            PropertySchema::boolean_or_string_array(16, 128),
            "With background=true. true: one notification on exit; use it for anything that ends (builds, tests, deploys), or the job runs silently. ['pattern', ...]: notify when a line matches, only for one-shot readiness on processes that never exit; rate-limited. Omit for servers/daemons.",
            json!(false),
        )
        .property_default(
            "heartbeat",
            PropertySchema::integer_at_least(0),
            "With background=true: also notify every N seconds (min 60) with new output; quiet ticks are skipped. For bounded jobs you must react to mid-run, never servers. Implies notify=true; 0 = off.",
            json!(0),
        )
        .property_default(
            "persist_on_release",
            PropertySchema::boolean(),
            "With background=true: survive session end, /new, compression and other cleanup (not host exit). Only for jobs the user explicitly wants to outlive the conversation.",
            json!(false),
        )
        .require("command")
}

/// Register the process_manage lane. The handler shares the process-local
/// registry with [`register_terminal_tool`].
pub(super) fn register_process_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register_with_timeout(
        "process_manage",
        PROCESS_DESCRIPTION,
        process_schema(),
        &[Scope::Local],
        process_handler,
        Some(MAX_TOOL_TIMEOUT),
    )
}

/// Register `terminal` (foreground execution plus tracked background spawns).
pub(super) fn register_terminal_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register_with_extended_deadline(
        "terminal",
        TERMINAL_DESCRIPTION,
        terminal_schema(),
        &[Scope::Local],
        terminal_handler,
        TERMINAL_DISPATCH_TIMEOUT,
    )
}

fn process_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let action = arguments
        .get("action")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if action == "list" {
        context.check()?;
        return Ok(json!({
            "processes": list_owned(context.owner_id(), context.session_key())
        }));
    }
    let session_id = arguments
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if action == "handoff" {
        // No parent/child ownership context is modelled, so the oracle's
        // first check always wins: handoff is only for a live subagent.
        if session_id.is_empty() {
            return Ok(json!({"error": "session_id is required for handoff"}));
        }
        validate_session_id(session_id)?;
        return Ok(json!({"error": HANDOFF_SUBAGENT_ONLY_ERROR}));
    }
    if session_id.is_empty() {
        return Err(ToolError::invalid_argument(format!(
            "session_id is required for {action}; use the id terminal(background=true) returned"
        )));
    }
    validate_session_id(session_id)?;
    let Some(process) = resolve_process(context.owner_id(), session_id) else {
        return Ok(not_found(session_id));
    };
    context.check()?;
    match action {
        "poll" => Ok(poll_process(&process)),
        "log" => log_process(
            &process,
            arguments.get("offset").and_then(Value::as_i64),
            arguments
                .get("limit")
                .and_then(Value::as_i64)
                .unwrap_or(200),
        ),
        "wait" => wait_process(
            &process,
            context,
            arguments.get("timeout").and_then(Value::as_i64),
        ),
        "kill" => kill_process(&process, context),
        "write" => {
            let data = arguments
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if data.len() > MAX_STDIN_BYTES {
                return Err(ToolError::new(
                    ToolErrorCode::ArgumentLimit,
                    format!("data exceeds the {MAX_STDIN_BYTES} byte stdin limit"),
                ));
            }
            Ok(write_stdin(&process, data))
        }
        "submit" => {
            let data = arguments
                .get("data")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if data.len().saturating_add(1) > MAX_STDIN_BYTES {
                return Err(ToolError::new(
                    ToolErrorCode::ArgumentLimit,
                    format!("data exceeds the {MAX_STDIN_BYTES} byte stdin limit"),
                ));
            }
            Ok(submit_stdin(&process, data))
        }
        "close" => Ok(close_stdin(&process)),
        _ => Err(ToolError::invalid_argument(format!(
            "unsupported process_manage action '{action}'"
        ))),
    }
}

fn terminal_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    let command = arguments
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command.trim().is_empty() {
        return Err(ToolError::invalid_argument("command must not be empty"));
    }
    if command.len() > MAX_COMMAND_BYTES {
        return Err(ToolError::new(
            ToolErrorCode::ArgumentLimit,
            format!("command exceeds the {MAX_COMMAND_BYTES} byte limit"),
        ));
    }
    let background = arguments
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let pty = arguments
        .get("pty")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let heartbeat = arguments
        .get("heartbeat")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let persist_on_release = arguments
        .get("persist_on_release")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let notify = arguments.get("notify");
    let notify_requested = match notify {
        None => false,
        Some(Value::Bool(value)) => *value,
        // The oracle treats an empty pattern list as "no notification".
        Some(Value::Array(patterns)) => !patterns.is_empty(),
        Some(_) => {
            return Ok(json!({
                "error": "notify must be true/false (notify on exit) or a list of strings (notify on output pattern match)."
            }))
        }
    };

    if !background {
        if notify_requested {
            return Ok(json!({
                "error": "notify only applies to background commands (foreground results return directly). Either drop it, or run as terminal(command=..., background=true, notify=...)."
            }));
        }
        if pty {
            return Ok(json!({
                "error": "pty requires background=true (a PTY session is interacted with via process_manage(action='write'/'submit'), which needs a tracked background process). Retry as terminal(command=..., background=true, pty=true)."
            }));
        }
        if persist_on_release {
            return Ok(json!({
                "error": "persist_on_release only applies to background commands (a foreground process is awaited inline and has nothing to persist). Retry as terminal(command=..., background=true, persist_on_release=true)."
            }));
        }
        // A foreground heartbeat carries no execution meaning; normalize it
        // away rather than refusing a call whose command is otherwise valid.
        let requested = arguments
            .get("timeout")
            .and_then(Value::as_i64)
            .filter(|seconds| *seconds > 0)
            .map(|seconds| seconds as u64)
            .unwrap_or(DEFAULT_FOREGROUND_TIMEOUT_SECONDS);
        let workdir = arguments.get("workdir").and_then(Value::as_str);
        if requested > FOREGROUND_MAX_TIMEOUT_SECONDS {
            if !context.background_processes_allowed() {
                return Err(ToolError::new(
                    ToolErrorCode::ProviderUnavailable,
                    format!(
                        "timeout {requested}s exceeds the {FOREGROUND_MAX_TIMEOUT_SECONDS}s foreground maximum, and this one-call CLI runtime cannot own the promoted background process; use a shorter timeout or `hermes chat --tools`"
                    ),
                ));
            }
            let spawned = spawn_background(context, command, workdir, SpawnOptions::default())?;
            return Ok(json!({
                "output": "Background process started",
                "session_id": spawned.id,
                "pid": spawned.pid,
                "exit_code": 0,
                "error": null,
                "notify_on_complete": false,
                "notify_unsupported": ASYNC_UNSUPPORTED_NOTE,
                "promoted_from_foreground": PROMOTED_WAIT_ONLY_NOTE
                    .replace("{requested}", &requested.to_string())
                    .replace("{cap}", &FOREGROUND_MAX_TIMEOUT_SECONDS.to_string()),
            }));
        }
        return run_foreground(context, command, requested, workdir);
    }

    if !context.background_processes_allowed() {
        return Err(ToolError::new(
            ToolErrorCode::ProviderUnavailable,
            "terminal background processes require a persistent agent runtime; this one-call CLI runtime is torn down when the call returns. Use `hermes chat --tools` to spawn and manage a background process.",
        ));
    }
    // A heartbeat rides the completion-delivery path, so it implies notify.
    let notify_requested = notify_requested || heartbeat != 0;
    let workdir = arguments.get("workdir").and_then(Value::as_str);
    let spawned = spawn_background(
        context,
        command,
        workdir,
        SpawnOptions {
            pty,
            persist_on_release,
        },
    )?;
    let mut result = json!({
        "output": "Background process started",
        "session_id": spawned.id,
        "pid": spawned.pid,
        "exit_code": 0,
        "error": null,
    });
    if let Some(object) = result.as_object_mut() {
        if persist_on_release {
            object.insert("persist_on_release".to_owned(), json!(true));
        }
        if let Some(reason) = &spawned.pty_fallback {
            object.insert("pty_fallback".to_owned(), json!(reason));
        }
        if notify_requested {
            // This runtime has no surface that can deliver a completion or a
            // watch match after the turn ends; say so in the oracle's words
            // instead of accepting a notification that never arrives.
            object.insert("notify_on_complete".to_owned(), json!(false));
            object.insert(
                "notify_unsupported".to_owned(),
                json!(ASYNC_UNSUPPORTED_NOTE),
            );
        } else {
            object.insert("hint".to_owned(), json!(SILENT_BACKGROUND_HINT));
        }
        if heartbeat != 0 {
            object.insert(
                "heartbeat_ignored".to_owned(),
                json!(HEARTBEAT_UNSUPPORTED_NOTE),
            );
        }
    }
    Ok(result)
}

// ── Foreground execution ────────────────────────────────────────────────────

struct ForegroundCapture {
    head: String,
    tail: String,
    total: u64,
}

impl ForegroundCapture {
    fn new() -> Self {
        Self {
            head: String::new(),
            tail: String::new(),
            total: 0,
        }
    }

    fn push(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        self.total = self.total.saturating_add(text.len() as u64);
        let mut rest = text;
        if self.head.len() < FOREGROUND_HEAD_BYTES {
            let take = (FOREGROUND_HEAD_BYTES - self.head.len()).min(rest.len());
            let mut end = take;
            while end > 0 && !rest.is_char_boundary(end) {
                end -= 1;
            }
            self.head.push_str(&rest[..end]);
            rest = &rest[end..];
        }
        if rest.is_empty() {
            return;
        }
        self.tail.push_str(rest);
        if self.tail.len() > FOREGROUND_TAIL_BYTES {
            let mut cut = self.tail.len() - FOREGROUND_TAIL_BYTES;
            while cut < self.tail.len() && !self.tail.is_char_boundary(cut) {
                cut += 1;
            }
            self.tail.drain(..cut);
        }
    }

    fn is_truncated(&self) -> bool {
        self.total > (self.head.len() + self.tail.len()) as u64
    }

    fn render(&self) -> String {
        if !self.is_truncated() {
            let mut text = self.head.clone();
            text.push_str(&self.tail);
            return text;
        }
        let omitted = self
            .total
            .saturating_sub((self.head.len() + self.tail.len()) as u64);
        format!(
            "{}\n\n... [OUTPUT TRUNCATED - {} chars omitted out of {} total] ...\n\n{}",
            self.head,
            format_count(omitted),
            format_count(self.total),
            self.tail
        )
    }
}

fn format_count(value: u64) -> String {
    let digits = value.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(character);
    }
    grouped
}

fn recorded_cwd(context: &ToolContext) -> Option<PathBuf> {
    let key = cwd_key(context);
    let map = lock_mutex(cwd_store());
    map.get(&key).cloned()
}

fn remember_cwd(context: &ToolContext, path: &Path) {
    if !path.is_dir() {
        return;
    }
    let key = cwd_key(context);
    let mut map = lock_mutex(cwd_store());
    if !map.contains_key(&key) && map.len() >= MAX_CWD_RECORDS {
        if let Some(oldest) = map.keys().next().cloned() {
            map.remove(&oldest);
        }
    }
    map.insert(key, path.to_path_buf());
}

fn cwd_key(context: &ToolContext) -> String {
    format!(
        "{}\u{0}{}",
        context.owner_id(),
        context.session_key().unwrap_or("")
    )
}

fn clear_owner_cwds(owner: &str) {
    let prefix = format!("{owner}\u{0}");
    let mut map = lock_mutex(cwd_store());
    map.retain(|key, _| !key.starts_with(&prefix));
}

fn cwd_store() -> &'static Mutex<BTreeMap<String, PathBuf>> {
    static CWD_STORE: OnceLock<Mutex<BTreeMap<String, PathBuf>>> = OnceLock::new();
    CWD_STORE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn foreground_cwd(
    context: &ToolContext,
    workdir: Option<&str>,
) -> Result<(PathBuf, Option<String>), ToolError> {
    if let Some(value) = workdir {
        if value.is_empty() {
            return Err(ToolError::invalid_argument(
                "workdir must not be empty when supplied",
            ));
        }
        let path = PathBuf::from(value);
        if !is_absolute_workdir(&path) {
            return Err(ToolError::invalid_argument(
                "workdir must be an absolute path",
            ));
        }
        let canonical = fs::canonicalize(&path)
            .map_err(|_| ToolError::invalid_argument(format!("workdir {path:?} does not exist")))?;
        if !canonical.is_dir() {
            return Err(ToolError::invalid_argument(format!(
                "workdir {canonical:?} is not a directory"
            )));
        }
        return Ok((canonical, None));
    }
    let recorded = recorded_cwd(context);
    if let Some(recorded) = recorded.as_ref().filter(|path| path.is_dir()) {
        return Ok((recorded.clone(), None));
    }
    let fallback = std::env::current_dir()
        .ok()
        .filter(|path| path.is_dir())
        .or_else(|| {
            context
                .profile_home()
                .map(|home| home.home.clone())
                .filter(|path| path.is_dir())
        })
        .unwrap_or_else(|| PathBuf::from("/"));
    let note = recorded.and_then(|path| {
        context.session_key().map(|session| {
            format!(
                "Working directory {} recorded for session {session} no longer exists; this command ran in {}.",
                path.display(),
                fallback.display()
            )
        })
    });
    Ok((fallback, note))
}

fn run_foreground(
    context: &ToolContext,
    command_text: &str,
    requested_seconds: u64,
    workdir: Option<&str>,
) -> Result<Value, ToolError> {
    context.check()?;
    let (cwd, cwd_fallback_note) = foreground_cwd(context, workdir)?;
    let remaining = context.remaining();
    if remaining <= FOREGROUND_DEADLINE_MARGIN {
        return Err(ToolError::new(
            ToolErrorCode::Timeout,
            "the dispatch deadline left no room to start the command",
        ));
    }
    let requested = Duration::from_secs(requested_seconds);
    let deadline = Instant::now() + requested.min(remaining - FOREGROUND_DEADLINE_MARGIN);
    let home = create_private_home("fg")?;
    let marker = format!("__HERMES_CWD_{:016x}__", rand::random::<u64>());
    let mut command = sanitized_command(&home);
    #[cfg(windows)]
    let prepared = if command_text.contains('\r') || command_text.contains('\n') {
        let script = format!(
            "{command_text}\r\nset \"__hermes_rc=%ERRORLEVEL%\"\r\necho.\r\necho {marker}%CD%\r\nexit /b %__hermes_rc%"
        );
        apply_shell_command(&mut command, &script, &home)
    } else {
        // Keep single-line commands on the cmd /C command line so
        // command-line FOR variables (`%i`) stay valid. The helper is a batch
        // file so `%ERRORLEVEL%` and `%CD%` expand after the user's command
        // rather than when the whole /C line is parsed.
        let helper = format!(
            "@set \"__hermes_rc=%ERRORLEVEL%\"\r\n@echo.\r\n@echo {marker}%CD%\r\n@exit /b %__hermes_rc%\r\n"
        );
        write_windows_cmd_file(&home, "cwd-marker.cmd", &helper).and_then(|helper_path| {
            let line = format!("{command_text} & call \"{}\"", helper_path.display());
            apply_shell_command(&mut command, &line, &home)
        })
    };
    #[cfg(not(windows))]
    let prepared = {
        let script = format!(
            "{command_text}\n__hermes_rc=$?\nprintf '\\n{marker}%s\\n' \"$PWD\"\nexit $__hermes_rc"
        );
        apply_shell_command(&mut command, &script, &home)
    };
    if let Err(error) = prepared {
        remove_home(&home);
        return Err(ToolError::handler(format!(
            "could not prepare foreground command: {error}"
        )));
    }
    command
        .current_dir(&cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            remove_home(&home);
            return Err(ToolError::handler(format!(
                "could not start foreground command: {error}"
            )));
        }
    };
    let capture = Arc::new(Mutex::new(ForegroundCapture::new()));
    let (done_sender, done_receiver) = std::sync::mpsc::channel::<()>();
    if let Some(stdout) = child.stdout.take() {
        spawn_capture_reader(stdout, Arc::clone(&capture), done_sender.clone());
    } else {
        let _ = done_sender.send(());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_capture_reader(stderr, Arc::clone(&capture), done_sender);
    }
    let mut timed_out = false;
    let status = loop {
        if context.is_cancelled() {
            let _ = terminate_child(&mut child);
            let _ = child.wait();
            remove_home(&home);
            return Err(ToolError::new(
                ToolErrorCode::Cancelled,
                "tool execution was cancelled",
            ));
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                let _ = terminate_child(&mut child);
                let _ = child.wait();
                remove_home(&home);
                return Err(ToolError::handler(format!(
                    "could not supervise foreground command: {error}"
                )));
            }
        }
        if Instant::now() >= deadline {
            let _ = terminate_child(&mut child);
            let status = match child.wait() {
                Ok(status) => status,
                Err(error) => {
                    remove_home(&home);
                    return Err(ToolError::handler(format!(
                        "could not reap the timed-out foreground command: {error}"
                    )));
                }
            };
            timed_out = true;
            break status;
        }
        if let Err(error) = context.interruptible_sleep(FOREGROUND_POLL) {
            let _ = terminate_child(&mut child);
            let _ = child.wait();
            remove_home(&home);
            return Err(error);
        }
    };
    // Give the pipe readers a short chance to drain. A command that left a
    // child holding the pipe (`cmd &`) may keep them alive; detach them and
    // return the output captured so far instead of blocking the tool call.
    let _ = done_receiver.recv_timeout(Duration::from_millis(150));
    let _ = done_receiver.recv_timeout(Duration::from_millis(150));
    let (raw_output, capture_truncated) = {
        let capture = lock_mutex(&capture);
        (capture.render(), capture.is_truncated())
    };
    remove_home(&home);

    let (mut output, observed_cwd) = split_cwd_marker(&raw_output, &marker);
    output = strip_ansi(&output);
    let output = truncate_foreground_output(&output);
    let output = output.trim().to_owned();

    let mut result = Map::new();
    result.insert("output".to_owned(), json!(output));
    if timed_out {
        result.insert("exit_code".to_owned(), json!(124));
        result.insert(
            "error".to_owned(),
            json!(format!(
                "Command timed out after {} seconds",
                requested_seconds
            )),
        );
        result.insert("status".to_owned(), json!("error"));
        if let Some(note) = cwd_fallback_note {
            result.insert("cwd_fallback".to_owned(), json!(note));
        }
        return Ok(Value::Object(result));
    }
    let code = exit_code(status);
    result.insert("exit_code".to_owned(), json!(code));
    result.insert("error".to_owned(), Value::Null);
    if let Some(path) = observed_cwd {
        if workdir.is_none() {
            remember_cwd(context, &path);
        }
        let changed = fs::canonicalize(&path)
            .ok()
            .map(|canonical| canonical != cwd)
            .unwrap_or_else(|| path != cwd);
        if changed {
            result.insert("cwd".to_owned(), json!(path.to_string_lossy().into_owned()));
        }
    }
    if let Some(note) = cwd_fallback_note {
        result.insert("cwd_fallback".to_owned(), json!(note));
    }
    if let Some(note) = interpret_exit_code(command_text, code.unwrap_or_default()) {
        result.insert("exit_code_meaning".to_owned(), json!(note));
    }
    if capture_truncated {
        result.insert(
            "truncation_note".to_owned(),
            json!(format!(
                "Output exceeded the {FOREGROUND_CAPTURE_BYTES}-byte capture window; the head and tail are shown. Full output was not spilled to disk by this runtime lane."
            )),
        );
    }
    Ok(Value::Object(result))
}

fn spawn_capture_reader(
    mut stream: impl Read + Send + 'static,
    capture: Arc<Mutex<ForegroundCapture>>,
    done: std::sync::mpsc::Sender<()>,
) {
    let _ = spawn_named("hermes-terminal-reader".to_owned(), move || {
        let mut buffer = [0u8; 8 * 1024];
        let mut pending = Vec::new();
        loop {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => {
                    pending.extend_from_slice(&buffer[..read]);
                    let text = decode_available(&mut pending);
                    if !text.is_empty() {
                        lock_mutex(&capture).push(&text);
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if !pending.is_empty() {
            lock_mutex(&capture).push(&String::from_utf8_lossy(&pending));
        }
        let _ = done.send(());
    });
}

fn split_cwd_marker(output: &str, marker: &str) -> (String, Option<PathBuf>) {
    let Some(index) = output.rfind(marker) else {
        return (output.to_owned(), None);
    };
    let mut clean = output[..index].to_owned();
    if clean.ends_with('\n') {
        clean.pop();
    }
    let remainder = &output[index + marker.len()..];
    let path = remainder.split('\n').next().unwrap_or("").trim().to_owned();
    let observed = if path.is_empty() {
        None
    } else {
        let candidate = PathBuf::from(&path);
        candidate.is_dir().then_some(candidate)
    };
    (clean, observed)
}

fn truncate_foreground_output(output: &str) -> String {
    if output.len() <= FOREGROUND_CAPTURE_BYTES {
        return output.to_owned();
    }
    let mut head_end = FOREGROUND_HEAD_BYTES;
    while head_end > 0 && !output.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = output.len() - FOREGROUND_TAIL_BYTES;
    while tail_start < output.len() && !output.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    format!(
        "{}\n\n... [OUTPUT TRUNCATED - {} chars omitted out of {} total] ...\n\n{}",
        &output[..head_end],
        format_count((tail_start - head_end) as u64),
        format_count(output.len() as u64),
        &output[tail_start..]
    )
}

fn interpret_exit_code(command: &str, code: i32) -> Option<String> {
    if code == 0 {
        return None;
    }
    let signal = if code < 0 {
        Some(-code)
    } else if code > 128 {
        Some(code - 128)
    } else {
        None
    };
    if let Some(signum) = signal {
        let note = match signum {
            3 => Some("SIGQUIT (quit from keyboard)"),
            4 => Some("SIGILL (illegal instruction — corrupt binary or wrong architecture)"),
            6 => Some("SIGABRT (abort — assertion failure, fatal runtime error, or glibc abort)"),
            7 => Some("SIGBUS (bus error — misaligned or unmapped memory access)"),
            8 => Some("SIGFPE (fatal arithmetic error, e.g. integer division by zero)"),
            9 => Some("SIGKILL — often the kernel OOM killer on memory exhaustion, or an explicit kill -9"),
            11 => Some("SIGSEGV (segmentation fault — the program crashed)"),
            13 => Some("SIGPIPE (wrote to a closed pipe — e.g. output piped to a reader that exited)"),
            15 => Some("SIGTERM (terminated — kill/timeout or shutdown requested it to stop)"),
            24 => Some("SIGXCPU (CPU time limit exceeded)"),
            25 => Some("SIGXFSZ (file size limit exceeded)"),
            _ => None,
        };
        if let Some(note) = note {
            return Some(if code < 0 {
                format!("Command terminated by signal {signum}: {note}")
            } else {
                format!("Exit code {code} usually means the command was terminated by signal {signum}: {note}")
            });
        }
        return Some(if code < 0 {
            format!("Command terminated by signal {signum}")
        } else {
            format!("Exit code {code} usually means the command was terminated by signal {signum}")
        });
    }
    let last_segment = command
        .split(['|', ';'])
        .flat_map(|segment| segment.split("&&"))
        .flat_map(|segment| segment.split("||"))
        .last()
        .unwrap_or(command)
        .trim();
    let base = last_segment
        .split_whitespace()
        .find(|word| !word.contains('=') || word.starts_with('-'))
        .map(|word| word.rsplit('/').next().unwrap_or(word))
        .unwrap_or("");
    let meaning = match base {
        "grep" | "egrep" | "fgrep" | "rg" | "ag" | "ack" if code == 1 => {
            Some("No matches found (not an error)")
        }
        "diff" | "colordiff" if code == 1 => Some("Files differ (expected, not an error)"),
        "test" | "[" if code == 1 => Some("Condition evaluated to false (expected, not an error)"),
        "find" if code == 1 => {
            Some("Some directories were inaccessible (partial results may still be valid)")
        }
        "curl" => match code {
            6 => Some("Could not resolve host"),
            7 => Some("Failed to connect to host"),
            22 => Some("HTTP response code indicated error (e.g. 404, 500)"),
            28 => Some("Operation timed out"),
            _ => None,
        },
        "git" if code == 1 => {
            Some("Non-zero exit (often normal — e.g. 'git diff' returns 1 when files differ)")
        }
        _ => None,
    };
    meaning.map(str::to_owned)
}

fn validate_session_id(session_id: &str) -> Result<(), ToolError> {
    let valid = !session_id.is_empty()
        && session_id.len() <= MAX_SESSION_ID_BYTES
        && session_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'));
    if !valid {
        return Err(ToolError::invalid_argument(
            "session_id must be 1-256 ASCII alphanumeric, '_' or '-' characters",
        ));
    }
    Ok(())
}
