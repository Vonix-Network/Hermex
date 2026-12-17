//! Single layered read/write API for a Hermes profile's `config.yaml` (#151791 Steps 5 & 6).

use crate::config::{
    self, atomic_write, canonicalize_config, cfg_get, default_config, expand_environment,
    load_managed_config, merge_values, normalize_root_model_keys, remove_value, set_value,
    CONFIG_VERSION_KEY,
};
use crate::error::AppError;
use crate::home::ProfileHome;
use chrono::Local;
use serde_yaml::{Mapping, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

const DEFAULT_KEEP: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigLayer {
    /// User `config.yaml` as written: no defaults, no `${VAR}` expansion, no managed overlay.
    Raw,
    /// User `config.yaml` → `${VAR}` expansion → managed overlay → model-key canonicalization.
    Effective,
    /// Defaults ← user `config.yaml` → `${VAR}` expansion → managed overlay → canonicalized.
    Merged,
}

impl ConfigLayer {
    fn name(self) -> &'static str {
        match self {
            Self::Raw => "RAW",
            Self::Effective => "EFFECTIVE",
            Self::Merged => "MERGED",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnReadError {
    Recover,
    Raise,
    Empty,
}

impl OnReadError {
    fn name(self) -> &'static str {
        match self {
            Self::Recover => "RECOVER",
            Self::Raise => "RAISE",
            Self::Empty => "EMPTY",
        }
    }
}

static LAST_GOOD_RAW: LazyLock<Mutex<HashMap<PathBuf, Value>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Stable stat token for optimistic CAS / cache validation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConfigFileVersion {
    pub len: u64,
    pub modified_secs: u64,
    pub modified_nanos: u32,
    pub inode: u64,
}

fn key_repr(key: &str) -> String {
    if !key.contains('\'') {
        format!("'{key}'")
    } else if !key.contains('"') {
        format!("\"{key}\"")
    } else {
        format!("{key:?}")
    }
}

/// Return a human-readable error if `key` is not a valid dotted config path.
pub fn invalid_config_key_reason(key: &str) -> Option<String> {
    if key.trim().is_empty() || key != key.trim() {
        return Some(format!(
            "Invalid config key: {} (empty or surrounding whitespace).",
            key_repr(key)
        ));
    }
    if key.split('.').any(|segment| segment.is_empty()) {
        return Some(format!(
            "Invalid config key: {} — contains an empty path segment (leading, trailing, or doubled '.').",
            key_repr(key)
        ));
    }
    None
}

fn split_segments(key: &str) -> Vec<&str> {
    if key.is_empty() {
        Vec::new()
    } else {
        key.split('.').collect()
    }
}

fn validate_patch_keys(sets: &BTreeMap<String, Value>, unsets: &[String]) -> Result<(), AppError> {
    for key in sets.keys().chain(unsets.iter()) {
        if let Some(reason) = invalid_config_key_reason(key) {
            return Err(AppError::InvalidInput(reason));
        }
    }
    let set_paths: Vec<(&str, Vec<&str>)> = sets
        .keys()
        .map(|key| (key.as_str(), split_segments(key)))
        .collect();
    for unset in unsets {
        let unset_segments = split_segments(unset);
        for (set_key, set_segments) in &set_paths {
            let limit = set_segments.len().min(unset_segments.len());
            if set_segments[..limit] == unset_segments[..limit] {
                return Err(AppError::InvalidInput(format!(
                    "Cannot both set {} and unset overlapping key {} in one patch",
                    key_repr(set_key),
                    key_repr(unset)
                )));
            }
        }
    }
    Ok(())
}

fn managed_source() -> String {
    std::env::var("HERMES_MANAGED_DIR")
        .ok()
        .filter(|dir| !dir.trim().is_empty())
        .map(|dir| format!("{dir}/config.yaml"))
        .unwrap_or_else(|| "/etc/hermes/config.yaml".to_owned())
}

/// Canonical administrator-managed refusal message for `key`, or `None`.
pub fn managed_key_refusal(key: &str, action: &str) -> Result<Option<String>, AppError> {
    let Some(managed) = load_managed_config()? else {
        return Ok(None);
    };
    let segments: Vec<&str> = split_segments(key);
    if cfg_get(Some(&managed), &segments, None).is_none() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Cannot {action} '{}': it is managed by your administrator ({}) and cannot be changed. Contact your administrator to modify it.",
        key,
        managed_source()
    )))
}

