//! Profile lifecycle, model seeding, scrubbed export/import, and managed scope.
//!
//! Ported from the pinned v1.0.3 oracle:
//! * `hermes_cli/profiles.py` (create/list/rename/delete, export/import)
//! * `hermes_cli/profile_model_seed.py` (launch profile model + endpoint inheritance)
//! * `hermes_cli/profiles_export_scrub.py` (credential exclusion and text redaction)
//! * `hermes_cli/managed_scope.py` (managed keys/env and overlay)
//! * `hermes_cli/shared_profile_warning.py` (concurrent-installation warning)

use crate::config;
use crate::error::AppError;
use crate::home::{
    ensure_private_tree, normalize_profile_name, validate_profile_name, ProfileHome,
};
use flate2::bufread::MultiGzDecoder;
use serde_json::Value as JsonValue;
use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Directories bootstrapped inside every fresh profile (`profiles._PROFILE_DIRS`).
pub const PROFILE_DIRS: &[&str] = &[
    "memories",
    "sessions",
    "skills",
    "skins",
    "logs",
    "plans",
    "workspace",
    "cron",
    "home",
];

/// Header seeded into a profile's empty `.env` (`profiles._PLACEHOLDER_ENV`).
pub const PLACEHOLDER_ENV: &str = "# Per-profile secrets for this Hermes profile.\n\
# API keys and tokens set here override the shell environment.\n\
# Behavioral settings belong in config.yaml, not here.\n";

const PROFILE_EXPORT_DIR: &str = "profile-exports";

// ── Names and errors ─────────────────────────────────────────────────────

fn missing_profile(name: &str) -> AppError {
    AppError::InvalidInput(format!(
        "Profile '{name}' does not exist. Create it with: hermes profile create {name}"
    ))
}

fn unknown_profile(name: &str) -> AppError {
    AppError::InvalidInput(format!(
        "No profile named '{name}'. See your profiles with: hermes profile list"
    ))
}

fn profile_exists_error(name: &str) -> AppError {
    AppError::InvalidInput(format!(
        "A profile named '{name}' already exists. Switch to it with `hermes profile use {name}`, \
see all profiles with `hermes profile list`, or choose a different name."
    ))
}

fn default_create_error() -> AppError {
    AppError::InvalidInput(
        "Cannot create a profile named 'default' — it is the built-in profile (~/.hermes)."
            .to_owned(),
    )
}

fn default_delete_error() -> AppError {
    AppError::InvalidInput(
        "Cannot delete the default profile (~/.hermes).\nTo remove everything, use: hermes uninstall"
            .to_owned(),
    )
}

fn canonical_name(name: &str) -> Result<String, AppError> {
    let canon = normalize_profile_name(name)?;
    validate_profile_name(&canon)?;
    Ok(canon)
}

/// Resolve a root/name pair to a profile home without creating anything.
pub fn profile_home(root: &Path, name: &str) -> Result<ProfileHome, AppError> {
    let canon = canonical_name(name)?;
    Ok(ProfileHome {
        root: root.to_path_buf(),
        home: if canon == "default" {
            root.to_path_buf()
        } else {
            root.join("profiles").join(&canon)
        },
        name: canon,
    })
}

fn profiles_dir(root: &Path) -> PathBuf {
    root.join("profiles")
}

fn ensure_root_and_profiles(root: &Path) -> Result<PathBuf, AppError> {
    ensure_private_tree(root, Some(root))?;
    let profiles = profiles_dir(root);
    ensure_private_tree(&profiles, Some(root))?;
    Ok(profiles)
}

fn ensure_private(path: &Path, root: &Path) -> Result<(), AppError> {
    ensure_private_tree(path, Some(root))
}

fn write_private_new(path: &Path, contents: &[u8]) -> Result<(), AppError> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()?;
    Ok(())
}

// ── Lifecycle ────────────────────────────────────────────────────────────

/// `default` plus every live named profile directory, sorted (the oracle's `list_profile_names`).
pub fn list_profiles(root: &Path) -> Result<Vec<String>, AppError> {
    let mut names = vec!["default".to_owned()];
    let profiles = profiles_dir(root);
    match fs::symlink_metadata(&profiles) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(AppError::InvalidInput(
                "profile directory is not a private directory".to_owned(),
            ));
        }
        Ok(_) => {
            for entry in fs::read_dir(&profiles)? {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if validate_profile_name(&name).is_ok() {
                        names.push(name);
                    }
                }
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    names.sort();
    names.dedup();
    Ok(names)
}

fn create_profile_layout(profile_dir: &Path, root: &Path) -> Result<(), AppError> {
    ensure_private(profile_dir, root)?;
    for name in PROFILE_DIRS {
        // `ensure_private_tree` creates a missing leaf at 0700; pre-creating it with
        // `create_dir` would leave the default 0755 mode and fail the private check.
        ensure_private(&profile_dir.join(name), root)?;
    }
    Ok(())
}

/// Create a fresh profile and return its home. A launch profile that has a model block seeds the
/// new profile's `config.yaml` with that block plus the endpoint definition it points at.
pub fn create_profile(
    root: &Path,
    name: &str,
    launch: Option<&ProfileHome>,
) -> Result<ProfileHome, AppError> {
    let canon = canonical_name(name)?;
    if canon == "default" {
        return Err(default_create_error());
    }
    let profiles = ensure_root_and_profiles(root)?;
    let target = profiles.join(&canon);
    match fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(AppError::InvalidInput(format!(
                "profile {canon:?} is not a private directory"
            )));
        }
        Ok(_) => {
            if fs::read_dir(&target)?.next().is_some() {
                return Err(profile_exists_error(&canon));
            }
            fs::remove_dir(&target)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }

    let staging = profiles.join(format!(
        ".{canon}.staging-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    remove_path_if_present(&staging)?;
    let result = (|| -> Result<(), AppError> {
        create_profile_layout(&staging, root)?;
        write_private_new(&staging.join(".env"), PLACEHOLDER_ENV.as_bytes())?;
        if let Some(launch) = launch {
            // Seeding is best-effort in the oracle: an unreadable launch config must not block
            // creation (`hermes model` later writes the model).
            let _ = seed_model_config(&staging, launch);
        }
        match fs::rename(&staging, &target) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    || error.raw_os_error() == Some(17)
                    || error.raw_os_error() == Some(39) =>
            {
                Err(profile_exists_error(&canon))
            }
            Err(error) => Err(error.into()),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result?;
    ensure_private(&target, root)?;
    Ok(ProfileHome {
        root: root.to_path_buf(),
        home: target,
        name: canon,
    })
}

fn remove_path_if_present(path: &Path) -> Result<(), AppError> {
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

/// Set the sticky active profile, verifying that a named profile exists first.
pub fn use_profile(root: &Path, name: &str) -> Result<ProfileHome, AppError> {
    let home = profile_home(root, name)?;
    if !home.is_default() {
        match fs::symlink_metadata(&home.home) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(unknown_profile(&home.name));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(missing_profile(&home.name));
            }
            Err(error) => return Err(error.into()),
        }
        home.ensure()?;
    }
    crate::home::set_active_profile(root, &home.name)?;
    Ok(home)
}

/// Rename a named profile, or set the default profile's presentation-only display name.
pub fn rename_profile(
    root: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<ProfileHome, AppError> {
    let old = canonical_name(old_name)?;
    if old == "default" {
        let display = new_name.trim();
        if display.is_empty() {
            return Err(AppError::InvalidInput(
                "Display name cannot be empty.".to_owned(),
            ));
        }
        set_display_name(root, display)?;
        return profile_home(root, "default");
    }
    let new = canonical_name(new_name)?;
    if new == "default" {
        return Err(AppError::InvalidInput(
            "Cannot rename to 'default' — it is reserved.".to_owned(),
        ));
    }
    if old == new {
        return Err(profile_exists_error(&new));
    }
    let old_home = profile_home(root, &old)?;
    let new_home = profile_home(root, &new)?;
    match fs::symlink_metadata(&old_home.home) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(unknown_profile(&old));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(unknown_profile(&old));
        }
        Err(error) => return Err(error.into()),
    }
    match fs::symlink_metadata(&new_home.home) {
        Ok(_) => return Err(profile_exists_error(&new)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    fs::rename(&old_home.home, &new_home.home)?;
    ensure_private(&new_home.home, root)?;
    if old_home.active_profile().ok().flatten().as_deref() == Some(old.as_str()) {
        let _ = crate::home::set_active_profile(root, &new);
    }
    // The database moved with the directory, but its sessions still carry the old profile
    // identity. Rekey them now; a rare lock/IO failure is settled by `profile migrate-identity`.
    let _ = crate::persistence::rekey_profile_identity_home(&new_home, &old, &new);
    let _ = record_previous_name(&new_home.home, &old);
    Ok(new_home)
}

/// Append the old canonical name to `<profile>/profile.yaml`'s `previous_names` history.
fn record_previous_name(profile_dir: &Path, old_name: &str) -> Result<(), AppError> {
    let path = profile_dir.join("profile.yaml");
    let mut document = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_yaml::from_str::<Value>(&text).ok())
        .filter(Value::is_mapping)
        .unwrap_or_else(|| Value::Mapping(Mapping::new()));
    let mapping = document
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("profile.yaml root must be a mapping".to_owned()))?;
    let key = Value::String("previous_names".to_owned());
    let mut names: Vec<Value> = mapping
        .get(&key)
        .and_then(Value::as_sequence)
        .cloned()
        .unwrap_or_default();
    let already = names.iter().any(|value| value.as_str() == Some(old_name));
    if !already {
        names.push(Value::String(old_name.to_owned()));
        mapping.insert(key, Value::Sequence(names));
        config::atomic_write(&path, &document)?;
    }
    Ok(())
}

/// Retry the durable session/routing identity migration of a rename that already completed.
pub fn migrate_profile_identity(
    root: &Path,
    old_name: &str,
    new_name: &str,
) -> Result<String, AppError> {
    let old = canonical_name(old_name)?;
    let new = canonical_name(new_name)?;
    if old == "default" || new == "default" {
        return Err(AppError::InvalidInput(
            "Identity migration applies to named profiles only.".to_owned(),
        ));
    }
    let new_home = profile_home(root, &new)?;
    if !new_home.home.is_dir() {
        return Err(unknown_profile(&new));
    }
    let changed = crate::persistence::rekey_profile_identity_home(&new_home, &old, &new)?;
    record_previous_name(&new_home.home, &old)?;
    Ok(format!(
        "✓ Session/routing identity migrated: {old} → {new} ({changed} rows)\n"
    ))
}

/// Retry the durable identity purge of a delete that already completed.
pub fn purge_profile_identity(root: &Path, name: &str) -> Result<String, AppError> {
    let canon = canonical_name(name)?;
    if canon == "default" {
        return Err(AppError::InvalidInput(
            "Identity purge applies to named profiles only.".to_owned(),
        ));
    }
    let home = profile_home(root, &canon)?;
    if home.home.is_dir() {
        return Err(AppError::InvalidInput(format!(
            "Profile '{canon}' exists; purge-identity only settles the identity of a delete that has already completed."
        )));
    }
    let mut changed = 0u64;
    let default_home = profile_home(root, "default")?;
    changed += crate::persistence::purge_profile_identity_home(&default_home, &canon)?;
    changed += crate::persistence::purge_profile_identity_home(&home, &canon)?;
    Ok(format!(
        "✓ Session/routing identity purged: {canon} ({changed} rows)\n"
    ))
}

fn set_display_name(root: &Path, display: &str) -> Result<(), AppError> {
    let path = root.join("profile.yaml");
    let mut document = match fs::read_to_string(&path) {
        Ok(text) => serde_yaml::from_str::<Value>(&text).unwrap_or(Value::Mapping(Mapping::new())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Value::Mapping(Mapping::new())
        }
        Err(error) => return Err(error.into()),
    };
    let mapping = document
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("profile.yaml root must be a mapping".to_owned()))?;
    mapping.insert(
        Value::String("display_name".to_owned()),
        Value::String(display.to_owned()),
    );
    config::atomic_write(&path, &document)
}

