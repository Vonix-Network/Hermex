//! Cron scheduling core: due selection, at-most-once claiming, execution, and
//! the durable run ledger.
//!
//! The job store (`<profile HERMES_HOME>/cron/jobs.json`) and the execution
//! ledger (`cron/executions.json`) are owned by [`store`]. A scheduler tick
//! claims each due job exactly once under the store lock — the claim advances
//! the stored schedule and registers a live execution, so a concurrent tick or
//! manual run cannot fire the same job again — then releases the lock and runs
//! the job through [`runner`].
//!
//! Schedules are the forms the bounded job store accepts: recurring intervals
//! and one-shot instants. Paused jobs never fire; terminal jobs never fire.
//! Every firing leaves a run record even when the worker dies: a `running`
//! record whose owning process is gone is reconciled to `interrupted` on the
//! next read.

use chrono::{
    DateTime, Datelike, Duration as ChronoDuration, Local, LocalResult, NaiveDate, NaiveDateTime,
    NaiveTime, SecondsFormat, TimeZone, Timelike, Utc,
};
use chrono_tz::Tz;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::env;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::{self, ProviderRoute};
use crate::tools::CancelToken;
use runner::ExecutionOutput;

pub(crate) mod cancel;
pub mod delivery;
pub mod lifecycle_guard;
pub mod missed;
pub mod monitor;
pub mod ownership;
pub mod retry;
pub(crate) mod runner;
pub mod store;
pub mod worker;

pub use delivery::{
    build_delivery_payload, output_dir, DeliveryError, DeliveryPayload, DeliveryTarget, MediaKind,
    MediaRef,
};
pub use missed::{
    Incident, MissedRunReport, StartupReport, INCIDENT_MISSED_RUN, MAX_MISSED_SLOTS,
    MISSED_RUN_GRACE_SECONDS,
};
pub use ownership::{current_boot_id, OwnerRecord, OwnershipClaim, OWNER_LEASE_SECONDS};
pub use retry::{policy_for_job, RetryAttempt, RetryDecision, RetryPolicy};
pub use worker::{turn_verdict, DeterministicWorker, Job, JobWorker, TurnVerdict, WorkerEnv};

/// Grace window accepted for a one-shot whose stored instant is slightly past.
pub const ONESHOT_GRACE_SECONDS: i64 = 120;

/// Pinned refusal copy for an unrecognized schedule string, matching
/// `cron/jobs.py::parse_schedule` byte for byte.
pub const INVALID_SCHEDULE_MESSAGE: &str = "\n  - Interval: '30m', 'every 30m', 'every 2h' (recurring)\n  \
- One-shot delay: 'in 30m', 'in 2h' (fires once)\n  - Weekly/daily: 'every monday 9am', 'weekdays at 9am' \
(recurring)\n  - Cron: '0 9 * * *' (cron expression)\n  - Timestamp: '2026-02-03T14:00:00' (one-shot at time)";

/// Default reason stamped on a job created paused.
pub const PAUSED_REASON_DEFAULT: &str = "Created paused; awaiting operator approval.";

/// `grace_minutes` bounds (`0` = never catch up).
pub const MIN_GRACE_MINUTES: i64 = 0;
pub const MAX_GRACE_MINUTES: i64 = 24 * 60;

/// `jitter_seconds` bound: a cron slot starts a fixed 0..N seconds late.
pub const MAX_JITTER_SECONDS: i64 = 3600;
const SPREAD_TICK_SLACK_SECONDS: i64 = 60;
const SPREAD_MIN_GRACE_SECONDS: i64 = 120;
const SPREAD_MAX_GRACE_SECONDS: i64 = 7200;

/// How long `cancel` waits for a signalled worker to publish its terminal
/// record before it records the cancellation itself.
const CANCEL_GRACE: Duration = Duration::from_secs(3);

const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = 3600;
const DEFAULT_AGENT_TIMEOUT_SECONDS: u64 = 600;

pub use monitor::MonitorOutcome;

// ── Run records ────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    #[default]
    Running,
    Ok,
    Error,
    Cancelled,
    Timeout,
    /// The occurrence was due while no scheduler owned the profile. Booked in
    /// the ledger and raised as an incident; never fired late as a backlog.
    Missed,
    /// Reconciliation-only: the worker that owned a `running` record is gone.
    Interrupted,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Missed => "missed",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunTrigger {
    #[default]
    Schedule,
    Manual,
}

impl RunTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Schedule => "schedule",
            Self::Manual => "manual",
        }
    }
}

/// One durable firing record. Times are ISO-8601 in the profile timezone.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub job_id: String,
    pub job_name: String,
    pub execution_id: String,
    pub trigger: RunTrigger,
    pub status: RunStatus,
    pub started_at: String,
    #[serde(default)]
    pub ended_at: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Linux process start-time token (clock ticks since boot) that proves the
    /// PID still names the worker that started the run.
    #[serde(default)]
    pub process_started_at: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub stdout_bytes: u64,
    #[serde(default)]
    pub stderr_bytes: u64,
    #[serde(default)]
    pub stdout_tail: String,
    #[serde(default)]
    pub stderr_tail: String,
    #[serde(default)]
    pub error: Option<String>,
    /// What this run would deliver: script stdout, error alert, or the agent's
    /// final response. `None` means the run is silent (empty stdout).
    #[serde(default)]
    pub delivery_payload: Option<String>,
    #[serde(default)]
    pub delivery_kind: String,
    #[serde(default)]
    pub silent: bool,
}

