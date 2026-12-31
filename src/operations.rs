use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};

pub const RELEASE_VERSION: &str = "1.1.2";

/// Display/update-compare version for this build. Release workflows inject the git tag via
/// `HERMEX_BUILD_TAG` (e.g. `v1.1.0-p7-rs`); source builds fall back to the upstream version.
pub fn build_version() -> &'static str {
    match option_env!("HERMEX_BUILD_TAG") {
        Some(tag) if tag.starts_with('v') && tag.len() > 1 => &tag[1..],
        Some(tag) if !tag.is_empty() && tag != "main" && tag != "HEAD" => tag,
        _ => RELEASE_VERSION,
    }
}

/// Parse a Hermex build version or release tag into its numeric core and optional
/// patch number. Release tags use `v<upstream>-rs` for an upstream release and
/// `v<upstream>-pN-rs` for local patches (`p1`, `p2`, …), so the patch number is
/// the release ordering inside one upstream version.
pub fn parse_build_version(text: &str) -> Option<(Vec<u64>, u64)> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    if trimmed.is_empty() {
        return None;
    }
    let mut segments = trimmed.split(['-', '+']);
    let core = segments.next().unwrap_or(trimmed);
    let parts = core
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<u64>>>()?;
    if parts.is_empty() {
        return None;
    }
    let patch = segments
        .filter_map(|segment| segment.strip_prefix(['p', 'P']))
        .find_map(|digits| digits.parse::<u64>().ok())
        .unwrap_or(0);
    Some((parts, patch))
}

/// Compare two build versions/tags by numeric core, then by patch number.
/// Returns `None` when either value is not a parseable version.
pub fn compare_build_versions(left: &str, right: &str) -> Option<Ordering> {
    let (left_parts, left_patch) = parse_build_version(left)?;
    let (right_parts, right_patch) = parse_build_version(right)?;
    let len = left_parts.len().max(right_parts.len());
    for index in 0..len {
        let left_value = left_parts.get(index).copied().unwrap_or(0);
        let right_value = right_parts.get(index).copied().unwrap_or(0);
        match left_value.cmp(&right_value) {
            Ordering::Equal => {}
            other => return Some(other),
        }
    }
    Some(left_patch.cmp(&right_patch))
}

/// Whether `latest` is a newer build than `current`.
pub fn build_version_gt(latest: &str, current: &str) -> Option<bool> {
    Some(compare_build_versions(latest, current)? == Ordering::Greater)
}

/// Whether two version strings identify the same release build (ignoring a
/// leading `v` and equivalent `-rs` / no-suffix spellings of patch 0).
pub fn same_build_version(left: &str, right: &str) -> bool {
    match (parse_build_version(left), parse_build_version(right)) {
        (Some(left), Some(right)) => left == right,
        _ => {
            left.trim().trim_start_matches(['v', 'V'])
                == right.trim().trim_start_matches(['v', 'V'])
        }
    }
}

/// Extract the `Hermex v<version>` token from a `--version` line.
pub fn parse_version_output(text: &str) -> Option<String> {
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Hermex v") {
            if let Some(token) = rest.split_whitespace().next() {
                let token = token.trim_end_matches(',').trim();
                if !token.is_empty() {
                    return Some(token.trim_start_matches(['v', 'V']).to_owned());
                }
            }
        }
    }
    None
}

/// Read the on-disk executable's `--version` identity without spawning a shell.
pub fn on_disk_version(exe: &Path) -> Option<String> {
    let output = crate::util::hidden_command(exe)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse_version_output(&String::from_utf8_lossy(&output.stdout))
}

fn is_hermex_executable(exe: &Path) -> bool {
    exe.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "hermex.exe"
                    | "hermex-desktop.exe"
                    | "hermes-agent-rs.exe"
                    | "hermex"
                    | "hermes-agent-rs"
            )
        })
}

/// Running process version vs on-disk executable version.
///
/// `bundleSwapPending`: the on-disk binary is newer than the running process, so a restart
/// loads it. `bundleOutOfSync`: the two versions disagree and the on-disk binary is not newer
/// (repair/reinstall needed). Both false when they match or either version is unreadable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VersionSkew {
    pub running: String,
    pub on_disk: Option<String>,
    pub swap_pending: bool,
    pub out_of_sync: bool,
}

