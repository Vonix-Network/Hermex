//! `/api/fs/*` thin parity routes: local filesystem listing, text read/write,
//! stat, git root, default cwd and in-place rename, with the oracle's path
//! resolution, sensitive-path denylist and response/error shapes.

use crate::home::ProfileHome;
use crate::web_server::{method_not_allowed, Request, Response};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

pub const FS_TEXT_SOURCE_MAX_BYTES: u64 = 64 * 1024 * 1024;
pub const FS_TEXT_PREVIEW_MAX_BYTES: usize = 512 * 1024;
pub const FS_TEXT_WRITE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const FS_DATA_URL_MAX_BYTES: u64 = 16 * 1024 * 1024;

pub const FS_READDIR_HIDDEN: [&str; 13] = [
    ".git",
    ".hg",
    ".svn",
    ".cache",
    ".next",
    ".turbo",
    ".venv",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
    "target",
    "venv",
];

const SENSITIVE_BASENAMES: [&str; 30] = [
    "auth.json",
    "auth.lock",
    "credentials",
    "config.yaml",
    ".anthropic_oauth.json",
    "google_token.json",
    "google_client_secret.json",
    "google_oauth_pending.json",
    "google_oauth.json",
    "webhook_subscriptions.json",
    ".env",
    ".op.env",
    "vault.key",
    "vault.json.enc",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
    "proxy_token",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    "backend_migration.json",
];

const SENSITIVE_DIR_PARTS: [&[&str]; 9] = [
    &["mcp-tokens"],
    &["pairing"],
    &["platforms", "pairing"],
    &["whatsapp", "session"],
    &["platforms", "whatsapp", "session"],
    &["matrix", "store"],
    &["platforms", "matrix", "store"],
    &[".ssh"],
    &[".aws"],
];

const HOME_CREDENTIAL_DIR_SEQUENCES: [&[&str]; 8] = [
    &[".ssh"],
    &[".aws"],
    &[".gnupg"],
    &[".kube"],
    &[".docker"],
    &[".azure"],
    &[".config", "gh"],
    &[".config", "gcloud"],
];

const HOME_ONLY_STORES: [&str; 2] = ["backend_migration", "backend_migration.json"];

const SECRET_CACHE_FILES: [&str; 4] = [
    "bws_cache.json",
    "bws_cache.enc.json",
    "op_cache.json",
    "photon-sidecar.json",
];

const FS_ERROR_LIMIT: u64 = 50;

fn detail_error(status: u16, message: &str) -> Response {
    Response::json(status, &json!({ "detail": message }))
}

fn percent_decode_once(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[index + 1] as char).to_digit(16)?;
            let lo = (bytes[index + 2] as char).to_digit(16)?;
            out.push((hi * 16 + lo) as u8);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn file_url_path(url: &str) -> Result<String, String> {
    let rest = url
        .get(5..)
        .ok_or_else(|| "file: URL is invalid".to_owned())?;
    let rest = rest.strip_prefix("//").unwrap_or(rest);
    let (host, path) = match rest.split_once('/') {
        Some((host, path)) if !rest.starts_with('/') => (host, format!("/{path}")),
        _ => ("", rest.to_owned()),
    };
    if path.to_ascii_lowercase().contains("%2f") {
        return Err("file: URL encodes a path separator".to_owned());
    }
    let host = host.split('@').next().unwrap_or(host);
    if !host.is_empty() && !host.eq_ignore_ascii_case("localhost") {
        return Err("file: URL names another host".to_owned());
    }
    percent_decode_once(&path).ok_or_else(|| "file: URL is invalid".to_owned())
}

pub fn expand_home_path(raw: &str) -> PathBuf {
    if raw == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home);
        }
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

/// Python `Path.resolve(strict=False)` equivalent for POSIX: resolve existing
/// components through symlinks, fold `.`/`..`, leave missing tails lexical.
pub fn resolve_lexical(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut unresolved: Vec<std::ffi::OsString> = Vec::new();
    let mut probe = path.to_path_buf();
    if let Ok(canonical) = std::fs::canonicalize(&probe) {
        let mut result = canonical;
        for part in unresolved.iter().rev() {
            if part == "." {
                continue;
            }
            if part == ".." {
                result.pop();
            } else {
                result.push(part);
            }
        }
        return result;
    }
    if let Some(name) = probe.file_name() {
        unresolved.push(name.to_os_string());
    }
    if !probe.pop() {
        return path.to_path_buf();
    }
    while let Some(name) = probe.file_name() {
        unresolved.push(name.to_os_string());
        if !probe.pop() {
            break;
        }
    }
    let mut result = probe;
    for part in unresolved.iter().rev() {
        if part == "." {
            continue;
        }
        if part == ".." {
            result.pop();
        } else {
            result.push(part);
        }
    }
    result
}

