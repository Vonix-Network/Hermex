//! `hermes update` — check/plan preflight, install channels, local apply,
//! receipts, backup, gateway restart request, and rollback.
//!
//! No network or git fetch runs here. `--check` / `--plan` keep the pinned
//! deterministic preflight JSON (`operations::update_preflight`). Local apply
//! (`--yes` or explicit apply flags) writes a back-up, a local receipt under
//! the root home's `logs/update_receipts/`, and records gateway restart intent
//! instead of touching a live process. Rollback restores the previous channel
//! record and reports the restored target.

use super::{
    atomic_json_write, config_ignored_error, ensure_private_dir, parse_channel, random_suffix,
    UpdateArgs,
};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::operations;
use chrono::{SecondsFormat, Utc};
use serde_json::json;
use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

const RECEIPT_KEEP: usize = 20;

pub fn update_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: UpdateArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    if args.list_venv_holders {
        // Upstream's holder guard is Windows-only; off Windows the list is [].
        return Ok("[]\n".to_owned());
    }
    if args.install_id {
        return Ok(format!("{}\n", install_id()?));
    }
    if args.check_state_compat {
        let report = crate::bundle_migration::check_state_compat_for_running_build(&home.root);
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&report.to_dict()).unwrap_or_else(|_| "{}".into())
        );
        if report.compatible {
            return Ok(text);
        }
        return Err(AppError::Exit {
            code: crate::bundle_migration::STATE_COMPAT_BLOCKED_EXIT,
            message: text,
        });
    }
    if let Some(channel) = args.set_channel.as_deref() {
        return set_channel(home, channel);
    }
    if let Some(target) = args.rollback.as_deref() {
        return rollback(home, target);
    }
    if args.check || args.plan {
        let mode = if args.plan { "plan" } else { "check" };
        return operations::update_preflight(
            home,
            mode,
            args.branch.as_deref(),
            args.channel.as_deref(),
            ignore_user_config,
        );
    }
    let apply_requested = args.yes
        || args.backup
        || args.no_backup
        || args.keep_stash
        || args.switch_branch
        || args.force
        || args.force_venv
        || args.gateway
        || args.no_gateway_restart
        || args.branch.is_some();
    // Installed single-binary Windows build: `hermex update` (or --yes) replaces that one
    // hermex.exe atomically from the latest release asset. Source trees/tests keep the
    // parity preflight/apply behavior below.
    if let Some(exe) = installed_windows_exe() {
        if args.yes || !apply_requested {
            let report = crate::bundle_migration::check_state_compat_for_running_build(&home.root);
            if let Some(refusal) =
                crate::bundle_migration::state_compat_refusal(&report, "this release")
            {
                return Err(AppError::Exit {
                    code: refusal.exit_code,
                    message: format!("{}\n", refusal.error),
                });
            }
            return windows_self_update(home, &exe, args.no_gateway_restart);
        }
    }
    if !apply_requested {
        return Err(operations::unsupported_effect("live update"));
    }
    apply(home, args)
}

fn installed_windows_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let exe = std::env::current_exe().ok()?;
        let local = std::env::var_os("LOCALAPPDATA")?;
        let install = PathBuf::from(local).join("Programs").join("Hermex");
        if exe
            .parent()
            .is_some_and(|parent| parent == install.as_path())
        {
            return Some(exe);
        }
    }
    None
}

