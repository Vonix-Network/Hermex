//! Web media routes (v1.0.8 `hermes_cli/web_routers/files.py`):
//!
//! - `GET /api/media?path=` — gateway-local image as a base64 data URL, confined to the
//!   resolved `images`, `screenshots` and `cache` roots under the profile home.
//! - `GET /api/media/proxy?url=` — allowlisted image-CDN proxy (host allowlist, identity
//!   encoding only, at most three allowlisted redirects, 25 MiB cap).
//! - `POST /api/chat/image-upload` — browser paste → canonical image staging dir.
//! - `POST /api/chat/media-upload` — browser-picked audio/video clip → same staging dir.
//!
//! Every error uses the oracle's `{"detail": ...}` shape.

use crate::home::{HomeLayout, ProfileHome};
use crate::tls::HttpStream;
use crate::web_server::{method_not_allowed, Request, Response};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::time::Duration;

const MEDIA_MAX_BYTES: usize = 25 * 1024 * 1024;
const CHAT_IMAGE_MAX_BYTES: usize = 25 * 1024 * 1024;
const CHAT_MEDIA_MAX_BYTES: usize = 64 * 1024 * 1024;
const MANAGED_FILE_MAX_BYTES: usize = 100 * 1024 * 1024;

/// Base64 of a 25 MiB image (4 * ceil(25 MiB / 3)) plus a small JSON/whitespace allowance.
pub(crate) const CHAT_IMAGE_BODY_MAX_BYTES: usize =
    4 * ((CHAT_IMAGE_MAX_BYTES + 2) / 3) + 64 * 1024;
/// Base64 of a 64 MiB clip plus a small JSON/whitespace allowance.
pub(crate) const CHAT_MEDIA_BODY_MAX_BYTES: usize =
    4 * ((CHAT_MEDIA_MAX_BYTES + 2) / 3) + 64 * 1024;

const MEDIA_CONTENT_TYPES: &[(&str, &str)] = &[
    (".png", "image/png"),
    (".jpg", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".gif", "image/gif"),
    (".webp", "image/webp"),
    (".svg", "image/svg+xml"),
    (".bmp", "image/bmp"),
    (".ico", "image/x-icon"),
];

const AUDIO_EXTENSIONS: &[&str] = &[
    ".wav", ".mp3", ".m4a", ".aac", ".ogg", ".oga", ".opus", ".flac", ".weba", ".aiff", ".aif",
    ".amr",
];
const VIDEO_EXTENSIONS: &[&str] = &[
    ".mp4", ".mov", ".m4v", ".mkv", ".avi", ".mpeg", ".mpg", ".3gp", ".wmv", ".flv", ".webm",
];

const PROXY_ALLOWED_HOSTS: &[&str] = &[
    "fal.media",
    "fal.run",
    "v3.fal.media",
    "storage.googleapis.com",
];
const PROXY_ALLOWED_WILDCARD_SUFFIXES: &[&str] = &[".fal.media", ".fal.run"];
const PROXY_TIMEOUT: Duration = Duration::from_secs(20);
const PROXY_MAX_REDIRECTS: usize = 3;
const PROXY_MAX_HEADER_BYTES: usize = 64 * 1024;
const PROXY_MAX_CHUNK_LINE_BYTES: usize = 1024;
const PROXY_MAX_TRAILER_BYTES: usize = 64 * 1024;

fn detail(status: u16, message: impl Into<String>) -> Response {
    Response::json(status, &json!({"detail": message.into()}))
}

async fn blocking<F>(work: F) -> Response
where
    F: FnOnce() -> Response + Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(response) => response,
        Err(_) => detail(500, "Media worker failed"),
    }
}

pub(crate) async fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    if request.path == "/api/media" {
        if request.method != "GET" && request.method != "HEAD" {
            return Some(method_not_allowed(&request.method, "GET, HEAD"));
        }
        let raw_path = request
            .query_param("path")
            .filter(|path| !path.is_empty())
            .map(str::to_owned);
        let home_root = home.home.clone();
        return Some(blocking(move || media_get(raw_path.as_deref(), &home_root)).await);
    }
    if request.path == "/api/media/proxy" {
        if request.method != "GET" && request.method != "HEAD" {
            return Some(method_not_allowed(&request.method, "GET, HEAD"));
        }
        let url = request.query_param("url").map(str::to_owned);
        return Some(blocking(move || media_proxy(url.as_deref())).await);
    }
    if request.path == "/api/chat/image-upload" || request.path == "/api/chat/media-upload" {
        if request.method != "POST" {
            return Some(method_not_allowed(&request.method, "POST"));
        }
        let is_media = request.path == "/api/chat/media-upload";
        let body = request.body.clone();
        let profile_param = request.query_param("profile").map(str::to_owned);
        let profile_home = home.clone();
        return Some(
            blocking(move || chat_upload(&body, profile_param.as_deref(), &profile_home, is_media))
                .await,
        );
    }
    None
}

