//! Shared fail-closed helpers for the profile-backed tools (`memory`,
//! `skills_list`, `skill_view`, `skill_manage`, `session_search`).
//!
//! These handlers touch the selected profile's own filesystem and session
//! database, so every path they read or write is confined under the bound
//! [`ProfileHome`], symlinks are refused rather than followed, and writes
//! are atomic (temp file in the same directory + rename, mode `0600`).

use super::{redact_text, ToolContext, ToolError};
use crate::home::ProfileHome;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// The profile bound to this runtime, or a fail-closed handler error when the
/// runtime was built without one (`ToolRuntime::production()` unbound).
pub(super) fn bound_home(context: &ToolContext) -> Result<Arc<ProfileHome>, ToolError> {
    context.profile_home().ok_or_else(|| {
        ToolError::handler(
            "profile home is not bound to this tool runtime; \
             profile-backed tools require ToolRuntime::production_for_home",
        )
    })
}

/// True when `text` carries a secret-like payload per the runtime redaction
/// shapes (`sk-`/`ghp_`/`xoxb-`/`AKIA`/`Bearer <token>`, enforced by
/// [`redact_text`]) or an obvious `key = <long-token>` assignment. Used to
/// reject memory/skill writes before anything secret-like reaches disk;
/// output-side redaction alone cannot protect stored-at-rest content.
pub(super) fn secret_like(text: &str) -> bool {
    let (_, shaped) = redact_text(text, &[]);
    if shaped {
        return true;
    }
    assignment_secret(text)
}

fn assignment_secret(text: &str) -> bool {
    const KEYS: [&str; 9] = [
        "api_key",
        "apikey",
        "api-key",
        "access_token",
        "auth_token",
        "password",
        "passwd",
        "secret",
        "token",
    ];
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    for key in KEYS {
        let mut search = 0usize;
        while let Some(found) = lower[search..].find(key) {
            let mut index = search + found + key.len();
            // Optional closing quote/underscore glue already covered by the
            // key spellings; allow whitespace then ':' or '='.
            while index < bytes.len()
                && (bytes[index].is_ascii_whitespace() || bytes[index] == b'"')
            {
                index += 1;
            }
            if index < bytes.len() && (bytes[index] == b':' || bytes[index] == b'=') {
                index += 1;
                while index < bytes.len()
                    && (bytes[index].is_ascii_whitespace()
                        || bytes[index] == b'"'
                        || bytes[index] == b'\'')
                {
                    index += 1;
                }
                let token_start = index;
                while index < bytes.len() && is_token_byte(bytes[index]) {
                    index += 1;
                }
                if index - token_start >= 8 {
                    return true;
                }
            }
            search = search + found + key.len();
        }
    }
    false
}

fn is_token_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=')
}

/// Read a UTF-8 text file with a hard byte cap. Returns `Ok(None)` only for a
/// genuinely missing file; symlinks, non-regular files, oversized files, and
/// invalid UTF-8 are errors so callers fail closed instead of overwriting or
/// silently truncating profile state.
pub(super) fn read_bounded_text(path: &Path, max_bytes: usize) -> Result<Option<String>, String> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot stat {}: {error}", path.display())),
    };
    if metadata.file_type().is_symlink() {
        return Err(format!(
            "refusing to follow symlinked file {}",
            path.display()
        ));
    }
    if !metadata.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if metadata.len() > max_bytes as u64 {
        return Err(format!(
            "{} exceeds the {} byte read limit",
            path.display(),
            max_bytes
        ));
    }
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| format!("{} is not valid UTF-8", path.display()))
}

/// Atomically replace `path` with `content` (temp file in the same directory,
/// `0600`, rename over the target). The parent directory must already exist
/// and be a real directory.
pub(super) fn atomic_write_private(path: &Path, content: &str) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("path {} has no parent directory", path.display()))?;
    let stamp = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp_name = format!(
        ".{}.tmp-{}-{stamp}",
        path.file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "file".to_owned()),
        std::process::id()
    );
    let temp_path = parent.join(temp_name);
    let write_result = (|| -> Result<(), String> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&temp_path)
            .map_err(|error| format!("cannot create temp file {}: {error}", temp_path.display()))?;
        file.write_all(content.as_bytes())
            .map_err(|error| format!("cannot write {}: {error}", temp_path.display()))?;
        file.sync_all()
            .map_err(|error| format!("cannot sync {}: {error}", temp_path.display()))?;
        drop(file);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&temp_path, fs::Permissions::from_mode(0o600));
        }
        fs::rename(&temp_path, path).map_err(|error| {
            format!(
                "cannot install {} as {}: {error}",
                temp_path.display(),
                path.display()
            )
        })
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temp_path);
    }
    write_result
}

/// Ensure `path` exists as a real directory (never a symlink).
pub(super) fn ensure_real_dir(path: &Path) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "{} exists but is not a real directory; refusing",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(path)
                .map_err(|error| format!("cannot create directory {}: {error}", path.display()))?;
            let metadata = fs::symlink_metadata(path)
                .map_err(|error| format!("cannot stat {}: {error}", path.display()))?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(format!(
                    "{} is not a real directory after creation; refusing",
                    path.display()
                ));
            }
            Ok(())
        }
        Err(error) => Err(format!("cannot stat {}: {error}", path.display())),
    }
}

/// Canonicalize `path` and require the result to stay under the canonical
/// `root`. Returns the canonical path on success.
#[allow(dead_code)]
pub(super) fn canonical_under(path: &Path, root: &Path) -> Result<PathBuf, String> {
    let canonical_root = root
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", root.display()))?;
    let canonical = path
        .canonicalize()
        .map_err(|error| format!("cannot resolve {}: {error}", path.display()))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(format!(
            "path {} resolves outside the allowed root {}",
            path.display(),
            root.display()
        ));
    }
    Ok(canonical)
}

/// Reject any component of a *relative* lookup path that could escape its
/// base: empty names, absolute paths (posix, Windows drive, UNC), `.`/`..`
/// components, backslashes, and NUL/control characters.
pub(super) fn validate_relative_lookup(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 512 {
        return Err("name must be a non-empty bounded relative path".to_owned());
    }
    if name.contains('\\') || name.chars().any(char::is_control) {
        return Err(format!(
            "invalid path {name:?}: backslashes and control characters are not allowed"
        ));
    }
    if name.starts_with('/') || name.starts_with('~') {
        return Err(format!(
            "invalid path {name:?}: absolute paths are not allowed"
        ));
    }
    let bytes = name.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return Err(format!(
            "invalid path {name:?}: absolute paths are not allowed"
        ));
    }
    for component in name.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(format!(
                "invalid path {name:?}: empty, '.' and '..' components are not allowed"
            ));
        }
    }
    Ok(())
}

/// Truncate to at most `max_chars` Unicode scalar values at a char boundary,
/// reporting whether truncation happened.
pub(super) fn truncate_chars(text: &str, max_chars: usize) -> (String, bool) {
    for (count, (byte_index, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            return (text[..byte_index].to_owned(), true);
        }
    }
    (text.to_owned(), false)
}

pub(super) fn char_len(text: &str) -> usize {
    text.chars().count()
}
