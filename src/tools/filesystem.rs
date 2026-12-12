//! Production filesystem tools (`read_file`, `write_file`, `patch`,
//! `search_files`) ported from the oracle's `tools/file_tools.py`.
//!
//! Workspace-root rule: one canonical root is captured when the production
//! registry is built. `production_registry_with_workspace` takes it
//! explicitly; the default `production_registry` resolves
//! `HERMES_WORKSPACE` (when set and non-empty) and otherwise the process
//! working directory, canonicalized. If no usable root exists the handlers
//! are registered with no root and fail closed. Relative paths join the
//! root; absolute paths, `..` escapes and symlink targets must stay under
//! it. Credential stores (`.env*`, `.ssh/`, `auth.json`, ...) and device or
//! other special files are always refused, even inside the root.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use serde_json::{json, Map, Value};

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};

/// Oracle `MAX_LINES` default and `read_file` schema maximum.
pub const DEFAULT_READ_LIMIT: usize = 2000;
/// Oracle registration `max_result_size_chars` for the file tools.
pub const MAX_READ_CHARS: usize = 100_000;
/// Oracle per-line clamp before `... [truncated]`.
pub const MAX_LINE_CHARS: usize = 2000;
/// Hard cap on files read/patched (metadata-checked before reading).
pub const MAX_READ_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Hard cap on `write_file` content bytes.
pub const MAX_WRITE_BYTES: usize = 1024 * 1024;
/// `search_files` per-file scan cap.
pub const MAX_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
/// `search_files` total scanned-bytes cap.
pub const MAX_SEARCH_SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// `search_files` files-read cap and clamped limit maximum.
pub const MAX_SEARCH_FILES_SCANNED: usize = 10_000;
pub const MAX_SEARCH_LIMIT: usize = 500;
pub const MAX_SEARCH_OFFSET: i64 = 100_000;
pub const MAX_CONTEXT_LINES: usize = 10;
/// Directory-listing entry cap (oracle `directory_listing` truncation).
pub const MAX_DIR_ENTRIES: usize = 500;
/// Stored search matches before the result is declared truncated.
pub const MAX_MATCHES_STORED: usize = 10_000;
/// Compiled regex program cap (expanded instruction count).
pub const MAX_REGEX_INSTRUCTIONS: usize = 10_000;
/// Characters of a line handed to the regex engine.
pub const MAX_REGEX_LINE_CHARS: usize = 8192;

const CREDENTIAL_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg", ".kube", ".docker", ".azure"];
const CREDENTIAL_BASENAMES: &[&str] = &[
    "auth.json",
    "auth.lock",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".anthropic_oauth.json",
    "google_oauth.json",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "authorized_keys",
    "credentials",
    ".envrc",
];
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".hg",
    ".svn",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "build",
    "dist",
    "vendor",
    "target",
];
const BINARY_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "tiff", "tif", "mp3", "wav", "flac", "ogg",
    "mp4", "mov", "avi", "webm", "mkv", "zip", "tar", "gz", "bz2", "xz", "7z", "rar", "pdf",
    "docx", "xlsx", "pptx", "doc", "xls", "ppt", "exe", "dll", "so", "dylib", "bin", "db",
    "sqlite", "sqlite3", "class", "pyc", "woff", "woff2", "ttf", "otf", "eot", "jar", "wasm",
    "dat",
];
const BLOCKED_DEVICE_PATHS: &[&str] = &[
    "/dev/null",
    "/dev/zero",
    "/dev/stdin",
    "/dev/stdout",
    "/dev/stderr",
    "/dev/random",
    "/dev/urandom",
    "/dev/full",
    "/dev/ptmx",
    "/dev/tty",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn handler_err(message: impl Into<String>) -> ToolError {
    ToolError::handler(message.into())
}

fn escape_err(raw: &str) -> ToolError {
    handler_err(format!(
        "path '{raw}' resolves outside the workspace root; filesystem tools are confined to the workspace"
    ))
}

fn credential_err(raw: &str) -> ToolError {
    handler_err(format!(
        "access denied: '{raw}' is a protected credential path and cannot be read or written by file tools"
    ))
}

/// Resolve the default production workspace root: `$HERMES_WORKSPACE` when
/// set and non-empty, else the process working directory. `None` (fail
/// closed) when neither canonicalizes to a directory.
pub(super) fn resolve_production_root() -> Option<PathBuf> {
    if let Ok(value) = std::env::var("HERMES_WORKSPACE") {
        if !value.trim().is_empty() {
            return canonical_dir(Path::new(value.trim()));
        }
    }
    std::env::current_dir()
        .ok()
        .and_then(|cwd| canonical_dir(&cwd))
}

fn canonical_dir(path: &Path) -> Option<PathBuf> {
    let canonical = fs::canonicalize(path).ok()?;
    if canonical.is_dir() {
        Some(canonical)
    } else {
        None
    }
}

#[derive(Clone)]
struct Workspace {
    root: Option<PathBuf>,
}

impl Workspace {
    fn require_root(&self) -> Result<PathBuf, ToolError> {
        self.root.clone().ok_or_else(|| {
            handler_err("no workspace root is configured for filesystem tools; refusing to access the filesystem unconfined")
        })
    }

    /// Lexically normalize `raw` under `root` without following symlinks.
    fn lexical(&self, root: &Path, raw: &str) -> Result<PathBuf, ToolError> {
        if raw.trim().is_empty() {
            return Err(handler_err("path must not be empty"));
        }
        if raw.contains('\0') {
            return Err(handler_err("path must not contain NUL bytes"));
        }
        let lower = raw.to_ascii_lowercase();
        if raw.starts_with("\\\\")
            || lower.starts_with("globalroot")
            || raw.starts_with("/dev/")
                && BLOCKED_DEVICE_PATHS
                    .iter()
                    .any(|device| raw.eq_ignore_ascii_case(device))
        {
            return Err(handler_err(format!(
                "access denied: '{raw}' is a device or NT-namespace path"
            )));
        }
        let owned: PathBuf;
        let raw_path: &Path = if raw == "~" || raw.starts_with("~/") {
            let home = std::env::var_os("HOME")
                .map(PathBuf::from)
                .ok_or_else(|| handler_err("cannot expand '~': HOME is not set"))?;
            owned = if raw == "~" {
                home
            } else {
                home.join(&raw[2..])
            };
            &owned
        } else {
            Path::new(raw)
        };
        let candidate = if raw_path.is_absolute() {
            raw_path.to_path_buf()
        } else {
            root.join(raw_path)
        };
        let mut normalized = PathBuf::new();
        for component in candidate.components() {
            match component {
                Component::RootDir => normalized.push(Path::new("/")),
                Component::CurDir => {}
                Component::ParentDir => {
                    if !normalized.pop() {
                        return Err(escape_err(raw));
                    }
                }
                Component::Normal(part) => normalized.push(part),
                Component::Prefix(prefix) => {
                    return Err(handler_err(format!(
                        "access denied: '{raw}' uses platform namespace prefix '{}'",
                        prefix.as_os_str().to_string_lossy()
                    )));
                }
            }
        }
        if !normalized.starts_with(root) {
            return Err(escape_err(raw));
        }
        Ok(normalized)
    }

    /// Resolve an existing path: canonicalize and prove it stays under root.
    fn resolve_existing(&self, root: &Path, raw: &str) -> Result<PathBuf, ToolError> {
        let lexical = self.lexical(root, raw)?;
        match fs::symlink_metadata(&lexical) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(handler_err(format!("file not found: '{raw}'")));
            }
            Err(error) => return Err(handler_err(format!("cannot stat '{raw}': {error}"))),
        }
        let canonical = fs::canonicalize(&lexical)
            .map_err(|_| handler_err(format!("file not found: '{raw}'")))?;
        if !canonical.starts_with(root) {
            return Err(escape_err(raw));
        }
        if is_credential_path(&lexical) || is_credential_path(&canonical) {
            return Err(credential_err(raw));
        }
        let metadata = fs::metadata(&canonical)
            .map_err(|error| handler_err(format!("cannot stat '{raw}': {error}")))?;
        if is_special(metadata.file_type()) {
            return Err(handler_err(format!(
                "access denied: '{raw}' is a device or special file"
            )));
        }
        Ok(canonical)
    }
}

fn is_special(file_type: fs::FileType) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        file_type.is_fifo()
            || file_type.is_socket()
            || file_type.is_block_device()
            || file_type.is_char_device()
    }
    #[cfg(not(unix))]
    {
        let _ = file_type;
        false
    }
}