fn mime_for_extension(extension: &str) -> Option<&'static str> {
    MEDIA_CONTENT_TYPES
        .iter()
        .find(|(suffix, _)| *suffix == extension)
        .map(|(_, mime)| *mime)
}

fn expand_user_path(raw: &str) -> String {
    if raw == "~" || raw.starts_with("~/") {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .unwrap_or_default();
        if raw == "~" {
            return home;
        }
        return format!("{}/{rest}", home.trim_end_matches('/'), rest = &raw[2..]);
    }
    raw.to_owned()
}

fn media_get(raw_path: Option<&str>, home_root: &Path) -> Response {
    let Some(raw_path) = raw_path else {
        return detail(400, "Invalid path");
    };
    let expanded = expand_user_path(raw_path);
    // `Path.resolve()` semantics: resolve symlinks when the leaf exists; a missing leaf still
    // resolves through its parent so the suffix/root checks run and it ends at 404.
    let target = match fs::canonicalize(&expanded) {
        Ok(target) => target,
        Err(_) => {
            let path = Path::new(&expanded);
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) if !parent.as_os_str().is_empty() => {
                    match fs::canonicalize(parent) {
                        Ok(parent) => parent.join(name),
                        Err(_) => {
                            let absolute = if path.is_absolute() {
                                path.to_path_buf()
                            } else {
                                std::env::current_dir()
                                    .map(|cwd| cwd.join(path))
                                    .unwrap_or_else(|_| path.to_path_buf())
                            };
                            normalize_lexically(&absolute)
                        }
                    }
                }
                _ => return detail(400, "Invalid path"),
            }
        }
    };
    let extension = target
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| format!(".{}", extension.to_ascii_lowercase()))
        .unwrap_or_default();
    let Some(mime) = mime_for_extension(&extension) else {
        return detail(415, "Unsupported media type");
    };
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in ["images", "screenshots", "cache"] {
        if let Ok(resolved) = fs::canonicalize(home_root.join(root)) {
            roots.push(resolved);
        }
    }
    if !roots
        .iter()
        .any(|root| target == *root || target.starts_with(root))
    {
        return detail(403, "Path outside media roots");
    }
    let metadata = match fs::metadata(&target) {
        Ok(metadata) => metadata,
        Err(_) => return detail(404, "File not found"),
    };
    if !metadata.is_file() {
        return detail(404, "File not found");
    }
    if metadata.len() > MEDIA_MAX_BYTES as u64 {
        return detail(413, "File too large");
    }
    let data = match fs::read(&target) {
        Ok(data) => data,
        Err(_) => return detail(500, "File could not be read"),
    };
    if data.len() > MEDIA_MAX_BYTES {
        return detail(413, "File too large");
    }
    let encoded = STANDARD.encode(data);
    Response::json(
        200,
        &json!({"data_url": format!("data:{mime};base64,{encoded}")}),
    )
}

