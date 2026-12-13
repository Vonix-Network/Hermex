use crate::error::AppError;
use crate::home::ProfileHome;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

pub const RELEASE_VERSION: &str = "1.0.3";
pub const RELEASE_DATE: &str = "2026.9.24";
pub const UPSTREAM_COMMIT: &str = "0d1146454c1f98757ec420f14ab480c29dc8367e";

pub fn setup_preflight(home: &ProfileHome, section: Option<&str>) -> Result<String, AppError> {
    let checks = local_checks(home)?;
    render_report(
        "setup",
        "preflight",
        json!({
            "section": section,
            "checks": checks,
            "notes": [
                "interactive setup is not implemented in this candidate",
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
) -> Result<String, AppError> {
    let checks = local_checks(home)?;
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
            "notes": [
                "network update discovery is not implemented in this candidate",
                "no repository, dependency, service, or profile changes were attempted"
            ]
        }),
    )
}

pub fn doctor_preflight(home: &ProfileHome) -> Result<String, AppError> {
    let checks = local_checks(home)?;
    let healthy = ["config", "env", "state_db"].iter().all(|key| {
        checks
            .get(*key)
            .and_then(|value| value.get("status"))
            .and_then(Value::as_str)
            .is_some_and(|status| matches!(status, "ok" | "missing" | "present"))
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

pub fn pm_preflight(home: &ProfileHome, operation: &str) -> Result<String, AppError> {
    let checks = local_checks(home)?;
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

pub fn unsupported_effect(effect: &str) -> AppError {
    AppError::UnsupportedEffect(format!(
        "{effect} is not implemented; no external effect was attempted"
    ))
}

fn render_report(command: &str, mode: &str, body: Value) -> Result<String, AppError> {
    let mut report = serde_json::Map::new();
    report.insert("schema".into(), json!("hermes-rs/preflight@1"));
    report.insert("command".into(), json!(command));
    report.insert("mode".into(), json!(mode));
    report.insert("external_effects".into(), json!(false));
    report.insert("mutations".into(), json!([]));
    if let Value::Object(fields) = body {
        report.extend(fields);
    }
    serde_json::to_string_pretty(&Value::Object(report))
        .map(|text| text + "\n")
        .map_err(|error| AppError::Config(error.to_string()))
}

fn local_checks(home: &ProfileHome) -> Result<Value, AppError> {
    let config = config_check(home)?;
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

fn config_check(home: &ProfileHome) -> Result<Value, AppError> {
    let path = home.config_path();
    ensure_bounded(home, &path, "config")?;
    let Some(metadata) = safe_metadata(&path, "config")? else {
        return Ok(json!({"path": path.display().to_string(), "status": "missing"}));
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
    Ok(json!({"path": path.display().to_string(), "status": "ok"}))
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