fn decoded_candidate(raw: &str, cwd: &Path) -> Option<PathBuf> {
    let decoded = percent_decode_once(raw)?;
    let decoded_path = Path::new(&decoded);
    if decoded_path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
        && !raw.split('/').any(|segment| segment == "..")
    {
        return None;
    }
    if decoded
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return None;
    }
    let candidate = expand_home_path(&decoded);
    let absolute = if candidate.is_absolute() {
        candidate
    } else {
        cwd.join(candidate)
    };
    Some(resolve_lexical(&absolute))
}

/// `_fs_path`: required non-empty, NUL-free, `file:` URLs decoded once,
/// relative resolved against `cwd`, percent-decode fallback only when the
/// literal path does not exist.
pub fn fs_path(raw_path: &str, decode_fallback: bool) -> Result<PathBuf, (u16, String)> {
    let raw = raw_path.trim();
    if raw.is_empty() {
        return Err((400, "Path is required".to_owned()));
    }
    if raw.contains('\0') {
        return Err((400, "Invalid path".to_owned()));
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let from_url = raw.to_ascii_lowercase().starts_with("file:");
    let raw = if from_url {
        file_url_path(raw).map_err(|error| (400, error))?
    } else {
        raw.to_owned()
    };
    let candidate_path = expand_home_path(&raw);
    let absolute = if candidate_path.is_absolute() {
        candidate_path
    } else {
        cwd.join(candidate_path)
    };
    let mut candidate = resolve_lexical(&absolute);
    if decode_fallback && !from_url && raw.contains('%') && !candidate.exists() {
        if let Some(decoded) = decoded_candidate(&raw, &cwd) {
            if decoded.exists() {
                candidate = decoded;
            }
        }
    }
    Ok(candidate)
}

fn lower_parts(path: &Path) -> Vec<String> {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_lowercase()),
            _ => None,
        })
        .collect()
}

fn contains_sequence(parts: &[String], sequence: &[&str]) -> bool {
    if sequence.is_empty() || parts.len() < sequence.len() {
        return false;
    }
    (0..=parts.len() - sequence.len()).any(|start| {
        parts[start..start + sequence.len()]
            .iter()
            .zip(sequence)
            .all(|(part, expected)| part == expected)
    })
}

fn is_sensitive_filename(name: &str) -> bool {
    let lowered = name.to_lowercase();
    if lowered == ".env" || lowered.starts_with(".env.") || lowered == ".envrc" {
        return true;
    }
    SENSITIVE_BASENAMES.contains(&lowered.as_str())
}

/// Name-only denylist check (`_is_sensitive_path`): basename plus credential
/// component runs anywhere in the path.
pub fn is_sensitive_path(path: &Path) -> bool {
    if let Some(name) = path.file_name() {
        if is_sensitive_filename(&name.to_string_lossy()) {
            return true;
        }
    }
    let parts = lower_parts(path);
    SENSITIVE_DIR_PARTS
        .iter()
        .chain(HOME_CREDENTIAL_DIR_SEQUENCES.iter())
        .any(|sequence| contains_sequence(&parts, sequence))
}

fn real_or_lexical(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    let mut probe = path.to_path_buf();
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    while let Some(name) = probe.file_name() {
        tail.push(name.to_os_string());
        if !probe.pop() {
            return path.to_path_buf();
        }
        if let Ok(canonical) = std::fs::canonicalize(&probe) {
            let mut result = canonical;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
    }
    path.to_path_buf()
}

fn hermes_homes(home: &ProfileHome) -> Vec<PathBuf> {
    let mut homes = vec![home.home.clone(), home.root.clone()];
    for key in ["HERMEX_HOME", "HERMES_HOME"] {
        if let Some(root) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            homes.push(PathBuf::from(root));
        }
    }
    homes
}

/// Resolution-aware sensitive check (`_is_local_sensitive_path`): also catches
/// symlinks into credential stores and the per-home Hermes stores.
pub fn is_sensitive_local(path: &Path, home: &ProfileHome) -> bool {
    if is_sensitive_path(path) {
        return true;
    }
    let real = real_or_lexical(path);
    if is_sensitive_path(&real) {
        return true;
    }
    let real_str = real.to_string_lossy().to_ascii_lowercase();
    for hermes_home in hermes_homes(home) {
        let home_real = real_or_lexical(&hermes_home);
        let mut guarded: Vec<PathBuf> = vec![
            hermes_home.join("mcp-tokens"),
            hermes_home.join("pairing"),
            hermes_home.join("platforms/pairing"),
            hermes_home.join("whatsapp/session"),
            hermes_home.join("platforms/whatsapp/session"),
            hermes_home.join("matrix/store"),
            hermes_home.join("platforms/matrix/store"),
            hermes_home.join("backend_migration"),
        ];
        for name in HOME_ONLY_STORES {
            guarded.push(hermes_home.join(name));
        }
        for name in SECRET_CACHE_FILES {
            guarded.push(hermes_home.join(name));
        }
        for store in guarded {
            let store_real = real_or_lexical(&store);
            let store_str = store_real.to_string_lossy().to_ascii_lowercase();
            if real_str == store_str
                || real_str.starts_with(&format!("{store_str}{}", std::path::MAIN_SEPARATOR))
            {
                return true;
            }
            let _ = &home_real;
        }
    }
    if let Some(home_dir) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        for dir in [
            ".ssh",
            ".aws",
            ".gnupg",
            ".kube",
            ".docker",
            ".azure",
            ".config/gh",
            ".config/gcloud",
        ] {
            let store = PathBuf::from(&home_dir).join(dir);
            let store_real = real_or_lexical(&store);
            let store_str = store_real.to_string_lossy();
            if real == store_real || real.starts_with(&store_real) {
                return true;
            }
            let _ = store_str;
        }
        for file in [
            ".netrc",
            "_netrc",
            ".pgpass",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".env",
            ".op.env",
        ] {
            let store = PathBuf::from(&home_dir).join(file);
            if real == real_or_lexical(&store) {
                return true;
            }
        }
    }
    false
}