fn is_credential_basename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if CREDENTIAL_BASENAMES.contains(&lower.as_str()) {
        return true;
    }
    if lower == ".env" {
        return true;
    }
    if let Some(rest) = lower.strip_prefix(".env.") {
        return !matches!(rest, "example" | "sample" | "template" | "dist");
    }
    false
}

fn is_credential_path(path: &Path) -> bool {
    let mut previous: Option<String> = None;
    for component in path.components() {
        if let Component::Normal(part) = component {
            let name = part.to_string_lossy().to_ascii_lowercase();
            if CREDENTIAL_DIRS.contains(&name.as_str()) {
                return true;
            }
            if previous.as_deref() == Some(".config") && matches!(name.as_str(), "gh" | "gcloud") {
                return true;
            }
            previous = Some(name);
        }
    }
    path.file_name()
        .map(|name| is_credential_basename(&name.to_string_lossy()))
        .unwrap_or(false)
}

fn is_binary_extension(path: &Path) -> bool {
    path.extension()
        .map(|ext| {
            BINARY_EXTENSIONS
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        })
        .unwrap_or(false)
}

fn display_rel(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(rel) if rel.as_os_str().is_empty() => ".".to_owned(),
        Ok(rel) => rel.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().replace('\\', "/"),
    }
}

fn arg_str(arguments: &Value, name: &str) -> Option<String> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn arg_i64(arguments: &Value, name: &str) -> Option<i64> {
    arguments.get(name).and_then(Value::as_i64)
}

fn read_text_file(path: &Path, raw: &str) -> Result<String, ToolError> {
    if is_binary_extension(path) {
        return Err(handler_err(format!(
            "'{raw}' has a binary extension and cannot be read as text"
        )));
    }
    let bytes =
        fs::read(path).map_err(|error| handler_err(format!("cannot read '{raw}': {error}")))?;
    if bytes.contains(&0) {
        return Err(handler_err(format!(
            "'{raw}' appears to be binary (contains NUL bytes) and cannot be read as text"
        )));
    }
    String::from_utf8(bytes).map_err(|_| {
        handler_err(format!(
            "'{raw}' is not valid UTF-8 text and cannot be read as text"
        ))
    })
}

fn atomic_write(final_path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let parent = final_path
        .parent()
        .ok_or_else(|| handler_err("resolved path has no parent directory"))?;
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".hermes-fs-tmp-{}-{unique}", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, final_path)
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temp);
        return Err(handler_err(format!(
            "cannot write '{}': {error}",
            final_path.display()
        )));
    }
    Ok(())
}

/// Civil `(year, month, day)` for days since the Unix epoch (UTC).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100 + yoe / 400);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

fn format_mtime(time: SystemTime) -> String {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(duration) => {
            let secs = duration.as_secs() as i64;
            let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
            let within = secs.rem_euclid(86_400);
            format!(
                "{year:04}-{month:02}-{day:02} {:02}:{:02}",
                within / 3600,
                (within % 3600) / 60
            )
        }
        Err(_) => "-".to_owned(),
    }
}

fn directory_listing(root: &Path, dir: &Path) -> Result<Value, ToolError> {
    let reader = fs::read_dir(dir).map_err(|error| {
        handler_err(format!(
            "cannot list directory '{}': {error}",
            dir.display()
        ))
    })?;
    let mut entries: Vec<fs::DirEntry> = Vec::new();
    for entry in reader {
        let entry =
            entry.map_err(|error| handler_err(format!("cannot list directory: {error}")))?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if is_credential_basename(&name) || CREDENTIAL_DIRS.contains(&name.as_str()) {
            continue;
        }
        entries.push(entry);
    }
    entries.sort_by(|a, b| {
        let a_dir = a.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let b_dir = b.file_type().map(|t| t.is_dir()).unwrap_or(false);
        b_dir
            .cmp(&a_dir)
            .then_with(|| a.file_name().cmp(&b.file_name()))
    });
    let total = entries.len();
    let mut rows = vec![format!("{total} entries")];
    for entry in entries.iter().take(MAX_DIR_ENTRIES) {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path).ok();
        let size = metadata.as_ref().map(|m| m.len()).unwrap_or(0);
        let mtime = metadata
            .as_ref()
            .and_then(|m| m.modified().ok())
            .map(format_mtime)
            .unwrap_or_else(|| "-".to_owned());
        let file_type = entry.file_type().ok();
        let mut name = entry.file_name().to_string_lossy().into_owned();
        let is_link = file_type.map(|t| t.is_symlink()).unwrap_or(false);
        if file_type.map(|t| t.is_dir()).unwrap_or(false) {
            name.push('/');
        }
        if is_link {
            if let Ok(target) = fs::read_link(&path) {
                name.push_str(&format!(" -> {}", target.to_string_lossy()));
            }
        }
        rows.push(format!("{size:>10}  {mtime}  {name}"));
    }
    let mut result = Map::new();
    result.insert("path".to_owned(), json!(display_rel(root, dir)));
    result.insert("is_directory".to_owned(), json!(true));
    result.insert("total_entries".to_owned(), json!(total));
    result.insert("content".to_owned(), json!(rows.join("\n")));
    if total > MAX_DIR_ENTRIES {
        result.insert("truncated".to_owned(), json!(true));
        result.insert(
            "hint".to_owned(),
            json!(format!(
                "Directory listing truncated at {MAX_DIR_ENTRIES} of {total} entries"
            )),
        );
    }
    Ok(Value::Object(result))
}

fn read_file_handler(
    workspace: &Arc<Workspace>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let root = workspace.require_root()?;
    let raw = arg_str(arguments, "path")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: path"))?;
    let offset = arg_i64(arguments, "offset").unwrap_or(1);
    let limit = arg_i64(arguments, "limit")
        .unwrap_or(DEFAULT_READ_LIMIT as i64)
        .clamp(1, DEFAULT_READ_LIMIT as i64) as usize;
    let resolved = workspace.resolve_existing(&root, &raw)?;
    let metadata = fs::metadata(&resolved)
        .map_err(|error| handler_err(format!("cannot stat '{raw}': {error}")))?;
    if metadata.is_dir() {
        return directory_listing(&root, &resolved);
    }
    if metadata.len() > MAX_READ_FILE_BYTES {
        return Err(handler_err(format!(
            "file '{raw}' is too large to read ({} bytes exceeds the {} byte cap)",
            metadata.len(),
            MAX_READ_FILE_BYTES
        )));
    }
    let content = read_text_file(&resolved, &raw)?;
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let (start, count) = if offset < 0 {
        let tail = usize::try_from(offset.unsigned_abs()).unwrap_or(usize::MAX);
        let served = tail.min(limit).min(total_lines);
        (total_lines - served, served)
    } else if total_lines == 0 {
        (0, 0)
    } else {
        let start1 = usize::try_from(offset.max(1)).unwrap_or(1);
        if start1 > total_lines {
            (total_lines, 0)
        } else {
            (start1 - 1, limit.min(total_lines - (start1 - 1)))
        }
    };
    let mut truncated_lines = false;
    let mut formatted_lines: Vec<String> = Vec::with_capacity(count);
    for (index, line) in lines[start..start + count]
        .iter()
        .enumerate()
        .map(|(i, line)| (start + i, *line))
    {
        let display = if line.chars().count() > MAX_LINE_CHARS {
            truncated_lines = true;
            format!(
                "{}... [truncated]",
                line.chars().take(MAX_LINE_CHARS).collect::<String>()
            )
        } else {
            line.to_owned()
        };
        formatted_lines.push(format!("{}|{display}", index + 1));
    }
    let mut formatted = formatted_lines.join("\n");
    let end_line = start + count;
    let mut truncated = end_line < total_lines;
    let mut truncated_by: Option<Value> = None;
    let mut next_offset: Option<Value> = None;
    let mut hint: Option<String> = if truncated {
        Some(format!(
            "Use offset={} to continue reading (showing {}-{} of {} lines)",
            end_line + 1,
            start + 1,
            end_line,
            total_lines
        ))
    } else {
        None
    };
    let budget = (MAX_READ_CHARS).min((context.max_result_bytes() / 2).max(1024));
    if formatted.len() > budget && !formatted.is_empty() {
        let cut = formatted[..budget.min(formatted.len())]
            .rfind('\n')
            .unwrap_or(0);
        let (kept, kept_lines) = if cut == 0 {
            truncated_lines = true;
            let clamped: String = formatted.chars().take(budget).collect();
            (clamped, 0usize)
        } else {
            let kept = formatted[..cut].to_owned();
            let lines = kept.matches('\n').count() + 1;
            (kept, lines)
        };
        let full_len = formatted.len();
        formatted = kept;
        truncated = true;
        truncated_by = Some(json!("bytes"));
        let next = start + kept_lines + 1;
        next_offset = Some(json!(next));
        hint = Some(format!(
            "Partial read (first {} of {full_len} chars). Use offset={next} to continue.",
            formatted.len()
        ));
    }
    let _ = &truncated_lines;
    let mut result = Map::new();
    result.insert("content".to_owned(), json!(formatted));
    result.insert("total_lines".to_owned(), json!(total_lines));
    result.insert("file_size".to_owned(), json!(metadata.len()));
    result.insert("truncated".to_owned(), json!(truncated));
    if truncated_lines {
        result.insert("truncated_lines".to_owned(), json!(true));
    }
    if let Some(value) = truncated_by {
        result.insert("truncated_by".to_owned(), value);
    }
    if let Some(value) = next_offset {
        result.insert("next_offset".to_owned(), value);
    }
    if let Some(value) = hint {
        result.insert("hint".to_owned(), json!(value));
    }
    Ok(Value::Object(result))
}

