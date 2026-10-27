//! Workspace jail.
//!
//! A path is rejected lexically, before any filesystem access to that path, when
//! normalization walks out of the workspace. Paths that stay inside are then
//! resolved with `canonicalize` so a symlink or junction whose target leaves the
//! workspace is rejected before a tool opens it.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

#[derive(Debug)]
pub(crate) enum ResolveError {
    Workspace(String),
    Rejected(String),
    Io(io::Error),
}

pub(crate) struct Resolved {
    pub(crate) workspace: PathBuf,
    pub(crate) path: PathBuf,
}

pub(crate) fn canonicalize_workspace(workspace: &Path) -> Result<PathBuf, ResolveError> {
    let canonical = std::fs::canonicalize(workspace).map_err(|error| {
        ResolveError::Workspace(format!("workspace is not an accessible directory: {error}"))
    })?;
    if !canonical.is_dir() {
        return Err(ResolveError::Workspace(
            "workspace is not a directory".into(),
        ));
    }
    Ok(canonical)
}

/// Resolve `requested` and require the result to stay inside `workspace`.
pub(crate) fn resolve(workspace: &Path, requested: &str) -> Result<Resolved, ResolveError> {
    let workspace = canonicalize_workspace(workspace)?;
    let normalized = lexical_within(&workspace, requested)?;
    let path = resolve_reparse(&workspace, &normalized)?;
    if !is_inside(&workspace, &path) {
        return Err(ResolveError::Rejected(
            "path resolves outside the workspace".into(),
        ));
    }
    Ok(Resolved { workspace, path })
}

pub(crate) fn is_inside(workspace: &Path, candidate: &Path) -> bool {
    let workspace = keyed(workspace);
    let candidate = keyed(candidate);
    if candidate.len() < workspace.len() {
        return false;
    }
    if candidate
        .iter()
        .any(|part| part.key == ".." || part.key == ".")
    {
        return false;
    }
    candidate
        .iter()
        .zip(&workspace)
        .all(|(candidate, workspace)| candidate.key == workspace.key)
}

fn lexical_within(workspace: &Path, requested: &str) -> Result<PathBuf, ResolveError> {
    if requested.is_empty() || requested.contains('\0') {
        return Err(ResolveError::Rejected(
            "path is empty or contains NUL".into(),
        ));
    }
    let requested_path = Path::new(requested);
    let joined = if is_anchored(requested_path) {
        requested_path.to_path_buf()
    } else {
        workspace.join(requested_path)
    };
    let normalized = normalize_lexical(&joined)?;
    if !is_inside(workspace, &normalized) {
        return Err(ResolveError::Rejected(format!(
            "path escapes the workspace: {requested}"
        )));
    }
    reject_reserved(&normalized)?;
    Ok(normalized)
}

fn is_anchored(path: &Path) -> bool {
    path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::Prefix(_)))
}

fn normalize_lexical(path: &Path) -> Result<PathBuf, ResolveError> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => {
                out = PathBuf::from(component.as_os_str());
            }
            Component::RootDir => {
                // Pushing `\` keeps a drive prefix (`C:` + `\` => `C:\`).
                out.push(component.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => {
                if !pop_normal(&mut out) {
                    return Err(ResolveError::Rejected("path escapes the workspace".into()));
                }
            }
            Component::Normal(name) => out.push(name),
        }
    }
    if out.as_os_str().is_empty() {
        return Err(ResolveError::Rejected("path escapes the workspace".into()));
    }
    Ok(out)
}

/// Pop one normal component. Popping a root or prefix means the path left the tree.
fn pop_normal(path: &mut PathBuf) -> bool {
    let has_normal = path
        .components()
        .any(|component| matches!(component, Component::Normal(_)));
    if !has_normal {
        return false;
    }
    path.pop()
}

fn reject_reserved(path: &Path) -> Result<(), ResolveError> {
    for component in path.components() {
        if let Component::Normal(name) = component {
            reject_component_name(&name.to_string_lossy())?;
        }
    }
    Ok(())
}

fn reject_component(name: &std::ffi::OsStr) -> Result<(), ResolveError> {
    reject_component_name(&name.to_string_lossy())
}

fn reject_component_name(name: &str) -> Result<(), ResolveError> {
    if name.is_empty() || name == "." || name == ".." || name.contains('\0') || name.contains(':') {
        return Err(ResolveError::Rejected(
            "path contains an invalid component".into(),
        ));
    }
    let stem = name.split('.').next().unwrap_or(name);
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if reserved {
        return Err(ResolveError::Rejected(
            "path uses a reserved device name".into(),
        ));
    }
    Ok(())
}