const PREVIEW_LANGUAGES: [(&str, &str); 32] = [
    (".c", "c"),
    (".conf", "ini"),
    (".cpp", "cpp"),
    (".css", "css"),
    (".csv", "csv"),
    (".go", "go"),
    (".graphql", "graphql"),
    (".h", "c"),
    (".hpp", "cpp"),
    (".html", "html"),
    (".java", "java"),
    (".js", "javascript"),
    (".json", "json"),
    (".jsx", "jsx"),
    (".kt", "kotlin"),
    (".lua", "lua"),
    (".md", "markdown"),
    (".mjs", "javascript"),
    (".py", "python"),
    (".rb", "ruby"),
    (".rs", "rust"),
    (".sh", "shell"),
    (".sql", "sql"),
    (".svg", "xml"),
    (".toml", "toml"),
    (".ts", "typescript"),
    (".tsx", "tsx"),
    (".txt", "text"),
    (".xml", "xml"),
    (".yaml", "yaml"),
    (".yml", "yaml"),
    (".zsh", "shell"),
];

const MIME_TYPES: [(&str, &str); 34] = [
    (".avi", "video/x-msvideo"),
    (".bmp", "image/bmp"),
    (".flac", "audio/flac"),
    (".gif", "image/gif"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".m4a", "audio/mp4"),
    (".mkv", "video/x-matroska"),
    (".mov", "video/quicktime"),
    (".mp3", "audio/mpeg"),
    (".mp4", "video/mp4"),
    (".ogg", "audio/ogg"),
    (".opus", "audio/ogg; codecs=opus"),
    (".png", "image/png"),
    (".svg", "image/svg+xml"),
    (".wav", "audio/wav"),
    (".webm", "video/webm"),
    (".webp", "image/webp"),
    (".html", "text/html"),
    (".htm", "text/html"),
    (".css", "text/css"),
    (".js", "text/javascript"),
    (".mjs", "text/javascript"),
    (".json", "application/json"),
    (".txt", "text/plain"),
    (".md", "text/markdown"),
    (".xml", "application/xml"),
    (".yaml", "application/yaml"),
    (".yml", "application/yaml"),
    (".toml", "application/toml"),
    (".pdf", "application/pdf"),
    (".zip", "application/zip"),
    (".gz", "application/gzip"),
    (".tar", "application/x-tar"),
];

pub fn mime_type(path: &Path) -> String {
    let suffix = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    MIME_TYPES
        .iter()
        .find(|(extension, _)| *extension == suffix.as_str())
        .map(|(_, mime)| (*mime).to_owned())
        .unwrap_or_else(|| "application/octet-stream".to_owned())
}

pub fn language_for(path: &Path) -> &'static str {
    let suffix = path
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy().to_lowercase()))
        .unwrap_or_default();
    PREVIEW_LANGUAGES
        .iter()
        .find(|(extension, _)| *extension == suffix.as_str())
        .map(|(_, language)| *language)
        .unwrap_or("text")
}

fn preview_type_path<'a>(requested: &str, target: &'a Path) -> PathBuf {
    let requested = requested.trim();
    let alias = if requested.to_ascii_lowercase().starts_with("file:") {
        match file_url_path(requested) {
            Ok(decoded) => PathBuf::from(decoded),
            Err(_) => return target.to_path_buf(),
        }
    } else {
        PathBuf::from(requested)
    };
    let known = language_for(&alias) != "text" || mime_type(&alias) != "application/octet-stream";
    if known {
        alias
    } else {
        target.to_path_buf()
    }
}

pub fn looks_binary(data: &[u8]) -> bool {
    if data.is_empty() {
        return false;
    }
    if data.contains(&0) {
        return true;
    }
    let suspicious = data
        .iter()
        .filter(|byte| **byte < 32 && !matches!(**byte, 9 | 10 | 13))
        .count();
    suspicious as f64 / data.len() as f64 > 0.12
}

