//! Skills Hub install/uninstall operations ported from the v1.0.4 oracle's
//! `tools/skills_hub_install.py`: quarantine staging, target safety, lock-file-backed uninstall
//! and audit logging. Filesystem-facing but caller supplies the profile skills directory.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value as JsonValue;

use crate::skills_hub::{
    check_install_target, hub_lock_path, resolve_lock_install_path, validate_skill_name, HubError,
    Provenance, SkillLock, Source,
};
use crate::skills_sync::normalize_relative_path;

pub const HUB_DIR_NAME: &str = ".hub";
pub const QUARANTINE_DIR_NAME: &str = "quarantine";
pub const AUDIT_LOG_NAME: &str = "audit.log";
pub const TAPS_FILE_NAME: &str = "taps.json";
pub const INDEX_CACHE_DIR_NAME: &str = "index-cache";
pub const INSTALL_LOCK_NAME: &str = "install.lock";
pub const SKILL_FILE: &str = "SKILL.md";

/// An in-memory skill bundle awaiting quarantine + scan + install.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillBundle {
    pub name: String,
    pub source: Source,
    pub identifier: String,
    pub trust_level: String,
    pub files: BTreeMap<String, Vec<u8>>,
    pub metadata: JsonValue,
}

pub fn hub_dir(skills_dir: &Path) -> PathBuf {
    skills_dir.join(HUB_DIR_NAME)
}

pub fn quarantine_dir(skills_dir: &Path) -> PathBuf {
    hub_dir(skills_dir).join(QUARANTINE_DIR_NAME)
}

pub fn audit_log_path(skills_dir: &Path) -> PathBuf {
    hub_dir(skills_dir).join(AUDIT_LOG_NAME)
}

pub fn index_cache_dir(skills_dir: &Path) -> PathBuf {
    hub_dir(skills_dir).join(INDEX_CACHE_DIR_NAME)
}

pub fn taps_file_path(skills_dir: &Path) -> PathBuf {
    hub_dir(skills_dir).join(TAPS_FILE_NAME)
}

pub fn install_lock_path(skills_dir: &Path) -> PathBuf {
    hub_dir(skills_dir).join(INSTALL_LOCK_NAME)
}

fn path_is_redirect(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
}

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Create the hub's directory layout and seed its files, mirroring `ensure_hub_dirs`.
pub fn ensure_hub_dirs(skills_dir: &Path) -> Result<(), HubError> {
    fs::create_dir_all(hub_dir(skills_dir))
        .map_err(|e| HubError::Io(format!("{}: {e}", hub_dir(skills_dir).display())))?;
    fs::create_dir_all(quarantine_dir(skills_dir))
        .map_err(|e| HubError::Io(format!("{}: {e}", quarantine_dir(skills_dir).display())))?;
    fs::create_dir_all(index_cache_dir(skills_dir))
        .map_err(|e| HubError::Io(format!("{}: {e}", index_cache_dir(skills_dir).display())))?;
    let lock = hub_lock_path(skills_dir);
    if !lock.exists() {
        fs::write(&lock, "{\"version\": 1, \"installed\": {}}\n")
            .map_err(|e| HubError::Io(format!("{}: {e}", lock.display())))?;
    }
    let audit = audit_log_path(skills_dir);
    if !audit.exists() {
        fs::write(&audit, "").map_err(|e| HubError::Io(format!("{}: {e}", audit.display())))?;
    }
    let taps = taps_file_path(skills_dir);
    if !taps.exists() {
        fs::write(&taps, "{\"taps\": []}\n")
            .map_err(|e| HubError::Io(format!("{}: {e}", taps.display())))?;
    }
    Ok(())
}

/// Normalize and validate a bundle-controlled relative path, refusing traversal, absolute
/// paths, drive letters and NTFS alternate-data-stream colons.
pub fn validate_bundle_rel_path(raw: &str, field_name: &str) -> Result<String, HubError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(':') {
        return Err(HubError::Io(format!("Unsafe {field_name}: {raw}")));
    }
    let normalized = normalize_relative_path(trimmed)
        .map_err(|_| HubError::Io(format!("Unsafe {field_name}: {raw}")))?;
    let normalized = normalized.to_string_lossy().replace('\\', "/");
    if normalized.is_empty() || normalized == "." {
        return Err(HubError::Io(format!("Unsafe {field_name}: {raw}")));
    }
    Ok(normalized)
}