impl VersionSkew {
    pub fn guidance(&self) -> Option<String> {
        let disk = self.on_disk.as_deref()?;
        if self.swap_pending {
            Some(format!(
                "Running Hermex v{} but the installed binary on disk is v{disk}. Restart Hermex to load the update.",
                self.running
            ))
        } else if self.out_of_sync {
            Some(format!(
                "Running Hermex v{} but the installed binary on disk is v{disk}. Reinstall or repair Hermex so the client and backend match.",
                self.running
            ))
        } else {
            None
        }
    }
}

pub fn version_skew(running: &str, on_disk: Option<&str>) -> VersionSkew {
    let running = running.trim().trim_start_matches(['v', 'V']).to_owned();
    let disk = on_disk
        .map(|value| value.trim().trim_start_matches(['v', 'V']).to_owned())
        .filter(|value| !value.is_empty());
    let mut swap_pending = false;
    let mut out_of_sync = false;
    if let Some(disk) = disk.as_deref() {
        if !running.is_empty() && !same_build_version(&running, disk) {
            swap_pending = build_version_gt(disk, &running).unwrap_or(false);
            out_of_sync = !swap_pending;
        }
    }
    VersionSkew {
        running,
        on_disk: disk,
        swap_pending,
        out_of_sync,
    }
}

/// Running-vs-installed skew for the current process.
///
/// The probe runs only for known Hermex executable names so test harnesses and unrelated
/// host binaries are never re-executed with `--version`.
pub fn current_version_skew() -> VersionSkew {
    // Desktop version/update polls call this repeatedly; spawning `hermex --version` on each
    // call costs hundreds of ms on Windows. Cache the probe (keyed by the running executable)
    // for a short TTL so a freshly swapped binary is still noticed promptly.
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};
    static CACHE: OnceLock<Mutex<Option<(std::path::PathBuf, Instant, VersionSkew)>>> =
        OnceLock::new();
    let running = build_version();
    let exe = std::env::current_exe()
        .ok()
        .filter(|exe| is_hermex_executable(exe));
    let Some(exe) = exe else {
        return version_skew(running, None);
    };
    let cache = CACHE.get_or_init(|| Mutex::new(None));
    if let Ok(guard) = cache.lock() {
        if let Some((cached_exe, at, skew)) = guard.as_ref() {
            if *cached_exe == exe
                && at.elapsed() < Duration::from_secs(15)
                && skew.running == running
            {
                return skew.clone();
            }
        }
    }
    let disk = on_disk_version(&exe);
    let skew = version_skew(running, disk.as_deref());
    if let Ok(mut guard) = cache.lock() {
        *guard = Some((exe, Instant::now(), skew.clone()));
    }
    skew
}

/// Uncached probe for post-update verification: a binary replaced moments ago must be observed
/// immediately even if a version poll populated the short-TTL cache.
pub fn current_version_skew_refreshed() -> VersionSkew {
    let running = build_version();
    let disk = std::env::current_exe()
        .ok()
        .filter(|exe| is_hermex_executable(exe))
        .and_then(|exe| on_disk_version(&exe));
    version_skew(running, disk.as_deref())
}
pub const RELEASE_DATE: &str = "2026.9.24";
pub const UPSTREAM_COMMIT: &str = "4f19896848cf7d09d934ec99c12f1c2e6c7de6ec";
/// Latest `_config_version` stamp in the pinned oracle's DEFAULT_CONFIG
/// (`hermes_cli/config_defaults.py`, `"_config_version": 59`).
pub const LATEST_CONFIG_VERSION: u64 = 59;

pub fn setup_preflight(
    home: &ProfileHome,
    section: Option<&str>,
    ignore_user_config: bool,
) -> Result<String, AppError> {
    let checks = local_checks(home, ignore_user_config)?;
    render_report(
        "setup",
        "preflight",
        json!({
            "section": section,
            "checks": checks,
            "notes": [
                "non-interactive preflight only; pass a section or --reset/--reconfigure/--quick to configure",
                "no configuration, dependency, service, or credential changes were attempted"
            ]
        }),
    )
}