fn normalize_lexically(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn proxy_host_allowed(host: &str) -> bool {
    let host = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    PROXY_ALLOWED_HOSTS.iter().any(|allowed| host == *allowed)
        || PROXY_ALLOWED_WILDCARD_SUFFIXES
            .iter()
            .any(|suffix| host.ends_with(suffix))
}

#[derive(Debug, PartialEq, Eq)]
struct ParsedUrl {
    secure: bool,
    host: String,
    port: u16,
    host_header: String,
    /// Path + query (fragment removed), always starting with `/`.
    target: String,
    /// Path only, used for the extension check.
    path: String,
}

fn parse_http_url(raw: &str) -> Option<ParsedUrl> {
    let (scheme, rest) = raw.split_once("://")?;
    let (secure, default_port) = match scheme.to_ascii_lowercase().as_str() {
        "http" => (false, 80u16),
        "https" => (true, 443u16),
        _ => return None,
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let remainder = &rest[end..];
    let authority = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if authority.is_empty() {
        return None;
    }
    let (host, port) = if let Some(bracketed) = authority.strip_prefix('[') {
        let close = bracketed.find(']')?;
        let host = &bracketed[..close];
        let after = &bracketed[close + 1..];
        let port = if after.is_empty() {
            default_port
        } else if let Some(port) = after.strip_prefix(':') {
            port.parse::<u16>().ok()?
        } else {
            return None;
        };
        (host.to_owned(), port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') || host.is_empty() {
            return None;
        }
        (host.to_owned(), port.parse::<u16>().ok()?)
    } else {
        (authority.to_owned(), default_port)
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    let host_header = if port == default_port {
        if host.contains(':') {
            format!("[{host}]")
        } else {
            host.clone()
        }
    } else if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let target_without_fragment = remainder.split('#').next().unwrap_or("/");
    let mut target = if target_without_fragment.is_empty() {
        "/".to_owned()
    } else if target_without_fragment.starts_with('/') {
        target_without_fragment.to_owned()
    } else {
        format!("/{target_without_fragment}")
    };
    if target.is_empty() {
        target = "/".to_owned();
    }
    let path = target.split('?').next().unwrap_or("/").to_owned();
    Some(ParsedUrl {
        secure,
        host,
        port,
        host_header,
        target,
        path,
    })
}

/// `urllib.parse.urljoin(base, location)` subset: absolute URL, scheme-relative (`//host/...`),
/// root-relative (`/path`), or relative to the base URL's directory.
fn join_redirect(base_raw: &str, location: &str) -> String {
    let location = location.trim();
    if location.starts_with("http://") || location.starts_with("https://") {
        return location.to_owned();
    }
    let Some((scheme, rest)) = base_raw.split_once("://") else {
        return location.to_owned();
    };
    if let Some(rest) = location.strip_prefix("//") {
        return format!("{scheme}://{rest}");
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if location.starts_with('/') {
        return format!("{scheme}://{authority}{location}");
    }
    let base_path = &rest[authority_end..];
    let base_path = base_path.split(['?', '#']).next().unwrap_or("/");
    let directory = match base_path.rfind('/') {
        Some(index) => &base_path[..=index],
        None => "/",
    };
    format!("{scheme}://{authority}{directory}{location}")
}

fn url_has_non_image_suffix(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or("");
    let Some(dot) = name.rfind('.') else {
        return false;
    };
    if dot == 0 || dot + 1 == name.len() {
        return false;
    }
    mime_for_extension(&name[dot..].to_ascii_lowercase()).is_none()
}

/// One proxy failure as an HTTP response status and oracle detail message.
struct ProxyError(u16, String);

impl ProxyError {
    fn fetch(message: impl Into<String>) -> Self {
        Self(502, format!("Image fetch failed: {}", message.into()))
    }
}

enum FetchOutcome {
    Redirect { status: u16, location: String },
    Image { content_type: String, data: Vec<u8> },
}

fn fetch_once(url: &ParsedUrl) -> Result<FetchOutcome, ProxyError> {
    let addresses = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|error| ProxyError::fetch(error.to_string()))?;
    let mut last_error = None;
    let mut tcp = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, PROXY_TIMEOUT) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let Some(tcp) = tcp else {
        let reason = last_error
            .map(|error| error.to_string())
            .unwrap_or_else(|| "no address".to_owned());
        return Err(ProxyError::fetch(reason));
    };
    let mut stream = HttpStream::establish(url.secure, tcp, &url.host, PROXY_TIMEOUT, None)
        .map_err(|error| ProxyError::fetch(error.to_string()))?;
    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\nUser-Agent: hermes-web-media\r\n\r\n",
        url.target, url.host_header
    );
    stream
        .write_all(request.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|error| ProxyError::fetch(error.to_string()))?;
    let mut reader = BufReader::new(stream);
    let (status, headers) =
        read_response_head(&mut reader).map_err(|error| ProxyError::fetch(error.to_string()))?;
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    };
    if (301..=308).contains(&status) {
        if let Some(location) = header("location").filter(|location| !location.trim().is_empty()) {
            return Ok(FetchOutcome::Redirect { status, location });
        }
    }
    if status != 200 {
        return Err(ProxyError(
            502,
            format!("Image fetch returned HTTP {status}"),
        ));
    }
    let content_type = header("content-type")
        .unwrap_or_default()
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !MEDIA_CONTENT_TYPES
        .iter()
        .any(|(_, mime)| *mime == content_type)
    {
        return Err(ProxyError(415, "Unsupported media type".to_owned()));
    }
    let encoding = header("content-encoding").unwrap_or_else(|| "identity".to_owned());
    if encoding.trim().to_ascii_lowercase() != "identity" {
        return Err(ProxyError(502, "Unsupported image encoding".to_owned()));
    }
    let data = read_bounded_body(&mut reader, &headers)?;
    Ok(FetchOutcome::Image { content_type, data })
}