fn regular_file(
    target: &Path,
    home: &ProfileHome,
) -> Result<(std::fs::Metadata, PathBuf), (u16, String)> {
    let metadata = match std::fs::metadata(target) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Err(match error.kind() {
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
                    (404, "File not found".to_owned())
                }
                std::io::ErrorKind::PermissionDenied => (403, "File is not readable".to_owned()),
                _ => (400, error.to_string()),
            })
        }
    };
    if metadata.is_dir() {
        return Err((400, "Path points to a directory".to_owned()));
    }
    if !metadata.is_file() {
        return Err((400, "Only regular files can be read".to_owned()));
    }
    if is_sensitive_local(target, home) {
        return Err((403, "Access to sensitive files is not allowed".to_owned()));
    }
    Ok((metadata, target.to_path_buf()))
}

pub fn percent_decode_query(raw: &str) -> String {
    percent_decode_once(raw).unwrap_or_else(|| raw.to_owned())
}

fn os_error_code(error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::NotFound => "ENOENT".to_owned(),
        std::io::ErrorKind::NotADirectory => "ENOTDIR".to_owned(),
        std::io::ErrorKind::PermissionDenied => "EACCES".to_owned(),
        _ => error
            .raw_os_error()
            .and_then(|code| {
                let text = error.to_string();
                text.strip_prefix(&format!("{code} ")).map(str::to_owned)
            })
            .unwrap_or_else(|| "read-error".to_owned()),
    }
}

fn fs_list(value: &str, home: &ProfileHome) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let entries = match std::fs::read_dir(&target) {
        Ok(scan) => scan,
        Err(error) => {
            return Response::json(200, &json!({"entries": [], "error": os_error_code(&error)}))
        }
    };
    let base = resolve_lexical(&target);
    let mut items: Vec<(bool, String, String)> = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if FS_READDIR_HIDDEN.contains(&name.as_str()) {
            continue;
        }
        let path = target.join(&name);
        if is_sensitive_local(&path, home) {
            continue;
        }
        if let Ok(metadata) = std::fs::symlink_metadata(&path) {
            let real = if metadata.file_type().is_symlink() {
                std::fs::canonicalize(&path).unwrap_or_else(|_| base.join(&name))
            } else {
                base.join(&name)
            };
            if is_sensitive_local(&real, home) {
                continue;
            }
        }
        let is_directory = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
        items.push((is_directory, name, path.to_string_lossy().into_owned()));
    }
    items.sort_by(|a, b| (!a.0, a.1.to_lowercase(), &a.1).cmp(&(!b.0, b.1.to_lowercase(), &b.1)));
    let entries: Vec<Value> = items
        .into_iter()
        .map(|(is_directory, name, path)| {
            json!({"name": name, "path": path, "isDirectory": is_directory})
        })
        .collect();
    Response::json(200, &json!({"entries": entries}))
}

fn fs_read_text(value: &str, home: &ProfileHome) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let (metadata, target) = match regular_file(&target, home) {
        Ok(found) => found,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    if metadata.len() > FS_TEXT_SOURCE_MAX_BYTES {
        return detail_error(413, "File too large");
    }
    let limit = metadata.len().min(FS_TEXT_PREVIEW_MAX_BYTES as u64) as usize;
    let data = match std::fs::read(&target) {
        Ok(mut data) => {
            data.truncate(limit);
            data
        }
        Err(error) => return detail_error(500, &format!("Could not read file: {error}")),
    };
    let type_path = preview_type_path(value, &target);
    let binary = looks_binary(&data[..data.len().min(4096)]);
    let text = String::from_utf8_lossy(&data);
    Response::json(
        200,
        &json!({
            "binary": binary,
            "byteSize": metadata.len(),
            "language": language_for(&type_path),
            "mimeType": mime_type(&type_path),
            "path": target.to_string_lossy(),
            "text": text,
            "truncated": metadata.len() > FS_TEXT_PREVIEW_MAX_BYTES as u64,
        }),
    )
}

