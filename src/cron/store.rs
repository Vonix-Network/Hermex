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
#[cfg(unix)]
use std::fs::File;
use std::fs::{self, OpenOptions};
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
    ensure_private_directory(path, "cron directory")
}

pub(crate) fn ensure_private_profile_home(home: &ProfileHome) -> Result<(), String> {
    ensure_private_directory(&home.home, "cron profile home")
}

fn ensure_private_directory(path: &Path, label: &str) -> Result<(), String> {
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
                        "{label} {} is not private (owned by uid {} mode {:o}); refusing",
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
                        "{label} {} is not private after creation; refusing",
                        path.display()
                    ));
                }
                Ok(())
            }
            Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
        }
    }
    #[cfg(windows)]
    {
        match fs::symlink_metadata(path) {
            Ok(metadata) => {
                if is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
                    return Err(format!(
                        "{} exists but is not a real directory; refusing",
                        path.display()
                    ));
                }
                validate_windows_private_acl(path).map_err(|reason| {
                    format!(
                        "{label} {} is not private ({reason}); refusing",
                        path.display()
                    )
                })
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(path).map_err(|error| {
                    format!("cannot create directory {}: {error}", path.display())
                })?;
                restrict_windows_private_acl(path, true).map_err(|error| {
                    format!("cannot make directory {} private: {error}", path.display())
                })?;
                let metadata = fs::symlink_metadata(path).map_err(|error| {
                    format!(
                        "cannot stat newly created directory {}: {error}",
                        path.display()
                    )
                })?;
                if is_symlink_or_reparse(&metadata) || !metadata.is_dir() {
                    return Err(format!(
                        "{} changed during creation; refusing",
                        path.display()
                    ));
                }
                validate_windows_private_acl(path).map_err(|reason| {
                    format!(
                        "{label} {} is not private after creation ({reason}); refusing",
                        path.display()
                    )
                })
            }
            Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
        }
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (path, label);
        Err("cron persistence requires a Unix or Windows private-directory check".to_owned())
    }
}

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[cfg(windows)]
fn is_symlink_or_reparse(metadata: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    metadata.file_type().is_symlink()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_symlink_or_reparse(metadata: &fs::Metadata) -> bool {
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn windows_user_name() -> Option<String> {
    std::env::var("USERNAME")
        .ok()
        .or_else(|| std::env::var("USER").ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Build the exact domain-qualified identities the current Windows account may
/// appear under in `icacls` output. An already-qualified `user` is kept as-is;
/// otherwise both `USERDOMAIN\user` and `COMPUTERNAME\user` are accepted. Only
/// when no domain is available does the bare account name become an exact-match
/// fallback.
#[cfg(any(windows, test))]
fn windows_user_identities_from(
    user: &str,
    user_domain: Option<&str>,
    computer_name: Option<&str>,
) -> Vec<String> {
    let user = user.trim();
    if user.is_empty() {
        return Vec::new();
    }
    if user.contains('\\') {
        return vec![user.to_owned()];
    }
    let mut identities = Vec::new();
    for domain in [user_domain, computer_name].into_iter().flatten() {
        let domain = domain.trim();
        if domain.is_empty() || domain.contains('\\') {
            continue;
        }
        let identity = format!("{domain}\\{user}");
        if !identities
            .iter()
            .any(|existing: &String| existing.eq_ignore_ascii_case(&identity))
        {
            identities.push(identity);
        }
    }
    if identities.is_empty() {
        identities.push(user.to_owned());
    }
    identities
}

#[cfg(windows)]
fn windows_user_identities() -> Vec<String> {
    let user = std::env::var("USERNAME")
        .ok()
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_default();
    let user_domain = std::env::var("USERDOMAIN").ok();
    let computer_name = std::env::var("COMPUTERNAME").ok();
    windows_user_identities_from(&user, user_domain.as_deref(), computer_name.as_deref())
}

#[cfg(windows)]
fn restrict_windows_private_acl(path: &Path, directory: bool) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let user =
        windows_user_name().ok_or_else(|| "current Windows user is unavailable".to_owned())?;
    let grant = if directory {
        format!("{user}:(OI)(CI)F")
    } else {
        format!("{user}:F")
    };
    let status = Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(&grant)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status()
        .map_err(|error| format!("cannot run icacls: {error}"))?;
    if !status.success() {
        return Err(format!("icacls exited with {status}"));
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &text[prefix.len()..])
}

/// Only these trusted OS/administrator principals may hold access alongside
/// the current user. Any other principal fails closed.
#[cfg(any(windows, test))]
fn is_trusted_windows_acl_principal(principal: &str) -> bool {
    // `%TEMP%`-created profiles on GitHub-hosted Windows runners carry an
    // `OWNER RIGHTS` ACE alongside the current user. It only grants rights to
    // the object owner and is therefore safe when the current user also holds
    // the explicit allow entry.
    principal.eq_ignore_ascii_case(r"NT AUTHORITY\SYSTEM")
        || principal.eq_ignore_ascii_case(r"BUILTIN\Administrators")
        || principal.eq_ignore_ascii_case("OWNER RIGHTS")
}

#[cfg(any(windows, test))]
fn validate_windows_acl_output(
    path_text: &str,
    user_identities: &[String],
    output_text: &str,
) -> Result<(), String> {
    if user_identities
        .iter()
        .all(|identity| identity.trim().is_empty())
    {
        return Err("current Windows user is unavailable".to_owned());
    }
    let mut owner_allow = false;
    for raw in output_text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        let Some(marker) = line.find(":(") else {
            continue;
        };
        let principal_part = line[..marker].trim();
        let principal = match strip_prefix_ignore_ascii_case(principal_part, path_text) {
            Some(rest) if !rest.trim().is_empty() => rest.trim(),
            _ => principal_part,
        };
        if principal.contains('*') || principal.contains('?') {
            return Err(format!("Windows ACL uses wildcard principal '{principal}'"));
        }
        let permissions = &line[marker + 1..];
        if permissions.contains('*') || permissions.contains('?') {
            return Err(format!(
                "Windows ACL grants wildcard access to '{principal}'"
            ));
        }
        if permissions.to_ascii_uppercase().contains("(DENY)") {
            continue;
        }
        if is_trusted_windows_acl_principal(principal) {
            continue;
        }
        let current_user = user_identities.iter().any(|identity| {
            let identity = identity.trim();
            !identity.is_empty() && principal.eq_ignore_ascii_case(identity)
        });
        if current_user {
            owner_allow = true;
        } else {
            return Err(format!("Windows ACL grants access to '{principal}'"));
        }
    }
    if !owner_allow {
        return Err("Windows ACL has no current-user allow entry".to_owned());
    }
    Ok(())
}

#[cfg(windows)]
fn validate_windows_private_acl(path: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};

    let user_identities = windows_user_identities();
    if user_identities.is_empty() {
        return Err("current Windows user is unavailable".to_owned());
    }
    let output = Command::new("icacls")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|error| format!("cannot inspect Windows ACL with icacls: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "icacls failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let path_text = path.to_string_lossy();
    let output_text = String::from_utf8_lossy(&output.stdout);
    validate_windows_acl_output(&path_text, &user_identities, &output_text)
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
    validate_private_regular_file(path, "cron store", MAX_STORE_BYTES)
}

fn validate_private_ledger_file(path: &Path) -> Result<(), String> {
    validate_private_regular_file(path, "cron execution ledger", MAX_EXECUTIONS_BYTES)
}

fn validate_private_regular_file(path: &Path, label: &str, max_bytes: usize) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if metadata.file_type().is_symlink() {
            return Err(format!(
                "refusing to follow symlinked {label} {}",
                path.display()
            ));
        }
        if !metadata.is_file() {
            return Err(format!("{label} {} is not a regular file", path.display()));
        }
        let uid = current_uid()?;
        if metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
            return Err(format!(
                "{label} {} is not private (owned by uid {} mode {:o}); refusing",
                path.display(),
                metadata.uid(),
                metadata.mode() & 0o777
            ));
        }
        if metadata.len() > max_bytes as u64 {
            return Err(format!(
                "{label} {} exceeds the {max_bytes} byte limit",
                path.display()
            ));
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let metadata = fs::symlink_metadata(path)
            .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
        if is_symlink_or_reparse(&metadata) {
            return Err(format!(
                "refusing to follow symlinked or reparse-point {label} {}",
                path.display()
            ));
        }
        if !metadata.is_file() {
            return Err(format!("{label} {} is not a regular file", path.display()));
        }
        validate_windows_private_acl(path).map_err(|reason| {
            format!(
                "{label} {} is not private ({reason}); refusing",
                path.display()
            )
        })?;
        if metadata.len() > max_bytes as u64 {
            return Err(format!(
                "{label} {} exceeds the {max_bytes} byte limit",
                path.display()
            ));
        }
        Ok(())
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = (path, label, max_bytes);
        Err("cron persistence requires a Unix or Windows private-file check".to_owned())
    }
}