/// Delete a named profile. The active marker is retargeted to `default` before removal, as the
/// oracle does, so an interrupted delete cannot leave a marker pointing at a missing profile.
pub fn delete_profile(root: &Path, name: &str) -> Result<PathBuf, AppError> {
    let canon = canonical_name(name)?;
    if canon == "default" {
        return Err(default_delete_error());
    }
    let home = profile_home(root, &canon)?;
    match fs::symlink_metadata(&home.home) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(unknown_profile(&canon));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(unknown_profile(&canon));
        }
        Err(error) => return Err(error.into()),
    }
    if profile_home(root, "default")?
        .active_profile()
        .ok()
        .flatten()
        .as_deref()
        == Some(canon.as_str())
    {
        crate::home::set_active_profile(root, "default")?;
    }
    fs::remove_dir_all(&home.home)?;
    // Settle any identity the deleted profile left in the root store. Failures are recoverable
    // with the explicit `profile purge-identity <name>` retry.
    if let Ok(default_home) = profile_home(root, "default") {
        let _ = crate::persistence::purge_profile_identity_home(&default_home, &canon);
    }
    let _ = crate::persistence::purge_profile_identity_home(&home, &canon);
    Ok(home.home)
}

// ── Model seed ───────────────────────────────────────────────────────────

fn map_get<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a Value> {
    mapping.get(Value::String(name.to_owned()))
}

fn map_get_str<'a>(mapping: &'a Mapping, name: &str) -> Option<&'a str> {
    map_get(mapping, name)?.as_str()
}

fn normalize_provider_name(value: &str) -> String {
    value.trim().to_lowercase().replace(' ', "-")
}

fn expand_env_text(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'$' && bytes.get(index + 1) == Some(&b'{') {
            if let Some(relative) = value[index + 2..].find('}') {
                let close = index + 2 + relative;
                let name = &value[index + 2..close];
                if let Ok(expanded) = std::env::var(name) {
                    out.push_str(&expanded);
                    index = close + 1;
                    continue;
                }
            }
        }
        let character = value[index..].chars().next().unwrap_or_default();
        out.push(character);
        index += character.len_utf8();
    }
    out
}

fn provider_slug(identity: &str) -> String {
    let normalized = normalize_provider_name(identity);
    if normalized.starts_with("custom:") {
        normalized
    } else {
        format!("custom:{normalized}")
    }
}

fn provider_aliases(display: &str, key: &str) -> BTreeSet<String> {
    let mut aliases = BTreeSet::new();
    for value in [display, key] {
        let raw = value.trim().to_lowercase();
        if raw.is_empty() {
            continue;
        }
        let normalized = raw.replace(' ', "-");
        aliases.insert(raw);
        aliases.insert(normalized.clone());
        aliases.insert(provider_slug(&normalized));
        if let Some(suffix) = normalized.strip_prefix("custom:") {
            if !suffix.is_empty() {
                aliases.insert(suffix.to_owned());
            }
        }
    }
    aliases
}

fn shadowed_by_builtin(requested: &str) -> bool {
    if requested == "custom" || requested.starts_with("custom:") {
        return false;
    }
    matches!(
        requested,
        "auto"
            | "mock"
            | "local"
            | "ollama"
            | "openai-compatible"
            | "openai-responses"
            | "llamacpp"
            | "vllm"
            | "lmstudio"
            | "azure"
            | "bedrock"
            | "vertex"
    ) || crate::provider::catalog::find(requested).is_some()
}

fn entry_enabled(entry: &Mapping) -> bool {
    match map_get(entry, "enabled") {
        Some(Value::Bool(enabled)) => *enabled,
        Some(Value::String(text)) => !matches!(
            text.trim().to_ascii_lowercase().as_str(),
            "false" | "0" | "no" | "off"
        ),
        Some(Value::Null) | None => true,
        Some(_) => true,
    }
}

