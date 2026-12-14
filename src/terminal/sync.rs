//! Local↔remote file sync with a transactional push/pull plan.
//!
//! Ported from `terminal_backends/file_sync.py` and `terminal_backends/path_utils.py`, reduced to
//! the decision layer a CLI transport needs:
//!
//! * [`Mapping`] pairs one host file with one POSIX remote path;
//! * [`FileSync::sync`] lists the remote, compares content digests, and returns a plan that is a
//!   pure dry run unless `dry_run` is false;
//! * a file changed on both sides is resolved newest-wins. When both sides changed and the mtimes
//!   are equal (or cannot be compared), the plan is refused with [`SyncError::AmbiguousConflict`]
//!   instead of overwriting data;
//! * first contact with different content on both sides is also refused: there is no common
//!   ancestor, so "newest" would be a guess;
//! * state is committed only after every operation succeeded; a failure restores the previous
//!   pushed-digest map so the next cycle retries.
//!
//! Deletion policy follows the oracle's push cycle: a host file that disappears removes its
//! pushed remote copy, while a remote file that disappears does not delete the host file. A new
//! remote file is pulled when it has a mapping.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::ssh::shell_quote;

/// Maximum length of the collision-safe sandbox directory name.
const SANDBOX_DIR_MAX_LEN: usize = 128;
const SANDBOX_DIR_HASH_LEN: usize = 12;

/// Bind-mountable directory name for `task_id`.
///
/// Safe names are returned verbatim so existing sandboxes keep their location. A rewritten name
/// carries a digest because substitution alone is not injective: `a:b` and `a_b` must not share
/// state.
pub fn sanitize_task_id_for_path(task_id: &str) -> String {
    if task_id.is_empty() {
        return "default".to_owned();
    }
    let safe = task_id
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'));
    if safe
        && task_id.len() <= SANDBOX_DIR_MAX_LEN
        && task_id != "."
        && task_id != ".."
        && !task_id.ends_with('.')
        && !task_id.ends_with(' ')
    {
        return task_id.to_owned();
    }
    let cleaned: String = task_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let digest = sha256_hex(task_id.as_bytes());
    let digest = &digest[..SANDBOX_DIR_HASH_LEN];
    let keep = SANDBOX_DIR_MAX_LEN - SANDBOX_DIR_HASH_LEN - 1;
    let stem: String = cleaned.chars().take(keep).collect();
    let stem = stem.trim_matches(|ch| ch == '.' || ch == '_');
    format!("{}-{digest}", if stem.is_empty() { "task" } else { stem })
}

/// `rm -f` for a batch of remote paths.
pub fn quoted_rm_command(remote_paths: &[String]) -> String {
    let mut command = String::from("rm -f");
    for path in remote_paths {
        command.push(' ');
        command.push_str(&shell_quote(path));
    }
    command
}

/// `mkdir -p` for a batch of directories.
pub fn quoted_mkdir_command(dirs: &[String]) -> String {
    let mut command = String::from("mkdir -p");
    for dir in dirs {
        command.push(' ');
        command.push_str(&shell_quote(dir));
    }
    command
}

/// Sorted unique POSIX parent directories of `(host, remote)` pairs.
pub fn unique_parent_dirs(files: &[(String, String)]) -> Vec<String> {
    let mut dirs: Vec<String> = files
        .iter()
        .map(|(_host, remote)| posix_dirname(remote).to_owned())
        .collect();
    dirs.sort();
    dirs.dedup();
    dirs
}

fn posix_dirname(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(0) => "/",
        Some(index) => &trimmed[..index],
        None => "",
    }
}

/// Hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(bytes).into();
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// Hex SHA-256 of a file's bytes.
pub fn file_digest(path: &Path) -> io::Result<String> {
    let bytes = fs::read(path)?;
    Ok(sha256_hex(&bytes))
}

/// One host file and its remote POSIX path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mapping {
    pub local: PathBuf,
    pub remote: String,
}

