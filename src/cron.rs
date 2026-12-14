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
    DateTime, Duration as ChronoDuration, Local, LocalResult, NaiveDate, NaiveDateTime,
    SecondsFormat, TimeZone, Utc,
};
use chrono_tz::Tz;
use rand::rngs::OsRng;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::env;
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::{self, ProviderRoute};
use crate::tools::CancelToken;
use runner::ExecutionOutput;

pub(crate) mod cancel;
pub mod delivery;
pub mod missed;
pub mod ownership;
pub mod retry;
pub(crate) mod runner;
pub(crate) mod store;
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
pub(crate) const ONESHOT_GRACE_SECONDS: i64 = 120;

/// How long `cancel` waits for a signalled worker to publish its terminal
/// record before it records the cancellation itself.
const CANCEL_GRACE: Duration = Duration::from_secs(3);

const DEFAULT_SCRIPT_TIMEOUT_SECONDS: u64 = 3600;
const DEFAULT_AGENT_TIMEOUT_SECONDS: u64 = 600;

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
        if !no_agent {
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
        let no_agent = bool_field(&claim.job, "no_agent");
        let output: ExecutionOutput = if no_agent {
            runner::execute(
                &self.home,
                &claim.job,
                claim.extra_prompt.as_deref(),
                None,
                &claim.live,
            )
        } else {
            match resolve_route(&self.home, &claim.job) {
                Ok(route) => runner::execute(
                    &self.home,
                    &claim.job,
                    claim.extra_prompt.as_deref(),
                    Some(route),
                    &claim.live,
                ),
                Err(message) => ExecutionOutput::failure(format!(
                    "No provider route is configured for this cron job: {message}. \
                     The job was not run and no answer was produced."
                )),
            }
        };
        let mut record = claim.record;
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

        let fallback = record.clone();
        match self.finish(&claim.live, record) {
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
    let state = text_field(job, "state").trim();
    let paused_at = text_field(job, "paused_at").trim();
    enabled && paused_at.is_empty() && state != "paused" && state != "completed"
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
    if !matches!(schedule_kind(job), "once" | "interval") {
        return false;
    }
    let Some(next_run_at) = optional_text(job, "next_run_at") else {
        return false;
    };
    let zone = zone_for_job(home, job);
    match parse_stored_iso(next_run_at, &zone) {
        Ok(instant) => instant <= now,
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
            let run_at = job
                .get("schedule")
                .and_then(Value::as_object)
                .and_then(|schedule| schedule.get("run_at"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            // A one-shot that declares a repeat budget re-arms its instant until
            // the budget is spent; without one it retires after a single fire,
            // matching the oracle's past-one-shot completion.
            match (run_at, repeat_times(job)) {
                (Some(run_at), Some(_)) => {
                    job.insert("next_run_at".to_owned(), Value::String(run_at));
                    if !paused {
                        job.insert("state".to_owned(), Value::String("scheduled".to_owned()));
                    }
                }
                _ => {
                    job.insert("enabled".to_owned(), Value::Bool(false));
                    job.insert("state".to_owned(), Value::String("completed".to_owned()));
                    job.insert("next_run_at".to_owned(), Value::Null);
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
pub(crate) enum Zone {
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

#[derive(Clone)]
pub(crate) struct ParsedInstant {
    pub(crate) instant: DateTime<Utc>,
    pub(crate) formatted: String,
    pub(crate) display: String,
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
        _ => Err(
            "this job's schedule kind is not supported by this offline candidate; \
             edit the schedule to an interval, one-shot delay, or ISO timestamp"
                .to_owned(),
        ),
    }
}