#[derive(Debug, Clone)]
pub struct ConfigStore {
    explicit_path: Option<PathBuf>,
    is_root: bool,
}

fn active_profile() -> Result<ProfileHome, AppError> {
    ProfileHome::resolve(None)
}

impl ConfigStore {
    /// Store bound dynamically to the active profile home.
    pub fn active() -> Self {
        Self {
            explicit_path: None,
            is_root: false,
        }
    }

    /// Store bound to `home/config.yaml`.
    pub fn for_home(home: impl Into<PathBuf>) -> Self {
        Self {
            explicit_path: Some(home.into().join("config.yaml")),
            is_root: false,
        }
    }

    /// Store bound to an explicit `config.yaml` path.
    pub fn for_path(config_path: impl Into<PathBuf>) -> Self {
        Self {
            explicit_path: Some(config_path.into()),
            is_root: false,
        }
    }

    /// Store bound to the root home.
    pub fn root() -> Result<Self, AppError> {
        let _ = active_profile()?;
        Ok(Self {
            explicit_path: None,
            is_root: true,
        })
    }

    pub fn try_config_path(&self) -> Result<PathBuf, AppError> {
        if let Some(path) = &self.explicit_path {
            return Ok(path.clone());
        }
        let profile = active_profile()?;
        if self.is_root {
            Ok(profile.root.join("config.yaml"))
        } else {
            Ok(profile.home.join("config.yaml"))
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.try_config_path().unwrap_or_else(|_| {
            self.explicit_path.clone().unwrap_or_else(|| {
                PathBuf::from(crate::home::profile_home_env().unwrap_or_else(|| {
                    std::env::var_os("HOME")
                        .or_else(|| {
                            if cfg!(windows) {
                                std::env::var_os("USERPROFILE")
                            } else {
                                None
                            }
                        })
                        .map(PathBuf::from)
                        .map(|home| crate::home::default_profile_root(&home, cfg!(windows)))
                        .unwrap_or_default()
                        .into_os_string()
                }))
                .join("config.yaml")
            })
        })
    }

    pub fn home(&self) -> PathBuf {
        self.config_path()
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default()
    }

    pub fn layout(&self) -> crate::home::HomeLayout {
        crate::home::HomeLayout::for_home(self.home())
    }

    pub fn exists(&self) -> bool {
        self.config_path().is_file()
    }

    fn is_active_home(path: &Path) -> bool {
        let Ok(profile) = active_profile() else {
            return false;
        };
        let some_home = path.parent().unwrap_or(path);
        crate::home::HomeLayout::for_home(some_home).home_key()
            == crate::home::HomeLayout::for_home(profile.home).home_key()
    }

    pub fn version(&self) -> Result<ConfigFileVersion, AppError> {
        let path = self.try_config_path()?;
        let metadata = std::fs::metadata(&path)?;
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
            .unwrap_or((0, 0));
        #[cfg(unix)]
        let inode = {
            use std::os::unix::fs::MetadataExt;
            metadata.ino()
        };
        #[cfg(not(unix))]
        let inode = 0;
        Ok(ConfigFileVersion {
            len: metadata.len(),
            modified_secs: modified.0,
            modified_nanos: modified.1,
            inode,
        })
    }

    pub fn version_or_none(&self) -> Option<ConfigFileVersion> {
        self.version().ok()
    }

    /// Stable version token for optimistic CAS via [`ConfigStore::patch_keys`].
    pub fn cas_version(&self) -> Option<ConfigFileVersion> {
        self.version_or_none()
    }

    /// Read `config.yaml` at `layer` under `on_error`.
    pub fn read(
        &self,
        layer: ConfigLayer,
        on_error: OnReadError,
        readonly: bool,
        backup: bool,
    ) -> Result<Value, AppError> {
        let supported = matches!(
            (layer, on_error),
            (ConfigLayer::Merged, OnReadError::Recover)
                | (ConfigLayer::Merged, OnReadError::Raise)
                | (ConfigLayer::Effective, OnReadError::Recover)
                | (ConfigLayer::Effective, OnReadError::Raise)
                | (ConfigLayer::Raw, OnReadError::Empty)
                | (ConfigLayer::Raw, OnReadError::Recover)
                | (ConfigLayer::Raw, OnReadError::Raise)
        );
        if !supported {
            return Err(AppError::InvalidInput(format!(
                "{} does not support OnReadError.{}",
                layer.name(),
                on_error.name()
            )));
        }
        let _ = readonly;
        let path = self.try_config_path()?;
        // Active/root stores may record last-good copies whenever backup is requested. An
        // explicit-path store only records for the active home, and never on its strict
        // RAW+RAISE pre-write guard.
        let allow_backup = backup
            && if self.explicit_path.is_none() {
                true
            } else if layer == ConfigLayer::Raw && on_error == OnReadError::Raise {
                false
            } else {
                Self::is_active_home(&path)
            };
        match layer {
            ConfigLayer::Raw => self.read_raw(&path, on_error, backup, allow_backup),
            ConfigLayer::Effective => {
                let fail_closed = on_error == OnReadError::Raise;
                let raw = self.load_user_layer(&path, fail_closed, backup, allow_backup)?;
                Self::effective_from(raw)
            }
            ConfigLayer::Merged => {
                let fail_closed = on_error == OnReadError::Raise;
                let raw = self.load_user_layer(&path, fail_closed, backup, allow_backup)?;
                Self::merged_from(raw)
            }
        }
    }

    /// Uncached raw user `config.yaml` as written.
    pub fn read_unbuffered(&self) -> Result<Value, AppError> {
        let path = self.try_config_path()?;
        read_strict_mapping(&path)
    }

    fn read_raw(
        &self,
        path: &Path,
        on_error: OnReadError,
        backup: bool,
        allow_backup: bool,
    ) -> Result<Value, AppError> {
        match read_config_mapping(path, true) {
            Ok(Some(Value::Mapping(map))) => {
                let value = Value::Mapping(map);
                if backup {
                    self.record_good_raw(path, &value, allow_backup);
                }
                Ok(value)
            }
            Ok(Some(other)) => match on_error {
                OnReadError::Raise => Err(strict_non_mapping_error(path, &other)),
                OnReadError::Recover => {
                    let recovered = recover_raw(path);
                    if let Some(value) = &recovered {
                        self.remember_lkg(path, value, backup);
                    }
                    Ok(recovered.unwrap_or_else(empty_mapping))
                }
                OnReadError::Empty => Ok(empty_mapping()),
            },
            Ok(None) => Ok(empty_mapping()),
            Err(error) => match on_error {
                OnReadError::Raise => Err(error),
                OnReadError::Recover => {
                    let recovered = recover_raw(path);
                    if let Some(value) = &recovered {
                        self.remember_lkg(path, value, backup);
                    }
                    Ok(recovered.unwrap_or_else(empty_mapping))
                }
                OnReadError::Empty => Ok(empty_mapping()),
            },
        }
    }

    fn load_user_layer(
        &self,
        path: &Path,
        fail_closed: bool,
        backup: bool,
        allow_backup: bool,
    ) -> Result<Value, AppError> {
        match read_config_mapping(path, true) {
            Ok(Some(Value::Mapping(map))) => {
                let value = Value::Mapping(map);
                if backup {
                    self.record_good_raw(path, &value, allow_backup);
                }
                Ok(value)
            }
            Ok(Some(other)) => {
                if fail_closed {
                    Err(strict_non_mapping_error(path, &other))
                } else {
                    Ok(recover_raw(path).unwrap_or_else(empty_mapping))
                }
            }
            Ok(None) => Ok(empty_mapping()),
            Err(error) => {
                if fail_closed {
                    Err(error)
                } else {
                    Ok(recover_raw(path).unwrap_or_else(empty_mapping))
                }
            }
        }
    }

    fn remember_lkg(&self, path: &Path, value: &Value, backup: bool) {
        if !backup {
            return;
        }
        if let Ok(mut cache) = LAST_GOOD_RAW.lock() {
            cache.insert(path.to_path_buf(), value.clone());
        }
    }

    fn record_good_raw(&self, path: &Path, value: &Value, allow_backup: bool) {
        if allow_backup {
            self.remember_lkg(path, value, true);
            write_good_backup(path);
        }
    }

    fn effective_from(raw: Value) -> Result<Value, AppError> {
        let mut user = raw;
        if let Some(map) = user.as_mapping_mut() {
            if map.contains_key(Value::String("agent".into())) {
                let is_mapping = map
                    .get(Value::String("agent".into()))
                    .is_some_and(Value::is_mapping);
                if !is_mapping {
                    map.insert(
                        Value::String("agent".into()),
                        Value::Mapping(Mapping::new()),
                    );
                }
            }
        }
        expand_environment(&mut user)?;
        let mut merged = user;
        if let Some(mut managed) = load_managed_config()? {
            expand_environment(&mut managed)?;
            merge_values(&mut merged, managed);
        }
        Ok(normalize_root_model_keys(&merged))
    }

    fn merged_from(raw: Value) -> Result<Value, AppError> {
        let user = normalize_merged_user(raw);
        let mut config = default_config();
        merge_values(&mut config, user.clone());
        crate::moa::apply_user_moa_presets(&mut config, &user);
        if let Value::Mapping(map) = &mut config {
            for (key, value) in map.iter_mut() {
                if key.as_str() == Some("mcp_servers") {
                    continue;
                }
                expand_environment(value)?;
            }
        }
        if let Some(mut managed) = load_managed_config()? {
            expand_environment(&mut managed)?;
            merge_values(&mut config, managed);
        }
        Ok(canonicalize_config(&config))
    }

    /// Set one dotted key in `config.yaml`.
    pub fn set_key(&self, key: &str, value: Value) -> Result<(), AppError> {
        let mut sets = BTreeMap::new();
        sets.insert(key.to_owned(), value);
        self.patch_keys(Some(&sets), &[], None)
    }

    /// Remove one dotted key from `config.yaml`.
    pub fn unset_key(&self, key: &str) -> Result<(), AppError> {
        self.patch_keys(None, &[key.to_owned()], None)
    }

    /// Apply a batch of dotted-key sets and unsets as ONE atomic write.
    pub fn patch_keys(
        &self,
        set_keys: Option<&BTreeMap<String, Value>>,
        unset_keys: &[String],
        expected_version: Option<ConfigFileVersion>,
    ) -> Result<(), AppError> {
        let empty_sets = BTreeMap::new();
        let sets = set_keys.unwrap_or(&empty_sets);
        if sets.is_empty() && unset_keys.is_empty() {
            return Ok(());
        }
        validate_patch_keys(sets, unset_keys)?;
        for key in sets.keys() {
            if let Some(refusal) = managed_key_refusal(key, "set")? {
                return Err(AppError::Config(refusal));
            }
        }
        for key in unset_keys {
            if let Some(refusal) = managed_key_refusal(key, "unset")? {
                return Err(AppError::Config(refusal));
            }
        }
        let path = self.try_config_path()?;
        if let Some(expected) = expected_version {
            if self.cas_version() != Some(expected) {
                return Err(AppError::Config(
                    "config file changed since it was read (version conflict)".into(),
                ));
            }
        }
        if sets.is_empty() && !path.exists() {
            return Ok(());
        }
        let mut current = read_strict_mapping(&path)?;
        for (key, value) in sets {
            set_value(&mut current, key, value.clone())?;
        }
        for key in unset_keys {
            remove_value(&mut current, key)?;
        }
        atomic_write(&path, &current)?;
        self.evict_path(&path, true);
        Ok(())
    }

    /// Evict this store's path from every in-process config cache.
    pub fn invalidate(&self) {
        let path = self.config_path();
        self.evict_path(&path, false);
        if let Ok(mut cache) = LAST_GOOD_RAW.lock() {
            cache.remove(&path);
        }
    }

    /// Clear every in-process config cache across all homes.
    pub fn clear_all_caches() {
        if let Ok(mut cache) = LAST_GOOD_RAW.lock() {
            cache.clear();
        }
    }

    fn evict_path(&self, path: &Path, keep_lkg: bool) {
        if !keep_lkg {
            if let Ok(mut cache) = LAST_GOOD_RAW.lock() {
                cache.remove(path);
            }
        }
    }
}

fn empty_mapping() -> Value {
    Value::Mapping(Mapping::new())
}

fn normalize_merged_user(raw: Value) -> Value {
    let mut user = raw;
    let Some(map) = user.as_mapping_mut() else {
        return user;
    };
    let has_agent = map.contains_key(Value::String("agent".into()));
    let has_root_turns = map.contains_key(Value::String("max_turns".into()));
    if has_agent || has_root_turns {
        let mut agent = map
            .get(Value::String("agent".into()))
            .and_then(Value::as_mapping)
            .cloned()
            .unwrap_or_default();
        if let Some(root_turns) = map.remove(Value::String("max_turns".into())) {
            let missing = agent
                .get(Value::String("max_turns".into()))
                .is_none_or(Value::is_null);
            if missing {
                agent.insert(Value::String("max_turns".into()), root_turns);
            }
        }
        map.insert(Value::String("agent".into()), Value::Mapping(agent));
    }
    user
}

/// Read and parse `path`; `Ok(None)` means absent/empty.
fn read_config_mapping(path: &Path, strict: bool) -> Result<Option<Value>, AppError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            if strict {
                return Err(refuse_access(path, &error));
            }
            return Err(AppError::Io(error));
        }
    };
    if metadata.is_dir() {
        let error = std::io::Error::new(std::io::ErrorKind::InvalidInput, "path is a directory");
        return Err(if strict {
            refuse_access(path, &error)
        } else {
            AppError::Io(error)
        });
    }
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) => {
            return Err(if strict {
                refuse_read(path, &error)
            } else {
                AppError::Io(error)
            });
        }
    };
    if text.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = match serde_yaml::from_str(&text) {
        Ok(value) => value,
        Err(error) => {
            return Err(if strict {
                refuse_format(path, &error.to_string())
            } else {
                AppError::Config(format!("{}: {error}", path.display()))
            });
        }
    };
    if value.is_null() {
        return Ok(None);
    }
    Ok(Some(value))
}