struct WritePrep {
    existing_final: Option<PathBuf>,
    parent_lexical: PathBuf,
    file_name: std::ffi::OsString,
    dirs_created: bool,
}

fn prepare_write(workspace: &Workspace, root: &Path, raw: &str) -> Result<WritePrep, ToolError> {
    let lexical = workspace.lexical(root, raw)?;
    if is_credential_path(&lexical) {
        return Err(credential_err(raw));
    }
    let file_name = lexical
        .file_name()
        .map(|name| name.to_os_string())
        .ok_or_else(|| handler_err(format!("path '{raw}' does not name a file")))?;
    let parent_lexical = lexical
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| root.to_path_buf());
    if fs::symlink_metadata(&lexical).is_ok() {
        let canonical = fs::canonicalize(&lexical)
            .map_err(|_| handler_err(format!("path '{raw}' is a dangling symlink")))?;
        if !canonical.starts_with(root) {
            return Err(escape_err(raw));
        }
        if is_credential_path(&canonical) {
            return Err(credential_err(raw));
        }
        let metadata = fs::metadata(&canonical)
            .map_err(|error| handler_err(format!("cannot stat '{raw}': {error}")))?;
        if metadata.is_dir() {
            return Err(handler_err(format!("'{raw}' is a directory")));
        }
        if is_special(metadata.file_type()) {
            return Err(handler_err(format!(
                "access denied: '{raw}' is a device or special file"
            )));
        }
        return Ok(WritePrep {
            existing_final: Some(canonical),
            parent_lexical,
            file_name,
            dirs_created: false,
        });
    }
    // Nearest existing ancestor must canonicalize inside the root before
    // any directories are created through it.
    let mut ancestor = parent_lexical.clone();
    while fs::symlink_metadata(&ancestor).is_err() {
        ancestor = ancestor.parent().map(Path::to_path_buf).ok_or_else(|| {
            handler_err(format!(
                "path '{raw}' has no existing ancestor inside the workspace"
            ))
        })?;
    }
    let dirs_created = ancestor != parent_lexical;
    let canonical_ancestor = fs::canonicalize(&ancestor)
        .map_err(|error| handler_err(format!("cannot resolve parent of '{raw}': {error}")))?;
    if !canonical_ancestor.starts_with(root) {
        return Err(escape_err(raw));
    }
    if !canonical_ancestor.is_dir() {
        return Err(handler_err(format!("parent of '{raw}' is not a directory")));
    }
    Ok(WritePrep {
        existing_final: None,
        parent_lexical,
        file_name,
        dirs_created,
    })
}

fn finish_write_target(root: &Path, raw: &str, prep: &WritePrep) -> Result<PathBuf, ToolError> {
    if let Some(existing) = &prep.existing_final {
        return Ok(existing.clone());
    }
    fs::create_dir_all(&prep.parent_lexical).map_err(|error| {
        handler_err(format!(
            "cannot create parent directories for '{raw}': {error}"
        ))
    })?;
    let canonical_parent = fs::canonicalize(&prep.parent_lexical)
        .map_err(|error| handler_err(format!("cannot resolve parent of '{raw}': {error}")))?;
    if !canonical_parent.starts_with(root) {
        return Err(escape_err(raw));
    }
    let final_path = canonical_parent.join(&prep.file_name);
    if is_credential_path(&final_path) {
        return Err(credential_err(raw));
    }
    Ok(final_path)
}

fn write_file_handler(
    workspace: &Arc<Workspace>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let root = workspace.require_root()?;
    let raw = arg_str(arguments, "path")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: path"))?;
    let content = arg_str(arguments, "content")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: content"))?;
    // Validate confinement and size before creating any directories so a
    // refused write leaves the tree unchanged.
    let prep = prepare_write(workspace, &root, &raw)?;
    if content.len() > MAX_WRITE_BYTES {
        return Err(handler_err(format!(
            "content for '{raw}' is {} bytes, exceeding the {MAX_WRITE_BYTES} byte write cap",
            content.len()
        )));
    }
    if content.contains('\0') {
        return Err(handler_err(format!(
            "content for '{raw}' contains NUL bytes and appears to be binary; refusing to write"
        )));
    }
    let final_path = finish_write_target(&root, &raw, &prep)?;
    atomic_write(&final_path, content.as_bytes())?;
    let verified = fs::read(&final_path)
        .map(|bytes| bytes == content.as_bytes())
        .unwrap_or(false);
    if !verified {
        return Err(handler_err(format!(
            "write verification failed for '{raw}': on-disk content does not match"
        )));
    }
    let resolved = final_path.to_string_lossy().into_owned();
    let mut result = Map::new();
    result.insert("bytes_written".to_owned(), json!(content.len()));
    result.insert("dirs_created".to_owned(), json!(prep.dirs_created));
    result.insert("verified".to_owned(), json!(true));
    result.insert("resolved_path".to_owned(), json!(resolved.clone()));
    result.insert("files_modified".to_owned(), json!([resolved]));
    Ok(Value::Object(result))
}

