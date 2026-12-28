//! Shareable profile distributions (`profile install|update|info`).
//!
//! Ported from the pinned upstream `hermes_cli/profile_distribution.py` and the
//! distribution handlers in `hermes_cli/profile_cmd.py`: a distribution is a git
//! repository or local directory with `distribution.yaml` at its root. Installs
//! and updates replace only distribution-owned payload; user data (memories,
//! sessions, auth, `.env`, installed skills/jobs outside the shipped payload)
//! is preserved, and `config.yaml` is preserved on update unless forced.

use crate::config;
use crate::error::AppError;
use crate::home::{
    ensure_private_tree, normalize_profile_name, validate_profile_name, ProfileHome,
};
use crate::profile_lifecycle::PROFILE_DIRS;
use serde::{Deserialize, Serialize};
use serde_yaml::Value;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MANIFEST_FILENAME: &str = "distribution.yaml";
const ENV_TEMPLATE_FILENAME: &str = ".env.template";
const ENV_EXAMPLE_FILENAME: &str = ".env.EXAMPLE";
const CRON_STORE_REL: &[&str] = &["cron", "jobs.json"];

/// User-owned profile roots a distribution never writes (`profile_distribution.USER_OWNED_EXCLUDE`
/// plus the credential/runtime stores `_is_installer_owned_path` protects).
const USER_OWNED_ROOTS: &[&str] = &[
    "memories",
    "sessions",
    "plans",
    "workspace",
    "home",
    "backups",
    "cache",
    "local",
    "state.db",
    "state.db-shm",
    "state.db-wal",
    "hermes_state.db",
    "response_store.db",
    "response_store.db-shm",
    "response_store.db-wal",
    "gateway.pid",
    "gateway_state.json",
    "processes.json",
    "auth.json",
    "auth.json.lock",
    "auth.lock",
    ".env",
    "active_profile",
    ".update_check",
    "source-checks",
    "errors.log",
    ".hermes_history",
    "image_cache",
    "audio_cache",
    "document_cache",
    "browser_screenshots",
    "checkpoints",
    "sandboxes",
    "logs",
    "profiles",
    "bin",
    "node_modules",
    "node",
    "hermes-agent",
    ".worktrees",
    "profile.yaml",
    ".imports.json",
    "config.yaml.lock",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvRequirement {
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default = "default_true")]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
}

fn default_true() -> bool {
    true
}

impl EnvRequirement {
    fn from_value(value: &Value) -> Result<Self, AppError> {
        let mapping = value.as_mapping().ok_or_else(|| {
            AppError::InvalidInput(format!(
                "env_requires entry must be a mapping, got {}",
                yaml_type_name(value)
            ))
        })?;
        let name = get_str(mapping, "name").unwrap_or("").trim().to_owned();
        if name.is_empty() {
            return Err(AppError::InvalidInput(
                "env_requires entry missing 'name'".to_owned(),
            ));
        }
        let required = match mapping.get(Value::String("required".to_owned())) {
            Some(Value::Bool(flag)) => *flag,
            Some(Value::Null) | None => true,
            Some(other) => {
                return Err(AppError::InvalidInput(format!(
                    "env_requires.required must be a boolean, got {}",
                    yaml_type_name(other)
                )))
            }
        };
        let default = mapping
            .get(Value::String("default".to_owned()))
            .filter(|value| !value.is_null())
            .cloned();
        Ok(Self {
            name,
            description: get_str(mapping, "description").unwrap_or("").to_owned(),
            required,
            default,
        })
    }
}

fn yaml_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Sequence(_) => "list",
        Value::Mapping(_) => "mapping",
        Value::Tagged(_) => "tagged",
    }
}

fn get_str<'a>(mapping: &'a serde_yaml::Mapping, key: &str) -> Option<&'a str> {
    mapping
        .get(Value::String(key.to_owned()))
        .and_then(Value::as_str)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistributionManifest {
    pub name: String,
    #[serde(default = "default_version")]
    pub version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub description: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub hermes_requires: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub author: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub license: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_requires: Vec<EnvRequirement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub distribution_owned: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub installed_at: String,
}

fn default_version() -> String {
    "0.1.0".to_owned()
}