/// Validate an install parent/category path (may be nested, unlike a skill name).
pub fn validate_install_parent_path(category: &str) -> Result<String, HubError> {
    if category.trim().is_empty() {
        return Ok(String::new());
    }
    validate_bundle_rel_path(category, "install parent path")
}

fn unique_staging_dir(root: &Path, skill_name: &str) -> Result<PathBuf, HubError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    for attempt in 0..1000u32 {
        let candidate = root.join(format!("{skill_name}-{pid}-{nanos}-{attempt}"));
        match fs::create_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(HubError::Io(format!("{}: {error}", candidate.display()))),
        }
    }
    Err(HubError::Io(
        "could not create a unique quarantine staging directory".to_string(),
    ))
}

/// Write a skill bundle to the quarantine directory for scanning; returns `<staging>/<name>`.
pub fn quarantine_bundle(skills_dir: &Path, bundle: &SkillBundle) -> Result<PathBuf, HubError> {
    ensure_hub_dirs(skills_dir)?;
    let skill_name = validate_skill_name(&bundle.name)?;
    let mut validated: Vec<(String, &[u8])> = Vec::with_capacity(bundle.files.len());
    for (rel_path, content) in &bundle.files {
        validated.push((
            validate_bundle_rel_path(rel_path, "bundle file path")?,
            content.as_slice(),
        ));
    }
    let root = quarantine_dir(skills_dir);
    if path_is_redirect(&root) {
        return Err(HubError::Io(format!(
            "Unsafe quarantine directory: {}",
            root.display()
        )));
    }
    let staging = unique_staging_dir(&root, &skill_name)?;
    let dest = staging.join(&skill_name);
    let result = (|| -> Result<(), HubError> {
        fs::create_dir(&dest).map_err(|e| HubError::Io(format!("{}: {e}", dest.display())))?;
        for (rel_path, content) in validated {
            let file_dest = dest.join(&rel_path);
            if let Some(parent) = file_dest.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| HubError::Io(format!("{}: {e}", parent.display())))?;
            }
            fs::write(&file_dest, content)
                .map_err(|e| HubError::Io(format!("{}: {e}", file_dest.display())))?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => Ok(dest),
        Err(error) => {
            let _ = fs::remove_dir_all(&staging);
            Err(error)
        }
    }
}

/// Remove a quarantined bundle together with its per-request staging directory.
pub fn discard_quarantine(skills_dir: &Path, q_path: &Path) {
    let root =
        fs::canonicalize(quarantine_dir(skills_dir)).unwrap_or_else(|_| quarantine_dir(skills_dir));
    let staging = q_path
        .parent()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let target = match staging {
        Some(staging) if staging != root && staging.starts_with(&root) => staging,
        _ => q_path.to_path_buf(),
    };
    let _ = fs::remove_dir_all(target);
}

fn contains_symlink(root: &Path) -> Option<PathBuf> {
    let Ok(read) = fs::read_dir(root) else {
        return None;
    };
    for entry in read.filter_map(|e| e.ok()) {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            return Some(path);
        }
        if meta.is_dir() {
            if let Some(found) = contains_symlink(&path) {
                return Some(found);
            }
        }
    }
    None
}

/// Append one space-separated line to `<skills>/.hub/audit.log` (best effort).
pub fn append_audit_log(
    skills_dir: &Path,
    action: &str,
    skill_name: &str,
    source: &str,
    trust_level: &str,
    verdict: &str,
    extra: &str,
) {
    let path = audit_log_path(skills_dir);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
    let mut parts = vec![
        timestamp,
        action.to_string(),
        skill_name.to_string(),
        format!("{source}:{trust_level}"),
        verdict.to_string(),
    ];
    if !extra.is_empty() {
        parts.push(extra.to_string());
    }
    use std::io::Write as _;
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(file, "{}", parts.join(" "));
    }
}

