//! `hermes skills` over the profile's local `skills/` index and the local official
//! optional-skill catalog.
//!
//! Registry-backed sources (GitHub, ClawHub, URL) need a network fetcher that this
//! candidate does not ship; official `optional-skills/` installs and updates use the
//! same quarantine, scan, destination-refusal and lock policy as the v1.0.8 hub.

use super::{pretty_json, table, tool_call};
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::skill_revocation::{installed_notice, match_installed, refuse_install, revocations};
use crate::skills_guard::{
    bundle_content_hash, content_hash, format_scan_report, scan_bundle, should_allow_install,
    SCANNER_VERSION,
};
use crate::skills_hub::{
    check_hub_updates, hub_lock_path, resolve_lock_install_path, Provenance, SkillLock, Source,
    UpdateStatus,
};
use crate::skills_hub_install::{
    append_audit_log, check_install_destination, discard_quarantine, ensure_hub_dirs,
    install_skill_from_quarantine, load_official_bundle, quarantine_bundle, InstallDestination,
    InstallSkillOutcome, SkillBundle,
};
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Args)]
pub struct SkillsArgs {
    #[command(subcommand)]
    pub command: Option<SkillsCommand>,
}

#[derive(Debug, Subcommand)]
pub enum SkillsCommand {
    /// List installed skills
    List {
        /// Output JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Show a skill's SKILL.md content
    Show {
        /// Skill name from `hermes skills list`
        name: String,
    },
    /// Install a skill from a registry
    Install {
        /// Skill identifier, e.g. official/category/name
        identifier: String,
        /// Category folder to install into
        #[arg(long, default_value = "")]
        category: String,
        /// Override the skill name (URL sources)
        #[arg(long = "name", default_value = "")]
        name_override: String,
        /// Reinstall an existing skill or replace an unmanaged local copy
        #[arg(long)]
        force: bool,
        /// Skip confirmation prompts
        #[arg(long)]
        yes: bool,
    },
    /// Update installed hub skills
    Update {
        /// Specific skill to update (default: all)
        name: Option<String>,
        /// Overwrite skills that have local edits
        #[arg(long)]
        force: bool,
    },
    /// Check installed hub skills for upstream updates
    Check {
        /// Specific skill to check (default: all)
        name: Option<String>,
    },
}

pub fn skills_command(home: &ProfileHome, args: SkillsArgs) -> Result<String, AppError> {
    match args.command.unwrap_or(SkillsCommand::List { json: false }) {
        SkillsCommand::List { json } => list(home, json),
        SkillsCommand::Show { name } => show(home, &name),
        SkillsCommand::Install {
            identifier,
            category,
            name_override,
            force,
            yes,
        } => {
            let _ = (name_override, yes);
            install(home, &identifier, &category, force)
        }
        SkillsCommand::Update { name, force } => update(home, name.as_deref(), force),
        SkillsCommand::Check { name } => check(home, name.as_deref()),
    }
}

fn hub_error(error: crate::skills_hub::HubError) -> AppError {
    AppError::InvalidInput(error.to_string())
}

fn install(
    home: &ProfileHome,
    identifier: &str,
    category: &str,
    force: bool,
) -> Result<String, AppError> {
    let skills_dir = home.skills_dir();
    ensure_hub_dirs(&skills_dir).map_err(hub_error)?;
    if let Err(revoked) = refuse_install(&home.home, identifier, "", None, "") {
        append_audit_log(
            &skills_dir,
            "BLOCKED",
            identifier,
            "hub",
            "community",
            "revoked",
            "",
        );
        return Err(AppError::InvalidInput(format!("Not installed: {revoked}")));
    }
    let optional_dir = optional_skills_dir(home);
    let Some(bundle) = optional_dir
        .as_deref()
        .and_then(|root| load_official_bundle(root, identifier))
    else {
        return Err(AppError::InvalidInput(format!(
            "skill installation for {identifier:?} failed: the skills hub could not resolve it \
             from the local official catalog (network registries are unavailable), so no skill \
             was installed"
        )));
    };
    if let Err(revoked) = refuse_install(
        &home.home,
        &bundle.identifier,
        bundle.source.source_id(),
        Some(&bundle.metadata),
        &bundle_content_hash(&bundle.files),
    ) {
        append_audit_log(
            &skills_dir,
            "BLOCKED",
            identifier,
            "hub",
            "community",
            "revoked",
            "",
        );
        return Err(AppError::InvalidInput(format!("Not installed: {revoked}")));
    }
    let category = if category.trim().is_empty() {
        default_category(&bundle)
    } else {
        category.trim().to_string()
    };
    match check_install_destination(&skills_dir, &bundle.name, &category, force, false)
        .map_err(hub_error)?
    {
        InstallDestination::AlreadyInstalled { warning, hint, .. } => {
            return Ok(format!("{warning}\n{hint}\n"));
        }
        InstallDestination::UnmanagedExistent { message, .. } => {
            return Err(AppError::InvalidInput(message));
        }
        InstallDestination::Proceed => {}
    }
    let scan = scan_bundle(
        &bundle.name,
        "official",
        Some(bundle.trust_level.as_str()),
        &bundle.files,
    );
    let (allowed, reason) = should_allow_install(&scan, force);
    if allowed != Some(true) {
        return Err(AppError::InvalidInput(format!(
            "Not installed: '{identifier}' — {reason}\n{}",
            format_scan_report(&scan)
        )));
    }
    let q_path = quarantine_bundle(&skills_dir, &bundle).map_err(hub_error)?;
    let outcome = install_skill_from_quarantine(
        &skills_dir,
        &q_path,
        &bundle.name,
        &category,
        &bundle,
        &scan.verdict,
        Some(json!({"scanner": SCANNER_VERSION})),
        force,
        false,
    );
    match outcome {
        Ok(InstallSkillOutcome::Installed(path)) => {
            let files = bundle.files.keys().cloned().collect::<Vec<_>>().join(", ");
            Ok(format!(
                "Installed: {}\nFiles: {files}\n",
                posix_relative(&skills_dir, &path)
            ))
        }
        Ok(InstallSkillOutcome::AlreadyInstalled { warning, hint, .. }) => {
            discard_quarantine(&skills_dir, &q_path);
            Ok(format!("{warning}\n{hint}\n"))
        }
        Ok(InstallSkillOutcome::RefusedUnmanaged { message, .. }) => {
            discard_quarantine(&skills_dir, &q_path);
            Err(AppError::InvalidInput(message))
        }
        Err(error) => {
            discard_quarantine(&skills_dir, &q_path);
            Err(hub_error(error))
        }
    }
}

fn update(home: &ProfileHome, name: Option<&str>, force: bool) -> Result<String, AppError> {
    let skills_dir = home.skills_dir();
    let lock = SkillLock::load(&hub_lock_path(&skills_dir)).map_err(hub_error)?;
    if let Some(name) = name {
        if lock.get(name).is_none() {
            return Err(AppError::InvalidInput(format!(
                "skill update for {name:?} failed: the skills hub has no installed hub skill \
                 with that name, so no skill was updated"
            )));
        }
    }
    let optional_dir = optional_skills_dir(home);
    let selected: Vec<(String, Provenance)> = match name {
        Some(name) => lock
            .get(name)
            .cloned()
            .map(|entry| vec![(name.to_string(), entry)])
            .unwrap_or_default(),
        None => lock
            .installed
            .iter()
            .map(|(name, entry)| (name.clone(), entry.clone()))
            .collect(),
    };
    let mut lines = Vec::new();
    let mut updated = 0usize;
    let mut skipped = 0usize;
    let mut revoked_found = false;
    let mut failed = Vec::new();
    let entries = revocations(&home.home);
    for (skill_name, entry) in selected {
        if let Some(revoked) = match_installed(&entry, &entries) {
            lines.push(installed_notice(&skill_name, &revoked));
            revoked_found = true;
            continue;
        }
        if !matches!(entry.source, Source::Official) {
            continue;
        }
        let identifier = entry.identifier.clone().unwrap_or_default();
        let recorded_hash = entry.content_hash.clone().unwrap_or_default();
        let install_rel = entry
            .install_path
            .clone()
            .unwrap_or_else(|| skill_name.clone());
        let Ok(install_dir) = resolve_lock_install_path(&skills_dir, &install_rel, &skill_name)
        else {
            continue;
        };
        if !install_dir.is_dir() {
            continue;
        }
        let Some(bundle) = optional_dir
            .as_deref()
            .and_then(|root| load_official_bundle(root, &identifier))
        else {
            continue;
        };
        if let Err(revoked) = refuse_install(
            &home.home,
            &bundle.identifier,
            bundle.source.source_id(),
            Some(&bundle.metadata),
            &bundle_content_hash(&bundle.files),
        ) {
            lines.push(revoked.to_string());
            revoked_found = true;
            continue;
        }
        let latest_hash = bundle_content_hash(&bundle.files);
        if !recorded_hash.is_empty() && recorded_hash == latest_hash {
            continue;
        }
        let local_edits = !recorded_hash.is_empty()
            && content_hash(&install_dir)
                .map(|current| current != recorded_hash)
                .unwrap_or(false);
        if local_edits && !force {
            skipped += 1;
            lines.push(format!(
                "Skipping: {skill_name} — you have local edits (update would overwrite them)."
            ));
            lines.push(format!(
                "Overwrite with: hermes skills update {skill_name} --force"
            ));
            continue;
        }
        let category = install_rel
            .rsplit_once('/')
            .map(|(parent, _)| parent.to_string())
            .unwrap_or_default();
        let scan = scan_bundle(
            &bundle.name,
            "official",
            Some(bundle.trust_level.as_str()),
            &bundle.files,
        );
        let (allowed, reason) = should_allow_install(&scan, false);
        if allowed != Some(true) {
            failed.push(format!("{skill_name} ({reason})"));
            continue;
        }
        let q_path = match quarantine_bundle(&skills_dir, &bundle) {
            Ok(path) => path,
            Err(error) => {
                failed.push(format!("{skill_name} ({error})"));
                continue;
            }
        };
        let outcome = install_skill_from_quarantine(
            &skills_dir,
            &q_path,
            &bundle.name,
            &category,
            &bundle,
            &scan.verdict,
            Some(json!({"scanner": SCANNER_VERSION})),
            false,
            true,
        );
        match outcome {
            Ok(InstallSkillOutcome::Installed(path)) => {
                updated += 1;
                lines.push(format!(
                    "Updated: {skill_name} ({})",
                    posix_relative(&skills_dir, &path)
                ));
            }
            Ok(InstallSkillOutcome::AlreadyInstalled { warning, hint, .. }) => {
                discard_quarantine(&skills_dir, &q_path);
                lines.push(format!("{warning}\n{hint}"));
            }
            Ok(InstallSkillOutcome::RefusedUnmanaged { message, .. }) => {
                discard_quarantine(&skills_dir, &q_path);
                failed.push(format!("{skill_name} ({message})"));
            }
            Err(error) => {
                discard_quarantine(&skills_dir, &q_path);
                failed.push(format!("{skill_name} ({error})"));
            }
        }
    }
    if updated > 0 {
        lines.push(format!("Updated {updated} skill(s)."));
    }
    if skipped > 0 {
        lines.push(format!(
            "{skipped} skill(s) kept your local edits; overwrite with `hermes skills update <name> --force`."
        ));
    }
    if !failed.is_empty() {
        lines.push(format!("Not updated: {}", failed.join(", ")));
        return Err(AppError::InvalidInput(lines.join("\n")));
    }
    if revoked_found {
        return Err(AppError::InvalidInput(lines.join("\n")));
    }
    if lines.is_empty() {
        lines.push("No updates available.".to_string());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

fn check(home: &ProfileHome, name: Option<&str>) -> Result<String, AppError> {
    let skills_dir = home.skills_dir();
    let lock = SkillLock::load(&hub_lock_path(&skills_dir)).map_err(hub_error)?;
    if lock.is_empty() {
        return Ok("No hub-installed skills to check.\n".to_string());
    }
    let optional_dir = optional_skills_dir(home);
    let results = check_hub_updates(&lock, &skills_dir, name, |identifier, entry| {
        if entry.source != Source::Official {
            return None;
        }
        optional_dir
            .as_deref()
            .and_then(|root| load_official_bundle(root, identifier))
            .map(|bundle| bundle.files)
    });
    if results.is_empty() {
        return Ok("No hub-installed skills to check.\n".to_string());
    }
    let rows = results
        .iter()
        .map(|row| {
            vec![
                row.name.clone(),
                row.source_id().to_string(),
                row.status.label().to_string(),
            ]
        })
        .collect::<Vec<_>>();
    let mut output = table(&["NAME", "SOURCE", "STATUS"], &rows);
    let update_count = results
        .iter()
        .filter(|row| row.status.is_update_available())
        .count();
    output.push_str(&format!(
        "{update_count} update(s) available across {} checked skill(s)\n",
        results.len()
    ));
    let orphaned = results
        .iter()
        .filter(|row| matches!(&row.status, UpdateStatus::Orphaned))
        .map(|row| row.name.as_str())
        .collect::<Vec<_>>();
    if !orphaned.is_empty() {
        output.push_str(&format!(
            "Orphaned: {} — lock-file entries whose local directory is missing or replaced by a \
             non-directory. For missing directories, remove the stale entry with: hermes skills \
             uninstall <name>\n",
            orphaned.join(", ")
        ));
    }
    for row in &results {
        if let UpdateStatus::Revoked { notice } = &row.status {
            output.push_str(notice);
            output.push('\n');
        }
    }
    Ok(output)
}

fn optional_skills_dir(home: &ProfileHome) -> Option<PathBuf> {
    for key in ["HERMES_OPTIONAL_SKILLS", "HERMEX_OPTIONAL_SKILLS"] {
        if let Ok(value) = env::var(key) {
            let path = PathBuf::from(value.trim());
            if path.is_dir() {
                return Some(path);
            }
        }
    }
    let mut candidates = Vec::new();
    if let Some(parent) = env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    {
        candidates.push(parent.join("optional-skills"));
    }
    candidates.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("optional-skills"));
    candidates.push(home.home.join("optional-skills"));
    candidates.push(home.root.join("optional-skills"));
    candidates.into_iter().find(|path| path.is_dir())
}

fn default_category(bundle: &SkillBundle) -> String {
    let rel = bundle
        .identifier
        .strip_prefix("official/")
        .unwrap_or(&bundle.identifier);
    match rel.rsplit_once('/') {
        Some((category, _)) => category.to_string(),
        None => String::new(),
    }
}

fn posix_relative(base: &Path, path: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn list(home: &ProfileHome, as_json: bool) -> Result<String, AppError> {
    let value = tool_call(home, "skills_list", &json!({}))?;
    if as_json {
        return pretty_json(&value);
    }
    let skills = value
        .get("skills")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let revoked_notices = revocation_notices(home);
    if skills.is_empty() {
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("No skills found in skills/ directory.");
        let mut output = format!("{message}\n");
        for notice in revoked_notices {
            output.push_str(&notice);
            output.push('\n');
        }
        return Ok(output);
    }
    let rows = skills
        .iter()
        .map(|skill| {
            vec![
                text(skill, "name"),
                skill
                    .get("category")
                    .and_then(Value::as_str)
                    .filter(|category| !category.is_empty())
                    .unwrap_or("-")
                    .to_owned(),
                one_line(&text(skill, "description")),
            ]
        })
        .collect::<Vec<_>>();
    let mut output = table(&["NAME", "CATEGORY", "DESCRIPTION"], &rows);
    for notice in revoked_notices {
        output.push_str(&notice);
        output.push('\n');
    }
    Ok(output)
}

fn revocation_notices(home: &ProfileHome) -> Vec<String> {
    let skills_dir = home.skills_dir();
    let Ok(lock) = SkillLock::load(&hub_lock_path(&skills_dir)) else {
        return Vec::new();
    };
    let entries = revocations(&home.home);
    lock.installed
        .iter()
        .filter_map(|(name, record)| {
            match_installed(record, &entries).map(|entry| installed_notice(name, &entry))
        })
        .collect()
}

fn show(home: &ProfileHome, name: &str) -> Result<String, AppError> {
    let value = tool_call(home, "skill_view", &json!({"name": name}))?;
    if value.get("success").and_then(Value::as_bool) == Some(false) {
        let error = value
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("skill_view failed");
        return Err(AppError::InvalidInput(error.to_string()));
    }
    let mut output = text(&value, "content");
    if !output.ends_with('\n') {
        output.push('\n');
    }
    if value
        .get("content_truncated")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        output.push_str("[content truncated at the skill_view limit]\n");
    }
    Ok(output)
}

fn text(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn one_line(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
}