fn read_response_head<R: BufRead>(reader: &mut R) -> std::io::Result<(u16, Vec<(String, String)>)> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader.read_until(b'\n', &mut line)?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "incomplete HTTP response head",
            ));
        }
        head.extend_from_slice(&line);
        if head.len() > PROXY_MAX_HEADER_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "HTTP response headers exceed the bounded size",
            ));
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let text = String::from_utf8_lossy(&head).into_owned();
    let mut lines = text.lines();
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/") {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "invalid HTTP status line",
        ));
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid HTTP status")
        })?;
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
    }
    Ok((status, headers))
}

fn read_bounded_body<R: BufRead>(
    reader: &mut R,
    headers: &[(String, String)],
) -> Result<Vec<u8>, ProxyError> {
    let header = |name: &str| {
        headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };
    let chunked = header("transfer-encoding")
        .map(|value| value.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if chunked {
        return read_chunked_bounded(reader);
    }
    if let Some(length) = header("content-length") {
        let length = length
            .trim()
            .parse::<usize>()
            .map_err(|_| ProxyError::fetch("invalid content-length"))?;
        if length > MEDIA_MAX_BYTES {
            return Err(ProxyError(413, "File too large".to_owned()));
        }
        let mut body = vec![0u8; length];
        reader
            .read_exact(&mut body)
            .map_err(|error| ProxyError::fetch(error.to_string()))?;
        return Ok(body);
    }
    let mut body = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| ProxyError::fetch(error.to_string()))?;
        if read == 0 {
            break;
        }
        if body.len() + read > MEDIA_MAX_BYTES {
            return Err(ProxyError(413, "File too large".to_owned()));
        }
        body.extend_from_slice(&buffer[..read]);
    }
    Ok(body)
}

fn read_chunked_bounded<R: BufRead>(reader: &mut R) -> Result<Vec<u8>, ProxyError> {
    let mut body = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| ProxyError::fetch(error.to_string()))?;
        if read == 0 {
            return Err(ProxyError::fetch("unexpected end of chunked body"));
        }
        if line.len() > PROXY_MAX_CHUNK_LINE_BYTES {
            return Err(ProxyError::fetch("chunk size line too long"));
        }
        let line_text = String::from_utf8_lossy(&line);
        let size_text = line_text
            .trim_end_matches(['\r', '\n'])
            .split(';')
            .next()
            .unwrap_or_default()
            .trim();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| ProxyError::fetch("invalid chunk size"))?;
        if size == 0 {
            let mut trailer_bytes = 0usize;
            loop {
                let mut trailer = Vec::new();
                let read = reader
                    .read_until(b'\n', &mut trailer)
                    .map_err(|error| ProxyError::fetch(error.to_string()))?;
                if read == 0 {
                    return Err(ProxyError::fetch("truncated chunked trailer"));
                }
                trailer_bytes += trailer.len();
                if trailer_bytes > PROXY_MAX_TRAILER_BYTES {
                    return Err(ProxyError::fetch("chunked trailers too large"));
                }
                if trailer == b"\r\n" || trailer == b"\n" {
                    break;
                }
            }
            return Ok(body);
        }
        if body.len().saturating_add(size) > MEDIA_MAX_BYTES {
            return Err(ProxyError(413, "File too large".to_owned()));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| ProxyError::fetch(error.to_string()))?;
        let mut terminator = Vec::new();
        let read = reader
            .read_until(b'\n', &mut terminator)
            .map_err(|error| ProxyError::fetch(error.to_string()))?;
        if read == 0 || (terminator != b"\r\n" && terminator != b"\n") {
            return Err(ProxyError::fetch("malformed chunk terminator"));
        }
    }
}