impl Mapping {
    pub fn new(local: impl AsRef<Path>, remote: impl Into<String>) -> Result<Self, SyncError> {
        let local = local.as_ref().to_path_buf();
        let remote = remote.into();
        if remote.is_empty() || !remote.starts_with('/') {
            return Err(SyncError::InvalidMapping {
                mapping: format!("{} -> {remote}", local.display()),
                reason: "the remote path must be absolute".to_owned(),
            });
        }
        if remote == "/" {
            return Err(SyncError::InvalidMapping {
                mapping: format!("{} -> {remote}", local.display()),
                reason: "the remote path must name a file, not the root".to_owned(),
            });
        }
        if remote.chars().any(|ch| ch.is_control()) {
            return Err(SyncError::InvalidMapping {
                mapping: format!("{} -> {remote}", local.display()),
                reason: "the remote path contains a control character".to_owned(),
            });
        }
        if Path::new(&remote)
            .components()
            .any(|component| matches!(component, Component::ParentDir))
        {
            return Err(SyncError::InvalidMapping {
                mapping: format!("{} -> {remote}", local.display()),
                reason: "the remote path contains a traversal component".to_owned(),
            });
        }
        if local.as_os_str().is_empty() {
            return Err(SyncError::InvalidMapping {
                mapping: format!("{} -> {remote}", local.display()),
                reason: "the local path is empty".to_owned(),
            });
        }
        Ok(Self { local, remote })
    }
}

/// Metadata for one side of a mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalFile {
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub digest: String,
}

/// Metadata the transport reports for one remote file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFile {
    pub path: String,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub digest: Option<String>,
}

/// One planned transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncOperation {
    Push {
        local: PathBuf,
        remote: String,
        digest: String,
    },
    Pull {
        local: PathBuf,
        remote: String,
        digest: Option<String>,
    },
    RemoveRemote {
        remote: String,
    },
}

/// What the planner decided for one mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncAction {
    Push,
    Pull,
    RemoveRemote,
    Unchanged,
}

impl SyncAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Push => "push",
            Self::Pull => "pull",
            Self::RemoveRemote => "remove-remote",
            Self::Unchanged => "unchanged",
        }
    }
}

/// One decision, with a stable human-readable reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDecision {
    pub remote: String,
    pub local: Option<PathBuf>,
    pub action: SyncAction,
    pub reason: String,
}

/// A dry-run or executed plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncReport {
    pub dry_run: bool,
    pub decisions: Vec<SyncDecision>,
    pub operations: Vec<SyncOperation>,
}

impl SyncReport {
    /// Count of decisions for one action.
    pub fn count(&self, action: SyncAction) -> usize {
        self.decisions
            .iter()
            .filter(|decision| decision.action == action)
            .count()
    }

    pub fn push_count(&self) -> usize {
        self.count(SyncAction::Push)
    }

    pub fn pull_count(&self) -> usize {
        self.count(SyncAction::Pull)
    }

    pub fn remove_count(&self) -> usize {
        self.count(SyncAction::RemoveRemote)
    }

    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }

    /// One-line summary suitable for a dry-run report.
    pub fn summary(&self) -> String {
        format!(
            "{}: {} push, {} pull, {} remove, {} unchanged",
            if self.dry_run { "dry-run" } else { "applied" },
            self.push_count(),
            self.pull_count(),
            self.remove_count(),
            self.count(SyncAction::Unchanged)
        )
    }
}

/// Typed sync refusals.
#[derive(Debug)]
pub enum SyncError {
    /// Both sides changed (or both exist with no ancestor) and the newer side is not knowable.
    AmbiguousConflict {
        remote: String,
        reason: String,
    },
    /// A mapping is unsafe or malformed.
    InvalidMapping {
        mapping: String,
        reason: String,
    },
    /// A file changed between planning and execution.
    ConcurrentChange {
        path: String,
        reason: String,
    },
    /// The transport failed.
    Transport(String),
    Io(io::Error),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AmbiguousConflict { remote, reason } => {
                write!(
                    f,
                    "file sync conflict on {remote}: {reason}; refusing to overwrite either copy"
                )
            }
            Self::InvalidMapping { mapping, reason } => {
                write!(f, "invalid file sync mapping {mapping}: {reason}")
            }
            Self::ConcurrentChange { path, reason } => {
                write!(f, "file sync source {path} changed while syncing: {reason}")
            }
            Self::Transport(message) => write!(f, "file sync transport failed: {message}"),
            Self::Io(error) => write!(f, "file sync io error: {error}"),
        }
    }
}

