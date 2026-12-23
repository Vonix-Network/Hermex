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
/// Oracle `_UTF16_MAX_BYTES`: larger files skip the UTF-16 rescue and read as binary.
const MAX_UTF16_BYTES: u64 = 10 * 1024 * 1024;
/// UTF-8 byte-order mark; stripped on read, restored on write/patch.
const UTF8_BOM: [u8; 3] = [0xEF, 0xBB, 0xBF];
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

/// A raw path that begins like an NT namespace is refused before joining;
/// `\\?\C:\...` (verbatim drive) is the only double-separator form allowed.
#[cfg(windows)]
fn windows_namespace_path(raw: &str) -> bool {
    if !(raw.starts_with("\\\\") || raw.starts_with("//")) {
        return false;
    }
    let path = Path::new(raw);
    let verbatim_drive = matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), std::path::Prefix::VerbatimDisk(_))
    );
    !(verbatim_drive && path.is_absolute())
}

#[cfg(windows)]
struct WindowsRootBase {
    base: PathBuf,
    prefix_text: std::ffi::OsString,
    drive: Option<u8>,
}

/// Prefix + root separator of a Windows root, e.g. `\\?\C:\` or `\\?\UNC\s\share\`.
#[cfg(windows)]
fn windows_root_base(root: &Path) -> WindowsRootBase {
    for component in root.components() {
        if let Component::Prefix(prefix) = component {
            let prefix_text = prefix.as_os_str().to_os_string();
            let mut base_text = prefix_text.clone();
            base_text.push(std::path::MAIN_SEPARATOR_STR);
            let drive = match prefix.kind() {
                std::path::Prefix::Disk(letter) | std::path::Prefix::VerbatimDisk(letter) => {
                    Some(letter.to_ascii_uppercase())
                }
                _ => None,
            };
            return WindowsRootBase {
                base: PathBuf::from(base_text),
                prefix_text,
                drive,
            };
        }
        break;
    }
    WindowsRootBase {
        base: PathBuf::from(std::path::MAIN_SEPARATOR_STR),
        prefix_text: std::ffi::OsString::new(),
        drive: None,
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
        if crate::util::path_safety::has_unsafe_path_chars(raw) {
            return Err(handler_err(
                "path contains control characters or line separators",
            ));
        }
        let lower = raw.to_ascii_lowercase();
        let blocked_device = lower.starts_with("globalroot")
            || raw.starts_with("/dev/")
                && BLOCKED_DEVICE_PATHS
                    .iter()
                    .any(|device| raw.eq_ignore_ascii_case(device));
        #[cfg(not(windows))]
        let blocked_device = blocked_device || raw.starts_with("\\\\");
        #[cfg(windows)]
        let blocked_device = blocked_device || windows_namespace_path(raw);
        if blocked_device {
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
        #[cfg(not(windows))]
        {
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
        #[cfg(windows)]
        {
            // `root` is canonicalized (`\\?\C:\...`); normalize the candidate
            // onto the same prefix so `starts_with(root)` compares real
            // components. Device/UNC/verbatim-non-drive prefixes stay refused.
            let root_info = windows_root_base(root);
            let mut normalized = root_info.base.clone();
            let mut saw_root = false;
            for component in candidate.components() {
                match component {
                    Component::Prefix(prefix) => {
                        let (is_drive, drive_letter) = match prefix.kind() {
                            std::path::Prefix::Disk(letter)
                            | std::path::Prefix::VerbatimDisk(letter) => (true, Some(letter)),
                            _ => (false, None),
                        };
                        let drive_match = matches!(
                            (drive_letter, root_info.drive),
                            (Some(letter), Some(expected)) if letter.eq_ignore_ascii_case(&expected)
                        );
                        if !drive_match && prefix.as_os_str() != root_info.prefix_text.as_os_str() {
                            return if is_drive {
                                Err(escape_err(raw))
                            } else {
                                Err(handler_err(format!(
                                    "access denied: '{raw}' is a device or NT-namespace path"
                                )))
                            };
                        }
                        normalized = root_info.base.clone();
                    }
                    Component::RootDir => saw_root = true,
                    Component::CurDir => {}
                    Component::ParentDir => {
                        if !normalized.pop() || !normalized.starts_with(&root_info.base) {
                            return Err(escape_err(raw));
                        }
                    }
                    Component::Normal(part) => normalized.push(part),
                }
            }
            if !saw_root || !normalized.starts_with(root) {
                return Err(escape_err(raw));
            }
            Ok(normalized)
        }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

impl TextEncoding {
    fn label(self) -> &'static str {
        match self {
            TextEncoding::Utf8 | TextEncoding::Utf8Bom => "UTF-8",
            TextEncoding::Utf16Le => "UTF-16 LE",
            TextEncoding::Utf16Be => "UTF-16 BE",
        }
    }

    fn is_utf16(self) -> bool {
        matches!(self, TextEncoding::Utf16Le | TextEncoding::Utf16Be)
    }
}

struct DecodedText {
    text: String,
    encoding: TextEncoding,
}

fn binary_text_error(raw: &str) -> ToolError {
    handler_err(format!(
        "'{raw}' appears to be binary (NUL bytes or invalid UTF-8) and cannot be read as text"
    ))
}

/// Oracle `_try_read_utf16` detection: trust a BOM, else zero-byte PARITY
/// (zeros at odd indices mean UTF-16 LE, at even indices BE; both parities or a
/// single zero stay binary). Undecodable units become U+FFFD like the oracle's
/// `errors="replace"`.
fn decode_utf16(bytes: &[u8], little_endian: bool) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|pair| {
            if little_endian {
                u16::from_le_bytes([pair[0], pair[1]])
            } else {
                u16::from_be_bytes([pair[0], pair[1]])
            }
        })
        .collect::<Vec<_>>();
    char::decode_utf16(units)
        .map(|unit| unit.unwrap_or('\u{FFFD}'))
        .collect()
}

fn detect_utf16(bytes: &[u8]) -> Option<bool> {
    let sample = &bytes[..bytes.len().min(512)];
    let mut even_zeros = 0usize;
    let mut odd_zeros = 0usize;
    for (index, byte) in sample.iter().enumerate() {
        if *byte == 0 {
            if index % 2 == 0 {
                even_zeros += 1;
            } else {
                odd_zeros += 1;
            }
        }
    }
    if even_zeros == 0 && odd_zeros >= 2 {
        Some(true)
    } else if odd_zeros == 0 && even_zeros >= 2 {
        Some(false)
    } else {
        None
    }
}

fn decode_text(bytes: &[u8], raw: &str) -> Result<DecodedText, ToolError> {
    if bytes.starts_with(&UTF8_BOM) {
        let text =
            std::str::from_utf8(&bytes[UTF8_BOM.len()..]).map_err(|_| binary_text_error(raw))?;
        return Ok(DecodedText {
            text: text.to_owned(),
            encoding: TextEncoding::Utf8Bom,
        });
    }
    if bytes.starts_with(&[0xFF, 0xFE]) {
        if bytes.len() as u64 > MAX_UTF16_BYTES {
            return Err(binary_text_error(raw));
        }
        return Ok(DecodedText {
            text: decode_utf16(&bytes[2..], true),
            encoding: TextEncoding::Utf16Le,
        });
    }
    if bytes.starts_with(&[0xFE, 0xFF]) {
        if bytes.len() as u64 > MAX_UTF16_BYTES {
            return Err(binary_text_error(raw));
        }
        return Ok(DecodedText {
            text: decode_utf16(&bytes[2..], false),
            encoding: TextEncoding::Utf16Be,
        });
    }
    if bytes.contains(&0) {
        let Some(little_endian) = detect_utf16(bytes) else {
            return Err(binary_text_error(raw));
        };
        if bytes.len() as u64 > MAX_UTF16_BYTES {
            return Err(binary_text_error(raw));
        }
        let text = decode_utf16(bytes, little_endian);
        return Ok(DecodedText {
            text,
            encoding: if little_endian {
                TextEncoding::Utf16Le
            } else {
                TextEncoding::Utf16Be
            },
        });
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(DecodedText {
            text: text.to_owned(),
            encoding: TextEncoding::Utf8,
        }),
        Err(_) => Err(binary_text_error(raw)),
    }
}

fn read_text_file(path: &Path, raw: &str) -> Result<DecodedText, ToolError> {
    if is_binary_extension(path) {
        return Err(handler_err(format!(
            "'{raw}' has a binary extension and cannot be read as text"
        )));
    }
    let bytes =
        fs::read(path).map_err(|error| handler_err(format!("cannot read '{raw}': {error}")))?;
    decode_text(&bytes, raw)
}

/// Oracle `_detect_line_ending`: `\r\n` when any CRLF appears in the first
/// 4096 characters, else `\n`, else `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LineEnding {
    Lf,
    CrLf,
}

