//! Global emergency stop (ESTOP): `hermex pause` / `hermex resume`.
//!
//! A sentinel file at `<profile home>/ESTOP` (and the fleet root's ESTOP when different) holds
//! new cron/kanban/gateway/CLI turns while it exists. In-flight work is never killed. The body is
//! optional JSON `{"reason", "engaged_at"}`; an empty or corrupt file still counts as engaged.

use crate::error::AppError;
use crate::home::ProfileHome;
use serde_json::json;
use std::path::{Path, PathBuf};

pub const SENTINEL_NAME: &str = "ESTOP";

fn candidate_paths(home: &ProfileHome) -> Vec<PathBuf> {
    let primary = home.home.join(SENTINEL_NAME);
    let root = home.root.join(SENTINEL_NAME);
    if root != primary {
        vec![primary, root]
    } else {
        vec![primary]
    }
}

pub fn sentinel_path(home: &ProfileHome) -> PathBuf {
    home.home.join(SENTINEL_NAME)
}

/// True when any candidate sentinel exists (a stat error fails safe).
pub fn is_engaged(home: &ProfileHome) -> bool {
    candidate_paths(home).iter().any(|path| path.exists())
}

pub fn is_engaged_path(profile_home: &Path) -> bool {
    if profile_home.join(SENTINEL_NAME).exists() {
        return true;
    }
    profile_home
        .parent()
        .map(|parent| parent.join(SENTINEL_NAME))
        .is_some_and(|parent_sentinel| {
            parent_sentinel.exists() && parent_sentinel != profile_home.join(SENTINEL_NAME)
        })
}

/// `(engaged, reason)` from the sentinel body; a corrupt file reports engaged with no reason.
pub fn state(home: &ProfileHome) -> Option<(bool, Option<String>)> {
    for path in candidate_paths(home) {
        if !path.exists() {
            continue;
        }
        let reason = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_owned)
            });
        return Some((true, reason));
    }
    None
}

pub fn engagement_reason_path(profile_home: &Path) -> Option<Option<String>> {
    let primary = profile_home.join(SENTINEL_NAME);
    let parent = profile_home
        .parent()
        .map(|parent| parent.join(SENTINEL_NAME));
    for path in std::iter::once(primary).chain(parent) {
        if !path.exists() {
            continue;
        }
        let reason = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|value| {
                value
                    .get("reason")
                    .and_then(serde_json::Value::as_str)
                    .map(str::trim)
                    .filter(|reason| !reason.is_empty())
                    .map(str::to_owned)
            });
        return Some(reason);
    }
    None
}

pub fn engage(home: &ProfileHome, reason: Option<&str>) -> Result<PathBuf, AppError> {
    let path = sentinel_path(home);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let payload = json!({
        "engaged_at": chrono::Utc::now().to_rfc3339(),
        "reason": reason.map(str::trim).filter(|value| !value.is_empty()),
    });
    std::fs::write(
        &path,
        format!("{}\n", serde_json::to_string_pretty(&payload).unwrap()),
    )?;
    Ok(path)
}

pub fn disengage(home: &ProfileHome) -> bool {
    let mut lifted = false;
    for path in candidate_paths(home) {
        if std::fs::remove_file(&path).is_ok() {
            lifted = true;
        }
    }
    lifted
}
