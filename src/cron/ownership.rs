//! Per-profile scheduler ownership.
//!
//! One process per profile owns the cron ticker. Ownership is recorded in
//! `<profile HERMES_HOME>/cron/owner.json` as the owner's instance id, boot id,
//! pid, and heartbeat. A claim is made under the same store lock every claim
//! and ledger write uses, so two schedulers in one process cannot both win.
//!
//! A recorded owner counts as dead when the machine rebooted (boot id
//! mismatch), the pid no longer exists, or its heartbeat is older than
//! [`OWNER_LEASE_SECONDS`]. A successor adopts every `running` ledger row the
//! dead owner left behind as `interrupted` before publishing its own record.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::sync::LazyLock;

use super::{
    cancel, fresh_execution_id, lock_error, parse_stored_iso, process_start_time, profile_zone,
    store, store_error, RunStatus, Scheduler,
};
use crate::error::AppError;
use crate::home::ProfileHome;

/// How long an owner heartbeat stays valid without renewal.
pub const OWNER_LEASE_SECONDS: i64 = 60;

const OWNER_FILE: &str = "owner.json";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct OwnerRecord {
    pub instance_id: String,
    pub boot_id: String,
    pub pid: u32,
    /// ISO-8601 heartbeat in the profile timezone.
    pub heartbeat_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnershipClaim {
    /// True when this scheduler replaced a dead (or absent) owner.
    pub claimed: bool,
    pub owner: OwnerRecord,
    pub previous: Option<OwnerRecord>,
    /// Execution ids adopted as `interrupted` by this claim.
    pub adopted: Vec<String>,
}

/// The host's boot identity. Read once per process so a claim cannot straddle
/// two values; without `/proc` the pid-scoped fallback still lets a successor
/// take over instead of blocking forever.
static BOOT_ID: LazyLock<String> = LazyLock::new(|| {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| format!("unavailable-{}", std::process::id()))
});

pub fn current_boot_id() -> String {
    BOOT_ID.clone()
}

impl Scheduler {
    /// Claim profile ownership at the current wall clock.
    pub fn claim_ownership(&self) -> Result<OwnershipClaim, AppError> {
        self.claim_ownership_at(Utc::now())
    }

    /// Claim profile ownership at `now`.
    ///
    /// Fails closed when a live owner holds the profile: no heartbeat, no
    /// adoption, no write. On success the previous owner's `running` rows are
    /// adopted as `interrupted` before the new owner record is published.
    pub fn claim_ownership_at(&self, now: DateTime<Utc>) -> Result<OwnershipClaim, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        let previous = read_owner(&self.home).map_err(store_error)?;
        if let Some(owner) = &previous {
            if !owner_is_dead(&self.home, owner, now) {
                return Ok(OwnershipClaim {
                    claimed: false,
                    owner: owner.clone(),
                    previous,
                    adopted: Vec::new(),
                });
            }
        }
        let adopted = adopt_orphans(&self.home, now)?;
        let owner = OwnerRecord {
            instance_id: fresh_execution_id(),
            boot_id: current_boot_id(),
            pid: std::process::id(),
            heartbeat_at: profile_zone(&self.home).format_iso(now),
        };
        write_owner(&self.home, &owner).map_err(store_error)?;
        Ok(OwnershipClaim {
            claimed: true,
            owner,
            previous,
            adopted,
        })
    }

    /// The recorded owner, if any.
    pub fn owner(&self) -> Result<Option<OwnerRecord>, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        read_owner(&self.home).map_err(store_error)
    }

    /// Refresh the heartbeat at the current wall clock.
    pub fn renew_ownership(&self) -> Result<Option<OwnerRecord>, AppError> {
        self.renew_ownership_at(Utc::now())
    }

    /// Refresh the heartbeat at `now`. Returns `None` when this process is not
    /// the recorded owner (or the machine rebooted underneath it).
    pub fn renew_ownership_at(&self, now: DateTime<Utc>) -> Result<Option<OwnerRecord>, AppError> {
        self.home.ensure()?;
        let _guard = store::store_guard(&self.home).map_err(lock_error)?;
        let Some(mut owner) = read_owner(&self.home).map_err(store_error)? else {
            return Ok(None);
        };
        if owner.pid != std::process::id() || owner.boot_id != current_boot_id() {
            return Ok(None);
        }
        owner.heartbeat_at = profile_zone(&self.home).format_iso(now);
        write_owner(&self.home, &owner).map_err(store_error)?;
        Ok(Some(owner))
    }
}

fn owner_is_dead(home: &ProfileHome, owner: &OwnerRecord, now: DateTime<Utc>) -> bool {
    if owner.boot_id != current_boot_id() {
        return true;
    }
    if process_start_time(owner.pid).is_none() {
        return true;
    }
    match parse_stored_iso(&owner.heartbeat_at, &profile_zone(home)) {
        Ok(heartbeat) => {
            now.signed_duration_since(heartbeat) > ChronoDuration::seconds(OWNER_LEASE_SECONDS)
        }
        Err(_) => true,
    }
}

/// Mark every orphaned `running` row `interrupted`. A run still live in this
/// process' registry is not an orphan and is left alone.
fn adopt_orphans(home: &ProfileHome, now: DateTime<Utc>) -> Result<Vec<String>, AppError> {
    let mut executions = store::read_executions_raw(home).map_err(store_error)?;
    let ended = profile_zone(home).format_iso(now);
    let mut adopted = Vec::new();
    for record in &mut executions {
        if record.status != RunStatus::Running || cancel::is_live(&record.execution_id) {
            continue;
        }
        record.status = RunStatus::Interrupted;
        if record.ended_at.is_none() {
            record.ended_at = Some(ended.clone());
        }
        record.error =
            Some("adopted by a new scheduler owner: the worker that owned this run is gone".into());
        record.delivery_payload = None;
        record.delivery_kind = "none".to_owned();
        record.silent = true;
        adopted.push(record.execution_id.clone());
    }
    if !adopted.is_empty() {
        store::write_executions(home, &executions).map_err(store_error)?;
    }
    Ok(adopted)
}

fn read_owner(home: &ProfileHome) -> Result<Option<OwnerRecord>, String> {
    let dir = store::cron_dir(home);
    store::ensure_private_dir(&dir)?;
    let path = dir.join(OWNER_FILE);
    let text = store::read_bounded_text(&path, store::MAX_STORE_BYTES)?;
    let Some(text) = text else {
        return Ok(None);
    };
    store::validate_private_store_file(&path)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| format!("cron owner record is not valid JSON: {error}"))?;
    let owner = root
        .get("owner")
        .ok_or_else(|| {
            "cron owner record has no owner object; refusing to overwrite it".to_owned()
        })?
        .clone();
    serde_json::from_value(owner)
        .map(Some)
        .map_err(|error| format!("cron owner record is invalid: {error}"))
}

fn write_owner(home: &ProfileHome, owner: &OwnerRecord) -> Result<(), String> {
    let dir = store::cron_dir(home);
    let payload = json!({ "owner": owner });
    store::write_private_json(
        &dir,
        &dir.join(OWNER_FILE),
        &payload,
        "owner",
        store::validate_private_store_file,
    )
}