fn unified_diff(old: &str, new: &str, rel: &str) -> String {
    let old_lines: Vec<&str> = old.lines().collect();
    let new_lines: Vec<&str> = new.lines().collect();
    let header = format!("--- a/{rel}\n+++ b/{rel}\n");
    if old_lines.len().saturating_mul(new_lines.len()) > 4_000_000 {
        return format!("{header}@@ diff omitted for large file @@\n");
    }
    #[derive(Clone, Copy, PartialEq)]
    enum Op {
        Equal(usize, usize),
        Delete(usize),
        Insert(usize),
    }
    let (n, m) = (old_lines.len(), new_lines.len());
    let mut lcs = vec![vec![0u32; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if old_lines[i] == new_lines[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut ops: Vec<Op> = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n && j < m {
        if old_lines[i] == new_lines[j] {
            ops.push(Op::Equal(i, j));
            i += 1;
            j += 1;
        } else if lcs[i + 1][j] >= lcs[i][j + 1] {
            ops.push(Op::Delete(i));
            i += 1;
        } else {
            ops.push(Op::Insert(j));
            j += 1;
        }
    }
    while i < n {
        ops.push(Op::Delete(i));
        i += 1;
    }
    while j < m {
        ops.push(Op::Insert(j));
        j += 1;
    }
    let context = 3usize;
    let changes: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter(|(_, op)| !matches!(op, Op::Equal(..)))
        .map(|(index, _)| index)
        .collect();
    if changes.is_empty() {
        return header;
    }
    let mut out = header;
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut group_start = changes[0].saturating_sub(context);
    let mut prev_end = changes[0] + 1 + context;
    for &change in &changes[1..] {
        let start = change.saturating_sub(context);
        let end = (change + 1 + context).min(ops.len());
        if start <= prev_end {
            prev_end = prev_end.max(end);
        } else {
            groups.push((group_start, prev_end.min(ops.len())));
            group_start = start;
            prev_end = end;
        }
    }
    groups.push((group_start, prev_end.min(ops.len())));
    for (start_idx, end_idx) in groups {
        let mut old_before = 0usize;
        let mut new_before = 0usize;
        for op in &ops[..start_idx] {
            match op {
                Op::Equal(..) => {
                    old_before += 1;
                    new_before += 1;
                }
                Op::Delete(_) => old_before += 1,
                Op::Insert(_) => new_before += 1,
            }
        }
        let mut old_count = 0usize;
        let mut new_count = 0usize;
        for op in &ops[start_idx..end_idx] {
            match op {
                Op::Equal(..) => {
                    old_count += 1;
                    new_count += 1;
                }
                Op::Delete(_) => old_count += 1,
                Op::Insert(_) => new_count += 1,
            }
        }
        fn range(start_before: usize, count: usize) -> String {
            if count == 1 {
                format!("{}", start_before + 1)
            } else if count == 0 {
                format!("{start_before},0")
            } else {
                format!("{},{}", start_before + 1, count)
            }
        }
        out.push_str(&format!(
            "@@ -{} +{} @@\n",
            range(old_before, old_count),
            range(new_before, new_count)
        ));
        for op in &ops[start_idx..end_idx] {
            match op {
                Op::Equal(old_index, _) => out.push_str(&format!(" {}\n", old_lines[*old_index])),
                Op::Delete(old_index) => out.push_str(&format!("-{}\n", old_lines[*old_index])),
                Op::Insert(new_index) => out.push_str(&format!("+{}\n", new_lines[*new_index])),
            }
        }
    }
    out
}

fn patch_handler(
    workspace: &Arc<Workspace>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let root = workspace.require_root()?;
    let raw = arg_str(arguments, "path")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: path"))?;
    let old_string = arg_str(arguments, "old_string")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: old_string"))?;
    let new_string = arg_str(arguments, "new_string")
        .ok_or_else(|| ToolError::invalid_argument("missing required argument: new_string"))?;
    let replace_all = arguments
        .get("replace_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if old_string.is_empty() {
        return Err(handler_err("patch failed: old_string must not be empty"));
    }
    if old_string == new_string {
        return Err(handler_err(
            "patch failed: new_string must differ from old_string",
        ));
    }
    let resolved = workspace.resolve_existing(&root, &raw)?;
    let metadata = fs::metadata(&resolved)
        .map_err(|error| handler_err(format!("cannot stat '{raw}': {error}")))?;
    if metadata.is_dir() {
        return Err(handler_err(format!("'{raw}' is a directory")));
    }
    if metadata.len() > MAX_READ_FILE_BYTES {
        return Err(handler_err(format!(
            "file '{raw}' is too large to patch ({} bytes exceeds the {} byte cap)",
            metadata.len(),
            MAX_READ_FILE_BYTES
        )));
    }
    let content = read_text_file(&resolved, &raw)?;
    let occurrences = content.matches(&old_string).count();
    if occurrences == 0 {
        return Err(handler_err(format!(
            "patch failed: old_string not found in '{raw}' (exact match required); file unchanged"
        )));
    }
    if occurrences > 1 && !replace_all {
        return Err(handler_err(format!(
            "patch failed: old_string occurs {occurrences} times in '{raw}'; ambiguous without replace_all=true; file unchanged"
        )));
    }
    let new_content = if replace_all {
        content.replace(&old_string, &new_string)
    } else {
        content.replacen(&old_string, &new_string, 1)
    };
    if new_content.len() > MAX_READ_FILE_BYTES as usize {
        return Err(handler_err(format!(
            "patched content for '{raw}' exceeds the {} byte cap; file unchanged",
            MAX_READ_FILE_BYTES
        )));
    }
    let diff = unified_diff(&content, &new_content, &display_rel(&root, &resolved));
    // All failure modes above return before any write, so a failed patch
    // never partially modifies the file.
    atomic_write(&resolved, new_content.as_bytes())?;
    let verified = fs::read(&resolved)
        .map(|bytes| bytes == new_content.as_bytes())
        .unwrap_or(false);
    if !verified {
        return Err(handler_err(format!(
            "patch verification failed for '{raw}': on-disk content does not match"
        )));
    }
    let mut result = Map::new();
    result.insert("success".to_owned(), json!(true));
    result.insert("diff".to_owned(), json!(diff));
    result.insert(
        "files_modified".to_owned(),
        json!([resolved.to_string_lossy().into_owned()]),
    );
    Ok(Value::Object(result))
}

#[derive(Clone)]
struct Candidate {
    path: PathBuf,
    rel: String,
    mtime: Option<SystemTime>,
}

#[derive(Clone)]
struct MatchRow {
    rel: String,
    line_no: usize,
    content: String,
}

fn add_search_extras(result: &mut Map<String, Value>, truncated: bool, omitted: usize) {
    if truncated {
        result.insert("truncated".to_owned(), json!(true));
        result.insert("total_count_is_lower_bound".to_owned(), json!(true));
    }
    if omitted > 0 {
        result.insert(
            "_omitted".to_owned(),
            json!(format!(
                "{omitted} result(s) omitted because they target credential, token, cache, or secret-bearing environment files."
            )),
        );
    }
}

fn expand_context(
    page: &[MatchRow],
    candidates: &[Candidate],
    context_lines: usize,
) -> Vec<MatchRow> {
    let mut order: Vec<String> = Vec::new();
    let mut by_file: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for row in page {
        if !by_file.contains_key(&row.rel) {
            order.push(row.rel.clone());
        }
        by_file
            .entry(row.rel.clone())
            .or_default()
            .push(row.line_no);
    }
    let mut rows = Vec::new();
    for rel in order {
        let Some(candidate) = candidates.iter().find(|c| c.rel == rel) else {
            continue;
        };
        let Ok(bytes) = fs::read(&candidate.path) else {
            continue;
        };
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let mut intervals: Vec<(usize, usize)> = Vec::new();
        for line_no in &by_file[&rel] {
            let start = line_no.saturating_sub(context_lines).max(1);
            let end = (*line_no + context_lines).min(lines.len());
            match intervals.last_mut() {
                Some((_, prev_end)) if start <= *prev_end + 1 => {
                    *prev_end = (*prev_end).max(end);
                }
                _ => intervals.push((start, end)),
            }
        }
        for (start, end) in intervals {
            for line_no in start..=end {
                if let Some(content) = lines.get(line_no - 1) {
                    rows.push(MatchRow {
                        rel: rel.clone(),
                        line_no,
                        content: (*content).to_owned(),
                    });
                }
            }
        }
    }
    rows
}

fn search_files_handler(
    workspace: &Arc<Workspace>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let root = workspace.require_root()?;
    let pattern = arg_str(arguments, "pattern").unwrap_or_default();
    let target_raw = arg_str(arguments, "target").unwrap_or_else(|| "content".to_owned());
    let target = match target_raw.as_str() {
        "grep" => "content",
        "find" => "files",
        other => other,
    };
    let output_mode = arg_str(arguments, "output_mode").unwrap_or_else(|| "content".to_owned());
    let order = arg_str(arguments, "order").unwrap_or_else(|| "discovery".to_owned());
    let limit = arg_i64(arguments, "limit")
        .unwrap_or(50)
        .clamp(1, MAX_SEARCH_LIMIT as i64) as usize;
    let offset = arg_i64(arguments, "offset")
        .unwrap_or(0)
        .clamp(0, MAX_SEARCH_OFFSET) as usize;
    let context_lines = arg_i64(arguments, "context")
        .unwrap_or(0)
        .clamp(0, MAX_CONTEXT_LINES as i64) as usize;
    let file_glob = arg_str(arguments, "file_glob");
    let path_raw = arg_str(arguments, "path").unwrap_or_else(|| ".".to_owned());
    if target != "files" && pattern.is_empty() {
        return Err(handler_err(
            "search_files is missing required argument(s): pattern. The tool was NOT invoked. A content search needs text or a regex to look for; to list files use target='files'.",
        ));
    }
    if pattern.len() > 8192 {
        return Err(handler_err("search pattern exceeds the 8192 byte cap"));
    }
    let regex = if target == "files" {
        None
    } else {
        Some(
            Regex::new(&pattern)
                .map_err(|error| handler_err(format!("invalid regex '{pattern}': {error}")))?,
        )
    };
    let resolved = workspace.resolve_existing(&root, &path_raw)?;
    let metadata = fs::metadata(&resolved)
        .map_err(|error| handler_err(format!("cannot stat '{path_raw}': {error}")))?;
    let mut candidates: Vec<Candidate> = Vec::new();
    let mut omitted: usize = 0;
    let mut scan_truncated = false;
    if metadata.is_file() {
        let rel = display_rel(&root, &resolved);
        let basename = resolved
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let glob_ok = file_glob
            .as_deref()
            .map(|glob| glob.is_empty() || glob_match(glob, &rel, &basename))
            .unwrap_or(true);
        if glob_ok {
            candidates.push(Candidate {
                path: resolved.clone(),
                rel,
                mtime: metadata.modified().ok(),
            });
        }
    } else if metadata.is_dir() {
        let root_rel = display_rel(&root, &resolved);
        let mut stack: Vec<(PathBuf, String, usize)> = vec![(resolved.clone(), root_rel, 0)];
        let mut visited: usize = 0;
        'walk: while let Some((dir, rel_prefix, depth)) = stack.pop() {
            let Ok(reader) = fs::read_dir(&dir) else {
                scan_truncated = true;
                continue;
            };
            let mut entries: Vec<fs::DirEntry> = Vec::new();
            for entry in reader {
                match entry {
                    Ok(entry) => entries.push(entry),
                    Err(_) => scan_truncated = true,
                }
            }
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                visited += 1;
                if visited > 50_000 {
                    scan_truncated = true;
                    break 'walk;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                let child_rel = if rel_prefix == "." {
                    name.clone()
                } else {
                    format!("{rel_prefix}/{name}")
                };
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_symlink() {
                    continue;
                }
                if file_type.is_dir() {
                    if IGNORED_DIRS.contains(&name.as_str())
                        || CREDENTIAL_DIRS.contains(&name.as_str())
                        || name.starts_with('.')
                    {
                        continue;
                    }
                    if depth + 1 > 32 {
                        scan_truncated = true;
                        continue;
                    }
                    stack.push((entry.path(), child_rel, depth + 1));
                } else if file_type.is_file() {
                    if is_credential_basename(&name) {
                        omitted += 1;
                        continue;
                    }
                    if name.starts_with('.') {
                        continue;
                    }
                    if let Some(glob) = file_glob.as_deref() {
                        if !glob.is_empty() && !glob_match(glob, &child_rel, &name) {
                            continue;
                        }
                    }
                    candidates.push(Candidate {
                        path: entry.path(),
                        rel: child_rel,
                        mtime: entry.metadata().ok().and_then(|m| m.modified().ok()),
                    });
                }
            }
        }
    } else {
        return Err(handler_err(format!(
            "'{path_raw}' is neither a file nor a directory"
        )));
    }
    if order == "modified" {
        candidates.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| a.rel.cmp(&b.rel)));
    } else {
        candidates.sort_by(|a, b| a.rel.cmp(&b.rel));
    }
    let mut result = Map::new();
    if target == "files" {
        let matched: Vec<String> = candidates
            .iter()
            .filter(|candidate| {
                if pattern.is_empty() {
                    return true;
                }
                let basename = candidate.rel.rsplit('/').next().unwrap_or("");
                glob_match(&pattern, &candidate.rel, basename)
            })
            .map(|candidate| candidate.rel.clone())
            .collect();
        let total = matched.len();
        let end = (offset + limit).min(total);
        let page: Vec<Value> = matched
            .get(offset..end)
            .unwrap_or(&[])
            .iter()
            .map(|rel| json!(rel))
            .collect();
        result.insert("total_count".to_owned(), json!(total));
        result.insert("files".to_owned(), Value::Array(page));
        let truncated = scan_truncated || end < total;
        add_search_extras(&mut result, truncated, omitted);
        return Ok(Value::Object(result));
    }
    let regex = regex.expect("content search compiles a regex above");
    let mut matched_lines: Vec<MatchRow> = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut files_in_order: Vec<String> = Vec::new();
    let mut scanned_files: usize = 0;
    let mut scanned_bytes: u64 = 0;
    'scan: for candidate in &candidates {
        if matched_lines.len() >= MAX_MATCHES_STORED {
            scan_truncated = true;
            break;
        }
        let Ok(meta) = fs::metadata(&candidate.path) else {
            scan_truncated = true;
            continue;
        };
        if meta.len() > MAX_SEARCH_FILE_BYTES {
            continue;
        }
        scanned_bytes += meta.len();
        if scanned_bytes > MAX_SEARCH_SCAN_BYTES {
            scan_truncated = true;
            break;
        }
        scanned_files += 1;
        if scanned_files > MAX_SEARCH_FILES_SCANNED {
            scan_truncated = true;
            break;
        }
        let Ok(bytes) = fs::read(&candidate.path) else {
            scan_truncated = true;
            continue;
        };
        let sniff_len = bytes.len().min(8192);
        if bytes[..sniff_len].contains(&0) {
            continue;
        }
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        for (index, line) in text.lines().enumerate() {
            if regex.is_match(line) {
                let count = counts.entry(candidate.rel.clone()).or_insert(0);
                if *count == 0 {
                    files_in_order.push(candidate.rel.clone());
                }
                *count += 1;
                if matched_lines.len() < MAX_MATCHES_STORED {
                    matched_lines.push(MatchRow {
                        rel: candidate.rel.clone(),
                        line_no: index + 1,
                        content: line.to_owned(),
                    });
                } else {
                    scan_truncated = true;
                    break 'scan;
                }
            }
        }
    }
    let total_count: usize = counts.values().sum();
    match output_mode.as_str() {
        "count" => {
            result.insert("total_count".to_owned(), json!(total_count));
            result.insert("counts".to_owned(), json!(counts));
            add_search_extras(&mut result, scan_truncated, omitted);
        }
        "files_only" => {
            let end = (offset + limit).min(files_in_order.len());
            let page: Vec<Value> = files_in_order
                .get(offset..end)
                .unwrap_or(&[])
                .iter()
                .map(|rel| json!(rel))
                .collect();
            result.insert("total_count".to_owned(), json!(total_count));
            result.insert("files".to_owned(), Value::Array(page));
            let truncated = scan_truncated || end < files_in_order.len();
            add_search_extras(&mut result, truncated, omitted);
        }
        _ => {
            let end = (offset + limit).min(matched_lines.len());
            let page = matched_lines.get(offset..end).unwrap_or(&[]);
            let rows = if context_lines == 0 {
                page.to_vec()
            } else {
                expand_context(page, &candidates, context_lines)
            };
            result.insert("total_count".to_owned(), json!(total_count));
            if !rows.is_empty() {
                let matches: Vec<Value> = rows
                    .iter()
                    .map(|row| {
                        json!({
                            "path": row.rel,
                            "line": row.line_no,
                            "content": row.content,
                        })
                    })
                    .collect();
                result.insert("matches".to_owned(), Value::Array(matches));
                if rows.len() >= 5 {
                    let mut text = String::new();
                    let mut current: Option<&str> = None;
                    for row in &rows {
                        if current != Some(row.rel.as_str()) {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&row.rel);
                            current = Some(row.rel.as_str());
                        }
                        text.push_str(&format!("\n  {}: {}", row.line_no, row.content.trim_end()));
                    }
                    result.insert(
                        "matches_format".to_owned(),
                        json!("path-grouped: each file path on its own line, followed by indented '<line>: <content>' rows for matches in that file"),
                    );
                    result.insert("matches_text".to_owned(), json!(text));
                }
            }
            let truncated = scan_truncated || end < matched_lines.len();
            add_search_extras(&mut result, truncated, omitted);
        }
    }
    Ok(Value::Object(result))
}