impl DistributionManifest {
    pub fn parse(text: &str, path: &Path) -> Result<Self, AppError> {
        let value: Value = serde_yaml::from_str(text).map_err(|error| {
            AppError::InvalidInput(format!("Failed to parse {}: {error}", path.display()))
        })?;
        let mapping = value.as_mapping().ok_or_else(|| {
            AppError::InvalidInput(format!(
                "{MANIFEST_FILENAME} must be a mapping, got {}",
                yaml_type_name(&value)
            ))
        })?;
        let name = get_str(mapping, "name").unwrap_or("").trim().to_owned();
        if name.is_empty() {
            return Err(AppError::InvalidInput(format!(
                "{MANIFEST_FILENAME} missing 'name'"
            )));
        }
        let version = get_str(mapping, "version")
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("0.1.0")
            .to_owned();
        let env_requires = match mapping.get(Value::String("env_requires".to_owned())) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Sequence(items)) => items
                .iter()
                .map(EnvRequirement::from_value)
                .collect::<Result<Vec<_>, _>>()?,
            Some(other) => {
                return Err(AppError::InvalidInput(format!(
                    "env_requires must be a list, got {}",
                    yaml_type_name(other)
                )))
            }
        };
        let distribution_owned = match mapping.get(Value::String("distribution_owned".to_owned())) {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Sequence(items)) => items
                .iter()
                .filter_map(Value::as_str)
                .map(|item| item.trim().trim_matches('/').to_owned())
                .filter(|item| !item.is_empty())
                .collect(),
            Some(other) => {
                return Err(AppError::InvalidInput(format!(
                    "distribution_owned must be a list, got {}",
                    yaml_type_name(other)
                )))
            }
        };
        Ok(Self {
            name,
            version,
            description: get_str(mapping, "description").unwrap_or("").to_owned(),
            hermes_requires: get_str(mapping, "hermes_requires").unwrap_or("").to_owned(),
            author: get_str(mapping, "author").unwrap_or("").to_owned(),
            license: get_str(mapping, "license").unwrap_or("").to_owned(),
            env_requires,
            distribution_owned,
            source: get_str(mapping, "source").unwrap_or("").to_owned(),
            installed_at: get_str(mapping, "installed_at").unwrap_or("").to_owned(),
        })
    }
}

/// Read `<profile>/distribution.yaml`; `None` when the profile is not a distribution.
pub fn read_manifest(profile_dir: &Path) -> Result<Option<DistributionManifest>, AppError> {
    let path = profile_dir.join(MANIFEST_FILENAME);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(AppError::InvalidInput(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let text = fs::read_to_string(&path)?;
    Ok(Some(DistributionManifest::parse(&text, &path)?))
}

fn write_manifest(profile_dir: &Path, manifest: &DistributionManifest) -> Result<(), AppError> {
    let value = serde_yaml::to_value(manifest)
        .map_err(|error| AppError::Config(format!("cannot encode {MANIFEST_FILENAME}: {error}")))?;
    config::atomic_write(&profile_dir.join(MANIFEST_FILENAME), &value)
}

fn parse_semver(version: &str) -> Result<(u64, u64, u64), AppError> {
    let core = version
        .trim()
        .trim_start_matches('v')
        .split(['-', '+'])
        .next()
        .unwrap_or("");
    let mut parts = core.split('.');
    let mut number = |label: &str| -> Result<u64, AppError> {
        parts.next().unwrap_or("0").parse::<u64>().map_err(|_| {
            AppError::InvalidInput(format!("Unparseable version: {version:?} ({label})"))
        })
    };
    let major = number("major")?;
    let minor = number("minor")?;
    let patch = number("patch")?;
    Ok((major, minor, patch))
}

fn check_version_requires(spec: &str, current: &str) -> Result<(), AppError> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Ok(());
    }
    let (operator, target) = if let Some(rest) = spec.strip_prefix(">=") {
        (">=", rest.trim())
    } else if let Some(rest) = spec.strip_prefix("<=") {
        ("<=", rest.trim())
    } else if let Some(rest) = spec.strip_prefix("==") {
        ("==", rest.trim())
    } else if let Some(rest) = spec.strip_prefix("!=") {
        ("!=", rest.trim())
    } else if let Some(rest) = spec.strip_prefix('>') {
        (">", rest.trim())
    } else if let Some(rest) = spec.strip_prefix('<') {
        ("<", rest.trim())
    } else {
        (">=", spec)
    };
    let have = parse_semver(current)?;
    let want = parse_semver(target)?;
    let satisfied = match operator {
        ">=" => have >= want,
        "<=" => have <= want,
        "==" => have == want,
        "!=" => have != want,
        ">" => have > want,
        "<" => have < want,
        _ => true,
    };
    if !satisfied {
        return Err(AppError::InvalidInput(format!(
            "This distribution requires Hermex {operator}{target}, but you have {current}."
        )));
    }
    Ok(())
}