/// Load an official optional-catalog skill into an in-memory bundle.
///
/// Mirrors v1.0.8 `OptionalSkillSource.fetch` for the local checkout: an exact
/// `official/<relative-path>` match wins, otherwise a unique folder/frontmatter name match is
/// used. Identifiers belonging to other registries (`owner/repo/skill`) are not resolved here.
pub fn load_official_bundle(optional_dir: &Path, identifier: &str) -> Option<SkillBundle> {
    let identifier = identifier.trim().trim_matches('/');
    let rel = if let Some(rest) = identifier.strip_prefix("official/") {
        rest.trim_matches('/')
    } else if !identifier.contains('/') {
        identifier
    } else {
        return None;
    };
    if rel.is_empty()
        || rel
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    let entries = crate::skills_sync_optional::iter_optional_skills(optional_dir);
    let exact = entries
        .iter()
        .find(|(_, _, install_path)| install_path == rel);
    let wanted = rel.rsplit('/').next().unwrap_or(rel);
    let by_name: Vec<_> = entries
        .iter()
        .filter(|(skill_md, src, _)| {
            let folder = src.file_name().and_then(|name| name.to_str()).unwrap_or("");
            folder == wanted || crate::skills_sync::read_skill_name(skill_md, folder) == wanted
        })
        .collect();
    let (_, src, install_path) = match exact {
        Some(found) => found,
        None if by_name.len() == 1 => by_name[0],
        None => return None,
    };
    let folder = src.file_name().and_then(|name| name.to_str())?.to_owned();
    // Catalog stubs carry `metadata.hermes.upstream`; v1.0.8 fetches those from the live
    // upstream repo. This CLI has no network fetcher, so refuse the stub instead of
    // installing placeholder content as an official skill.
    if has_upstream_pointer(src) {
        return None;
    }
    let mut files = BTreeMap::new();
    for rel_path in crate::skills_sync_optional::skill_file_list(src) {
        if let Ok(bytes) = fs::read(src.join(&rel_path)) {
            files.insert(rel_path, bytes);
        }
    }
    if files.is_empty() {
        return None;
    }
    Some(SkillBundle {
        name: folder,
        source: Source::Official,
        identifier: format!("official/{install_path}"),
        trust_level: "builtin".to_string(),
        files,
        metadata: serde_json::json!({}),
    })
}

fn has_upstream_pointer(skill_dir: &Path) -> bool {
    let Ok(text) = fs::read_to_string(skill_dir.join(SKILL_FILE)) else {
        return false;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Some(rest) = text.strip_prefix("---") else {
        return false;
    };
    let rest = rest.trim_start_matches(['\r', '\n']);
    let Some(end) = rest.find("\n---") else {
        return false;
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_json::Value>(&rest[..end]) else {
        return false;
    };
    yaml.get("metadata")
        .and_then(|metadata| metadata.get("hermes"))
        .and_then(|hermes| hermes.get("upstream"))
        .is_some()
}

/// Destination policy checked before fetching/installing into the skills tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallDestination {
    /// The destination may be installed/replaced.
    Proceed,
    /// A hub-tracked install already exists; without `force`/`reinstall_existing` this is a no-op.
    AlreadyInstalled {
        install_path: String,
        warning: String,
        hint: String,
    },
    /// A `SKILL.md` exists at the destination but the hub lock does not own that path.
    UnmanagedExistent { target: String, message: String },
}

/// Result of the checked install entry point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallSkillOutcome {
    Installed(PathBuf),
    AlreadyInstalled {
        install_path: String,
        warning: String,
        hint: String,
    },
    RefusedUnmanaged {
        target: String,
        message: String,
    },
}

fn install_relative_path(skill_name: &str, category: &str) -> Result<String, HubError> {
    let safe_skill_name = validate_skill_name(skill_name)?;
    let safe_category = if category.is_empty() {
        String::new()
    } else {
        validate_install_parent_path(category)?
    };
    Ok(if safe_category.is_empty() {
        safe_skill_name
    } else {
        format!("{safe_category}/{safe_skill_name}")
    })
}

