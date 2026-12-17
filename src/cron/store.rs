//! Durable cron state under the bound profile home.
//!
//! Two files live in `<profile HERMES_HOME>/cron/`:
//!
//! - `jobs.json` — the scheduled jobs (owned here so the tool lane and the
//!   scheduler share one lock and one write path);
//! - `executions.json` — the run ledger, one record per firing.
//!
//! Writes are staged in the same directory, fsynced, parsed back, and renamed
//! over the target. Reads refuse symlinks, non-regular files, oversized files,
//! and non-private modes so a tampered store fails closed instead of being
//! overwritten.

use super::missed::Incident;
use super::{cancel, process_start_time, profile_zone, RunRecord, RunStatus};
use crate::home::ProfileHome;
use crate::tools::ToolError;
use chrono::Utc;
use serde_json::{json, Map, Value};
use std::collections::hash_map::DefaultHasher;
use std::fs::{self, File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};

pub(crate) const MAX_STORE_BYTES: usize = 4 * 1024 * 1024;
const MAX_EXECUTIONS_BYTES: usize = 32 * 1024 * 1024;
const MAX_INCIDENTS_BYTES: usize = 8 * 1024 * 1024;
const MAX_EXECUTIONS: usize = 1000;

/// A small fixed set of store locks, selected by home path. Homes that hash
/// apart never serialize behind each other; every claim, bookkeeping write,
/// and ledger write for one home takes the same lock, so two in-process ticks
/// can never claim the same job. A lock is never held while a job runs.
static STORE_LOCKS: [Mutex<()>; 16] = [
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
    Mutex::new(()),
];
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn store_guard(home: &ProfileHome) -> Result<MutexGuard<'static, ()>, ToolError> {
    let mut hasher = DefaultHasher::new();
    home.home.hash(&mut hasher);
    let index = hasher.finish() as usize % STORE_LOCKS.len();
    STORE_LOCKS[index]
        .lock()
        .map_err(|_| ToolError::handler("cron store lock is poisoned"))
}

pub(crate) fn cron_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("cron")
}

pub(crate) fn ensure_private_dir(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let uid = current_uid()?;
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(format!(
                        "{} exists but is not a real directory; refusing",
                        path.display()
                    ));
                }
                if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
                    return Err(format!(
                        "cron directory {} is not private (owned by uid {} mode {:o}); refusing",
                        path.display(),
                        metadata.uid(),
                        metadata.mode() & 0o777
                    ));
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(path).map_err(|error| {
                    format!("cannot create directory {}: {error}", path.display())
                })?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|error| {
                    format!("cannot set permissions on {}: {error}", path.display())
                })?;
                let metadata = fs::symlink_metadata(path).map_err(|error| {
                    format!(
                        "cannot stat newly created directory {}: {error}",
                        path.display()
                    )
                })?;
                if !metadata.is_dir() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
                    return Err(format!(
                        "cron directory {} is not private after creation; refusing",
                        path.display()
                    ));
                }
                Ok(())
            }
            Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("cron persistence requires a Unix private-directory check".to_owned())
    }
}

#[cfg(unix)]
fn current_uid() -> Result<u32, String> {
    let status = fs::read_to_string("/proc/self/status")
        .map_err(|error| format!("cannot read effective UID: {error}"))?;
    let line = status
        .lines()
        .find(|line| line.starts_with("Uid:"))
        .ok_or_else(|| "effective UID is unavailable".to_owned())?;
    line.split_whitespace()
        .nth(2)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| "effective UID is unavailable".to_owned())
}