impl RunRecord {
    pub fn new(
        job_id: impl Into<String>,
        job_name: impl Into<String>,
        execution_id: impl Into<String>,
        trigger: RunTrigger,
        started_at: impl Into<String>,
    ) -> Self {
        Self {
            job_id: job_id.into(),
            job_name: job_name.into(),
            execution_id: execution_id.into(),
            trigger,
            status: RunStatus::Running,
            started_at: started_at.into(),
            ended_at: None,
            pid: None,
            process_started_at: None,
            exit_code: None,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            error: None,
            delivery_payload: None,
            delivery_kind: "none".to_owned(),
            silent: false,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TickReport {
    /// Number of jobs this tick claimed and executed.
    pub fired: usize,
    pub runs: Vec<RunRecord>,
}

#[derive(Clone, Debug)]
pub struct RunOutcome {
    pub executed: bool,
    pub record: Option<RunRecord>,
    pub skipped: Option<String>,
    /// The job needs a provider route and this profile has none. The tool lane
    /// keeps its historical `not_implemented` answer for this fail-closed case.
    pub provider_unavailable: bool,
}

#[derive(Clone, Debug)]
pub struct CancelOutcome {
    pub cancelled: bool,
    pub execution_id: Option<String>,
    pub detail: String,
    pub status: Option<RunStatus>,
    pub pid: Option<u32>,
}

// ── Scheduler ──────────────────────────────────────────────────────────────

#[derive(Clone)]
pub struct Scheduler {
    home: ProfileHome,
}

impl Scheduler {
    pub fn new(home: ProfileHome) -> Self {
        Self { home }
    }

    /// Fire every job due at `now`, each exactly once.
    ///
    /// Claims are made under the job-store lock before any run starts: a
    /// recurring job's `next_run_at` advances and a one-shot's is cleared, so a
    /// second tick (in this process or another one using the same store) sees
    /// nothing to claim. Claims then execute synchronously.
    pub fn tick(&self, now: DateTime<Utc>) -> Result<TickReport, AppError> {
        self.home.ensure()?;
        let mut claims: Vec<Claim> = Vec::new();
        {
            let _guard = store::store_guard(&self.home).map_err(lock_error)?;
            let mut jobs = store::read_jobs(&self.home).map_err(tool_error)?;
            let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
            let started_at = profile_zone(&self.home).format_iso(Utc::now());

            let due: Vec<usize> = jobs
                .iter()
                .enumerate()
                .filter(|(_, job)| job_due(&self.home, job, now))
                .filter(|(_, job)| !cancel::is_job_live(job_id_of(job)))
                .map(|(index, _)| index)
                .collect();

            let mut changed = false;
            for index in due {
                let job = jobs[index].clone();
                let id = job_id_of(&job).to_owned();
                let execution_id = fresh_execution_id();
                let live = Arc::new(cancel::LiveRun::new(
                    id.clone(),
                    execution_id.clone(),
                    CancelToken::new(),
                ));
                if !cancel::register(live.clone()) {
                    continue;
                }
                let record =
                    self.new_record(&job, &execution_id, RunTrigger::Schedule, &started_at);
                executions.push(record.clone());
                claim_bookkeeping(&self.home, &mut jobs[index], now);
                claims.push(Claim {
                    job,
                    live,
                    record,
                    extra_prompt: None,
                });
                changed = true;
            }

            if changed {
                if let Err(error) = store::save_jobs(&self.home, &jobs) {
                    for claim in &claims {
                        cancel::unregister(&claim.live.job_id, &claim.live.execution_id);
                    }
                    return Err(tool_error(error));
                }
                if let Err(error) = store::write_executions(&self.home, &executions) {
                    for claim in &claims {
                        cancel::unregister(&claim.live.job_id, &claim.live.execution_id);
                    }
                    return Err(store_error(error));
                }
            }
        }

        let mut report = TickReport::default();
        for claim in claims {
            report.runs.push(self.execute_claim(claim));
            report.fired += 1;
        }
        Ok(report)
    }

    /// Fire one job now through the same claim and runner a scheduled tick uses.
    ///
    /// The job's `last_run_at`/`next_run_at`/repeat bookkeeping advance exactly
    /// as a scheduled firing would. A job that is already being fired is not
    /// run a second time. Agent jobs with no resolvable provider route fail
    /// closed before the claim: an error run is recorded with the precise
    /// reason and no job state is mutated.
    pub fn run_now(
        &self,
        job_id: &str,
        extra_prompt: Option<&str>,
    ) -> Result<RunOutcome, AppError> {
        self.home.ensure()?;
        let extra_prompt = extra_prompt
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);

        let snapshot = {
            let _guard = store::store_guard(&self.home).map_err(lock_error)?;
            let jobs = store::read_jobs(&self.home).map_err(tool_error)?;
            jobs.into_iter().find(|job| job_id_of(job) == job_id)
        }
        .ok_or_else(|| AppError::InvalidInput(format!("cron job '{job_id}' does not exist")))?;

        let no_agent = bool_field(&snapshot, "no_agent");
        if cancel::is_job_live(job_id) {
            return Ok(RunOutcome {
                executed: false,
                record: None,
                skipped: Some(
                    "Job is already being fired by the scheduler; not run again.".to_owned(),
                ),
                provider_unavailable: false,
            });
        }
        // Monitor jobs decide provider need only after their source runs: an
        // unchanged source is a silent success even with no provider route.
        if !no_agent && !monitor::job_has_monitor(&snapshot) {
            if let Err(message) = resolve_route(&self.home, &snapshot) {
                let record = self.record_preflight_failure(&snapshot, &message)?;
                return Ok(RunOutcome {
                    executed: false,
                    record: Some(record),
                    skipped: Some(message),
                    provider_unavailable: true,
                });
            }
        }

        let (live, mut record) = {
            let _guard = store::store_guard(&self.home).map_err(lock_error)?;
            let mut jobs = store::read_jobs(&self.home).map_err(tool_error)?;
            let index = jobs
                .iter()
                .position(|job| job_id_of(job) == job_id)
                .ok_or_else(|| {
                    AppError::InvalidInput(format!("cron job '{job_id}' does not exist"))
                })?;
            if cancel::is_job_live(job_id_of(&jobs[index])) {
                return Ok(RunOutcome {
                    executed: false,
                    record: None,
                    skipped: Some(
                        "Job is already being fired by the scheduler; not run again.".to_owned(),
                    ),
                    provider_unavailable: false,
                });
            }
            let execution_id = fresh_execution_id();
            let live = Arc::new(cancel::LiveRun::new(
                job_id.to_owned(),
                execution_id.clone(),
                CancelToken::new(),
            ));
            if !cancel::register(live.clone()) {
                return Ok(RunOutcome {
                    executed: false,
                    record: None,
                    skipped: Some(
                        "Job is already being fired by the scheduler; not run again.".to_owned(),
                    ),
                    provider_unavailable: false,
                });
            }
            let started_at = profile_zone(&self.home).format_iso(Utc::now());
            let record =
                self.new_record(&jobs[index], &execution_id, RunTrigger::Manual, &started_at);
            let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
            executions.push(record.clone());
            claim_bookkeeping(&self.home, &mut jobs[index], Utc::now());
            if let Err(error) = store::save_jobs(&self.home, &jobs) {
                cancel::unregister(&live.job_id, &live.execution_id);
                return Err(tool_error(error));
            }
            if let Err(error) = store::write_executions(&self.home, &executions) {
                cancel::unregister(&live.job_id, &live.execution_id);
                return Err(store_error(error));
            }
            (live, record)
        };
        record.job_name = job_name(&snapshot);
        let claim = Claim {
            job: snapshot,
            live,
            record,
            extra_prompt,
        };
        let record = self.execute_claim(claim);
        Ok(RunOutcome {
            executed: true,
            record: Some(record),
            skipped: None,
            provider_unavailable: false,
        })
    }

    /// Request cancellation of the job's live run.
    ///
    /// A job with nothing in flight is a harmless no-op. A live worker is
    /// signalled (its process group where it has one), given a bounded grace
    /// period to wind down, and its run is recorded `cancelled` even if it does
    /// not reach the terminal write itself.
    pub fn cancel(&self, job_id: &str) -> Result<CancelOutcome, AppError> {
        self.home.ensure()?;
        let Some(live) = cancel::request_cancel(job_id) else {
            return Ok(CancelOutcome {
                cancelled: false,
                execution_id: None,
                detail: "No run of this job is in flight — nothing to cancel.".to_owned(),
                status: None,
                pid: None,
            });
        };
        cancel::signal(&live);
        cancel::wait_finished(job_id, &live.execution_id, CANCEL_GRACE);
        let record = self.record_cancelled(&live);
        cancel::unregister(job_id, &live.execution_id);
        let record = record?;
        Ok(CancelOutcome {
            cancelled: true,
            execution_id: Some(live.execution_id.clone()),
            detail: "Cancel requested; the run stops at its next cancel check.".to_owned(),
            status: record.as_ref().map(|record| record.status),
            pid: record
                .as_ref()
                .and_then(|record| record.pid)
                .or_else(|| live.pid()),
        })
    }

    /// All run records for this profile, oldest first. Reconciliation marks a
    /// `running` record whose worker is gone as `interrupted`.
    pub fn executions(&self) -> Result<Vec<RunRecord>, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        store::read_executions(&self.home).map_err(store_error)
    }

    pub fn latest_execution(&self, job_id: &str) -> Result<Option<RunRecord>, AppError> {
        Ok(self
            .executions()?
            .into_iter()
            .rev()
            .find(|record| record.job_id == job_id))
    }

    fn new_record(
        &self,
        job: &Map<String, Value>,
        execution_id: &str,
        trigger: RunTrigger,
        started_at: &str,
    ) -> RunRecord {
        let mut record = RunRecord::new(
            job_id_of(job),
            job_name(job),
            execution_id,
            trigger,
            started_at,
        );
        record.pid = Some(std::process::id());
        record.process_started_at = process_start_time(std::process::id());
        record
    }

    fn record_preflight_failure(
        &self,
        job: &Map<String, Value>,
        message: &str,
    ) -> Result<RunRecord, AppError> {
        let now = Utc::now();
        let zone = profile_zone(&self.home);
        let stamp = zone.format_iso(now);
        let mut record = RunRecord::new(
            job_id_of(job),
            job_name(job),
            fresh_execution_id(),
            RunTrigger::Manual,
            stamp.clone(),
        );
        record.status = RunStatus::Error;
        record.ended_at = Some(stamp);
        record.error = Some(message.to_owned());
        record.pid = None;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
        executions.push(record.clone());
        store::write_executions(&self.home, &executions).map_err(store_error)?;
        Ok(record)
    }

    fn record_cancelled(&self, live: &cancel::LiveRun) -> Result<Option<RunRecord>, AppError> {
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
        let (found, changed) = {
            let Some(record) = executions
                .iter_mut()
                .find(|record| record.execution_id == live.execution_id)
            else {
                return Ok(None);
            };
            if record.status == RunStatus::Running {
                record.status = RunStatus::Cancelled;
                record.ended_at = Some(profile_zone(&self.home).format_iso(Utc::now()));
                record.error = Some(cancel::REASON.to_owned());
                record.delivery_payload = None;
                record.delivery_kind = "none".to_owned();
                (Some(record.clone()), true)
            } else {
                (Some(record.clone()), false)
            }
        };
        if changed {
            store::write_executions(&self.home, &executions).map_err(store_error)?;
        }
        Ok(found)
    }

    fn execute_claim(&self, claim: Claim) -> RunRecord {
        let Claim {
            job: snapshot,
            live,
            record,
            extra_prompt,
        } = claim;
        let mut job = snapshot;
        let no_agent = bool_field(&job, "no_agent");

        // Monitor gate: run BEFORE any agent machinery so an unchanged tick
        // costs no provider call and no delivery.
        if !no_agent && monitor::job_has_monitor(&job) {
            let outcome = monitor::check_monitor(&self.home, &job);
            if !outcome.ok {
                // A broken source is an error alert, never a change; the
                // stored hash is untouched.
                let error = outcome
                    .error
                    .unwrap_or_else(|| "monitor source failed".to_owned());
                let mut record = record;
                record.status = RunStatus::Error;
                record.error = Some(error.clone());
                record.delivery_payload = Some(monitor::failure_alert(
                    &job_name(&job),
                    &error,
                    &profile_zone(&self.home),
                ));
                record.delivery_kind = "error_alert".to_owned();
                record.silent = false;
                return self.finalize_run(&live, record);
            }
            if !outcome.changed {
                let mut record = record;
                record.status = RunStatus::Ok;
                record.exit_code = Some(0);
                record.silent = true;
                record.delivery_payload = None;
                record.delivery_kind = "none".to_owned();
                return self.finalize_run(&live, record);
            }
            if let Some(block) = outcome.context_block {
                let prompt = text_field(&job, "prompt").trim().to_owned();
                let combined = if prompt.is_empty() {
                    block
                } else {
                    format!("{block}\n\n{prompt}")
                };
                job.insert("prompt".to_owned(), Value::String(combined));
            }
        }

        if !no_agent {
            let mut prompt = text_field(&job, "prompt").to_owned();
            let (injected, _) = inject_context_from(&self.home, &job, &prompt);
            prompt = injected;
            let notepad = monitor::notepad::render_section(&self.home, job_id_of(&job));
            if !notepad.is_empty() {
                prompt = format!("{notepad}{prompt}");
            }
            job.insert("prompt".to_owned(), Value::String(prompt));
        }

        let output: ExecutionOutput = if no_agent {
            runner::execute(&self.home, &job, extra_prompt.as_deref(), None, &live)
        } else {
            match resolve_route(&self.home, &job) {
                Ok(route) => runner::execute(
                    &self.home,
                    &job,
                    extra_prompt.as_deref(),
                    Some(route),
                    &live,
                ),
                Err(message) => ExecutionOutput::failure(format!(
                    "No provider route is configured for this cron job: {message}. \
                     The job was not run and no answer was produced."
                )),
            }
        };
        let mut record = record;
        record.status = output.status;
        record.exit_code = output.exit_code;
        record.stdout_bytes = output.stdout_bytes;
        record.stderr_bytes = output.stderr_bytes;
        record.stdout_tail = output.stdout_tail;
        record.stderr_tail = output.stderr_tail;
        record.error = output.error;
        record.delivery_payload = output.delivery_payload;
        record.delivery_kind = output.delivery_kind;
        record.silent = output.silent;

        self.finalize_run(&live, record)
    }

    fn finalize_run(&self, live: &cancel::LiveRun, record: RunRecord) -> RunRecord {
        let fallback = record.clone();
        match self.finish(live, record) {
            Ok(record) => record,
            Err(error) => {
                let mut record = fallback;
                record.status = RunStatus::Error;
                record.error = Some(format!("run record could not be finalized: {error}"));
                record
            }
        }
    }

    fn finish(&self, live: &cancel::LiveRun, record: RunRecord) -> Result<RunRecord, AppError> {
        let mut record = record;
        record.ended_at = Some(profile_zone(&self.home).format_iso(Utc::now()));
        let mut stored = record.clone();
        {
            let _guard = store::store_guard(&self.home).map_err(lock_error)?;
            let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
            if let Some(existing) = executions
                .iter_mut()
                .find(|existing| existing.execution_id == record.execution_id)
            {
                if existing.status.is_terminal() {
                    // A cancel (or restart reconciliation) already wrote the
                    // terminal outcome; terminal attempts are never rewritten.
                    stored = existing.clone();
                } else {
                    *existing = record.clone();
                }
            } else {
                executions.push(record.clone());
            }
            store::write_executions(&self.home, &executions).map_err(store_error)?;

            let mut jobs = store::read_jobs(&self.home).map_err(tool_error)?;
            if let Some(job) = jobs
                .iter_mut()
                .find(|job| job_id_of(job) == record.job_id && !record.job_id.is_empty())
            {
                finish_bookkeeping(&self.home, job, &stored, Utc::now());
                store::save_jobs(&self.home, &jobs).map_err(tool_error)?;
            }
        }
        cancel::unregister(&live.job_id, &live.execution_id);
        Ok(stored)
    }
}

struct Claim {
    job: Map<String, Value>,
    live: Arc<cancel::LiveRun>,
    record: RunRecord,
    extra_prompt: Option<String>,
}

fn store_error(error: String) -> AppError {
    AppError::Config(format!("cron store: {error}"))
}

fn lock_error(error: crate::tools::ToolError) -> AppError {
    store_error(error.message)
}

fn tool_error(error: crate::tools::ToolError) -> AppError {
    AppError::Config(format!("cron store: {}", error.message))
}

// ── Job model: schedules, timezones, repeat, pause, context_from ───────────

/// The stored schedule forms: one-shot, recurring interval, recurring cron.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduleKind {
    Once,
    Interval,
    Cron,
}

