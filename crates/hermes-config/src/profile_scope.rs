//! Profile-scoped home resolution for the Rust Hermes port.
//!
//! This module intentionally resolves paths from typed inputs and never mutates
//! the process environment. The precedence is an explicit override, the
//! `HERMES_HOME` value captured at construction time, then the platform default.

use std::{
    env,
    error::Error,
    fmt,
    path::{Component, Path, PathBuf},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileScopeError {
    EmptyHome,
    InvalidProfileName(String),
    InvalidRelativePath(PathBuf),
}

impl fmt::Display for ProfileScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyHome => write!(formatter, "Hermes home must not be empty"),
            Self::InvalidProfileName(name) => {
                write!(formatter, "invalid profile name {name:?}")
            }
            Self::InvalidRelativePath(path) => {
                write!(
                    formatter,
                    "profile path must be relative and traversal-free: {}",
                    path.display()
                )
            }
        }
    }
}

impl Error for ProfileScopeError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeResolver {
    explicit_override: Option<PathBuf>,
    environment_home: Option<PathBuf>,
    platform_default: PathBuf,
}

impl HomeResolver {
    /// Capture the process inputs without changing them.
    pub fn new(explicit_override: Option<PathBuf>) -> Self {
        let environment_home = env::var_os("HERMES_HOME")
            .filter(|value| !value.to_string_lossy().trim().is_empty())
            .map(PathBuf::from);
        Self::from_sources(explicit_override, environment_home, platform_default())
    }

    /// Construct a resolver from explicit sources, which keeps tests and callers
    /// from needing to mutate global process state.
    pub fn from_sources(
        explicit_override: Option<PathBuf>,
        environment_home: Option<PathBuf>,
        platform_default: PathBuf,
    ) -> Self {
        Self {
            explicit_override: non_empty_path(explicit_override),
            environment_home: non_empty_path(environment_home),
            platform_default,
        }
    }

    pub fn resolve(&self) -> PathBuf {
        self.explicit_override
            .clone()
            .or_else(|| self.environment_home.clone())
            .unwrap_or_else(|| self.platform_default.clone())
    }

    pub fn explicit_override(&self) -> Option<&Path> {
        self.explicit_override.as_deref()
    }

    pub fn environment_home(&self) -> Option<&Path> {
        self.environment_home.as_deref()
    }

    pub fn platform_default(&self) -> &Path {
        &self.platform_default
    }

    pub fn resolve_scope(
        &self,
        profile: impl AsRef<str>,
    ) -> Result<ProfileScope, ProfileScopeError> {
        ProfileScope::new(self.resolve(), profile)
    }

    pub fn scope(&self, profile: impl AsRef<str>) -> Result<ProfileScope, ProfileScopeError> {
        self.resolve_scope(profile)
    }
}

fn non_empty_path(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|candidate| !candidate.as_os_str().is_empty())
}

fn platform_default() -> PathBuf {
    #[cfg(windows)]
    {
        let base = env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .map(PathBuf::from)
                    .map(|home| home.join("AppData").join("Local"))
            })
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("hermes")
    }

    #[cfg(not(windows))]
    {
        env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".hermes")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileScope {
    home: PathBuf,
    profile: String,
}

impl ProfileScope {
    pub fn new(
        home: impl AsRef<Path>,
        profile: impl AsRef<str>,
    ) -> Result<Self, ProfileScopeError> {
        let home = home.as_ref().to_path_buf();
        if home.as_os_str().is_empty() {
            return Err(ProfileScopeError::EmptyHome);
        }

        let profile = profile.as_ref().to_owned();
        validate_profile_name(&profile)?;
        Ok(Self { home, profile })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn profile(&self) -> &str {
        &self.profile
    }

    pub fn profile_name(&self) -> &str {
        self.profile()
    }

    /// The default profile keeps the historical `<HERMES_HOME>` location;
    /// named profiles live under `<HERMES_HOME>/profiles/<name>`.
    pub fn profile_dir(&self) -> PathBuf {
        if self.profile == "default" {
            self.home.clone()
        } else {
            self.home.join("profiles").join(&self.profile)
        }
    }

    pub fn config_path(&self) -> PathBuf {
        self.profile_dir().join("config.yaml")
    }

    pub fn session_store_path(&self) -> PathBuf {
        self.profile_dir().join("sessions.jsonl")
    }

    /// Join a caller-supplied relative path only after rejecting absolute paths,
    /// parent traversal, current-directory components, and cross-platform '\\'.
    pub fn scoped_path(&self, relative: impl AsRef<Path>) -> Result<PathBuf, ProfileScopeError> {
        let relative = relative.as_ref();
        let text = relative.to_string_lossy();
        if text.is_empty() || text.contains('\\') {
            return Err(ProfileScopeError::InvalidRelativePath(
                relative.to_path_buf(),
            ));
        }

        let mut saw_component = false;
        for component in relative.components() {
            match component {
                Component::Normal(_) => saw_component = true,
                Component::Prefix(_)
                | Component::RootDir
                | Component::ParentDir
                | Component::CurDir => {
                    return Err(ProfileScopeError::InvalidRelativePath(
                        relative.to_path_buf(),
                    ));
                }
            }
        }
        if !saw_component {
            return Err(ProfileScopeError::InvalidRelativePath(
                relative.to_path_buf(),
            ));
        }
        Ok(self.profile_dir().join(relative))
    }
}

fn validate_profile_name(profile: &str) -> Result<(), ProfileScopeError> {
    let valid = !profile.is_empty()
        && profile != "."
        && profile != ".."
        && profile == profile.trim()
        && profile.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '-' | '_' | '.')
        });
    if valid {
        Ok(())
    } else {
        Err(ProfileScopeError::InvalidProfileName(profile.to_owned()))
    }
}