// ---------------------------------------------------------------------------
// Glob matching (`*`, `?`, `[...]`, `**` treated as `*` over the path).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum GlobToken {
    Star,
    AnyOne,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

fn tokenize_glob(pattern: &str) -> Option<Vec<GlobToken>> {
    let chars: Vec<char> = pattern.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                while i < chars.len() && chars[i] == '*' {
                    i += 1;
                }
                tokens.push(GlobToken::Star);
            }
            '?' => {
                tokens.push(GlobToken::AnyOne);
                i += 1;
            }
            '[' => {
                i += 1;
                let mut negated = false;
                if i < chars.len() && (chars[i] == '!' || chars[i] == '^') {
                    negated = true;
                    i += 1;
                }
                let mut ranges = Vec::new();
                let mut first = true;
                while i < chars.len() && (chars[i] != ']' || first) {
                    first = false;
                    let lo = chars[i];
                    if i + 2 < chars.len() && chars[i + 1] == '-' && chars[i + 2] != ']' {
                        ranges.push((lo, chars[i + 2]));
                        i += 3;
                    } else {
                        ranges.push((lo, lo));
                        i += 1;
                    }
                }
                if i >= chars.len() {
                    return None;
                }
                i += 1;
                tokens.push(GlobToken::Class { negated, ranges });
            }
            '\\' if i + 1 < chars.len() => {
                tokens.push(GlobToken::Literal(chars[i + 1]));
                i += 2;
            }
            other => {
                tokens.push(GlobToken::Literal(other));
                i += 1;
            }
        }
    }
    Some(tokens)
}

fn glob_token_matches(token: &GlobToken, ch: char) -> bool {
    match token {
        GlobToken::AnyOne => true,
        GlobToken::Literal(literal) => *literal == ch,
        GlobToken::Class { negated, ranges } => {
            let inside = ranges.iter().any(|(lo, hi)| *lo <= ch && ch <= *hi);
            inside != *negated
        }
        GlobToken::Star => false,
    }
}