/// Port of `hermes_cli/skills_hub.py::_install_target_refusal`: refuse a pre-existing
/// untracked `SKILL.md` unless `force`, otherwise treat an existing lock entry as a no-op
/// unless `force` or `reinstall_existing`.
pub fn check_install_destination(
    skills_dir: &Path,
    skill_name: &str,
    category: &str,
    force: bool,
    reinstall_existing: bool,
) -> Result<InstallDestination, HubError> {
    let install_rel_path = install_relative_path(skill_name, category)?;
    let safe_skill_name = validate_skill_name(skill_name)?;
    let install_dir = resolve_lock_install_path(skills_dir, &install_rel_path, &safe_skill_name)?;
    let lock = SkillLock::load(&hub_lock_path(skills_dir))?;
    let existing = lock.get(&safe_skill_name);
    let target = install_rel_path.as_str();
    let tracked = existing
        .and_then(|entry| entry.install_path.as_deref())
        .is_some_and(|install_path| install_path == target);
    if !force && !tracked && install_dir.join(SKILL_FILE).is_file() {
        return Ok(InstallDestination::UnmanagedExistent {
            target: target.to_string(),
            message: format!(
                "Error: Hub does not manage the skill at '{target}'. Move it first or use --force to replace it and all its files."
            ),
        });
    }
    if let Some(existing) = existing {
        let install_path = existing.install_path.as_deref().unwrap_or(target);
        let warning = format!(
            "Warning: '{}' is already installed at {install_path}",
            safe_skill_name
        );
        if !(force || reinstall_existing) {
            return Ok(InstallDestination::AlreadyInstalled {
                install_path: install_path.to_string(),
                warning,
                hint: "Use --force to reinstall.".to_string(),
            });
        }
    }
    Ok(InstallDestination::Proceed)
}

/// High-level checked install: applies destination refusal/no-op semantics before moving
/// the quarantined bundle. Uses the low-level [`install_from_quarantine`] after the check.
#[allow(clippy::too_many_arguments)]
pub fn install_skill_from_quarantine(
    skills_dir: &Path,
    quarantine_path: &Path,
    skill_name: &str,
    category: &str,
    bundle: &SkillBundle,
    scan_verdict: &str,
    scan_provenance: Option<JsonValue>,
    force: bool,
    reinstall_existing: bool,
) -> Result<InstallSkillOutcome, HubError> {
    match check_install_destination(skills_dir, skill_name, category, force, reinstall_existing)? {
        InstallDestination::Proceed => install_from_quarantine(
            skills_dir,
            quarantine_path,
            skill_name,
            category,
            bundle,
            scan_verdict,
            scan_provenance,
        )
        .map(InstallSkillOutcome::Installed),
        InstallDestination::AlreadyInstalled {
            install_path,
            warning,
            hint,
        } => Ok(InstallSkillOutcome::AlreadyInstalled {
            install_path,
            warning,
            hint,
        }),
        InstallDestination::UnmanagedExistent { target, message } => {
            Ok(InstallSkillOutcome::RefusedUnmanaged { target, message })
        }
    }
}

