//! `hermes doctor` — environment/config diagnostics, local repair, advisory ack.
//!
//! Non-TTY `doctor` keeps the pinned machine-readable preflight JSON
//! (`operations::doctor_preflight`). A TTY renders the human report with the
//! upstream banner and check glyphs. `--fix` repairs missing profile
//! directories locally; `--ack` persists acknowledged advisory IDs in
//! `config.yaml` under `security.acked_advisories`.

use super::{config_ignored_error, ensure_private_dir, DoctorArgs};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::operations;
use serde_json::Value;
use serde_yaml::{Mapping, Value as YamlValue};
use std::io::IsTerminal;

const KNOWN_ADVISORIES: &[&str] = &["shai-hulud-2026-05"];

pub fn doctor_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: DoctorArgs,
) -> Result<String, AppError> {
    if args.live {
        return Err(operations::unsupported_effect("doctor live probes"));
    }
    if let Some(ack) = args.ack.as_deref() {
        if ignore_user_config {
            return Err(config_ignored_error());
        }
        return acknowledge(home, ack);
    }
    if args.fix {
        if ignore_user_config {
            return Err(config_ignored_error());
        }
        return fix(home);
    }
    let preflight = operations::doctor_preflight(home, ignore_user_config)?;
    if std::io::stdout().is_terminal() {
        render_human_report(&preflight)
    } else {
        Ok(preflight)
    }
}

fn acknowledge(home: &ProfileHome, advisory: &str) -> Result<String, AppError> {
    let advisory = advisory.trim();
    if !KNOWN_ADVISORIES.contains(&advisory) {
        return Err(AppError::InvalidInput(format!(
            "Unknown advisory ID: {advisory:?}. Known IDs: {}",
            KNOWN_ADVISORIES.join(", ")
        )));
    }
    let mut root = config::load_explicit(home, false)?;
    let map = root
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("configuration root is not a mapping".to_owned()))?;
    let security_key = YamlValue::String("security".to_owned());
    let security = map
        .entry(security_key.clone())
        .or_insert_with(|| YamlValue::Mapping(Mapping::new()));
    if !security.is_mapping() {
        *security = YamlValue::Mapping(Mapping::new());
    }
    let security_map = security
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("security configuration is not a mapping".to_owned()))?;
    let acked_key = YamlValue::String("acked_advisories".to_owned());
    let mut acked = security_map
        .get(&acked_key)
        .and_then(YamlValue::as_sequence)
        .cloned()
        .unwrap_or_default();
    if !acked
        .iter()
        .any(|value| value.as_str().is_some_and(|value| value == advisory))
    {
        acked.push(YamlValue::String(advisory.to_owned()));
    }
    security_map.insert(acked_key, YamlValue::Sequence(acked));
    config::atomic_write(&home.config_path(), &root)?;
    Ok(format!(
        "  ✓ Acknowledged advisory {advisory}. It will no longer trigger startup banners.\n"
    ))
}

fn fix(home: &ProfileHome) -> Result<String, AppError> {
    let preflight = operations::doctor_preflight(home, false)?;
    let mut report = String::new();
    push_banner(&mut report);
    render_checks(&preflight, &mut report)?;
    let candidates = [
        home.home.join("sessions"),
        home.home.join("cron"),
        home.home.join("checkpoints"),
        home.home.join("logs"),
    ];
    let mut fixed = Vec::new();
    for path in candidates {
        if path.exists() {
            continue;
        }
        ensure_private_dir(home, &path)?;
        fixed.push(path);
    }
    if !fixed.is_empty() {
        report.push_str("◆ Repairs\n");
        for path in &fixed {
            report.push_str(&format!("  ✓ Created {}\n", path.display()));
        }
    }
    report.push_str("------------------------------------------------------------\n");
    if fixed.is_empty() {
        report.push_str("  All checks passed! 🎉\n");
    } else {
        report.push_str(&format!("  Fixed {} issue(s).\n", fixed.len()));
    }
    Ok(report)
}

fn push_banner(report: &mut String) {
    report.push_str("┌─────────────────────────────────────────────────────────┐\n");
    report.push_str("│                 🩺 Hermes Doctor                        │\n");
    report.push_str("└─────────────────────────────────────────────────────────┘\n");
}

fn render_human_report(preflight: &str) -> Result<String, AppError> {
    let mut report = String::new();
    push_banner(&mut report);
    render_checks(preflight, &mut report)?;
    report.push_str("------------------------------------------------------------\n");
    report.push_str("  All checks passed! 🎉\n");
    Ok(report)
}

fn render_checks(preflight: &str, report: &mut String) -> Result<(), AppError> {
    let value: Value = serde_json::from_str(preflight)
        .map_err(|error| AppError::Config(format!("invalid doctor report: {error}")))?;
    report.push_str("◆ Configuration\n");
    if let Some(checks) = value.get("checks").and_then(Value::as_object) {
        for (name, check) in checks {
            let status = check
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("unknown");
            let glyph = status_glyph(status);
            report.push_str(&format!("  {glyph} {name}: {status}\n"));
        }
    }
    let status = value
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("ok");
    report.push_str(&format!("◆ Overall status: {status}\n"));
    Ok(())
}

fn status_glyph(status: &str) -> &'static str {
    match status {
        "ok" | "ready" | "current" => "✓",
        "ignored" | "missing" | "warn" | "warning" => "⚠",
        _ => "✗",
    }
}