fn atomic_write_text(target: &Path, content: &str) -> std::io::Result<usize> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let existing_mode = std::fs::metadata(target).ok().map(|metadata| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            metadata.permissions().mode()
        }
        #[cfg(not(unix))]
        {
            let _ = metadata;
            0
        }
    });
    let mut last_error = None;
    for attempt in 0..16u64 {
        let temp = parent.join(format!(
            ".{name}.{}.{}.tmp",
            std::process::id(),
            Instant::now().elapsed().as_nanos() + attempt as u128 + 1
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                last_error = Some(error);
                continue;
            }
            Err(error) => return Err(error),
        };
        let write_result = file
            .write_all(content.as_bytes())
            .and_then(|_| file.flush());
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        #[cfg(unix)]
        if let Some(mode) = existing_mode {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = existing_mode;
        drop(file);
        if let Err(error) = std::fs::rename(&temp, target) {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
        return Ok(content.len());
    }
    Err(last_error.unwrap_or_else(|| std::io::Error::other("could not stage temp file")))
}

fn fs_write_text(body: &[u8], home: &ProfileHome) -> Response {
    let payload: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return detail_error(400, "invalid JSON body"),
    };
    let raw_path = match payload.get("path").and_then(Value::as_str) {
        Some(path) => path,
        None => return detail_error(400, "Path is required"),
    };
    let content = payload.get("content").and_then(Value::as_str).unwrap_or("");
    let mut raw = raw_path.trim().to_owned();
    if raw.to_ascii_lowercase().starts_with("file:") {
        if let Ok(decoded) = file_url_path(&raw) {
            raw = decoded;
        }
    }
    if raw.contains("\\\\?\\") || raw.starts_with("\\\\.\\") {
        return detail_error(403, "Access to sensitive files is not allowed");
    }
    let target = match fs_path(raw_path, false) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    if is_sensitive_local(&target, home) || is_sensitive_local(Path::new(&raw), home) {
        return detail_error(403, "Access to sensitive files is not allowed");
    }
    let byte_size = content.len();
    if byte_size > FS_TEXT_WRITE_MAX_BYTES {
        return detail_error(413, "Content too large");
    }
    let metadata = match std::fs::metadata(&target) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            return detail_error(403, "File is not writable")
        }
        Err(error) => return detail_error(400, &error.to_string()),
    };
    if let Some(metadata) = &metadata {
        if metadata.is_dir() {
            return detail_error(400, "Path points to a directory");
        }
        if !metadata.is_file() {
            return detail_error(400, "Only regular files can be written");
        }
    }
    let parent = target
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    if !parent.is_dir() {
        return detail_error(400, "Parent directory does not exist");
    }
    match atomic_write_text(&target, content) {
        Ok(_) => Response::json(
            200,
            &json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "byteSize": byte_size,
            }),
        ),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            detail_error(403, "File is not writable")
        }
        Err(error) => detail_error(500, &format!("Could not write file: {error}")),
    }
}

fn stat_stamp(target: &Path, metadata: &std::fs::Metadata) -> String {
    #[cfg(unix)]
    let (dev, ino, mtime_ns, ctime_ns) = {
        use std::os::unix::fs::MetadataExt;
        (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128,
            metadata.ctime() as i128 * 1_000_000_000 + metadata.ctime_nsec() as i128,
        )
    };
    #[cfg(not(unix))]
    let (dev, ino, mtime_ns, ctime_ns) = (0i128, 0i128, 0i128, 0i128);
    let identity = format!(
        "{}\0{}\0{}\0{}\0{}\0{}",
        target.to_string_lossy(),
        dev,
        ino,
        metadata.len(),
        mtime_ns,
        ctime_ns
    );
    let mut hasher = Sha256::new();
    hasher.update(identity.as_bytes());
    let digest = format!("{:x}", hasher.finalize());
    digest[..32].to_owned()
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i128 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        metadata.mtime() as i128 * 1_000_000_000 + metadata.mtime_nsec() as i128
    }
    #[cfg(not(unix))]
    {
        metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_nanos() as i128)
            .unwrap_or(0)
    }
}

fn fs_stat(value: &str, home: &ProfileHome) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let (metadata, target) = match regular_file(&target, home) {
        Ok(found) => found,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let stamp = stat_stamp(&target, &metadata);
    let mtime_ms = mtime_ns(&metadata) as f64 / 1_000_000.0;
    Response::json(
        200,
        &json!({
            "mtimeMs": mtime_ms,
            "path": target.to_string_lossy(),
            "size": metadata.len(),
            "stamp": stamp,
        }),
    )
    .header("cache-control", "no-store")
}

fn if_none_match(request: &Request, etag: &str) -> bool {
    let Some(header) = request.header("if-none-match") else {
        return false;
    };
    header.split(',').map(str::trim).any(|tag| {
        let tag = tag.strip_prefix("W/").unwrap_or(tag);
        tag == etag || tag == "*"
    })
}

fn fs_read_data_url(request: &Request, value: &str, home: &ProfileHome) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let (metadata, target) = match regular_file(&target, home) {
        Ok(found) => found,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    if metadata.len() > FS_DATA_URL_MAX_BYTES {
        return detail_error(413, "File too large");
    }
    let etag = format!("\"{}\"", stat_stamp(&target, &metadata));
    if if_none_match(request, &etag) {
        return Response::new(304)
            .set_header("cache-control", "private, no-cache")
            .set_header("etag", &etag);
    }
    let data = match std::fs::read(&target) {
        Ok(data) => data,
        Err(error) => return detail_error(500, &format!("Could not read file: {error}")),
    };
    let encoded = BASE64_STANDARD.encode(&data);
    let type_path = preview_type_path(value, &target);
    let mime = mime_type(&type_path);
    Response::json(
        200,
        &json!({"dataUrl": format!("data:{mime};base64,{encoded}")}),
    )
    .set_header("cache-control", "private, no-cache")
    .set_header("etag", &etag)
}