pub(crate) fn validate_private_store_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing to follow symlinked cron store {}",
                path.display()
            ));
        }
        if !metadata.is_file() {
            return Err(format!(
                "cron store {} is not a regular file",
                path.display()
            ));
        }
        let uid = current_uid()?;
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "cron store {} is not private (owned by uid {} mode {:o}); refusing",
                path.display(),
                metadata.uid(),
                metadata.mode() & 0o777
            ));
        }
        if metadata.len() > MAX_STORE_BYTES as u64 {
            return Err(format!(
                "cron store {} exceeds the {} byte limit",
                path.display(),
                MAX_STORE_BYTES
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("cron persistence requires a Unix private-file check".to_owned())
    }
}

fn validate_private_ledger_file(path: &Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing to follow symlinked cron execution ledger {}",
                path.display()
            ));
        }
        if !metadata.is_file() {
            return Err(format!(
                "cron execution ledger {} is not a regular file",
                path.display()
            ));
        }
        let uid = current_uid()?;
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "cron execution ledger {} is not private (owned by uid {} mode {:o}); refusing",
                path.display(),
                metadata.uid(),
                metadata.mode() & 0o777
            ));
        }
        if metadata.len() > MAX_EXECUTIONS_BYTES as u64 {
            return Err(format!(
                "cron execution ledger {} exceeds the {} byte limit",
                path.display(),
                MAX_EXECUTIONS_BYTES
            ));
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Err("cron persistence requires a Unix private-file check".to_owned())
    }
}

pub(crate) fn read_bounded_text(path: &Path, max_bytes: usize) -> Result<Option<String>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot stat {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to follow symlinked profile file {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds the {} byte limit",
            path.display(),
            max_bytes
        ));
    }
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    if bytes.len() > max_bytes {
        return Err(format!(
            "{} exceeds the {} byte limit",
            path.display(),
            max_bytes
        ));
    }
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

pub(crate) fn read_jobs(home: &ProfileHome) -> Result<Vec<Map<String, Value>>, ToolError> {
    let dir = cron_dir(home);
    ensure_private_dir(&dir).map_err(ToolError::handler)?;
    let path = dir.join("jobs.json");
    let text = read_bounded_text(&path, MAX_STORE_BYTES).map_err(ToolError::handler)?;
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    validate_private_store_file(&path).map_err(ToolError::handler)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| ToolError::handler(format!("cron store is not valid JSON: {error}")))?;
    let object = root.as_object().ok_or_else(|| {
        ToolError::handler("cron store root must be a JSON object; refusing to overwrite it")
    })?;
    let jobs = object
        .get("jobs")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            ToolError::handler("cron store has no jobs array; refusing to overwrite it")
        })?;
    let mut result = Vec::with_capacity(jobs.len());
    let mut ids = std::collections::BTreeSet::new();
    for (index, job) in jobs.iter().enumerate() {
        let object = job.as_object().ok_or_else(|| {
            ToolError::handler(format!("cron store job {index} is not an object"))
        })?;
        let id = object.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return Err(ToolError::handler(format!(
                "cron store job {index} has no stable id"
            )));
        }
        if !ids.insert(id.to_owned()) {
            return Err(ToolError::handler(format!(
                "cron store has duplicate job id '{id}'"
            )));
        }
        result.push(object.clone());
    }
    Ok(result)
}

pub fn retired_draft_marker_path(dir: &Path, draft_id: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(draft_id.as_bytes());
    let mut name = String::from(".retired-draft-");
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(name, "{byte:02x}");
    }
    dir.join(name)
}

/// Spend paused-draft receipt keys permanently before deleting their jobs.
pub fn retire_paused_drafts(
    dir: &Path,
    jobs: &[Value],
    removed_ids: &[String],
) -> Result<(), String> {
    ensure_private_dir(dir)?;
    for job in jobs {
        let Some(object) = job.as_object() else {
            continue;
        };
        let Some(id) = object.get("id").and_then(Value::as_str) else {
            continue;
        };
        if !removed_ids.iter().any(|removed| removed == id) {
            continue;
        }
        let Some(draft_id) = object
            .get("paused_draft")
            .and_then(Value::as_object)
            .and_then(|receipt| receipt.get("id"))
            .and_then(Value::as_str)
        else {
            continue;
        };
        let marker = retired_draft_marker_path(dir, draft_id);
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&marker).map_err(|error| {
            format!(
                "cannot write paused draft retirement marker {}: {error}",
                marker.display()
            )
        })?;
        file.write_all(b"").map_err(|error| {
            format!(
                "cannot write paused draft retirement marker {}: {error}",
                marker.display()
            )
        })?;
        file.sync_all().map_err(|error| {
            format!(
                "cannot sync paused draft retirement marker {}: {error}",
                marker.display()
            )
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&marker, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot set paused draft marker permissions: {error}"))?;
            if let Ok(directory) = File::open(dir) {
                let _ = directory.sync_all();
            }
        }
    }
    Ok(())
}