pub(crate) fn read_bounded_text(path: &Path, max_bytes: usize) -> Result<Option<String>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot stat {}: {error}", path.display())),
    };
    if is_symlink_or_reparse(&metadata) {
        return Err(format!(
            "refusing to follow symlinked or reparse-point profile file {}",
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
        match fs::symlink_metadata(&marker) {
            Ok(_) => validate_private_regular_file(
                &marker,
                "paused draft retirement marker",
                MAX_STORE_BYTES,
            )?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "cannot stat paused draft retirement marker {}: {error}",
                    marker.display()
                ))
            }
        }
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
        validate_private_regular_file(&marker, "paused draft retirement marker", MAX_STORE_BYTES)?;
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
    let mut object = match root {
        Value::Object(map) => map,
        _ => {
            return Err(
                "cron execution ledger root must be a JSON object; refusing to overwrite it"
                    .to_owned(),
            )
        }
    };
    let executions = object.remove("executions").ok_or_else(|| {
        "cron execution ledger has no executions array; refusing to overwrite it".to_owned()
    })?;
    let Value::Array(rows) = executions else {
        return Err(
            "cron execution ledger has no executions array; refusing to overwrite it".to_owned(),
        );
    };
    serde_json::from_value::<Vec<RunRecord>>(Value::Array(rows))
        .map_err(|error| format!("cron execution ledger row is invalid: {error}"))
}