fn entry_url(entry: &Mapping) -> Option<&str> {
    for key in ["base_url", "url", "api"] {
        if let Some(value) = map_get_str(entry, key).map(str::trim) {
            if !value.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// The config a fresh profile needs to run the launch profile's model: the `model` block plus the
/// selected `providers` / `custom_providers` entry, copied as written (`${VAR}` refs stay refs).
pub fn launch_model_seed(source: &Value) -> Value {
    let Some(source) = source.as_mapping() else {
        return Value::Mapping(Mapping::new());
    };
    let model = match map_get(source, "model") {
        Some(Value::Null) | None => return Value::Mapping(Mapping::new()),
        Some(Value::String(text)) if text.trim().is_empty() => {
            return Value::Mapping(Mapping::new())
        }
        Some(Value::Mapping(mapping)) if mapping.is_empty() => {
            return Value::Mapping(Mapping::new())
        }
        Some(Value::Sequence(sequence)) if sequence.is_empty() => {
            return Value::Mapping(Mapping::new())
        }
        Some(model) => model.clone(),
    };
    let mut seed = Mapping::new();
    seed.insert(Value::String("model".to_owned()), model);
    let provider = seed
        .get(Value::String("model".to_owned()))
        .and_then(Value::as_mapping)
        .and_then(|model| map_get_str(model, "provider"))
        .map(expand_env_text);
    let Some(provider) = provider else {
        return Value::Mapping(seed);
    };
    let requested = normalize_provider_name(&provider);
    if requested.is_empty() || requested == "auto" {
        return Value::Mapping(seed);
    }

    let providers = map_get(source, "providers").and_then(Value::as_mapping);
    let shadowed = shadowed_by_builtin(&requested);
    if let Some(providers) = providers {
        for (name, entry) in providers {
            let Some(key) = name.as_str() else {
                continue;
            };
            if shadowed && normalize_provider_name(key) != requested {
                continue;
            }
            let Some(entry_map) = entry.as_mapping() else {
                continue;
            };
            if !entry_enabled(entry_map) || entry_url(entry_map).is_none() {
                continue;
            }
            let display = map_get_str(entry_map, "name").unwrap_or(key);
            if provider_aliases(display, key).contains(&requested) {
                let mut section = Mapping::new();
                section.insert(Value::String(key.to_owned()), entry.clone());
                seed.insert(
                    Value::String("providers".to_owned()),
                    Value::Mapping(section),
                );
                return Value::Mapping(seed);
            }
        }
        if requested == "custom" || shadowed {
            if let Some(entry) = providers.get(Value::String(requested.clone())) {
                if let Some(entry_map) = entry.as_mapping() {
                    if entry_enabled(entry_map) {
                        let mut section = Mapping::new();
                        section.insert(Value::String(requested.clone()), entry.clone());
                        seed.insert(
                            Value::String("providers".to_owned()),
                            Value::Mapping(section),
                        );
                        return Value::Mapping(seed);
                    }
                }
            }
        }
    }
    if !shadowed {
        if let Some(custom) = map_get(source, "custom_providers").and_then(Value::as_sequence) {
            for entry in custom {
                let Some(entry_map) = entry.as_mapping() else {
                    continue;
                };
                let (Some(display), Some(_url)) = (
                    map_get_str(entry_map, "name"),
                    map_get_str(entry_map, "base_url"),
                ) else {
                    continue;
                };
                let key = map_get_str(entry_map, "provider_key").unwrap_or("");
                if provider_aliases(display, key).contains(&requested) {
                    seed.insert(
                        Value::String("custom_providers".to_owned()),
                        Value::Sequence(vec![entry.clone()]),
                    );
                    return Value::Mapping(seed);
                }
            }
        }
    }
    Value::Mapping(seed)
}

fn read_raw_config(path: &Path) -> Result<Option<Value>, AppError> {
    if !path.exists() {
        return Ok(None);
    }
    let text = fs::read_to_string(path)?;
    let value: Value = serde_yaml::from_str(&text)
        .map_err(|error| AppError::Config(format!("cannot parse {}: {error}", path.display())))?;
    if !value.is_mapping() {
        return Ok(None);
    }
    Ok(Some(value))
}

/// Seed `target_dir/config.yaml` from the launch profile's raw config. Returns whether a file was
/// written; an existing config is never overwritten (the new profile is an independent island).
pub fn seed_model_config(target_dir: &Path, launch: &ProfileHome) -> Result<bool, AppError> {
    let target = target_dir.join("config.yaml");
    if target.exists() {
        return Ok(false);
    }
    let Some(source) = read_raw_config(&launch.config_path())? else {
        return Ok(false);
    };
    let seed = launch_model_seed(&source);
    if !seed.as_mapping().is_some_and(|mapping| !mapping.is_empty()) {
        return Ok(false);
    }
    config::atomic_write(&target, &seed)?;
    Ok(true)
}

// ── Managed scope ────────────────────────────────────────────────────────

fn flatten_managed_keys(value: &Value, prefix: &str, keys: &mut BTreeSet<String>) {
    let Some(mapping) = value.as_mapping() else {
        if !prefix.is_empty() {
            keys.insert(prefix.to_owned());
        }
        return;
    };
    for (name, child) in mapping {
        let Some(name) = name.as_str() else {
            continue;
        };
        let dotted = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}.{name}")
        };
        if child
            .as_mapping()
            .is_some_and(|mapping| !mapping.is_empty())
        {
            flatten_managed_keys(child, &dotted, keys);
        } else {
            keys.insert(dotted);
        }
    }
}

/// Dotted leaf keys pinned by a managed config.yaml.
pub fn managed_config_keys(dir: &Path) -> Result<BTreeSet<String>, AppError> {
    let mut keys = BTreeSet::new();
    if let Some(managed) = config::load_managed_config_from(dir)? {
        flatten_managed_keys(&managed, "", &mut keys);
    }
    Ok(keys)
}

pub fn is_key_managed(dir: &Path, dotted_key: &str) -> Result<bool, AppError> {
    Ok(managed_config_keys(dir)?.contains(dotted_key))
}

/// Parse a managed `.env` layer. Values stay raw; `${VAR}` remains a reference.
pub fn load_managed_env_from(dir: &Path) -> Result<BTreeMap<String, String>, AppError> {
    let path = dir.join(".env");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error.into()),
    };
    let mut values = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").unwrap_or(line);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim();
        if name.is_empty() {
            continue;
        }
        let mut value = value.trim();
        if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            value = &value[1..value.len() - 1];
        }
        values.insert(name.to_owned(), value.to_owned());
    }
    Ok(values)
}

pub fn is_env_managed(dir: &Path, name: &str) -> Result<bool, AppError> {
    Ok(load_managed_env_from(dir)?.contains_key(name))
}

/// The non-empty `terminal.backend` the managed config pins.
pub fn pinned_terminal_backend_from(dir: &Path) -> Result<Option<String>, AppError> {
    let Some(managed) = config::load_managed_config_from(dir)? else {
        return Ok(None);
    };
    let backend = managed
        .as_mapping()
        .and_then(|root| map_get(root, "terminal"))
        .and_then(Value::as_mapping)
        .and_then(|terminal| map_get_str(terminal, "backend"))
        .map(str::trim)
        .filter(|backend| !backend.is_empty());
    Ok(backend.map(str::to_owned))
}

/// Merge a managed directory's config over an already-built config (the testable, explicit-dir form
/// of `config::apply_managed_overlay`).
pub fn apply_managed_overlay_from(config_value: &mut Value, dir: &Path) -> Result<(), AppError> {
    if let Some(managed) = config::load_managed_config_from(dir)? {
        config::merge_values(config_value, managed);
    }
    Ok(())
}

// ── Shared profile warning ───────────────────────────────────────────────

/// A process identity in the machine spawn ledger's shape.
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub create_time: f64,
    pub boot_start: Option<f64>,
    pub boot_id: Option<String>,
}

#[cfg(target_os = "linux")]
fn clock_ticks() -> f64 {
    static TICKS: LazyLock<f64> = LazyLock::new(|| {
        std::process::Command::new("getconf")
            .arg("CLK_TCK")
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| String::from_utf8(output.stdout).ok())
            .and_then(|text| text.trim().parse::<f64>().ok())
            .filter(|ticks| *ticks > 0.0)
            .unwrap_or(100.0)
    });
    *TICKS
}

#[cfg(target_os = "linux")]
fn boot_time() -> Option<u64> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    stat.lines()
        .find_map(|line| line.strip_prefix("btime "))
        .and_then(|value| value.trim().parse().ok())
}

#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
fn start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let after_comm = stat.rsplit_once(')')?.1;
    after_comm.split_whitespace().nth(19)?.parse().ok()
}

