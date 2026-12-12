//! `process_manage` and the bounded `terminal(background=true)` spawner.
//!
//! Ported from the pinned oracle's `tools/process_manage_tool.py`,
//! `tools/terminal_tool_background.py`, and
//! `terminal_backends/process_registry.py` at oracle commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
//!
//! Scope and contract:
//!
//! - The registry is process-local and owned by one `ToolRuntime`. Every
//!   spawned record carries that runtime's opaque owner id; `list` and every
//!   session-scoped action filter on it. An id owned by another runtime is
//!   indistinguishable from a missing one (`not_found`), so a leaked handle is
//!   not a capability and there is no cross-runtime or cross-session control.
//! - Process handles are generated (`proc_` plus 16 random hex digits) and
//!   resolved only against owned records. No action accepts or looks up a host
//!   PID, and `kill` signals exactly the [`std::process::Child`] the registry
//!   spawned (descendants are not controlled).
//! - Each command runs through `/bin/sh -c` in a sanitized environment with a
//!   private `HOME`/`TMPDIR`; no parent secret environment entries are
//!   inherited. The child gets its own process group.
//! - Output is a rolling 200,000-byte tail. Poll previews are 1,000 bytes,
//!   wait/kill snapshots 2,000 bytes, and log pages at most 16,000 bytes /
//!   2,000 lines so a result stays inside the dispatch result cap. ANSI escape
//!   sequences are stripped from logs. The runtime's redaction pipeline runs
//!   over every result after the handler returns.
//! - Finished records stay readable for 30 minutes and the registry holds at
//!   most 64 records. Pruning happens on spawn and on list; a full registry
//!   refuses a new spawn rather than evicting a live process.
//! - `wait` is bounded to [`MAX_WAIT_SECONDS`] seconds and to the dispatch
//!   deadline minus a safety margin. The handler returns `status: "timeout"`
//!   before the dispatch deadline instead of letting the runtime cut the call.
//! - `write`/`submit` accept at most [`MAX_STDIN_BYTES`]; `close` drops the
//!   stdin pipe without signalling the process.
//! - Dropping the last clone of the owning runtime kills its live children and
//!   removes its records, so a one-shot `hermes tools call` runtime cannot
//!   leave an unmanageable process behind. `terminal` therefore only spawns
//!   when the dispatch context reports a persistent runtime.
//! - The oracle's `handoff`, foreground terminal execution, PTY sessions,
//!   completion/watch notifications, and retained receipts are not implemented
//!   here; they are refused explicitly instead of being simulated.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema, MAX_TOOL_TIMEOUT,
};
use serde_json::{json, Value};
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

/// Candidate-accurate description for the background-only terminal spawner.
const TERMINAL_DESCRIPTION: &str = concat!(
    "Run a shell command as a tracked local background process (background=true only). ",
    "Returns a session_id for process_manage poll/log/wait/kill/write/submit/close. ",
    "Commands run through /bin/sh -c in a sanitized environment with a private HOME. ",
    "Foreground execution, PTY sessions, completion notifications, and persist_on_release ",
    "are not implemented in this runtime lane and are refused explicitly."
);

/// Oracle action enum, in oracle order.
const PROCESS_ACTIONS: &[&str] = &[
    "list", "poll", "log", "wait", "kill", "write", "submit", "close", "handoff",
];

