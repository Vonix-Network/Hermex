use crate::error::AppError;
use crate::home::ProfileHome;
use serde_yaml::{Mapping, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

pub fn default_config() -> Value {
    serde_yaml::from_str(
        "model: ''\nproviders: {}\nfallback_providers: []\ntoolsets:\n  - hermes-cli\ndatabase:\n  journal_mode: wal\nagent:\n  max_turns: null\n",
    )
    .expect("built-in configuration is valid")
}

pub fn load(home: &ProfileHome, ignore_user: bool) -> Result<Value, AppError> {
    let mut config = load_unexpanded(home, ignore_user)?;
    // MCP declarations keep `${VAR}` references unresolved: validating or
    // expanding them here would read credentials before an explicit activation.
    // Every other configuration subtree retains the existing expansion behavior.
    if let Value::Mapping(map) = &mut config {
        for (key, value) in map.iter_mut() {
            if key.as_str() == Some("mcp_servers") {
                continue;
            }
            expand_environment(value)?;
        }
    }
    Ok(config)
}

/// Load the merged configuration without resolving `${VAR}` references.
/// This is the read path for declarative manifests that must preserve
/// environment references instead of resolving or validating them.
pub fn load_unexpanded(home: &ProfileHome, ignore_user: bool) -> Result<Value, AppError> {
    let mut config = default_config();
    if !ignore_user && home.config_path().exists() {
        let text = fs::read_to_string(home.config_path())?;
        let user: Value = serde_yaml::from_str(&text).map_err(|error| {
            AppError::Config(format!("{}: {error}", home.config_path().display()))
        })?;
        if !user.is_mapping() {
            return Err(AppError::Config("config root must be a mapping".into()));
        }
        merge(&mut config, user);
    }
    Ok(config)
}

pub fn get<'a>(config: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = config;
    for part in split_key(key)? {
        current = current.as_mapping()?.get(Value::String(part.to_owned()))?;
    }
    Some(current)
}

pub fn set(home: &ProfileHome, key: &str, raw_value: &str) -> Result<Value, AppError> {
    let mut current: Value = if home.config_path().exists() {
        let text = fs::read_to_string(home.config_path())?;
        serde_yaml::from_str(&text).map_err(|error| {
            AppError::Config(format!("{}: {error}", home.config_path().display()))
        })?
    } else {
        Value::Mapping(Mapping::new())
    };
    if !current.is_mapping() {
        return Err(AppError::Config("config root must be a mapping".into()));
    }
    let value: Value = serde_yaml::from_str(raw_value)
        .map_err(|error| AppError::InvalidInput(format!("invalid YAML scalar/value: {error}")))?;
    set_value(&mut current, key, value)?;
    atomic_write(&home.config_path(), &current)?;
    Ok(current)
}

pub fn unset(home: &ProfileHome, key: &str) -> Result<bool, AppError> {
    if !home.config_path().exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(home.config_path())?;
    let mut current: Value = serde_yaml::from_str(&text)
        .map_err(|error| AppError::Config(format!("{}: {error}", home.config_path().display())))?;
    let removed = remove_value(&mut current, key)?;
    if removed {
        atomic_write(&home.config_path(), &current)?;
    }
    Ok(removed)
}

pub fn atomic_write(path: &Path, value: &Value) -> Result<(), AppError> {
    let parent = path.parent().ok_or_else(|| {
        AppError::Config(format!("config path has no parent: {}", path.display()))
    })?;
    fs::create_dir_all(parent)?;
    let temp = parent.join(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let bytes = serde_yaml::to_string(value)
        .map_err(|error| AppError::Config(format!("cannot serialize config: {error}")))?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&temp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let result = (|| {
        file.write_all(bytes.as_bytes())?;
        file.sync_all()?;
        fs::rename(&temp, path)?;
        Ok::<(), std::io::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(AppError::Io)
}

pub fn scalar_text(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(value) => value.to_string(),
        Value::Number(value) => value.to_string(),
        Value::String(value) => value.clone(),
        other => serde_yaml::to_string(other)
            .unwrap_or_else(|_| "null\n".into())
            .trim_end()
            .into(),
    }
}

fn merge(base: &mut Value, overlay: Value) {
    if let Value::Mapping(overlay_map) = overlay {
        if let Some(base_map) = base.as_mapping_mut() {
            for (key, value) in overlay_map {
                if let Some(existing) = base_map.get_mut(&key) {
                    merge(existing, value);
                } else {
                    base_map.insert(key, value);
                }
            }
            return;
        }
        *base = Value::Mapping(overlay_map);
        return;
    }
    *base = overlay;
}

fn split_key(key: &str) -> Option<Vec<&str>> {
    let parts: Vec<_> = key.split('.').filter(|part| !part.is_empty()).collect();
    (!parts.is_empty()).then_some(parts)
}

fn set_value(root: &mut Value, key: &str, value: Value) -> Result<(), AppError> {
    let parts = split_key(key)
        .ok_or_else(|| AppError::InvalidInput("configuration key is empty".into()))?;
    let mut current = root
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("config root must be a mapping".into()))?;
    for part in &parts[..parts.len() - 1] {
        let child = current
            .entry(Value::String((*part).into()))
            .or_insert_with(|| Value::Mapping(Mapping::new()));
        if !child.is_mapping() {
            *child = Value::Mapping(Mapping::new());
        }
        current = child.as_mapping_mut().ok_or_else(|| {
            AppError::Config(format!("configuration path {key:?} crosses a scalar"))
        })?;
    }
    current.insert(Value::String(parts[parts.len() - 1].into()), value);
    Ok(())
}

fn remove_value(root: &mut Value, key: &str) -> Result<bool, AppError> {
    let parts = split_key(key)
        .ok_or_else(|| AppError::InvalidInput("configuration key is empty".into()))?;
    let mut current = root
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("config root must be a mapping".into()))?;
    for part in &parts[..parts.len() - 1] {
        let Some(child) = current.get_mut(Value::String((*part).into())) else {
            return Ok(false);
        };
        let Some(map) = child.as_mapping_mut() else {
            return Ok(false);
        };
        current = map;
    }
    Ok(current
        .remove(Value::String(parts[parts.len() - 1].into()))
        .is_some())
}

fn expand_environment(value: &mut Value) -> Result<(), AppError> {
    match value {
        Value::String(text) => {
            let mut output = String::with_capacity(text.len());
            let mut rest = text.as_str();
            while let Some(start) = rest.find("${") {
                output.push_str(&rest[..start]);
                let after = &rest[start + 2..];
                let Some(end) = after.find('}') else {
                    return Err(AppError::Config(format!(
                        "unterminated environment reference in {text:?}"
                    )));
                };
                let name = &after[..end];
                let value = std::env::var(name).map_err(|_| {
                    AppError::Config(format!("environment variable {name:?} is not set"))
                })?;
                output.push_str(&value);
                rest = &after[end + 1..];
            }
            output.push_str(rest);
            *text = output;
        }
        Value::Sequence(items) => {
            for item in items {
                expand_environment(item)?;
            }
        }
        Value::Mapping(map) => {
            for item in map.values_mut() {
                expand_environment(item)?;
            }
        }
        _ => {}
    }
    Ok(())
}
