//! Background process registry: owner-scoped tracking, bounded output logs, wait and kill.
//!
//! A registered process is spawned through the local backend into its own process group. A
//! supervisor thread owns the `Child`, reaps it, drains the pipes for a bounded interval, and
//! records the final status under a condition variable. `wait` observes that condition; `kill`
//! signals the group and then waits for the supervisor to record the exit, so a successful kill
//! never leaves the session reported as running.
//!
//! Ownership is mandatory: ids are looked up together with the caller's owner string. A foreign
//! owner receives [`TerminalError::ProcessNotFound`], exactly like an unknown id, so the registry
//! does not disclose another owner's processes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use super::local::{self, SpawnedProcess};
use super::streams::{lock_mutex, BoundedCapture};
use super::{redact_secrets_in_command, TerminalError, TerminalSpec};

/// Upper bound on retained session records. Finished records stay queryable until the registry
/// is dropped; the cap turns unbounded memory growth into an explicit, actionable error.
pub const MAX_TRACKED_PROCESSES: usize = 4096;

/// How long `kill` waits for the supervisor to record the exit after the group is killed.
const KILL_REAP_TIMEOUT: Duration = Duration::from_secs(5);
const DROP_REAP_TIMEOUT: Duration = Duration::from_secs(2);

/// One point-in-time view of a background process.
#[derive(Debug, Clone)]
pub struct ProcessSnapshot {
    pub id: String,
    pub owner: String,
    /// Command as registered, with credential-shaped inline assignments redacted.
    pub command: String,
    pub pid: u32,
    pub started_at: SystemTime,
    pub running: bool,
    /// Shell-style exit code (`128 + signal` for a signal); `None` while running.
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    /// True when a kill was requested before the exit was recorded.
    pub killed: bool,
    /// Supervisor failure, if the child could not be waited on.
    pub error: Option<String>,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    pub stdout_lines: u64,
    pub stderr_lines: u64,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    /// Elapsed time while running, or total run time once finished.
    pub duration: Duration,
}

/// Result of [`ProcessRegistry::wait`].
#[derive(Debug, Clone)]
pub struct WaitOutcome {
    pub process: ProcessSnapshot,
    /// True when the caller's wait bound elapsed while the process was still running.
    pub timed_out: bool,
}

struct ProcessSession {
    id: String,
    owner: String,
    command: String,
    pid: u32,
    started_at: Instant,
    started_at_wall: SystemTime,
    state: Mutex<SessionState>,
    changed: Condvar,
    stdout: Arc<Mutex<BoundedCapture>>,
    stderr: Arc<Mutex<BoundedCapture>>,
    kill_requested: AtomicBool,
    completion_notices: Arc<Mutex<HashMap<String, Vec<ProcessSnapshot>>>>,
}

struct SessionState {
    running: bool,
    exit_code: Option<i32>,
    signal: Option<i32>,
    killed: bool,
    error: Option<String>,
    finished_at: Option<Instant>,
    completion_armed: bool,
    completion_queued: bool,
}

impl ProcessSession {
    fn is_running(&self) -> bool {
        lock_mutex(&self.state).running
    }

    fn snapshot(&self) -> ProcessSnapshot {
        let state = lock_mutex(&self.state);
        self.snapshot_locked(&state)
    }

    fn snapshot_locked(&self, state: &SessionState) -> ProcessSnapshot {
        let (stdout, stdout_stats) = {
            let capture = lock_mutex(&self.stdout);
            (capture.render(), capture.stats())
        };
        let (stderr, stderr_stats) = {
            let capture = lock_mutex(&self.stderr);
            (capture.render(), capture.stats())
        };
        let end = state.finished_at.unwrap_or_else(Instant::now);
        ProcessSnapshot {
            id: self.id.clone(),
            owner: self.owner.clone(),
            command: self.command.clone(),
            pid: self.pid,
            started_at: self.started_at_wall,
            running: state.running,
            exit_code: state.exit_code,
            signal: state.signal,
            killed: state.killed,
            error: state.error.clone(),
            stdout,
            stderr,
            stdout_bytes: stdout_stats.total_bytes,
            stderr_bytes: stderr_stats.total_bytes,
            stdout_lines: stdout_stats.lines,
            stderr_lines: stderr_stats.lines,
            stdout_truncated: stdout_stats.truncated,
            stderr_truncated: stderr_stats.truncated,
            duration: end.saturating_duration_since(self.started_at),
        }
    }
}