fn detect_line_ending(content: &str) -> Option<LineEnding> {
    let head = content.chars().take(4096).collect::<String>();
    if head.contains("\r\n") {
        Some(LineEnding::CrLf)
    } else if head.contains('\n') {
        Some(LineEnding::Lf)
    } else {
        None
    }
}

/// Oracle `_normalize_line_endings`: collapse CRLF and lone CR to LF first, then
/// expand to the target; idempotent.
fn normalize_line_endings(text: &str, target: LineEnding) -> String {
    let lf = text.replace("\r\n", "\n").replace('\r', "\n");
    match target {
        LineEnding::Lf => lf,
        LineEnding::CrLf => lf.replace('\n', "\r\n"),
    }
}

struct WriteProfile {
    bom: bool,
    ending: Option<LineEnding>,
}

/// Probe an existing write target for the BOM and dominant line ending the
/// oracle preserves across `write_file`/`patch`.
fn probe_write_profile(path: &Path) -> WriteProfile {
    let Ok(bytes) = fs::read(path) else {
        return WriteProfile {
            bom: false,
            ending: None,
        };
    };
    let bom = bytes.starts_with(&UTF8_BOM);
    let sample = if bom {
        &bytes[UTF8_BOM.len()..]
    } else {
        &bytes[..]
    };
    let head = String::from_utf8_lossy(&sample[..sample.len().min(4096)]).into_owned();
    WriteProfile {
        bom,
        ending: detect_line_ending(&head),
    }
}

fn atomic_write(final_path: &Path, bytes: &[u8]) -> Result<(), ToolError> {
    let parent = final_path
        .parent()
        .ok_or_else(|| handler_err("resolved path has no parent directory"))?;
    let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temp = parent.join(format!(".hermes-fs-tmp-{}-{unique}", std::process::id()));
    // Oracle `_atomic_write`: an existing target's mode survives the swap, and a
    // new target gets the umask default rather than the temp file's 0600.
    let existing_permissions = fs::metadata(final_path)
        .ok()
        .map(|metadata| metadata.permissions());
    let write_result = (|| -> std::io::Result<()> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(if existing_permissions.is_some() {
                0o600
            } else {
                0o666
            });
        }
        let mut file = options.open(&temp)?;
        if let Some(permissions) = existing_permissions.clone() {
            file.set_permissions(permissions)?;
        }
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
    let dirs = entries
        .iter()
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .count();
    let mut rows = vec![format!(
        "{total} entries ({dirs} dirs, {} other). size  mtime  name",
        total - dirs
    )];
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

/// Oracle `_truncate_to_char_budget`: keep the last COMPLETE line within
/// `max_chars`; if not even the first line fits, clamp it mid-line so the read
/// is never empty and the cursor can advance.
fn truncate_to_char_budget(content: &str, max_chars: usize) -> (String, usize, bool) {
    let total_chars = content.chars().count();
    if total_chars <= max_chars {
        return (
            content.to_owned(),
            if content.is_empty() {
                0
            } else {
                content.matches('\n').count() + 1
            },
            false,
        );
    }
    let mut kept: Vec<&str> = Vec::new();
    let mut running = 0usize;
    for line in content.split('\n') {
        let addition = line.chars().count() + usize::from(!kept.is_empty());
        if running + addition > max_chars {
            break;
        }
        kept.push(line);
        running += addition;
    }
    if kept.is_empty() {
        let first = content.split('\n').next().unwrap_or("");
        return (first.chars().take(max_chars).collect(), 1, true);
    }
    (kept.join("\n"), kept.len(), true)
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
    let decoded = read_text_file(&resolved, &raw)?;
    let content = decoded.text;
    let mut result = Map::new();
    if metadata.len() == 0 {
        result.insert("content".to_owned(), json!(""));
        result.insert("total_lines".to_owned(), json!(0));
        result.insert("file_size".to_owned(), json!(0));
        result.insert("truncated".to_owned(), json!(false));
        result.insert("hint".to_owned(), json!("File is empty (0 bytes)."));
        return Ok(Value::Object(result));
    }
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
    let first_line = start + 1;
    if offset > 0 && start >= total_lines && total_lines > 0 {
        result.insert("content".to_owned(), json!(""));
        result.insert("total_lines".to_owned(), json!(total_lines));
        result.insert("file_size".to_owned(), json!(metadata.len()));
        result.insert("truncated".to_owned(), json!(false));
        result.insert(
            "hint".to_owned(),
            json!(format!(
                "Note: offset {offset} is beyond the end of the file ({total_lines} lines total). Retry with offset <= {total_lines}."
            )),
        );
        return Ok(Value::Object(result));
    }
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
            first_line,
            end_line,
            total_lines
        ))
    } else {
        None
    };
    let budget = (MAX_READ_CHARS).min((context.max_result_bytes() / 2).max(1024));
    if formatted.chars().count() > budget {
        let (kept, kept_lines, _) = truncate_to_char_budget(&formatted, budget);
        let next = first_line + kept_lines;
        let first_clamped = kept
            .split('\n')
            .next()
            .map(|line| line.chars().count() >= budget)
            .unwrap_or(false);
        formatted = kept;
        truncated = true;
        truncated_by = Some(json!("bytes"));
        next_offset = Some(json!(next));
        let mut budget_hint = format!(
            "Partial read: output truncated at the {budget}-char read budget after {kept_lines} line(s) (showing lines {first_line}-{} of {total_lines}). Use offset={next} to continue.",
            next.saturating_sub(1)
        );
        if first_clamped {
            truncated_lines = true;
            budget_hint.push_str(
                " Note: the first line alone exceeded the budget and was clamped mid-line; its remainder is not retrievable via offset.",
            );
        }
        hint = Some(budget_hint);
    }
    if decoded.encoding.is_utf16() && truncated_by.is_none() {
        let transcode = format!(
            "Transcoded from {} to UTF-8 for display. Text edits via patch/write_file would re-encode as UTF-8.",
            decoded.encoding.label()
        );
        hint = Some(match hint {
            Some(existing) => format!("{transcode} {existing}"),
            None => transcode,
        });
    }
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
    // Validate confinement before creating any directories so a refused write
    // leaves the tree unchanged. Line endings and a UTF-8 BOM are preserved from
    // the existing target (Oracle `write_file`'s CRLF/BOM round-trip).
    let prep = prepare_write(workspace, &root, &raw)?;
    if content.contains('\0') {
        return Err(handler_err(format!(
            "content for '{raw}' contains NUL bytes and appears to be binary; refusing to write"
        )));
    }
    let profile = prep
        .existing_final
        .as_deref()
        .map(probe_write_profile)
        .unwrap_or(WriteProfile {
            bom: false,
            ending: None,
        });
    let mut payload = match profile.ending {
        Some(ending) => normalize_line_endings(&content, ending),
        None => content.clone(),
    };
    if profile.bom && !payload.starts_with('\u{feff}') {
        payload.insert(0, '\u{feff}');
    }
    if payload.len() > MAX_WRITE_BYTES {
        return Err(handler_err(format!(
            "content for '{raw}' is {} bytes, exceeding the {MAX_WRITE_BYTES} byte write cap",
            payload.len()
        )));
    }
    let final_path = finish_write_target(&root, &raw, &prep)?;
    atomic_write(&final_path, payload.as_bytes())?;
    let verified = fs::read(&final_path)
        .map(|bytes| bytes == payload.as_bytes())
        .unwrap_or(false);
    if !verified {
        return Err(handler_err(format!(
            "write verification failed for '{raw}': on-disk content does not match"
        )));
    }
    let resolved = final_path.to_string_lossy().into_owned();
    let mut result = Map::new();
    result.insert("bytes_written".to_owned(), json!(payload.len()));
    result.insert("dirs_created".to_owned(), json!(prep.dirs_created));
    result.insert("verified".to_owned(), json!(true));
    result.insert("resolved_path".to_owned(), json!(resolved.clone()));
    result.insert("files_modified".to_owned(), json!([resolved]));
    Ok(Value::Object(result))
}