fn media_proxy(url: Option<&str>) -> Response {
    let raw = match url {
        Some(value) => value.trim().to_owned(),
        None => String::new(),
    };
    let Some(mut parsed) = parse_http_url(&raw) else {
        return detail(400, "A remote image URL is required");
    };
    if !proxy_host_allowed(&parsed.host) {
        return detail(403, "Image host not allowed");
    }
    if url_has_non_image_suffix(&parsed.path) {
        return detail(415, "Unsupported media type");
    }
    let mut current_raw = raw.clone();
    for hop_index in 0..=PROXY_MAX_REDIRECTS {
        let outcome = match fetch_once(&parsed) {
            Ok(outcome) => outcome,
            Err(ProxyError(status, message)) => return detail(status, message),
        };
        match outcome {
            FetchOutcome::Redirect { status, location } => {
                if hop_index == PROXY_MAX_REDIRECTS {
                    return detail(502, format!("Image fetch returned HTTP {status}"));
                }
                let next_raw = join_redirect(&current_raw, &location);
                let Some(next) = parse_http_url(&next_raw) else {
                    return detail(403, "Image redirect host not allowed");
                };
                if !proxy_host_allowed(&next.host) {
                    return detail(403, "Image redirect host not allowed");
                }
                current_raw = next_raw;
                parsed = next;
            }
            FetchOutcome::Image { content_type, data } => {
                let encoded = STANDARD.encode(data);
                return Response::json(
                    200,
                    &json!({"data_url": format!("data:{content_type};base64,{encoded}")}),
                );
            }
        }
    }
    detail(502, "Image fetch failed: too many redirects")
}

fn resolve_home(home: &ProfileHome, profile: Option<&str>) -> Result<ProfileHome, Response> {
    match profile.map(str::trim).filter(|name| !name.is_empty()) {
        None => Ok(home.clone()),
        Some(name) if name == home.name => Ok(home.clone()),
        Some(name) => {
            // Resolve under this server's own installation root, never the process-global
            // HERMES_HOME: a named profile a different server owns must not be reachable here.
            let resolved = ProfileHome::resolve_from(
                Some(name),
                Some(home.root.clone().into_os_string()),
                None,
            )
            .map_err(|_| detail(404, "Profile home is unavailable"))?;
            if !resolved.home.exists() {
                return Err(detail(404, "Profile home is unavailable"));
            }
            Ok(resolved)
        }
    }
}

fn decode_data_url(data_url: &str) -> Result<(String, Vec<u8>), Response> {
    let text = data_url.trim();
    let Some(rest) = text.strip_prefix("data:") else {
        return Err(detail(400, "Upload payload must be a data URL"));
    };
    let Some((header, encoded)) = rest.split_once(',') else {
        return Err(detail(400, "Upload payload must be a data URL"));
    };
    let mime = header.split(';').next().unwrap_or("");
    let mime_type = if mime.is_empty() {
        "application/octet-stream".to_owned()
    } else {
        mime.to_owned()
    };
    if !header.contains(";base64") {
        return Err(detail(400, "Upload payload must be base64 encoded"));
    }
    let bytes = STANDARD
        .decode(encoded)
        .map_err(|_| detail(400, "Upload payload is not valid base64"))?;
    if bytes.len() > MANAGED_FILE_MAX_BYTES {
        return Err(detail(413, "File is too large"));
    }
    Ok((mime_type, bytes))
}

fn sniff_image_extension(bytes: &[u8]) -> Option<&'static str> {
    let head = &bytes[..bytes.len().min(16)];
    if head.starts_with(b"RIFF") && head.len() >= 12 && &head[8..12] == b"WEBP" {
        return Some(".webp");
    }
    if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(".png");
    }
    if head.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(".jpg");
    }
    if head.starts_with(b"GIF87a") || head.starts_with(b"GIF89a") {
        return Some(".gif");
    }
    if head.starts_with(b"BM") {
        return Some(".bmp");
    }
    None
}

/// Oracle `_sanitize_chat_image_filename`: basename, control-char runs → `_`, trim whitespace
/// and dots, default `pasted-image`.
fn sanitize_chat_filename(filename: Option<&str>) -> String {
    let raw = filename.unwrap_or("").trim();
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut cleaned = String::new();
    let mut in_control_run = false;
    for character in base.chars() {
        if (character as u32) <= 0x1f {
            if !in_control_run {
                cleaned.push('_');
                in_control_run = true;
            }
        } else {
            cleaned.push(character);
            in_control_run = false;
        }
    }
    let candidate = cleaned.trim().trim_matches('.');
    if candidate.is_empty() {
        "pasted-image".to_owned()
    } else {
        candidate.to_owned()
    }
}