/// Move a scanned skill from quarantine into the skills directory and record lock provenance.
#[allow(clippy::too_many_arguments)]
pub fn install_from_quarantine(
    skills_dir: &Path,
    quarantine_path: &Path,
    skill_name: &str,
    category: &str,
    bundle: &SkillBundle,
    scan_verdict: &str,
    scan_provenance: Option<JsonValue>,
) -> Result<PathBuf, HubError> {
    let safe_skill_name = validate_skill_name(skill_name)?;
    let safe_category = if category.is_empty() {
        String::new()
    } else {
        validate_install_parent_path(category)?
    };
    let quarantine_root = fs::canonicalize(quarantine_dir(skills_dir))
        .map_err(|e| HubError::Io(format!("{}: {e}", quarantine_dir(skills_dir).display())))?;
    let quarantine_resolved = fs::canonicalize(quarantine_path)
        .map_err(|e| HubError::Io(format!("{}: {e}", quarantine_path.display())))?;
    if !quarantine_resolved.starts_with(&quarantine_root) {
        return Err(HubError::Io(format!(
            "Unsafe quarantine path: {}",
            quarantine_path.display()
        )));
    }
    let install_rel_path = if safe_category.is_empty() {
        safe_skill_name.clone()
    } else {
        format!("{safe_category}/{safe_skill_name}")
    };
    let install_dir = resolve_lock_install_path(skills_dir, &install_rel_path, &safe_skill_name)?;
    check_install_target(skills_dir, &install_dir)?;
    if install_dir.exists() {
        fs::remove_dir_all(&install_dir)
            .map_err(|e| HubError::Io(format!("{}: {e}", install_dir.display())))?;
    }
    if let Some(link) = contains_symlink(&quarantine_resolved) {
        return Err(HubError::Io(format!(
            "Installed skill contains symlinks, which is not allowed: {}",
            link.display()
        )));
    }
    if let Some(parent) = install_dir.parent() {
        fs::create_dir_all(parent)
            .map_err(|e| HubError::Io(format!("{}: {e}", parent.display())))?;
    }
    if let Err(rename_error) = fs::rename(&quarantine_resolved, &install_dir) {
        // Cross-device fallback: copy then remove quarantine. Still validate the copy for links.
        fs::create_dir_all(&install_dir)
            .map_err(|e| HubError::Io(format!("{}: {e}", install_dir.display())))?;
        copy_tree(&quarantine_resolved, &install_dir).map_err(|e| {
            let _ = fs::remove_dir_all(&install_dir);
            HubError::Io(format!("{}: {e}", install_dir.display()))
        })?;
        let _ = fs::remove_dir_all(&quarantine_resolved);
        let _ = rename_error;
    }
    if let Some(staging) = quarantine_resolved.parent() {
        if staging != quarantine_root {
            let _ = fs::remove_dir(staging);
        }
    }
    let installed_hash = crate::skills_guard::content_hash(&install_dir)?;
    let mut lock = SkillLock::load(&hub_lock_path(skills_dir))?;
    let files: Vec<String> = bundle.files.keys().cloned().collect();
    let provenance = Provenance {
        source: bundle.source.clone(),
        resolved_ref: bundle.source.resolved_ref(),
        sha256: installed_hash.clone(),
        installed_at: now_epoch(),
        upstream: bundle.source.upstream(),
        identifier: Some(bundle.identifier.clone()),
        trust_level: Some(bundle.trust_level.clone()),
        scan_verdict: Some(scan_verdict.to_string()),
        content_hash: Some(installed_hash.clone()),
        install_path: Some(install_rel_path.clone()),
        files: Some(files),
        updated_at: None,
        metadata: Some(bundle.metadata.clone()),
        scan_provenance,
    };
    lock.insert(safe_skill_name.clone(), provenance);
    lock.save(&hub_lock_path(skills_dir))?;
    append_audit_log(
        skills_dir,
        "INSTALL",
        &safe_skill_name,
        &bundle.source.identity(),
        &bundle.trust_level,
        scan_verdict,
        "",
    );
    Ok(install_dir)
}

fn copy_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let meta = fs::symlink_metadata(&from)?;
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("symlink in bundle: {}", from.display()),
            ));
        }
        if meta.is_dir() {
            fs::create_dir_all(&to)?;
            copy_tree(&from, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// Remove a hub-installed skill. Refuses to remove builtins or unlock-recorded directories.
pub fn uninstall_skill(skills_dir: &Path, skill_name: &str) -> (bool, String) {
    let lock_path = hub_lock_path(skills_dir);
    let mut lock = match SkillLock::load(&lock_path) {
        Ok(lock) => lock,
        Err(error) => {
            return (
                false,
                format!("Could not read the lock file to uninstall '{skill_name}': {error}"),
            )
        }
    };
    let Some(entry) = lock.get(skill_name).cloned() else {
        return (
            false,
            format!("'{skill_name}' is not a hub-installed skill (may be a builtin)"),
        );
    };
    let recorded_path = entry.install_path.clone().unwrap_or_default();
    let install_path = match resolve_lock_install_path(skills_dir, &recorded_path, skill_name) {
        Ok(path) => path,
        Err(error) => {
            return (
                false,
                format!("Refusing to uninstall '{skill_name}': {error}"),
            )
        }
    };
    if install_path.exists() {
        if let Err(error) = fs::remove_dir_all(&install_path) {
            return (
                false,
                format!(
                    "Could not uninstall '{skill_name}' from {}: {error}",
                    install_path.display()
                ),
            );
        }
    }
    lock.remove(skill_name);
    if let Err(error) = lock.save(&lock_path) {
        return (
            false,
            format!("Could not update the lock file after uninstalling '{skill_name}': {error}"),
        );
    }
    let displayed_path = if recorded_path.is_empty() {
        skill_name.to_string()
    } else {
        recorded_path
    };
    append_audit_log(
        skills_dir,
        "UNINSTALL",
        skill_name,
        &entry.source.identity(),
        entry.trust_level.as_deref().unwrap_or("unknown"),
        "n/a",
        "user_request",
    );
    (
        true,
        format!("Uninstalled '{skill_name}' from {displayed_path}"),
    )
}