impl ScheduleKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Interval => "interval",
            Self::Cron => "cron",
        }
    }
}

/// A parsed schedule, the shape stored under `job["schedule"]`.
#[derive(Clone, Debug)]
pub struct ParsedSchedule {
    pub kind: ScheduleKind,
    pub minutes: Option<i64>,
    pub expr: Option<String>,
    pub run_at: Option<ParsedInstant>,
    pub display: String,
}

impl ParsedSchedule {
    pub fn to_value(&self) -> Value {
        match self.kind {
            ScheduleKind::Once => json!({
                "kind": "once",
                "run_at": self.run_at.as_ref().map(|value| value.formatted.clone()),
                "display": self.display,
            }),
            ScheduleKind::Interval => json!({
                "kind": "interval",
                "minutes": self.minutes,
                "display": self.display,
            }),
            ScheduleKind::Cron => json!({
                "kind": "cron",
                "expr": self.expr,
                "display": self.display,
            }),
        }
    }

    /// Next run strictly after `after`, as the stored ISO string. `timezone`
    /// is the job's pinned IANA key (None inherits `profile`); an invalid pin
    /// degrades to the profile zone exactly like `zone_for_job`.
    pub fn next_run_after(
        &self,
        after: DateTime<Utc>,
        timezone: Option<&str>,
        profile: &Zone,
    ) -> Result<Option<String>, String> {
        let pinned = timezone
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .and_then(|value| value.parse::<Tz>().ok());
        let zone = pinned.map(Zone::Named).unwrap_or_else(|| profile.clone());
        match self.kind {
            ScheduleKind::Once => {
                let Some(run_at) = &self.run_at else {
                    return Ok(None);
                };
                if after.signed_duration_since(run_at.instant).num_seconds()
                    <= ONESHOT_GRACE_SECONDS
                {
                    Ok(Some(run_at.formatted.clone()))
                } else {
                    Ok(None)
                }
            }
            ScheduleKind::Interval => {
                let minutes = self
                    .minutes
                    .ok_or_else(|| "interval schedule has no minutes".to_owned())?;
                let duration = ChronoDuration::try_minutes(minutes)
                    .ok_or_else(|| "interval is too large".to_owned())?;
                let next = after
                    .checked_add_signed(duration)
                    .ok_or_else(|| "interval is too large".to_owned())?;
                Ok(Some(zone.format_iso(next)))
            }
            ScheduleKind::Cron => {
                let expr = self
                    .expr
                    .as_deref()
                    .ok_or_else(|| "cron schedule has no expression".to_owned())?;
                let parsed = parse_cron_expr(expr)
                    .map_err(|error| format!("Invalid cron expression '{expr}': {error}"))?;
                Ok(parsed
                    .next_after(after, &zone)
                    .map(|next| zone.format_iso_secs(next)))
            }
        }
    }
}

/// Parse a schedule string into the stored form.
///
/// Forms: recurring intervals (`30m`, `every 2h`, `every hour`), one-shot
/// delays (`in 30m`), natural day/time phrases (`every monday 9am`,
/// `weekdays at 9am`), five/six-field cron expressions, and ISO timestamps.
/// An offset-less timestamp is the wall clock of `timezone` when pinned, else
/// of `profile`. Refusals use the oracle's pinned copy.
pub fn parse_schedule(
    schedule: &str,
    timezone: Option<&str>,
    profile: &Zone,
) -> Result<ParsedSchedule, String> {
    let schedule = schedule.trim();
    let original = schedule;
    let lower = schedule.to_ascii_lowercase();
    let is_every = lower.starts_with("every ");
    let rest = if is_every {
        schedule[6..].trim()
    } else {
        lower.as_str()
    };

    if let Some(expr) = natural_every_to_cron(rest) {
        let display = original.to_owned();
        parse_cron_expr(&expr)
            .map_err(|error| format!("Invalid cron expression '{display}': {error}"))?;
        return Ok(ParsedSchedule {
            kind: ScheduleKind::Cron,
            minutes: None,
            expr: Some(expr),
            run_at: None,
            display,
        });
    }
    if is_every {
        return Ok(interval_schedule(parse_duration(rest)?));
    }

    let parts: Vec<&str> = schedule.split_whitespace().collect();
    if parts.len() >= 5 && parts.iter().take(5).all(|part| is_cron_field(part)) {
        parse_cron_expr(schedule)
            .map_err(|error| format!("Invalid cron expression '{schedule}': {error}"))?;
        return Ok(ParsedSchedule {
            kind: ScheduleKind::Cron,
            minutes: None,
            expr: Some(schedule.to_owned()),
            run_at: None,
            display: schedule.to_owned(),
        });
    }

    if schedule.contains('T') || looks_like_date_prefix(schedule) {
        let zone = pinned_zone(timezone).unwrap_or_else(|| profile.clone());
        let run_at = parse_iso_instant(schedule, &zone)
            .map_err(|error| format!("Invalid timestamp '{schedule}': {error}"))?;
        return Ok(ParsedSchedule {
            kind: ScheduleKind::Once,
            minutes: None,
            expr: None,
            display: format!("once at {}", run_at.display),
            run_at: Some(run_at),
        });
    }

    if lower.starts_with("in ") {
        let duration = schedule[3..].trim();
        let minutes = parse_duration(duration).map_err(|_| {
            format!("Invalid duration '{duration}' after 'in '. Use e.g. 'in 30m', 'in 2h'.")
        })?;
        let duration_clock = ChronoDuration::try_minutes(minutes)
            .ok_or_else(|| format!("Invalid duration '{duration}' after 'in '."))?;
        let instant = Utc::now()
            .checked_add_signed(duration_clock)
            .ok_or_else(|| format!("Invalid duration '{duration}' after 'in '."))?;
        let formatted = profile.format_iso(instant);
        return Ok(ParsedSchedule {
            kind: ScheduleKind::Once,
            minutes: None,
            expr: None,
            display: format!("once in {duration}"),
            run_at: Some(ParsedInstant {
                instant,
                display: profile.format_display(instant),
                formatted,
            }),
        });
    }

    if let Ok(minutes) = parse_duration(schedule) {
        return Ok(interval_schedule(minutes));
    }

    Err(format!(
        "Invalid schedule '{original}'. Use:{INVALID_SCHEDULE_MESSAGE}"
    ))
}

fn interval_schedule(minutes: i64) -> ParsedSchedule {
    ParsedSchedule {
        kind: ScheduleKind::Interval,
        minutes: Some(minutes),
        expr: None,
        run_at: None,
        display: format!("every {minutes}m"),
    }
}

fn pinned_zone(timezone: Option<&str>) -> Option<Zone> {
    timezone
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .and_then(|value| value.parse::<Tz>().ok())
        .map(Zone::Named)
}

fn is_cron_field(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'*' | b',' | b'-' | b'/'))
}

fn looks_like_date_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 10
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'-'
        && bytes[8..10].iter().all(u8::is_ascii_digit)
}

/// Parse a duration into minutes: "30m" → 30, "2h" → 120, "1d" → 1440,
/// a bare "hour" → 60.
pub fn parse_duration(text: &str) -> Result<i64, String> {
    let text = text.trim().to_ascii_lowercase();
    let digit_end = text
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(text.len());
    let digits = &text[..digit_end];
    let unit = text[digit_end..].trim_start();
    let multiplier = match unit {
        "m" | "min" | "mins" | "minute" | "minutes" => 1,
        "h" | "hr" | "hrs" | "hour" | "hours" => 60,
        "d" | "day" | "days" => 1440,
        _ => {
            return Err(format!(
                "Invalid duration: '{text}'. Use format like '30m', '2h', '1d', \
                 or a bare unit like 'hour' (defaults to 1)."
            ))
        }
    };
    let value = if digits.is_empty() {
        1
    } else {
        digits
            .parse::<i64>()
            .map_err(|_| format!("Invalid duration: '{text}'."))?
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("Invalid duration: '{text}'."))
}

const WEEKDAY_TO_CRON_DOW: &[(&str, &str)] = &[
    ("sunday", "0"),
    ("sun", "0"),
    ("monday", "1"),
    ("mon", "1"),
    ("tuesday", "2"),
    ("tue", "2"),
    ("tues", "2"),
    ("wednesday", "3"),
    ("wed", "3"),
    ("weds", "3"),
    ("thursday", "4"),
    ("thu", "4"),
    ("thur", "4"),
    ("thurs", "4"),
    ("friday", "5"),
    ("fri", "5"),
    ("saturday", "6"),
    ("sat", "6"),
];

const DAYSPEC_TO_CRON_DOW: &[(&str, &str)] = &[
    ("day", "*"),
    ("daily", "*"),
    ("everyday", "*"),
    ("weekday", "1-5"),
    ("weekdays", "1-5"),
    ("weekend", "0,6"),
    ("weekends", "0,6"),
];

