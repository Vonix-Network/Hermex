//! Public, jail-scoped workspace inspection.
//!
//! The tool lane ([`crate::read_file`], [`crate::list_dir`]) is written for a
//! model: it renders `<n>|<line>` text and refuses anything outside the jail.
//! The console needs the same guarantees with a structured shape instead of a
//! rendered string, so this module is the one public door onto the workspace.
//!
//! Rules held here, in order of application:
//!
//! 1. Every path goes through [`crate::jail::resolve`], which rejects lexical
//!    traversal *and* a symlink or junction whose target leaves the workspace.
//!    No caller ever supplies a root; the root is the server's configured
//!    workspace.
//! 2. Credential-bearing names are never listed, read, or searched. A denied
//!    entry is counted, not named — an index that hides `.env` but reports
//!    "1 hidden" leaks less than one that omits it silently or names it.
//! 3. Every walk is bounded by depth, file count, hit count, and bytes, and says
//!    `truncated` when a ceiling was hit rather than returning a partial result
//!    that looks complete.

use std::io;
use std::path::{Path, PathBuf};

use crate::jail;

/// Directories never walked: build output, dependency trees, and credential
/// stores. The same list the graph index uses, kept here so the console and the
/// graph cannot drift.
pub const SKIP_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    ".next",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
    ".cargo",
    ".rustup",
    "vendor",
    ".ssh",
    ".aws",
    ".gnupg",
    "secrets",
];

/// File names never disclosed. Exact match after lowercasing.
pub const SECRET_NAMES: &[&str] = &[
    ".env",
    ".env.local",
    ".env.production",
    ".env.development",
    ".env.staging",
    ".env.test",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "credentials",
    "credentials.json",
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    "known_hosts",
    "secrets.json",
    "secret.json",
    "service-account.json",
    ".htpasswd",
];

/// Extensions treated as text by search. Binary formats are not scanned.
pub const TEXT_EXTENSIONS: &[&str] = &[
    "rs", "toml", "lock", "md", "txt", "json", "jsonl", "yaml", "yml", "js", "mjs", "cjs", "ts",
    "tsx", "jsx", "css", "html", "htm", "sql", "sh", "bash", "ps1", "py", "go", "java", "kt", "c",
    "h", "cpp", "hpp", "cs", "rb", "php", "ini", "cfg", "conf", "xml", "svg", "csv", "tsv", "log",
    "diff", "patch", "env", "example",
];

/// Whether a file name is never disclosed.
pub fn is_secret_name(name: &str) -> bool {
    // Windows silently strips trailing dots and spaces when it creates a file,
    // so `id_rsa.` lands on disk as `id_rsa`. Comparing the raw string let that
    // through: the policy would allow the create and the credential name would
    // appear anyway. Normalize the way the filesystem does before deciding.
    let normalized = name.trim_end_matches(['.', ' ']);
    let lowered = normalized.to_ascii_lowercase();
    if SECRET_NAMES.contains(&lowered.as_str()) {
        return true;
    }
    // A dotfile is denied unless it is a documented example. `.env.example`
    // documents the shape of a credential file and carries no value.
    if lowered.starts_with('.') {
        return !lowered.ends_with(".example") && !lowered.ends_with(".sample");
    }
    // Private key and keystore shapes that are not on the exact list.
    lowered.ends_with(".pem")
        || lowered.ends_with(".key")
        || lowered.ends_with(".p12")
        || lowered.ends_with(".pfx")
        || lowered.ends_with(".keystore")
}

/// Whether a directory is never walked.
pub fn is_skipped_dir(name: &str) -> bool {
    let lowered = name.to_ascii_lowercase();
    SKIP_DIRS.contains(&lowered.as_str()) || lowered.starts_with('.')
}

/// Why a workspace operation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceError {
    /// The path failed the jail: traversal, symlink escape, reserved name.
    Denied(String),
    NotFound(String),
    NotADirectory(String),
    NotAFile(String),
    TooLarge {
        bytes: u64,
        limit: u64,
    },
    NotText(String),
    Io(String),
    InvalidArgument(String),
}