/// The ledger identity of *pid* on Linux (boot-relative start plus the epoch birth psutil records).
pub fn process_identity(pid: u32) -> Option<ProcessIdentity> {
    #[cfg(target_os = "linux")]
    {
        let ticks = start_ticks(pid)?;
        let hz = clock_ticks();
        let boot_start = ticks as f64 / hz;
        let create_time = boot_time()? as f64 + boot_start;
        Some(ProcessIdentity {
            pid,
            create_time,
            boot_start: Some(boot_start),
            boot_id: boot_id(),
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

fn process_alive(pid: u32) -> bool {
    #[cfg(target_os = "linux")]
    {
        Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        false
    }
}

/// Stable 12-hex identifier for an install, derived from its project root (`process_identity.install_id`).
pub fn install_id(project_root: &Path) -> String {
    let canonical = fs::canonicalize(project_root)
        .unwrap_or_else(|_| project_root.to_path_buf())
        .to_string_lossy()
        .to_lowercase();
    let digest = Sha256::digest(canonical.as_bytes());
    digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn home_key(home: &Path) -> String {
    fs::canonicalize(home)
        .unwrap_or_else(|_| home.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

fn entry_is_live(entry: &JsonValue) -> bool {
    let Some(pid) = entry.get("pid").and_then(JsonValue::as_u64) else {
        return false;
    };
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    let Some(create_time) = entry.get("create_time").and_then(JsonValue::as_f64) else {
        return false;
    };
    if !process_alive(pid) {
        return false;
    }
    let Some(identity) = process_identity(pid) else {
        return false;
    };
    if (identity.create_time - create_time).abs() > 0.02 {
        return false;
    }
    // A ledger row from an earlier boot can reuse the same pid and ticks; reject it explicitly.
    if let (Some(recorded), Some(live)) = (
        entry.get("boot_id").and_then(JsonValue::as_str),
        identity.boot_id.as_deref(),
    ) {
        if recorded != live {
            return false;
        }
        if let (Some(recorded_start), Some(live_start)) = (
            entry.get("boot_start").and_then(JsonValue::as_f64),
            identity.boot_start,
        ) {
            if (recorded_start - live_start).abs() > 0.01 {
                return false;
            }
        }
    }
    true
}

/// The oracle warning when another install has a verified live process on this profile home.
pub fn shared_profile_warning_for(home: &Path, own_install: &str, entries: &[JsonValue]) -> String {
    let key = home_key(home);
    if entries.iter().any(|entry| {
        entry
            .get("install")
            .and_then(JsonValue::as_str)
            .is_some_and(|install| !install.is_empty() && install != own_install)
            && entry
                .get("hermes_home")
                .and_then(JsonValue::as_str)
                .is_some_and(|recorded| recorded == key)
            && entry_is_live(entry)
    }) {
        "Another Hermes installation is using this profile. Both installations share its settings \
and data, so changes can conflict. You can continue, or close the other installation before making \
changes."
            .to_owned()
    } else {
        String::new()
    }
}

/// Read `root/spawn-ledger.json` and warn when another installation still owns this profile.
pub fn shared_profile_warning(home: &ProfileHome) -> Result<String, AppError> {
    let path = home.root.join("spawn-ledger.json");
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(String::new()),
        Err(error) => return Err(error.into()),
    };
    let Ok(JsonValue::Array(rows)) = serde_json::from_str::<JsonValue>(&text) else {
        return Ok(String::new());
    };
    let own = install_id(Path::new(env!("CARGO_MANIFEST_DIR")));
    Ok(shared_profile_warning_for(&home.home, &own, &rows))
}

// ── Export: tree copy and secret scrubbing ───────────────────────────────

const EXPORT_REDACT_SUFFIXES: &[&str] = &[
    "md", "txt", "yaml", "yml", "json", "jsonl", "toml", "ini", "cfg", "conf", "py", "sh", "bash",
    "zsh", "js", "ts", "tsx", "jsx", "css", "html", "xml", "csv",
];

const DEFAULT_EXPORT_INCLUDE_ROOT: &[&str] = &[
    "config.yaml",
    "SOUL.md",
    "MEMORY.md",
    "USER.md",
    "todo.json",
    "system_prompt.md",
    "AGENTS.md",
    "CLAUDE.md",
    ".cursorrules",
    "desktop.json",
    "skills",
    "cron",
    "scripts",
    "sessions",
    "plugins",
    "memories",
    "knowledge",
    "preferences",
];

/// Root-relative credential stores never shipped in an export (`PROFILE_CREDENTIAL_PATHS`).
const CREDENTIAL_ROOT_PATHS: &[&str] = &[
    "auth.json",
    ".env",
    ".op.env",
    "npmrc",
    ".npmrc",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_oauth_pending.json",
    "google_client_secret.json",
    "google_chat_user_tokens",
    "google_chat_user_client_secret.json",
    "google_chat_user_token.json",
    "slack_tokens.json",
    "honcho.json",
    "mem0.json",
    "webhook_subscriptions.json",
    "teams_pipeline_store.json",
    "mcp-tokens",
    "vault",
    "pairing",
    "platforms/pairing",
    "whatsapp/session",
    "platforms/whatsapp/session",
    "matrix/store",
    "platforms/matrix/store",
    "backend_migration",
    "backend_migration.json",
    "browser-profile",
    "browser_auth",
    "browser-profiles",
    "browser_profiles",
    "bot-desktop",
    "webapp",
    "feishu_comment_pairing.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "cache/bws_cache.json",
    "cache/bws_cache.enc.json",
    "cache/op_cache.json",
    "runtime/photon-sidecar.json",
    "workspace/meetings/node_token.json",
    "weixin/accounts",
    ".copilot_jwt.json",
    "proxy",
    "proxy_token",
    "chrome-debug",
    "home",
    "backups",
    "state-snapshots",
    ".ssh",
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".azure",
    ".config/gh",
    ".config/gcloud",
    ".envrc",
];

const CREDENTIAL_NAME_PARTS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", ".docker", ".azure"];

fn is_credential_path(relative: &Path) -> bool {
    let parts = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let Some(name) = parts.last().map(String::as_str) else {
        return false;
    };
    let folded = name.to_lowercase();
    if folded == "auth.json"
        || folded == ".env"
        || folded == ".op.env"
        || folded == "bot-desktop"
        || folded == ".envrc"
        || folded == ".netrc"
        || folded == ".git-credentials"
        || folded == ".npmrc"
        || folded == ".pypirc"
        || folded.ends_with(".pem")
        || folded.ends_with(".key")
        || folded.starts_with("id_rsa")
        || folded.starts_with("id_ed25519")
        || (folded.starts_with("gateway-connections") && folded.contains(".json"))
    {
        return true;
    }
    if parts
        .iter()
        .any(|part| CREDENTIAL_NAME_PARTS.contains(&part.as_str()))
    {
        return true;
    }
    let joined = parts.join("/");
    CREDENTIAL_ROOT_PATHS
        .iter()
        .any(|path| joined.eq_ignore_ascii_case(path))
}

fn should_scrub_export_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    name == ".cursorrules"
        || name.ends_with(".env.example")
        || name.starts_with("config.yaml.")
        || path
            .extension()
            .map(|extension| extension.to_string_lossy().to_lowercase())
            .is_some_and(|extension| EXPORT_REDACT_SUFFIXES.contains(&extension.as_str()))
}

fn non_exportable(name: &str) -> bool {
    name == "__pycache__"
        || name.ends_with(".sock")
        || name.ends_with(".tmp")
        || name.ends_with(".pyc")
        || name.ends_with(".pyo")
}

fn copy_export_tree(
    source: &Path,
    destination: &Path,
    relative: &Path,
    default_profile: bool,
) -> Result<(), AppError> {
    fs::create_dir_all(destination)?;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    #[cfg(unix)]
    fs::set_permissions(destination, fs::Permissions::from_mode(0o700))?;
    let mut names = fs::read_dir(source)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    for name in names {
        let name_text = name.to_string_lossy().into_owned();
        if non_exportable(&name_text) {
            continue;
        }
        let child_relative = relative.join(&name);
        if is_credential_path(&child_relative) {
            continue;
        }
        if default_profile
            && child_relative.components().count() == 1
            && !DEFAULT_EXPORT_INCLUDE_ROOT.contains(&name_text.as_str())
        {
            continue;
        }
        let child_source = source.join(&name);
        let child_destination = destination.join(&name);
        let metadata = fs::symlink_metadata(&child_source)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&child_source)?;
            create_symlink_replacing(&target, &child_destination)?;
        } else if metadata.is_dir() {
            copy_export_tree(
                &child_source,
                &child_destination,
                &child_relative,
                default_profile,
            )?;
        } else if metadata.is_file() {
            let data = fs::read(&child_source)?;
            let data = if should_scrub_export_file(&child_source) {
                scrub_text(&String::from_utf8_lossy(&data)).into_bytes()
            } else {
                data
            };
            write_private_new(&child_destination, &data)?;
            if crate::util::fs_permissions::metadata_mode(&metadata, 0o600) & 0o100 != 0 {
                crate::util::fs_permissions::set_mode(&child_destination, 0o700)?;
            }
        }
        // Sockets, FIFOs and device nodes are not portable and are skipped.
    }
    Ok(())
}

fn create_symlink_replacing(target: &Path, destination: &Path) -> Result<(), AppError> {
    if let Ok(metadata) = fs::symlink_metadata(destination) {
        if metadata.file_type().is_symlink() || metadata.is_file() {
            fs::remove_file(destination)?;
        } else {
            fs::remove_dir_all(destination)?;
        }
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, destination)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = target;
        Err(AppError::InvalidInput(
            "profile export symlinks are unsupported on this platform".to_owned(),
        ))
    }
}

fn is_reference_value(value: &str) -> bool {
    let value = value.trim();
    value.is_empty()
        || value == "***"
        || value == "[REDACTED]"
        || value.starts_with("${")
        || value.starts_with("$")
        || value.starts_with("op://")
        || value.starts_with("bws://")
        || value.starts_with("env:")
        || value.starts_with("file:")
        || value.starts_with("keyring:")
        || value.starts_with("secret:")
}

fn secret_key(name: &str) -> bool {
    let name = name
        .trim()
        .trim_matches(|character| character == '"' || character == '\'')
        .to_ascii_lowercase()
        .replace('-', "_");
    if name.is_empty()
        || name == "name"
        || name == "provider_key"
        || name == "enabled"
        || name.ends_with("_env")
        || name.ends_with("_cmd")
    {
        return false;
    }
    name == "key"
        || name == "auth"
        || name == "api_key"
        || name == "apikey"
        || name == "access_key"
        || name == "private_key"
        || name == "auth_token"
        || name == "access_token"
        || name == "refresh_token"
        || name == "id_token"
        || name.contains("secret")
        || name.contains("password")
        || name.contains("passwd")
        || name.contains("api_key")
        || name.contains("apikey")
        || name.ends_with("_token")
        || name.ends_with("_private_key")
        || name.ends_with("_access_key")
        || name.ends_with("_credential")
        || name.ends_with("_credentials")
}

fn mask_json_value(value: &mut JsonValue) {
    match value {
        JsonValue::Object(mapping) => {
            if mapping.len() == 2
                && mapping.contains_key("encoding")
                && mapping
                    .get("value")
                    .is_some_and(|value| value.as_str().is_some_and(|text| !text.is_empty()))
            {
                if let Some(JsonValue::String(text)) = mapping.get_mut("value") {
                    *text = "***".to_owned();
                }
                return;
            }
            for (key, child) in mapping.iter_mut() {
                if let JsonValue::String(text) = child {
                    if secret_key(key) && !is_reference_value(text) {
                        *text = "***".to_owned();
                    }
                } else {
                    mask_json_value(child);
                }
            }
        }
        JsonValue::Array(items) => {
            for item in items {
                mask_json_value(item);
            }
        }
        _ => {}
    }
}

fn scrub_json_document(text: &str) -> Option<String> {
    let mut document = serde_json::from_str::<JsonValue>(text).ok()?;
    mask_json_value(&mut document);
    serde_json::to_string_pretty(&document).ok()
}

fn scrub_json_lines(text: &str) -> Option<String> {
    let mut output = String::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            output.push('\n');
            continue;
        }
        let mut document = serde_json::from_str::<JsonValue>(line).ok()?;
        mask_json_value(&mut document);
        output.push_str(&serde_json::to_string(&document).ok()?);
        output.push('\n');
    }
    Some(output)
}