impl std::error::Error for SyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for SyncError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Remote side operations. Implementations own path mapping, quoting and transport.
pub trait SyncTransport {
    fn list(&self) -> io::Result<Vec<RemoteFile>>;
    fn read(&self, remote: &str) -> io::Result<Vec<u8>>;
    fn write(&mut self, remote: &str, bytes: &[u8]) -> io::Result<()>;
    fn remove(&mut self, remote: &str) -> io::Result<()>;
}

/// A transport backed by a local directory (tests, a mounted remote, or a local mirror).
#[derive(Debug, Clone)]
pub struct LocalDirTransport {
    root: PathBuf,
}

impl LocalDirTransport {
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            root: root.as_ref().to_path_buf(),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, remote: &str) -> io::Result<PathBuf> {
        if !remote.starts_with('/') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "remote paths are POSIX and absolute",
            ));
        }
        let relative = remote.trim_start_matches('/');
        let mut path = self.root.clone();
        for component in relative.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "remote path contains a traversal component",
                ));
            }
            path.push(component);
        }
        Ok(path)
    }
}

impl SyncTransport for LocalDirTransport {
    fn list(&self) -> io::Result<Vec<RemoteFile>> {
        let mut files = Vec::new();
        if !self.root.exists() {
            return Ok(files);
        }
        collect_remote_files(&self.root, "", &mut files)?;
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }

    fn read(&self, remote: &str) -> io::Result<Vec<u8>> {
        fs::read(self.path_for(remote)?)
    }

    fn write(&mut self, remote: &str, bytes: &[u8]) -> io::Result<()> {
        let path = self.path_for(remote)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, bytes)
    }

    fn remove(&mut self, remote: &str) -> io::Result<()> {
        let path = self.path_for(remote)?;
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn collect_remote_files(
    directory: &Path,
    prefix: &str,
    files: &mut Vec<RemoteFile>,
) -> io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let remote = if prefix.is_empty() {
            format!("/{name}")
        } else {
            format!("{prefix}/{name}")
        };
        if file_type.is_dir() {
            collect_remote_files(&entry.path(), &remote, files)?;
        } else if file_type.is_file() {
            let metadata = entry.metadata()?;
            files.push(RemoteFile {
                path: remote,
                size: metadata.len(),
                modified: metadata.modified().ok(),
                digest: Some(file_digest(&entry.path())?),
            });
        }
    }
    Ok(())
}