impl WorkspaceError {
    /// Stable machine code for the error envelope.
    pub fn code(&self) -> &'static str {
        match self {
            Self::Denied(_) => "workspace_denied",
            Self::NotFound(_) => "workspace_not_found",
            Self::NotADirectory(_) => "workspace_not_a_directory",
            Self::NotAFile(_) => "workspace_not_a_file",
            Self::TooLarge { .. } => "workspace_too_large",
            Self::NotText(_) => "workspace_not_text",
            Self::Io(_) => "workspace_io",
            Self::InvalidArgument(_) => "workspace_invalid_argument",
        }
    }

    pub fn message(&self) -> String {
        match self {
            Self::Denied(m)
            | Self::NotFound(m)
            | Self::NotADirectory(m)
            | Self::NotAFile(m)
            | Self::NotText(m)
            | Self::Io(m)
            | Self::InvalidArgument(m) => m.clone(),
            Self::TooLarge { bytes, limit } => {
                format!("file is {bytes} bytes; the limit is {limit}")
            }
        }
    }
}

impl std::fmt::Display for WorkspaceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for WorkspaceError {}

/// One directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// `dir` or `file`.
    pub kind: &'static str,
    pub size: u64,
    pub ext: String,
    /// Last modified, seconds since the Unix epoch, when the host reports it.
    pub modified_s: Option<u64>,
}

/// One directory listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// Path relative to the workspace root, `/`-separated, `.` for the root.
    pub path: String,
    pub entries: Vec<Entry>,
    pub truncated: bool,
    /// Entries withheld by the credential-name policy. The names are not sent.
    pub hidden: usize,
}

/// One file, as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileView {
    pub path: String,
    pub bytes: u64,
    pub total_lines: u64,
    pub truncated: bool,
    pub text: String,
    pub modified_s: Option<u64>,
}

/// One search hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hit {
    pub path: String,
    pub line: u64,
    pub text: String,
}

/// A bounded search result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    pub hits: Vec<Hit>,
    pub files_scanned: usize,
    pub truncated: bool,
}

fn map_resolve(error: jail::ResolveError) -> WorkspaceError {
    match error {
        jail::ResolveError::Rejected(message) => WorkspaceError::Denied(message),
        jail::ResolveError::Workspace(message) => WorkspaceError::Denied(message),
        jail::ResolveError::Io(error) => WorkspaceError::Io(error.to_string()),
    }
}

fn resolve(workspace: &Path, requested: &str) -> Result<(PathBuf, PathBuf), WorkspaceError> {
    let resolved = jail::resolve(workspace, requested).map_err(map_resolve)?;
    Ok((resolved.workspace, resolved.path))
}

/// Render `path` relative to `workspace` with forward slashes.
///
/// The display is derived from the resolved path, never from the caller's
/// string, so `a/../b` and `b` cannot show as two different places.
pub fn relative_display(workspace: &Path, path: &Path) -> String {
    let workspace_key = jail::strip_verbatim(workspace);
    let path_key = jail::strip_verbatim(path);
    let relative = path_key
        .strip_prefix(&workspace_key)
        .map(|rest| rest.to_path_buf())
        .unwrap_or_else(|_| path_key.clone());
    let text = relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join("/");
    if text.is_empty() {
        ".".to_string()
    } else {
        text
    }
}

fn extension_of(path: &Path) -> String {
    path.extension()
        .map(|ext| ext.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default()
}

fn modified_seconds(meta: &std::fs::Metadata) -> Option<u64> {
    meta.modified()
        .ok()
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs())
}

fn io_error(path: &Path, error: io::Error) -> WorkspaceError {
    if error.kind() == io::ErrorKind::NotFound {
        return WorkspaceError::NotFound(format!("not found: {}", path.display()));
    }
    WorkspaceError::Io(error.to_string())
}