/// Parse `9am` / `9:30am` / `14:00` / `7` / `noon` / `midnight` into a
/// 24-hour `(hour, minute)`.
pub fn parse_clock_time(text: &str) -> Option<(u32, u32)> {
    let text = text.trim().to_ascii_lowercase().replace(' ', "");
    if text.is_empty() {
        return None;
    }
    if text == "noon" || text == "midday" {
        return Some((12, 0));
    }
    if text == "midnight" {
        return Some((0, 0));
    }
    let (body, meridiem) = if let Some(body) = text.strip_suffix("am") {
        (body, Some("am"))
    } else if let Some(body) = text.strip_suffix("pm") {
        (body, Some("pm"))
    } else {
        (text.as_str(), None)
    };
    let (hour_text, minute_text) = match body.split_once(':') {
        Some((hour, minute)) => (hour, Some(minute)),
        None => (body, None),
    };
    if hour_text.is_empty() || hour_text.len() > 2 || !hour_text.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    if let Some(minute) = minute_text {
        if minute.len() != 2 || !minute.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    let mut hour = hour_text.parse::<u32>().ok()?;
    let minute = minute_text
        .map(|minute| minute.parse::<u32>().ok())
        .unwrap_or(Some(0))?;
    if let Some(meridiem) = meridiem {
        if !(1..=12).contains(&hour) {
            return None;
        }
        hour = hour % 12 + if meridiem == "pm" { 12 } else { 0 };
    }
    if hour > 23 || minute > 59 {
        return None;
    }
    Some((hour, minute))
}

/// Convert `<when> [at] <time>` ("monday 9am", "weekday at 9am",
/// "monday, wednesday at 9am") to a five-field cron expression.
pub fn natural_every_to_cron(rest: &str) -> Option<String> {
    let tokens: Vec<String> = rest
        .to_ascii_lowercase()
        .replace(',', " ")
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    if tokens.is_empty() {
        return None;
    }
    let mut index = 1usize;
    let dow = if let Some((_, dow)) = DAYSPEC_TO_CRON_DOW
        .iter()
        .find(|(name, _)| *name == tokens[0])
    {
        (*dow).to_owned()
    } else {
        let mut days: Vec<&str> = Vec::new();
        index = tokens.len();
        for (position, token) in tokens.iter().enumerate() {
            if token.as_str() == "and" {
                continue;
            }
            match WEEKDAY_TO_CRON_DOW
                .iter()
                .find(|(name, _)| *name == token.as_str())
                .map(|(_, value)| *value)
            {
                Some(mapped) => {
                    if !days.contains(&mapped) {
                        days.push(mapped);
                    }
                }
                None => {
                    index = position;
                    break;
                }
            }
        }
        if days.is_empty() {
            return None;
        }
        days.join(",")
    };
    let mut time_tokens = &tokens[index..];
    if time_tokens
        .first()
        .is_some_and(|token| token.as_str() == "at")
    {
        time_tokens = &time_tokens[1..];
    }
    if time_tokens.is_empty() {
        return None;
    }
    let (hour, minute) = parse_clock_time(&time_tokens.join(" "))?;
    Some(format!("{minute} {hour} * * {dow}"))
}

// ── Cron expression evaluation ─────────────────────────────────────────────

/// A parsed five/six-field cron expression. Supports `*`, lists, ranges,
/// steps, month/weekday names, a leading seconds field, and `L` in
/// day-of-month.
#[derive(Clone, Debug)]
pub struct CronExpr {
    seconds: Option<Vec<u32>>,
    minutes: Vec<u32>,
    hours: Vec<u32>,
    days: Vec<u32>,
    months: Vec<u32>,
    weekdays: Vec<u32>,
    last_day: bool,
    dom_restricted: bool,
    dow_restricted: bool,
}

const MONTH_NAMES: &[(&str, u32)] = &[
    ("jan", 1),
    ("feb", 2),
    ("mar", 3),
    ("apr", 4),
    ("may", 5),
    ("jun", 6),
    ("jul", 7),
    ("aug", 8),
    ("sep", 9),
    ("oct", 10),
    ("nov", 11),
    ("dec", 12),
];

const WEEKDAY_NAMES: &[(&str, u32)] = &[
    ("sun", 0),
    ("mon", 1),
    ("tue", 2),
    ("wed", 3),
    ("thu", 4),
    ("fri", 5),
    ("sat", 6),
];

pub fn parse_cron_expr(expr: &str) -> Result<CronExpr, String> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if !(5..=6).contains(&parts.len()) {
        return Err(format!(
            "[{expr}] is not acceptable, expected 5 or 6 fields, got {}",
            parts.len()
        ));
    }
    // croniter's default six-field form is minute hour dom month dow SECOND
    // (the seconds field is last unless `second_at_beginning` is set).
    let seconds = if parts.len() == 6 {
        Some(parse_cron_field(expr, 5, parts[5], 0, 59, &[], false)?)
    } else {
        None
    };
    let minutes = parse_cron_field(expr, 0, parts[0], 0, 59, &[], false)?;
    let hours = parse_cron_field(expr, 1, parts[1], 0, 23, &[], false)?;
    let (days, last_day) = parse_day_field(expr, 2, parts[2])?;
    let months = parse_cron_field(expr, 3, parts[3], 1, 12, MONTH_NAMES, false)?;
    let weekdays = parse_cron_field(expr, 4, parts[4], 0, 7, WEEKDAY_NAMES, false)?;
    let weekdays: Vec<u32> = weekdays
        .into_iter()
        .map(|value| if value == 7 { 0 } else { value })
        .collect();
    Ok(CronExpr {
        seconds,
        minutes,
        hours,
        days,
        months,
        weekdays: dedupe_sorted(weekdays),
        last_day,
        dom_restricted: parts[2] != "*",
        dow_restricted: parts[4] != "*",
    })
}

fn dedupe_sorted(values: Vec<u32>) -> Vec<u32> {
    let mut values = values;
    values.sort_unstable();
    values.dedup();
    values
}

fn parse_day_field(expr: &str, index: usize, field: &str) -> Result<(Vec<u32>, bool), String> {
    if field.eq_ignore_ascii_case("L") {
        return Ok((Vec::new(), true));
    }
    Ok((
        parse_cron_field(expr, index, field, 1, 31, &[], false)?,
        false,
    ))
}

fn parse_cron_field(
    expr: &str,
    index: usize,
    field: &str,
    min: u32,
    max: u32,
    names: &[(&str, u32)],
    allow_last: bool,
) -> Result<Vec<u32>, String> {
    let _ = allow_last;
    if field.is_empty() {
        return Err(format!("[{expr}] is not acceptable, empty field {index}"));
    }
    let mut values = Vec::new();
    for item in field.split(',') {
        if item.is_empty() {
            return Err(format!("[{expr}] is not acceptable, empty list item"));
        }
        let (base, step) = match item.split_once('/') {
            Some((base, step)) => {
                let step = step.parse::<u32>().map_err(|_| {
                    format!("[{expr}] is not acceptable, bad step in field {index}")
                })?;
                if step == 0 {
                    return Err(format!(
                        "[{expr}] step '0' in field {index} is not acceptable"
                    ));
                }
                (base, Some(step))
            }
            None => (item, None),
        };
        let (start, end) = if base == "*" {
            (min, max)
        } else if let Some((start, end)) = base.split_once('-') {
            (
                parse_cron_token(expr, index, start, min, max, names)?,
                parse_cron_token(expr, index, end, min, max, names)?,
            )
        } else {
            let start = parse_cron_token(expr, index, base, min, max, names)?;
            (start, if step.is_some() { max } else { start })
        };
        if start > end {
            return Err(format!(
                "[{expr}] is not acceptable, reversed range in field {index}"
            ));
        }
        let step = step.unwrap_or(1);
        let mut value = start;
        while value <= end {
            values.push(value);
            match value.checked_add(step) {
                Some(next) => value = next,
                None => break,
            }
        }
    }
    Ok(dedupe_sorted(values))
}

fn parse_cron_token(
    expr: &str,
    index: usize,
    token: &str,
    min: u32,
    max: u32,
    names: &[(&str, u32)],
) -> Result<u32, String> {
    let lower = token.to_ascii_lowercase();
    let value = if let Ok(value) = lower.parse::<u32>() {
        value
    } else if let Some((_, value)) = names.iter().find(|(name, _)| *name == lower) {
        *value
    } else {
        return Err(format!(
            "[{expr}] is not acceptable, unknown value {token:?} in field {index}"
        ));
    };
    if !(min..=max).contains(&value) {
        return Err(format!("[{expr}] is not acceptable, out of range"));
    }
    Ok(value)
}

impl CronExpr {
    fn second_values(&self) -> &[u32] {
        self.seconds.as_deref().unwrap_or(&[0])
    }

    fn day_matches(&self, date: NaiveDate) -> bool {
        if !self.months.contains(&date.month()) {
            return false;
        }
        let dom_matches = if self.last_day {
            date.day() == days_in_month(date.year(), date.month())
        } else {
            self.days.contains(&date.day())
        };
        let dow = date.weekday().num_days_from_sunday();
        let dow_matches = self.weekdays.contains(&dow);
        if self.dom_restricted && self.dow_restricted {
            dom_matches || dow_matches
        } else if self.dom_restricted {
            dom_matches
        } else if self.dow_restricted {
            dow_matches
        } else {
            true
        }
    }