/// The planner's answer for one mapping before paths are attached.
pub fn decide(
    pushed: Option<&str>,
    local: Option<&LocalFile>,
    remote: Option<&RemoteFile>,
) -> Result<(SyncAction, &'static str), SyncError> {
    let remote_path = remote.map(|file| file.path.as_str()).unwrap_or("");
    match (local, remote) {
        (None, None) => Ok((SyncAction::Unchanged, "neither side has the file")),
        (Some(local), None) => match pushed {
            None => Ok((SyncAction::Push, "new local file")),
            Some(pushed) if pushed != local.digest => Ok((
                SyncAction::Push,
                "local content changed and the remote copy is missing",
            )),
            Some(_) => Ok((
                SyncAction::Unchanged,
                "the remote copy was removed; a locally unchanged file is not re-uploaded",
            )),
        },
        (None, Some(_)) => match pushed {
            None => Ok((SyncAction::Pull, "new remote file")),
            Some(_) => Ok((SyncAction::RemoveRemote, "the local file was removed")),
        },
        (Some(local), Some(remote)) => {
            if remote.digest.as_deref() == Some(local.digest.as_str()) && remote.size == local.size
            {
                return Ok((SyncAction::Unchanged, "identical content"));
            }
            if pushed.is_none() {
                return Err(SyncError::AmbiguousConflict {
                    remote: remote_path.to_owned(),
                    reason: "first contact: both sides exist with different content and there is no common ancestor"
                        .to_owned(),
                });
            }
            let local_changed = pushed != Some(local.digest.as_str());
            let remote_changed = match (pushed, remote.digest.as_deref()) {
                (Some(pushed), Some(digest)) => pushed != digest,
                (Some(_), None) => true,
                (None, _) => true,
            };
            match (local_changed, remote_changed) {
                (false, false) => Ok((SyncAction::Unchanged, "neither side changed")),
                (true, false) => Ok((SyncAction::Push, "local content changed")),
                (false, true) => Ok((SyncAction::Pull, "remote content changed")),
                (true, true) => match (local.modified, remote.modified) {
                    (Some(local_time), Some(remote_time)) if local_time > remote_time => {
                        Ok((SyncAction::Push, "both changed; the local copy is newer"))
                    }
                    (Some(local_time), Some(remote_time)) if remote_time > local_time => {
                        Ok((SyncAction::Pull, "both changed; the remote copy is newer"))
                    }
                    (Some(_), Some(_)) => Err(SyncError::AmbiguousConflict {
                        remote: remote_path.to_owned(),
                        reason: "both sides changed and have the same modification time".to_owned(),
                    }),
                    _ => Err(SyncError::AmbiguousConflict {
                        remote: remote_path.to_owned(),
                        reason:
                            "both sides changed and their modification times cannot be compared"
                                .to_owned(),
                    }),
                },
            }
        }
    }
}

/// A two-way sync engine with a pushed-digest state map.
#[derive(Debug, Clone)]
pub struct FileSync {
    mappings: Vec<Mapping>,
    pushed: BTreeMap<String, String>,
}

impl FileSync {
    /// Build an engine. Duplicate remote or local paths are refused: one file, one decision.
    pub fn new(mappings: Vec<Mapping>) -> Result<Self, SyncError> {
        let mut remotes = BTreeMap::new();
        let mut locals = BTreeMap::new();
        for mapping in &mappings {
            if let Some(previous) = remotes.insert(mapping.remote.clone(), mapping.local.clone()) {
                return Err(SyncError::InvalidMapping {
                    mapping: mapping.remote.clone(),
                    reason: format!(
                        "remote path is mapped twice ({} and {})",
                        previous.display(),
                        mapping.local.display()
                    ),
                });
            }
            if let Some(previous) = locals.insert(mapping.local.clone(), mapping.remote.clone()) {
                return Err(SyncError::InvalidMapping {
                    mapping: mapping.local.display().to_string(),
                    reason: format!(
                        "local path is mapped to both {previous} and {}",
                        mapping.remote
                    ),
                });
            }
        }
        Ok(Self {
            mappings,
            pushed: BTreeMap::new(),
        })
    }

    pub fn mappings(&self) -> &[Mapping] {
        &self.mappings
    }

    /// Digest last committed for each remote path.
    pub fn pushed(&self) -> &BTreeMap<String, String> {
        &self.pushed
    }

    /// Plan without touching the transport or any file.
    pub fn plan(&self, transport: &dyn SyncTransport) -> Result<SyncReport, SyncError> {
        self.plan_internal(transport)
            .map(|(report, _observed)| report)
    }