/// Actions this lane implements for a self-owned process.
const IMPLEMENTED_ACTIONS: &[&str] = &[
    "list", "poll", "log", "wait", "kill", "write", "submit", "close",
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
    let mut command = Command::new("/bin/sh");
    command.env_clear();
    let path = std::env::var_os("PATH")
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/usr/local/bin:/usr/bin:/bin".into());
    command.env("PATH", path);
    command.env("HOME", home);
    command.env("TMPDIR", home);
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

fn resolve_workdir(context: &ToolContext, workdir: Option<&str>) -> Result<PathBuf, ToolError> {
    let candidate = match workdir {
        Some(value) if !value.is_empty() => {
            let path = PathBuf::from(value);
            if !path.is_absolute() {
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
                .unwrap_or_else(|| PathBuf::from("/")),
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
}

fn spawn_background(
    context: &ToolContext,
    command_text: &str,
    workdir: Option<&str>,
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
    let mut command = sanitized_command(&home);
    command
        .arg("-c")
        .arg(command_text)
        .current_dir(&cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    command.process_group(0);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            remove_home(&home);
            return Err(ToolError::handler(format!(
                "could not start background process: {error}"
            )));
        }
    };
    let pid = child.id();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = child.stdin.take();
    let process = Arc::new(Process {
        id: id.clone(),
        owner: context.owner_id().to_owned(),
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
    });
    {
        let mut state = lock_mutex(registry());
        prune_locked(&mut state);
        if state.processes.len() >= MAX_TRACKED_PROCESSES || state.processes.contains_key(&id) {
            drop(state);
            let _ = lock_mutex(&process.child).kill();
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
        let _ = lock_mutex(&process.child).kill();
        remove_home(&home);
        return Err(ToolError::handler(format!(
            "could not start process supervision: {error}"
        )));
    }
    Ok(SpawnedProcess { id, pid })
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
            .filter(|(_, process)| process.owner == owner)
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
            let _ = lock_mutex(&process.child).kill();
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
    if let Some(process) = state.processes.get(session_id) {
        return (process.owner == owner).then(|| Arc::clone(process));
    }
    let query = if session_id.starts_with("proc_") {
        session_id.to_owned()
    } else {
        format!("proc_{session_id}")
    };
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
    payload.push('\n');
    write_stdin(process, &payload)
}

fn close_stdin(process: &Process) -> Value {
    {
        let process_state = lock_mutex(&process.state);
        if process_state.exited {
            return already_exited(process, &process_state);
        }
    }
    let _ = lock_mutex(&process.stdin).take();
    json!({"status": "ok", "message": "stdin closed"})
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
    let kill_error = {
        let mut child = lock_mutex(&process.child);
        child.kill().err()
    };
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

fn list_owned(owner: &str) -> Vec<Value> {
    let processes = {
        let mut state = lock_mutex(registry());
        prune_locked(&mut state);
        state
            .processes
            .values()
            .filter(|process| process.owner == owner)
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
            "Only for commands that must keep running after this call returns; returns a session_id. This lane requires true.",
            json!(false),
        )
        .property_documented(
            "timeout",
            PropertySchema::integer_at_least(1),
            "Accepted for oracle schema parity; background spawns return immediately and ignore it.",
        )
        .property_documented(
            "workdir",
            PropertySchema::plain_string(),
            "Absolute working directory for this command only.",
        )
        .property_default(
            "pty",
            PropertySchema::boolean(),
            "Not implemented in this lane; pty=true is refused.",
            json!(false),
        )
        .property_default(
            "notify",
            PropertySchema::boolean_or_string_array(16, 128),
            "Not implemented in this lane; only notify=false is accepted.",
            json!(false),
        )
        .property_default(
            "heartbeat",
            PropertySchema::integer_at_least(0),
            "Not implemented in this lane; only 0 is accepted.",
            json!(0),
        )
        .property_default(
            "persist_on_release",
            PropertySchema::boolean(),
            "Not implemented in this lane; processes are killed when their owning runtime is dropped.",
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

/// Register the background-only `terminal` spawner.
pub(super) fn register_terminal_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "terminal",
        TERMINAL_DESCRIPTION,
        terminal_schema(),
        &[Scope::Local],
        terminal_handler,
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
        return Ok(json!({ "processes": list_owned(context.owner_id()) }));
    }
    let session_id = arguments
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if session_id.is_empty() {
        return Err(ToolError::invalid_argument(format!(
            "session_id is required for {action}; use the id terminal(background=true) returned"
        )));
    }
    validate_session_id(session_id)?;
    if action == "handoff" {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "process_manage action 'handoff' requires parent/child ownership context, which this runtime lane does not model; supported actions stay with the runtime that spawned the process",
        ));
    }
    if !IMPLEMENTED_ACTIONS.contains(&action) {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            format!(
                "process_manage action '{action}' is not implemented in this runtime lane; supported: {}",
                IMPLEMENTED_ACTIONS.join(", ")
            ),
        ));
    }
    let Some(process) = resolve_process(context.owner_id(), session_id) else {
        return Ok(not_found(session_id));
    };
    context.check()?;
    match action {
        "poll" => Ok(poll_process(&process)),
        "log" => log_process(
            &process,
            arguments.get("offset").and_then(Value::as_i64),
            arguments.get("limit").and_then(Value::as_i64).unwrap_or(200),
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
        _ => Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            format!(
                "process_manage action '{action}' is not implemented in this runtime lane; supported: {}",
                IMPLEMENTED_ACTIONS.join(", ")
            ),
        )),
    }
}

fn terminal_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    context.check()?;
    if !context.background_processes_allowed() {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "terminal background processes require a persistent agent runtime; this one-call CLI runtime is torn down when the call returns. Use `hermes chat --tools` to spawn and manage a background process.",
        ));
    }
    let command = arguments
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if command.trim().is_empty() {
        return Err(ToolError::invalid_argument("command must not be empty"));
    }
    let background = arguments
        .get("background")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !background {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "foreground terminal execution is not implemented in this runtime lane; retry with background=true and manage the process with process_manage",
        ));
    }
    if arguments
        .get("pty")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "PTY background sessions are not implemented in this runtime lane; omit pty",
        ));
    }
    match arguments.get("notify") {
        None | Some(Value::Bool(false)) => {}
        Some(_) => {
            return Err(ToolError::new(
                ToolErrorCode::NotImplemented,
                "completion and watch notifications are not implemented in this runtime lane; use process_manage poll/wait to observe the process",
            ))
        }
    }
    if arguments
        .get("heartbeat")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        != 0
    {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "heartbeat notifications are not implemented in this runtime lane; use 0",
        ));
    }
    if arguments
        .get("persist_on_release")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return Err(ToolError::new(
            ToolErrorCode::NotImplemented,
            "persist_on_release is not implemented in this runtime lane; processes are killed when their owning runtime is dropped",
        ));
    }
    let workdir = arguments.get("workdir").and_then(Value::as_str);
    let spawned = spawn_background(context, command, workdir)?;
    Ok(json!({
        "output": "Background process started",
        "session_id": spawned.id,
        "pid": spawned.pid,
        "exit_code": 0,
        "error": null,
        "hint": "Completion notifications are not implemented in this runtime lane; use process_manage(action='poll'|'wait') to observe it and kill it when done.",
    }))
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