/// Python `str.splitlines(keepends=True)`: every line keeps its terminator (so a
/// CRLF line and an LF line compare unequal) and the final un-terminated line is kept.
fn split_lines_keepends(text: &str) -> Vec<&str> {
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut chars = text.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        let end = match ch {
            '\r' => {
                if matches!(chars.peek(), Some((_, '\n'))) {
                    let (next_index, next_char) = chars.next().unwrap();
                    next_index + next_char.len_utf8()
                } else {
                    index + ch.len_utf8()
                }
            }
            '\n' | '\x0b' | '\x0c' | '\x1c' | '\x1d' | '\x1e' | '\u{85}' | '\u{2028}'
            | '\u{2029}' => index + ch.len_utf8(),
            _ => continue,
        };
        lines.push(&text[start..end]);
        start = end;
    }
    if start < text.len() {
        lines.push(&text[start..]);
    }
    lines
}

pub(crate) fn unified_diff(old: &str, new: &str, rel: &str) -> String {
    let old_lines = split_lines_keepends(old);
    let new_lines = split_lines_keepends(new);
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
                Op::Equal(old_index, _) => {
                    out.push(' ');
                    out.push_str(old_lines[*old_index]);
                }
                Op::Delete(old_index) => {
                    out.push('-');
                    out.push_str(old_lines[*old_index]);
                }
                Op::Insert(new_index) => {
                    out.push('+');
                    out.push_str(new_lines[*new_index]);
                }
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Fuzzy find-and-replace (oracle `tools/builtin/files/fuzzy.py`).
//
// The oracle runs an ordered chain of increasingly permissive strategies so
// whitespace, indentation, escaping and Unicode drift in tool-call arguments
// still land on the intended region. Similarity strategies are last and are
// never used for `replace_all`; a failed match returns the oracle's
// "Did you mean" diagnostics.
// ---------------------------------------------------------------------------

type Span = (usize, usize);
type StrategyFn = fn(&str, &str) -> Vec<Span>;

const IDENTICAL_STRINGS_ERROR: &str = "No edit was applied because old_string and new_string are identical. Provide the existing text to replace in old_string and the changed replacement text in new_string.";
const EMPTY_OLD_STRING_ERROR: &str = "old_string is empty — nothing to match. Set old_string to the exact existing text the replacement should replace (read the file first if unsure). To create a new file or fully rewrite one, use write_file instead. Do not re-send this call unchanged.";
const WHITESPACE_OLD_STRING_ERROR: &str = "old_string is only whitespace — provide non-blank text to match. Set it to the exact existing text the replacement should replace (read the file first if unsure). Do not re-send this call unchanged.";
const GUTTER_MISS_SUFFIX: &str = " (its read_file `N|` line-number prefixes were stripped first; only an exact or whitespace-tolerant match of the remaining text is accepted)";
const GUTTER_STRIPPED_NOTE: &str = "old_string carried read_file's line-number prefixes (`N|`); they were stripped before matching. Send file text without the `N|` gutter next time.";
const GUTTER_NEW_STRING_ERROR: &str = "old_string looks like read_file output with its `N|` line-number prefixes, but new_string's `N|` prefixes are not a clean read_file gutter (missing on some non-blank lines, or not numbered consecutively), so the intended replacement text is ambiguous. Resend both strings without any `N|` prefixes.";

fn unicode_replacement(ch: char) -> Option<&'static str> {
    Some(match ch {
        '\u{201c}' | '\u{201d}' => "\"",
        '\u{2018}' | '\u{2019}' => "'",
        '\u{2014}' => "--",
        '\u{2013}' | '\u{2212}' => "-",
        '\u{2026}' => "...",
        '\u{00a0}' => " ",
        '\u{2000}'..='\u{200a}' => " ",
        '\u{202f}' | '\u{205f}' | '\u{3000}' => " ",
        _ => return None,
    })
}

fn unicode_normalize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match unicode_replacement(ch) {
            Some(replacement) => out.push_str(replacement),
            None => out.push(ch),
        }
    }
    out
}

/// `orig_to_norm[i]` = character index in `unicode_normalize(original)` of
/// original character `i`; the last entry is one past the end.
fn build_orig_to_norm_map(original: &str) -> Vec<usize> {
    let mut map = Vec::with_capacity(original.chars().count() + 1);
    let mut norm_pos = 0usize;
    for ch in original.chars() {
        map.push(norm_pos);
        norm_pos += unicode_replacement(ch).map(str::len).unwrap_or(1);
    }
    map.push(norm_pos);
    map
}

fn norm_end_to_orig(orig_to_norm: &[usize], orig_start: usize, norm_end: usize) -> usize {
    let orig_len = orig_to_norm.len().saturating_sub(1);
    let mut end = orig_start;
    while end < orig_len && orig_to_norm[end] < norm_end {
        end += 1;
    }
    end
}

fn char_offsets(text: &str) -> Vec<usize> {
    let mut offsets = text
        .char_indices()
        .map(|(index, _)| index)
        .collect::<Vec<_>>();
    offsets.push(text.len());
    offsets
}

fn byte_span_to_char_span(text: &str, (start, end): Span) -> Span {
    let char_start = text[..start].chars().count();
    let char_end = char_start + text[start..end].chars().count();
    (char_start, char_end)
}

fn map_norm_spans_to_orig(
    orig_to_norm: &[usize],
    norm_spans: &[Span],
    original: &str,
) -> Vec<Span> {
    let orig_len = orig_to_norm.len().saturating_sub(1);
    let offsets = char_offsets(original);
    let mut out = Vec::new();
    for &(norm_start, norm_end) in norm_spans {
        let mut start = orig_len;
        for index in 0..orig_len {
            if orig_to_norm[index] >= norm_start {
                start = index;
                break;
            }
        }
        let end = norm_end_to_orig(orig_to_norm, start, norm_end);
        out.push((offsets[start], offsets[end]));
    }
    out
}