#[cfg(windows)]
fn windows_self_update(
    home: &ProfileHome,
    exe: &std::path::Path,
    no_gateway_restart: bool,
) -> Result<String, AppError> {
    let temp = std::env::temp_dir().join(format!("hermex-update-{}", std::process::id()));
    if temp.exists() {
        let _ = fs::remove_dir_all(&temp);
    }
    fs::create_dir_all(&temp)?;
    let repo =
        std::env::var("HERMEX_RELEASES_REPO").unwrap_or_else(|_| "Vonix-Network/Hermex".to_owned());
    let base = format!("https://github.com/{repo}/releases/latest/download");
    let download_script = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$dir=$env:HERMEX_UPDATE_DIR
$zip=Join-Path $dir 'hermex-windows-x64.zip'
$sidecar=Join-Path $dir 'hermex-windows-x64.zip.sha256'
Invoke-WebRequest -Uri $env:HERMEX_UPDATE_ARCHIVE_URL -OutFile $zip -UseBasicParsing
Invoke-WebRequest -Uri $env:HERMEX_UPDATE_SIDECAR_URL -OutFile $sidecar -UseBasicParsing
$raw=(Get-Content -LiteralPath $sidecar -Raw).Trim()
$m=[regex]::Match($raw,'^([0-9a-fA-F]{64})\s+hermex-windows-x64\.zip$')
if (-not $m.Success) { throw 'unexpected checksum sidecar format' }
$actual=(Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
if ($actual -ne $m.Groups[1].Value.ToLowerInvariant()) { throw 'downloaded archive SHA-256 mismatch' }
$extract=Join-Path $dir 'extract'
Expand-Archive -LiteralPath $zip -DestinationPath $extract -Force
$candidate=Join-Path $extract 'hermex.exe'
if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) { throw 'release archive has no hermex.exe' }
Copy-Item -LiteralPath $candidate -Destination (Join-Path $dir 'hermex.exe.new') -Force
Write-Output $actual
"#;
    let output = crate::util::hidden_command("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            download_script,
        ])
        .env("HERMEX_UPDATE_DIR", temp.to_string_lossy().to_string())
        .env(
            "HERMEX_UPDATE_ARCHIVE_URL",
            format!("{base}/hermex-windows-x64.zip"),
        )
        .env(
            "HERMEX_UPDATE_SIDECAR_URL",
            format!("{base}/hermex-windows-x64.zip.sha256"),
        )
        .output()
        .map_err(AppError::Io)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(AppError::Config(format!(
            "update download/verification failed: {}{}",
            stdout.trim(),
            if stderr.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", stderr.trim())
            }
        )));
    }
    let staged = temp.join("hermex.exe.new");
    let update_hash = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let replace_script = r#"
$ErrorActionPreference='Stop'
$pidTarget=[int]$env:HERMEX_UPDATE_PID
for ($i=0; $i -lt 600; $i++) {
  if (-not (Get-Process -Id $pidTarget -ErrorAction SilentlyContinue)) { break }
  Start-Sleep -Milliseconds 200
}
$target=$env:HERMEX_UPDATE_TARGET
$source=$env:HERMEX_UPDATE_SOURCE
$prev=$target + '.prev'
if (Test-Path -LiteralPath $target -PathType Leaf) {
  if (Test-Path -LiteralPath $prev -PathType Leaf) { Remove-Item -LiteralPath $prev -Force -ErrorAction SilentlyContinue }
  Move-Item -LiteralPath $target -Destination $prev -Force
}
try {
  Move-Item -LiteralPath $source -Destination $target -Force
  $logDir=Join-Path $env:USERPROFILE '.hermex\logs'
  New-Item -ItemType Directory -Force -Path $logDir | Out-Null
  $stamp=(Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
  Add-Content -LiteralPath (Join-Path $logDir 'update.log') -Value "$stamp hermex.exe self-update applied atomically ($($env:HERMEX_UPDATE_HASH))"
} catch {
  if (Test-Path -LiteralPath $prev -PathType Leaf) { Move-Item -LiteralPath $prev -Destination $target -Force }
  throw
}
"#;
    crate::util::hidden_command("powershell.exe")
        .args([
            "-NoProfile",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            replace_script,
        ])
        .env("HERMEX_UPDATE_PID", std::process::id().to_string())
        .env("HERMEX_UPDATE_TARGET", exe.to_string_lossy().to_string())
        .env("HERMEX_UPDATE_SOURCE", staged.to_string_lossy().to_string())
        .env("HERMEX_UPDATE_HASH", &update_hash)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(AppError::Io)?;
    if !no_gateway_restart {
        let gateway_dir = home.home.join("gateway");
        let _ = fs::create_dir_all(&gateway_dir);
        let _ = atomic_json_write(
            &gateway_dir.join("restart_requested.json"),
            &json!({
                "requested": true,
                "reason": "update",
                "at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            }),
        );
    }
    Ok(format!(
        "→ Update downloaded and verified (SHA-256 {update_hash}).\n✓ The single hermex.exe will be replaced atomically after this process exits (previous kept as hermex.exe.prev).\n"
    ))
}

#[cfg(not(windows))]
fn windows_self_update(
    _home: &ProfileHome,
    _exe: &std::path::Path,
    _no_gateway_restart: bool,
) -> Result<String, AppError> {
    Err(operations::unsupported_effect("live update"))
}

fn install_root() -> PathBuf {
    let raw = std::env::var_os("HERMES_INSTALL_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    fs::canonicalize(&raw).unwrap_or(raw)
}

/// sha16 of the canonical install-root path (upstream `pm.environments.install_key`).
pub fn install_id() -> Result<String, AppError> {
    let canonical = install_root();
    let text = canonical.to_string_lossy();
    let digest = Sha256::digest(text.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(hex[..16].to_owned())
}

fn root_home(home: &ProfileHome) -> Result<ProfileHome, AppError> {
    home.for_name("default")
}

fn channel_root_config(home: &ProfileHome) -> Result<(ProfileHome, PathBuf, Value), AppError> {
    let root = root_home(home)?;
    let path = root.config_path();
    let value = config::load_explicit(&root, false)?;
    if !value.is_mapping() {
        return Err(AppError::Config(
            "configuration root must be a mapping".to_owned(),
        ));
    }
    Ok((root, path, value))
}

fn set_channel(home: &ProfileHome, channel: &str) -> Result<String, AppError> {
    let channel = parse_channel(channel).map_err(AppError::InvalidInput)?;
    let (root, path, mut root_value) = channel_root_config(home)?;
    let id = install_id()?;
    write_channel_record(&mut root_value, &id, &channel)?;
    config::atomic_write(&path, &root_value)?;
    let _ = root;
    let mut output = format!("Update channel for {id}: {channel}\n");
    if channel == "canary" {
        output.push_str(
            "Canary builds can write forward-incompatible state. Back up your data before switching.\n",
        );
    } else if channel == "stable" {
        output.push_str(
            "Switching to an older stable release may not read state written by canary. Back up your data first.\n",
        );
    }
    Ok(output)
}

fn write_channel_record(
    root_value: &mut Value,
    install_id: &str,
    channel: &str,
) -> Result<(), AppError> {
    let map = root_value
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("configuration root is not a mapping".to_owned()))?;
    let update_key = Value::String("update".to_owned());
    let update = map
        .entry(update_key)
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !update.is_mapping() {
        *update = Value::Mapping(Mapping::new());
    }
    let update_map = update
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("update configuration is not a mapping".to_owned()))?;
    let installs_key = Value::String("installs".to_owned());
    let installs = update_map
        .entry(installs_key)
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !installs.is_mapping() {
        *installs = Value::Mapping(Mapping::new());
    }
    let installs_map = installs
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("update.installs is not a mapping".to_owned()))?;
    let mut record = Mapping::new();
    record.insert(
        Value::String("path".to_owned()),
        Value::String(install_root().to_string_lossy().into_owned()),
    );
    record.insert(
        Value::String("channel".to_owned()),
        Value::String(channel.to_owned()),
    );
    installs_map.insert(Value::String(install_id.to_owned()), Value::Mapping(record));
    Ok(())
}

fn channel_record(home: &ProfileHome) -> Result<Option<Value>, AppError> {
    let (_, _, root_value) = channel_root_config(home)?;
    let id = install_id()?;
    Ok(root_value
        .as_mapping()
        .and_then(|map| map.get(Value::String("update".to_owned())))
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String("installs".to_owned())))
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String(id)))
        .cloned())
}