struct RegistryInner {
    sessions: Mutex<HashMap<String, Arc<ProcessSession>>>,
    completion_notices: Arc<Mutex<HashMap<String, Vec<ProcessSnapshot>>>>,
}

/// Owner-scoped registry of background processes.
///
/// Cloning shares the same registry. The last clone to drop kills every still-running session
/// and waits for reaping before clearing the map.
#[derive(Clone)]
pub struct ProcessRegistry {
    inner: Arc<RegistryInner>,
}

impl Default for ProcessRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessRegistry {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(RegistryInner {
                sessions: Mutex::new(HashMap::new()),
                completion_notices: Arc::new(Mutex::new(HashMap::new())),
            }),
        }
    }

    /// Spawn `spec` in the background and return its unique `proc_` id.
    ///
    /// The foreground `timeout` is not applied: a background job runs until it exits or is
    /// killed. Output is capped per stream by `spec.output_limit_bytes`.
    pub fn register(
        &self,
        owner: impl Into<String>,
        spec: TerminalSpec,
    ) -> Result<String, TerminalError> {
        let owner = owner.into();
        if owner.trim().is_empty() {
            return Err(TerminalError::InvalidSpec(
                "process owner must not be empty".to_owned(),
            ));
        }

        // Refuse before spawning when the registry is already at its ceiling.
        if lock_mutex(&self.inner.sessions).len() >= MAX_TRACKED_PROCESSES {
            return Err(TerminalError::RegistryFull {
                limit: MAX_TRACKED_PROCESSES,
            });
        }

        let mut spawned = local::spawn_process(&spec)?;
        let command = redact_secrets_in_command(&spec.command);

        let session = loop {
            let id = generate_process_id();
            let session = Arc::new(ProcessSession {
                id: id.clone(),
                owner: owner.clone(),
                command: command.clone(),
                pid: spawned.pid,
                started_at: Instant::now(),
                started_at_wall: SystemTime::now(),
                state: Mutex::new(SessionState {
                    running: true,
                    exit_code: None,
                    signal: None,
                    killed: false,
                    error: None,
                    finished_at: None,
                    completion_armed: false,
                    completion_queued: false,
                }),
                changed: Condvar::new(),
                stdout: Arc::clone(&spawned.stdout),
                stderr: Arc::clone(&spawned.stderr),
                kill_requested: AtomicBool::new(false),
                completion_notices: Arc::clone(&self.inner.completion_notices),
            });

            let mut sessions = lock_mutex(&self.inner.sessions);
            if sessions.len() >= MAX_TRACKED_PROCESSES {
                drop(sessions);
                local::kill_group_now(spawned.pid);
                let _ = spawned.child.wait();
                local::drain_readers(spawned.readers);
                return Err(TerminalError::RegistryFull {
                    limit: MAX_TRACKED_PROCESSES,
                });
            }
            if sessions.contains_key(&id) {
                continue;
            }
            sessions.insert(id, Arc::clone(&session));
            break session;
        };

        let id = session.id.clone();
        start_supervisor(session, spawned);
        Ok(id)
    }

    /// Snapshot a process owned by `owner`.
    pub fn get(&self, owner: &str, id: &str) -> Result<ProcessSnapshot, TerminalError> {
        Ok(self.lookup(owner, id)?.snapshot())
    }

    /// Snapshot every process owned by `owner`, sorted by id for deterministic output.
    pub fn list(&self, owner: &str) -> Vec<ProcessSnapshot> {
        let sessions: Vec<Arc<ProcessSession>> = {
            let registry = lock_mutex(&self.inner.sessions);
            registry
                .values()
                .filter(|session| session.owner == owner)
                .cloned()
                .collect()
        };
        let mut snapshots: Vec<ProcessSnapshot> =
            sessions.iter().map(|session| session.snapshot()).collect();
        snapshots.sort_by(|left, right| left.id.cmp(&right.id));
        snapshots
    }

    /// Wait for a process to finish, or until `timeout` elapses.
    ///
    /// `timeout = None` waits without a bound. When the bound elapses while the process is
    /// still running, the returned snapshot reports `running` and `timed_out` is true.
    pub fn wait(
        &self,
        owner: &str,
        id: &str,
        timeout: Option<Duration>,
    ) -> Result<WaitOutcome, TerminalError> {
        let session = self.lookup(owner, id)?;
        let deadline = timeout.map(|timeout| Instant::now() + timeout);
        let mut state = lock_mutex(&session.state);
        while state.running {
            match deadline {
                None => {
                    state = session
                        .changed
                        .wait(state)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let (guard, _) = session
                        .changed
                        .wait_timeout(state, remaining)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    state = guard;
                }
            }
        }
        let timed_out = state.running;
        drop(state);
        Ok(WaitOutcome {
            process: session.snapshot(),
            timed_out,
        })
    }

    /// Kill a process and wait for the supervisor to reap it.
    ///
    /// Sends SIGTERM to the group, then SIGKILL if it has not exited. Returns the final snapshot.
    /// Killing an already-finished process is a no-op and succeeds.
    pub fn kill(&self, owner: &str, id: &str) -> Result<ProcessSnapshot, TerminalError> {
        let session = self.lookup(owner, id)?;
        if !session.is_running() {
            return Ok(session.snapshot());
        }
        session.kill_requested.store(true, Ordering::SeqCst);
        local::terminate_group(session.pid);
        if !wait_for_exit(&session, KILL_REAP_TIMEOUT) {
            local::kill_group_now(session.pid);
            if !wait_for_exit(&session, KILL_REAP_TIMEOUT) {
                return Err(TerminalError::KillTimeout {
                    id: session.id.clone(),
                    pid: session.pid,
                });
            }
        }
        Ok(session.snapshot())
    }

    /// Arm one completion notice for `owner`. Calling again for the same process is a no-op
    /// (including against the stored finished snapshot, so a caller cannot replay a notice).
    pub fn arm_completion_notice(&self, owner: &str, id: &str) -> Result<(), TerminalError> {
        let session = self.lookup(owner, id)?;
        let mut state = lock_mutex(&session.state);
        if state.completion_armed {
            return Ok(());
        }
        state.completion_armed = true;
        if !state.running && !state.completion_queued {
            state.completion_queued = true;
            let snapshot = session.snapshot_locked(&state);
            lock_mutex(&session.completion_notices)
                .entry(session.owner.clone())
                .or_default()
                .push(snapshot);
        }
        Ok(())
    }

    /// Drain completion notices queued for `owner`; another owner's queue is untouched.
    pub fn take_completion_notices(&self, owner: &str) -> Vec<ProcessSnapshot> {
        lock_mutex(&self.inner.completion_notices)
            .remove(owner)
            .unwrap_or_default()
    }

    /// Drop a finished record so its output buffer is released.
    ///
    /// A running process is refused; kill it first. This is the explicit reclamation step for
    /// callers that register many short jobs and do not want finished records to accumulate.
    pub fn remove(&self, owner: &str, id: &str) -> Result<(), TerminalError> {
        let session = self.lookup(owner, id)?;
        if session.is_running() {
            return Err(TerminalError::InvalidSpec(format!(
                "process {id} is still running; kill it before removing the record"
            )));
        }
        lock_mutex(&self.inner.sessions).remove(id);
        Ok(())
    }

    fn lookup(&self, owner: &str, id: &str) -> Result<Arc<ProcessSession>, TerminalError> {
        let sessions = lock_mutex(&self.inner.sessions);
        match sessions.get(id) {
            Some(session) if session.owner == owner => Ok(Arc::clone(session)),
            _ => Err(TerminalError::ProcessNotFound(id.to_owned())),
        }
    }
}