struct Assignment {
    key_start: usize,
    key_end: usize,
    separator: usize,
    value_start: usize,
}

fn find_assignment(body: &str) -> Option<Assignment> {
    let indent = body.len() - body.trim_start().len();
    let mut position = indent;
    if body[position..].starts_with("- ") {
        position += 2;
    }
    if body[position..].starts_with("export ") {
        position += "export ".len();
    }
    let content_start = position;
    let trimmed = &body[content_start..];
    if trimmed.starts_with('#') || trimmed.starts_with("//") || trimmed.is_empty() {
        return None;
    }
    let mut separator = None;
    for (offset, character) in trimmed.char_indices() {
        let absolute = content_start + offset;
        if character == '=' {
            separator = Some((absolute, '='));
            break;
        }
        if character == ':' {
            let rest = &body[absolute + 1..];
            if rest.is_empty() || rest.starts_with(' ') || rest.starts_with('\t') {
                separator = Some((absolute, ':'));
                break;
            }
        }
    }
    let (separator_index, _) = separator?;
    let key_start = content_start
        + body[content_start..separator_index]
            .len()
            .saturating_sub(body[content_start..separator_index].trim_start().len());
    let key_end = separator_index
        - (body[content_start..separator_index].len()
            - body[content_start..separator_index].trim_end().len());
    if key_end <= key_start {
        return None;
    }
    let key = &body[key_start..key_end];
    if key.contains("://") {
        return None;
    }
    let mut value_start = separator_index + 1;
    while value_start < body.len() && matches!(body.as_bytes()[value_start], b' ' | b'\t') {
        value_start += 1;
    }
    Some(Assignment {
        key_start,
        key_end,
        separator: separator_index,
        value_start,
    })
}

fn scrub_assignments(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut block_indent: Option<usize> = None;
    for line in text.split_inclusive('\n') {
        let (body, newline) = match line.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (line, ""),
        };
        let indent = body.len() - body.trim_start().len();
        if let Some(block) = block_indent {
            if body.trim().is_empty() {
                output.push_str(newline);
                continue;
            }
            if indent > block {
                output.push_str(&" ".repeat(indent));
                output.push_str("***");
                output.push_str(newline);
                continue;
            }
            block_indent = None;
        }
        let Some(assignment) = find_assignment(body) else {
            output.push_str(body);
            output.push_str(newline);
            continue;
        };
        let key = &body[assignment.key_start..assignment.key_end];
        if !secret_key(key) {
            output.push_str(body);
            output.push_str(newline);
            continue;
        }
        let raw_value = &body[assignment.value_start..];
        let value = raw_value.trim();
        let unquoted = value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .or_else(|| {
                value
                    .strip_prefix('\'')
                    .and_then(|value| value.strip_suffix('\''))
            })
            .unwrap_or(value);
        if value.starts_with('|') || value.starts_with('>') {
            output.push_str(&body[..assignment.value_start]);
            if body.as_bytes()[assignment.separator] == b':' {
                output.push_str("\"***\"");
            } else {
                output.push_str("***");
            }
            output.push_str(newline);
            block_indent = Some(indent);
            continue;
        }
        if is_reference_value(unquoted)
            || unquoted.starts_with("**")
            || unquoted == "null"
            || unquoted == "true"
            || unquoted == "false"
            || unquoted.parse::<f64>().is_ok()
        {
            output.push_str(body);
            output.push_str(newline);
            continue;
        }
        output.push_str(&body[..assignment.key_end]);
        output.push_str(&body[assignment.key_end..=assignment.separator]);
        output.push_str(&body[assignment.separator + 1..assignment.value_start]);
        if body.as_bytes()[assignment.separator] == b':' {
            // A bare `***` is a YAML alias indicator, so a value masked after a colon must stay a
            // quoted scalar. Env-style assignments (`KEY=***`) have no such ambiguity.
            output.push_str("\"***\"");
        } else if value.starts_with('"') && value.len() >= 2 {
            output.push_str("\"***\"");
        } else if value.starts_with('\'') && value.len() >= 2 {
            output.push_str("'***'");
        } else {
            output.push_str("***");
        }
        output.push_str(newline);
    }
    output
}

fn token_ranges(text: &str, prefix: &str, minimum_after: usize) -> Vec<(usize, usize)> {
    let bytes = text.as_bytes();
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find(prefix) {
        let start = from + offset;
        let mut end = start + prefix.len();
        while end < bytes.len() && is_token_byte(bytes[end]) {
            end += 1;
        }
        if end.saturating_sub(start + prefix.len()) >= minimum_after {
            ranges.push((start, end));
        }
        from = end.max(start + prefix.len());
    }
    ranges
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=')
}

fn private_key_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut from = 0;
    while let Some(offset) = text[from..].find("-----BEGIN ") {
        let start = from + offset;
        let Some(header_offset) = text[start..].find("PRIVATE KEY-----") else {
            break;
        };
        let header_end = start + header_offset + "PRIVATE KEY-----".len();
        let Some(end_offset) = text[header_end..].find("-----END ") else {
            // A truncated block still holds key material: mask to the end of the document.
            ranges.push((start, text.len()));
            break;
        };
        let end_start = header_end + end_offset;
        let Some(end_key) = text[end_start..].find("PRIVATE KEY-----") else {
            break;
        };
        let end = end_start + end_key + "PRIVATE KEY-----".len();
        ranges.push((start, end));
        from = end;
    }
    ranges
}