fn quote_content_disposition_filename(name: &str) -> String {
    let mut encoded = String::with_capacity(name.len());
    for &byte in name.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-' | b'~' | b'/') {
            encoded.push(byte as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            encoded.push('%');
            encoded.push(HEX[(byte >> 4) as usize] as char);
            encoded.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    encoded
}

fn content_disposition(filename: &str) -> String {
    let encoded = quote_content_disposition_filename(filename);
    if encoded == filename {
        format!("attachment; filename=\"{filename}\"")
    } else {
        format!("attachment; filename*=utf-8''{encoded}")
    }
}

fn http_date(time: Option<std::time::SystemTime>) -> String {
    let seconds = time
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    chrono::DateTime::<chrono::Utc>::from_timestamp(seconds, 0)
        .map(|value| value.format("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_else(|| "Thu, 01 Jan 1970 00:00:00 GMT".to_owned())
}

fn download_etag(metadata: &std::fs::Metadata) -> String {
    let mtime = metadata
        .modified()
        .ok()
        .and_then(|value| value.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|duration| {
            duration.as_secs() as f64 + duration.subsec_nanos() as f64 / 1_000_000_000.0
        })
        .unwrap_or(0.0);
    let base = format!("{mtime}-{}", metadata.len());
    format!("\"{}\"", crate::skills_sync::md5_hex(base.as_bytes()))
}

fn fs_download(value: &str, home: &ProfileHome) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let (metadata, target) = match regular_file(&target, home) {
        Ok(found) => found,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let data = match std::fs::read(&target) {
        Ok(data) => data,
        Err(error) => return detail_error(500, &format!("Could not read file: {error}")),
    };
    let filename = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned());
    Response::bytes(200, &mime_type(&target), data)
        .set_header("content-disposition", &content_disposition(&filename))
        .set_header("content-length", &metadata.len().to_string())
        .set_header("accept-ranges", "bytes")
        .set_header("last-modified", &http_date(metadata.modified().ok()))
        .set_header("etag", &download_etag(&metadata))
}

pub fn find_git_root(start: &Path) -> Option<String> {
    let mut directory = start.to_path_buf();
    for _ in 0..50 {
        if directory.join(".git").exists() {
            return Some(directory.to_string_lossy().into_owned());
        }
        let parent = directory.parent()?.to_path_buf();
        directory = parent;
    }
    None
}

fn fs_git_root(value: &str) -> Response {
    let target = match fs_path(value, true) {
        Ok(target) => target,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let start = match std::fs::metadata(&target) {
        Ok(metadata) if metadata.is_dir() => target.clone(),
        _ => target
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| target.clone()),
    };
    Response::json(200, &json!({"root": find_git_root(&start)}))
}

fn config_terminal_cwd(home: &ProfileHome) -> Option<String> {
    let config = crate::config::load(home, false).ok()?;
    config
        .get("terminal")
        .and_then(|terminal| terminal.get("cwd"))
        .and_then(serde_yaml::Value::as_str)
        .map(str::to_owned)
}

pub fn default_cwd(home: &ProfileHome) -> PathBuf {
    let candidates = [
        config_terminal_cwd(home),
        std::env::var("TERMINAL_CWD").ok(),
    ];
    for raw in candidates.into_iter().flatten() {
        let raw = raw.trim();
        if matches!(raw, "" | "." | "auto" | "cwd") {
            continue;
        }
        let expanded = expand_home_path(raw);
        let resolved = resolve_lexical(&expanded);
        if resolved.is_dir() {
            return resolved;
        }
    }
    std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn git_branch(cwd: &Path) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["branch", "--show-current"])
        .output();
    match output {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim().to_owned()
        }
        _ => String::new(),
    }
}

fn fs_default_cwd(home: &ProfileHome) -> Response {
    let cwd = default_cwd(home);
    let branch = git_branch(&cwd);
    Response::json(
        200,
        &json!({"cwd": cwd.to_string_lossy(), "branch": branch}),
    )
}

fn configured_terminal_backend(home: &ProfileHome) -> String {
    crate::config::load(home, false)
        .ok()
        .and_then(|config| {
            config
                .get("terminal")
                .and_then(|terminal| terminal.get("backend"))
                .and_then(serde_yaml::Value::as_str)
                .map(str::to_owned)
        })
        .map(|backend| backend.trim().to_lowercase())
        .filter(|backend| !backend.is_empty())
        .unwrap_or_else(|| "local".to_owned())
}

fn validate_rename_name(raw: &str) -> Result<String, (u16, String)> {
    if raw.contains('\0') {
        return Err((400, "Invalid name".to_owned()));
    }
    let name = raw.trim();
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err((400, "Invalid name".to_owned()));
    }
    Ok(name.to_owned())
}

fn is_ancestor_or_equal(path: &Path, other: &Path) -> bool {
    path == other || other.starts_with(path)
}

fn path_is_under(root: &Path, target: &Path) -> bool {
    target == root || target.starts_with(root)
}

fn locked_root() -> Option<PathBuf> {
    let raw = std::env::var("HERMES_DASHBOARD_FILES_ROOT").ok()?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    Some(resolve_lexical(&expand_home_path(raw)))
}