impl Drop for ProcessRegistry {
    fn drop(&mut self) {
        // A clone still in use must not tear down the shared registry.
        if Arc::strong_count(&self.inner) != 1 {
            return;
        }
        let sessions: Vec<Arc<ProcessSession>> = {
            let registry = lock_mutex(&self.inner.sessions);
            registry.values().cloned().collect()
        };
        for session in &sessions {
            if session.is_running() {
                session.kill_requested.store(true, Ordering::SeqCst);
                local::terminate_group(session.pid);
            }
        }
        for session in &sessions {
            if session.is_running() {
                let _ = wait_for_exit(session, DROP_REAP_TIMEOUT);
            }
        }
        lock_mutex(&self.inner.sessions).clear();
    }
}

fn wait_for_exit(session: &ProcessSession, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut state = lock_mutex(&session.state);
    while state.running {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let (guard, _) = session
            .changed
            .wait_timeout(state, remaining)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state = guard;
    }
    !state.running
}

fn generate_process_id() -> String {
    format!("proc_{:016x}", rand::random::<u64>())
}

/// Owns the child until the supervisor thread starts.
///
/// `thread::Builder::spawn` consumes (and drops) the closure when the OS refuses a thread. The
/// Drop implementation below is the fallback for that path: it kills the group and records the
/// exit instead of leaking a running child with no supervisor.
struct Supervisor {
    session: Arc<ProcessSession>,
    job: Option<SpawnedProcess>,
}