    fn next_time_in_day(&self, _date: NaiveDate, from: NaiveTime) -> Option<NaiveTime> {
        let seconds = self.second_values();
        for hour in &self.hours {
            for minute in &self.minutes {
                for second in seconds {
                    let candidate = NaiveTime::from_hms_opt(*hour, *minute, *second)?;
                    if candidate >= from {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    /// The next occurrence strictly after `after`, expressed in `zone`.
    pub fn next_after(&self, after: DateTime<Utc>, zone: &Zone) -> Option<DateTime<Utc>> {
        let local = match zone {
            Zone::Named(tz) => after.with_timezone(tz).naive_local(),
            Zone::Local => after.with_timezone(&Local).naive_local(),
        };
        let start_date = local.date();
        let start_time = NaiveTime::from_hms_opt(local.hour(), local.minute(), local.second())?;
        let mut date = start_date;
        let limit = start_date
            .checked_add_days(chrono::Days::new(366 * 5))
            .unwrap_or(start_date);
        while date <= limit {
            if self.day_matches(date) {
                let from = if date == start_date {
                    start_time
                } else {
                    NaiveTime::MIN
                };
                let mut time = self.next_time_in_day(date, from);
                while let Some(candidate) = time {
                    let naive = date.and_time(candidate);
                    if let Some(instant) = resolve_zone(zone, naive, after) {
                        return Some(instant);
                    }
                    let next = candidate
                        .overflowing_add_signed(ChronoDuration::seconds(1))
                        .0;
                    if next <= candidate {
                        break;
                    }
                    time = self.next_time_in_day(date, next);
                }
            }
            date = date.succ_opt()?;
        }
        None
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    let (next_year, next_month) = if month == 12 {
        (year + 1, 1)
    } else {
        (year, month + 1)
    };
    let first_next = NaiveDate::from_ymd_opt(next_year, next_month, 1);
    let first = NaiveDate::from_ymd_opt(year, month, 1);
    match (first, first_next) {
        (Some(first), Some(next)) => (next - first).num_days() as u32,
        _ => 31,
    }
}

fn resolve_zone(zone: &Zone, naive: NaiveDateTime, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let candidates: Vec<DateTime<Utc>> = match zone {
        Zone::Named(tz) => match tz.from_local_datetime(&naive) {
            LocalResult::Single(value) => vec![value.with_timezone(&Utc)],
            LocalResult::Ambiguous(first, second) => {
                vec![first.with_timezone(&Utc), second.with_timezone(&Utc)]
            }
            LocalResult::None => Vec::new(),
        },
        Zone::Local => match Local.from_local_datetime(&naive) {
            LocalResult::Single(value) => vec![value.with_timezone(&Utc)],
            LocalResult::Ambiguous(first, second) => {
                vec![first.with_timezone(&Utc), second.with_timezone(&Utc)]
            }
            LocalResult::None => Vec::new(),
        },
    };
    candidates
        .into_iter()
        .filter(|candidate| *candidate > after)
        .min()
}

/// Next occurrence of `expr` strictly after `after` in `zone`.
pub fn next_cron_run(
    expr: &str,
    after: DateTime<Utc>,
    zone: &Zone,
) -> Result<Option<DateTime<Utc>>, String> {
    let parsed = parse_cron_expr(expr)
        .map_err(|error| format!("Invalid cron expression '{expr}': {error}"))?;
    Ok(parsed.next_after(after, zone))
}

// ── Model normalizers ──────────────────────────────────────────────────────

fn python_repr(text: &str) -> String {
    if !text.contains('\'') {
        format!("'{text}'")
    } else if !text.contains('"') {
        format!("\"{text}\"")
    } else {
        format!("'{}'", text.replace('\\', "\\\\").replace('\'', "\\'"))
    }
}

/// Coerce a repeat value into `Option<i64>`: forever-family → None,
/// once-family → Some(1), numeric → int, 0/negative → None.
pub fn normalize_repeat_value(repeat: Option<&Value>) -> Result<Option<i64>, String> {
    let Some(repeat) = repeat else {
        return Ok(None);
    };
    let value = match repeat {
        Value::String(text) => {
            let text = text.trim().to_ascii_lowercase();
            if matches!(text.as_str(), "forever" | "infinite" | "inf" | "none" | "") {
                return Ok(None);
            }
            if matches!(text.as_str(), "once" | "one" | "1x") {
                return Ok(Some(1));
            }
            match text.parse::<i64>() {
                Ok(value) => value,
                Err(_) => {
                    return Err(format!(
                        "Invalid repeat value {}: use an integer, 'forever', or 'once'.",
                        python_repr(text.as_str())
                    ))
                }
            }
        }
        Value::Number(number) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .ok_or_else(|| {
                format!(
                    "Invalid repeat value {}: use an integer, 'forever', or 'once'.",
                    number
                )
            })?,
        Value::Bool(value) => i64::from(*value),
        other => {
            return Err(format!(
                "Invalid repeat value {}: use an integer, 'forever', or 'once'.",
                other
            ))
        }
    };
    Ok((value > 0).then_some(value))
}

/// Validate a job's `timezone` and return the canonical IANA key. `None`/`""`
/// mean "inherit the profile", stored as an absent key.
pub fn normalize_timezone(value: Option<&str>) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    let name = value.trim();
    if name.is_empty() {
        return Ok(None);
    }
    match name.parse::<Tz>() {
        Ok(zone) => Ok(Some(zone.to_string())),
        Err(_) => Err(format!(
            "Unknown timezone {}. Use an IANA key from `zoneinfo.available_timezones()`, \
             e.g. 'Asia/Hong_Kong'.",
            python_repr(name)
        )),
    }
}

/// Validate a job's `grace_minutes` override (`0` = never catch up).
pub fn normalize_grace_minutes(value: Option<&Value>) -> Result<Option<i64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if let Value::Bool(_) = value {
        return Err(
            "grace_minutes must be a whole number of minutes (0 = never catch up), \
             not a boolean."
                .to_owned(),
        );
    }
    let minutes = match value {
        Value::String(text) => {
            let text = text.trim();
            if text.is_empty() {
                return Ok(None);
            }
            let digits = text
                .strip_prefix('+')
                .or_else(|| text.strip_prefix('-'))
                .unwrap_or(text);
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!(
                    "grace_minutes must be a whole number of minutes, not {}.",
                    python_repr(text)
                ));
            }
            text.parse::<i64>().map_err(|_| {
                format!(
                    "grace_minutes must be a whole number of minutes, not {}.",
                    python_repr(text)
                )
            })?
        }
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                value
            } else if let Some(value) = number.as_f64() {
                if value.fract() != 0.0 {
                    return Err(format!(
                        "grace_minutes must be a whole number of minutes, not {number}."
                    ));
                }
                value as i64
            } else {
                return Err(format!(
                    "grace_minutes must be a whole number of minutes, not {number}."
                ));
            }
        }
        other => {
            return Err(format!(
                "grace_minutes must be a whole number of minutes, not {other}."
            ))
        }
    };
    if !(MIN_GRACE_MINUTES..=MAX_GRACE_MINUTES).contains(&minutes) {
        return Err(format!(
            "grace_minutes must be between {MIN_GRACE_MINUTES} and {MAX_GRACE_MINUTES} \
             (0 = never catch up), got {minutes}."
        ));
    }
    Ok(Some(minutes))
}

/// Per-job schedule knobs are validated at both the create and update doors.
pub fn validate_schedule_knobs(
    kind: &str,
    timezone: Option<&str>,
    grace_minutes: Option<&Value>,
) -> Result<(), String> {
    normalize_timezone(timezone)?;
    let minutes = normalize_grace_minutes(grace_minutes)?;
    if minutes.is_some() && kind != "cron" {
        return Err(format!(
            "grace_minutes only applies to cron schedules (a fixed wall clock that can be \
             missed); this job's schedule kind is {}.",
            python_repr(kind)
        ));
    }
    Ok(())
}

/// Validate a job's `jitter_seconds` (0 / empty clears; stored as an absent key).
pub fn normalize_jitter_seconds(value: Option<&Value>) -> Result<Option<i64>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if matches!(value, Value::Null) {
        return Ok(None);
    }
    if matches!(value, Value::Bool(_)) {
        return Err("jitter_seconds must be a whole number of seconds, not a boolean.".to_owned());
    }
    let seconds = match value {
        Value::String(text) => {
            if text.trim().is_empty() {
                return Ok(None);
            }
            if !text.trim().bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!(
                    "jitter_seconds must be a whole number of seconds, not {}.",
                    python_repr(text)
                ));
            }
            text.trim().parse::<i64>().map_err(|_| {
                format!(
                    "jitter_seconds must be a whole number of seconds, not {}.",
                    python_repr(text)
                )
            })?
        }
        Value::Number(number) => {
            if let Some(value) = number.as_i64() {
                value
            } else if let Some(value) = number.as_f64() {
                if !value.is_finite() || value.fract() != 0.0 {
                    return Err(format!(
                        "jitter_seconds must be a whole number of seconds, not {number}."
                    ));
                }
                value as i64
            } else {
                return Err(format!(
                    "jitter_seconds must be a whole number of seconds, not {number}."
                ));
            }
        }
        other => {
            return Err(format!(
                "jitter_seconds must be a whole number of seconds, not {other}."
            ))
        }
    };
    if !(0..=MAX_JITTER_SECONDS).contains(&seconds) {
        return Err(format!(
            "jitter_seconds must be between 0 and {MAX_JITTER_SECONDS} (0 = no jitter), got {seconds}."
        ));
    }
    Ok((seconds != 0).then_some(seconds))
}

fn spread_salt(home: &ProfileHome) -> String {
    let dir = store::cron_dir(home);
    #[cfg(unix)]
    if store::ensure_private_dir(&dir).is_err() {
        return String::new();
    }
    #[cfg(not(unix))]
    if fs::create_dir_all(&dir).is_err() {
        return String::new();
    }
    let path = dir.join("spread_salt");
    let created = {
        use std::fs::OpenOptions;
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(&path).ok().map(|mut file| {
            use std::io::Write;
            let mut bytes = [0u8; 16];
            OsRng.fill_bytes(&mut bytes);
            let mut text = String::with_capacity(32);
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(text, "{byte:02x}");
            }
            let _ = file.write_all(text.as_bytes());
        })
    };
    let _ = created;
    match fs::read_to_string(&path) {
        Ok(text) => text.trim_start_matches('\u{feff}').trim().to_owned(),
        Err(_) => String::new(),
    }
}

fn spread_grace_seconds(
    home: &ProfileHome,
    job: &Map<String, Value>,
    instant: DateTime<Utc>,
) -> i64 {
    if let Some(minutes) = normalize_grace_minutes(job.get("grace_minutes"))
        .ok()
        .flatten()
    {
        return minutes.saturating_mul(60).max(SPREAD_MIN_GRACE_SECONDS);
    }
    if let Some(expr) = job
        .get("schedule")
        .and_then(Value::as_object)
        .and_then(|schedule| schedule.get("expr"))
        .and_then(Value::as_str)
    {
        if let Ok(parsed) = parse_cron_expr(expr) {
            let zone = zone_for_job(home, job);
            if let Some(next) = parsed.next_after(instant, &zone) {
                let gap = next.signed_duration_since(instant).num_seconds();
                if gap > 0 {
                    return SPREAD_MIN_GRACE_SECONDS.max((gap / 2).min(SPREAD_MAX_GRACE_SECONDS));
                }
            }
        }
    }
    // Croniter cannot bound this slot (malformed expr / overflow): fall back to the
    // schedule period, exactly like `_compute_grace_seconds`.
    match schedule_cadence_seconds(home, job) {
        Some(period) => SPREAD_MIN_GRACE_SECONDS.max((period / 2).min(SPREAD_MAX_GRACE_SECONDS)),
        None => SPREAD_MIN_GRACE_SECONDS,
    }
}

fn schedule_cadence_seconds(home: &ProfileHome, job: &Map<String, Value>) -> Option<i64> {
    match schedule_kind(job) {
        "interval" => interval_minutes(job).map(|minutes| minutes.saturating_mul(60)),
        "cron" => {
            let expr = job
                .get("schedule")
                .and_then(Value::as_object)
                .and_then(|schedule| schedule.get("expr"))
                .and_then(Value::as_str)?;
            let parsed = parse_cron_expr(expr).ok()?;
            let zone = zone_for_job(home, job);
            let first = parsed.next_after(Utc::now(), &zone)?;
            let second = parsed.next_after(first, &zone)?;
            let gap = second.signed_duration_since(first).num_seconds();
            (gap > 0).then_some(gap)
        }
        _ => None,
    }
}