fn looks_like_git_url(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.starts_with("git@")
        || trimmed.starts_with("ssh://")
        || trimmed.starts_with("git://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix("github.com/") {
        let mut parts = rest.trim_end_matches('/').split('/');
        return matches!((parts.next(), parts.next(), parts.next()), (Some(owner), Some(repo), None)
            if !owner.is_empty() && !repo.is_empty());
    }
    false
}

fn reject_symlinks(root: &Path) -> Result<(), AppError> {
    fn walk(dir: &Path, root: &Path) -> Result<(), AppError> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)?;
            let relative = path.strip_prefix(root).unwrap_or(&path);
            if metadata.file_type().is_symlink() {
                return Err(AppError::InvalidInput(format!(
                    "Profile distributions cannot contain symlinks: {}",
                    relative.display()
                )));
            }
            if metadata.is_dir() {
                walk(&path, root)?;
            }
        }
        Ok(())
    }
    walk(root, root)
}

fn stage_source(source: &str, workdir: &Path) -> Result<(PathBuf, String), AppError> {
    let source = source.trim();
    if source.is_empty() {
        return Err(AppError::InvalidInput(
            "Cannot resolve distribution source: source is empty. Expected a git URL or local directory."
                .to_owned(),
        ));
    }
    let (staged, provenance) = if looks_like_git_url(source) {
        let clone_url = if let Some(rest) = source.strip_prefix("github.com/") {
            format!("https://github.com/{}", rest.trim_end_matches('/'))
        } else {
            source.to_owned()
        };
        let dest = workdir.join("clone");
        let output = Command::new("git")
            .args(["clone", "--depth", "1", &clone_url])
            .arg(&dest)
            .output()
            .map_err(|error| {
                AppError::InvalidInput(format!("git is required for git-URL installs: {error}"))
            })?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            return Err(AppError::InvalidInput(format!(
                "git clone failed: {detail}"
            )));
        }
        let git_dir = dest.join(".git");
        if fs::symlink_metadata(&git_dir).is_ok() {
            let metadata = fs::symlink_metadata(&git_dir)?;
            if metadata.is_dir() {
                fs::remove_dir_all(&git_dir)?;
            } else {
                fs::remove_file(&git_dir)?;
            }
        }
        (dest, source.to_owned())
    } else {
        let path = PathBuf::from(source);
        if !path.is_dir() {
            return Err(AppError::InvalidInput(format!(
                "Cannot resolve distribution source: {source:?}. Expected a git URL (e.g. github.com/user/repo) or a local directory."
            )));
        }
        let resolved = fs::canonicalize(&path)?;
        let displayed = resolved.to_string_lossy();
        let provenance = if let Some(rest) = displayed.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = displayed.strip_prefix(r"\\?\") {
            rest.to_owned()
        } else {
            displayed.into_owned()
        };
        (resolved, provenance)
    };
    if !staged.join(MANIFEST_FILENAME).is_file() {
        let message = if looks_like_git_url(source) {
            format!(
                "No {MANIFEST_FILENAME} at the root of {source:?}. This repository is not a Hermex profile distribution."
            )
        } else {
            format!(
                "No {MANIFEST_FILENAME} in {source}. A local-directory source must contain a {MANIFEST_FILENAME} at its root."
            )
        };
        return Err(AppError::InvalidInput(message));
    }
    reject_symlinks(&staged)?;
    Ok((staged, provenance))
}

#[derive(Debug, Clone)]
pub struct InstallPlan {
    pub manifest: DistributionManifest,
    pub staged_dir: PathBuf,
    pub provenance: String,
    pub target_dir: PathBuf,
    pub existing: bool,
    pub has_cron: bool,
}

fn now_timestamp() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .map(|stamp| stamp.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        .unwrap_or_default()
}

fn canonical_profile_name(name: &str) -> Result<String, AppError> {
    let canon = normalize_profile_name(name)?;
    validate_profile_name(&canon)?;
    Ok(canon)
}

