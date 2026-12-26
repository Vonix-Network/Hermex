use crate::error::AppError;
use std::env;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

const PROFILE_REST: &str = "abcdefghijklmnopqrstuvwxyz0123456789_-";

/// Canonical on-disk profile directory name under the user's home when no home override is set.
/// Hermex uses `.hermex` on every platform so it never collides with a Hermes `.hermes` install.
/// Legacy Unix `~/.hermes` directories are still detected and used with a migration notice.
pub const fn default_profile_dir_name(_windows: bool) -> &'static str {
    ".hermex"
}

/// Default profile root under `user_home` when `HERMES_HOME` is unset.
pub fn default_profile_root(user_home: &Path, windows: bool) -> PathBuf {
    user_home.join(default_profile_dir_name(windows))
}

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

/// Resolve the profile-home environment override for Hermex.
///
/// `HERMEX_HOME` always wins. On Windows, Hermes' `HERMES_HOME` is deliberately ignored so a
/// normal Hermes installation's globally-set `HERMES_HOME` cannot redirect Hermex into the real
/// `.hermes` profile; Hermex defaults to `%USERPROFILE%\\.hermex`. On Unix, `HERMES_HOME`
/// remains a fallback for oracle parity/tests.
pub fn profile_home_env_from(
    hermex_home: Option<std::ffi::OsString>,
    hermes_home: Option<std::ffi::OsString>,
    windows: bool,
) -> Option<std::ffi::OsString> {
    if let Some(value) = hermex_home.filter(|value| !value.is_empty()) {
        return Some(value);
    }
    if windows {
        return None;
    }
    hermes_home.filter(|value| !value.is_empty())
}