fn protected_roots(home: &ProfileHome) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut candidates = vec![home.home.clone(), home.root.clone()];
    if let Some(home_dir) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
        candidates.push(PathBuf::from(home_dir));
    }
    for key in ["HERMEX_HOME", "HERMES_HOME"] {
        if let Some(root) = std::env::var_os(key).filter(|value| !value.is_empty()) {
            candidates.push(PathBuf::from(root));
        }
    }
    if let Some(locked) = locked_root() {
        candidates.push(locked);
    }
    for root in candidates {
        let resolved = resolve_lexical(&root);
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    roots
}

#[cfg(target_os = "linux")]
fn rename_noreplace(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    rustix::fs::renameat_with(
        rustix::fs::CWD,
        source,
        rustix::fs::CWD,
        destination,
        rustix::fs::RenameFlags::NOREPLACE,
    )
    .map_err(|error| std::io::Error::from_raw_os_error(error.raw_os_error()))
}

#[cfg(not(target_os = "linux"))]
fn rename_noreplace(source: &Path, destination: &Path) -> Result<(), std::io::Error> {
    if std::fs::symlink_metadata(destination).is_ok() {
        return Err(std::io::Error::from_raw_os_error(17));
    }
    std::fs::rename(source, destination)
}

fn map_rename_error(error: std::io::Error) -> Response {
    let code = error.raw_os_error().unwrap_or(0);
    match code {
        17 | 39 | 20 | 21 => detail_error(409, "Path already exists"),
        18 | 16 => detail_error(409, &error.to_string()),
        2 => detail_error(404, "Path not found"),
        13 | 1 => detail_error(403, "Permission denied"),
        95 | 38 => Response::json(
            501,
            &json!({
                "code": "atomic_rename_unsupported",
                "detail": "Atomic rename is not supported on this filesystem",
            }),
        ),
        _ => detail_error(400, &error.to_string()),
    }
}

fn validate_rename_footprint(
    path: &Path,
    home: &ProfileHome,
    locked: Option<&Path>,
) -> Result<(), Response> {
    if let Some(locked) = locked {
        if path.is_symlink() {
            let resolved = resolve_lexical(path);
            if !path_is_under(locked, &resolved) {
                return Err(detail_error(
                    403,
                    "Refusing to rename symbolic link escaping allowed workspace",
                ));
            }
        }
    }
    if is_sensitive_local(path, home) {
        return Err(detail_error(
            403,
            "Access to sensitive files is not allowed",
        ));
    }
    Ok(())
}

fn fs_rename(body: &[u8], home: &ProfileHome) -> Response {
    let payload: Value = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return detail_error(400, "invalid JSON body"),
    };
    let Some(raw_path) = payload.get("path").and_then(Value::as_str) else {
        return detail_error(400, "Invalid path");
    };
    let Some(raw_name) = payload.get("name").and_then(Value::as_str) else {
        return detail_error(400, "Invalid name");
    };
    let configured = configured_terminal_backend(home);
    if configured != "local" {
        return Response::json(
            501,
            &json!({
                "code": "rename_backend_unsupported",
                "detail": format!(
                    "Filesystem rename is not supported for terminal backend '{configured}'"
                ),
            }),
        );
    }
    let name = match validate_rename_name(raw_name) {
        Ok(name) => name,
        Err((status, detail)) => return detail_error(status, &detail),
    };
    let raw = raw_path;
    if raw.trim().is_empty()
        || raw.contains('\0')
        || raw.trim_start().to_ascii_lowercase().starts_with("file:")
    {
        return detail_error(400, "Invalid path");
    }
    if raw.contains("\\\\?\\") || raw.starts_with("\\\\.\\") {
        return detail_error(400, "Invalid path");
    }
    if raw
        .replace('\\', "/")
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return detail_error(400, "Invalid path");
    }
    let candidate = PathBuf::from(raw);
    if !candidate.is_absolute() || candidate.parent().is_none() || candidate.file_name().is_none() {
        return detail_error(400, "Invalid path");
    }
    let parent = candidate.parent().unwrap().to_path_buf();
    let mut probe = parent.clone();
    while probe.parent().is_some() {
        if let Ok(metadata) = std::fs::symlink_metadata(&probe) {
            if metadata.file_type().is_symlink() {
                return detail_error(400, "Cannot rename through a symbolic-link directory");
            }
        }
        let Some(next) = probe.parent().map(Path::to_path_buf) else {
            break;
        };
        probe = next;
    }
    if !parent.exists() {
        return detail_error(404, "Parent directory not found");
    }
    if !parent.is_dir() {
        return detail_error(400, "Parent path is not a directory");
    }
    let resolved_parent = resolve_lexical(&parent);
    let source = resolved_parent.join(candidate.file_name().unwrap());
    let destination = resolved_parent.join(&name);
    let locked = locked_root();
    if let Some(locked) = &locked {
        if !path_is_under(locked, &destination) {
            return detail_error(403, "Path is outside allowed workspace");
        }
        if destination == *locked {
            return detail_error(400, "Refusing to rename a protected directory");
        }
    }
    for root in protected_roots(home) {
        for check in [&source, &destination] {
            if is_ancestor_or_equal(check, &root) {
                return detail_error(400, "Refusing to rename a protected directory");
            }
        }
    }
    if std::fs::symlink_metadata(&source).is_err() {
        return detail_error(404, "Path not found");
    }
    if let Err(response) = validate_rename_footprint(&source, home, locked.as_deref()) {
        return response;
    }
    if let Err(response) = validate_rename_footprint(&destination, home, locked.as_deref()) {
        return response;
    }
    if let Err(response) = validate_rename_footprint(&candidate, home, locked.as_deref()) {
        return response;
    }
    if source.file_name().map(|name| name.to_string_lossy()) == Some(name.as_str().into()) {
        return Response::json(200, &json!({"ok": true, "path": source.to_string_lossy()}));
    }
    if std::fs::symlink_metadata(&destination).is_ok() {
        let source_meta = std::fs::symlink_metadata(&source);
        let dest_meta = std::fs::symlink_metadata(&destination);
        if let (Ok(source_meta), Ok(dest_meta)) = (source_meta, dest_meta) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if source_meta.dev() == dest_meta.dev() && source_meta.ino() == dest_meta.ino() {
                    let _ = std::fs::rename(&source, &destination);
                    return Response::json(
                        200,
                        &json!({"ok": true, "path": destination.to_string_lossy()}),
                    );
                }
            }
        }
        return detail_error(409, "Path already exists");
    }
    if let Some(locked) = &locked {
        if let Ok(canonical) = std::fs::canonicalize(&source) {
            if !path_is_under(locked, &canonical) {
                return detail_error(403, "Path is outside allowed workspace");
            }
        }
    }
    match rename_noreplace(&source, &destination) {
        Ok(()) => Response::json(
            200,
            &json!({"ok": true, "path": destination.to_string_lossy()}),
        ),
        Err(error) => map_rename_error(error),
    }
}