pub fn save_jobs(home: &ProfileHome, jobs: &[Map<String, Value>]) -> Result<(), ToolError> {
    let dir = cron_dir(home);
    let payload = json!({
        "jobs": jobs,
        "updated_at": profile_zone(home).now_iso(),
    });
    write_private_json(
        &dir,
        &dir.join("jobs.json"),
        &payload,
        "jobs",
        validate_private_store_file,
    )
    .map_err(ToolError::handler)
}

/// Read the run ledger without reconciliation. Callers that hold the store
/// lock and already own live executions use this; external reads use
/// [`read_executions`].
pub(crate) fn read_executions_raw(home: &ProfileHome) -> Result<Vec<RunRecord>, String> {
    let dir = cron_dir(home);
    ensure_private_dir(&dir)?;
    let path = dir.join("executions.json");
    let text = read_bounded_text(&path, MAX_EXECUTIONS_BYTES)?;
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    validate_private_ledger_file(&path)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| format!("cron execution ledger is not valid JSON: {error}"))?;
    let object = root.as_object().ok_or_else(|| {
        "cron execution ledger root must be a JSON object; refusing to overwrite it".to_owned()
    })?;
    let records = object
        .get("executions")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "cron execution ledger has no executions array; refusing to overwrite it".to_owned()
        })?;
    let mut result = Vec::with_capacity(records.len());
    for (index, record) in records.iter().enumerate() {
        let parsed = serde_json::from_value::<RunRecord>(record.clone())
            .map_err(|error| format!("cron execution row {index} is invalid: {error}"))?;
        result.push(parsed);
    }
    Ok(result)
}

/// Read the run ledger and reconcile orphaned `running` records: a worker that
/// no longer exists (process gone or PID/start-time mismatch) is reported
/// `interrupted`, never left looking alive and never quietly marked `ok`.
pub(crate) fn read_executions(home: &ProfileHome) -> Result<Vec<RunRecord>, String> {
    let mut records = read_executions_raw(home)?;
    let mut changed = false;
    let now = profile_zone(home).format_iso(Utc::now());
    for record in &mut records {
        if record.status == RunStatus::Running && !owner_is_live(record) {
            record.status = RunStatus::Interrupted;
            if record.ended_at.is_none() {
                record.ended_at = Some(now.clone());
            }
            if record.error.is_none() {
                record.error = Some(
                    "execution interrupted: the worker process that owned this run is gone"
                        .to_owned(),
                );
            }
            record.delivery_payload = None;
            record.delivery_kind = "none".to_owned();
            changed = true;
        }
    }
    if changed {
        write_executions(home, &records)?;
    }
    Ok(records)
}

fn owner_is_live(record: &RunRecord) -> bool {
    let (Some(pid), Some(started)) = (record.pid, record.process_started_at) else {
        return false;
    };
    if process_start_time(pid) != Some(started) {
        return false;
    }
    if pid == std::process::id() {
        return cancel::is_live(&record.execution_id);
    }
    true
}

pub(crate) fn write_executions(home: &ProfileHome, records: &[RunRecord]) -> Result<(), String> {
    let mut records = records.to_vec();
    prune_executions(&mut records);
    let dir = cron_dir(home);
    let payload = json!({
        "executions": records,
        "updated_at": profile_zone(home).now_iso(),
    });
    write_private_json(
        &dir,
        &dir.join("executions.json"),
        &payload,
        "executions",
        validate_private_ledger_file,
    )
}