fn lcs_len(left: &[char], right: &[char]) -> usize {
    let mut previous = vec![0usize; right.len() + 1];
    let mut current = vec![0usize; right.len() + 1];
    for left_char in left {
        for (index, right_char) in right.iter().enumerate() {
            current[index + 1] = if left_char == right_char {
                previous[index] + 1
            } else {
                previous[index + 1].max(current[index])
            };
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn multiset_common(left: &[char], right: &[char]) -> usize {
    let mut counts: BTreeMap<char, usize> = BTreeMap::new();
    for ch in left {
        *counts.entry(*ch).or_insert(0) += 1;
    }
    let mut common = 0usize;
    for ch in right {
        if let Some(remaining) = counts.get_mut(ch) {
            if *remaining > 0 {
                *remaining -= 1;
                common += 1;
            }
        }
    }
    common
}

/// Approximation of `difflib.SequenceMatcher.ratio()`: `2*M/(len(a)+len(b))`
/// with M the character LCS. Bounded so a pathological patch cannot allocate a
/// quadratic table.
fn similarity(left: &str, right: &str) -> f64 {
    if left == right {
        return 1.0;
    }
    let a: Vec<char> = left.chars().collect();
    let b: Vec<char> = right.chars().collect();
    let total = a.len() + b.len();
    if total == 0 {
        return 1.0;
    }
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let matched = if a.len().saturating_mul(b.len()) <= 4_000_000 {
        lcs_len(&a, &b)
    } else {
        multiset_common(&a, &b)
    };
    2.0 * matched as f64 / total as f64
}

fn line_starts(lines: &[&str]) -> Vec<usize> {
    let mut starts = Vec::with_capacity(lines.len());
    let mut position = 0usize;
    for line in lines {
        starts.push(position);
        position += line.len() + 1;
    }
    starts
}

fn window_span(starts: &[usize], index: usize, count: usize, content_len: usize) -> Span {
    let start = starts[index];
    let end = starts
        .get(index + count)
        .map(|next| next.saturating_sub(1))
        .unwrap_or(content_len)
        .min(content_len);
    (start, end.max(start))
}

fn match_transformed_lines(
    content: &str,
    pattern: &str,
    transform: fn(&str) -> String,
) -> Vec<Span> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let pattern_lines: Vec<&str> = pattern.split('\n').collect();
    let count = pattern_lines.len();
    if count == 0 || count > content_lines.len() {
        return Vec::new();
    }
    let hay: Vec<String> = content_lines.iter().map(|line| transform(line)).collect();
    let needle: Vec<String> = pattern_lines.iter().map(|line| transform(line)).collect();
    let starts = line_starts(&content_lines);
    let mut out = Vec::new();
    for index in 0..=content_lines.len() - count {
        if (0..count).all(|offset| hay[index + offset] == needle[offset]) {
            out.push(window_span(&starts, index, count, content.len()));
        }
    }
    out
}

fn strip_boundary(lines: &[&str]) -> Vec<String> {
    let mut out = lines
        .iter()
        .map(|line| (*line).to_owned())
        .collect::<Vec<_>>();
    if out.is_empty() {
        return out;
    }
    out[0] = out[0].trim().to_owned();
    if out.len() > 1 {
        let last = out.len() - 1;
        out[last] = out[last].trim().to_owned();
    }
    out
}

/// Collapse runs of `is_run_char` to one space, recording for each original
/// character the normalized character index it maps to (all run characters map
/// to the single emitted space). The trailing entry is the normalized length.
fn collapse_runs<F: Fn(char) -> bool>(text: &str, is_run_char: F) -> (String, Vec<usize>) {
    let mut out = String::with_capacity(text.len());
    let mut map = Vec::with_capacity(text.chars().count() + 1);
    let mut chars = text.chars().peekable();
    let mut norm_position = 0usize;
    while let Some(ch) = chars.next() {
        if is_run_char(ch) {
            map.push(norm_position);
            while let Some(next) = chars.peek().copied() {
                if is_run_char(next) {
                    chars.next();
                    map.push(norm_position);
                } else {
                    break;
                }
            }
            out.push(' ');
            norm_position += 1;
        } else {
            map.push(norm_position);
            out.push(ch);
            norm_position += 1;
        }
    }
    map.push(norm_position);
    (out, map)
}

fn strategy_exact(content: &str, pattern: &str) -> Vec<Span> {
    if pattern.is_empty() {
        return Vec::new();
    }
    content
        .match_indices(pattern)
        .map(|(start, _)| (start, start + pattern.len()))
        .collect()
}

fn strategy_line_trimmed(content: &str, pattern: &str) -> Vec<Span> {
    match_transformed_lines(content, pattern, |line| line.trim().to_owned())
}

fn strategy_whitespace_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let (normalized_content, map) = collapse_runs(content, |ch| ch == ' ' || ch == '\t');
    let (normalized_pattern, _) = collapse_runs(pattern, |ch| ch == ' ' || ch == '\t');
    let matches = strategy_exact(&normalized_content, &normalized_pattern);
    if matches.is_empty() {
        return Vec::new();
    }
    let char_spans = matches
        .iter()
        .map(|span| byte_span_to_char_span(&normalized_content, *span))
        .collect::<Vec<_>>();
    map_norm_spans_to_orig(&map, &char_spans, content)
}

fn strategy_whitespace_collapsed(content: &str, pattern: &str) -> Vec<Span> {
    if pattern.trim() != pattern {
        return Vec::new();
    }
    let (normalized_content, map) = collapse_runs(content, char::is_whitespace);
    let (normalized_pattern, _) = collapse_runs(pattern, char::is_whitespace);
    let matches = strategy_exact(&normalized_content, &normalized_pattern);
    if matches.is_empty() {
        return Vec::new();
    }
    let char_spans = matches
        .iter()
        .map(|span| byte_span_to_char_span(&normalized_content, *span))
        .collect::<Vec<_>>();
    map_norm_spans_to_orig(&map, &char_spans, content)
}

fn strategy_indentation_flexible(content: &str, pattern: &str) -> Vec<Span> {
    match_transformed_lines(content, pattern, |line| line.trim_start().to_owned())
}

fn strategy_escape_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let unescaped = pattern
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\r", "\r");
    if unescaped == pattern {
        return Vec::new();
    }
    strategy_exact(content, &unescaped)
}

fn strategy_trimmed_boundary(content: &str, pattern: &str) -> Vec<Span> {
    let content_lines: Vec<&str> = content.split('\n').collect();
    let pattern_lines: Vec<&str> = pattern.split('\n').collect();
    let count = pattern_lines.len();
    if count == 0 || count > content_lines.len() {
        return Vec::new();
    }
    let needle = strip_boundary(&pattern_lines);
    let starts = line_starts(&content_lines);
    let mut out = Vec::new();
    for index in 0..=content_lines.len() - count {
        let hay = strip_boundary(&content_lines[index..index + count]);
        if hay == needle {
            out.push(window_span(&starts, index, count, content.len()));
        }
    }
    out
}

fn strategy_unicode_normalized(content: &str, pattern: &str) -> Vec<Span> {
    let normalized_pattern = unicode_normalize(pattern);
    let normalized_content = unicode_normalize(content);
    if normalized_content == content && normalized_pattern == pattern {
        return Vec::new();
    }
    let mut matches = strategy_exact(&normalized_content, &normalized_pattern);
    if matches.is_empty() {
        matches = strategy_line_trimmed(&normalized_content, &normalized_pattern);
    }
    if matches.is_empty() {
        return Vec::new();
    }
    let char_spans = matches
        .iter()
        .map(|span| byte_span_to_char_span(&normalized_content, *span))
        .collect::<Vec<_>>();
    let map = build_orig_to_norm_map(content);
    map_norm_spans_to_orig(&map, &char_spans, content)
}

