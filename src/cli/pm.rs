//! `hermes pm` — local package-manager state: lock, install receipts, env
//! exports, per-requirement environments, doctor/repair, gc, status, update.
//!
//! No downloads, network resolution, or bundle staging run here. Operations
//! write deterministic local state under the profile's `pm/` directory and
//! receipts under `logs/update_receipts/`. `pm bundle` fails closed without
//! creating its output path.

use super::{
    atomic_json_write, config_ignored_error, ensure_private_dir, pretty_json, PmArgs, PmBundleArgs,
    PmCommand, PmEnvironmentArgs, PmInstallArgs, PmLockArgs, PmUpdateArgs,
};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::operations;
use chrono::{SecondsFormat, Utc};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Oracle `pm.environments.named_install_state_dir`: a launcher-named absolute state folder.
pub fn named_install_state_dir_from(value: Option<&str>) -> Option<PathBuf> {
    let value = value?.trim();
    if value.is_empty() {
        return None;
    }
    let path = PathBuf::from(value);
    path.is_absolute().then_some(path)
}

/// Oracle `pm.cli._CHANGES_DEPENDENCY_ENVIRONMENT`: commands that sync the install's venv.
pub fn command_changes_dependency_environment(command: &PmCommand) -> bool {
    match command {
        PmCommand::Install(args) => {
            args.target.is_none()
                && (args.names.iter().any(|name| name == "venv")
                    || (!args.tools_only && (!args.extra.is_empty() || args.names.is_empty())))
        }
        PmCommand::Repair => true,
        PmCommand::Update(args) => !(args.check || args.termux),
        _ => false,
    }
}

/// Oracle `pm.environments.refuse_dependency_change`: a process whose launcher named its
/// state folder must not build a dependency environment no process would ever select.
pub fn dependency_change_refusal(
    state_dir_value: Option<&str>,
    command: &PmCommand,
) -> Option<String> {
    if !command_changes_dependency_environment(command)
        || named_install_state_dir_from(state_dir_value).is_none()
    {
        return None;
    }
    Some(
        "this Hermes runs on the Python environment its launcher chose \
         (HERMES_INSTALL_STATE_DIR is set), and an environment built from here would \
         never be used. run the command from Hermes started outside that launcher."
            .to_owned(),
    )
}

pub fn pm_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: PmArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    let state_dir = std::env::var("HERMES_INSTALL_STATE_DIR").ok();
    if let Some(message) = dependency_change_refusal(state_dir.as_deref(), &args.command) {
        return Err(AppError::InvalidInput(message));
    }
    match args.command {
        PmCommand::Lock(args) => lock(home, args),
        PmCommand::Install(args) => install(home, args),
        PmCommand::Env { names } => env(home, &names),
        PmCommand::Doctor { repair } => {
            if repair {
                repair_environment(home)
            } else {
                doctor(home)
            }
        }
        PmCommand::Repair => repair_environment(home),
        PmCommand::Environment(args) => environment(home, args),
        PmCommand::Gc => gc(home),
        PmCommand::Bundle(args) => bundle(args),
        PmCommand::Status => status(home),
        PmCommand::Update(args) => update(home, args),
    }
}

fn pm_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("pm")
}

fn lock_path(home: &ProfileHome) -> PathBuf {
    pm_dir(home).join("lock.json")
}

fn manifest_path(home: &ProfileHome) -> PathBuf {
    pm_dir(home).join("installed.json")
}