fn plan_install_inner(
    root: &Path,
    source: &str,
    workdir: &Path,
    override_name: Option<&str>,
) -> Result<InstallPlan, AppError> {
    let (staged_dir, provenance) = stage_source(source, workdir)?;
    let manifest_path = staged_dir.join(MANIFEST_FILENAME);
    let text = fs::read_to_string(&manifest_path)?;
    let mut manifest = DistributionManifest::parse(&text, &manifest_path)?;
    check_version_requires(&manifest.hermes_requires, env!("CARGO_PKG_VERSION"))?;
    let requested = override_name.unwrap_or(&manifest.name);
    let canon = canonical_profile_name(requested)?;
    if canon == "default" {
        return Err(AppError::InvalidInput(
            "Cannot install a distribution as 'default' — that is the built-in root profile (~/.hermes). Pass --name <name> to install under a new profile."
                .to_owned(),
        ));
    }
    let target = crate::profile_lifecycle::profile_home(root, &canon)?;
    let existing = match fs::symlink_metadata(&target.home) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(AppError::InvalidInput(format!(
                "profile {canon:?} is not a private directory"
            )))
        }
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    manifest.name = canon;
    manifest.source = provenance.clone();
    manifest.installed_at = now_timestamp();
    let has_cron = staged_dir.join("cron").join("jobs.json").is_file();
    Ok(InstallPlan {
        manifest,
        staged_dir,
        provenance,
        target_dir: target.home,
        existing,
        has_cron,
    })
}

/// Preview/plan an install into a scratch workdir (no profile writes).
pub fn plan_install(
    root: &Path,
    source: &str,
    workdir: &Path,
    override_name: Option<&str>,
) -> Result<InstallPlan, AppError> {
    plan_install_inner(root, source, workdir, override_name)
}

fn is_blocked_part(part: &str, rel_len: usize) -> bool {
    let folded = part
        .trim()
        .trim_end_matches([' ', '.'])
        .to_ascii_lowercase();
    if folded.is_empty() {
        return true;
    }
    if rel_len == 1 {
        if USER_OWNED_ROOTS.iter().any(|blocked| folded == *blocked) {
            return true;
        }
        if folded.starts_with("platforms/pairing")
            || folded.starts_with(".env.") && folded != ".env.template"
        {
            return true;
        }
        if folded == ".env.template" {
            return false;
        }
        if folded.starts_with("auth.json") || folded.starts_with("gateway-connections") {
            return true;
        }
    }
    if folded.starts_with('.') && !(rel_len == 1 && folded == ".env.template") {
        return true;
    }
    if rel_len >= 2 && folded == "pairing" {
        // `platforms/pairing` is checked below via the full relative path.
    }
    false
}

fn is_blocked_relative(parts: &[String]) -> bool {
    if parts.is_empty() {
        return true;
    }
    if is_blocked_part(&parts[0], 1) {
        return true;
    }
    let folded: Vec<String> = parts
        .iter()
        .map(|part| {
            part.trim()
                .trim_end_matches([' ', '.'])
                .to_ascii_lowercase()
        })
        .collect();
    if folded[0] == "platforms" && folded.get(1).is_some_and(|part| part == "pairing") {
        return true;
    }
    if folded[0] == "cron" && !(folded.len() == 2 && folded[1] == "jobs.json") {
        return true;
    }
    if folded[0] == "skills" && folded.len() >= 2 && folded[1].starts_with('.') {
        return true;
    }
    if folded[0] == "config.yaml" && folded.len() > 1 {
        return true;
    }
    false
}

fn normalize_declared(rel: &str) -> Option<Vec<String>> {
    let path = Path::new(rel);
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(value) => parts.push(value.to_string_lossy().into_owned()),
            _ => return None,
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn owned_entries(
    staged: &Path,
    manifest: &DistributionManifest,
) -> Result<Vec<(PathBuf, Vec<String>)>, AppError> {
    let mut entries = Vec::new();
    if manifest.distribution_owned.is_empty() {
        for child in fs::read_dir(staged)? {
            let child = child?;
            let name = child.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            let parts = vec![name];
            if is_blocked_relative(&parts) {
                continue;
            }
            entries.push((child.path(), parts));
        }
    } else {
        for declared in &manifest.distribution_owned {
            let Some(parts) = normalize_declared(declared) else {
                continue;
            };
            if is_blocked_relative(&parts) {
                continue;
            }
            let mut source = staged.to_path_buf();
            for part in &parts {
                source.push(part);
            }
            if fs::symlink_metadata(&source).is_ok() {
                entries.push((source, parts));
            }
        }
    }
    Ok(entries)
}

fn remove_existing(path: &Path) -> Result<(), AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            fs::remove_file(path)?;
        }
        Ok(_) => fs::remove_dir_all(path)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

fn refuse_symlink(path: &Path) -> Result<(), AppError> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() {
            return Err(AppError::InvalidInput(format!(
                "{} is a symlink; refusing to replace it — remove the link (or replace it with a real directory) and re-run",
                path.display()
            )));
        }
    }
    Ok(())
}