fn strategy_block_anchor(content: &str, pattern: &str) -> Vec<Span> {
    let pattern_lines: Vec<&str> = pattern.split('\n').collect();
    if pattern_lines.len() < 2 {
        return Vec::new();
    }
    let count = pattern_lines.len();
    let normalized_pattern = unicode_normalize(pattern);
    let normalized_pattern_lines: Vec<&str> = normalized_pattern.split('\n').collect();
    if normalized_pattern_lines.len() != count {
        return Vec::new();
    }
    let first_line = normalized_pattern_lines[0].trim();
    let last_line = normalized_pattern_lines[count - 1].trim();
    let normalized_content = unicode_normalize(content);
    let normalized_lines: Vec<&str> = normalized_content.split('\n').collect();
    let content_lines: Vec<&str> = content.split('\n').collect();
    if normalized_lines.len() != content_lines.len() || normalized_lines.len() < count {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for index in 0..=normalized_lines.len() - count {
        if normalized_lines[index].trim() == first_line
            && normalized_lines[index + count - 1].trim() == last_line
        {
            candidates.push(index);
        }
    }
    let threshold = if candidates.len() == 1 { 0.50 } else { 0.70 };
    let pattern_middle = normalized_pattern_lines[1..count - 1].join("\n");
    let starts = line_starts(&content_lines);
    let mut out = Vec::new();
    for index in candidates {
        let accepted = if count <= 2 {
            true
        } else {
            let content_middle = normalized_lines[index + 1..index + count - 1].join("\n");
            similarity(&content_middle, &pattern_middle) >= threshold
        };
        if accepted {
            out.push(window_span(&starts, index, count, content.len()));
        }
    }
    out
}

fn context_aware_similarity(left: &str, right: &str) -> f64 {
    let left_len = left.chars().count();
    let right_len = right.chars().count();
    if 3 * left_len.min(right_len) < 2 * left_len.max(right_len) {
        return 0.0;
    }
    similarity(left, right)
}

fn strategy_context_aware(content: &str, pattern: &str) -> Vec<Span> {
    let pattern_lines: Vec<&str> = pattern.split('\n').collect();
    let content_lines: Vec<&str> = content.split('\n').collect();
    let count = pattern_lines.len();
    if count == 0 || count > content_lines.len() {
        return Vec::new();
    }
    let pattern_trimmed: Vec<&str> = pattern_lines.iter().map(|line| line.trim()).collect();
    let starts = line_starts(&content_lines);
    let mut out = Vec::new();
    for index in 0..=content_lines.len() - count {
        let block = &content_lines[index..index + count];
        if context_aware_similarity(pattern_trimmed[0], block[0].trim()) < 0.80 {
            continue;
        }
        if context_aware_similarity(pattern_trimmed[count - 1], block[count - 1].trim()) < 0.80 {
            continue;
        }
        if pattern_trimmed
            .iter()
            .zip(block.iter())
            .all(|(pattern_line, content_line)| {
                pattern_line.is_empty()
                    || context_aware_similarity(pattern_line, content_line.trim()) >= 0.80
            })
        {
            out.push(window_span(&starts, index, count, content.len()));
        }
    }
    out
}

const STRATEGIES: [(&str, StrategyFn); 10] = [
    ("exact", strategy_exact),
    ("line_trimmed", strategy_line_trimmed),
    ("whitespace_normalized", strategy_whitespace_normalized),
    ("indentation_flexible", strategy_indentation_flexible),
    ("escape_normalized", strategy_escape_normalized),
    ("trimmed_boundary", strategy_trimmed_boundary),
    ("unicode_normalized", strategy_unicode_normalized),
    ("whitespace_collapsed", strategy_whitespace_collapsed),
    ("block_anchor", strategy_block_anchor),
    ("context_aware", strategy_context_aware),
];
const PRECISE_STRATEGY_COUNT: usize = 8;

fn is_similarity_strategy(name: &str) -> bool {
    matches!(name, "block_anchor" | "context_aware")
}

struct FuzzyEdit {
    content: String,
    notes: Vec<String>,
}

fn boundary_note(strategy: &str) -> Option<String> {
    if !is_similarity_strategy(strategy) {
        return None;
    }
    Some(format!(
        "Non-exact match (strategy: {strategy}). The edit span was located approximately, not matched to old_string's literal boundaries — review the diff below to confirm the change landed exactly where intended (a shifted boundary can duplicate or drop a line just outside the edited region)."
    ))
}

fn leading_whitespace(line: &str) -> &str {
    let trimmed = line.trim_start_matches([' ', '\t']);
    &line[..line.len() - trimmed.len()]
}

fn first_meaningful_line(text: &str) -> Option<&str> {
    text.split('\n').find(|line| !line.trim().is_empty())
}

fn match_starts_mid_line(content: &str, start: usize, end: usize) -> bool {
    let mut line_offset = start;
    for line in content[start..end].split('\n') {
        if !line.trim().is_empty() {
            let line_start = content[..line_offset]
                .rfind('\n')
                .map(|index| index + 1)
                .unwrap_or(0);
            return !content[line_start..line_offset]
                .trim_matches([' ', '\t', '\r'])
                .is_empty();
        }
        line_offset += line.len() + 1;
    }
    false
}

fn reindent_replacement(
    file_region: &str,
    old_string: &str,
    new_string: &str,
    starts_mid_line: bool,
) -> String {
    if new_string.is_empty() || starts_mid_line {
        return new_string.to_owned();
    }
    let (Some(old_first), Some(file_first)) = (
        first_meaningful_line(old_string),
        first_meaningful_line(file_region),
    ) else {
        return new_string.to_owned();
    };
    let old_indent = leading_whitespace(old_first);
    let file_indent = leading_whitespace(file_first);
    if old_indent == file_indent {
        return new_string.to_owned();
    }
    new_string
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                line.to_owned()
            } else if leading_whitespace(line).starts_with(old_indent) {
                format!("{file_indent}{}", &line[old_indent.len()..])
            } else {
                format!("{file_indent}{}", line.trim_start_matches([' ', '\t']))
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn split_lines_keep_ending(text: &str) -> Vec<(&str, &str)> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let start = index;
        while index < bytes.len() && bytes[index] != b'\n' {
            index += 1;
        }
        if index < bytes.len() {
            index += 1;
        }
        let line = &text[start..index];
        if let Some(body) = line.strip_suffix("\r\n") {
            out.push((body, "\r\n"));
        } else if let Some(body) = line.strip_suffix('\n') {
            out.push((body, "\n"));
        } else {
            out.push((line, ""));
        }
    }
    out
}

fn ending_of_line_at(text: &str, index: usize) -> Option<&'static str> {
    let bytes = text.as_bytes();
    let index = index.min(text.len());
    let newline = text[index..]
        .find('\n')
        .map(|offset| index + offset)
        .or_else(|| text[..index].rfind('\n'));
    newline.map(|position| {
        if position > 0 && bytes[position - 1] == b'\r' {
            "\r\n"
        } else {
            "\n"
        }
    })
}

fn lcs_line_opcodes(old: &[&str], new: &[&str]) -> Vec<(u8, usize, usize, usize, usize)> {
    lcs_opcodes(old, new)
}

fn lcs_opcodes<T: PartialEq>(old: &[T], new: &[T]) -> Vec<(u8, usize, usize, usize, usize)> {
    // 0 = equal, 1 = delete, 2 = insert, 3 = replace
    let n = old.len();
    let m = new.len();
    let mut table = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            table[i][j] = if old[i] == new[j] {
                table[i + 1][j + 1] + 1
            } else {
                table[i + 1][j].max(table[i][j + 1])
            };
        }
    }
    let mut ops = Vec::new();
    let (mut i, mut j) = (0usize, 0usize);
    while i < n || j < m {
        if i < n && j < m && old[i] == new[j] {
            let (si, sj) = (i, j);
            while i < n && j < m && old[i] == new[j] {
                i += 1;
                j += 1;
            }
            ops.push((0, si, i, sj, j));
        } else if j == m || (i < n && table[i + 1][j] >= table[i][j + 1]) {
            let start = i;
            while i < n
                && (j == m || table[i + 1][j] >= table[i][j + 1])
                && !(j < m && old[i] == new[j])
            {
                i += 1;
            }
            if i == start {
                i += 1;
            }
            ops.push((1, start, i, j, j));
        } else {
            let start = j;
            while j < m && !(i < n && old[i] == new[j]) {
                j += 1;
            }
            if j == start {
                j += 1;
            }
            ops.push((2, i, i, start, j));
        }
    }
    // Coalesce an adjacent delete+insert into a replace block.
    let mut merged = Vec::new();
    let mut idx = 0usize;
    while idx < ops.len() {
        if idx + 1 < ops.len()
            && ((ops[idx].0 == 1 && ops[idx + 1].0 == 2)
                || (ops[idx].0 == 2 && ops[idx + 1].0 == 1))
        {
            let first = ops[idx];
            let second = ops[idx + 1];
            let (di1, di2, dj1, dj2) = if first.0 == 1 {
                (first.1, first.2, second.3, second.4)
            } else {
                (second.1, second.2, first.3, first.4)
            };
            merged.push((3, di1, di2, dj1, dj2));
            idx += 2;
        } else {
            merged.push(ops[idx]);
            idx += 1;
        }
    }
    merged
}

/// Oracle `_unicode_edit_plan`: the normalized old text and the old->new
/// opcodes computed independent of any file region, so `replace_all` reuses
/// one plan for every match (each occurrence may hold different typography).
struct UnicodePlan {
    norm_old: Vec<char>,
    opcodes: Vec<(u8, usize, usize, usize, usize)>,
}

fn unicode_edit_plan(old_string: &str, new_string: &str) -> UnicodePlan {
    let norm_old: Vec<char> = unicode_normalize(old_string).chars().collect();
    let new_chars: Vec<char> = new_string.chars().collect();
    let opcodes = if norm_old.len().saturating_mul(new_chars.len()) <= 4_000_000 {
        lcs_opcodes(&norm_old, &new_chars)
    } else {
        // Bounded like `similarity`: treat an oversized plan as a full replace.
        vec![(3, 0, norm_old.len(), 0, new_chars.len())]
    };
    UnicodePlan { norm_old, opcodes }
}

/// Oracle `_preserve_unicode_in_replacement`: apply only the old->new edits
/// onto `file_region`'s original (Unicode) text, so a `unicode_normalized`
/// match does not flatten the file's em-dashes/smart quotes. Unchanged spans
/// keep the file's bytes; inserted/replaced spans come from `new_string`.
fn preserve_unicode_in_replacement(
    file_region: &str,
    new_string: &str,
    plan: &UnicodePlan,
) -> String {
    let normalized_region: Vec<char> = unicode_normalize(file_region).chars().collect();
    if normalized_region != plan.norm_old {
        return new_string.to_owned(); // strategy shouldn't have fired; fall back
    }
    let file_chars: Vec<char> = file_region.chars().collect();
    let new_chars: Vec<char> = new_string.chars().collect();
    let orig_to_norm = build_orig_to_norm_map(file_region);
    let mut out = String::with_capacity(file_region.len() + new_string.len());
    for &(tag, i1, i2, j1, j2) in &plan.opcodes {
        match tag {
            0 => {
                // The original char owning norm index i1, even one inside a
                // multi-char expansion (em-dash -> '--').
                let orig_start = orig_to_norm
                    .partition_point(|&value| value <= i1)
                    .saturating_sub(1)
                    .min(file_chars.len());
                let orig_end =
                    norm_end_to_orig(&orig_to_norm, orig_start, i2).min(file_chars.len());
                if orig_end > orig_start {
                    for ch in &file_chars[orig_start..orig_end] {
                        out.push(*ch);
                    }
                }
            }
            1 => {}
            _ => {
                if j1 < j2 && j2 <= new_chars.len() {
                    for ch in &new_chars[j1..j2] {
                        out.push(*ch);
                    }
                }
            }
        }
    }
    out
}

