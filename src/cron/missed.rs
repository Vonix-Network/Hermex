//! Missed-run recovery and incident records.
//!
//! When a scheduler starts, occurrences that came due while no owner was
//! ticking are not fired as a backlog. Each occurrence inside the grace window
//! is booked in the execution ledger as [`RunStatus::Missed`] and raises one
//! [`Incident`]; older occurrences are discarded and the job is re-anchored to
//! its first future slot. Recovery happens entirely under the store lock.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    fresh_execution_id, interval_minutes, is_runnable, is_terminal, job_id_of, job_name,
    lock_error, optional_text, parse_stored_iso, repeat_allows, schedule_kind, store, store_error,
    tool_error, zone_for_job, RunRecord, RunStatus, RunTrigger, Scheduler,
};
use crate::error::AppError;

/// Occurrences older than this are skipped rather than booked.
pub const MISSED_RUN_GRACE_SECONDS: i64 = 3600;
/// Counting (and booking) walks slot by slot; a once-a-minute job off for a
/// month stops here.
pub const MAX_MISSED_SLOTS: usize = 1000;

pub const INCIDENT_MISSED_RUN: &str = "missed_run";

/// One durable failure incident. `kind` is a stable machine-readable class
/// (today only [`INCIDENT_MISSED_RUN`]); `at` is the occurrence instant.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Incident {
    pub job_id: String,
    pub kind: String,
    pub at: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MissedRunReport {
    /// Ledger rows written, oldest first.
    pub missed: Vec<RunRecord>,
    /// One incident per booked occurrence.
    pub incidents: Vec<Incident>,
    /// Occurrences older than the grace window that were not booked.
    pub skipped_before_grace: usize,
    /// Jobs whose `next_run_at` was moved past `now`.
    pub reanchored_jobs: usize,
}

/// Result of the scheduler's startup sequence: the ownership claim, and the
/// missed-run recovery when this process won it.
#[derive(Clone, Debug)]
pub struct StartupReport {
    pub claim: super::OwnershipClaim,
    pub missed: Option<MissedRunReport>,
}

impl Scheduler {
    /// Startup sequence: claim the profile, and when the claim succeeds book
    /// the occurrences that came due while no owner was ticking.
    ///
    /// A scheduler that loses the claim performs no recovery — the live owner
    /// is responsible for the profile.
    pub fn start(&self, now: DateTime<Utc>) -> Result<StartupReport, AppError> {
        let claim = self.claim_ownership_at(now)?;
        let missed = if claim.claimed {
            Some(self.recover_missed(now)?)
        } else {
            None
        };
        Ok(StartupReport { claim, missed })
    }
}

impl Scheduler {
    /// Book every occurrence that came due while the profile had no scheduler.
    ///
    /// The job is re-anchored to its first future slot in the same critical
    /// section, so a following [`Scheduler::tick`] sees nothing to fire.
    /// Deliberately no `catch_up` firing: the ledger records the gap and the
    /// job continues on schedule.
    pub fn recover_missed(&self, now: DateTime<Utc>) -> Result<MissedRunReport, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        let mut jobs = store::read_jobs(&self.home).map_err(tool_error)?;
        let mut executions = store::read_executions_raw(&self.home).map_err(store_error)?;
        let mut incidents = store::read_incidents(&self.home).map_err(store_error)?;
        let mut report = MissedRunReport::default();
        let mut jobs_changed = false;
        let window_start = now - ChronoDuration::seconds(MISSED_RUN_GRACE_SECONDS);

