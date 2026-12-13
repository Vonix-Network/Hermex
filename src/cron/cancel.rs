//! Live-execution registry and cancellation.
//!
//! One entry per job currently being fired. The entry carries the execution
//! id, the cooperative cancel token handed to the provider tool loop, and the
//! worker's process id once a script has spawned. `cancel` signals the token,
//! kills the worker's process group where it has one, waits a bounded grace
//! period, and lets the scheduler write the terminal `cancelled` record.

use crate::tools::CancelToken;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Wording recorded on an operator-requested cancellation.
pub(crate) const REASON: &str = "cancelled on request (cronjob cancel)";

/// Gate between reconciliation and claiming: a record owned by this process is
/// live only while this registry holds its execution id.
static LIVE: Mutex<BTreeMap<String, Arc<LiveRun>>> = Mutex::new(BTreeMap::new());

pub(crate) struct LiveRun {
    pub job_id: String,
    pub execution_id: String,
    pub cancel: CancelToken,
    pid: Mutex<Option<u32>>,
}

impl LiveRun {
    pub fn new(
        job_id: impl Into<String>,
        execution_id: impl Into<String>,
        cancel: CancelToken,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            execution_id: execution_id.into(),
            cancel,
            pid: Mutex::new(None),
        }
    }

    pub fn set_pid(&self, pid: u32) {
        if let Ok(mut stored) = self.pid.lock() {
            *stored = Some(pid);
        }
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid.lock().ok().and_then(|stored| *stored)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

fn registry() -> MutexGuard<'static, BTreeMap<String, Arc<LiveRun>>> {
    LIVE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Register a claim. False when the job already has a live run, in which case
/// the caller must not fire it again.
pub(crate) fn register(entry: Arc<LiveRun>) -> bool {
    let mut live = registry();
    if live.contains_key(&entry.job_id) {
        return false;
    }
    live.insert(entry.job_id.clone(), entry);
    true
}

pub(crate) fn unregister(job_id: &str, execution_id: &str) {
    let mut live = registry();
    if live
        .get(job_id)
        .is_some_and(|entry| entry.execution_id == execution_id)
    {
        live.remove(job_id);
    }
}

pub(crate) fn is_job_live(job_id: &str) -> bool {
    registry().contains_key(job_id)
}

pub(crate) fn is_live(execution_id: &str) -> bool {
    registry()
        .values()
        .any(|entry| entry.execution_id == execution_id)
}

/// Mark the job's live run for cancellation and return its entry.
pub(crate) fn request_cancel(job_id: &str) -> Option<Arc<LiveRun>> {
    registry().get(job_id).cloned()
}

/// Signal the worker: set the cooperative token and TERM/KILL its process
/// group. A worker that has not spawned yet sees the token before it starts.
pub(crate) fn signal(entry: &LiveRun) {
    entry.cancel.cancel();
    if let Some(pid) = entry.pid() {
        terminate_process_group(pid);
    }
}

/// Kill a script's process group (the child is started as a group leader).
#[cfg(target_os = "linux")]
pub(crate) fn terminate_process_group(pid: u32) {
    use rustix::process::{kill_process_group, Pid, Signal};
    if let Some(pid) = Pid::from_raw(pid as i32) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn terminate_process_group(_pid: u32) {}

/// Wait up to `grace` for the worker to publish its terminal record and leave
/// the registry. Returns true when it wound down in time.
pub(crate) fn wait_finished(job_id: &str, execution_id: &str, grace: Duration) -> bool {
    let deadline = Instant::now() + grace;
    loop {
        let still_live = registry()
            .get(job_id)
            .is_some_and(|entry| entry.execution_id == execution_id);
        if !still_live {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}