fn keep_untouched_line_endings(original: &str, edited: &str, fallback: Option<&str>) -> String {
    let old = split_lines_keep_ending(original);
    let new = split_lines_keep_ending(edited);
    let shortest = old.len().min(new.len());
    let mut head = 0usize;
    while head < shortest && old[head].0 == new[head].0 {
        head += 1;
    }
    let mut tail = 0usize;
    while tail < shortest - head && old[old.len() - 1 - tail].0 == new[new.len() - 1 - tail].0 {
        tail += 1;
    }
    let old_end = old.len() - tail;
    let new_end = new.len() - tail;
    let ending_near = |index: usize| -> &str {
        for candidate in [Some(index), index.checked_sub(1)] {
            if let Some(candidate) = candidate {
                if candidate < old.len() && !old[candidate].1.is_empty() {
                    return old[candidate].1;
                }
            }
        }
        fallback.unwrap_or("")
    };
    let old_span: Vec<&str> = old[head..old_end].iter().map(|line| line.0).collect();
    let new_span: Vec<&str> = new[head..new_end].iter().map(|line| line.0).collect();
    let mut blocks: Vec<(u8, usize, usize, usize, usize)> = Vec::new();
    blocks.push((0, 0, head, 0, head));
    if old_span.is_empty() && new_span.is_empty() {
        // nothing in the middle
    } else if !old_span.is_empty() && !new_span.is_empty() {
        let matched = if old_span.len().saturating_mul(new_span.len()) <= 4_000_000 {
            lcs_line_opcodes(&old_span, &new_span)
                .iter()
                .filter(|op| op.0 == 0)
                .map(|op| op.2 - op.1)
                .sum::<usize>()
        } else {
            0
        };
        let in_place = old_span
            .iter()
            .zip(new_span.iter())
            .filter(|(old_line, new_line)| old_line == new_line)
            .count();
        if old_span.len() == new_span.len() && in_place >= matched {
            blocks.push((4, head, old_end, head, new_end));
        } else if max_span_len(old_span.len(), new_span.len()) > 20_000
            || old_span.len().saturating_mul(new_span.len()) > 4_000_000
        {
            blocks.push((4, head, old_end, head, new_end));
        } else {
            for (tag, i1, i2, j1, j2) in lcs_line_opcodes(&old_span, &new_span) {
                blocks.push((tag, i1 + head, i2 + head, j1 + head, j2 + head));
            }
        }
    } else if old_span.is_empty() {
        blocks.push((2, head, head, head, new_end));
    } else {
        blocks.push((1, head, old_end, head, head));
    }
    blocks.push((0, old_end, old.len(), new_end, new.len()));

    let mut out = String::new();
    for (tag, i1, i2, j1, j2) in blocks {
        if tag == 1 {
            continue;
        }
        for offset in 0..j2.saturating_sub(j1) {
            let new_line = new[j1 + offset];
            let at = i1 + offset;
            let mut ending = new_line.1;
            if tag == 0 || tag == 4 {
                let same_line =
                    tag == 0 || (at < i2 && old.get(at).is_some_and(|line| line.0 == new_line.0));
                if same_line
                    && old
                        .get(at)
                        .is_some_and(|line| line.1.is_empty() == ending.is_empty())
                {
                    ending = old[at].1;
                } else if !ending.is_empty() {
                    let near = if tag == 0 || at < i2 {
                        at
                    } else {
                        i2.saturating_sub(1)
                    };
                    let near_ending = ending_near(near);
                    if !near_ending.is_empty() {
                        ending = near_ending;
                    }
                }
            } else if !ending.is_empty() {
                let near_ending = ending_near(i1);
                if !near_ending.is_empty() {
                    ending = near_ending;
                }
            }
            out.push_str(new_line.0);
            out.push_str(ending);
        }
    }
    out
}

fn max_span_len(left: usize, right: usize) -> usize {
    left.max(right)
}

fn with_local_line_endings(content: &str, start: usize, end: usize, replacement: &str) -> String {
    let bytes = content.as_bytes();
    if end > start && end < bytes.len() && bytes[end - 1] == b'\r' && bytes[end] == b'\n' {
        let mut expanded = replacement.to_owned();
        expanded.push('\n');
        let mut result = with_local_line_endings(content, start, end + 1, &expanded);
        result.pop();
        return result;
    }
    if !replacement.contains('\n') {
        return replacement.to_owned();
    }
    let mut region = content[start..end].to_owned();
    let newline = if region.ends_with('\n') {
        None
    } else {
        content[end..].find('\n').map(|offset| end + offset)
    };
    if let Some(newline) = newline {
        if newline > end && bytes[newline - 1] == b'\r' {
            region.push_str("\r\n");
        } else {
            region.push('\n');
        }
    }
    let fallback = ending_of_line_at(content, end.saturating_sub(1).max(start));
    keep_untouched_line_endings(&region, replacement, fallback)
}

fn apply_replacements(
    content: &str,
    matches: &[Span],
    new_string: &str,
    old_string: Option<&str>,
    unicode_plan: Option<&UnicodePlan>,
) -> String {
    let mut result = content.to_owned();
    let mut ordered = matches.to_vec();
    ordered.sort_by_key(|(start, _)| *start);
    let mut right_start = content.len();
    for (original_start, original_end) in ordered.into_iter().rev() {
        let region = &content[original_start..original_end];
        let mut adjusted = match old_string {
            Some(old) => {
                let base = match unicode_plan {
                    Some(plan) => preserve_unicode_in_replacement(region, new_string, plan),
                    None => new_string.to_owned(),
                };
                reindent_replacement(
                    region,
                    old,
                    &base,
                    match_starts_mid_line(content, original_start, original_end),
                )
            }
            None => new_string.to_owned(),
        };
        let mut start = original_start;
        let mut end = original_end;
        if end > start
            && start > 0
            && content.as_bytes().get(start - 1) == Some(&b'\r')
            && content.as_bytes().get(start) == Some(&b'\n')
        {
            start -= 1;
        }
        if end > right_start {
            end = right_start;
            if result[end..].starts_with("\r\n") && adjusted.ends_with('\r') {
                adjusted.pop();
            }
        }
        adjusted = with_local_line_endings(content, start, end, &adjusted);
        right_start = start;
        result.replace_range(start..end, &adjusted);
    }
    result
}

fn backslash_runs(text: &str) -> Vec<usize> {
    let mut runs = Vec::new();
    let mut current = 0usize;
    for ch in text.chars() {
        if ch == '\\' {
            current += 1;
        } else if current > 0 {
            runs.push(current);
            current = 0;
        }
    }
    if current > 0 {
        runs.push(current);
    }
    runs
}

fn has_lone_cr(text: &str) -> bool {
    let chars: Vec<char> = text.chars().collect();
    chars
        .iter()
        .enumerate()
        .any(|(index, ch)| *ch == '\r' && chars.get(index + 1) != Some(&'\n'))
}

fn matched_regions(content: &str, matches: &[Span]) -> String {
    matches
        .iter()
        .map(|(start, end)| &content[*start..*end])
        .collect()
}

