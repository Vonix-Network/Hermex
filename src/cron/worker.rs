//! Worker bootstrap seam.
//!
//! A detached cron worker is a separate process that opens the job store,
//! adopts one claimed run, executes it, and publishes the terminal record.
//! This module defines the two pieces that seam needs and that the gateway
//! can test without spawning anything: the [`JobWorker`] trait (with a run
//! outcome mapped to a four-way turn verdict) and the environment snapshot a
//! spawned worker would inherit.

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::path::PathBuf;
use std::process::Command;

use super::{
    bool_field, fresh_execution_id, job_name, optional_text, RunOutcome, RunRecord, RunStatus,
    RunTrigger,
};
use crate::home::ProfileHome;
use crate::tools::CancelToken;

const MAX_TAIL_CHARS: usize = 2048;

pub const ENV_PROFILE_HOME: &str = "HERMES_HOME";
pub const ENV_PROFILE: &str = "HERMES_PROFILE";
pub const ENV_SESSION_ID: &str = "HERMES_SESSION_ID";
pub const ENV_CRON_JOB_ID: &str = "HERMES_CRON_JOB_ID";

/// A job as the worker sees it: the stable fields plus the raw stored record
/// for anything provider-specific.
#[derive(Clone, Debug)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub no_agent: bool,
    pub script: Option<String>,
    pub prompt: Option<String>,
    pub fields: Map<String, Value>,
}

impl Job {
    pub fn from_value(value: &Map<String, Value>) -> Self {
        Self {
            id: value
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            name: job_name(value),
            no_agent: bool_field(value, "no_agent"),
            script: optional_text(value, "script").map(str::to_owned),
            prompt: optional_text(value, "prompt").map(str::to_owned),
            fields: value.clone(),
        }
    }

    pub fn text(&self, key: &str) -> &str {
        self.fields
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
    }
}

/// Four-way classification of a finished turn. The gateway records these on
/// the run and uses them for failure alerts and retry gating.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnVerdict {
    Ok,
    Error,
    Cancelled,
    Timeout,
}

impl TurnVerdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
        }
    }

    pub fn status(self) -> RunStatus {
        match self {
            Self::Ok => RunStatus::Ok,
            Self::Error => RunStatus::Error,
            Self::Cancelled => RunStatus::Cancelled,
            Self::Timeout => RunStatus::Timeout,
        }
    }

    /// A run that never completed normally (including interrupted/missed
    /// bookkeeping rows) is a failure from the worker's point of view.
    pub fn from_status(status: RunStatus) -> Self {
        match status {
            RunStatus::Ok => Self::Ok,
            RunStatus::Cancelled => Self::Cancelled,
            RunStatus::Timeout => Self::Timeout,
            RunStatus::Running | RunStatus::Error | RunStatus::Missed | RunStatus::Interrupted => {
                Self::Error
            }
        }
    }
}

pub fn turn_verdict(record: &RunRecord) -> TurnVerdict {
    TurnVerdict::from_status(record.status)
}

/// The worker execution seam. The scheduler's detached worker implements this
/// around a real agent/script run; tests use [`DeterministicWorker`].
pub trait JobWorker {
    fn run(&self, job: &Job, cancel: &CancelToken) -> RunOutcome;
}

/// A worker with no side effects: it publishes exactly the configured
/// verdict, exit code, and stdout. Cancellation always wins over the
/// configured verdict, as it does for a real worker.
#[derive(Clone, Debug)]
pub struct DeterministicWorker {
    pub verdict: TurnVerdict,
    pub stdout: String,
    pub exit_code: Option<i32>,
    pub error: Option<String>,
}

impl DeterministicWorker {
    pub fn ok(stdout: impl Into<String>) -> Self {
        Self {
            verdict: TurnVerdict::Ok,
            stdout: stdout.into(),
            exit_code: Some(0),
            error: None,
        }
    }

    pub fn error(exit_code: i32, message: impl Into<String>) -> Self {
        Self {
            verdict: TurnVerdict::Error,
            stdout: String::new(),
            exit_code: Some(exit_code),
            error: Some(message.into()),
        }
    }

    pub fn timeout(exit_code: Option<i32>, message: impl Into<String>) -> Self {
        Self {
            verdict: TurnVerdict::Timeout,
            stdout: String::new(),
            exit_code,
            error: Some(message.into()),
        }
    }

    pub fn cancelled() -> Self {
        Self {
            verdict: TurnVerdict::Cancelled,
            stdout: String::new(),
            exit_code: None,
            error: None,
        }
    }
}

impl JobWorker for DeterministicWorker {
    fn run(&self, job: &Job, cancel: &CancelToken) -> RunOutcome {
        let verdict = if cancel.is_cancelled() {
            TurnVerdict::Cancelled
        } else {
            self.verdict
        };
        let status = verdict.status();
        let stdout = self.stdout.clone();
        let mut record = RunRecord::new(
            job.id.clone(),
            job.name.clone(),
            fresh_execution_id(),
            RunTrigger::Manual,
            Utc::now().to_rfc3339_opts(SecondsFormat::Micros, false),
        );
        record.status = status;
        record.exit_code = self.exit_code;
        record.stdout_bytes = stdout.len() as u64;
        record.stdout_tail = tail_chars(&stdout, MAX_TAIL_CHARS);
        record.error = match verdict {
            TurnVerdict::Ok => None,
            TurnVerdict::Cancelled => Some("cancelled on request".to_owned()),
            TurnVerdict::Error | TurnVerdict::Timeout => self
                .error
                .clone()
                .or_else(|| Some(format!("worker finished with {status:?}"))),
        };
        record.delivery_payload =
            (verdict == TurnVerdict::Ok && !stdout.trim().is_empty()).then(|| stdout.clone());
        record.delivery_kind = if record.delivery_payload.is_some() {
            "stdout".to_owned()
        } else {
            "none".to_owned()
        };
        record.silent = record.delivery_payload.is_none();
        record.ended_at = Some(record.started_at.clone());
        RunOutcome {
            executed: true,
            record: Some(record),
            skipped: None,
            provider_unavailable: false,
        }
    }
}

/// The environment a detached worker would be spawned with. Profile home and
/// name locate the store; session id and job id keep the worker's writes and
/// logs attributable to the firing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkerEnv {
    pub profile_home: PathBuf,
    pub profile: String,
    pub session_id: String,
    pub job_id: String,
}

impl WorkerEnv {
    pub fn new(
        home: &ProfileHome,
        session_id: impl Into<String>,
        job_id: impl Into<String>,
    ) -> Self {
        Self {
            profile_home: home.home.clone(),
            profile: home.name.clone(),
            session_id: session_id.into(),
            job_id: job_id.into(),
        }
    }

    /// Ordered key/value pairs, exactly what [`WorkerEnv::apply`] installs.
    pub fn snapshot(&self) -> Vec<(&'static str, String)> {
        vec![
            (
                ENV_PROFILE_HOME,
                self.profile_home.to_string_lossy().into_owned(),
            ),
            (ENV_PROFILE, self.profile.clone()),
            (ENV_SESSION_ID, self.session_id.clone()),
            (ENV_CRON_JOB_ID, self.job_id.clone()),
        ]
    }

    pub fn apply(&self, command: &mut Command) {
        command
            .env(ENV_PROFILE_HOME, &self.profile_home)
            .env(ENV_PROFILE, &self.profile)
            .env(ENV_SESSION_ID, &self.session_id)
            .env(ENV_CRON_JOB_ID, &self.job_id);
    }
}

fn tail_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_owned();
    }
    text.chars().skip(count - max_chars).collect()
}