    /// Plan and, unless `dry_run`, execute the transfers.
    ///
    /// State commits only after every operation succeeded. A failure restores the previous
    /// pushed-digest map so the next cycle retries the same work.
    pub fn sync(
        &mut self,
        transport: &mut dyn SyncTransport,
        dry_run: bool,
    ) -> Result<SyncReport, SyncError> {
        let (mut report, observed) = self.plan_internal(transport)?;
        report.dry_run = dry_run;
        if dry_run {
            return Ok(report);
        }
        let previous = self.pushed.clone();
        let result = (|| -> Result<(), SyncError> {
            for operation in &report.operations {
                match operation {
                    SyncOperation::Push {
                        local,
                        remote,
                        digest,
                    } => {
                        let bytes = fs::read(local).map_err(|error| {
                            SyncError::Io(io::Error::new(
                                error.kind(),
                                format!("reading {} for upload: {error}", local.display()),
                            ))
                        })?;
                        let actual = sha256_hex(&bytes);
                        if &actual != digest {
                            return Err(SyncError::ConcurrentChange {
                                path: local.display().to_string(),
                                reason: "the local bytes no longer match the planned digest"
                                    .to_owned(),
                            });
                        }
                        transport.write(remote, &bytes).map_err(|error| {
                            SyncError::Transport(format!("uploading {remote}: {error}"))
                        })?;
                        self.pushed.insert(remote.clone(), actual);
                    }
                    SyncOperation::Pull {
                        local,
                        remote,
                        digest,
                    } => {
                        let bytes = transport.read(remote).map_err(|error| {
                            SyncError::Transport(format!("downloading {remote}: {error}"))
                        })?;
                        let actual = sha256_hex(&bytes);
                        if digest.as_deref().is_some_and(|expected| expected != actual) {
                            return Err(SyncError::ConcurrentChange {
                                path: remote.clone(),
                                reason: "the remote bytes no longer match the planned digest"
                                    .to_owned(),
                            });
                        }
                        write_atomic(local, &bytes)?;
                        self.pushed.insert(remote.clone(), actual);
                    }
                    SyncOperation::RemoveRemote { remote } => {
                        transport.remove(remote).map_err(|error| {
                            SyncError::Transport(format!("removing {remote}: {error}"))
                        })?;
                        self.pushed.remove(remote);
                    }
                }
            }
            self.pushed.extend(observed);
            Ok(())
        })();
        if let Err(error) = result {
            self.pushed = previous;
            return Err(error);
        }
        Ok(report)
    }

    fn plan_internal(
        &self,
        transport: &dyn SyncTransport,
    ) -> Result<(SyncReport, BTreeMap<String, String>), SyncError> {
        let listed = transport
            .list()
            .map_err(|error| SyncError::Transport(format!("listing remote files: {error}")))?;
        let mut remote_by_path = BTreeMap::new();
        for remote in listed {
            if remote_by_path.insert(remote.path.clone(), remote).is_some() {
                return Err(SyncError::Transport(
                    "the transport listed one remote path twice".to_owned(),
                ));
            }
        }

        let mut decisions = Vec::with_capacity(self.mappings.len());
        let mut operations = Vec::new();
        let mut observed = BTreeMap::new();
        for mapping in &self.mappings {
            let local = local_state(&mapping.local)?;
            let remote = remote_by_path.remove(&mapping.remote);
            let (action, reason) = decide(
                self.pushed.get(&mapping.remote).map(String::as_str),
                local.as_ref(),
                remote.as_ref(),
            )?;
            if let (Some(local), Some(remote)) = (&local, &remote) {
                if remote.digest.as_deref() == Some(local.digest.as_str()) {
                    observed.insert(mapping.remote.clone(), local.digest.clone());
                }
            }
            decisions.push(SyncDecision {
                remote: mapping.remote.clone(),
                local: Some(mapping.local.clone()),
                action,
                reason: reason.to_owned(),
            });
            match action {
                SyncAction::Push => operations.push(SyncOperation::Push {
                    local: mapping.local.clone(),
                    remote: mapping.remote.clone(),
                    digest: local.expect("push decision has a local file").digest,
                }),
                SyncAction::Pull => operations.push(SyncOperation::Pull {
                    local: mapping.local.clone(),
                    remote: mapping.remote.clone(),
                    digest: remote.and_then(|file| file.digest),
                }),
                SyncAction::RemoveRemote => operations.push(SyncOperation::RemoveRemote {
                    remote: mapping.remote.clone(),
                }),
                SyncAction::Unchanged => {}
            }
        }
        // A pushed path whose mapping disappeared is removed from the remote; a foreign path is
        // never touched.
        for (remote, _) in remote_by_path {
            if self.pushed.contains_key(&remote) {
                decisions.push(SyncDecision {
                    remote: remote.clone(),
                    local: None,
                    action: SyncAction::RemoveRemote,
                    reason: "the mapping was removed".to_owned(),
                });
                operations.push(SyncOperation::RemoveRemote { remote });
            }
        }
        Ok((
            SyncReport {
                dry_run: true,
                decisions,
                operations,
            },
            observed,
        ))
    }
}