fn scrub_tokens(text: &str) -> String {
    let mut ranges = Vec::new();
    for (prefix, minimum) in [
        ("sk-", 10usize),
        ("ghp_", 20),
        ("gho_", 20),
        ("ghu_", 20),
        ("ghs_", 20),
        ("ghr_", 20),
        ("github_pat_", 20),
        ("xoxb-", 10),
        ("xoxp-", 10),
        ("xoxa-", 10),
        ("xoxr-", 10),
        ("xoxs-", 10),
        ("AKIA", 16),
        ("AIza", 30),
    ] {
        ranges.extend(token_ranges(text, prefix, minimum));
    }
    ranges.extend(private_key_ranges(text));
    let mut from = 0;
    while let Some(offset) = text[from..].find("Bearer ") {
        let start = from + offset + "Bearer ".len();
        let mut end = start;
        while end < text.len() && is_token_byte(text.as_bytes()[end]) {
            end += 1;
        }
        if end.saturating_sub(start) >= 20 {
            ranges.push((start, end));
        }
        from = end.max(start);
    }
    if ranges.is_empty() {
        return text.to_owned();
    }
    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::new();
    for (start, end) in ranges {
        if let Some(last) = merged.last_mut() {
            if start <= last.1 {
                last.1 = last.1.max(end);
                continue;
            }
        }
        merged.push((start, end));
    }
    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end) in merged {
        if start > cursor {
            output.push_str(&text[cursor..start]);
        }
        output.push_str("***");
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

fn scrub_text(text: &str) -> String {
    let text = if let Some(scrubbed) = scrub_json_document(text) {
        scrubbed
    } else if text
        .lines()
        .next()
        .is_some_and(|line| line.trim_start().starts_with('{'))
        && text.lines().count() > 1
    {
        scrub_json_lines(text).unwrap_or_else(|| scrub_assignments(text))
    } else {
        scrub_assignments(text)
    };
    scrub_tokens(&text)
}

// ── Export / import archive ──────────────────────────────────────────────

/// The managed default destination: `root/profile-exports/<name>-<timestamp>.tar.gz`.
pub fn default_export_path(home: &ProfileHome, name: &str) -> Result<PathBuf, AppError> {
    let canon = canonical_name(name)?;
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
    Ok(home
        .root
        .join(PROFILE_EXPORT_DIR)
        .join(format!("{canon}-{stamp}.tar.gz")))
}

fn archive_output_path(output: &Path) -> PathBuf {
    let text = output.to_string_lossy();
    if text.ends_with(".tar.gz") {
        return output.to_path_buf();
    }
    let base = text.strip_suffix(".tgz").unwrap_or(&text);
    PathBuf::from(format!("{base}.tar.gz"))
}

/// Export a profile to a secret-scrubbed `.tar.gz`, excluding credential stores. Returns the path.
pub fn export_profile(home: &ProfileHome, name: &str, output: &Path) -> Result<PathBuf, AppError> {
    let output = archive_output_path(output);
    let source = profile_home(&home.root, name)?;
    // For the default profile the root allow-list keeps the archive a profile snapshot instead of
    // an accidental copy of every checkout beside the installation root.
    match fs::symlink_metadata(&source.home) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            return Err(unknown_profile(&source.name));
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(unknown_profile(&source.name));
        }
        Err(error) => return Err(error.into()),
    }
    let stage = std::env::temp_dir().join(format!(
        "hermes-profile-export-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    remove_path_if_present(&stage)?;
    fs::create_dir(&stage)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
    }
    let staged_profile = stage.join(&source.name);
    let result = (|| -> Result<PathBuf, AppError> {
        copy_export_tree(
            &source.home,
            &staged_profile,
            Path::new(""),
            source.is_default(),
        )?;
        if let Some(parent) = output.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }
        match fs::symlink_metadata(&output) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err(AppError::InvalidInput(format!(
                    "refusing to write a profile archive through a symlink: {}",
                    output.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        write_archive(&staged_profile, &source.name, &output)?;
        Ok(output.to_path_buf())
    })();
    let _ = fs::remove_dir_all(&stage);
    result
}

fn write_archive(staged_profile: &Path, archive_root: &str, output: &Path) -> Result<(), AppError> {
    let file = File::create(output)?;
    let mut gzip = GzipWriter::new(std::io::BufWriter::new(file))?;
    write_tar_entry(&mut gzip, archive_root, 0o700, 0, b'5', "")?;
    write_tar_directory(&mut gzip, staged_profile, archive_root)?;
    gzip.write_all(&[0u8; 1024])?;
    gzip.finish()?;
    Ok(())
}

fn write_tar_directory(
    gzip: &mut GzipWriter<impl Write>,
    directory: &Path,
    prefix: &str,
) -> Result<(), AppError> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let mut names = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<Vec<_>, _>>()?;
    names.sort();
    for name in names {
        let path = directory.join(&name);
        let name = name.to_string_lossy().into_owned();
        let archive_path = format!("{prefix}/{name}");
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            let target = fs::read_link(&path)?;
            let target = target.to_string_lossy();
            if target.len() > 100 {
                return Err(AppError::InvalidInput(format!(
                    "symlink target is too long for a portable archive: {}",
                    path.display()
                )));
            }
            write_tar_entry(gzip, &archive_path, 0o777, 0, b'2', &target)?;
        } else if metadata.is_dir() {
            write_tar_entry(gzip, &archive_path, 0o700, 0, b'5', "")?;
            write_tar_directory(gzip, &path, &archive_path)?;
        } else if metadata.is_file() {
            let data = fs::read(&path)?;
            #[cfg(unix)]
            let file_mode = metadata.permissions().mode() & 0o777;
            #[cfg(not(unix))]
            let file_mode = 0o600;
            write_tar_entry(gzip, &archive_path, file_mode, data.len() as u64, b'0', "")?;
            gzip.write_all(&data)?;
            pad_tar(gzip, data.len())?;
        }
    }
    Ok(())
}

fn write_tar_entry(
    gzip: &mut GzipWriter<impl Write>,
    path: &str,
    mode: u32,
    size: u64,
    typeflag: u8,
    link: &str,
) -> Result<(), AppError> {
    let mut header = [0u8; 512];
    let (name, prefix) = split_ustar_name(path)?;
    header[..name.len()].copy_from_slice(name.as_bytes());
    write_octal(&mut header[100..108], mode as u64)?;
    write_octal(&mut header[108..116], 0)?;
    write_octal(&mut header[116..124], 0)?;
    write_octal(&mut header[124..136], size)?;
    write_octal(&mut header[136..148], 0)?;
    header[148..156].copy_from_slice(b"        ");
    header[156] = typeflag;
    let link_bytes = link.as_bytes();
    if link_bytes.len() > 100 {
        return Err(AppError::InvalidInput(
            "archive link target is too long".to_owned(),
        ));
    }
    header[157..157 + link_bytes.len()].copy_from_slice(link_bytes);
    header[257..263].copy_from_slice(b"ustar\0");
    header[263..265].copy_from_slice(b"00");
    if let Some(prefix) = prefix {
        header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    }
    let checksum: u64 = header.iter().map(|byte| *byte as u64).sum();
    let checksum_text = format!("{checksum:06o}\0 ");
    header[148..156].copy_from_slice(checksum_text.as_bytes());
    gzip.write_all(&header)?;
    Ok(())
}

fn split_ustar_name(path: &str) -> Result<(&str, Option<&str>), AppError> {
    if path.len() <= 100 {
        return Ok((path, None));
    }
    for (index, _) in path.rmatch_indices('/') {
        let (prefix, name) = path.split_at(index);
        let name = &name[1..];
        if !name.is_empty() && prefix.len() <= 155 && name.len() <= 100 {
            return Ok((name, Some(prefix)));
        }
    }
    Err(AppError::InvalidInput(format!(
        "archive path is too long for ustar: {path}"
    )))
}

fn write_octal(field: &mut [u8], value: u64) -> Result<(), AppError> {
    let width = field.len() - 1;
    let text = format!("{value:0width$o}");
    if text.len() > width {
        return Err(AppError::InvalidInput(
            "archive numeric field overflow".to_owned(),
        ));
    }
    field[..width - text.len()].fill(b'0');
    field[width - text.len()..width].copy_from_slice(text.as_bytes());
    field[width] = 0;
    Ok(())
}

fn pad_tar(writer: &mut impl Write, size: usize) -> Result<(), AppError> {
    let padding = (512 - size % 512) % 512;
    if padding > 0 {
        writer.write_all(&vec![0u8; padding])?;
    }
    Ok(())
}

// ── Gzip (stored deflate blocks) ─────────────────────────────────────────