fn python_utc_iso(instant: DateTime<Utc>) -> String {
    let base = instant.format("%Y-%m-%dT%H:%M:%S").to_string();
    let micros = instant.timestamp_subsec_micros();
    if micros == 0 {
        format!("{base}+00:00")
    } else {
        format!("{base}.{micros:06}+00:00")
    }
}

/// Fixed late-only start offset (seconds) for one cron slot of an opted-in
/// job, deterministic in (profile salt, job id, nominal UTC slot).
pub fn spread_offset_seconds(home: &ProfileHome, job: &Map<String, Value>, instant: &str) -> i64 {
    let Some(jitter_value) = job.get("jitter_seconds").filter(|value| truthy(value)) else {
        return 0;
    };
    let jitter = match jitter_value {
        Value::Number(number) => number.as_f64().unwrap_or(0.0) as i64,
        Value::String(text) => text.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if jitter <= 0 {
        return 0;
    }
    if schedule_kind(job) != "cron" || job.get("manual_run_at") == job.get("next_run_at") {
        return 0;
    }
    let zone = zone_for_job(home, job);
    let trimmed = instant.trim();
    let time_part = trimmed
        .split_once('T')
        .or_else(|| trimmed.split_once('t'))
        .map(|(_, time)| time)
        .unwrap_or("");
    if !(time_part.ends_with('Z')
        || time_part.ends_with('z')
        || time_part.contains('+')
        || time_part.contains('-'))
    {
        return 0;
    }
    let Ok(parsed_instant) = parse_stored_iso(trimmed, &zone) else {
        return 0;
    };
    let canonical = python_utc_iso(parsed_instant);
    let grace = spread_grace_seconds(home, job, parsed_instant);
    let cap = grace - SPREAD_TICK_SLACK_SECONDS;
    let bound = jitter.min(cap.max(0));
    let id = job.get("id").and_then(Value::as_str).unwrap_or("");
    let key = format!("{}|{}|{}", spread_salt(home), id, canonical);
    let digest = Sha256::digest(key.as_bytes());
    let prefix: [u8; 8] = match digest[..8].try_into() {
        Ok(bytes) => bytes,
        Err(_) => return 0,
    };
    (u64::from_be_bytes(prefix) % (bound as u64 + 1)) as i64
}

/// True while an opted-in job's due slot is still inside its spread offset.
pub fn spread_holds(
    home: &ProfileHome,
    job: &Map<String, Value>,
    due_at: DateTime<Utc>,
    now: DateTime<Utc>,
) -> bool {
    let raw = job.get("next_run_at").and_then(Value::as_str).unwrap_or("");
    let offset = spread_offset_seconds(home, job, raw);
    offset > 0 && now.signed_duration_since(due_at) < ChronoDuration::seconds(offset)
}

/// Accept a job id or a list of ids; anything else is None.
pub fn normalize_context_from(value: Option<&Value>) -> Option<Vec<String>> {
    let value = value?;
    let items: Vec<&Value> = match value {
        Value::String(_) => vec![value],
        Value::Array(items) => items.iter().collect(),
        _ => return None,
    };
    let normalized: Vec<String> = items
        .into_iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect();
    (!normalized.is_empty()).then_some(normalized)
}

/// True when the record carries any operator-facing pause signal.
pub fn has_pause_marker(job: &Map<String, Value>) -> bool {
    text_field(job, "state").trim() == "paused" || job.get("paused_at").is_some_and(truthy)
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

/// Operator-facing state derived from `enabled`: an enabled job never displays
/// as paused; terminal states are preserved regardless.
pub fn effective_job_state(job: &Map<String, Value>) -> String {
    let stored = text_field(job, "state").trim();
    if stored == "completed" || stored == "error" {
        return stored.to_owned();
    }
    let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    if !enabled {
        if has_pause_marker(job) || stored == "paused" {
            return "paused".to_owned();
        }
        return if stored.is_empty() {
            "paused".to_owned()
        } else {
            stored.to_owned()
        };
    }
    if stored == "paused" || job.get("paused_at").is_some_and(truthy) {
        return "scheduled".to_owned();
    }
    if stored.is_empty() {
        "scheduled".to_owned()
    } else {
        stored.to_owned()
    }
}

/// Validate create-paused fields and return the reason to store.
pub fn validate_pause_request(
    paused: bool,
    paused_reason: Option<&Value>,
) -> Result<Option<String>, String> {
    let reason = match paused_reason {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        Some(_) => return Err("paused_reason must be a string.".to_owned()),
    };
    if reason.is_some() && !paused {
        return Err("paused_reason requires paused=True.".to_owned());
    }
    if !paused {
        return Ok(None);
    }
    Ok(Some(
        reason
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| PAUSED_REASON_DEFAULT.to_owned()),
    ))
}

/// Oracle `cron.jobs_invariants.validate_pause_options`: strict create/update pause inputs.
/// A paused job without an explicit reason gets the operator-approval default.
pub fn validate_pause_options(
    paused: Option<&Value>,
    paused_reason: Option<&Value>,
) -> Result<(bool, Option<String>), String> {
    let paused = match paused {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => return Err("paused must be a boolean.".to_owned()),
    };
    let reason = match paused_reason {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.trim().to_owned()),
        Some(_) => return Err("paused_reason must be a string.".to_owned()),
    };
    if reason.is_some() && !paused {
        return Err("paused_reason requires paused=True.".to_owned());
    }
    if !paused {
        return Ok((false, None));
    }
    Ok((
        true,
        Some(
            reason
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| PAUSED_REASON_DEFAULT.to_owned()),
        ),
    ))
}

/// Oracle `cron.jobs._IMMUTABLE_JOB_FIELDS`: the first supplied immutable field, if any.
pub fn immutable_update_field(arguments: &Value) -> Option<&'static str> {
    let object = arguments.as_object()?;
    ["id", "paused_draft"]
        .into_iter()
        .find(|field| object.contains_key(*field))
}

/// Refusal for pausing a job with nothing scheduled.
pub fn pause_refusal(name: &str) -> String {
    format!("Cannot pause '{name}': it has finished and has no scheduled runs left.")
}

/// Refusal for resuming an expired one-shot.
pub fn resume_past_oneshot_refusal(run_at: &str, skip_missed: bool) -> String {
    format!(
        "Cannot resume: one-shot time {run_at} is in the past (grace window: {}s) \
         and will never fire.",
        if skip_missed {
            0
        } else {
            ONESHOT_GRACE_SECONDS
        }
    )
}

/// Prepend each `context_from` job's latest usable output to `prompt`.
///
/// `"self"` means the job's own id, giving continuity across runs.
/// Prefers the oracle's `cron/output/<job_id>/*.md` archives and falls back to
/// the run ledger's latest non-silent successful response.
pub fn inject_context_from(
    home: &ProfileHome,
    job: &Map<String, Value>,
    prompt: &str,
) -> (String, bool) {
    let Some(refs) = normalize_context_from(job.get("context_from")) else {
        return (prompt.to_owned(), false);
    };
    let own_id = job_id_of(job);
    let mut prompt = prompt.to_owned();
    let mut injected = false;
    for reference in refs {
        let source_id = if reference.eq_ignore_ascii_case("self") {
            own_id.to_owned()
        } else {
            reference
        };
        if source_id.is_empty()
            || !source_id
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            continue;
        }
        let Some(latest) = latest_job_output(home, &source_id) else {
            continue;
        };
        let latest = clip_context(&latest);
        let is_self = source_id == own_id;
        prompt = if is_self {
            format!(
                "## Your previous run's output\n\
                 The following is this job's most recent non-silent output from a previous \
                 run. Use it for continuity: avoid repeating what was already reported, and \
                 continue where the last run left off.\n\n```\n{latest}\n```\n\n{prompt}"
            )
        } else {
            format!(
                "## Output from job '{source_id}'\n\
                 The following is the most recent output from a preceding cron job. Use it \
                 as context for your analysis.\n\n```\n{latest}\n```\n\n{prompt}"
            )
        };
        injected = true;
    }
    (prompt, injected)
}

const MAX_CONTEXT_CHARS: usize = 8000;

fn clip_context(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= MAX_CONTEXT_CHARS {
        return text.to_owned();
    }
    let keep = MAX_CONTEXT_CHARS / 2;
    let omitted = chars.len() - 2 * keep;
    let head: String = chars[..keep].iter().collect();
    let tail: String = chars[chars.len() - keep..].iter().collect();
    format!("{head}\n\n[... {omitted} chars omitted ...]\n\n{tail}")
}

fn latest_job_output(home: &ProfileHome, job_id: &str) -> Option<String> {
    let directory = home.home.join("cron").join("output").join(job_id);
    if let Ok(entries) = fs::read_dir(&directory) {
        let mut archives: Vec<(std::time::SystemTime, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let path = entry.path();
                if path.extension().and_then(|value| value.to_str()) != Some("md") {
                    return None;
                }
                let modified = entry.metadata().ok()?.modified().ok()?;
                Some((modified, path))
            })
            .collect();
        archives.sort_by(|left, right| right.0.cmp(&left.0));
        for (_, path) in archives {
            let Ok(Some(text)) = store::read_bounded_text(&path, 1024 * 1024) else {
                continue;
            };
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            if archive_is_silent(text) {
                continue;
            }
            if let Some(answer) = archive_answer(text) {
                return Some(answer);
            }
        }
    }
    let executions = store::read_executions(home).ok()?;
    executions
        .into_iter()
        .rev()
        .find(|record| {
            record.job_id == job_id
                && record.status == RunStatus::Ok
                && !record.silent
                && record
                    .delivery_payload
                    .as_deref()
                    .is_some_and(|text| !text.trim().is_empty())
        })
        .and_then(|record| record.delivery_payload)
}

fn archive_is_silent(candidate: &str) -> bool {
    if !candidate.starts_with("# Cron Job:") {
        return false;
    }
    let header = candidate
        .split("\n---\n")
        .next()
        .unwrap_or(candidate)
        .split("\n## Prompt")
        .next()
        .unwrap_or(candidate);
    header.lines().any(|line| {
        line.starts_with("**Status:** no_change")
            || line.starts_with("**Status:** silent")
            || line.contains("Script gate returned `wakeAgent=false`")
    })
}

