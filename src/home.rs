use crate::error::AppError;
use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const PROFILE_REST: &str = "abcdefghijklmnopqrstuvwxyz0123456789_-";

/// Canonical profile id, as the oracle's `normalize_profile_name`: title-cased labels arrive
/// from dashboards and tools, and `default` matches case-insensitively. The on-disk directory
/// name is always lowercase.
pub fn normalize_profile_name(name: &str) -> Result<String, AppError> {
    let stripped = name.trim();
    if stripped.is_empty() {
        return Err(AppError::InvalidInput(
            "profile name cannot be empty".to_owned(),
        ));
    }
    if stripped.eq_ignore_ascii_case("default") {
        return Ok("default".to_owned());
    }
    Ok(stripped.to_ascii_lowercase())
}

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
            Some(name) => normalize_profile_name(name)?,
            None if !has_configured_home => {
                sticky_profile(&root)?.unwrap_or_else(|| "default".into())
            }
            None if base_home
                .parent()
                .is_some_and(|parent| parent.ends_with("profiles")) =>
            {
                normalize_profile_name(
                    base_home
                        .file_name()
                        .and_then(|value| value.to_str())
                        .unwrap_or("default"),
                )?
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
        ensure_private_tree(&self.root, None)?;
        ensure_private_tree(&self.home, Some(&self.root))?;
        ensure_private_tree(&self.home.join("sessions"), Some(&self.root))?;
        Ok(())
    }

    pub fn is_default(&self) -> bool {
        self.name == "default"
    }

    /// The profile home named *name* under this root. Does not create or validate existence.
    pub fn for_name(&self, name: &str) -> Result<Self, AppError> {
        let name = normalize_profile_name(name)?;
        validate_profile_name(&name)?;
        Ok(Self {
            root: self.root.clone(),
            home: if name == "default" {
                self.root.clone()
            } else {
                self.root.join("profiles").join(&name)
            },
            name,
        })
    }

    /// The sticky active-profile marker (`root/active_profile`), normalized and validated.
    pub fn active_profile(&self) -> Result<Option<String>, AppError> {
        sticky_profile(&self.root)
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

#[cfg(unix)]
fn effective_uid() -> Result<u32, AppError> {
    #[cfg(target_os = "linux")]
    {
        let status = std::fs::read_to_string("/proc/self/status")?;
        let line = status
            .lines()
            .find(|line| line.starts_with("Uid:"))
            .ok_or_else(|| AppError::InvalidInput("effective UID is unavailable".to_owned()))?;
        line.split_whitespace()
            .nth(2)
            .and_then(|value| value.parse().ok())
            .ok_or_else(|| AppError::InvalidInput("effective UID is unavailable".to_owned()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let output = std::process::Command::new("id").arg("-u").output()?;
        if !output.status.success() {
            return Err(AppError::InvalidInput(
                "effective UID is unavailable".to_owned(),
            ));
        }
        String::from_utf8_lossy(&output.stdout)
            .trim()
            .parse()
            .map_err(|_| AppError::InvalidInput("effective UID is unavailable".to_owned()))
    }
}

#[cfg(unix)]
pub(crate) fn ensure_private_tree(
    path: &Path,
    protected_root: Option<&Path>,
) -> Result<(), AppError> {
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let uid = effective_uid()?;
    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if current.as_os_str().is_empty() || current == Path::new("/") {
            continue;
        }
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                let protected =
                    current == path || protected_root.is_some_and(|root| current.starts_with(root));
                if !metadata.is_dir()
                    || (protected && (metadata.uid() != uid || metadata.mode() & 0o077 != 0))
                {
                    return Err(AppError::InvalidInput(format!(
                        "profile path component is not a private owned directory: {}",
                        current.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                let metadata = fs::symlink_metadata(&current)?;
                if !metadata.is_dir() || metadata.uid() != uid {
                    return Err(AppError::InvalidInput(format!(
                        "profile path component changed during creation: {}",
                        current.display()
                    )));
                }
                fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                let metadata = fs::symlink_metadata(&current)?;
                if metadata.mode() & 0o077 != 0 {
                    return Err(AppError::InvalidInput(format!(
                        "profile path component is not private: {}",
                        current.display()
                    )));
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn ensure_private_tree(_path: &Path, _protected_root: Option<&Path>) -> Result<(), AppError> {
    Err(AppError::InvalidInput(
        "private profile-home enforcement is unavailable on this platform; Windows named pipes and gateway runtime are unsupported in this candidate".to_owned(),
    ))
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
    match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            return Err(AppError::InvalidInput(
                "active profile marker cannot be a symlink".to_owned(),
            ))
        }
        Ok(metadata) if !metadata.is_file() => {
            return Err(AppError::InvalidInput(
                "active profile marker is not a regular file".to_owned(),
            ))
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    match std::fs::read_to_string(path) {
        Ok(value) => {
            let value = value.trim();
            if value.is_empty() {
                Ok(None)
            } else {
                let name = normalize_profile_name(value)?;
                validate_profile_name(&name)?;
                Ok(Some(name))
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

static ACTIVE_MARKER_TEMP: AtomicU64 = AtomicU64::new(0);

/// Set the sticky active profile. `default` removes the marker, exactly like the oracle's
/// `set_active_profile`; the marker is written atomically at 0600 and may never be a symlink.
pub fn set_active_profile(root: &Path, name: &str) -> Result<String, AppError> {
    let name = normalize_profile_name(name)?;
    validate_profile_name(&name)?;
    let marker = root.join("active_profile");
    match std::fs::symlink_metadata(&marker) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(AppError::InvalidInput(
                "active profile marker is not a regular file".to_owned(),
            ))
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    if name == "default" {
        match std::fs::remove_file(&marker) {
            Ok(()) => return Ok(name),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(name),
            Err(error) => return Err(error.into()),
        }
    }
    ensure_private_tree(root, Some(root))?;
    let sequence = ACTIVE_MARKER_TEMP.fetch_add(1, Ordering::Relaxed);
    let temp = root.join(format!(
        ".active_profile.tmp-{}-{sequence}",
        std::process::id()
    ));
    let result = (|| -> Result<(), AppError> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        file.write_all(format!("{name}\n").as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&temp, &marker)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result?;
    Ok(name)
}