/// Process-environment profile override honoring `HERMEX_HOME` (D16/D18).
pub fn profile_home_env() -> Option<std::ffi::OsString> {
    profile_home_env_from(
        env::var_os("HERMEX_HOME"),
        env::var_os("HERMES_HOME"),
        cfg!(windows),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileHome {
    pub root: PathBuf,
    pub home: PathBuf,
    pub name: String,
}

static LEGACY_HOME_WARNED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

fn warn_legacy_home_once(message: &str) {
    if !LEGACY_HOME_WARNED.swap(true, std::sync::atomic::Ordering::Relaxed) {
        eprintln!("Hermex: {message}");
    }
}

impl ProfileHome {
    pub fn resolve(requested: Option<&str>) -> Result<Self, AppError> {
        let user_home = env::var_os("HOME").or_else(|| {
            if cfg!(windows) {
                env::var_os("USERPROFILE")
            } else {
                None
            }
        });
        let override_home = profile_home_env();
        if !cfg!(windows) {
            if override_home.is_none() {
                if let Some(base) = user_home.as_deref().map(Path::new) {
                    let legacy = base.join(".hermes");
                    let canonical = base.join(".hermex");
                    if !canonical.exists() && legacy.is_dir() {
                        warn_legacy_home_once(
                            "using legacy Hermes home ~/.hermes because ~/.hermex does not exist; \
                             run `hermex home migrate` to copy config, skills, and sessions",
                        );
                        return Self::resolve_from(
                            requested,
                            Some(legacy.into_os_string()),
                            user_home,
                        );
                    }
                }
            } else if env::var_os("HERMEX_HOME").is_none_or(|value| value.is_empty())
                && env::var_os("HERMES_HOME").is_some_and(|value| !value.is_empty())
            {
                warn_legacy_home_once(
                    "HERMES_HOME is deprecated; set HERMEX_HOME instead (accepted as a fallback)",
                );
            }
        }
        Self::resolve_from(requested, override_home, user_home)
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
            None => default_profile_root(
                &user_home.map(PathBuf::from).ok_or_else(|| {
                    AppError::InvalidInput("HERMES_HOME or HOME is required".into())
                })?,
                cfg!(windows),
            ),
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
        // Best-effort bundled-skills seeding: copies missing skills only and preserves
        // user-edited skills; never fails profile setup.
        let _ = crate::bundled_skills::seed_profile_skills(self);
        // Seed the default Zeryn Agents identity when the profile has no SOUL.md yet;
        // an existing user-authored SOUL.md is never overwritten.
        let _ = crate::bundled_skills::seed_default_soul(self);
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

    /// Profile `SOUL.md` path (identity block loaded into the system prompt).
    pub fn soul_file(&self) -> PathBuf {
        self.home.join("SOUL.md")
    }

    /// Profile `skills/` root (seeded bundled skills and user-authored skills).
    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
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

#[cfg(windows)]
fn windows_user_name() -> Option<String> {
    env::var("USERNAME")
        .ok()
        .or_else(|| env::var("USER").ok())
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

/// Best-effort owner-only ACL on a Windows profile directory: disable inheritance and grant the
/// current user full control recursively. Missing `icacls` or a failed invocation is ignored so
/// profile creation still succeeds on constrained hosts.
#[cfg(windows)]
fn restrict_windows_acl(path: &Path) {
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::sync::{Mutex, OnceLock};

    // Only restrict each protected root once per process; later subpaths under an already
    // restricted root inherit the ACL. `CREATE_NO_WINDOW` stops icacls from flashing a console
    // window on every launch (the console host would otherwise create visible terminal windows).
    static RESTRICTED: OnceLock<Mutex<Vec<PathBuf>>> = OnceLock::new();
    let restricted = RESTRICTED.get_or_init(|| Mutex::new(Vec::new()));
    {
        let mut guard = match restricted.lock() {
            Ok(guard) => guard,
            Err(_) => return,
        };
        if guard.iter().any(|root| path.starts_with(root)) {
            return;
        }
        guard.push(path.to_path_buf());
    }
    let Some(user) = windows_user_name() else {
        return;
    };
    let dir_grant = format!("{user}:(OI)(CI)F");
    let _ = Command::new("icacls")
        .arg(path)
        .arg("/inheritance:r")
        .arg("/grant:r")
        .arg(dir_grant)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status();
    // `/inheritance:r /T` strips inherited ACEs from files and leaves them with empty DACLs;
    // constrain inheritance on the root directory only, then add an explicit owner grant for all
    // existing descendants (inheritance covers new files created later).
    let file_grant = format!("{user}:F");
    let _ = Command::new("icacls")
        .arg(path)
        .arg("/grant")
        .arg(file_grant)
        .arg("/T")
        .arg("/Q")
        .arg("/C")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000)
        .status();
}

#[cfg(not(unix))]
pub(crate) fn ensure_private_tree(
    path: &Path,
    protected_root: Option<&Path>,
) -> Result<(), AppError> {
    use std::fs;

    let mut current = PathBuf::new();
    for component in path.components() {
        current.push(component);
        if current.as_os_str().is_empty() || current.parent().is_none() {
            continue;
        }
        let protected =
            current == path || protected_root.is_some_and(|root| current.starts_with(root));
        match fs::symlink_metadata(&current) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(AppError::InvalidInput(format!(
                        "profile path component is not a private directory: {}",
                        current.display()
                    )));
                }
                #[cfg(windows)]
                if protected {
                    restrict_windows_acl(&current);
                }
                #[cfg(not(windows))]
                let _ = protected;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(&current)?;
                let metadata = fs::symlink_metadata(&current)?;
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return Err(AppError::InvalidInput(format!(
                        "profile path component changed during creation: {}",
                        current.display()
                    )));
                }
                #[cfg(windows)]
                restrict_windows_acl(&current);
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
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

// ---- HomeLayout (#151791 Step 10) ---------------------------------------

pub const REQUIRED_SUBDIRS: &[&str] = &[
    "cron",
    "sessions",
    "logs",
    "logs/curator",
    "memories",
    "pairing",
    "hooks",
    "image_cache",
    "audio_cache",
    "skills",
];

pub const MANAGED_REQUIRED_SUBDIRS: &[&str] = &["cron", "sessions", "logs", "memories"];

pub const CACHE_DIR_PAIRS: &[(&str, &str, &str)] = &[
    ("images", "cache/images", "image_cache"),
    ("audio", "cache/audio", "audio_cache"),
    ("videos", "cache/videos", "video_cache"),
    ("documents", "cache/documents", "document_cache"),
    ("screenshots", "cache/screenshots", "browser_screenshots"),
    ("web", "cache/web", "web_cache"),
    ("exec", "cache/exec", "exec_spill"),
    ("delegation", "cache/delegation", "delegation_cache"),
    ("piper_voices", "cache/piper-voices", "piper_voices_cache"),
];

pub const PLATFORM_STORE_PAIRS: &[(&str, &str, &str)] = &[
    ("pairing", "platforms/pairing", "pairing"),
    (
        "whatsapp_session",
        "platforms/whatsapp/session",
        "whatsapp/session",
    ),
    (
        "whatsapp_cloud_media",
        "platforms/whatsapp_cloud/media",
        "whatsapp_cloud/media",
    ),
    ("matrix_store", "platforms/matrix/store", "matrix/store"),
];

pub const MEDIA_CACHE_KEYS: &[&str] = &["images", "audio", "videos", "documents", "screenshots"];

const LEGACY_DIR_PAIRS: &[(&str, &str, &str)] = &[
    ("images", "cache/images", "image_cache"),
    ("audio", "cache/audio", "audio_cache"),
    ("videos", "cache/videos", "video_cache"),
    ("documents", "cache/documents", "document_cache"),
    ("screenshots", "cache/screenshots", "browser_screenshots"),
    ("web", "cache/web", "web_cache"),
    ("exec", "cache/exec", "exec_spill"),
    ("delegation", "cache/delegation", "delegation_cache"),
    ("piper_voices", "cache/piper-voices", "piper_voices_cache"),
    ("pairing", "platforms/pairing", "pairing"),
    (
        "whatsapp_session",
        "platforms/whatsapp/session",
        "whatsapp/session",
    ),
    (
        "whatsapp_cloud_media",
        "platforms/whatsapp_cloud/media",
        "whatsapp_cloud/media",
    ),
    ("matrix_store", "platforms/matrix/store", "matrix/store"),
];

/// Pure, immutable store-path layout for one Hermes home. Construction performs no I/O.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeLayout {
    pub home: PathBuf,
    explicit_root: Option<PathBuf>,
}

fn lexical_clean(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn home_key_of(path: &Path) -> String {
    let expanded = if let Ok(rest) = path.strip_prefix("~") {
        env::var_os("HOME")
            .map(PathBuf::from)
            .map(|home| home.join(rest))
            .unwrap_or_else(|| path.to_path_buf())
    } else {
        path.to_path_buf()
    };
    let resolved = std::fs::canonicalize(&expanded).unwrap_or_else(|_| {
        if expanded.is_absolute() {
            lexical_clean(&expanded)
        } else {
            env::current_dir()
                .map(|cwd| lexical_clean(&cwd.join(&expanded)))
                .unwrap_or_else(|_| lexical_clean(&expanded))
        }
    });
    resolved.to_string_lossy().into_owned()
}

fn legacy_path_has_content(path: &Path) -> bool {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    };
    let target = if metadata.file_type().is_symlink() {
        match std::fs::metadata(path) {
            Ok(target) => target,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
            Err(_) => return true,
        }
    } else {
        metadata
    };
    if !target.is_dir() {
        return true;
    }
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_some(),
        Err(_) => true,
    }
}

impl HomeLayout {
    /// Layout for the active Hermes home (respects `HERMES_HOME` and the sticky profile).
    pub fn active() -> Result<Self, AppError> {
        let profile = ProfileHome::resolve(None)?;
        Ok(Self {
            home: profile.home,
            explicit_root: None,
        })
    }

    /// Layout for the root Hermes home.
    pub fn root() -> Result<Self, AppError> {
        let profile = ProfileHome::resolve(None)?;
        Ok(Self {
            home: profile.root.clone(),
            explicit_root: Some(profile.root),
        })
    }

    /// Layout for the root home derived from an explicit installation home.
    pub fn root_for(home: &Path) -> Self {
        let root = if home
            .parent()
            .is_some_and(|parent| parent.ends_with("profiles"))
        {
            home.parent()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
                .unwrap_or_else(|| home.to_path_buf())
        } else {
            home.to_path_buf()
        };
        Self {
            home: root.clone(),
            explicit_root: Some(root),
        }
    }

    /// Layout for an explicit home directory (preserves logical symlink spelling).
    pub fn for_home(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            explicit_root: None,
        }
    }

    /// Layout for profile `name` under `root` (or the active installation root).
    pub fn for_profile(name: &str, root: Option<&Path>) -> Result<Self, AppError> {
        let normalized = normalize_profile_name(name)?;
        validate_profile_name(&normalized)?;
        match root {
            Some(root_path) => {
                let target = if normalized == "default" {
                    root_path.to_path_buf()
                } else {
                    root_path.join("profiles").join(&normalized)
                };
                Ok(Self {
                    home: target,
                    explicit_root: Some(root_path.to_path_buf()),
                })
            }
            None => {
                let profile = ProfileHome::resolve(Some(&normalized))?;
                Ok(Self {
                    home: profile.home,
                    explicit_root: None,
                })
            }
        }
    }

    pub fn home_key(&self) -> String {
        home_key_of(&self.home)
    }

    pub fn root_home(&self) -> PathBuf {
        if let Some(explicit) = &self.explicit_root {
            return explicit.clone();
        }
        if self
            .home
            .parent()
            .is_some_and(|parent| parent.ends_with("profiles"))
        {
            if let Some(grandparent) = self.home.parent().and_then(Path::parent) {
                return grandparent.to_path_buf();
            }
        }
        self.home.clone()
    }

    pub fn profile_name(&self) -> Option<String> {
        if let Some(explicit) = &self.explicit_root {
            if home_key_of(&self.home) == home_key_of(explicit) {
                return Some("default".to_owned());
            }
        }
        let parent = self.home.parent()?;
        if parent.file_name().and_then(|name| name.to_str()) == Some("profiles") {
            let name = self.home.file_name()?.to_str()?;
            if !name.starts_with('.') && !name.is_empty() {
                return Some(name.to_owned());
            }
        }
        None
    }

    pub fn is_named_profile(&self) -> bool {
        self.profile_name().is_some_and(|name| name != "default")
    }

    pub fn tombstone_file(&self) -> PathBuf {
        match (self.home.parent(), self.home.file_name()) {
            (Some(parent), Some(name)) => parent.join(".deleted").join(name),
            _ => self.home.join(".deleted"),
        }
    }

    pub fn config_file(&self) -> PathBuf {
        self.home.join("config.yaml")
    }

    pub fn env_file(&self) -> PathBuf {
        self.home.join(".env")
    }

    pub fn op_env_file(&self) -> PathBuf {
        self.home.join(".op.env")
    }

    pub fn auth_file(&self) -> PathBuf {
        self.home.join("auth.json")
    }

    pub fn soul_file(&self) -> PathBuf {
        self.home.join("SOUL.md")
    }

    pub fn proxy_token_file(&self) -> PathBuf {
        self.home.join("proxy_token")
    }

    pub fn backups_dir(&self) -> PathBuf {
        self.home.join("backups")
    }

    pub fn config_backups_dir(&self) -> PathBuf {
        self.backups_dir().join("config")
    }

    pub fn vault_dir(&self) -> PathBuf {
        self.home.join("vault")
    }

    pub fn mcp_tokens_dir(&self) -> PathBuf {
        self.home.join("mcp-tokens")
    }

    pub fn pairing_dir(&self) -> PathBuf {
        self.dir_for_resolved("pairing")
    }

    pub fn whatsapp_session_dir(&self) -> PathBuf {
        self.dir_for_resolved("whatsapp_session")
    }

    pub fn matrix_store_dir(&self) -> PathBuf {
        self.dir_for_resolved("matrix_store")
    }

    pub fn state_db(&self) -> PathBuf {
        self.home.join("state.db")
    }

    pub fn sessions_dir(&self) -> PathBuf {
        self.home.join("sessions")
    }

    pub fn memories_dir(&self) -> PathBuf {
        self.home.join("memories")
    }

    pub fn skills_dir(&self) -> PathBuf {
        self.home.join("skills")
    }

    pub fn plugins_dir(&self) -> PathBuf {
        self.home.join("plugins")
    }

    pub fn skins_dir(&self) -> PathBuf {
        self.home.join("skins")
    }

    pub fn hooks_dir(&self) -> PathBuf {
        self.home.join("hooks")
    }

    pub fn cron_dir(&self) -> PathBuf {
        self.home.join("cron")
    }

    pub fn webapp_dir(&self) -> PathBuf {
        self.home.join("webapp")
    }

    pub fn browser_profile_dir(&self) -> PathBuf {
        self.home.join("browser-profile")
    }

    pub fn sticker_cache_file(&self) -> PathBuf {
        self.home.join("sticker_cache.json")
    }

    pub fn cache_dir(&self) -> PathBuf {
        self.home.join("cache")
    }

    pub fn scratch_dir(&self) -> PathBuf {
        self.cache_dir().join("scratch")
    }

    pub fn scratch_dir_pruned(&self) -> PathBuf {
        let scratch = self.scratch_dir();
        let _ = std::fs::create_dir_all(&scratch);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&scratch, std::fs::Permissions::from_mode(0o700));
        }
        scratch
    }

    fn dir_for_resolved(&self, key: &str) -> PathBuf {
        let Some((_, new_subpath, old_name)) = LEGACY_DIR_PAIRS
            .iter()
            .find(|(candidate, _, _)| *candidate == key)
        else {
            return self.home.join(key);
        };
        let old_path = self.home.join(old_name);
        if legacy_path_has_content(&old_path) {
            old_path
        } else {
            self.home.join(new_subpath)
        }
    }

    pub fn dir_for(&self, key: &str) -> Result<PathBuf, AppError> {
        LEGACY_DIR_PAIRS
            .iter()
            .find(|(candidate, _, _)| *candidate == key)
            .map(|(_, new_subpath, old_name)| {
                let old_path = self.home.join(old_name);
                if legacy_path_has_content(&old_path) {
                    old_path
                } else {
                    self.home.join(new_subpath)
                }
            })
            .ok_or_else(|| AppError::InvalidInput(format!("unknown home layout key: {key}")))
    }

    pub fn media_cache_dirs(&self) -> Vec<PathBuf> {
        MEDIA_CACHE_KEYS
            .iter()
            .map(|key| self.dir_for_resolved(key))
            .collect()
    }

    pub fn image_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("images")
    }

    pub fn audio_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("audio")
    }

    pub fn video_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("videos")
    }

    pub fn document_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("documents")
    }

    pub fn screenshot_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("screenshots")
    }

    pub fn web_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("web")
    }

    pub fn exec_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("exec")
    }

    pub fn delegation_cache_dir(&self) -> PathBuf {
        self.dir_for_resolved("delegation")
    }

    pub fn logs_dir(&self) -> PathBuf {
        self.home.join("logs")
    }

    pub fn curator_logs_dir(&self) -> PathBuf {
        self.home.join("logs").join("curator")
    }

    pub fn runtime_dir(&self) -> PathBuf {
        self.home.join("runtime")
    }

    pub fn connector_downloads_dir(&self) -> PathBuf {
        self.home.join("downloads").join("connectors")
    }

    pub fn profiles_dir(&self) -> PathBuf {
        self.root_home().join("profiles")
    }

    /// Create and secure the directory skeleton for this home.
    pub fn initialize(
        &self,
        mut ensured: Option<&mut std::collections::HashSet<String>>,
    ) -> Result<(), AppError> {
        if self.is_named_profile() && (self.tombstone_file().exists() || !self.home.exists()) {
            return Err(AppError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "Named profile home does not exist: {}. Create the profile explicitly before using it.",
                    self.home.display()
                ),
            )));
        }
        let key = self.home.to_string_lossy().into_owned();
        if let Some(ensured) = ensured.as_deref_mut() {
            if ensured.contains(&key) && self.home.is_dir() {
                return Ok(());
            }
        }
        let create_private = |path: &Path| -> Result<(), AppError> {
            std::fs::create_dir_all(path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        };
        create_private(&self.home)?;
        let mut subdirs: Vec<&str> = REQUIRED_SUBDIRS.to_vec();
        for name in MANAGED_REQUIRED_SUBDIRS {
            if !subdirs.contains(name) {
                subdirs.push(name);
            }
        }
        for subdir in subdirs {
            let path = self.home.join(subdir);
            create_private(&path)?;
        }
        if let Some(ensured) = ensured.as_deref_mut() {
            ensured.insert(key);
        }
        Ok(())
    }
}