static CRC_TABLE: LazyLock<[u32; 256]> = LazyLock::new(|| {
    let mut table = [0u32; 256];
    for (index, entry) in table.iter_mut().enumerate() {
        let mut value = index as u32;
        for _ in 0..8 {
            value = if value & 1 != 0 {
                0xEDB8_8320 ^ (value >> 1)
            } else {
                value >> 1
            };
        }
        *entry = value;
    }
    table
});

fn crc32_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut value = !crc;
    for byte in bytes {
        value = CRC_TABLE[((value ^ *byte as u32) & 0xFF) as usize] ^ (value >> 8);
    }
    !value
}

struct GzipWriter<W: Write> {
    inner: W,
    crc: u32,
    size: u32,
    buffer: Vec<u8>,
}

impl<W: Write> GzipWriter<W> {
    fn new(mut inner: W) -> Result<Self, AppError> {
        inner.write_all(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3])?;
        Ok(Self {
            inner,
            crc: 0,
            size: 0,
            buffer: Vec::with_capacity(65_535),
        })
    }

    fn flush_block(&mut self, final_block: bool) -> Result<(), AppError> {
        let length = self.buffer.len() as u16;
        self.inner.write_all(&[if final_block { 1 } else { 0 }])?;
        self.inner.write_all(&length.to_le_bytes())?;
        self.inner.write_all(&(!length).to_le_bytes())?;
        self.inner.write_all(&self.buffer)?;
        self.buffer.clear();
        Ok(())
    }

    fn finish(mut self) -> Result<W, AppError> {
        self.flush_block(true)?;
        self.inner.write_all(&self.crc.to_le_bytes())?;
        self.inner.write_all(&self.size.to_le_bytes())?;
        self.inner.flush()?;
        Ok(self.inner)
    }
}

impl<W: Write> Write for GzipWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.crc = crc32_update(self.crc, bytes);
        self.size = self.size.wrapping_add(bytes.len() as u32);
        let mut remaining = bytes;
        while !remaining.is_empty() {
            let room = 65_535 - self.buffer.len();
            let take = room.min(remaining.len());
            self.buffer.extend_from_slice(&remaining[..take]);
            remaining = &remaining[take..];
            if self.buffer.len() == 65_535 {
                if let Err(error) = self.flush_block(false) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::Other,
                        error.to_string(),
                    ));
                }
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if !self.buffer.is_empty() {
            if let Err(error) = self.flush_block(false) {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Other,
                    error.to_string(),
                ));
            }
        }
        self.inner.flush()
    }
}

/// Compressed archive cap enforced before decoding (also bounds raw tar input).
pub const MAX_PROFILE_ARCHIVE_COMPRESSED_BYTES: u64 = 128 * 1024 * 1024;
/// Decoded archive cap enforced while streaming through the gzip decoder.
pub const MAX_PROFILE_ARCHIVE_DECODED_BYTES: u64 = 512 * 1024 * 1024;

fn compressed_limit_error(limit: u64) -> AppError {
    AppError::InvalidInput(format!(
        "profile archive exceeds the {limit}-byte compressed limit"
    ))
}

fn decoded_limit_error(limit: u64) -> AppError {
    AppError::InvalidInput(format!(
        "profile archive expands beyond the {limit}-byte decoded limit"
    ))
}

fn read_profile_archive<R: Read + Seek>(
    mut reader: R,
    max_compressed: u64,
    max_decoded: u64,
) -> Result<Vec<u8>, AppError> {
    let compressed_len = reader.seek(SeekFrom::End(0))?;
    if compressed_len > max_compressed {
        return Err(compressed_limit_error(max_compressed));
    }
    reader.seek(SeekFrom::Start(0))?;
    let mut magic = [0u8; 2];
    let is_gzip = match reader.read_exact(&mut magic) {
        Ok(()) => magic == [0x1f, 0x8b],
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => false,
        Err(error) => return Err(error.into()),
    };
    reader.seek(SeekFrom::Start(0))?;
    if !is_gzip {
        let mut bytes = Vec::new();
        reader.take(max_decoded + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > max_decoded {
            return Err(decoded_limit_error(max_decoded));
        }
        return Ok(bytes);
    }
    let compressed = reader.take(max_compressed + 1);
    let mut decoder = MultiGzDecoder::new(BufReader::new(compressed));
    let mut bytes = Vec::new();
    {
        let mut bounded = (&mut decoder).take(max_decoded + 1);
        bounded.read_to_end(&mut bytes).map_err(|error| {
            AppError::InvalidInput(format!("invalid gzip profile archive: {error}"))
        })?;
    }
    if bytes.len() as u64 > max_decoded {
        return Err(decoded_limit_error(max_decoded));
    }
    let limited = decoder.into_inner().into_inner();
    if limited.limit() == 0 {
        return Err(compressed_limit_error(max_compressed));
    }
    Ok(bytes)
}

// ── Tar reader and import ────────────────────────────────────────────────

struct TarEntry {
    path: String,
    mode: u32,
    data: Vec<u8>,
    typeflag: u8,
    link: String,
}

fn parse_octal(field: &[u8]) -> Result<u64, AppError> {
    let text = String::from_utf8_lossy(field);
    let text = text.trim_matches(|character: char| character == '\0' || character == ' ');
    if text.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(text, 8)
        .map_err(|_| AppError::InvalidInput("invalid octal field in profile archive".to_owned()))
}

fn cstr(field: &[u8]) -> String {
    let end = field
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn parse_pax_path(data: &[u8]) -> Option<(Option<String>, Option<String>)> {
    let text = String::from_utf8_lossy(data);
    let mut path = None;
    let mut link = None;
    let mut rest = text.as_ref();
    while !rest.is_empty() {
        let (length_text, _after) = rest.split_once(' ')?;
        let length = length_text.parse::<usize>().ok()?;
        let body_start = length_text.len() + 1;
        if length <= body_start || length > rest.len() {
            return None;
        }
        let body = &rest[body_start..length];
        let body = body.strip_suffix('\n').unwrap_or(body);
        if let Some((key, value)) = body.split_once('=') {
            match key {
                "path" => path = Some(value.to_owned()),
                "linkpath" => link = Some(value.to_owned()),
                _ => {}
            }
        }
        rest = &rest[length..];
    }
    Some((path, link))
}

fn read_tar(bytes: &[u8]) -> Result<Vec<TarEntry>, AppError> {
    let mut entries = Vec::new();
    let mut position = 0;
    let mut pending_path: Option<String> = None;
    let mut pending_link: Option<String> = None;
    while position + 512 <= bytes.len() {
        let header = &bytes[position..position + 512];
        position += 512;
        if header.iter().all(|byte| *byte == 0) {
            break;
        }
        let expected = parse_octal(&header[148..156])?;
        let mut checksum_header = header.to_vec();
        checksum_header[148..156].fill(b' ');
        let actual: u64 = checksum_header.iter().map(|byte| *byte as u64).sum();
        if expected != actual {
            return Err(AppError::InvalidInput(
                "profile archive tar header checksum mismatch".to_owned(),
            ));
        }
        let size = parse_octal(&header[124..136])? as usize;
        if position + size > bytes.len() {
            return Err(AppError::InvalidInput(
                "truncated tar entry in profile archive".to_owned(),
            ));
        }
        let data = bytes[position..position + size].to_vec();
        position += (size + 511) & !511;
        let typeflag = header[156];
        if typeflag == b'L' {
            pending_path = Some(cstr(&data));
            continue;
        }
        if typeflag == b'K' {
            pending_link = Some(cstr(&data));
            continue;
        }
        if typeflag == b'x' {
            let Some((path, link)) = parse_pax_path(&data) else {
                return Err(AppError::InvalidInput(
                    "invalid PAX header in profile archive".to_owned(),
                ));
            };
            if path.is_some() {
                pending_path = path;
            }
            if link.is_some() {
                pending_link = link;
            }
            continue;
        }
        if typeflag == b'g' {
            continue;
        }
        let mut path = cstr(&header[0..100]);
        let prefix = cstr(&header[345..500]);
        if !prefix.is_empty() {
            path = format!("{prefix}/{path}");
        }
        if let Some(pending) = pending_path.take() {
            path = pending;
        }
        let mut link = cstr(&header[157..257]);
        if let Some(pending) = pending_link.take() {
            link = pending;
        }
        entries.push(TarEntry {
            path,
            mode: parse_octal(&header[100..108])? as u32,
            data,
            typeflag,
            link,
        });
    }
    Ok(entries)
}

fn safe_relative(path: &str) -> Result<PathBuf, AppError> {
    let path = Path::new(path);
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            _ => {
                return Err(AppError::InvalidInput(format!(
                    "profile archive entry escapes its root: {}",
                    path.display()
                )))
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(AppError::InvalidInput(
            "profile archive contains an empty path".to_owned(),
        ));
    }
    Ok(out)
}

fn ensure_directories(staging: &Path, relative: &Path) -> Result<(), AppError> {
    let mut current = staging.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(AppError::InvalidInput(
                "import path escapes the staging directory".to_owned(),
            ));
        };
        current.push(name);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
                return Err(AppError::InvalidInput(format!(
                    "import path crosses a non-directory: {}",
                    current.display()
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn extract_tar_entry(staging: &Path, entry: &TarEntry) -> Result<(), AppError> {
    let relative = safe_relative(&entry.path)?;
    if relative.components().count() == 1 && entry.typeflag == b'5' {
        return Ok(());
    }
    let parent = relative.parent().unwrap_or_else(|| Path::new(""));
    if !parent.as_os_str().is_empty() {
        ensure_directories(staging, parent)?;
    }
    let destination = staging.join(&relative);
    match entry.typeflag {
        0 | b'0' => {
            let mut options = OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                let executable = entry.mode & 0o100 != 0;
                options.mode(if executable { 0o700 } else { 0o600 });
            }
            let mut file = options.open(&destination)?;
            file.write_all(&entry.data)?;
        }
        b'5' => {
            ensure_directories(staging, &relative)?;
        }
        b'2' => {
            if entry.link.is_empty() || Path::new(&entry.link).is_absolute() {
                return Err(AppError::InvalidInput(
                    "profile archive contains an unsafe symlink".to_owned(),
                ));
            }
            let resolved = lexical_join(&staging.join(parent), Path::new(&entry.link));
            if !resolved.starts_with(staging) {
                return Err(AppError::InvalidInput(
                    "profile archive symlink escapes the staging directory".to_owned(),
                ));
            }
            #[cfg(unix)]
            {
                if fs::symlink_metadata(&destination).is_ok() {
                    return Err(AppError::InvalidInput(
                        "duplicate archive entry in profile archive".to_owned(),
                    ));
                }
                std::os::unix::fs::symlink(&entry.link, &destination)?;
            }
            #[cfg(not(unix))]
            {
                return Err(AppError::InvalidInput(
                    "profile archive symlinks are unsupported on this platform".to_owned(),
                ));
            }
        }
        1 | b'1' => {
            return Err(AppError::InvalidInput(
                "profile archive contains a hard link; refusing".to_owned(),
            ))
        }
        other => {
            return Err(AppError::InvalidInput(format!(
                "profile archive contains an unsupported entry type {:?}",
                other as char
            )))
        }
    }
    Ok(())
}

fn lexical_join(base: &Path, target: &Path) -> PathBuf {
    let mut out = base.to_path_buf();
    for component in target.components() {
        match component {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    return PathBuf::from("/");
                }
            }
            Component::RootDir | Component::Prefix(_) => return PathBuf::from("/"),
        }
    }
    out
}

fn prepare_imported_tree(staging: &Path, root: &Path) -> Result<(), AppError> {
    for name in ["installs", "tools", "cache"] {
        remove_path_if_present(&staging.join(name))?;
    }
    remove_path_if_present(&staging.join("proxy_token"))?;
    create_profile_layout(staging, root)?;
    let env = staging.join(".env");
    match fs::symlink_metadata(&env) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            let target = fs::read_link(&env)?;
            let resolved = if target.is_absolute() {
                None
            } else {
                Some(lexical_join(staging, &target))
            };
            fs::remove_file(&env)?;
            match resolved.filter(|path| path.starts_with(staging) && path.is_file()) {
                Some(path) => {
                    let data = fs::read(&path)?;
                    write_private_new(&env, &data)?;
                }
                None => write_private_new(&env, PLACEHOLDER_ENV.as_bytes())?,
            }
        }
        Ok(metadata) if metadata.is_file() => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&env, fs::Permissions::from_mode(0o600))?;
            }
        }
        Ok(_) => {
            return Err(AppError::InvalidInput(
                "imported .env is not a regular file".to_owned(),
            ))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            write_private_new(&env, PLACEHOLDER_ENV.as_bytes())?;
        }
        Err(error) => return Err(error.into()),
    }
    let config_path = staging.join("config.yaml");
    if config_path.is_file() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&config_path, fs::Permissions::from_mode(0o600))?;
        }
    }
    ensure_private(staging, root)
}

