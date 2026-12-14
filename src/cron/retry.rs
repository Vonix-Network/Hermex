//! Bounded retries for scheduled fires that never reached the model.
//!
//! Port of the oracle's `cron/unreachable_retry.py` ladder for the bounded
//! candidate: `N` retry attempts with fixed backoff, then a terminal failure
//! carrying the attempt history. The decision is pure — the caller supplies
//! the clock — so the ladder is testable without a daemon or network.

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Cowork's ladder: retries at +5, +15 and +30 minutes.
pub const DEFAULT_RETRY_BACKOFF_SECONDS: [u64; 3] = [300, 900, 1800];

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct RetryAttempt {
    pub at: String,
    pub error: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total retry attempts allowed after the initial failure.
    pub max_attempts: u32,
    /// Delay before each attempt, in order; the last value repeats once the
    /// list is exhausted.
    pub backoff_seconds: Vec<u64>,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: DEFAULT_RETRY_BACKOFF_SECONDS.len() as u32,
            backoff_seconds: DEFAULT_RETRY_BACKOFF_SECONDS.to_vec(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RetryDecision {
    Retry {
        /// 1-based retry number this decision schedules.
        attempt: u32,
        /// ISO-8601 UTC instant the retry is due.
        at: String,
        delay_seconds: u64,
    },
    Failed {
        attempts: Vec<RetryAttempt>,
        detail: String,
    },
}

impl RetryDecision {
    pub fn status(&self) -> &'static str {
        match self {
            Self::Retry { .. } => "retry",
            Self::Failed { .. } => "failed",
        }
    }
}

impl RetryPolicy {
    /// Decide whether another attempt is allowed at `now`, given the attempts
    /// that already failed. Exhausted attempts produce `Failed` with the full
    /// history, never a silent drop.
    pub fn decide(&self, now: DateTime<Utc>, attempts: &[RetryAttempt]) -> RetryDecision {
        if self.backoff_seconds.is_empty() || attempts.len() as u32 >= self.max_attempts {
            return RetryDecision::Failed {
                attempts: attempts.to_vec(),
                detail: format!(
                    "model unreachable after {} attempt(s); no retries left",
                    attempts.len()
                ),
            };
        }
        let index = attempts.len().min(self.backoff_seconds.len() - 1);
        let delay = self.backoff_seconds[index];
        let at = now
            .checked_add_signed(ChronoDuration::seconds(delay as i64))
            .unwrap_or(now)
            .to_rfc3339_opts(SecondsFormat::Secs, true);
        RetryDecision::Retry {
            attempt: attempts.len() as u32 + 1,
            at,
            delay_seconds: delay,
        }
    }
}

/// Per-job override stored as `unreachable_retry: {max_attempts, backoff_seconds}`.
pub fn policy_for_job(job: &Map<String, Value>) -> RetryPolicy {
    let Some(config) = job.get("unreachable_retry").and_then(Value::as_object) else {
        return RetryPolicy::default();
    };
    let mut policy = RetryPolicy::default();
    if let Some(max) = config.get("max_attempts").and_then(Value::as_u64) {
        policy.max_attempts = u32::try_from(max).unwrap_or(u32::MAX);
    }
    if let Some(backoff) = config.get("backoff_seconds").and_then(Value::as_array) {
        let seconds: Vec<u64> = backoff.iter().filter_map(Value::as_u64).collect();
        if !seconds.is_empty() {
            policy.backoff_seconds = seconds;
        }
    }
    policy
}