/// Read the run ledger and reconcile orphaned `running` records: a worker that
/// no longer exists (process gone or PID/start-time mismatch) is reported
/// `interrupted`, never left looking alive and never quietly marked `ok`.
pub(crate) fn read_executions(home: &ProfileHome) -> Result<Vec<RunRecord>, String> {
    let mut records = read_executions_raw(home)?;
    let mut changed = false;
    let mut now: Option<String> = None;
    for record in &mut records {
        if record.status == RunStatus::Running && !owner_is_live(record) {
            let now = now.get_or_insert_with(|| profile_zone(home).format_iso(Utc::now()));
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

fn pid_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    if pid == std::process::id() {
        return true;
    }
    #[cfg(target_os = "linux")]
    {
        process_start_time(pid).is_some()
    }
    #[cfg(windows)]
    {
        use std::process::Stdio;
        let filter = format!("PID eq {pid}");
        let output = crate::util::hidden_command("tasklist")
            .args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"])
            .stdin(Stdio::null())
            .output();
        let Ok(output) = output else {
            return true;
        };
        if !output.status.success() {
            return true;
        }
        let wanted = pid.to_string();
        String::from_utf8_lossy(&output.stdout).lines().any(|line| {
            line.split(',')
                .nth(1)
                .is_some_and(|field| field.trim_matches('"').trim() == wanted)
        })
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::process::Stdio;
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

fn owner_is_live(record: &RunRecord) -> bool {
    let Some(pid) = record.pid else {
        return false;
    };
    if pid == std::process::id() {
        return cancel::is_live(&record.execution_id);
    }
    match (record.process_started_at, process_start_time(pid)) {
        (Some(started), Some(current)) => current == started,
        (Some(_), None) => false,
        (None, _) => pid_exists(pid),
    }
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
        validate_private_regular_file(&temp_path, "cron staging file", MAX_STORE_BYTES)?;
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
        validate_target(path)?;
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

#[cfg(test)]
mod tests {
    use super::{validate_windows_acl_output, windows_user_identities_from};

    const ACL_PATH: &str = r"C:\Users\RUNNER~1\AppData\Local\Temp\hermes\profiles\alpha";
    const RUNNER_USER: &str = "runneradmin";
    const RUNNER_PRINCIPAL: &str = r"RUNNER-PC\runneradmin";
    const RUNNER_DOMAIN_PRINCIPAL: &str = r"CONTOSO\runneradmin";

    fn runner_identities() -> Vec<String> {
        vec![
            RUNNER_PRINCIPAL.to_owned(),
            RUNNER_DOMAIN_PRINCIPAL.to_owned(),
        ]
    }

    fn acl_line(principal: &str, permissions: &str) -> String {
        format!("{principal}:{permissions}")
    }

    fn acl_output(lines: &[String]) -> String {
        let mut output = String::new();
        for (index, line) in lines.iter().enumerate() {
            if index == 0 {
                output.push_str(ACL_PATH);
                output.push(' ');
            } else {
                output.push_str("        ");
            }
            output.push_str(line);
            output.push_str("\r\n");
        }
        output.push_str("\r\nSuccessfully processed 1 files; Failed processing 0 files\r\n");
        output
    }

    #[test]
    fn windows_acl_allows_current_user_alongside_trusted_os_principals() {
        let output = acl_output(&[
            acl_line(r"NT AUTHORITY\SYSTEM", "(OI)(CI)(F)"),
            acl_line(r"BUILTIN\Administrators", "(OI)(CI)(F)"),
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
        ]);
        assert_eq!(
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output),
            Ok(())
        );
    }

    #[test]
    fn windows_acl_trusted_principal_match_is_case_insensitive() {
        let output = acl_output(&[
            acl_line(r"nt authority\system", "(OI)(CI)(F)"),
            acl_line(r"builtin\administrators", "(OI)(CI)(F)"),
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
        ]);
        assert_eq!(
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output),
            Ok(())
        );
    }

    #[test]
    fn windows_acl_accepts_computer_or_domain_qualified_current_user() {
        for principal in [RUNNER_PRINCIPAL, RUNNER_DOMAIN_PRINCIPAL] {
            let output = acl_output(&[
                acl_line(r"NT AUTHORITY\SYSTEM", "(OI)(CI)(F)"),
                acl_line(principal, "(OI)(CI)(F)"),
            ]);
            assert_eq!(
                validate_windows_acl_output(ACL_PATH, &runner_identities(), &output),
                Ok(()),
                "{principal}"
            );
        }
    }

    #[test]
    fn windows_acl_matches_current_user_fully_qualified_and_case_insensitive() {
        let output = acl_output(&[acl_line(r"contoso\RUNNERADMIN", "(OI)(CI)(F)")]);
        assert_eq!(
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output),
            Ok(())
        );
    }

    #[test]
    fn windows_acl_requires_explicit_current_user_allow_entry() {
        let output = acl_output(&[
            acl_line(r"NT AUTHORITY\SYSTEM", "(OI)(CI)(F)"),
            acl_line(r"BUILTIN\Administrators", "(OI)(CI)(F)"),
        ]);
        let error =
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output).unwrap_err();
        assert!(error.contains("no current-user allow entry"), "{error}");
    }

    #[test]
    fn windows_acl_rejects_other_users() {
        let output = acl_output(&[
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
            acl_line(r"RUNNER-PC\alice", "(OI)(CI)(F)"),
        ]);
        let error =
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output).unwrap_err();
        assert!(error.contains("alice"), "{error}");
    }

    #[test]
    fn windows_acl_rejects_same_user_from_other_domain() {
        let output = acl_output(&[
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
            acl_line(r"OTHERDOMAIN\runneradmin", "(OI)(CI)(F)"),
        ]);
        let error =
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output).unwrap_err();
        assert!(error.contains(r"OTHERDOMAIN\runneradmin"), "{error}");
    }

    #[test]
    fn windows_acl_rejects_unqualified_user_as_current_user() {
        let output = acl_output(&[
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
            acl_line(RUNNER_USER, "(OI)(CI)(F)"),
        ]);
        let error =
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output).unwrap_err();
        assert!(error.contains(RUNNER_USER), "{error}");
    }

    #[test]
    fn windows_acl_rejects_domain_prefixed_trusted_principal_names() {
        for principal in [
            r"OTHERDOMAIN\NT AUTHORITY\SYSTEM",
            r"OTHERDOMAIN\BUILTIN\Administrators",
            r"NT AUTHORITY\SYSTEM2",
        ] {
            let output = acl_output(&[
                acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
                acl_line(principal, "(OI)(CI)(F)"),
            ]);
            let error = validate_windows_acl_output(ACL_PATH, &runner_identities(), &output)
                .expect_err(principal);
            assert!(error.contains("grants access"), "{principal}: {error}");
        }
    }

    #[test]
    fn windows_acl_rejects_untrusted_groups_and_special_principals() {
        for principal in [
            r"BUILTIN\Users",
            r"BUILTIN\Guests",
            r"Everyone",
            r"NT AUTHORITY\Authenticated Users",
            r"NT AUTHORITY\ANONYMOUS LOGON",
            r"NT AUTHORITY\NETWORK",
        ] {
            let output = acl_output(&[
                acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
                acl_line(principal, "(OI)(CI)(F)"),
            ]);
            let error = validate_windows_acl_output(ACL_PATH, &runner_identities(), &output)
                .expect_err(principal);
            assert!(error.contains("grants access"), "{principal}: {error}");
        }
    }

    #[test]
    fn windows_acl_rejects_wildcard_principals_and_access() {
        for (principal, permissions) in [
            ("*", "(F)"),
            (r"RUNNER-PC\*", "(F)"),
            (r"*S-1-1-0", "(F)"),
            (RUNNER_PRINCIPAL, "(F*)"),
            (RUNNER_PRINCIPAL, "(W?)"),
        ] {
            let output = acl_output(&[
                acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
                acl_line(principal, permissions),
            ]);
            let error = validate_windows_acl_output(ACL_PATH, &runner_identities(), &output)
                .expect_err(principal);
            assert!(!error.is_empty(), "{principal}: {error}");
        }
    }

    #[test]
    fn windows_acl_ignores_deny_entries_for_untrusted_principals() {
        let output = acl_output(&[
            acl_line(r"NT AUTHORITY\SYSTEM", "(OI)(CI)(F)"),
            acl_line(RUNNER_PRINCIPAL, "(OI)(CI)(F)"),
            acl_line(r"RUNNER-PC\alice", "(OI)(CI)(DENY)"),
        ]);
        assert_eq!(
            validate_windows_acl_output(ACL_PATH, &runner_identities(), &output),
            Ok(())
        );
    }

    #[test]
    fn windows_user_identities_include_domain_and_computer_name() {
        let identities =
            windows_user_identities_from(RUNNER_USER, Some("CONTOSO"), Some("RUNNER-PC"));
        assert_eq!(
            identities,
            vec![
                RUNNER_DOMAIN_PRINCIPAL.to_owned(),
                RUNNER_PRINCIPAL.to_owned(),
            ]
        );
        let duplicate =
            windows_user_identities_from(RUNNER_USER, Some("RUNNER-PC"), Some("runner-pc"));
        assert_eq!(duplicate, vec![RUNNER_PRINCIPAL.to_owned()]);
    }

    #[test]
    fn windows_user_identities_preserve_already_qualified_user() {
        let identities = windows_user_identities_from(
            RUNNER_DOMAIN_PRINCIPAL,
            Some("RUNNER-PC"),
            Some("RUNNER-PC"),
        );
        assert_eq!(identities, vec![RUNNER_DOMAIN_PRINCIPAL.to_owned()]);
    }

    #[test]
    fn windows_user_identities_require_exact_bare_match_without_domain() {
        let identities = windows_user_identities_from(RUNNER_USER, None, None);
        assert_eq!(identities, vec![RUNNER_USER.to_owned()]);
        let other_domain = acl_output(&[acl_line(r"OTHERDOMAIN\runneradmin", "(OI)(CI)(F)")]);
        let error = validate_windows_acl_output(ACL_PATH, &identities, &other_domain).unwrap_err();
        assert!(error.contains(r"OTHERDOMAIN\runneradmin"), "{error}");
        let bare = acl_output(&[acl_line(RUNNER_USER, "(OI)(CI)(F)")]);
        assert_eq!(
            validate_windows_acl_output(ACL_PATH, &identities, &bare),
            Ok(())
        );
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::{
        cron_dir, owner_is_live, read_executions, read_executions_raw, write_executions,
        write_private_json,
    };
    use crate::cron::cancel::{self, LiveRun};
    use crate::cron::{RunRecord, RunStatus, RunTrigger};
    use crate::home::ProfileHome;
    use crate::tools::CancelToken;
    use serde_json::json;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    fn exited_child_pid() -> u32 {
        #[cfg(windows)]
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .expect("cmd child");
        #[cfg(unix)]
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .expect("sh child");
        let pid = child.id();
        let _ = child.wait();
        pid
    }

    fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "hermex-cron-ledger-{}-{label}-{}",
            std::process::id(),
            crate::web_common::random_hex(4)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        let home =
            ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
                .expect("profile home");
        home.ensure().expect("ensure profile");
        (home, root)
    }

    fn record(job_id: &str, execution_id: &str) -> RunRecord {
        RunRecord::new(
            job_id,
            "job",
            execution_id,
            RunTrigger::Manual,
            "2026-12-31T00:00:00.000000+00:00",
        )
    }

    #[test]
    fn ledger_round_trips_and_refuses_non_object_or_missing_array() {
        let (home, root) = temp_home("parse");
        let mut running = record("job-1", "exec-1");
        running.pid = None;
        let mut done = record("job-2", "exec-2");
        done.status = RunStatus::Ok;
        done.ended_at = Some("2026-12-31T00:00:05.000000+00:00".to_owned());
        done.pid = None;
        write_executions(&home, &[running.clone(), done.clone()]).expect("write ledger");
        let parsed = read_executions_raw(&home).expect("read ledger");
        assert_eq!(parsed, vec![running, done]);

        let dir = cron_dir(&home);
        write_private_json(
            &dir,
            &dir.join("executions.json"),
            &json!({"executions": []}),
            "executions",
            super::validate_private_ledger_file,
        )
        .expect("empty ledger");
        assert!(read_executions_raw(&home).expect("empty read").is_empty());

        write_private_json(
            &dir,
            &dir.join("executions.json"),
            &json!({"executions": "not-an-array"}),
            "executions",
            super::validate_private_ledger_file,
        )
        .expect("bad shape ledger");
        let error = read_executions_raw(&home).expect_err("array required");
        assert!(error.contains("no executions array"), "{error}");

        write_private_json(
            &dir,
            &dir.join("executions.json"),
            &json!([]),
            "executions",
            super::validate_private_ledger_file,
        )
        .expect("non-object ledger");
        let error = read_executions_raw(&home).expect_err("object required");
        assert!(error.contains("must be a JSON object"), "{error}");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn owner_liveness_uses_live_registry_for_current_process_and_pid_for_others() {
        let (home, root) = temp_home("liveness");
        let current = std::process::id();

        // A record owned by this process is live only while the cancel registry holds its id.
        let live_exec = "live-current-exec";
        let mut live = record("job-live", live_exec);
        live.pid = Some(current);
        assert!(!owner_is_live(&live), "unregistered id is orphaned");
        let entry = Arc::new(LiveRun::new("job-live", live_exec, CancelToken::new()));
        assert!(cancel::register(entry));
        assert!(owner_is_live(&live), "registered live execution is live");
        cancel::unregister("job-live", live_exec);
        assert!(!owner_is_live(&live), "unregistered execution is orphaned");

        // A running record with no pid cannot prove liveness.
        let mut no_pid = record("job-nopid", "exec-nopid");
        no_pid.pid = None;
        assert!(!owner_is_live(&no_pid));

        // A worker PID that has exited cannot keep a record alive.
        let dead = exited_child_pid();
        let mut dead_plain = record("job-dead", "exec-dead");
        dead_plain.pid = Some(dead);
        assert!(!owner_is_live(&dead_plain), "dead pid must not be live");
        let mut dead_stamped = record("job-dead-stamped", "exec-dead-stamped");
        dead_stamped.pid = Some(dead);
        dead_stamped.process_started_at = Some(1);
        assert!(
            !owner_is_live(&dead_stamped),
            "dead pid with a start-time token must not be live"
        );

        // On Linux a live foreign PID is live only when the recorded start-time token matches.
        #[cfg(target_os = "linux")]
        {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("sleep child");
            let pid = child.id();
            let started = super::process_start_time(pid).expect("child start time");
            let mut matching = record("job-child", "exec-child");
            matching.pid = Some(pid);
            matching.process_started_at = Some(started);
            assert!(owner_is_live(&matching), "matching token is live");
            let mut reused = record("job-reused", "exec-reused");
            reused.pid = Some(pid);
            reused.process_started_at = Some(started.wrapping_add(1));
            assert!(!owner_is_live(&reused), "token mismatch proves PID reuse");
            let _ = child.kill();
            let _ = child.wait();
        }

        // Reconciliation flips an unowned running record to interrupted and rewrites the ledger.
        let orphan = record("job-orphan", "exec-orphan");
        let mut owned = record("job-owned", "exec-owned");
        owned.pid = Some(current);
        let owned_exec = "exec-owned";
        let owned_entry = Arc::new(LiveRun::new("job-owned", owned_exec, CancelToken::new()));
        assert!(cancel::register(owned_entry));
        write_executions(&home, &[orphan, owned]).expect("write ledger");
        let reconciled = read_executions(&home).expect("reconcile ledger");
        assert_eq!(reconciled[0].status, RunStatus::Interrupted);
        assert!(reconciled[0].ended_at.is_some());
        assert!(reconciled[0]
            .error
            .as_deref()
            .is_some_and(|message| message.contains("worker process")));
        assert_eq!(reconciled[1].status, RunStatus::Running);
        let persisted = read_executions_raw(&home).expect("persisted ledger");
        assert_eq!(persisted[0].status, RunStatus::Interrupted);
        assert_eq!(persisted[1].status, RunStatus::Running);
        cancel::unregister("job-owned", owned_exec);
        let _ = fs::remove_dir_all(root);
    }
}