/// List one directory inside the workspace.
/// Refuse a path whose *any* component is withheld by policy.
///
/// Checking only the leaf is not enough: `.git/config` and `.ssh/authorized_keys`
/// carry credentials in their parents, and a skipped vendor directory is not
/// something the console should read or write just because it was named
/// explicitly. `resolve` has already handled traversal and symlink escape.
fn guard_components(workspace: &Path, path: &Path) -> Result<(), WorkspaceError> {
    let relative = match path.strip_prefix(workspace) {
        Ok(relative) => relative,
        Err(_) => {
            return Err(WorkspaceError::Denied(
                "path is outside the workspace".into(),
            ))
        }
    };
    let display = relative_display(workspace, path);
    for component in relative.components() {
        let std::path::Component::Normal(part) = component else {
            continue;
        };
        let name = part.to_string_lossy();
        if is_secret_name(&name) {
            return Err(WorkspaceError::Denied(format!(
                "{display} is withheld by the credential-name policy"
            )));
        }
        if is_skipped_dir(&name) {
            return Err(WorkspaceError::Denied(format!(
                "{display} is inside a directory the console does not read ({name})"
            )));
        }
    }
    Ok(())
}

pub fn list(
    workspace: &Path,
    requested: &str,
    max_entries: usize,
) -> Result<Listing, WorkspaceError> {
    let (workspace, path) = resolve(workspace, requested)?;
    guard_components(&workspace, &path)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
    if meta.file_type().is_symlink() {
        return Err(WorkspaceError::Denied(
            "path is a symlink; the console does not traverse links".into(),
        ));
    }
    if !meta.is_dir() {
        return Err(WorkspaceError::NotADirectory(format!(
            "not a directory: {}",
            relative_display(&workspace, &path)
        )));
    }

    let read = std::fs::read_dir(&path).map_err(|error| io_error(&path, error))?;
    let mut entries = Vec::new();
    let mut hidden = 0usize;
    let mut truncated = false;

    for entry in read.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if is_secret_name(&name) {
            hidden += 1;
            continue;
        }
        let entry_path = entry.path();
        let Ok(entry_meta) = std::fs::symlink_metadata(&entry_path) else {
            continue;
        };
        if entry_meta.file_type().is_symlink() {
            // Listed as a link marker, never followed: the console must be able
            // to say "this is a link" without resolving it.
            hidden += 0;
            entries.push(Entry {
                name,
                kind: "link",
                size: 0,
                ext: String::new(),
                modified_s: modified_seconds(&entry_meta),
            });
            continue;
        }
        let is_dir = entry_meta.is_dir();
        if is_dir && is_skipped_dir(&name) {
            hidden += 1;
            continue;
        }
        if entries.len() >= max_entries {
            truncated = true;
            break;
        }
        entries.push(Entry {
            name,
            kind: if is_dir { "dir" } else { "file" },
            size: if is_dir { 0 } else { entry_meta.len() },
            ext: if is_dir {
                String::new()
            } else {
                extension_of(&entry_path)
            },
            modified_s: modified_seconds(&entry_meta),
        });
    }

    entries.sort_by(|left, right| {
        let left_dir = left.kind == "dir";
        let right_dir = right.kind == "dir";
        right_dir
            .cmp(&left_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
    });

    Ok(Listing {
        path: relative_display(&workspace, &path),
        entries,
        truncated,
        hidden,
    })
}

/// Read one UTF-8 file inside the workspace, capped at `max_bytes`.
pub fn read_text(
    workspace: &Path,
    requested: &str,
    max_bytes: usize,
) -> Result<FileView, WorkspaceError> {
    let (workspace, path) = resolve(workspace, requested)?;
    let display = relative_display(&workspace, &path);
    guard_components(&workspace, &path)?;
    let meta = std::fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
    if meta.file_type().is_symlink() {
        return Err(WorkspaceError::Denied(
            "path is a symlink; the console does not follow links".into(),
        ));
    }
    if meta.is_dir() {
        return Err(WorkspaceError::NotAFile(format!("not a file: {display}")));
    }
    if meta.len() > max_bytes as u64 {
        return Err(WorkspaceError::TooLarge {
            bytes: meta.len(),
            limit: max_bytes as u64,
        });
    }

    let bytes = std::fs::read(&path).map_err(|error| io_error(&path, error))?;
    let text = match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(_) => {
            return Err(WorkspaceError::NotText(format!(
                "{display} is not valid UTF-8"
            )))
        }
    };
    let total_lines = if text.is_empty() {
        0
    } else {
        text.lines().count() as u64
    };
    Ok(FileView {
        path: display,
        bytes: meta.len(),
        total_lines,
        truncated: false,
        text,
        modified_s: modified_seconds(&meta),
    })
}