fn display_hermes_home() -> String {
    let home = crate::home::profile_home_env()
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .or_else(|| {
                    if cfg!(windows) {
                        std::env::var_os("USERPROFILE")
                    } else {
                        None
                    }
                })
                .map(PathBuf::from)
                .map(|home| crate::home::default_profile_root(&home, cfg!(windows)))
        })
        .unwrap_or_default();
    if let Some(user_home) = std::env::var_os("HOME").map(PathBuf::from) {
        if let Ok(rest) = home.strip_prefix(&user_home) {
            return format!("~/{}", rest.display());
        }
    }
    home.display().to_string()
}

fn refuse_access(path: &Path, error: &std::io::Error) -> AppError {
    AppError::Config(format!(
        "Your settings file ({}) cannot be accessed, so this change was not saved. Fix the file permissions or move it aside first. Details: {error}",
        path.display()
    ))
}

fn refuse_read(path: &Path, error: &std::io::Error) -> AppError {
    AppError::Config(format!(
        "Your settings file ({}) cannot be read, so this change was not saved. Fix the file permissions or move it aside first. Details: {error}",
        path.display()
    ))
}

fn refuse_format(path: &Path, error: &str) -> AppError {
    AppError::Config(format!(
        "Your settings file ({}) has a formatting error, so this change was not saved. Fix it with `hermes config edit` and check with `hermes config check`, or copy the newest good file from {}/backups/config/ over config.yaml. Details: {error}",
        path.display(),
        display_hermes_home()
    ))
}