pub fn update_preflight(
    home: &ProfileHome,
    mode: &str,
    branch: Option<&str>,
    channel: Option<&str>,
    ignore_user_config: bool,
) -> Result<String, AppError> {
    let branch = normalize_branch(branch)?;
    let checks = local_checks(home, ignore_user_config)?;
    let skew = current_version_skew();
    render_report(
        "update",
        mode,
        json!({
            "checks": checks,
            "request": {
                "branch": branch,
                "channel": channel,
                "network_required": true,
            },
            "availability": null,
            "changes": [],
            "running_version": skew.running,
            "installed_version": skew.on_disk,
            "bundleSwapPending": skew.swap_pending,
            "bundleOutOfSync": skew.out_of_sync,
            "skew_message": skew.guidance(),
            "notes": [
                "offline update preflight; installed Windows builds query the release feed for --check",
                "no repository, dependency, service, or profile changes were attempted"
            ]
        }),
    )
}

pub fn doctor_preflight(home: &ProfileHome, ignore_user_config: bool) -> Result<String, AppError> {
    let checks = local_checks(home, ignore_user_config)?;
    let healthy = ["config", "env", "state_db"].iter().all(|key| {
        checks
            .get(*key)
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|status| matches!(status, "ok" | "missing" | "present" | "ignored"))
    }) && checks
        .get("packaging")
        .and_then(|value| value.get("status"))
        .and_then(Value::as_str)
        .is_some_and(|status| status == "ready");
    render_report(
        "doctor",
        "static",
        json!({
            "checks": checks,
            "status": if healthy { "ok" } else { "attention_required" },
            "notes": [
                "only bounded local metadata was inspected",
                "credentials and network health probes were not accessed"
            ]
        }),
    )
}

pub fn pm_preflight(
    home: &ProfileHome,
    operation: &str,
    ignore_user_config: bool,
) -> Result<String, AppError> {
    let checks = local_checks(home, ignore_user_config)?;
    render_report(
        "pm",
        operation,
        json!({
            "checks": checks,
            "status": "preflight_only",
            "notes": [
                "package-manager state is not installed or repaired by this candidate",
                "no package download, environment sync, or bundle staging was attempted"
            ]
        }),
    )
}

/// Bounded `hermes config check` report (upstream `hermes_cli/config.py`
/// `_cmd_config_check`): strict raw read of the profile config, the
/// `_config_version` stamp compared with the pinned latest, and missing keys
/// relative to this candidate's own `config::default_config()`. Upstream's
/// full DEFAULT_CONFIG, required/optional env tables, and saved-config
/// diagnostics are not reproduced; no config or environment values are
/// emitted. Under `--ignore-user-config` the user file is not opened at all
/// and the defaults view is reported, matching the candidate's isolation
/// invariant for ignored runs.
pub fn config_check_report(
    home: &ProfileHome,
    ignore_user_config: bool,
) -> Result<String, AppError> {
    let (config_status, raw) = config_check(home, ignore_user_config)?;
    let (current_version, missing) = match (&raw, config_status.status) {
        (Some(raw), "ok") => (
            coerce_config_version(raw.get("_config_version")),
            missing_candidate_keys(raw),
        ),
        // Missing file reads as latest/latest and a file with no stamp
        // reads as 0 (upstream `check_config_version`); an ignored run
        // serves defaults, so it also reads as latest.
        (_, "missing") | (_, "ignored") => (LATEST_CONFIG_VERSION, Vec::new()),
        _ => (LATEST_CONFIG_VERSION, Vec::new()),
    };
    let env = bounded_file_check(&home.env_path(), "env")?;
    let mut report = serde_json::Map::new();
    report.insert("schema".into(), json!("hermes-rs/config-check@1"));
    report.insert("command".into(), json!("config"));
    report.insert("mode".into(), json!("check"));
    report.insert("external_effects".into(), json!(false));
    report.insert("mutations".into(), json!([]));
    report.insert("release".into(), release_json());
    report.insert(
        "checks".into(),
        json!({
            "profile": {
                "name": home.name,
                "root": home.root.display().to_string(),
                "home": home.home.display().to_string(),
                "status": "ok"
            },
            "config": {
                "path": config_status.path,
                "status": config_status.status,
                "current_version": current_version,
                "latest_version": LATEST_CONFIG_VERSION,
                "update_available": current_version < LATEST_CONFIG_VERSION,
            },
            "env": env,
            "redaction": {
                "credentials_read": false,
                "config_values_emitted": false,
                "environment_values_emitted": false
            }
        }),
    );
    report.insert("missing_config_keys".into(), json!(missing));
    report.insert(
        "notes".into(),
        json!([
            "bounded candidate check: version stamp and missing keys relative to the candidate default config only",
            "upstream DEFAULT_CONFIG, env-var tables, and saved-config diagnostics are not reproduced",
            "no configuration or environment values were emitted",
            if ignore_user_config {
                "user config was ignored and not read"
            } else {
                "user config was read only to validate its shape and version stamp"
            }
        ]),
    );
    serde_json::to_string_pretty(&Value::Object(report))
        .map(|text| text + "\n")
        .map_err(|error| AppError::Config(error.to_string()))
}