fn archive_answer(candidate: &str) -> Option<String> {
    let answer = match candidate.rfind("## Response") {
        Some(index) => candidate[index + "## Response".len()..].trim(),
        None if candidate.contains("# Cron Job:") => candidate
            .split("\n---\n")
            .nth(1)
            .map(str::trim)
            .unwrap_or(""),
        None => candidate.trim(),
    };
    if answer.is_empty() || is_silence_response(answer) {
        return None;
    }
    Some(answer.to_owned())
}

fn is_silence_response(text: &str) -> bool {
    const SILENT: &[&str] = &[
        "[silent]", "silent", "no_reply", "no reply", "[静默]", "静默", "[沉默]", "沉默", "[审核]",
        "审核",
    ];
    const BRACKETED: &[&str] = &["[silent]", "[静默]", "[沉默]", "[审核]"];
    let strip = |line: &str| {
        line.trim()
            .trim_matches('`')
            .trim_matches('*')
            .trim()
            .to_lowercase()
    };
    let trimmed = text.trim().to_lowercase();
    if SILENT.contains(&trimmed.as_str()) {
        return true;
    }
    let first = text
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(strip)
        .unwrap_or_default();
    if BRACKETED.iter().any(|marker| trimmed.starts_with(marker)) {
        return true;
    }
    let last = text
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .map(strip);
    SILENT.contains(&first.as_str()) || last.is_some_and(|line| SILENT.contains(&line.as_str()))
}

// ── Due selection and bookkeeping ──────────────────────────────────────────

fn job_id_of(job: &Map<String, Value>) -> &str {
    text_field(job, "id")
}

fn job_name(job: &Map<String, Value>) -> String {
    let stored = text_field(job, "name").trim();
    if !stored.is_empty() {
        return stored.to_owned();
    }
    let prompt = text_field(job, "prompt").trim();
    if !prompt.is_empty() {
        return prompt.chars().take(50).collect();
    }
    let script = text_field(job, "script").trim();
    if !script.is_empty() {
        return script.chars().take(50).collect();
    }
    "cron job".to_owned()
}

fn text_field<'a>(job: &'a Map<String, Value>, key: &str) -> &'a str {
    job.get(key).and_then(Value::as_str).unwrap_or("")
}