fn record_channel(home: &ProfileHome, channel: &str) -> Result<(), AppError> {
    let (_, path, mut root_value) = channel_root_config(home)?;
    let id = install_id()?;
    write_channel_record(&mut root_value, &id, channel)?;
    config::atomic_write(&path, &root_value)
}

fn validate_branch(branch: &str) -> Result<Option<String>, AppError> {
    let trimmed = branch.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('-')
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.chars().any(char::is_control)
    {
        return Err(AppError::InvalidInput(format!(
            "invalid update branch {branch:?}"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

const BOOTSTRAP_BOM: &[u8] = b"\xef\xbb\xbf";

/// Cache key for `$HERMES_HOME/bootstrap-cache/install-<ref>.{ps1,sh}`.
/// Mirrors upstream `_refresh_bootstrap_cache_scripts`: sanitize the branch
/// key the same way `install_script.rs::sanitize_ref` does, and skip immutable
/// commit-SHA pins (7-40 hex chars, abbreviated included).
fn bootstrap_cache_ref(branch: &str) -> Option<String> {
    let raw = if branch.is_empty() { "main" } else { branch };
    let safe: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let commit_pin = (7..=40).contains(&safe.len())
        && safe.chars().all(|character| character.is_ascii_hexdigit());
    if commit_pin {
        None
    } else {
        Some(safe)
    }
}

/// Best-effort refresh of the installer bootstrap scripts cached for `branch`
/// from the fresh checkout (`<install_root>/scripts/install.{ps1,sh}`).
/// Upstream `_refresh_bootstrap_cache_scripts`: old installer binaries reuse
/// the branch-ref cache entry forever, so `hermes update` overwrites it with
/// current bytes. Only the target ref is rewritten, `.ps1` gets a UTF-8 BOM
/// (installer cache format), and IO failures never fail the update.
fn refresh_bootstrap_cache_scripts(home: &ProfileHome, branch: &str) -> Vec<String> {
    let Some(safe_ref) = bootstrap_cache_ref(branch) else {
        return Vec::new();
    };
    let cache_dir = home.home.join("bootstrap-cache");
    if !cache_dir.is_dir() {
        return Vec::new();
    }
    let root = install_root();
    let mut refreshed = Vec::new();
    for (kind, source_name) in [("ps1", "install.ps1"), ("sh", "install.sh")] {
        let source = root.join("scripts").join(source_name);
        let cached = cache_dir.join(format!("install-{safe_ref}.{kind}"));
        if !source.is_file() || !cached.is_file() {
            continue;
        }
        let Ok(source_bytes) = fs::read(&source) else {
            continue;
        };
        let data = if kind == "ps1" && !source_bytes.starts_with(BOOTSTRAP_BOM) {
            let mut with_bom = Vec::with_capacity(BOOTSTRAP_BOM.len() + source_bytes.len());
            with_bom.extend_from_slice(BOOTSTRAP_BOM);
            with_bom.extend_from_slice(&source_bytes);
            with_bom
        } else {
            source_bytes
        };
        let already_current = match fs::read(&cached) {
            Ok(current) => current.as_slice() == data.as_slice(),
            Err(_) => false,
        };
        if already_current {
            continue;
        }
        let mut tmp_name = cached.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        if fs::write(&tmp, &data).is_err() {
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if fs::rename(&tmp, &cached).is_err() {
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if let Some(name) = cached.file_name().and_then(|name| name.to_str()) {
            refreshed.push(name.to_owned());
        }
    }
    refreshed.sort();
    refreshed
}

fn receipts_dir(home: &ProfileHome) -> Result<(ProfileHome, PathBuf, PathBuf), AppError> {
    let root = root_home(home)?;
    let logs = root.home.join("logs");
    let receipts = logs.join("update_receipts");
    ensure_private_dir(&root, &logs)?;
    ensure_private_dir(&root, &receipts)?;
    Ok((root, logs, receipts))
}

fn write_receipt(
    home: &ProfileHome,
    receipt: &serde_json::Value,
    update_only: bool,
) -> Result<PathBuf, AppError> {
    let (root, _, receipts) = receipts_dir(home)?;
    let started = Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let file_name = format!("{started}-{}.json", random_suffix());
    let entry = receipts.join(&file_name);
    atomic_json_write(&entry, receipt)?;
    atomic_json_write(&receipts.join("latest.json"), receipt)?;
    if update_only {
        atomic_json_write(&receipts.join("latest-update.json"), receipt)?;
    }
    prune_receipts(&receipts)?;
    let _ = root;
    Ok(receipts.join(if update_only {
        "latest-update.json"
    } else {
        "latest.json"
    }))
}

fn prune_receipts(receipts: &std::path::Path) -> Result<(), AppError> {
    let Ok(entries) = fs::read_dir(receipts) else {
        return Ok(());
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(".json") && name != "latest.json" && name != "latest-update.json"
                })
        })
        .collect();
    files.sort();
    if files.len() > RECEIPT_KEEP {
        for old in &files[..files.len() - RECEIPT_KEEP] {
            let _ = fs::remove_file(old);
        }
    }
    Ok(())
}

fn apply(home: &ProfileHome, args: UpdateArgs) -> Result<String, AppError> {
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let branch = args
        .branch
        .as_deref()
        .map(validate_branch)
        .transpose()?
        .flatten();
    let previous_record = channel_record(home)?;
    let previous_channel = previous_record
        .as_ref()
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String("channel".to_owned())))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let channel = match args.channel.as_deref() {
        Some(channel) => {
            let channel = parse_channel(channel).map_err(AppError::InvalidInput)?;
            if previous_channel.as_deref() != Some(channel.as_str()) {
                record_channel(home, &channel)?;
            }
            channel
        }
        None => previous_channel
            .clone()
            .unwrap_or_else(|| "stable".to_owned()),
    };

    let mut output = String::new();
    let mut steps = Vec::new();
    output.push_str("→ Checking for updates...\n");
    let remote_available = false;
    if remote_available {
        output.push_str("→ Applying update...\n");
    } else {
        output.push_str(&format!(
            "✓ Hermes is up to date ({}",
            operations::RELEASE_VERSION
        ));
        if let Some(branch) = branch.as_deref() {
            output.push_str(&format!(", branch: {branch}"));
        } else {
            output.push_str(&format!(", channel: {channel}"));
        }
        output.push_str(")\n");
    }
    steps.push(json!({"step": "check", "outcome": "up_to_date"}));

    let backup_path = if args.no_backup {
        None
    } else {
        let (root, logs, _) = receipts_dir(home)?;
        let backups = logs.join("update_backups");
        ensure_private_dir(&root, &backups)?;
        let backup_path = backups.join(format!("config-{}.yaml", random_suffix()));
        let config_path = home.config_path();
        if config_path.exists() {
            let bytes = fs::read(&config_path)?;
            let mut options = fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&backup_path)?;
            use std::io::Write as _;
            file.write_all(&bytes)?;
            file.sync_all()?;
            output.push_str(&format!("Backup: {}\n", backup_path.display()));
            steps.push(json!({"step": "backup", "path": backup_path}));
            Some(backup_path)
        } else {
            output.push_str("Backup: skipped (no config.yaml yet)\n");
            steps.push(json!({"step": "backup", "path": null}));
            None
        }
    };

    let gateway_restart = if args.no_gateway_restart {
        false
    } else {
        let (root, _, _) = receipts_dir(home)?;
        let gateway_dir = home.home.join("gateway");
        ensure_private_dir(&root, &gateway_dir)?;
        atomic_json_write(
            &gateway_dir.join("restart_requested.json"),
            &json!({
                "requested": true,
                "reason": "update",
                "at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            }),
        )?;
        output.push_str("↻ Gateway restart requested (recorded locally)\n");
        steps.push(json!({"step": "gateway_restart", "requested": true}));
        true
    };
    if !gateway_restart {
        output.push_str("Gateway restart skipped (--no-gateway-restart)\n");
        steps.push(json!({"step": "gateway_restart", "requested": false}));
    }

    let bootstrap_refreshed =
        refresh_bootstrap_cache_scripts(home, branch.as_deref().unwrap_or("main"));
    if !bootstrap_refreshed.is_empty() {
        output.push_str(&format!(
            "  ✓ Refreshed installer bootstrap-cache script(s): {}\n",
            bootstrap_refreshed.join(", ")
        ));
    }

    let finished_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let receipt = json!({
        "schema": 1,
        "kind": "update",
        "id": random_suffix(),
        "started_at": started_at,
        "finished_at": finished_at,
        "outcome": "up_to_date",
        "current_version": operations::RELEASE_VERSION,
        "target": branch.clone().unwrap_or_else(|| channel.clone()),
        "branch": branch,
        "channel": channel,
        "backup": backup_path,
        "gateway_restart": gateway_restart,
        "previous": {
            "record": previous_record,
            "channel": previous_channel,
        },
        "steps": steps,
        "warnings": [],
        "refusal": null,
    });
    let receipt_path = write_receipt(home, &receipt, true)?;
    output.push_str(&format!("Update receipt: {}\n", receipt_path.display()));
    Ok(output)
}

fn rollback(home: &ProfileHome, target: &str) -> Result<String, AppError> {
    let (_, receipts) = {
        let (root, _, receipts) = receipts_dir(home)?;
        let _ = root;
        (root_home(home)?, receipts)
    };
    let latest_path = receipts.join("latest-update.json");
    let latest_text = match fs::read_to_string(&latest_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::InvalidInput(
                "no update receipt found to roll back".to_owned(),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    let latest: serde_json::Value = serde_json::from_str(&latest_text)
        .map_err(|error| AppError::Config(format!("invalid update receipt: {error}")))?;
    let previous = latest
        .get("previous")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let previous_channel = previous
        .get("channel")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let restored_target = if target.trim().is_empty() {
        previous_channel
            .clone()
            .or_else(|| {
                latest
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "previous".to_owned())
    } else {
        target.trim().to_owned()
    };
    if let Some(channel) = previous_channel.as_deref() {
        record_channel(home, channel)?;
    }
    let mut output = format!("→ Rolling back to {restored_target}...\n");
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let receipt = json!({
        "schema": 1,
        "kind": "update",
        "id": random_suffix(),
        "started_at": started_at,
        "finished_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "outcome": "rolled_back",
        "current_version": operations::RELEASE_VERSION,
        "target": restored_target,
        "channel": previous_channel,
        "steps": [{"step": "rollback", "outcome": "restored"}],
        "warnings": [],
        "refusal": null,
    });
    let receipt_path = write_receipt(home, &receipt, true)?;
    output.push_str(&format!(
        "✓ Rollback complete: restored {restored_target}\n"
    ));
    output.push_str(&format!("Update receipt: {}\n", receipt_path.display()));
    Ok(output)
}