fn local_state(path: &Path) -> Result<Option<LocalFile>, SyncError> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(SyncError::Io(error)),
    };
    if metadata.file_type().is_symlink() {
        return Err(SyncError::InvalidMapping {
            mapping: path.display().to_string(),
            reason: "a symlinked local file is refused; sync never follows a link".to_owned(),
        });
    }
    if !metadata.is_file() {
        return Err(SyncError::InvalidMapping {
            mapping: path.display().to_string(),
            reason: "the local path is not a regular file".to_owned(),
        });
    }
    let digest = file_digest(path)?;
    Ok(Some(LocalFile {
        size: metadata.len(),
        modified: metadata.modified().ok(),
        digest,
    }))
}

fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), SyncError> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let temporary = parent.join(format!(
        ".{name}.hermes-sync-{:016x}",
        rand::random::<u64>()
    ));
    fs::write(&temporary, bytes)?;
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(SyncError::Io(error));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(digest: &str, modified_secs: u64) -> LocalFile {
        LocalFile {
            size: digest.len() as u64,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(modified_secs)),
            digest: digest.to_owned(),
        }
    }

    fn remote(digest: &str, modified_secs: u64) -> RemoteFile {
        RemoteFile {
            path: "/remote/x".to_owned(),
            size: digest.len() as u64,
            modified: Some(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(modified_secs)),
            digest: Some(digest.to_owned()),
        }
    }

    #[test]
    fn safe_task_ids_are_unchanged_and_unsafe_ones_are_injective() {
        assert_eq!(sanitize_task_id_for_path("task-1.2_x"), "task-1.2_x");
        assert_eq!(sanitize_task_id_for_path(""), "default");
        let dots = sanitize_task_id_for_path("..");
        assert_ne!(dots, "..");
        assert!(dots.starts_with("task-"), "{dots}");
        let colon = sanitize_task_id_for_path("a:b");
        let underscore = sanitize_task_id_for_path("a_b");
        assert_ne!(colon, underscore);
        assert!(colon.starts_with("a_b-"));
    }

    #[test]
    fn both_changed_newest_wins() {
        let (action, _) = decide(
            Some("old"),
            Some(&local("local-new", 20)),
            Some(&remote("remote-new", 10)),
        )
        .expect("decisive");
        assert_eq!(action, SyncAction::Push);
        let (action, _) = decide(
            Some("old"),
            Some(&local("local-new", 10)),
            Some(&remote("remote-new", 20)),
        )
        .expect("decisive");
        assert_eq!(action, SyncAction::Pull);
    }

    #[test]
    fn equal_mtimes_are_refused() {
        let error = decide(
            Some("old"),
            Some(&local("local-new", 20)),
            Some(&remote("remote-new", 20)),
        )
        .expect_err("ambiguous");
        assert!(matches!(error, SyncError::AmbiguousConflict { .. }));
    }

    #[test]
    fn first_contact_with_different_content_is_refused() {
        let error = decide(None, Some(&local("local", 20)), Some(&remote("remote", 10)))
            .expect_err("ambiguous");
        assert!(matches!(error, SyncError::AmbiguousConflict { .. }));
    }

    #[test]
    fn unchanged_local_and_remote_change_pulls() {
        let (action, _) = decide(
            Some("same"),
            Some(&local("same", 10)),
            Some(&remote("remote", 20)),
        )
        .expect("decisive");
        assert_eq!(action, SyncAction::Pull);
    }

    #[test]
    fn deletion_policy_removes_the_remote_copy_only() {
        let (action, _) = decide(Some("hash"), None, Some(&remote("hash", 10))).expect("decisive");
        assert_eq!(action, SyncAction::RemoveRemote);
        let (action, _) = decide(Some("hash"), Some(&local("hash", 10)), None).expect("decisive");
        assert_eq!(action, SyncAction::Unchanged);
        let (action, _) = decide(Some("hash"), Some(&local("newer", 10)), None).expect("decisive");
        assert_eq!(action, SyncAction::Push);
    }
}