fn strict_non_mapping_error(path: &Path, value: &Value) -> AppError {
    let type_name = match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Sequence(_) => "list",
        Value::Mapping(_) => "dict",
        Value::Tagged(tagged) => match &tagged.value {
            Value::Sequence(_) => "list",
            Value::Mapping(_) => "dict",
            _ => "object",
        },
    };
    AppError::Config(format!(
        "Your settings file ({}) must start with settings names, but its top level is a {type_name}, so this change was not saved. Fix it with `hermes config edit` and check with `hermes config check`, or copy the newest good file from {}/backups/config/ over config.yaml. Details: top-level YAML must be a mapping, got {type_name}",
        path.display(),
        display_hermes_home()
    ))
}

fn read_strict_mapping(path: &Path) -> Result<Value, AppError> {
    match read_config_mapping(path, true)? {
        None => Ok(empty_mapping()),
        Some(value) if value.is_mapping() => Ok(value),
        Some(other) => Err(strict_non_mapping_error(path, &other)),
    }
}

fn recover_raw(path: &Path) -> Option<Value> {
    let cached = LAST_GOOD_RAW
        .lock()
        .ok()
        .and_then(|cache| cache.get(path).cloned());
    if cached.is_some() {
        return cached;
    }
    load_newest_good_backup(path)
}