/// Read the incident log without reconciliation. Incidents are append-only
/// records of failures that have no run outcome of their own (missed
/// occurrences today).
pub(crate) fn read_incidents(home: &ProfileHome) -> Result<Vec<Incident>, String> {
    let dir = cron_dir(home);
    ensure_private_dir(&dir)?;
    let path = dir.join("incidents.json");
    let text = read_bounded_text(&path, MAX_INCIDENTS_BYTES)?;
    let Some(text) = text else {
        return Ok(Vec::new());
    };
    validate_private_store_file(&path)?;
    let root: Value = serde_json::from_str(&text)
        .map_err(|error| format!("cron incident log is not valid JSON: {error}"))?;
    let object = root.as_object().ok_or_else(|| {
        "cron incident log root must be a JSON object; refusing to overwrite it".to_owned()
    })?;
    let rows = object
        .get("incidents")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            "cron incident log has no incidents array; refusing to overwrite it".to_owned()
        })?;
    let mut result = Vec::with_capacity(rows.len());
    for (index, row) in rows.iter().enumerate() {
        let parsed = serde_json::from_value::<Incident>(row.clone())
            .map_err(|error| format!("cron incident row {index} is invalid: {error}"))?;
        result.push(parsed);
    }
    Ok(result)
}

pub(crate) fn write_incidents(home: &ProfileHome, incidents: &[Incident]) -> Result<(), String> {
    let dir = cron_dir(home);
    let payload = json!({
        "incidents": incidents,
        "updated_at": profile_zone(home).now_iso(),
    });
    write_private_json(
        &dir,
        &dir.join("incidents.json"),
        &payload,
        "incidents",
        validate_private_store_file,
    )
}

fn prune_executions(records: &mut Vec<RunRecord>) {
    while records.len() > MAX_EXECUTIONS {
        let Some(index) = records
            .iter()
            .position(|record| record.status.is_terminal())
        else {
            break;
        };
        records.remove(index);
    }
}

pub(crate) fn write_private_json(
    dir: &Path,
    path: &Path,
    payload: &Value,
    verify_key: &str,
    validate_target: fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    ensure_private_dir(dir)?;
    let text = serde_json::to_string_pretty(payload)
        .map_err(|error| format!("cannot encode cron store: {error}"))?;

    let stamp = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("store.json");
    let temp_path = dir.join(format!(".{name}.tmp-{}-{stamp}", std::process::id()));
    let write_result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp_path).map_err(|error| {
            format!(
                "cannot create cron staging file {}: {error}",
                temp_path.display()
            )
        })?;
        file.write_all(text.as_bytes())
            .map_err(|error| format!("cannot write cron staging file: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync cron staging file: {error}"))?;
        drop(file);

        // Read the staged bytes back before installing them: a torn or
        // unparseable payload never replaces the live store.
        let staged = fs::read_to_string(&temp_path)
            .map_err(|error| format!("cannot read back cron staging file: {error}"))?;
        let staged_root: Value = serde_json::from_str(&staged).map_err(|error| {
            format!("cron staging file did not read back as valid JSON: {error}")
        })?;
        if staged_root.get(verify_key) != payload.get(verify_key) {
            return Err("cron staging file did not read back faithfully".to_owned());
        }

        if path.exists() || fs::symlink_metadata(path).is_ok() {
            validate_target(path)?;
        }
        fs::rename(&temp_path, path)
            .map_err(|error| format!("cannot install cron store {}: {error}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(|error| format!("cannot set cron store permissions: {error}"))?;
            if let Ok(directory) = File::open(dir) {
                let _ = directory.sync_all();
            }
        }
        let installed = fs::read_to_string(path)
            .map_err(|error| format!("cannot read back installed cron store: {error}"))?;
        let installed_root: Value = serde_json::from_str(&installed).map_err(|error| {
            format!("installed cron store did not read back as valid JSON: {error}")
        })?;
        if installed_root.get(verify_key) != payload.get(verify_key) {
            return Err("installed cron store did not read back faithfully".to_owned());
        }
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}