fn detect_escape_drift(
    content: &str,
    matches: &[Span],
    old_string: &str,
    new_string: &str,
) -> Option<String> {
    let has_quote_suspects = new_string.contains("\\'") || new_string.contains("\\\"");
    if !has_quote_suspects && !old_string.contains('\\') {
        return None;
    }
    let regions = matched_regions(content, matches);
    if has_quote_suspects {
        for suspect in ["\\'", "\\\""] {
            if new_string.contains(suspect)
                && old_string.contains(suspect)
                && !regions.contains(suspect)
            {
                let plain = &suspect[1..];
                return Some(format!(
                    "Escape-drift detected: old_string and new_string contain the literal sequence {suspect:?} but the matched region of the file does not. This is almost always a tool-call serialization artifact where an apostrophe or quote got prefixed with a spurious backslash. Re-read the file with read_file and pass old_string/new_string without backslash-escaping {plain:?} characters."
                ));
            }
        }
    }
    if new_string.contains("\\n") {
        let old_literals = old_string.matches("\\n").count();
        for (start, end) in matches {
            let region = &content[*start..*end];
            if region.contains('\n') && old_literals > region.matches("\\n").count() {
                return Some(
                    "Escape-drift detected: old_string contains more literal '\\\\n' sequences than the matched region of the file, which has real line breaks there instead. This is almost always a tool-call serialization artifact where a line break got escaped one extra time; new_string would write it as backslash + n. Re-read the file with read_file and pass old_string/new_string with actual line breaks, keeping only the '\\\\n' sequences that appear literally in the file."
                        .to_owned(),
                );
            }
        }
    }
    let old_runs = backslash_runs(old_string);
    let file_runs = backslash_runs(&regions);
    if old_runs.is_empty()
        || file_runs.is_empty()
        || old_runs.len() != file_runs.len()
        || old_runs == file_runs
        || old_runs
            .iter()
            .zip(file_runs.iter())
            .any(|(old, file)| *old != *file * 2)
        || !(file_runs.iter().any(|run| *run >= 2) || file_runs.len() >= 2)
        || backslash_runs(new_string) == file_runs
    {
        return None;
    }
    Some(
        "Escape-drift detected: every backslash run in old_string is exactly twice as long as in the matched region of the file (e.g. the file has `\\\\` where old_string has `\\\\\\\\`). The tool-call arguments were JSON-escaped one extra time; applying new_string verbatim would double every backslash in the file. Re-read the file with read_file and resend old_string/new_string with the backslash counts exactly as they appear in the file."
            .to_owned(),
    )
}

fn maybe_unescape_new_string(
    new_string: &str,
    content: &str,
    matches: &[Span],
    old_string: &str,
) -> String {
    if !new_string.contains("\\t") && !new_string.contains("\\r") {
        return new_string.to_owned();
    }
    let regions = matched_regions(content, matches);
    let mut out = new_string.to_owned();
    for (literal, control) in [("\\t", '\t'), ("\\r", '\r')] {
        let typed = if control == '\t' {
            old_string.contains('\t')
        } else {
            has_lone_cr(old_string)
        };
        if out.contains(literal)
            && regions.contains(control)
            && (old_string.contains(literal) || typed)
        {
            out = out.replace(literal, &control.to_string());
        }
    }
    out
}

fn format_match_locations(content: &str, matches: &[Span], cap: usize) -> String {
    let mut rows = Vec::new();
    for (start, _) in matches.iter().take(cap) {
        let line_number = content[..*start].matches('\n').count() + 1;
        let line_start = content[..*start]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let line_end = content[line_start..]
            .find('\n')
            .map(|offset| line_start + offset)
            .unwrap_or(content.len());
        let mut snippet = content[line_start..line_end].trim().to_owned();
        if snippet.chars().count() > 80 {
            snippet = format!("{}...", snippet.chars().take(77).collect::<String>());
        }
        rows.push(format!("  L{line_number}: {snippet}"));
    }
    let extra = matches.len().saturating_sub(cap);
    if extra > 0 {
        rows.push(format!("  ... and {extra} more"));
    }
    rows.join("\n")
}

fn visualize_whitespace(line: &str) -> String {
    let stripped = line.trim_start_matches([' ', '\t']);
    let prefix = &line[..line.len() - stripped.len()];
    format!(
        "{}{}",
        prefix.replace('\t', "→").replace(' ', "·"),
        stripped
    )
}

fn find_closest_lines(old_string: &str, content: &str) -> String {
    let old_lines: Vec<&str> = old_string.lines().collect();
    let content_lines: Vec<&str> = content.lines().collect();
    if old_lines.is_empty() || content_lines.is_empty() {
        return String::new();
    }
    let anchor = if !old_lines[0].trim().is_empty() {
        old_lines[0].trim()
    } else {
        match old_lines
            .iter()
            .map(|line| line.trim())
            .find(|line| !line.is_empty())
        {
            Some(anchor) => anchor,
            None => return String::new(),
        }
    };
    let mut scored = content_lines
        .iter()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(index, line)| (similarity(anchor, line.trim()), index))
        .collect::<Vec<_>>();
    scored.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let top = scored
        .into_iter()
        .filter(|(score, _)| *score > 0.3)
        .take(3)
        .collect::<Vec<_>>();
    if top.is_empty() {
        return String::new();
    }
    let mut seen = Vec::<(usize, usize)>::new();
    let mut parts = Vec::new();
    for (_, line_index) in &top {
        let start = line_index.saturating_sub(2);
        let end = (line_index + old_lines.len() + 2).min(content_lines.len());
        if seen.contains(&(start, end)) {
            continue;
        }
        seen.push((start, end));
        parts.push(
            (start..end)
                .map(|line| format!("{:4}| {}", line + 1, content_lines[line]))
                .collect::<Vec<_>>()
                .join("\n"),
        );
    }
    let mut result = parts.join("\n---\n");
    let best_line = content_lines[top[0].1];
    if best_line.trim() == anchor && best_line != old_lines[0] {
        result.push_str(&format!(
            "\n\nWhitespace difference detected (→ = tab, · = space):\n  file has: {}\n  you sent: {}\nUse the exact whitespace shown in 'file has'.",
            visualize_whitespace(best_line),
            visualize_whitespace(old_lines[0])
        ));
    }
    result
}