fn config_backups_dir(path: &Path) -> PathBuf {
    path.parent()
        .map(Path::to_path_buf)
        .unwrap_or_default()
        .join("backups")
        .join("config")
}

fn list_config_backups(path: &Path, reason: Option<&str>) -> Vec<PathBuf> {
    let root = config_backups_dir(path);
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let path_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "config.yaml".to_owned());
    let prefix = match reason {
        Some(reason) => format!("{path_name}.{reason}."),
        None => format!("{path_name}."),
    };
    let mut names: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|entry| {
            entry.is_file()
                && entry
                    .file_name()
                    .map(|name| name.to_string_lossy().starts_with(&prefix))
                    .unwrap_or(false)
        })
        .collect();
    names.sort_by(|left, right| right.file_name().cmp(&left.file_name()));
    names
}

fn write_good_backup(path: &Path) {
    let bytes = match std::fs::read(path) {
        Ok(bytes) if !bytes.is_empty() => bytes,
        _ => return,
    };
    let root = config_backups_dir(path);
    if std::fs::create_dir_all(&root).is_err() {
        return;
    }
    let existing = list_config_backups(path, Some("good"));
    if let Some(newest) = existing.first() {
        if std::fs::read(newest).ok().as_deref() == Some(bytes.as_slice()) {
            return;
        }
    }
    let stamp = Local::now().format("%Y%m%d-%H%M%S");
    let file_name = format!(
        "{}.good.{}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "config.yaml".to_owned()),
        stamp
    );
    let dest = root.join(file_name);
    if dest.exists() || dest.is_symlink() {
        return;
    }
    if std::fs::write(&dest, &bytes).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600));
    }
    let mut keep = existing;
    keep.insert(0, dest);
    for stale in keep.iter().skip(DEFAULT_KEEP) {
        let _ = std::fs::remove_file(stale);
    }
}

fn load_newest_good_backup(path: &Path) -> Option<Value> {
    let newest = list_config_backups(path, Some("good")).into_iter().next()?;
    let text = std::fs::read_to_string(newest).ok()?;
    let value: Value = serde_yaml::from_str(&text).ok()?;
    value.is_mapping().then_some(value)
}

// Re-export constant for callers that stamp after migration writes.
pub const CONFIG_VERSION_KEY_NAME: &str = CONFIG_VERSION_KEY;

// Keep imports used by tests / parity bridges.
#[allow(dead_code)]
fn _touch_helpers() {
    let _ = config::CONFIG_VERSION;
}
