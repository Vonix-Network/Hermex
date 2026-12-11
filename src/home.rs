use crate::error::AppError;
use std::env;
use std::path::{Path, PathBuf};

const PROFILE_REST: &str = "abcdefghijklmnopqrstuvwxyz0123456789_-";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileHome {
    pub root: PathBuf,
    pub home: PathBuf,
    pub name: String,
}

impl ProfileHome {
    pub fn resolve(requested: Option<&str>) -> Result<Self, AppError> {
        Self::resolve_from(requested, env::var_os("HERMES_HOME"), env::var_os("HOME"))
    }

    pub fn resolve_from(
        requested: Option<&str>,
        hermes_home: Option<std::ffi::OsString>,
        user_home: Option<std::ffi::OsString>,
    ) -> Result<Self, AppError> {
        let configured = hermes_home.map(PathBuf::from);
        let has_configured_home = configured.is_some();
        let base_home = match configured.clone() {
            Some(path) => path,
            None => user_home
                .map(PathBuf::from)
                .ok_or_else(|| AppError::InvalidInput("HERMES_HOME or HOME is required".into()))?
                .join(".hermes"),
        };
        let root = if base_home
            .parent()
            .is_some_and(|parent| parent.ends_with("profiles"))
        {
            base_home
                .parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| base_home.clone())
        } else {
            base_home.clone()
        };

        let selected = match requested {
            Some(name) => name.to_owned(),
            None if !has_configured_home => {
                sticky_profile(&root)?.unwrap_or_else(|| "default".into())
            }
            None if base_home
                .parent()
                .is_some_and(|parent| parent.ends_with("profiles")) =>
            {
                base_home
                    .file_name()
                    .and_then(|value| value.to_str())
                    .unwrap_or("default")
                    .to_owned()
            }
            None => sticky_profile(&root)?.unwrap_or_else(|| "default".into()),
        };
        validate_profile_name(&selected)?;
        let home = if selected == "default" {
            root.clone()
        } else {
            root.join("profiles").join(&selected)
        };
        Ok(Self {
            root,
            home,
            name: selected,
        })
    }

    pub fn ensure(&self) -> Result<(), AppError> {
        std::fs::create_dir_all(&self.home)?;
        std::fs::create_dir_all(self.home.join("sessions"))?;
        Ok(())
    }

    pub fn config_path(&self) -> PathBuf {
        self.home.join("config.yaml")
    }

    pub fn env_path(&self) -> PathBuf {
        self.home.join(".env")
    }

    pub fn state_path(&self) -> PathBuf {
        self.home.join("state.db")
    }
}

pub fn validate_profile_name(name: &str) -> Result<(), AppError> {
    if name == "default" {
        return Ok(());
    }
    let valid_length = (1..=64).contains(&name.len());
    let valid_start = name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || name.as_bytes().first().is_some_and(u8::is_ascii_digit);
    let valid_chars = name
        .chars()
        .all(|character| PROFILE_REST.contains(character));
    if !valid_length || !valid_start || !valid_chars || name.starts_with('.') {
        return Err(AppError::InvalidInput(format!(
            "invalid profile name {name:?}; use 1-64 lowercase letters, digits, '_' or '-'"
        )));
    }
    if matches!(name, "hermes" | "test" | "tmp" | "root" | "sudo") {
        return Err(AppError::InvalidInput(format!(
            "reserved profile name {name:?}"
        )));
    }
    Ok(())
}

fn sticky_profile(root: &Path) -> Result<Option<String>, AppError> {
    let path = root.join("active_profile");
    match std::fs::read_to_string(path) {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                validate_profile_name(value)?;
                Ok(Some(value.to_owned()))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}