fn file_suffix(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    let Some(dot) = base.rfind('.') else {
        return String::new();
    };
    if dot == 0 || dot + 1 == base.len() {
        return String::new();
    }
    base[dot..].to_owned()
}

fn sanitize_stem(stem: &str, fallback: &str) -> String {
    let mut cleaned = String::new();
    let mut in_replaced_run = false;
    for character in stem.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '_' | '.' | '-') {
            cleaned.push(character);
            in_replaced_run = false;
        } else if !in_replaced_run {
            cleaned.push('_');
            in_replaced_run = true;
        }
    }
    let trimmed = cleaned.trim_matches(|character| matches!(character, '.' | '_' | '-'));
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn timestamp_prefix() -> String {
    chrono::Local::now().format("%Y%m%d_%H%M%S").to_string()
}

fn random_hex_8() -> String {
    let mut bytes = [0u8; 4];
    OsRng.fill_bytes(&mut bytes);
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn ensure_private_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_new_file(dir: &Path, name: &str, bytes: &[u8]) -> std::io::Result<PathBuf> {
    ensure_private_dir(dir)?;
    let target = dir.join(name);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&target)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(target)
}

fn chat_media_mime(extension: &str) -> &'static str {
    match extension {
        ".wav" => "audio/wav",
        ".mp3" => "audio/mpeg",
        ".m4a" => "audio/mp4",
        ".aac" => "audio/aac",
        ".ogg" | ".oga" | ".opus" => "audio/ogg",
        ".flac" => "audio/flac",
        ".weba" => "audio/webm",
        ".mp4" | ".m4v" => "video/mp4",
        ".mov" => "video/quicktime",
        ".webm" => "video/webm",
        ".mkv" => "video/x-matroska",
        ".avi" => "video/x-msvideo",
        ".mpeg" | ".mpg" => "video/mpeg",
        _ => "",
    }
}