fn text_extension(path: &Path) -> bool {
    let ext = extension_of(path);
    ext.is_empty() || TEXT_EXTENSIONS.contains(&ext.as_str())
}

/// Search file contents under one workspace directory.
///
/// Case-insensitive substring match. Bounded by `max_files`, `max_depth`,
/// `max_hits`, and `max_file_bytes` per file. Binary-looking files and
/// credential names are skipped before any read.
pub fn search(
    workspace: &Path,
    requested: &str,
    query: &str,
    max_hits: usize,
    max_files: usize,
    max_depth: usize,
    max_file_bytes: u64,
) -> Result<Search, WorkspaceError> {
    let query = query.trim();
    if query.is_empty() {
        return Err(WorkspaceError::InvalidArgument(
            "search query must not be empty".into(),
        ));
    }
    if query.chars().count() > 200 {
        return Err(WorkspaceError::InvalidArgument(
            "search query is longer than 200 characters".into(),
        ));
    }
    if query.chars().any(|c| c.is_control()) {
        return Err(WorkspaceError::InvalidArgument(
            "search query contains control characters".into(),
        ));
    }
    let needle = query.to_lowercase();

    let (workspace, root) = resolve(workspace, requested)?;
    guard_components(&workspace, &root)?;
    let meta = std::fs::symlink_metadata(&root).map_err(|error| io_error(&root, error))?;
    if !meta.is_dir() {
        return Err(WorkspaceError::NotADirectory(
            "search root must be a directory".into(),
        ));
    }

    let mut hits = Vec::new();
    let mut files_scanned = 0usize;
    let mut truncated = false;
    let mut queue: Vec<(PathBuf, usize)> = vec![(root, 0)];

    while let Some((dir, depth)) = queue.pop() {
        if hits.len() >= max_hits || files_scanned >= max_files {
            truncated = true;
            break;
        }
        let Ok(read) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut batch: Vec<_> = read.flatten().collect();
        batch.sort_by_key(|entry| entry.file_name());

        for entry in batch {
            if hits.len() >= max_hits || files_scanned >= max_files {
                truncated = true;
                break;
            }
            let name = entry.file_name().to_string_lossy().to_string();
            if is_secret_name(&name) {
                continue;
            }
            let path = entry.path();
            let Ok(entry_meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if entry_meta.file_type().is_symlink() {
                continue;
            }
            if entry_meta.is_dir() {
                if is_skipped_dir(&name) || depth >= max_depth {
                    continue;
                }
                queue.push((path, depth + 1));
                continue;
            }
            if !entry_meta.is_file() || !text_extension(&path) {
                continue;
            }
            if entry_meta.len() > max_file_bytes {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let Ok(text) = String::from_utf8(bytes) else {
                continue;
            };
            files_scanned += 1;
            let display = relative_display(&workspace, &path);
            for (index, line) in text.lines().enumerate() {
                if hits.len() >= max_hits {
                    truncated = true;
                    break;
                }
                if line.to_lowercase().contains(&needle) {
                    hits.push(Hit {
                        path: display.clone(),
                        line: index as u64 + 1,
                        text: line.trim().chars().take(240).collect(),
                    });
                }
            }
        }
    }

    Ok(Search {
        hits,
        files_scanned,
        truncated,
    })
}

/// Resolve a caller-supplied relative path without opening it.
///
/// Used where the console needs to prove a path is inside the workspace before
/// handing it to a tool that will resolve it again.
pub fn resolve_relative(workspace: &Path, requested: &str) -> Result<String, WorkspaceError> {
    let (workspace, path) = resolve(workspace, requested)?;
    Ok(relative_display(&workspace, &path))
}

/// The result of one approved write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteOutcome {
    pub path: String,
    pub bytes_written: usize,
    /// Whether the target existed before this write.
    pub replaced: bool,
    /// Bytes read back from disk after the write. A mismatch is an error, not a
    /// success with a caveat: the caller asked for a durable effect.
    pub read_back_bytes: usize,
}

/// Write one UTF-8 file inside the workspace, after the same checks a read gets.
///
/// Deliberately narrow, because this is the only write door the console has:
///
/// * the path goes through the jail, so traversal and symlink escape are refused;
/// * credential names are refused by the same policy that hides them from reads;
/// * the parent directory must already exist — the console edits files, it does
///   not create trees;
/// * an existing file is only replaced when `overwrite` is explicitly true;
/// * the content is capped, and the file is read back and compared before the
///   call reports success.
pub fn write_text(
    workspace: &Path,
    requested: &str,
    content: &str,
    max_bytes: usize,
    overwrite: bool,
) -> Result<WriteOutcome, WorkspaceError> {
    if content.len() > max_bytes {
        return Err(WorkspaceError::TooLarge {
            bytes: content.len() as u64,
            limit: max_bytes as u64,
        });
    }
    let (workspace, path) = resolve(workspace, requested)?;
    let display = relative_display(&workspace, &path);
    let Some(name) = path
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
    else {
        return Err(WorkspaceError::InvalidArgument(
            "write target has no file name".into(),
        ));
    };
    guard_components(&workspace, &path)?;
    if is_secret_name(&name) {
        return Err(WorkspaceError::Denied(format!(
            "{display} is withheld by the credential-name policy"
        )));
    }
    if path.is_dir() {
        return Err(WorkspaceError::NotAFile(format!("not a file: {display}")));
    }
    let parent = path
        .parent()
        .ok_or_else(|| WorkspaceError::InvalidArgument("write target has no parent".into()))?;
    if !parent.is_dir() {
        return Err(WorkspaceError::NotFound(format!(
            "parent directory does not exist for {display}"
        )));
    }

    let existed = std::fs::symlink_metadata(&path).is_ok();
    if existed && !overwrite {
        return Err(WorkspaceError::Denied(format!(
            "{display} already exists; replacing it needs an explicit overwrite"
        )));
    }
    if existed {
        let meta = std::fs::symlink_metadata(&path).map_err(|error| io_error(&path, error))?;
        if meta.file_type().is_symlink() {
            return Err(WorkspaceError::Denied(
                "target is a symlink; the console does not write through links".into(),
            ));
        }
    }

    std::fs::write(&path, content.as_bytes()).map_err(|error| io_error(&path, error))?;

    // Read back: the effect is the file on disk, not the write call returning.
    let written = std::fs::read(&path).map_err(|error| io_error(&path, error))?;
    if written != content.as_bytes() {
        return Err(WorkspaceError::Io(format!(
            "{display} did not read back as written ({} bytes on disk, {} intended)",
            written.len(),
            content.len()
        )));
    }

    Ok(WriteOutcome {
        path: display,
        bytes_written: content.len(),
        replaced: existed,
        read_back_bytes: written.len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("zion_ws_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/main.rs"),
            b"fn main() {\n    println!(\"hi\");\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("README.md"), b"# Title\nneedle here\n").unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=hunter2\n").unwrap();
        std::fs::write(root.join("id_rsa"), b"-----BEGIN").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), b"needle").unwrap();
        std::fs::create_dir_all(root.join("node_modules")).unwrap();
        std::fs::write(root.join("node_modules/x.js"), b"needle").unwrap();
        root
    }

    #[test]
    fn listing_hides_credentials_and_heavy_dirs() {
        let root = workspace("list");
        let listing = list(&root, ".", 100).unwrap();
        let names: Vec<&str> = listing.entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"README.md"));
        assert!(names.contains(&"src"));
        assert!(!names.contains(&".env"), "credential file leaked");
        assert!(!names.contains(&"id_rsa"), "private key leaked");
        assert!(!names.contains(&".git"));
        assert!(!names.contains(&"node_modules"));
        assert!(listing.hidden >= 3, "hidden count: {}", listing.hidden);
        assert_eq!(listing.path, ".");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn listing_refuses_traversal_and_symlink_escape() {
        let root = workspace("jail");
        assert!(matches!(
            list(&root, "../", 10),
            Err(WorkspaceError::Denied(_))
        ));
        assert!(matches!(
            list(&root, "C:/Windows", 10),
            Err(WorkspaceError::Denied(_))
        ));

        #[cfg(windows)]
        {
            let outside = std::env::temp_dir().join(format!("zion_ws_out_{}", std::process::id()));
            std::fs::create_dir_all(&outside).unwrap();
            let link = root.join("escape");
            let _ = std::os::windows::fs::symlink_dir(&outside, &link);
            if link.exists() {
                assert!(
                    matches!(list(&root, "escape", 10), Err(WorkspaceError::Denied(_))),
                    "symlinked directory escaped the jail"
                );
            }
            let _ = std::fs::remove_dir_all(&outside);
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reading_refuses_secret_names_and_directories() {
        let root = workspace("read");
        assert!(matches!(
            read_text(&root, ".env", 1024),
            Err(WorkspaceError::Denied(_))
        ));
        assert!(matches!(
            read_text(&root, "src", 1024),
            Err(WorkspaceError::NotAFile(_))
        ));
        let view = read_text(&root, "src/main.rs", 1024).unwrap();
        assert_eq!(view.path, "src/main.rs");
        assert_eq!(view.total_lines, 3);
        assert!(view.text.contains("println!"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reading_reports_an_oversized_file_instead_of_truncating_silently() {
        let root = workspace("big");
        std::fs::write(root.join("big.txt"), vec![b'a'; 4096]).unwrap();
        match read_text(&root, "big.txt", 1024) {
            Err(WorkspaceError::TooLarge { bytes, limit }) => {
                assert_eq!(bytes, 4096);
                assert_eq!(limit, 1024);
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_skips_credentials_and_heavy_dirs() {
        let root = workspace("search");
        let result = search(&root, ".", "needle", 50, 50, 4, 64 * 1024).unwrap();
        let paths: Vec<&str> = result.hits.iter().map(|hit| hit.path.as_str()).collect();
        assert!(paths.contains(&"README.md"));
        assert!(
            !paths.iter().any(|path| path.contains(".git")),
            "searched .git: {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains("node_modules")),
            "searched node_modules: {paths:?}"
        );
        assert!(
            !paths.iter().any(|path| path.contains(".env")),
            "searched a credential file"
        );
        assert_eq!(result.hits.len(), 1);
        assert_eq!(result.hits[0].line, 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_rejects_an_empty_or_oversized_query() {
        let root = workspace("query");
        assert!(matches!(
            search(&root, ".", "   ", 10, 10, 2, 1024),
            Err(WorkspaceError::InvalidArgument(_))
        ));
        let long = "a".repeat(201);
        assert!(matches!(
            search(&root, ".", &long, 10, 10, 2, 1024),
            Err(WorkspaceError::InvalidArgument(_))
        ));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn search_is_bounded_by_the_hit_cap() {
        let root = workspace("cap");
        let mut body = String::new();
        for _ in 0..100 {
            body.push_str("needle\n");
        }
        std::fs::write(root.join("many.txt"), body).unwrap();
        let result = search(&root, ".", "needle", 5, 10, 2, 64 * 1024).unwrap();
        assert_eq!(result.hits.len(), 5);
        assert!(result.truncated);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_credential_in_a_parent_component_is_refused() {
        // The leaf check alone let these through: `.git/config` holds remote URLs
        // that routinely carry tokens, and `.ssh/` holds keys. Naming the file
        // explicitly must not bypass the directory policy.
        let root = workspace("components");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/config"), b"url = https://x/y").unwrap();
        std::fs::create_dir_all(root.join(".ssh")).unwrap();
        std::fs::write(root.join(".ssh/authorized_keys"), b"key").unwrap();

        for target in [".git/config", ".ssh/authorized_keys"] {
            let read = read_text(&root, target, 4096);
            assert!(
                matches!(read, Err(WorkspaceError::Denied(_))),
                "read of {target} was not refused: {read:?}"
            );
            let listed = list(&root, target, 10);
            assert!(
                matches!(
                    listed,
                    Err(WorkspaceError::Denied(_)) | Err(WorkspaceError::NotADirectory(_))
                ),
                "list of {target} was not refused: {listed:?}"
            );
            let written = write_text(&root, target, "x", 4096, true);
            assert!(
                matches!(written, Err(WorkspaceError::Denied(_))),
                "write of {target} was not refused: {written:?}"
            );
        }

        // A nested skipped directory is refused as a search root too.
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::write(root.join("node_modules/pkg/i.js"), b"needle").unwrap();
        let searched = search(&root, "node_modules", "needle", 10, 10, 4, 4096);
        assert!(
            matches!(searched, Err(WorkspaceError::Denied(_))),
            "search under node_modules was not refused: {searched:?}"
        );

        // The ordinary path still works.
        assert!(read_text(&root, "README.md", 4096).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_trailing_dot_does_not_smuggle_a_credential_name() {
        // Windows strips trailing dots and spaces when it creates a file, so
        // `id_rsa.` lands on disk as `id_rsa`. The raw-name comparison allowed it.
        for name in [
            "id_rsa.",
            "id_rsa ",
            "server.pem.",
            "id_rsa..",
            ".env.",
            "credentials ",
        ] {
            assert!(
                is_secret_name(name),
                "{name:?} must be treated as a credential name"
            );
        }
        // Ordinary names with a dot are still ordinary.
        assert!(!is_secret_name("main.rs"));
        assert!(!is_secret_name(".env.example"));
    }

    #[test]
    fn secret_name_policy_is_explicit() {
        assert!(is_secret_name(".env"));
        assert!(is_secret_name(".ENV"));
        assert!(is_secret_name("id_ed25519"));
        assert!(is_secret_name("server.pem"));
        assert!(is_secret_name(".npmrc"));
        assert!(!is_secret_name(".env.example"));
        assert!(!is_secret_name("main.rs"));
        assert!(!is_secret_name("README.md"));
    }

    #[test]
    fn writing_requires_an_existing_parent_and_an_explicit_overwrite() {
        let root = workspace("write");
        std::fs::write(root.join("README.md"), b"# Title\nneedle here\n").unwrap();

        // A new file in an existing directory is allowed.
        let created = write_text(&root, "notes.md", "hello\n", 1024, false).unwrap();
        assert_eq!(created.path, "notes.md");
        assert!(!created.replaced);
        assert_eq!(created.read_back_bytes, 6);
        assert_eq!(std::fs::read(root.join("notes.md")).unwrap(), b"hello\n");

        // Replacing needs the flag.
        assert!(matches!(
            write_text(&root, "notes.md", "again\n", 1024, false),
            Err(WorkspaceError::Denied(_))
        ));
        let replaced = write_text(&root, "notes.md", "again\n", 1024, true).unwrap();
        assert!(replaced.replaced);
        assert_eq!(std::fs::read(root.join("notes.md")).unwrap(), b"again\n");

        // A missing parent is refused rather than created.
        assert!(matches!(
            write_text(&root, "nested/deep/file.md", "x", 1024, false),
            Err(WorkspaceError::NotFound(_))
        ));
        assert!(!root.join("nested").exists());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn writing_refuses_credentials_traversal_and_oversized_content() {
        let root = workspace("write_deny");
        assert!(matches!(
            write_text(&root, ".env", "TOKEN=x\n", 1024, true),
            Err(WorkspaceError::Denied(_))
        ));
        assert!(matches!(
            write_text(&root, "../escape.txt", "x", 1024, true),
            Err(WorkspaceError::Denied(_))
        ));
        let big = "a".repeat(2048);
        assert!(matches!(
            write_text(&root, "big.txt", &big, 1024, true),
            Err(WorkspaceError::TooLarge { .. })
        ));
        assert!(!root.join("big.txt").exists());
        let _ = std::fs::remove_dir_all(&root);
    }
}