pub fn unsupported_effect(effect: &str) -> AppError {
    AppError::UnsupportedEffect(format!(
        "{effect} is not implemented; no external effect was attempted"
    ))
}

fn release_json() -> Value {
    json!({
        "version": build_version(),
        "date": RELEASE_DATE,
        "upstream_commit": UPSTREAM_COMMIT,
    })
}

fn render_report(command: &str, mode: &str, body: Value) -> Result<String, AppError> {
    let mut report = serde_json::Map::new();
    report.insert("schema".into(), json!("hermes-rs/preflight@1"));
    report.insert("command".into(), json!(command));
    report.insert("mode".into(), json!(mode));
    report.insert("external_effects".into(), json!(false));
    report.insert("mutations".into(), json!([]));
    report.insert("release".into(), release_json());
    if let Value::Object(fields) = body {
        report.extend(fields);
    }
    serde_json::to_string_pretty(&Value::Object(report))
        .map(|text| text + "\n")
        .map_err(|error| AppError::Config(error.to_string()))
}

fn local_checks(home: &ProfileHome, ignore_user_config: bool) -> Result<Value, AppError> {
    let (config, _raw) = config_check(home, ignore_user_config)?;
    let config = json!({"path": config.path, "status": config.status});
    let env = bounded_file_check(&home.env_path(), "env")?;
    let state_db = bounded_file_check(&home.state_path(), "state_db")?;
    let packaging = packaging_check();
    Ok(json!({
        "profile": {
            "name": home.name,
            "root": home.root.display().to_string(),
            "home": home.home.display().to_string(),
            "status": "ok"
        },
        "config": config,
        "env": env,
        "state_db": state_db,
        "packaging": packaging,
        "redaction": {
            "credentials_read": false,
            "config_values_emitted": false,
            "environment_values_emitted": false
        }
    }))
}

struct ConfigStatus {
    path: String,
    status: &'static str,
}

fn config_check(
    home: &ProfileHome,
    ignore_user_config: bool,
) -> Result<(ConfigStatus, Option<serde_yaml::Value>), AppError> {
    let path = home.config_path();
    ensure_bounded(home, &path, "config")?;
    if ignore_user_config {
        return Ok((
            ConfigStatus {
                path: path.display().to_string(),
                status: "ignored",
            },
            None,
        ));
    }
    let Some(metadata) = safe_metadata(&path, "config")? else {
        return Ok((
            ConfigStatus {
                path: path.display().to_string(),
                status: "missing",
            },
            None,
        ));
    };
    if metadata.file_type().is_symlink() {
        return Err(AppError::InvalidInput(format!(
            "config path is unsafe: {}",
            path.display()
        )));
    }
    if !metadata.is_file() {
        return Err(AppError::InvalidInput(format!(
            "config path is not a regular file: {}",
            path.display()
        )));
    }
    let text = fs::read_to_string(&path).map_err(|_| {
        AppError::Config(format!("configuration cannot be read: {}", path.display()))
    })?;
    let value: serde_yaml::Value = serde_yaml::from_str(&text)
        .map_err(|_| AppError::Config(format!("configuration is malformed: {}", path.display())))?;
    if !value.is_mapping() {
        return Err(AppError::Config(format!(
            "configuration root is not a mapping: {}",
            path.display()
        )));
    }
    Ok((
        ConfigStatus {
            path: path.display().to_string(),
            status: "ok",
        },
        Some(value),
    ))
}