fn ensure_real_dir(path: &Path) -> Result<(), AppError> {
    refuse_symlink(path)?;
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_dir() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Ok(_) => {
            fs::remove_file(path)?;
            fs::create_dir_all(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

fn copy_file_replace(src: &Path, dest: &Path) -> Result<(), AppError> {
    if let Some(parent) = dest.parent() {
        ensure_real_dir(parent)?;
    }
    refuse_symlink(dest)?;
    remove_existing(dest)?;
    fs::copy(src, dest)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // Distribution payload is authored content, not credential state; keep it readable
        // like the upstream atomic copy (and never executable by default for text files).
        let _ = fs::set_permissions(dest, fs::Permissions::from_mode(0o644));
    }
    Ok(())
}

fn merge_directory(
    src: &Path,
    dest: &Path,
    rel_parts: &[String],
    manifest: &DistributionManifest,
) -> Result<(), AppError> {
    ensure_real_dir(dest)?;
    let mut children: Vec<_> = fs::read_dir(src)?.collect::<Result<Vec<_>, _>>()?;
    children.sort_by_key(|entry| entry.file_name());
    for child in children {
        let name = child.file_name().to_string_lossy().into_owned();
        let mut parts = rel_parts.to_vec();
        parts.push(name);
        if is_blocked_relative(&parts) {
            continue;
        }
        // Explicit distribution_owned narrows what a directory may carry.
        if !manifest.distribution_owned.is_empty()
            && !manifest.distribution_owned.iter().any(|declared| {
                normalize_declared(declared).is_some_and(|owned| {
                    parts.len() >= owned.len() && parts[..owned.len()] == owned[..]
                })
            })
        {
            continue;
        }
        let src_child = child.path();
        let dest_child = dest.join(child.file_name());
        let metadata = fs::symlink_metadata(&src_child)?;
        if metadata.file_type().is_symlink() {
            return Err(AppError::InvalidInput(format!(
                "Profile distributions cannot contain symlinks: {}",
                parts.join("/")
            )));
        }
        if metadata.is_dir() {
            merge_directory(&src_child, &dest_child, &parts, manifest)?;
        } else {
            copy_file_replace(&src_child, &dest_child)?;
        }
    }
    Ok(())
}

fn env_template_from_manifest(manifest: &DistributionManifest) -> String {
    let mut lines = vec![
        "# Environment variables required by this Hermex distribution.".to_owned(),
        "# Copy to `.env` and fill in your own values before running.".to_owned(),
        String::new(),
    ];
    for req in &manifest.env_requires {
        if !req.description.is_empty() {
            lines.push(format!("# {}", req.description));
        }
        let default_val = match &req.default {
            None | Some(Value::Null) => String::new(),
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(flag)) => flag.to_string(),
            Some(Value::Number(number)) => number.to_string(),
            Some(other) => serde_json::to_string(other).unwrap_or_default(),
        };
        if req.required {
            lines.push("# (required)".to_owned());
            lines.push(format!("{}={default_val}", req.name));
            lines.push(String::new());
        } else {
            lines.push("# (optional)".to_owned());
            lines.push(format!("# {}={default_val}", req.name));
            lines.push(String::new());
        }
    }
    lines.join("\n").trim_end().to_owned() + "\n"
}

fn copy_cron_store(src: &Path, dest: &Path) -> Result<(), AppError> {
    let source_text = fs::read_to_string(src)?;
    let source_value: serde_json::Value = serde_json::from_str(&source_text).map_err(|error| {
        AppError::InvalidInput(format!(
            "distribution cron store is not valid JSON: {error}"
        ))
    })?;
    let source_jobs = source_value
        .get("jobs")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut target_value = if dest.is_file() {
        fs::read_to_string(dest)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .unwrap_or_else(|| serde_json::json!({"jobs": []}))
    } else {
        serde_json::json!({"jobs": []})
    };
    if !target_value.is_object() {
        target_value = serde_json::json!({"jobs": []});
    }
    let existing = target_value
        .get_mut("jobs")
        .and_then(serde_json::Value::as_array_mut)
        .ok_or_else(|| AppError::InvalidInput("cron store has no jobs array".to_owned()))?;
    let existing_ids: BTreeSet<String> = existing
        .iter()
        .filter_map(|job| job.get("id").and_then(serde_json::Value::as_str))
        .map(str::to_owned)
        .collect();
    let mut target_ids: BTreeSet<String> = existing_ids.clone();
    for job in source_jobs {
        let id = job
            .get("id")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("")
            .to_owned();
        if id.is_empty() {
            continue;
        }
        if target_ids.contains(&id) {
            if let Some(slot) = existing.iter_mut().find(|slot| {
                slot.get("id").and_then(serde_json::Value::as_str) == Some(id.as_str())
            }) {
                if !existing_ids.contains(&id) {
                    *slot = job;
                }
            }
        } else {
            let mut job = job;
            if let Some(object) = job.as_object_mut() {
                // Shipped jobs never fire until reviewed and resumed.
                object.insert("state".to_owned(), serde_json::json!("paused"));
            }
            target_ids.insert(id);
            existing.push(job);
        }
    }
    if let Some(parent) = dest.parent() {
        ensure_real_dir(parent)?;
    }
    let text = serde_json::to_string_pretty(&target_value)
        .map_err(|error| AppError::Config(format!("cannot encode cron store: {error}")))?;
    write_private_file(dest, text.as_bytes())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), AppError> {
    let parent = path
        .parent()
        .ok_or_else(|| AppError::Config(format!("{} has no parent", path.display())))?;
    ensure_real_dir(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp-{}-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos())
            .unwrap_or(0)
    ));
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    use std::io::Write;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let result = (|| -> Result<(), std::io::Error> {
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if path.exists() {
            remove_existing(path).map_err(|error| match error {
                AppError::Io(io) => io,
                other => std::io::Error::other(other.to_string()),
            })?;
        }
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(AppError::Io)
}

fn copy_distribution_payload(
    staged: &Path,
    target: &Path,
    manifest: &DistributionManifest,
    preserve_config: bool,
    installing: bool,
) -> Result<(), AppError> {
    if installing {
        // Fresh install (or --force): bootstrap the profile directories without touching
        // existing user data.
        for dir in PROFILE_DIRS {
            ensure_real_dir(&target.join(dir))?;
        }
    }
    let entries = owned_entries(staged, manifest)?;
    let mut example_needed = false;
    for (src, parts) in &entries {
        let rel = parts.join("/");
        if rel == "config.yaml" && preserve_config && target.join("config.yaml").is_file() {
            continue;
        }
        if parts.len() == 1 && parts[0] == ENV_TEMPLATE_FILENAME {
            copy_file_replace(src, &target.join(ENV_EXAMPLE_FILENAME))?;
            continue;
        }
        if parts == CRON_STORE_REL {
            copy_cron_store(src, &target.join("cron").join("jobs.json"))?;
            continue;
        }
        if parts.len() == 1 && parts[0] == "config.yaml" {
            copy_file_replace(src, &target.join("config.yaml"))?;
            continue;
        }
        let dest = target.join(parts.iter().collect::<PathBuf>());
        let metadata = fs::symlink_metadata(src)?;
        if metadata.is_dir() {
            merge_directory(src, &dest, parts, manifest)?;
        } else {
            copy_file_replace(src, &dest)?;
        }
        if rel == ENV_EXAMPLE_FILENAME {
            example_needed = false;
        }
    }
    if !manifest.env_requires.is_empty() && !target.join(ENV_EXAMPLE_FILENAME).is_file() {
        example_needed = true;
    }
    if example_needed {
        write_private_file(
            &target.join(ENV_EXAMPLE_FILENAME),
            env_template_from_manifest(manifest).as_bytes(),
        )?;
    }
    if !target.join("config.yaml").is_file() {
        // A distribution that does not ship a config still gets a valid default config on fresh
        // install instead of a profile that cannot boot.
        config::atomic_write(&target.join("config.yaml"), &config::default_config())?;
    }
    write_manifest(target, manifest)
}

fn ensure_profiles_root(root: &Path) -> Result<PathBuf, AppError> {
    ensure_private_tree(root, Some(root))?;
    let profiles = root.join("profiles");
    ensure_private_tree(&profiles, Some(root))?;
    Ok(profiles)
}

fn check_target_private(target: &Path, root: &Path) -> Result<(), AppError> {
    refuse_symlink(target)?;
    match fs::symlink_metadata(target) {
        Ok(metadata) if metadata.is_dir() => {
            ensure_private_tree(target, Some(root))?;
            Ok(())
        }
        Ok(_) => Err(AppError::InvalidInput(format!(
            "profile {:?} is not a private directory",
            target.file_name().unwrap_or_default().to_string_lossy()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn temp_workdir(label: &str) -> Result<PathBuf, AppError> {
    let base = std::env::temp_dir();
    let dir = base.join(format!(
        "hermex_dist_{label}_{}_{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Install a distribution into a profile (preview is printed by the CLI).
pub fn install_distribution(
    root: &Path,
    source: &str,
    name: Option<&str>,
    force: bool,
    create_alias: bool,
) -> Result<InstallPlan, AppError> {
    ensure_profiles_root(root)?;
    let workdir = temp_workdir("install")?;
    let result = (|| -> Result<InstallPlan, AppError> {
        let plan = plan_install_inner(root, source, &workdir, name)?;
        if plan.existing && !force {
            return Err(AppError::InvalidInput(format!(
                "Profile '{}' already exists at {}. Use `hermex profile update` to upgrade in place, or pass --force to overwrite.",
                plan.manifest.name,
                plan.target_dir.display()
            )));
        }
        check_target_private(&plan.target_dir, root)?;
        if !plan.target_dir.is_dir() {
            fs::create_dir_all(&plan.target_dir).map_err(|error| {
                AppError::InvalidInput(format!(
                    "cannot create profile {}: {error}",
                    plan.target_dir.display()
                ))
            })?;
        }
        ensure_private_tree(&plan.target_dir, Some(root))?;
        copy_distribution_payload(
            &plan.staged_dir,
            &plan.target_dir,
            &plan.manifest,
            false,
            true,
        )?;
        if create_alias {
            let home = ProfileHome {
                root: root.to_path_buf(),
                home: plan.target_dir.clone(),
                name: plan.manifest.name.clone(),
            };
            // Alias collisions are a warning in upstream; keep the install successful.
            let _ = crate::cli::profile_alias_command(
                &ProfileHome {
                    root: root.to_path_buf(),
                    home: root.to_path_buf(),
                    name: "default".to_owned(),
                },
                &home.name,
                false,
                Some(&plan.manifest.name),
            );
        }
        Ok(plan)
    })();
    let _ = fs::remove_dir_all(&workdir);
    result
}

fn existing_profile_dir(root: &Path, name: &str) -> Result<ProfileHome, AppError> {
    let canon = canonical_profile_name(name)?;
    if canon == "default" {
        return Err(AppError::InvalidInput(
            "Cannot update a distribution on 'default' — the built-in root profile.".to_owned(),
        ));
    }
    let home = crate::profile_lifecycle::profile_home(root, &canon)?;
    match fs::symlink_metadata(&home.home) {
        Ok(metadata) if metadata.is_dir() && !metadata.file_type().is_symlink() => Ok(home),
        Ok(_) => Err(AppError::InvalidInput(format!(
            "profile {canon:?} is not a private directory"
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(AppError::InvalidInput(
            format!("Profile '{canon}' does not exist."),
        )),
        Err(error) => Err(error.into()),
    }
}

/// Re-pull a distribution from its recorded source and apply owned updates.
pub fn update_distribution(
    root: &Path,
    profile_name: &str,
    force_config: bool,
) -> Result<InstallPlan, AppError> {
    ensure_profiles_root(root)?;
    let home = existing_profile_dir(root, profile_name)?;
    let current = read_manifest(&home.home)?.ok_or_else(|| {
        AppError::InvalidInput(format!(
            "Profile '{}' is not a distribution (no {MANIFEST_FILENAME}). Only profiles installed via `hermex profile install` can be updated.",
            home.name
        ))
    })?;
    if current.source.trim().is_empty() {
        return Err(AppError::InvalidInput(format!(
            "Profile '{}' has no recorded source. Re-install with `hermex profile install <source> --name {} --force`.",
            home.name, home.name
        )));
    }
    let workdir = temp_workdir("update")?;
    let result = (|| -> Result<InstallPlan, AppError> {
        let plan = plan_install_inner(root, &current.source, &workdir, Some(&home.name))?;
        check_target_private(&home.home, root)?;
        copy_distribution_payload(
            &plan.staged_dir,
            &home.home,
            &plan.manifest,
            !force_config,
            false,
        )?;
        Ok(plan)
    })();
    let _ = fs::remove_dir_all(&workdir);
    result
}

/// Structured distribution metadata for `profile info` (`None` when not a distribution).
pub fn describe_distribution(
    root: &Path,
    profile_name: &str,
) -> Result<Option<DistributionManifest>, AppError> {
    let home = existing_profile_dir(root, profile_name)?;
    read_manifest(&home.home)
}

fn info_fields(manifest: &DistributionManifest) -> String {
    let mut output = String::new();
    output.push_str(&format!("\nDistribution: {}\n", manifest.name));
    output.push_str(&format!("Version:      {}\n", manifest.version));
    let fields = [
        ("Description:  ", &manifest.description),
        ("Author:       ", &manifest.author),
        ("License:      ", &manifest.license),
        ("Requires:     Hermex ", &manifest.hermes_requires),
        ("Source:       ", &manifest.source),
        ("Installed:    ", &manifest.installed_at),
    ];
    for (label, value) in fields {
        if !value.is_empty() {
            output.push_str(&format!("{label}{value}\n"));
        }
    }
    if !manifest.env_requires.is_empty() {
        output.push_str("\nEnvironment variables:\n");
        for req in &manifest.env_requires {
            let tag = if req.required { "required" } else { "optional" };
            let mut line = format!("  {} ({tag})", req.name);
            if !req.description.is_empty() {
                line.push_str(&format!(" — {}", req.description));
            }
            output.push_str(&line);
            output.push('\n');
            if let Some(default) = &req.default {
                let rendered = match default {
                    Value::String(text) => text.clone(),
                    other => serde_json::to_string(other).unwrap_or_default(),
                };
                output.push_str(&format!("      default: {rendered}\n"));
            }
        }
    }
    output.push('\n');
    output
}

pub fn profile_info_output(root: &Path, profile_name: &str) -> Result<String, AppError> {
    match describe_distribution(root, profile_name)? {
        None => Ok(format!(
            "Profile '{profile_name}' is not a distribution (no {MANIFEST_FILENAME}).\n"
        )),
        Some(manifest) => Ok(info_fields(&manifest)),
    }
}

pub fn render_install_plan(plan: &InstallPlan) -> String {
    let manifest = &plan.manifest;
    let mut output = String::new();
    output.push_str(&format!(
        "\nDistribution: {} v{}\n",
        manifest.name, manifest.version
    ));
    if !manifest.description.is_empty() {
        output.push_str(&format!("  {}\n", manifest.description));
    }
    if !manifest.author.is_empty() {
        output.push_str(&format!("  Author:   {}\n", manifest.author));
    }
    if !manifest.hermes_requires.is_empty() {
        output.push_str(&format!(
            "  Requires: Hermex {}\n",
            manifest.hermes_requires
        ));
    }
    output.push_str(&format!("  Source:   {}\n", plan.provenance));
    output.push_str(&format!("  Target:   {}\n", plan.target_dir.display()));
    if plan.existing {
        if plan.target_dir.join(MANIFEST_FILENAME).is_file() {
            output.push_str("  (profile exists — will overwrite distribution-owned files only)\n");
        } else {
            output.push_str(
                "  ⚠ Profile exists but is NOT a distribution. Installing here will overwrite its SOUL.md and mcp.json and replace any shipped skill or cron job of the same name.\n    Your memories, sessions, auth.json, and .env will be preserved.\n",
            );
        }
    }
    if !manifest.env_requires.is_empty() {
        output.push_str("\n  Env vars:\n");
        for req in &manifest.env_requires {
            let tag = if req.required { "required" } else { "optional" };
            output.push_str(&format!("    • {} ({tag})\n", req.name));
        }
    }
    if plan.has_cron {
        output.push_str("\n  ⚠ This distribution ships cron jobs. They will NOT run automatically — review and enable manually.\n");
    }
    output
}

pub fn render_install_success(plan: &InstallPlan) -> String {
    let mut output = format!(
        "\n✓ Installed '{}' v{}\n  Profile path: {}\n",
        plan.manifest.name,
        plan.manifest.version,
        plan.target_dir.display()
    );
    if !plan.manifest.env_requires.is_empty() {
        output.push_str(&format!(
            "  Next: copy .env.EXAMPLE to .env and fill in required keys:\n    {}\n",
            plan.target_dir.join(ENV_EXAMPLE_FILENAME).display()
        ));
    }
    if plan.has_cron {
        output.push_str(
            "  Cron jobs were included but are NOT scheduled automatically.\n  Review them with:  hermex -p ",
        );
        output.push_str(&plan.manifest.name);
        output.push_str(" cron list\n");
    }
    output.push_str(&format!(
        "\n  Use with:      hermex -p {} chat\n",
        plan.manifest.name
    ));
    output
}

pub fn render_update_success(plan: &InstallPlan) -> String {
    let mut output = format!(
        "\n✓ Updated '{}' → v{}\n",
        plan.manifest.name, plan.manifest.version
    );
    if plan.has_cron {
        output.push_str(&format!(
            "  Cron files were refreshed. Review with:  hermex -p {} cron list\n",
            plan.manifest.name
        ));
    }
    output
}