fn resolve_reparse(workspace: &Path, normalized: &Path) -> Result<PathBuf, ResolveError> {
    let relative = relative_components(workspace, normalized)?;
    let mut current = workspace.to_path_buf();
    for (index, component) in relative.iter().enumerate() {
        reject_component(component)?;
        let next = current.join(component);
        match std::fs::symlink_metadata(&next) {
            Ok(_) => {
                let canonical = std::fs::canonicalize(&next).map_err(|_| {
                    ResolveError::Rejected("path cannot be resolved inside the workspace".into())
                })?;
                if !is_inside(workspace, &canonical) {
                    return Err(ResolveError::Rejected(
                        "path resolves outside the workspace".into(),
                    ));
                }
                let last = index + 1 == relative.len();
                if !last && !canonical.is_dir() {
                    return Err(ResolveError::Rejected(
                        "path continues through a non-directory".into(),
                    ));
                }
                current = canonical;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                for pending in &relative[index..] {
                    reject_component(pending)?;
                    current.push(pending);
                }
                if !is_inside(workspace, &current) {
                    return Err(ResolveError::Rejected("path escapes the workspace".into()));
                }
                return Ok(current);
            }
            Err(error) => return Err(ResolveError::Io(error)),
        }
    }
    Ok(current)
}

struct Keyed {
    key: String,
    original: OsString,
}

fn keyed(path: &Path) -> Vec<Keyed> {
    strip_verbatim(path)
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .map(|component| Keyed {
            key: component.as_os_str().to_string_lossy().to_lowercase(),
            original: component.as_os_str().to_os_string(),
        })
        .collect()
}

fn relative_components(workspace: &Path, normalized: &Path) -> Result<Vec<OsString>, ResolveError> {
    let workspace = keyed(workspace);
    let normalized = keyed(normalized);
    if normalized.len() < workspace.len()
        || normalized
            .iter()
            .zip(&workspace)
            .any(|(candidate, root)| candidate.key != root.key)
    {
        return Err(ResolveError::Rejected("path escapes the workspace".into()));
    }
    Ok(normalized[workspace.len()..]
        .iter()
        .map(|part| part.original.clone())
        .collect())
}

pub(crate) fn strip_verbatim(path: &Path) -> PathBuf {
    let text = path.as_os_str().to_string_lossy();
    if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = text.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

pub(crate) fn map_resolve(tool: &str, error: ResolveError) -> crate::ToolDispatchError {
    match error {
        ResolveError::Workspace(message) => crate::outcome::execution(tool, message),
        ResolveError::Rejected(message) => crate::outcome::invalid(tool, message),
        ResolveError::Io(error) => {
            crate::outcome::execution(tool, format!("path cannot be resolved: {error}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The jail is written against Windows semantics (drive prefixes, reserved
    /// device names) but has to hold on every host. Hardcoding `C:\workspace`
    /// made five of these tests fail on Linux for a reason unrelated to the
    /// code: on Unix that string is one path component containing a colon, which
    /// the jail correctly rejects. Build the fixture per host instead.
    #[cfg(windows)]
    fn workspace() -> PathBuf {
        PathBuf::from(r"C:\workspace")
    }

    #[cfg(not(windows))]
    fn workspace() -> PathBuf {
        PathBuf::from("/workspace")
    }

    /// An absolute path inside the workspace, in host syntax.
    #[cfg(windows)]
    fn inside_path(name: &str) -> String {
        format!(r"C:\workspace\{name}")
    }

    #[cfg(not(windows))]
    fn inside_path(name: &str) -> String {
        format!("/workspace/{name}")
    }

    /// An absolute path outside the workspace, in host syntax.
    #[cfg(windows)]
    fn outside_path() -> String {
        r"C:\Windows\system32\cmd.exe".into()
    }

    #[cfg(not(windows))]
    fn outside_path() -> String {
        "/etc/passwd".into()
    }

    /// A sibling directory that shares the workspace's prefix but is not inside.
    #[cfg(windows)]
    fn sibling_path() -> String {
        r"C:\workspace-evil\notes.txt".into()
    }

    #[cfg(not(windows))]
    fn sibling_path() -> String {
        "/workspace-evil/notes.txt".into()
    }

    #[test]
    fn lexical_relative_stays_inside() {
        let resolved = lexical_within(&workspace(), "sub/../notes.txt").unwrap();
        assert!(is_inside(&workspace(), &resolved));
        assert!(resolved.ends_with("notes.txt"));
    }

    #[test]
    fn lexical_parent_escape_is_rejected_without_the_target_existing() {
        let error = lexical_within(&workspace(), "../outside/secret.txt").unwrap_err();
        match error {
            ResolveError::Rejected(message) => assert!(message.contains("escapes"), "{message}"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[test]
    fn lexical_absolute_outside_is_rejected() {
        let error = lexical_within(&workspace(), &outside_path()).unwrap_err();
        assert!(matches!(error, ResolveError::Rejected(_)));
    }

    #[test]
    fn lexical_absolute_inside_is_accepted() {
        let resolved = lexical_within(&workspace(), &inside_path("notes.txt")).unwrap();
        assert!(resolved.ends_with("notes.txt"));
        assert!(is_inside(&workspace(), &resolved));
    }

    #[test]
    fn reserved_device_names_are_rejected() {
        let error = lexical_within(&workspace(), "folder/NUL.txt").unwrap_err();
        match error {
            ResolveError::Rejected(message) => assert!(message.contains("device"), "{message}"),
            other => panic!("expected rejection, got {other:?}"),
        }
    }

    #[test]
    fn prefix_match_does_not_treat_sibling_as_inside() {
        assert!(!is_inside(&workspace(), Path::new(&sibling_path())));
        assert!(is_inside(&workspace(), &workspace()));
        assert!(is_inside(&workspace(), &workspace().join("a")));
    }
}