fn run_strategy_chain(
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
    strategies: &[(&'static str, StrategyFn)],
) -> Option<Result<FuzzyEdit, String>> {
    for (name, strategy) in strategies {
        let matches = strategy(content, old_string);
        if matches.is_empty() {
            continue;
        }
        if matches.len() > 1 && !replace_all {
            return Some(Err(format!(
                "Found {} matches for old_string. old_string occurs {} times. Provide more context to make it unique, or use replace_all=True. Matches:\n{}",
                matches.len(),
                matches.len(),
                format_match_locations(content, &matches, 5)
            )));
        }
        if replace_all && matches.len() > 1 && is_similarity_strategy(name) {
            return Some(Err(format!(
                "Found {} approximate matches via the '{name}' strategy; replace_all only applies to exact matches. Provide the precise text (whitespace included) so an exact/line-trimmed match can be made.",
                matches.len()
            )));
        }
        if *name != "exact" {
            if let Some(error) = detect_escape_drift(content, &matches, old_string, new_string) {
                return Some(Err(error));
            }
        }
        let effective_new = maybe_unescape_new_string(new_string, content, &matches, old_string);
        let unicode_plan = if *name == "unicode_normalized" {
            Some(unicode_edit_plan(old_string, &effective_new))
        } else {
            None
        };
        let new_content = apply_replacements(
            content,
            &matches,
            &effective_new,
            if *name == "exact" {
                None
            } else {
                Some(old_string)
            },
            unicode_plan.as_ref(),
        );
        let mut notes = Vec::new();
        if let Some(note) = boundary_note(name) {
            notes.push(note);
        }
        return Some(Ok(FuzzyEdit {
            content: new_content,
            notes,
        }));
    }
    None
}

fn gutter_prefix(line: &str) -> Option<(u64, usize)> {
    let mut digits = String::new();
    for (index, ch) in line.char_indices() {
        if ch.is_ascii_digit() {
            digits.push(ch);
            continue;
        }
        if ch == '|' && !digits.is_empty() {
            return digits.parse().ok().map(|number| (number, index + 1));
        }
        return None;
    }
    None
}

fn strip_line_number_gutter(text: &str, min_numbered: usize) -> Option<String> {
    let mut stripped = Vec::new();
    let mut expected: Option<u64> = None;
    let mut numbered = 0usize;
    for line in text.split('\n') {
        let mut content = line;
        match gutter_prefix(line) {
            Some((number, prefix_len)) => {
                if expected.is_some_and(|value| value != number) {
                    return None;
                }
                expected = Some(number);
                numbered += 1;
                content = &line[prefix_len..];
            }
            None => {
                if !line.trim().is_empty() {
                    return None;
                }
            }
        }
        if let Some(value) = expected {
            expected = Some(value + 1);
        }
        stripped.push(content.to_owned());
    }
    if numbered >= min_numbered {
        Some(stripped.join("\n"))
    } else {
        None
    }
}

fn has_gutter_line(text: &str) -> bool {
    text.split('\n').any(|line| gutter_prefix(line).is_some())
}

fn gutter_stripped_old(content: &str, old_string: &str) -> Option<(String, bool)> {
    let stripped = strip_line_number_gutter(old_string, 1)?;
    if stripped.trim().is_empty() || has_gutter_line(content) {
        return None;
    }
    // A single numbered line is only matched as a whole line (a bare `2|4`
    // stripped to `4` must not land inside `a = 4`).
    let whole_line_only = strip_line_number_gutter(old_string, 2).is_none();
    Some((stripped, whole_line_only))
}

fn gutter_recovery(
    content: &str,
    stripped_old: &str,
    whole_line_only: bool,
    new_string: &str,
    replace_all: bool,
) -> Option<Result<FuzzyEdit, String>> {
    let stripped_new = match strip_line_number_gutter(new_string, 1) {
        Some(stripped) => stripped,
        None => {
            if has_gutter_line(new_string) {
                return Some(Err(GUTTER_NEW_STRING_ERROR.to_owned()));
            }
            new_string.to_owned()
        }
    };
    if stripped_old == stripped_new {
        return Some(Err(IDENTICAL_STRINGS_ERROR.to_owned()));
    }
    let strategies: &[(&'static str, StrategyFn)] = if whole_line_only {
        &STRATEGIES[1..2]
    } else {
        &STRATEGIES[..PRECISE_STRATEGY_COUNT]
    };
    match run_strategy_chain(
        content,
        stripped_old,
        &stripped_new,
        replace_all,
        strategies,
    ) {
        Some(Ok(mut edit)) => {
            edit.notes.push(GUTTER_STRIPPED_NOTE.to_owned());
            Some(Ok(edit))
        }
        other => other,
    }
}

fn is_already_applied(content: &str, old_string: &str, new_string: &str) -> bool {
    if new_string.trim().chars().count() < 8 || !content.contains(new_string) {
        return false;
    }
    old_string == new_string || !content.contains(old_string)
}

fn fuzzy_find_and_replace(
    content: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<FuzzyEdit, String> {
    if old_string.is_empty() {
        return Err(EMPTY_OLD_STRING_ERROR.to_owned());
    }
    if old_string.trim().is_empty() {
        return Err(WHITESPACE_OLD_STRING_ERROR.to_owned());
    }
    if old_string == new_string {
        return Err(IDENTICAL_STRINGS_ERROR.to_owned());
    }
    let precise = &STRATEGIES[..PRECISE_STRATEGY_COUNT];
    let similarity_tier = &STRATEGIES[PRECISE_STRATEGY_COUNT..];
    if let Some(result) = run_strategy_chain(content, old_string, new_string, replace_all, precise)
    {
        return result;
    }
    let stripped = gutter_stripped_old(content, old_string);
    if let Some((stripped_old, whole_line_only)) = &stripped {
        if let Some(result) = gutter_recovery(
            content,
            stripped_old,
            *whole_line_only,
            new_string,
            replace_all,
        ) {
            return result;
        }
    } else if let Some(result) = run_strategy_chain(
        content,
        old_string,
        new_string,
        replace_all,
        similarity_tier,
    ) {
        return result;
    }
    let mut error = String::from("Could not find a match for old_string in the file");
    if stripped.is_some() {
        error.push_str(GUTTER_MISS_SUFFIX);
    }
    let hint = find_closest_lines(old_string, content);
    if !hint.is_empty() {
        error.push_str("\n\nDid you mean one of these sections?\n");
        error.push_str(&hint);
    }
    Err(error)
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
    let profile = probe_write_profile(&resolved);
    let content = read_text_file(&resolved, &raw)?.text;
    let edit = match fuzzy_find_and_replace(&content, &old_string, &new_string, replace_all) {
        Ok(edit) => edit,
        Err(error) => {
            if error.starts_with("Could not find")
                && is_already_applied(&content, &old_string, &new_string)
            {
                let mut result = Map::new();
                result.insert("success".to_owned(), json!(true));
                result.insert("no_change".to_owned(), json!(true));
                result.insert(
                    "note".to_owned(),
                    json!(format!(
                        "File already contains the target text — the edit appears to be already applied to {raw}. No write performed; do not re-send this patch."
                    )),
                );
                result.insert(
                    "files_modified".to_owned(),
                    json!([resolved.to_string_lossy().into_owned()]),
                );
                return Ok(Value::Object(result));
            }
            return Err(handler_err(error));
        }
    };
    // The fuzzy splice already gave each replacement the endings of the lines it
    // replaced and left every untouched byte as it was; restore a UTF-8 BOM.
    let mut payload = edit.content.clone();
    if profile.bom && !payload.starts_with('\u{feff}') {
        payload.insert(0, '\u{feff}');
    }
    if payload.len() > MAX_READ_FILE_BYTES as usize {
        return Err(handler_err(format!(
            "patched content for '{raw}' exceeds the {} byte cap; file unchanged",
            MAX_READ_FILE_BYTES
        )));
    }
    let diff = unified_diff(&content, &edit.content, &display_rel(&root, &resolved));
    // Every failure path above returns before the write, so a failed patch
    // never partially modifies the file.
    atomic_write(&resolved, payload.as_bytes())?;
    let verified = fs::read(&resolved)
        .map(|bytes| bytes == payload.as_bytes())
        .unwrap_or(false);
    if !verified {
        return Err(handler_err(format!(
            "patch verification failed for '{raw}': on-disk content does not match"
        )));
    }
    let resolved_text = resolved.to_string_lossy().into_owned();
    let mut result = Map::new();
    result.insert("success".to_owned(), json!(true));
    result.insert("diff".to_owned(), json!(diff));
    result.insert("files_modified".to_owned(), json!([resolved_text.clone()]));
    result.insert("resolved_path".to_owned(), json!(resolved_text));
    if !edit.notes.is_empty() {
        result.insert("note".to_owned(), json!(edit.notes.join("\n")));
    }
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

fn add_search_hint(result: &mut Map<String, Value>, truncated: bool, offset: usize, limit: usize) {
    if truncated {
        result.insert(
            "_hint".to_owned(),
            json!(format!(
                "Results truncated. Use offset={} to see more, or narrow with a more specific pattern or file_glob.",
                offset + limit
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
        add_search_hint(&mut result, truncated, offset, limit);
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
            let mut ordered = counts.iter().collect::<Vec<_>>();
            ordered.sort_by(|left, right| right.1.cmp(left.1).then_with(|| left.0.cmp(right.0)));
            let counts_map: Map<String, Value> = ordered
                .into_iter()
                .map(|(path, count)| (path.clone(), json!(count)))
                .collect();
            result.insert("counts".to_owned(), Value::Object(counts_map));
            add_search_extras(&mut result, scan_truncated, omitted);
            add_search_hint(&mut result, scan_truncated, offset, limit);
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
            add_search_hint(&mut result, truncated, offset, limit);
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
                } else {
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
                }
            }
            let truncated = scan_truncated || end < matched_lines.len();
            add_search_extras(&mut result, truncated, omitted);
            add_search_hint(&mut result, truncated, offset, limit);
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
    "Read a text file with line numbers and pagination, or list a directory. Use offset/limit for large files. UTF-8 (with or without BOM) and UTF-16 are decoded; binary files are refused.";
const WRITE_DESCRIPTION: &str =
    "Write content to a file, completely replacing existing content. Creates parent directories as needed. Existing line endings and a UTF-8 BOM are preserved. Writes are verified by reading the file back.";
const PATCH_DESCRIPTION: &str =
    "Targeted find-and-replace edits in files. Use this instead of sed/awk in terminal. Uses fuzzy matching (9 strategies) so minor whitespace/indentation differences won't break it. Returns a unified diff. Finds a unique string and replaces it.";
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
            "Exact text to find and replace. Must be unique in the file unless replace_all=true. Include surrounding context lines to ensure uniqueness.",
        )
        .property_documented(
            "new_string",
            PropertySchema::plain_string(),
            "Changed replacement text; it must differ from old_string. Pass empty string '' to delete the matched text.",
        )
        .property_default(
            "replace_all",
            PropertySchema::boolean(),
            "Replace all occurrences instead of requiring a unique match",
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