fn optional_text<'a>(job: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    job.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn bool_field(job: &Map<String, Value>, key: &str) -> bool {
    job.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn schedule_kind(job: &Map<String, Value>) -> &str {
    job.get("schedule")
        .and_then(Value::as_object)
        .and_then(|schedule| schedule.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("")
}

fn repeat_times(job: &Map<String, Value>) -> Option<i64> {
    job.get("repeat")
        .and_then(Value::as_object)
        .and_then(|repeat| repeat.get("times"))
        .and_then(Value::as_i64)
        .filter(|times| *times > 0)
}

fn repeat_completed(job: &Map<String, Value>) -> i64 {
    job.get("repeat")
        .and_then(Value::as_object)
        .and_then(|repeat| repeat.get("completed"))
        .and_then(Value::as_i64)
        .unwrap_or(0)
}

fn repeat_allows(job: &Map<String, Value>) -> bool {
    match repeat_times(job) {
        Some(times) => repeat_completed(job) < times,
        None => true,
    }
}

fn is_runnable(job: &Map<String, Value>) -> bool {
    let enabled = job.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    enabled && !has_pause_marker(job)
}

fn is_terminal(job: &Map<String, Value>) -> bool {
    let state = text_field(job, "state").trim();
    match state {
        "completed" => true,
        // A recurring job in `error` still has future occurrences; treat it as
        // recoverable exactly like the oracle does.
        "error" => !matches!(schedule_kind(job), "interval" | "cron"),
        _ => false,
    }
}

fn job_due(home: &ProfileHome, job: &Map<String, Value>, now: DateTime<Utc>) -> bool {
    if is_terminal(job) || !is_runnable(job) || !repeat_allows(job) {
        return false;
    }
    if !matches!(schedule_kind(job), "once" | "interval" | "cron") {
        return false;
    }
    let Some(next_run_at) = optional_text(job, "next_run_at") else {
        return false;
    };
    let zone = zone_for_job(home, job);
    match parse_stored_iso(next_run_at, &zone) {
        Ok(instant) => instant <= now && !spread_holds(home, job, instant, now),
        Err(_) => false,
    }
}

/// Persist the schedule advance that makes a job unclaimable by a second tick.
fn claim_bookkeeping(home: &ProfileHome, job: &mut Map<String, Value>, now: DateTime<Utc>) {
    let zone = zone_for_job(home, job);
    match schedule_kind(job) {
        "interval" => {
            if let Some(minutes) = interval_minutes(job) {
                if let Some(duration) = ChronoDuration::try_minutes(minutes) {
                    if let Some(next) = now.checked_add_signed(duration) {
                        job.insert(
                            "next_run_at".to_owned(),
                            Value::String(zone.format_iso(next)),
                        );
                    }
                }
            }
            if text_field(job, "state").trim() == "error" {
                job.insert("state".to_owned(), Value::String("scheduled".to_owned()));
            }
        }
        "cron" => {
            if let Some(next) = next_recurring_run(home, job, now) {
                job.insert("next_run_at".to_owned(), Value::String(next));
            }
            if text_field(job, "state").trim() == "error" {
                job.insert("state".to_owned(), Value::String("scheduled".to_owned()));
            }
        }
        "once" => {
            job.insert("next_run_at".to_owned(), Value::Null);
        }
        _ => {}
    }
}

/// Stamp the completed outcome, bump the repeat counter, and re-arm or retire
/// the record. Mirrors `cron/jobs.py::mark_job_run` for the bounded schedule
/// kinds this store supports.
fn finish_bookkeeping(
    home: &ProfileHome,
    job: &mut Map<String, Value>,
    record: &RunRecord,
    ended: DateTime<Utc>,
) {
    let zone = zone_for_job(home, job);
    let ended_iso = zone.format_iso(ended);
    job.insert("last_run_at".to_owned(), Value::String(ended_iso.clone()));
    job.insert(
        "last_status".to_owned(),
        Value::String(record.status.as_str().to_owned()),
    );
    job.insert("last_run_silent".to_owned(), Value::Bool(record.silent));

    let cancelled = matches!(record.status, RunStatus::Cancelled | RunStatus::Interrupted);
    if record.status == RunStatus::Ok {
        job.insert("last_error".to_owned(), Value::Null);
        job.insert("last_fire_error".to_owned(), Value::Null);
        job.insert("failure_streak".to_owned(), Value::from(0));
    } else if !cancelled {
        let detail = record
            .error
            .clone()
            .unwrap_or_else(|| "run failed".to_owned());
        job.insert("last_error".to_owned(), Value::String(detail.clone()));
        let streak = job
            .get("failure_streak")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            .saturating_add(1);
        job.insert("failure_streak".to_owned(), Value::from(streak));
        job.insert(
            "last_failure".to_owned(),
            serde_json::json!({"at": ended_iso, "detail": detail}),
        );
    }

    let completed = repeat_completed(job).saturating_add(1);
    if let Some(repeat) = job.get_mut("repeat").and_then(Value::as_object_mut) {
        repeat.insert("completed".to_owned(), Value::from(completed));
    }
    let exhausted = repeat_times(job).is_some_and(|times| completed >= times);
    if exhausted {
        job.insert("enabled".to_owned(), Value::Bool(false));
        job.insert("state".to_owned(), Value::String("completed".to_owned()));
        job.insert("next_run_at".to_owned(), Value::Null);
        return;
    }

    let paused = text_field(job, "state").trim() == "paused"
        || !text_field(job, "paused_at").trim().is_empty();
    match schedule_kind(job) {
        "interval" => {
            let next = interval_minutes(job)
                .and_then(ChronoDuration::try_minutes)
                .and_then(|duration| ended.checked_add_signed(duration));
            if let Some(next) = next {
                job.insert(
                    "next_run_at".to_owned(),
                    Value::String(zone.format_iso(next)),
                );
                if !paused {
                    job.insert("state".to_owned(), Value::String("scheduled".to_owned()));
                }
            }
        }
        "once" => {
            // `_advance_after_run` passes the run time as `last_run_at`, so a
            // one-shot has no eligible next occurrence and retires after one
            // fire (re-arm only happens through an explicit `rearm_oneshot`).
            job.insert("enabled".to_owned(), Value::Bool(false));
            job.insert("state".to_owned(), Value::String("completed".to_owned()));
            job.insert("next_run_at".to_owned(), Value::Null);
        }
        "cron" => {
            match next_recurring_run(home, job, ended) {
                Some(next) => {
                    job.insert("next_run_at".to_owned(), Value::String(next));
                    if !paused {
                        job.insert("state".to_owned(), Value::String("scheduled".to_owned()));
                    }
                }
                None => {
                    // Recurring compute failure is transient state, never a
                    // silent completion (the schedule still exists).
                    job.insert("state".to_owned(), Value::String("error".to_owned()));
                    if text_field(job, "last_error").trim().is_empty() {
                        job.insert(
                            "last_error".to_owned(),
                            Value::String(
                                "Failed to compute next run for recurring schedule.".to_owned(),
                            ),
                        );
                    }
                }
            }
        }
        _ => {}
    }
}

fn interval_minutes(job: &Map<String, Value>) -> Option<i64> {
    job.get("schedule")
        .and_then(Value::as_object)
        .and_then(|schedule| schedule.get("minutes"))
        .and_then(Value::as_i64)
        .filter(|minutes| *minutes > 0)
}

/// Next occurrence for an interval/cron job strictly after `after`, formatted
/// in the job's pinned zone (cron) or that zone's offset (interval).
fn next_recurring_run(
    home: &ProfileHome,
    job: &Map<String, Value>,
    after: DateTime<Utc>,
) -> Option<String> {
    let schedule = job.get("schedule").and_then(Value::as_object)?;
    let zone = zone_for_job(home, job);
    match schedule.get("kind").and_then(Value::as_str) {
        Some("interval") => {
            let minutes = schedule.get("minutes").and_then(Value::as_i64)?;
            if minutes <= 0 {
                return None;
            }
            let duration = ChronoDuration::try_minutes(minutes)?;
            let next = after.checked_add_signed(duration)?;
            Some(zone.format_iso(next))
        }
        Some("cron") => {
            let expr = schedule.get("expr").and_then(Value::as_str)?;
            let parsed = parse_cron_expr(expr).ok()?;
            parsed
                .next_after(after, &zone)
                .map(|next| zone.format_iso_secs(next))
        }
        _ => None,
    }
}

// ── Execution ──────────────────────────────────────────────────────────────

fn resolve_route(home: &ProfileHome, job: &Map<String, Value>) -> Result<ProviderRoute, String> {
    let config = crate::config::load(home, false)
        .map_err(|error| format!("cannot load the profile configuration: {error}"))?;
    let registry = provider::default_provider_registry();
    provider::resolve_route_with_base_url(
        &registry,
        &config,
        optional_text(job, "provider"),
        optional_text(job, "model"),
        optional_text(job, "base_url"),
    )
    .map_err(|error| {
        format!(
            "no provider route is configured for this profile ({error}); \
             set model.provider/model.default in config.yaml or pin provider/model on the job"
        )
    })
}

pub(crate) fn script_timeout(job: &Map<String, Value>) -> Duration {
    let seconds = job_timeout(job)
        .or_else(|| env_timeout("HERMES_CRON_SCRIPT_TIMEOUT"))
        .unwrap_or(DEFAULT_SCRIPT_TIMEOUT_SECONDS)
        .max(1);
    Duration::from_secs(seconds)
}

pub(crate) fn agent_timeout(job: &Map<String, Value>) -> Option<Duration> {
    let seconds = job_timeout(job)
        .or_else(|| env_timeout("HERMES_CRON_TIMEOUT"))
        .unwrap_or(DEFAULT_AGENT_TIMEOUT_SECONDS);
    if seconds == 0 {
        None
    } else {
        Some(Duration::from_secs(seconds))
    }
}

fn job_timeout(job: &Map<String, Value>) -> Option<u64> {
    ["timeout_seconds", "timeout"]
        .iter()
        .find_map(|key| job.get(*key).and_then(Value::as_u64))
}

fn env_timeout(key: &str) -> Option<u64> {
    env::var(key)
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn fresh_execution_id() -> String {
    let mut rng = OsRng;
    let mut bytes = [0u8; 16];
    rng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Linux `starttime` from `/proc/<pid>/stat` (field 22), used to tell a live
/// worker apart from a recycled PID after a restart.
pub(crate) fn process_start_time(pid: u32) -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let after_comm = stat.rsplit_once(')')?.1;
        after_comm.split_whitespace().nth(19)?.parse().ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

// ── Time and schedules ─────────────────────────────────────────────────────

#[derive(Clone)]
pub enum Zone {
    Named(Tz),
    Local,
}

impl Zone {
    pub(crate) fn now_iso(&self) -> String {
        self.format_iso(Utc::now())
    }

    pub(crate) fn format_iso(&self, instant: DateTime<Utc>) -> String {
        match self {
            Self::Named(zone) => instant
                .with_timezone(zone)
                .to_rfc3339_opts(SecondsFormat::Micros, false),
            Self::Local => instant
                .with_timezone(&Local)
                .to_rfc3339_opts(SecondsFormat::Micros, false),
        }
    }

    /// Whole-second ISO-8601; the format a cron occurrence is stored in.
    pub(crate) fn format_iso_secs(&self, instant: DateTime<Utc>) -> String {
        match self {
            Self::Named(zone) => instant
                .with_timezone(zone)
                .to_rfc3339_opts(SecondsFormat::Secs, false),
            Self::Local => instant
                .with_timezone(&Local)
                .to_rfc3339_opts(SecondsFormat::Secs, false),
        }
    }

    pub(crate) fn format_display(&self, instant: DateTime<Utc>) -> String {
        match self {
            Self::Named(zone) => instant
                .with_timezone(zone)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
            Self::Local => instant
                .with_timezone(&Local)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
        }
    }

    pub(crate) fn local_to_utc(&self, naive: NaiveDateTime) -> Result<DateTime<Utc>, String> {
        match self {
            Self::Named(zone) => match zone.from_local_datetime(&naive) {
                LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
                LocalResult::Ambiguous(first, _second) => Ok(first.with_timezone(&Utc)),
                LocalResult::None => {
                    Err("that local wall time does not exist in the pinned timezone".to_owned())
                }
            },
            Self::Local => match Local.from_local_datetime(&naive) {
                LocalResult::Single(value) => Ok(value.with_timezone(&Utc)),
                LocalResult::Ambiguous(first, _second) => Ok(first.with_timezone(&Utc)),
                LocalResult::None => {
                    Err("that local wall time does not exist in the profile timezone".to_owned())
                }
            },
        }
    }
}

pub(crate) fn profile_zone(home: &ProfileHome) -> Zone {
    if let Ok(name) = env::var("HERMES_TIMEZONE") {
        let name = name.trim();
        if !name.is_empty() {
            if let Ok(zone) = name.parse::<Tz>() {
                return Zone::Named(zone);
            }
        }
    }
    if let Ok(text) = fs::read_to_string(home.config_path()) {
        if let Ok(serde_yaml::Value::Mapping(map)) =
            serde_yaml::from_str::<serde_yaml::Value>(&text)
        {
            if let Some(serde_yaml::Value::String(name)) =
                map.get(serde_yaml::Value::String("timezone".to_owned()))
            {
                let name = name.trim();
                if !name.is_empty() {
                    if let Ok(zone) = name.parse::<Tz>() {
                        return Zone::Named(zone);
                    }
                }
            }
        }
    }
    Zone::Local
}

pub(crate) fn zone_for_job(home: &ProfileHome, job: &Map<String, Value>) -> Zone {
    if let Some(name) = optional_text(job, "timezone") {
        if let Ok(zone) = name.parse::<Tz>() {
            return Zone::Named(zone);
        }
    }
    profile_zone(home)
}

#[derive(Clone, Debug)]
pub struct ParsedInstant {
    pub instant: DateTime<Utc>,
    pub formatted: String,
    pub display: String,
}

pub(crate) fn parse_iso_instant(schedule: &str, zone: &Zone) -> Result<ParsedInstant, String> {
    if let Some(parsed) = parse_offset_datetime(schedule) {
        let formatted = parsed.to_rfc3339_opts(SecondsFormat::AutoSi, false);
        return Ok(ParsedInstant {
            instant: parsed.with_timezone(&Utc),
            display: parsed.format("%Y-%m-%d %H:%M").to_string(),
            formatted,
        });
    }
    if let Some(naive) = parse_naive_datetime(schedule) {
        let instant = zone.local_to_utc(naive)?;
        let formatted = zone.format_iso(instant);
        return Ok(ParsedInstant {
            instant,
            display: zone.format_display(instant),
            formatted,
        });
    }
    Err("input is not a recognized ISO-8601 timestamp".to_owned())
}

fn parse_offset_datetime(text: &str) -> Option<DateTime<chrono::FixedOffset>> {
    let normalized = normalize_offset_text(text);
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S%.f%:z",
        "%Y-%m-%dT%H:%M:%S%:z",
        "%Y-%m-%dT%H:%M%:z",
        "%Y-%m-%d %H:%M:%S%.f%:z",
        "%Y-%m-%d %H:%M:%S%:z",
        "%Y-%m-%d %H:%M%:z",
    ];
    for format in FORMATS {
        if let Ok(parsed) = DateTime::parse_from_str(&normalized, format) {
            return Some(parsed);
        }
    }
    None
}

fn parse_naive_datetime(text: &str) -> Option<NaiveDateTime> {
    const FORMATS: &[&str] = &[
        "%Y-%m-%dT%H:%M:%S%.f",
        "%Y-%m-%dT%H:%M:%S",
        "%Y-%m-%dT%H:%M",
        "%Y-%m-%d %H:%M:%S%.f",
        "%Y-%m-%d %H:%M:%S",
        "%Y-%m-%d %H:%M",
    ];
    for format in FORMATS {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed);
        }
    }
    NaiveDate::parse_from_str(text, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
}

fn normalize_offset_text(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(prefix) = trimmed
        .strip_suffix('Z')
        .or_else(|| trimmed.strip_suffix('z'))
    {
        return format!("{prefix}+00:00");
    }
    let bytes = trimmed.as_bytes();
    let mut position = None;
    for index in (11..bytes.len()).rev() {
        if bytes[index] == b'+' || bytes[index] == b'-' {
            position = Some(index);
            break;
        }
    }
    let Some(position) = position else {
        return trimmed.to_owned();
    };
    let (head, offset) = trimmed.split_at(position);
    let sign = &offset[..1];
    let mut digits = offset[1..].replace(':', "");
    match digits.len() {
        2 => digits.push_str(":00"),
        4 => digits.insert(2, ':'),
        _ => return trimmed.to_owned(),
    }
    format!("{head}{sign}{digits}")
}

pub(crate) fn parse_stored_iso(value: &str, zone: &Zone) -> Result<DateTime<Utc>, String> {
    parse_iso_instant(value, zone).map(|parsed| parsed.instant)
}

pub(crate) fn compute_next_run(
    home: &ProfileHome,
    job: &Map<String, Value>,
) -> Result<String, String> {
    let schedule = job
        .get("schedule")
        .and_then(Value::as_object)
        .ok_or_else(|| "job has no stored schedule".to_owned())?;
    let kind = schedule.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "once" => {
            let run_at = schedule
                .get("run_at")
                .and_then(Value::as_str)
                .ok_or_else(|| "one-shot schedule has no run_at".to_owned())?;
            let zone = zone_for_job(home, job);
            let instant = parse_stored_iso(run_at, &zone)?;
            if Utc::now().signed_duration_since(instant)
                > ChronoDuration::seconds(ONESHOT_GRACE_SECONDS)
            {
                return Err(format!(
                    "Requested one-shot time {run_at} is more than {ONESHOT_GRACE_SECONDS}s \
                     in the past and cannot be scheduled."
                ));
            }
            Ok(run_at.to_owned())
        }
        "interval" => {
            let minutes = schedule
                .get("minutes")
                .and_then(Value::as_i64)
                .ok_or_else(|| "interval schedule has no minutes".to_owned())?;
            let duration = ChronoDuration::try_minutes(minutes)
                .ok_or_else(|| "interval is too large".to_owned())?;
            let next = Utc::now()
                .checked_add_signed(duration)
                .ok_or_else(|| "interval is too large".to_owned())?;
            Ok(profile_zone(home).format_iso(next))
        }
        "cron" => {
            let expr = schedule
                .get("expr")
                .and_then(Value::as_str)
                .ok_or_else(|| "cron schedule has no expression".to_owned())?;
            let parsed = parse_cron_expr(expr)
                .map_err(|error| format!("Invalid cron expression '{expr}': {error}"))?;
            let zone = zone_for_job(home, job);
            parsed
                .next_after(Utc::now(), &zone)
                .map(|instant| zone.format_iso_secs(instant))
                .ok_or_else(|| "cron schedule has no future occurrence".to_owned())
        }
        _ => Err(
            "this job's schedule kind is not supported by this offline candidate; \
             edit the schedule to an interval, one-shot delay, ISO timestamp, or cron expression"
                .to_owned(),
        ),
    }
}