/// Import a profile archive, inferring the name from its single top-level directory unless *name*
/// is given. Returns the new profile home.
pub fn import_profile(
    root: &Path,
    archive: &Path,
    name: Option<&str>,
) -> Result<ProfileHome, AppError> {
    let file = File::open(archive).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            AppError::InvalidInput(format!("Archive not found: {}", archive.display()))
        } else {
            AppError::Io(error)
        }
    })?;
    let bytes = read_profile_archive(
        file,
        MAX_PROFILE_ARCHIVE_COMPRESSED_BYTES,
        MAX_PROFILE_ARCHIVE_DECODED_BYTES,
    )?;
    let entries = read_tar(&bytes)?;
    let archive_root = entries
        .iter()
        .filter_map(|entry| entry.path.split('/').next())
        .filter(|name| !name.is_empty())
        .collect::<BTreeSet<_>>();
    if archive_root.len() != 1 {
        return Err(AppError::InvalidInput(
            "Profile archive must contain exactly one top-level directory.".to_owned(),
        ));
    }
    let archive_root = archive_root.into_iter().next().unwrap().to_owned();
    let inferred = name.unwrap_or(archive_root.as_str());
    let canon = canonical_name(inferred)?;
    if canon == "default" {
        return Err(AppError::InvalidInput(
            "Cannot import as 'default' — that is the built-in root profile (~/.hermes). \
Specify a different name: hermes profile import <archive> --name <name>"
                .to_owned(),
        ));
    }
    let profiles = ensure_root_and_profiles(root)?;
    let target = profiles.join(&canon);
    match fs::symlink_metadata(&target) {
        Ok(_) => return Err(profile_exists_error(&canon)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let staging = profiles.join(format!(
        ".{canon}.staging-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    remove_path_if_present(&staging)?;
    let result = (|| -> Result<(), AppError> {
        ensure_private(&staging, root)?;
        for entry in &entries {
            let relative = safe_relative(&entry.path)?;
            if relative.components().count() == 1
                && relative.to_string_lossy().as_ref() == archive_root.as_str()
            {
                if entry.typeflag != b'5' {
                    return Err(AppError::InvalidInput(
                        "profile archive root is not a directory".to_owned(),
                    ));
                }
                continue;
            }
            let mut stripped = PathBuf::new();
            let mut components = relative.components();
            let _root_component = components.next();
            for component in components {
                stripped.push(component.as_os_str());
            }
            if stripped.as_os_str().is_empty() {
                continue;
            }
            let stripped_entry = TarEntry {
                path: stripped.to_string_lossy().into_owned(),
                mode: entry.mode,
                data: entry.data.clone(),
                typeflag: entry.typeflag,
                link: entry.link.clone(),
            };
            extract_tar_entry(&staging, &stripped_entry)?;
        }
        prepare_imported_tree(&staging, root)?;
        match fs::rename(&staging, &target) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    || error.raw_os_error() == Some(17)
                    || error.raw_os_error() == Some(39) =>
            {
                Err(profile_exists_error(&canon))
            }
            Err(error) => Err(error.into()),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&staging);
    }
    result?;
    ensure_private(&target, root)?;
    Ok(ProfileHome {
        root: root.to_path_buf(),
        home: target,
        name: canon,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::{Cursor, Write};

    #[test]
    fn normalize_matches_the_oracle_default_alias() {
        assert_eq!(normalize_profile_name(" Default ").unwrap(), "default");
        assert_eq!(normalize_profile_name("Work").unwrap(), "work");
        assert!(normalize_profile_name("   ").is_err());
    }

    #[test]
    fn archive_decoder_enforces_the_decoded_limit_and_checksum() {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(&[b'a'; 4096]).unwrap();
        let compressed = encoder.finish().unwrap();

        let limit_error = read_profile_archive(Cursor::new(compressed.clone()), 64 * 1024, 1024)
            .unwrap_err()
            .to_string();
        assert!(limit_error.contains("decoded limit"), "{limit_error}");

        let mut corrupt = compressed;
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        let checksum_error = read_profile_archive(Cursor::new(corrupt), 64 * 1024, 1024 * 1024)
            .unwrap_err()
            .to_string();
        assert!(checksum_error.contains("gzip"), "{checksum_error}");
    }
}