fn glob_match_path(pattern: &str, target: &str) -> bool {
    let Some(tokens) = tokenize_glob(pattern) else {
        return pattern == target;
    };
    let chars: Vec<char> = target.chars().collect();
    let (mut t, mut s) = (0usize, 0usize);
    let (mut star_t, mut star_s): (Option<usize>, usize) = (None, 0);
    while s < chars.len() {
        if t < tokens.len() && glob_token_matches(&tokens[t], chars[s]) {
            t += 1;
            s += 1;
        } else if t < tokens.len() && matches!(tokens[t], GlobToken::Star) {
            star_t = Some(t);
            star_s = s;
            t += 1;
        } else if let Some(star) = star_t {
            t = star + 1;
            star_s += 1;
            s = star_s;
        } else {
            return false;
        }
    }
    while t < tokens.len() && matches!(tokens[t], GlobToken::Star) {
        t += 1;
    }
    t == tokens.len()
}

fn glob_match(pattern: &str, rel_path: &str, basename: &str) -> bool {
    let pattern = pattern.trim_start_matches("./");
    if pattern.contains('/') {
        glob_match_path(pattern, rel_path)
    } else if pattern.contains(['*', '?', '[']) {
        glob_match_path(pattern, basename)
    } else {
        basename == pattern || rel_path == pattern
    }
}

// ---------------------------------------------------------------------------
// Minimal regex engine: parser -> AST -> Thompson NFA -> Pike VM.
// Supports literals, `.`, `* + ? {n,m}`, classes/ranges/negation, groups,
// alternation, escapes (\d\D\w\W\s\S \n \t \r \b ...), and `^`/`$`.
// Existence matching only (no captures), which is all `search_files` needs.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
enum AssertKind {
    Start,
    End,
    WordBoundary,
    NotWordBoundary,
}

#[derive(Clone, Debug)]
enum ClassItem {
    Range(char, char),
    Digit(bool),
    Word(bool),
    Space(bool),
}

#[derive(Clone, Debug)]
struct ClassDef {
    negated: bool,
    items: Vec<ClassItem>,
}

impl ClassDef {
    fn matches(&self, ch: char) -> bool {
        let inside = self.items.iter().any(|item| match item {
            ClassItem::Range(lo, hi) => *lo <= ch && ch <= *hi,
            ClassItem::Digit(positive) => ch.is_ascii_digit() == *positive,
            ClassItem::Word(positive) => is_word_char(ch) == *positive,
            ClassItem::Space(positive) => ch.is_whitespace() == *positive,
        });
        inside != self.negated
    }

    fn single(item: ClassItem) -> Self {
        ClassDef {
            negated: false,
            items: vec![item],
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

#[derive(Clone, Debug)]
enum Ast {
    Empty,
    Char(char),
    Any,
    Class(usize),
    Assert(AssertKind),
    Concat(Vec<Ast>),
    Alt(Vec<Ast>),
    Star(Box<Ast>),
    Plus(Box<Ast>),
    Question(Box<Ast>),
    Repeat {
        inner: Box<Ast>,
        min: usize,
        max: Option<usize>,
    },
}

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
    classes: Vec<ClassDef>,
    depth: usize,
}

impl RegexParser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek();
        if ch.is_some() {
            self.pos += 1;
        }
        ch
    }

    fn eat(&mut self, ch: char) -> bool {
        if self.peek() == Some(ch) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn add_class(&mut self, class: ClassDef) -> Ast {
        self.classes.push(class);
        Ast::Class(self.classes.len() - 1)
    }

    fn parse_alt(&mut self) -> Result<Ast, String> {
        let mut branches = vec![self.parse_concat()?];
        while self.eat('|') {
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().expect("one branch"))
        } else {
            Ok(Ast::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Ast, String> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            items.push(self.parse_repeat()?);
        }
        Ok(match items.len() {
            0 => Ast::Empty,
            1 => items.pop().expect("one item"),
            _ => Ast::Concat(items),
        })
    }

    fn parse_repeat(&mut self) -> Result<Ast, String> {
        let mut atom = self.parse_atom()?;
        loop {
            match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    atom = Ast::Star(Box::new(atom));
                }
                Some('+') => {
                    self.pos += 1;
                    atom = Ast::Plus(Box::new(atom));
                }
                Some('?') => {
                    self.pos += 1;
                    atom = Ast::Question(Box::new(atom));
                }
                Some('{') => match self.try_brace_quantifier()? {
                    Some((min, max)) => {
                        atom = Ast::Repeat {
                            inner: Box::new(atom),
                            min,
                            max,
                        };
                    }
                    None => break,
                },
                _ => break,
            }
        }
        Ok(atom)
    }

    fn try_brace_quantifier(&mut self) -> Result<Option<(usize, Option<usize>)>, String> {
        let save = self.pos;
        self.pos += 1;
        let mut min_digits = String::new();
        while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
            min_digits.push(self.bump().expect("digit"));
        }
        if min_digits.is_empty() {
            self.pos = save;
            return Ok(None);
        }
        let min: usize = min_digits
            .parse()
            .map_err(|_| "bad repeat count".to_owned())?;
        let max = if self.eat(',') {
            let mut max_digits = String::new();
            while matches!(self.peek(), Some(ch) if ch.is_ascii_digit()) {
                max_digits.push(self.bump().expect("digit"));
            }
            if max_digits.is_empty() {
                None
            } else {
                Some(
                    max_digits
                        .parse()
                        .map_err(|_| "bad repeat count".to_owned())?,
                )
            }
        } else {
            Some(min)
        };
        if !self.eat('}') {
            self.pos = save;
            return Ok(None);
        }
        if let Some(cap) = max {
            if cap < min {
                return Err("repeat minimum greater than maximum".to_owned());
            }
            if cap > 1000 {
                return Err("repeat count too large".to_owned());
            }
        }
        Ok(Some((min, max)))
    }

    fn parse_atom(&mut self) -> Result<Ast, String> {
        let ch = self
            .bump()
            .ok_or_else(|| "unexpected end of pattern".to_owned())?;
        match ch {
            '(' => {
                self.depth += 1;
                if self.depth > 100 {
                    return Err("pattern nested too deeply".to_owned());
                }
                if self.eat('?') {
                    // Non-capturing `(?:...)`, named `(?P<name>...)`, or a
                    // flag group `(?i)`/`(?i:...)` (flags ignored).
                    if self.peek() == Some(':') {
                        self.pos += 1;
                    } else {
                        while let Some(next) = self.peek() {
                            if next == ':' {
                                self.pos += 1;
                                break;
                            }
                            if next == ')' {
                                self.pos += 1;
                                self.depth -= 1;
                                return Ok(Ast::Empty);
                            }
                            self.pos += 1;
                        }
                    }
                }
                let inner = self.parse_alt()?;
                self.depth -= 1;
                if !self.eat(')') {
                    return Err("unclosed group".to_owned());
                }
                Ok(inner)
            }
            '[' => self.parse_class(),
            '.' => Ok(Ast::Any),
            '^' => Ok(Ast::Assert(AssertKind::Start)),
            '$' => Ok(Ast::Assert(AssertKind::End)),
            '\\' => self.parse_escape(),
            '*' | '+' | '?' => Err(format!("dangling quantifier '{ch}'")),
            other => Ok(Ast::Char(other)),
        }
    }

    fn parse_escape(&mut self) -> Result<Ast, String> {
        let ch = self.bump().ok_or_else(|| "trailing backslash".to_owned())?;
        Ok(match ch {
            'd' => self.add_class(ClassDef::single(ClassItem::Digit(true))),
            'D' => self.add_class(ClassDef::single(ClassItem::Digit(false))),
            'w' => self.add_class(ClassDef::single(ClassItem::Word(true))),
            'W' => self.add_class(ClassDef::single(ClassItem::Word(false))),
            's' => self.add_class(ClassDef::single(ClassItem::Space(true))),
            'S' => self.add_class(ClassDef::single(ClassItem::Space(false))),
            'b' => Ast::Assert(AssertKind::WordBoundary),
            'B' => Ast::Assert(AssertKind::NotWordBoundary),
            'A' => Ast::Assert(AssertKind::Start),
            'z' => Ast::Assert(AssertKind::End),
            'n' => Ast::Char('\n'),
            't' => Ast::Char('\t'),
            'r' => Ast::Char('\r'),
            '0'..='9' => return Err("backreferences are not supported".to_owned()),
            other => Ast::Char(other),
        })
    }

    fn parse_class(&mut self) -> Result<Ast, String> {
        let mut negated = false;
        if self.peek() == Some('^') {
            negated = true;
            self.pos += 1;
        }
        let mut items: Vec<ClassItem> = Vec::new();
        let mut first = true;
        loop {
            let Some(ch) = self.peek() else {
                return Err("unclosed character class".to_owned());
            };
            if ch == ']' && !first {
                self.pos += 1;
                break;
            }
            first = false;
            if ch == '\\' {
                self.pos += 1;
                let escaped = self
                    .bump()
                    .ok_or_else(|| "trailing backslash in class".to_owned())?;
                match escaped {
                    'd' => items.push(ClassItem::Digit(true)),
                    'D' => items.push(ClassItem::Digit(false)),
                    'w' => items.push(ClassItem::Word(true)),
                    'W' => items.push(ClassItem::Word(false)),
                    's' => items.push(ClassItem::Space(true)),
                    'S' => items.push(ClassItem::Space(false)),
                    'n' => items.push(ClassItem::Range('\n', '\n')),
                    't' => items.push(ClassItem::Range('\t', '\t')),
                    'r' => items.push(ClassItem::Range('\r', '\r')),
                    'b' => items.push(ClassItem::Range('\u{8}', '\u{8}')),
                    other => items.push(ClassItem::Range(other, other)),
                }
                continue;
            }
            self.pos += 1;
            if self.peek() == Some('-')
                && self
                    .chars
                    .get(self.pos + 1)
                    .is_some_and(|next| *next != ']')
            {
                self.pos += 1;
                let mut hi = self.bump().expect("range end");
                if hi == '\\' {
                    hi = self
                        .bump()
                        .ok_or_else(|| "trailing backslash in class".to_owned())?;
                }
                if hi < ch {
                    return Err("invalid character range".to_owned());
                }
                items.push(ClassItem::Range(ch, hi));
            } else {
                items.push(ClassItem::Range(ch, ch));
            }
        }
        Ok(self.add_class(ClassDef { negated, items }))
    }
}