/// Mirror upstream `_coerce_config_version`: booleans and unparseable values
/// are 0 (legacy), negatives clamp to 0, floats truncate.
fn coerce_config_version(value: Option<&serde_yaml::Value>) -> u64 {
    let Some(value) = value else { return 0 };
    match value {
        serde_yaml::Value::Bool(_) | serde_yaml::Value::Null => 0,
        serde_yaml::Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                u64::try_from(int).unwrap_or(0)
            } else if let Some(uint) = number.as_u64() {
                uint
            } else if let Some(float) = number.as_f64() {
                if float.is_finite() && float > 0.0 {
                    float.trunc() as u64
                } else {
                    0
                }
            } else {
                0
            }
        }
        serde_yaml::Value::String(text) => text
            .trim()
            .parse::<i64>()
            .ok()
            .and_then(|int| u64::try_from(int).ok())
            .unwrap_or(0),
        _ => 0,
    }
}

/// Missing keys of the candidate defaults in the raw on-disk mapping,
/// recursing into nested mappings like upstream `get_missing_config_fields`
/// (keys starting with `_` are skipped).
fn missing_candidate_keys(raw: &serde_yaml::Value) -> Vec<String> {
    fn walk(
        defaults: &serde_yaml::Mapping,
        current: &serde_yaml::Mapping,
        prefix: &str,
        missing: &mut Vec<String>,
    ) {
        for (key, default_value) in defaults {
            let Some(key) = key.as_str() else {
                continue;
            };
            if key.starts_with('_') {
                continue;
            }
            let full_key = if prefix.is_empty() {
                key.to_owned()
            } else {
                format!("{prefix}.{key}")
            };
            match current.get(serde_yaml::Value::String(key.to_owned())) {
                None => missing.push(full_key),
                Some(current_value) => {
                    if let (
                        serde_yaml::Value::Mapping(defaults),
                        serde_yaml::Value::Mapping(current),
                    ) = (default_value, current_value)
                    {
                        walk(defaults, current, &full_key, missing);
                    }
                }
            }
        }
    }
    let mut missing = Vec::new();
    if let (serde_yaml::Value::Mapping(defaults), serde_yaml::Value::Mapping(current)) =
        (config::check_default_config(), raw)
    {
        walk(&defaults, current, "", &mut missing);
    }
    missing
}

/// Normalize an update branch like upstream `_resolve_update_branch`
/// (trim; blank means the default), and fail closed on values this
/// preflight must never pass to a future git invocation.
fn normalize_branch(branch: Option<&str>) -> Result<Option<String>, AppError> {
    let Some(branch) = branch else {
        return Ok(None);
    };
    let branch = branch.trim();
    if branch.is_empty() {
        return Ok(None);
    }
    if branch.starts_with('-')
        || branch
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(AppError::InvalidInput(format!(
            "invalid update branch: {branch:?}"
        )));
    }
    Ok(Some(branch.to_owned()))
}

fn bounded_file_check(path: &Path, label: &str) -> Result<Value, AppError> {
    let metadata = safe_metadata(path, label)?;
    let status = match metadata {
        None => "missing",
        Some(metadata) if metadata.file_type().is_symlink() => "unsafe_symlink",
        Some(metadata) if metadata.is_file() => "present",
        Some(_) => "unsafe_type",
    };
    Ok(json!({
        "path": path.display().to_string(),
        "status": status,
    }))
}

fn safe_metadata(path: &Path, label: &str) -> Result<Option<fs::Metadata>, AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(AppError::InvalidInput(format!(
            "{label} path cannot be inspected: {}",
            path.display()
        ))),
    }
}

fn ensure_bounded(home: &ProfileHome, path: &Path, label: &str) -> Result<(), AppError> {
    if !path.starts_with(&home.home) {
        return Err(AppError::InvalidInput(format!(
            "{label} path escapes profile home: {}",
            path.display()
        )));
    }
    Ok(())
}