fn chat_upload(body: &[u8], profile: Option<&str>, home: &ProfileHome, is_media: bool) -> Response {
    let payload = match serde_json::from_slice::<Value>(body) {
        Ok(Value::Object(map)) => map,
        _ => return detail(400, "invalid JSON body"),
    };
    let Some(data_url) = payload.get("data_url").and_then(Value::as_str) else {
        return detail(400, "request body must include data_url");
    };
    let filename = payload.get("filename").and_then(Value::as_str);
    let (mime_type, data) = match decode_data_url(data_url) {
        Ok(decoded) => decoded,
        Err(response) => return response,
    };
    if is_media {
        if data.len() > CHAT_MEDIA_MAX_BYTES {
            return detail(413, "Clip is too large; cap is 64 MB");
        }
        let sanitized = sanitize_chat_filename(filename);
        let extension = file_suffix(&sanitized).to_ascii_lowercase();
        let is_audio = AUDIO_EXTENSIONS.contains(&extension.as_str());
        let is_video = VIDEO_EXTENSIONS.contains(&extension.as_str());
        if !is_audio && !is_video {
            return detail(400, "Unsupported audio or video type");
        }
        let home = match resolve_home(home, profile) {
            Ok(home) => home,
            Err(response) => return response,
        };
        let base = sanitized.rsplit('/').next().unwrap_or(&sanitized);
        let raw_stem = base
            .rfind('.')
            .filter(|dot| *dot > 0)
            .map(|dot| &base[..dot])
            .unwrap_or(base);
        let stem = sanitize_stem(raw_stem, "clip");
        let target_name = format!(
            "dashboard_{}_{}_{}{}",
            timestamp_prefix(),
            random_hex_8(),
            stem,
            extension
        );
        let target = match write_new_file(
            &HomeLayout::for_home(&home.home).image_cache_dir(),
            &target_name,
            &data,
        ) {
            Ok(target) => target,
            Err(_) => return detail(500, "Could not write clip"),
        };
        let kind = if is_audio { "audio" } else { "video" };
        let mapped = chat_media_mime(&extension);
        let subtype = if mapped.is_empty() {
            extension.trim_start_matches('.')
        } else {
            mapped
                .split_once('/')
                .map(|(_, s)| s)
                .unwrap_or("octet-stream")
        };
        let media_mime = format!("{kind}/{subtype}");
        Response::json(
            200,
            &json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "name": target_name,
                "bytes": data.len(),
                "mime_type": media_mime,
            }),
        )
    } else {
        if !mime_type.to_ascii_lowercase().starts_with("image/") {
            return detail(400, "Upload payload must be an image");
        }
        if data.len() > CHAT_IMAGE_MAX_BYTES {
            return detail(413, "Image is too large; cap is 25 MB");
        }
        let Some(extension) = sniff_image_extension(&data) else {
            return detail(400, "Unsupported image type");
        };
        let home = match resolve_home(home, profile) {
            Ok(home) => home,
            Err(response) => return response,
        };
        let sanitized = sanitize_chat_filename(filename);
        let base = sanitized.rsplit('/').next().unwrap_or(&sanitized);
        let raw_stem = base
            .rfind('.')
            .filter(|dot| *dot > 0)
            .map(|dot| &base[..dot])
            .unwrap_or(base);
        let stem = sanitize_stem(raw_stem, "pasted-image");
        let target_name = format!(
            "dashboard_{}_{}_{}{}",
            timestamp_prefix(),
            random_hex_8(),
            stem,
            extension
        );
        let target = match write_new_file(
            &HomeLayout::for_home(&home.home).image_cache_dir(),
            &target_name,
            &data,
        ) {
            Ok(target) => target,
            Err(_) => return detail(500, "Could not write image"),
        };
        Response::json(
            200,
            &json!({
                "ok": true,
                "path": target.to_string_lossy(),
                "name": target_name,
                "bytes": data.len(),
                "mime_type": mime_type,
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_host_allowlist_matches_exact_and_wildcard_hosts() {
        assert!(proxy_host_allowed("fal.media"));
        assert!(proxy_host_allowed("FAL.MEDIA."));
        assert!(proxy_host_allowed("v3.fal.media"));
        assert!(proxy_host_allowed("x.fal.run"));
        assert!(proxy_host_allowed("storage.googleapis.com"));
        assert!(!proxy_host_allowed("evilfal.media"));
        assert!(!proxy_host_allowed("fal.media.evil.example"));
        assert!(!proxy_host_allowed("127.0.0.1"));
        assert!(!proxy_host_allowed(""));
    }

    #[test]
    fn redirect_join_keeps_scheme_authority_and_directory() {
        assert_eq!(
            join_redirect("https://fal.media/a/b", "https://v3.fal.media/x.png"),
            "https://v3.fal.media/x.png"
        );
        assert_eq!(
            join_redirect("https://fal.media/a/b", "//v3.fal.media/x.png"),
            "https://v3.fal.media/x.png"
        );
        assert_eq!(
            join_redirect("https://fal.media/a/b", "/x.png"),
            "https://fal.media/x.png"
        );
        assert_eq!(
            join_redirect("https://fal.media/a/b/c", "d.png"),
            "https://fal.media/a/b/d.png"
        );
    }

    #[test]
    fn upload_filename_sanitizers_match_oracle_shape() {
        assert_eq!(
            sanitize_chat_filename(Some("dir/Pasted Image (1).png")),
            "Pasted Image (1).png"
        );
        assert_eq!(
            sanitize_chat_filename(Some("bad\x00\x01name.png")),
            "bad_name.png"
        );
        assert_eq!(sanitize_chat_filename(Some("..")), "pasted-image");
        assert_eq!(sanitize_chat_filename(None), "pasted-image");
        assert_eq!(
            sanitize_stem("Pasted Image (1)", "pasted-image"),
            "Pasted_Image_1"
        );
        assert_eq!(sanitize_stem("...", "pasted-image"), "pasted-image");
        assert_eq!(file_suffix("clip.MP4"), ".MP4");
        assert_eq!(file_suffix("noext"), "");
    }

    #[test]
    fn parse_url_rejects_non_http_and_non_host() {
        assert!(parse_http_url("ftp://fal.media/a.png").is_none());
        assert!(parse_http_url("https:///a.png").is_none());
        assert!(parse_http_url("not a url").is_none());
        let parsed = parse_http_url("https://v3.fal.media/files/x?y=1#frag").unwrap();
        assert!(parsed.secure);
        assert_eq!(parsed.host, "v3.fal.media");
        assert_eq!(parsed.port, 443);
        assert_eq!(parsed.host_header, "v3.fal.media");
        assert_eq!(parsed.target, "/files/x?y=1");
        assert_eq!(parsed.path, "/files/x");
    }
}