fn ast_size(node: &Ast) -> usize {
    match node {
        Ast::Concat(items) | Ast::Alt(items) => 1 + items.iter().map(ast_size).sum::<usize>(),
        Ast::Star(inner) | Ast::Plus(inner) | Ast::Question(inner) => 1 + ast_size(inner),
        Ast::Repeat { inner, min, max } => {
            let copies = max.unwrap_or(*min + 1);
            1 + ast_size(inner).saturating_mul(copies.max(1))
        }
        _ => 1,
    }
}

fn expand_repeats(node: &Ast) -> Ast {
    match node {
        Ast::Concat(items) => Ast::Concat(items.iter().map(expand_repeats).collect()),
        Ast::Alt(items) => Ast::Alt(items.iter().map(expand_repeats).collect()),
        Ast::Star(inner) => Ast::Star(Box::new(expand_repeats(inner))),
        Ast::Plus(inner) => Ast::Plus(Box::new(expand_repeats(inner))),
        Ast::Question(inner) => Ast::Question(Box::new(expand_repeats(inner))),
        Ast::Repeat { inner, min, max } => {
            let inner = expand_repeats(inner);
            let mut parts: Vec<Ast> = Vec::new();
            for _ in 0..*min {
                parts.push(inner.clone());
            }
            match max {
                None => parts.push(Ast::Star(Box::new(inner))),
                Some(cap) => {
                    for _ in *min..*cap {
                        parts.push(Ast::Question(Box::new(inner.clone())));
                    }
                }
            }
            match parts.len() {
                0 => Ast::Empty,
                1 => parts.pop().expect("one part"),
                _ => Ast::Concat(parts),
            }
        }
        leaf => leaf.clone(),
    }
}

#[derive(Clone, Copy)]
enum Hole {
    Next(usize),
    SplitSecond(usize),
}

const UNSET: usize = usize::MAX;

#[derive(Clone)]
enum Inst {
    Char(char, usize),
    Any(usize),
    Class(usize, usize),
    Split(usize, usize),
    Jmp(usize),
    Assert(AssertKind, usize),
    Match,
}

struct Frag {
    start: usize,
    outs: Vec<Hole>,
}

struct Compiler {
    prog: Vec<Inst>,
}

impl Compiler {
    fn emit(&mut self, inst: Inst) -> Result<usize, String> {
        if self.prog.len() >= MAX_REGEX_INSTRUCTIONS {
            return Err("compiled regex exceeds the instruction cap".to_owned());
        }
        self.prog.push(inst);
        Ok(self.prog.len() - 1)
    }

    fn patch(&mut self, holes: &[Hole], target: usize) {
        for hole in holes {
            match hole {
                Hole::Next(index) => {
                    let inst = &mut self.prog[*index];
                    match inst {
                        Inst::Char(_, next)
                        | Inst::Any(next)
                        | Inst::Class(_, next)
                        | Inst::Jmp(next)
                        | Inst::Assert(_, next) => *next = target,
                        Inst::Split(_, second) => *second = target,
                        Inst::Match => {}
                    }
                }
                Hole::SplitSecond(index) => {
                    if let Inst::Split(_, second) = &mut self.prog[*index] {
                        *second = target;
                    }
                }
            }
        }
    }

    fn compile(&mut self, node: &Ast) -> Result<Frag, String> {
        match node {
            Ast::Empty => {
                let idx = self.emit(Inst::Jmp(UNSET))?;
                Ok(Frag {
                    start: idx,
                    outs: vec![Hole::Next(idx)],
                })
            }
            Ast::Char(ch) => {
                let idx = self.emit(Inst::Char(*ch, UNSET))?;
                Ok(Frag {
                    start: idx,
                    outs: vec![Hole::Next(idx)],
                })
            }
            Ast::Any => {
                let idx = self.emit(Inst::Any(UNSET))?;
                Ok(Frag {
                    start: idx,
                    outs: vec![Hole::Next(idx)],
                })
            }
            Ast::Class(class) => {
                let idx = self.emit(Inst::Class(*class, UNSET))?;
                Ok(Frag {
                    start: idx,
                    outs: vec![Hole::Next(idx)],
                })
            }
            Ast::Assert(kind) => {
                let idx = self.emit(Inst::Assert(*kind, UNSET))?;
                Ok(Frag {
                    start: idx,
                    outs: vec![Hole::Next(idx)],
                })
            }
            Ast::Concat(items) => {
                if items.is_empty() {
                    return self.compile(&Ast::Empty);
                }
                let mut frag = self.compile(&items[0])?;
                for item in &items[1..] {
                    let next = self.compile(item)?;
                    self.patch(&frag.outs, next.start);
                    frag = Frag {
                        start: frag.start,
                        outs: next.outs,
                    };
                }
                Ok(frag)
            }
            Ast::Alt(branches) => {
                let mut iter = branches.iter();
                let first = iter.next().ok_or_else(|| "empty alternation".to_owned())?;
                let mut frag = self.compile(first)?;
                for branch in iter {
                    let other = self.compile(branch)?;
                    let split = self.emit(Inst::Split(frag.start, other.start))?;
                    let mut outs = frag.outs;
                    outs.extend(other.outs);
                    frag = Frag { start: split, outs };
                }
                Ok(frag)
            }
            Ast::Star(inner) => {
                let inner_frag = self.compile(inner)?;
                let split = self.emit(Inst::Split(inner_frag.start, UNSET))?;
                self.patch(&inner_frag.outs, split);
                Ok(Frag {
                    start: split,
                    outs: vec![Hole::SplitSecond(split)],
                })
            }
            Ast::Plus(inner) => {
                let inner_frag = self.compile(inner)?;
                let split = self.emit(Inst::Split(inner_frag.start, UNSET))?;
                self.patch(&inner_frag.outs, split);
                Ok(Frag {
                    start: inner_frag.start,
                    outs: vec![Hole::SplitSecond(split)],
                })
            }
            Ast::Question(inner) => {
                let inner_frag = self.compile(inner)?;
                let split = self.emit(Inst::Split(inner_frag.start, UNSET))?;
                let mut outs = inner_frag.outs;
                outs.push(Hole::SplitSecond(split));
                Ok(Frag { start: split, outs })
            }
            Ast::Repeat { .. } => Err("unexpanded repeat".to_owned()),
        }
    }
}

struct Regex {
    prog: Vec<Inst>,
    classes: Vec<ClassDef>,
    start: usize,
}