fn packaging_check() -> Value {
    let source_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let manifest = source_root.join("Cargo.toml");
    let lockfile = source_root.join("Cargo.lock");
    let manifest_status = package_file_status(&manifest);
    let lockfile_status = package_file_status(&lockfile);
    let ready = manifest_status == "present" && lockfile_status == "present";
    json!({
        "source_root": source_root.display().to_string(),
        "manifest": manifest.display().to_string(),
        "lockfile": lockfile.display().to_string(),
        "manifest_status": manifest_status,
        "lockfile_status": lockfile_status,
        "status": if ready { "ready" } else { "blocked" },
        "network_required": false,
        "effects": "not_performed"
    })
}

fn package_file_status(path: &Path) -> &'static str {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => "unsafe_symlink",
        Ok(metadata) if metadata.is_file() => "present",
        Ok(_) => "unsafe_type",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => "missing",
        Err(_) => "inaccessible",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_version_order_ranks_patch_tags_in_numeric_order() {
        assert_eq!(parse_build_version("v1.1.2-rs"), Some((vec![1, 1, 2], 0)));
        assert_eq!(parse_build_version("1.1.2-p1-rs"), Some((vec![1, 1, 2], 1)));
        assert_eq!(
            parse_build_version("V1.1.2-P10-rs"),
            Some((vec![1, 1, 2], 10))
        );
        assert_eq!(parse_build_version("not-a-version"), None);
        assert_eq!(build_version_gt("v1.1.2-p1-rs", "1.1.2-rs"), Some(true));
        assert_eq!(build_version_gt("v1.1.2-p2-rs", "1.1.2-p1-rs"), Some(true));
        assert_eq!(build_version_gt("v1.1.2-p10-rs", "1.1.2-p2-rs"), Some(true));
        assert_eq!(build_version_gt("v1.1.2-p1-rs", "1.1.2-p2-rs"), Some(false));
        assert_eq!(build_version_gt("v1.1.2-rs", "1.1.2"), Some(false));
        assert_eq!(build_version_gt("v1.1.3-rs", "1.1.2-p9-rs"), Some(true));
        assert_eq!(build_version_gt("v1.1.2-p2-rs", "1.1.2-p2-rs"), Some(false));
        assert_eq!(build_version_gt("garbage", "1.1.2"), None);
    }

    #[test]
    fn same_build_version_treats_base_and_rs_alike_but_not_patches() {
        assert!(same_build_version("1.1.2", "v1.1.2-rs"));
        assert!(same_build_version("1.1.2-p1-rs", "v1.1.2-p1-rs"));
        assert!(!same_build_version("1.1.2", "v1.1.2-p1-rs"));
        assert!(!same_build_version("1.1.2-p1-rs", "v1.1.2-p2-rs"));
        assert!(!same_build_version("1.1.2-rs", "v1.1.3-rs"));
    }

    #[test]
    fn version_skew_distinguishes_swap_pending_from_out_of_sync() {
        let same = version_skew("1.1.2-p3-rs", Some("v1.1.2-p3-rs"));
        assert!(!same.swap_pending);
        assert!(!same.out_of_sync);
        assert!(same.guidance().is_none());

        let swapped = version_skew("1.1.2-p2-rs", Some("1.1.2-p3-rs"));
        assert!(swapped.swap_pending);
        assert!(!swapped.out_of_sync);
        assert!(swapped
            .guidance()
            .unwrap()
            .contains("Restart Hermex to load the update"));

        let stale = version_skew("1.1.2-p3-rs", Some("1.1.2-p2-rs"));
        assert!(!stale.swap_pending);
        assert!(stale.out_of_sync);
        assert!(stale
            .guidance()
            .unwrap()
            .contains("Reinstall or repair Hermex"));

        let unknown = version_skew("1.1.2-p3-rs", None);
        assert!(!unknown.swap_pending);
        assert!(!unknown.out_of_sync);
        assert!(unknown.guidance().is_none());
    }

    #[test]
    fn version_output_parser_reads_hermex_lines_only() {
        assert_eq!(
            parse_version_output(
                "Hermex v1.1.2-p3-rs (2026.9.24) · stable · upstream Hermes Agent 4f19896848cf\nInstall method: standalone\n"
            ),
            Some("1.1.2-p3-rs".to_owned())
        );
        assert_eq!(
            parse_version_output("Hermes v1.1.2-p3-rs (2026.9.24)"),
            None,
            "upstream Hermes output must not be mistaken for Hermex"
        );
        assert_eq!(parse_version_output("garbage"), None);
    }
}