        for index in 0..jobs.len() {
            if is_terminal(&jobs[index])
                || !is_runnable(&jobs[index])
                || !repeat_allows(&jobs[index])
            {
                continue;
            }
            let kind = schedule_kind(&jobs[index]).to_owned();
            if kind != "once" && kind != "interval" {
                continue;
            }
            let Some(next_text) = optional_text(&jobs[index], "next_run_at").map(str::to_owned)
            else {
                continue;
            };
            let zone = zone_for_job(&self.home, &jobs[index]);
            let Ok(first) = parse_stored_iso(&next_text, &zone) else {
                continue;
            };
            if first > now {
                continue;
            }
            let Some((slots, capped)) = occurrence_slots(&jobs[index], &kind, first, now) else {
                continue;
            };

            report.skipped_before_grace +=
                slots.iter().filter(|slot| **slot < window_start).count();
            for slot in slots.iter().filter(|slot| **slot >= window_start) {
                let at = zone.format_iso(*slot);
                let mut record = RunRecord::new(
                    job_id_of(&jobs[index]),
                    job_name(&jobs[index]),
                    fresh_execution_id(),
                    RunTrigger::Schedule,
                    at.clone(),
                );
                record.status = RunStatus::Missed;
                record.ended_at = Some(at.clone());
                record.error = Some(format!(
                    "occurrence due at {at} was missed while the scheduler was down"
                ));
                record.delivery_kind = "none".to_owned();
                record.silent = true;
                let incident = Incident {
                    job_id: record.job_id.clone(),
                    kind: INCIDENT_MISSED_RUN.to_owned(),
                    at: at.clone(),
                    detail: format!(
                        "job '{}' missed its {kind} occurrence at {at} \
                         (grace window {MISSED_RUN_GRACE_SECONDS}s)",
                        record.job_name
                    ),
                };
                incidents.push(incident.clone());
                report.incidents.push(incident);
                report.missed.push(record.clone());
                executions.push(record);
            }

            match kind.as_str() {
                "once" => {
                    jobs[index].insert("enabled".to_owned(), Value::Bool(false));
                    jobs[index].insert("state".to_owned(), Value::String("completed".to_owned()));
                    jobs[index].insert("next_run_at".to_owned(), Value::Null);
                }
                "interval" => {
                    let interval =
                        interval_minutes(&jobs[index]).and_then(ChronoDuration::try_minutes);
                    let anchored = interval.and_then(|interval| {
                        if capped {
                            return None;
                        }
                        slots
                            .last()
                            .copied()
                            .and_then(|last| last.checked_add_signed(interval))
                            .filter(|next| *next > now)
                    });
                    let next = anchored
                        .or_else(|| interval.and_then(|interval| now.checked_add_signed(interval)));
                    match next {
                        Some(next) => {
                            jobs[index].insert(
                                "next_run_at".to_owned(),
                                Value::String(zone.format_iso(next)),
                            );
                        }
                        None => {
                            jobs[index].insert("enabled".to_owned(), Value::Bool(false));
                            jobs[index]
                                .insert("state".to_owned(), Value::String("error".to_owned()));
                            jobs[index].insert("next_run_at".to_owned(), Value::Null);
                        }
                    }
                }
                _ => {}
            }
            report.reanchored_jobs += 1;
            jobs_changed = true;
        }

        if jobs_changed {
            store::save_jobs(&self.home, &jobs).map_err(tool_error)?;
        }
        if !report.missed.is_empty() {
            store::write_executions(&self.home, &executions).map_err(store_error)?;
            store::write_incidents(&self.home, &incidents).map_err(store_error)?;
        }
        Ok(report)
    }

    /// All incident records, oldest first.
    pub fn incidents(&self) -> Result<Vec<Incident>, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        store::read_incidents(&self.home).map_err(store_error)
    }
}

/// Slots from `first` through `now` inclusive, capped at [`MAX_MISSED_SLOTS`].
/// `capped` distinguishes an exact last slot from "counting stopped here".
fn occurrence_slots(
    job: &serde_json::Map<String, Value>,
    kind: &str,
    first: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<(Vec<DateTime<Utc>>, bool)> {
    match kind {
        "once" => Some((vec![first], false)),
        "interval" => {
            let interval = interval_minutes(job).and_then(ChronoDuration::try_minutes)?;
            let mut slots = Vec::new();
            let mut cursor = first;
            let mut capped = false;
            loop {
                if cursor > now {
                    break;
                }
                if slots.len() >= MAX_MISSED_SLOTS {
                    capped = true;
                    break;
                }
                slots.push(cursor);
                match cursor.checked_add_signed(interval) {
                    Some(next) => cursor = next,
                    None => {
                        capped = true;
                        break;
                    }
                }
            }
            Some((slots, capped))
        }
        _ => None,
    }
}