impl Regex {
    fn new(pattern: &str) -> Result<Self, String> {
        let mut parser = RegexParser {
            chars: pattern.chars().collect(),
            pos: 0,
            classes: Vec::new(),
            depth: 0,
        };
        let ast = parser.parse_alt()?;
        if parser.pos != parser.chars.len() {
            return Err(format!(
                "unexpected '{}' at position {}",
                parser.chars[parser.pos], parser.pos
            ));
        }
        if ast_size(&ast) > MAX_REGEX_INSTRUCTIONS {
            return Err("compiled regex exceeds the instruction cap".to_owned());
        }
        let expanded = expand_repeats(&ast);
        let mut compiler = Compiler { prog: Vec::new() };
        let frag = compiler.compile(&expanded)?;
        let match_idx = compiler.emit(Inst::Match)?;
        compiler.patch(&frag.outs, match_idx);
        Ok(Regex {
            prog: compiler.prog,
            classes: parser.classes,
            start: frag.start,
        })
    }

    fn assert_holds(kind: AssertKind, chars: &[char], pos: usize) -> bool {
        match kind {
            AssertKind::Start => pos == 0,
            AssertKind::End => pos == chars.len(),
            AssertKind::WordBoundary | AssertKind::NotWordBoundary => {
                let before = pos > 0 && is_word_char(chars[pos - 1]);
                let after = pos < chars.len() && is_word_char(chars[pos]);
                let boundary = before != after;
                if kind == AssertKind::WordBoundary {
                    boundary
                } else {
                    !boundary
                }
            }
        }
    }

    fn add_list(
        &self,
        pc: usize,
        pos: usize,
        chars: &[char],
        list: &mut Vec<usize>,
        stamps: &mut [u32],
        generation: u32,
    ) {
        let mut stack = vec![pc];
        while let Some(current) = stack.pop() {
            if stamps[current] == generation {
                continue;
            }
            stamps[current] = generation;
            match &self.prog[current] {
                Inst::Jmp(next) => stack.push(*next),
                Inst::Split(first, second) => {
                    stack.push(*second);
                    stack.push(*first);
                }
                Inst::Assert(kind, next) => {
                    if Self::assert_holds(*kind, chars, pos) {
                        stack.push(*next);
                    }
                }
                Inst::Char(..) | Inst::Any(_) | Inst::Class(..) | Inst::Match => list.push(current),
            }
        }
    }

    fn is_match(&self, line: &str) -> bool {
        let chars: Vec<char> = line.chars().take(MAX_REGEX_LINE_CHARS).collect();
        let mut stamps = vec![0u32; self.prog.len()];
        let mut generation: u32 = 0;
        let mut clist: Vec<usize> = Vec::new();
        for pos in 0..=chars.len() {
            generation += 1;
            self.add_list(self.start, pos, &chars, &mut clist, &mut stamps, generation);
            if clist.iter().any(|pc| matches!(self.prog[*pc], Inst::Match)) {
                return true;
            }
            if pos == chars.len() {
                break;
            }
            let ch = chars[pos];
            let mut nlist: Vec<usize> = Vec::new();
            generation += 1;
            for &pc in &clist {
                let next = match &self.prog[pc] {
                    Inst::Char(expected, next) if *expected == ch => Some(*next),
                    Inst::Any(next) => Some(*next),
                    Inst::Class(class, next) if self.classes[*class].matches(ch) => Some(*next),
                    _ => None,
                };
                if let Some(next) = next {
                    self.add_list(next, pos + 1, &chars, &mut nlist, &mut stamps, generation);
                }
            }
            clist = nlist;
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Schemas and registration.
// ---------------------------------------------------------------------------

const READ_DESCRIPTION: &str =
    "Read a text file with line numbers and pagination, or list a directory. Use offset/limit for large files. Text only; binary files are refused.";
const WRITE_DESCRIPTION: &str =
    "Write content to a file, completely replacing existing content. Creates parent directories as needed. Writes are verified by reading the file back.";
const PATCH_DESCRIPTION: &str =
    "Targeted find-and-replace edits in files. Use this instead of sed/awk in terminal. Exact-match only: old_string must occur verbatim in the file; ambiguous matches fail without replace_all and failed patches never modify the file.";
const SEARCH_DESCRIPTION: &str =
    "Search file contents or find files by name. Use this instead of grep/rg/find/ls in terminal. Confined to the workspace root; credential files and ignored heavy directories are skipped.";

pub(super) fn register_filesystem_tools(
    registry: &mut ToolRegistry,
    root: Option<PathBuf>,
) -> Result<(), RegistryError> {
    let workspace = Arc::new(Workspace {
        root: root.and_then(|path| canonical_dir(&path)),
    });
    let read_schema = ToolSchema::new()
        .property_documented(
            "path",
            PropertySchema::string(1, 4096),
            "Path to the file to read, relative to the workspace root or absolute inside it.",
        )
        .property_default(
            "offset",
            PropertySchema::integer(-1_000_000, 1_000_000),
            "Line number to start reading from (1-indexed). Negative values read the last N lines.",
            json!(1),
        )
        .property_default(
            "limit",
            PropertySchema::integer(0, 2000),
            "Maximum number of lines to return.",
            json!(DEFAULT_READ_LIMIT),
        )
        .require("path");
    {
        let workspace = Arc::clone(&workspace);
        registry.register(
            "read_file",
            READ_DESCRIPTION,
            read_schema,
            &[Scope::Local],
            move |context, arguments| read_file_handler(&workspace, context, arguments),
        )?;
    }
    let write_schema = ToolSchema::new()
        .property_documented(
            "path",
            PropertySchema::string(1, 4096),
            "Path to the file to write, relative to the workspace root or absolute inside it.",
        )
        .property_documented(
            "content",
            PropertySchema::plain_string(),
            "Full file content to write (replaces any existing content).",
        )
        .require("path")
        .require("content");
    {
        let workspace = Arc::clone(&workspace);
        registry.register(
            "write_file",
            WRITE_DESCRIPTION,
            write_schema,
            &[Scope::Local],
            move |context, arguments| write_file_handler(&workspace, context, arguments),
        )?;
    }
    let patch_schema = ToolSchema::new()
        .property_documented(
            "path",
            PropertySchema::string(1, 4096),
            "Path to the file to patch, relative to the workspace root or absolute inside it.",
        )
        .property_documented(
            "old_string",
            PropertySchema::plain_string(),
            "Exact text to find and replace. Must occur verbatim in the file.",
        )
        .property_documented(
            "new_string",
            PropertySchema::plain_string(),
            "Replacement text. Must differ from old_string.",
        )
        .property_default(
            "replace_all",
            PropertySchema::boolean(),
            "Replace every occurrence instead of requiring exactly one.",
            json!(false),
        )
        .require("path")
        .require("old_string")
        .require("new_string");
    {
        let workspace = Arc::clone(&workspace);
        registry.register(
            "patch",
            PATCH_DESCRIPTION,
            patch_schema,
            &[Scope::Local],
            move |context, arguments| patch_handler(&workspace, context, arguments),
        )?;
    }
    let search_schema = ToolSchema::new()
        .property_documented(
            "pattern",
            PropertySchema::plain_string(),
            "Regex for content search, or a glob for file search.",
        )
        .property_default(
            "target",
            PropertySchema::plain_string_enum(&["content", "files"]),
            "Search file contents ('content') or find files by name ('files').",
            json!("content"),
        )
        .property_default(
            "path",
            PropertySchema::plain_string(),
            "Directory or file to search, relative to the workspace root.",
            json!("."),
        )
        .property_documented(
            "file_glob",
            PropertySchema::plain_string(),
            "Optional glob restricting which files are searched, e.g. '*.py'.",
        )
        .property_default(
            "limit",
            PropertySchema::integer(0, 500),
            "Maximum number of matches to return.",
            json!(50),
        )
        .property_default(
            "offset",
            PropertySchema::integer(0, MAX_SEARCH_OFFSET),
            "Number of matches to skip before returning results.",
            json!(0),
        )
        .property_default(
            "order",
            PropertySchema::plain_string_enum(&["discovery", "modified"]),
            "Result order: filesystem discovery, or most recently modified first.",
            json!("discovery"),
        )
        .property_default(
            "output_mode",
            PropertySchema::plain_string_enum(&["content", "files_only", "count"]),
            "Output mode for content search: matching lines, just file names, or per-file counts.",
            json!("content"),
        )
        .property_default(
            "context",
            PropertySchema::integer(0, MAX_CONTEXT_LINES as i64),
            "Lines of context to include around each content match.",
            json!(0),
        )
        .require("pattern");
    {
        let workspace = Arc::clone(&workspace);
        registry.register(
            "search_files",
            SEARCH_DESCRIPTION,
            search_schema,
            &[Scope::Local],
            move |context, arguments| search_files_handler(&workspace, context, arguments),
        )?;
    }
    Ok(())
}