impl Supervisor {
    fn run(mut self) {
        let mut job = self.job.take().expect("supervisor starts with a job");
        let status = job.child.wait();
        local::drain_readers(job.readers);
        finish_session(&self.session, status, None);
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Some(mut job) = self.job.take() {
            local::kill_group_now(job.pid);
            let status = job.child.wait();
            local::drain_readers(job.readers);
            finish_session(
                &self.session,
                status,
                Some("process supervisor thread could not be started".to_owned()),
            );
        }
    }
}

fn finish_session(
    session: &ProcessSession,
    status: std::io::Result<std::process::ExitStatus>,
    supervisor_error: Option<String>,
) {
    let (exit_code, signal, error) = match status {
        Ok(status) => {
            let (code, signal) = local::map_status(&status);
            (Some(code), signal, supervisor_error)
        }
        Err(error) => (
            Some(-1),
            None,
            Some(match supervisor_error {
                Some(prefix) => format!("{prefix}: {error}"),
                None => format!("could not wait for process: {error}"),
            }),
        ),
    };
    let mut state = lock_mutex(&session.state);
    state.running = false;
    state.exit_code = exit_code;
    state.signal = signal;
    state.killed = session.kill_requested.load(Ordering::SeqCst);
    state.error = error;
    state.finished_at = Some(Instant::now());
    if state.completion_armed && !state.completion_queued {
        state.completion_queued = true;
        let snapshot = session.snapshot_locked(&state);
        lock_mutex(&session.completion_notices)
            .entry(session.owner.clone())
            .or_default()
            .push(snapshot);
    }
    session.changed.notify_all();
}

fn start_supervisor(session: Arc<ProcessSession>, spawned: SpawnedProcess) {
    let supervisor = Supervisor {
        session,
        job: Some(spawned),
    };
    let _ = std::thread::Builder::new()
        .name(format!("hermes-proc-{}", supervisor.session.id))
        .spawn(move || supervisor.run());
}

/// Process-wide registry used by tool wiring.
pub fn global_registry() -> &'static ProcessRegistry {
    static GLOBAL: OnceLock<ProcessRegistry> = OnceLock::new();
    GLOBAL.get_or_init(ProcessRegistry::new)
}