/// Dispatch `/api/fs/*`. Unknown `/api/fs/` routes return `None`.
pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    let route = path.strip_prefix("/api/fs/")?;
    let method = request.method.as_str();
    let allow = |allowed: &str| Some(method_not_allowed(method, allowed));
    let path_param = || -> Result<String, Response> {
        match request.query_param("path") {
            Some(value) => Ok(value.to_owned()),
            None => Err(detail_error(400, "Path is required")),
        }
    };
    let response = match route {
        "list" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_list(&value, home)
        }
        "read-text" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_read_text(&value, home)
        }
        "write-text" => {
            if method != "POST" {
                return allow("POST");
            }
            fs_write_text(&request.body, home)
        }
        "stat" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_stat(&value, home)
        }
        "read-data-url" => {
            if method != "GET" {
                return allow("GET");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_read_data_url(request, &value, home)
        }
        "download" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_download(&value, home)
        }
        "git-root" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            let value = match path_param() {
                Ok(value) => value,
                Err(response) => return Some(response),
            };
            fs_git_root(&value)
        }
        "default-cwd" => {
            if method != "GET" && method != "HEAD" {
                return allow("GET, HEAD");
            }
            fs_default_cwd(home)
        }
        "rename" => {
            if method != "POST" {
                return allow("POST");
            }
            fs_rename(&request.body, home)
        }
        _ => return None,
    };
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sensitive_names_and_dirs() {
        assert!(is_sensitive_path(Path::new("/x/.env")));
        assert!(is_sensitive_path(Path::new("/x/.env.local")));
        assert!(is_sensitive_path(Path::new("/x/.ENVRC")));
        assert!(is_sensitive_path(Path::new("/x/Auth.JSON")));
        assert!(is_sensitive_path(Path::new("/x/mcp-tokens/a.json")));
        assert!(is_sensitive_path(Path::new(
            "/x/platforms/whatsapp/session/a"
        )));
        assert!(is_sensitive_path(Path::new("/x/.config/gh/hosts.yml")));
        assert!(!is_sensitive_path(Path::new("/x/readme.md")));
        assert!(!is_sensitive_path(Path::new("/x/vault/notes.md")));
    }

    #[test]
    fn binary_detection_matches_oracle() {
        assert!(!looks_binary(b""));
        assert!(!looks_binary(b"hello\nworld"));
        assert!(looks_binary(b"abc\0def"));
        assert!(looks_binary(&[1u8; 10]));
    }

    #[test]
    fn file_url_rejects_encoded_separator() {
        assert_eq!(file_url_path("file:///tmp/a%20b").unwrap(), "/tmp/a b");
        assert!(file_url_path("file:///tmp/a%2fb").is_err());
        assert!(file_url_path("file://other/tmp/a").is_err());
    }

    #[test]
    fn file_language_and_mime() {
        assert_eq!(language_for(Path::new("a.rs")), "rust");
        assert_eq!(language_for(Path::new("a.unknown")), "text");
        assert_eq!(mime_type(Path::new("a.png")), "image/png");
        assert_eq!(
            mime_type(Path::new("a.unknown")),
            "application/octet-stream"
        );
    }
}