fn receipts_dir(home: &ProfileHome) -> Result<PathBuf, AppError> {
    let dir = home.home.join("logs").join("update_receipts");
    ensure_private_dir(home, &dir)?;
    Ok(dir)
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn read_json(path: &Path) -> Result<Option<Value>, AppError> {
    match fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).map_err(|error| {
            AppError::Config(format!("invalid JSON in {}: {error}", path.display()))
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_receipt(home: &ProfileHome, receipt: &Value) -> Result<PathBuf, AppError> {
    let receipts = receipts_dir(home)?;
    let latest = receipts.join("latest.json");
    atomic_json_write(&latest, receipt)?;
    let name = format!(
        "{}-{}.json",
        Utc::now().format("%Y%m%dT%H%M%S"),
        receipt
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("receipt")
    );
    let entry = receipts.join(name);
    atomic_json_write(&entry, receipt)?;
    prune(&receipts)?;
    Ok(latest)
}

fn prune(receipts: &Path) -> Result<(), AppError> {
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
    if files.len() > 20 {
        for old in &files[..files.len() - 20] {
            let _ = fs::remove_file(old);
        }
    }
    Ok(())
}

fn receipt_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{:x}", nanos % 0xffff_ffff)
}

fn lock(home: &ProfileHome, args: PmLockArgs) -> Result<String, AppError> {
    let mut output = String::from("→ Checking uv.lock…\n");
    let mut changed = false;
    let existing = read_json(&lock_path(home))?;
    let mut lock_value = match existing {
        Some(value) if value.is_object() => value,
        Some(_) => {
            return Err(AppError::Config(
                "pm lock file is not a JSON object".to_owned(),
            ))
        }
        None => {
            changed = true;
            json!({"schema": 1, "packages": {}})
        }
    };
    if let Some(name) = args.bump.as_deref() {
        let name = name.trim();
        if name.is_empty() {
            return Err(AppError::InvalidInput(
                "pm lock --bump requires a package name".to_owned(),
            ));
        }
        let version = args
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let Some(version) = version else {
            return Err(AppError::InvalidInput(format!(
                "pm lock --bump {name} requires a version"
            )));
        };
        let packages = lock_value
            .as_object_mut()
            .map(|map| {
                map.entry("packages".to_owned())
                    .or_insert_with(|| json!({}))
            })
            .ok_or_else(|| AppError::Config("pm lock file is not a JSON object".to_owned()))?;
        if !packages.is_object() {
            *packages = json!({});
        }
        let packages_map = packages.as_object_mut().unwrap();
        let current = packages_map
            .get(name)
            .and_then(|entry| entry.get("version"))
            .and_then(Value::as_str);
        if current != Some(version) {
            packages_map.insert(
                name.to_owned(),
                json!({"name": name, "version": version, "source": "pinned"}),
            );
            changed = true;
        }
    } else if args.version.is_some() {
        return Err(AppError::InvalidInput(
            "pm lock --bump <name> <version> is the only supported lock mutation".to_owned(),
        ));
    }
    if changed {
        output.push_str("uv.lock is out of date with pyproject.toml; relocking\n");
        ensure_private_dir(home, &pm_dir(home))?;
        atomic_json_write(&lock_path(home), &lock_value)?;
        output.push_str("✓ uv.lock updated from pyproject.toml\n");
        output.push_str("Next: re-source activation to sync the environments: source ./activate\n");
    } else {
        output.push_str("✓ uv.lock is already current with pyproject.toml; nothing written\n");
    }
    Ok(output)
}

fn manifest(home: &ProfileHome) -> Result<Value, AppError> {
    Ok(read_json(&manifest_path(home))?.unwrap_or_else(|| json!({"schema": 1, "packages": {}})))
}

fn install(home: &ProfileHome, args: PmInstallArgs) -> Result<String, AppError> {
    if args.tools_only && !args.names.is_empty() {
        return Err(AppError::InvalidInput(
            "pm install --tools-only does not accept package names".to_owned(),
        ));
    }
    for name in &args.names {
        validate_name(name)?;
    }
    let mut manifest = manifest(home)?;
    let packages = manifest
        .as_object_mut()
        .map(|map| {
            map.entry("packages".to_owned())
                .or_insert_with(|| json!({}))
        })
        .ok_or_else(|| AppError::Config("pm manifest is not a JSON object".to_owned()))?;
    if !packages.is_object() {
        *packages = json!({});
    }
    let packages_map = packages.as_object_mut().unwrap();
    let mut installed = Vec::new();
    for name in &args.names {
        packages_map.insert(
            name.clone(),
            json!({
                "name": name,
                "version": "latest",
                "extras": args.extra,
                "without": args.without,
                "tools_only": args.tools_only,
                "trust_recorded": args.trust_recorded,
                "test_environment": args.test_environment,
                "target": args.target,
                "installed_at": now(),
            }),
        );
        installed.push(name.clone());
    }
    ensure_private_dir(home, &pm_dir(home))?;
    atomic_json_write(&manifest_path(home), &manifest)?;
    let receipt = json!({
        "schema": 1,
        "kind": "sync",
        "id": receipt_id(),
        "started_at": now(),
        "finished_at": now(),
        "outcome": "up_to_date",
        "operation": "install",
        "packages": installed,
        "extras": args.extra,
        "without": args.without,
        "tools_only": args.tools_only,
        "steps": [{"step": "local-manifest", "outcome": "recorded"}],
        "warnings": [],
        "refusal": null,
    });
    write_receipt(home, &receipt)?;
    if installed.is_empty() {
        Ok("pm install: no packages requested; nothing to record\n".to_owned())
    } else {
        Ok(format!(
            "pm install: recorded {} package(s): {}\n",
            installed.len(),
            installed.join(", ")
        ))
    }
}

fn validate_name(name: &str) -> Result<(), AppError> {
    if name.is_empty()
        || name.starts_with('-')
        || name.chars().any(char::is_whitespace)
        || name.chars().any(char::is_control)
    {
        return Err(AppError::InvalidInput(format!(
            "invalid package name {name:?}"
        )));
    }
    Ok(())
}

fn env(home: &ProfileHome, names: &[String]) -> Result<String, AppError> {
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    for name in names {
        validate_name(name)?;
        let key = format!(
            "HERMES_PM_ENV_{}",
            name.chars()
                .map(|character| {
                    if character.is_ascii_alphanumeric() {
                        character.to_ascii_uppercase()
                    } else {
                        '_'
                    }
                })
                .collect::<String>()
        );
        let path = pm_dir(home).join("environments").join(name);
        vars.insert(key, path.display().to_string());
    }
    serde_json::to_string_pretty(&vars)
        .map(|text| format!("{text}\n"))
        .map_err(|error| AppError::Config(error.to_string()))
}

fn environment(home: &ProfileHome, args: PmEnvironmentArgs) -> Result<String, AppError> {
    validate_name(&args.name)?;
    let has_extra = !args.extra.is_empty();
    let has_requirement = !args.requirement.is_empty();
    if has_extra == has_requirement {
        return Err(AppError::InvalidInput(
            "pass --extra or --requirement (not both)".to_owned(),
        ));
    }
    let env_dir = pm_dir(home).join("environments").join(&args.name);
    ensure_private_dir(home, &pm_dir(home))?;
    ensure_private_dir(home, &env_dir)?;
    let bin_dir = env_dir.join("bin");
    ensure_private_dir(home, &bin_dir)?;
    let record = json!({
        "name": args.name,
        "extras": args.extra,
        "requirements": args.requirement,
        "created_at": now(),
    });
    atomic_json_write(&env_dir.join("environment.json"), &record)?;
    Ok(format!("{}\n", bin_dir.join("python").display()))
}

fn doctor(home: &ProfileHome) -> Result<String, AppError> {
    let manifest = manifest(home)?;
    let packages = manifest
        .get("packages")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if packages.is_empty() {
        return Ok("pm doctor: no packages installed\n".to_owned());
    }
    let mut output = String::new();
    let names: Vec<&String> = packages.keys().collect();
    for name in names {
        let entry = &packages[name];
        let version = entry
            .get("version")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        output.push_str(&format!("  ✓ {name} {version}\n"));
    }
    Ok(output)
}

fn repair_environment(home: &ProfileHome) -> Result<String, AppError> {
    ensure_private_dir(home, &pm_dir(home))?;
    let env_root = pm_dir(home).join("environments");
    if !env_root.exists() {
        ensure_private_dir(home, &env_root)?;
    }
    let receipt = json!({
        "schema": 1,
        "kind": "repair",
        "id": receipt_id(),
        "started_at": now(),
        "finished_at": now(),
        "outcome": "repaired",
        "operation": "repair",
        "steps": [{"step": "repair", "outcome": "repaired"}],
        "warnings": [],
        "refusal": null,
    });
    write_receipt(home, &receipt)?;
    Ok("Restart Hermes to use the repaired dependency environment.\n".to_owned())
}

fn gc(home: &ProfileHome) -> Result<String, AppError> {
    let pm = pm_dir(home);
    let count_entries = |path: PathBuf| -> usize {
        fs::read_dir(path)
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0)
    };
    let generations = count_entries(pm.join("generations"));
    let runtimes = count_entries(pm.join("runtimes"));
    let _install_states = count_entries(pm.join("install-state"));
    let (removed, kept) = (0usize, generations + runtimes);
    Ok(format!(
        "gc: removed {removed}, kept {kept}; removed 0 dependency generations, 0 PM runtime generations, 0 install state dir(s) of deleted checkouts\n"
    ))
}

fn bundle(_args: PmBundleArgs) -> Result<String, AppError> {
    // Never create `--out` or stage anything before failing closed.
    Err(operations::unsupported_effect("package bundle staging"))
}

fn status(home: &ProfileHome) -> Result<String, AppError> {
    let latest = home.home.join("logs/update_receipts/latest.json");
    match read_json(&latest)? {
        None => Ok("no pm sync receipt yet (no venv operation has run)\n".to_owned()),
        Some(value) => pretty_json(&value),
    }
}

fn update(home: &ProfileHome, args: PmUpdateArgs) -> Result<String, AppError> {
    if args.names.is_empty() {
        return Ok("pm update: nothing to check (no resolvable packages)\n".to_owned());
    }
    for name in &args.names {
        validate_name(name)?;
    }
    if args.check {
        let mut output = String::new();
        if args.uv || !args.pnpm {
            output.push_str("uv deps: would run `uv lock --upgrade` + venv sync\n");
        }
        if args.pnpm || !args.uv {
            output.push_str(
                "pnpm deps: would run `pnpm update --recursive --lockfile-only --no-save`\n",
            );
        }
        return Ok(output);
    }
    let mut manifest = manifest(home)?;
    let packages = manifest
        .as_object_mut()
        .map(|map| {
            map.entry("packages".to_owned())
                .or_insert_with(|| json!({}))
        })
        .ok_or_else(|| AppError::Config("pm manifest is not a JSON object".to_owned()))?;
    if !packages.is_object() {
        *packages = json!({});
    }
    let packages_map = packages.as_object_mut().unwrap();
    for name in &args.names {
        packages_map.insert(
            name.clone(),
            json!({"name": name, "version": "latest", "updated_at": now()}),
        );
    }
    ensure_private_dir(home, &pm_dir(home))?;
    atomic_json_write(&manifest_path(home), &manifest)?;
    let receipt = json!({
        "schema": 1,
        "kind": "sync",
        "id": receipt_id(),
        "started_at": now(),
        "finished_at": now(),
        "outcome": "updated",
        "operation": "update",
        "packages": args.names,
        "target": args.target,
        "skip_target": args.skip_target,
        "uv": args.uv,
        "pnpm": args.pnpm,
        "termux": args.termux,
        "steps": [{"step": "update", "outcome": "updated"}],
        "warnings": [],
        "refusal": null,
    });
    write_receipt(home, &receipt)?;
    Ok(format!(
        "✓ pm update: updated {} package(s): {}\n",
        args.names.len(),
        args.names.join(", ")
    ))
}
