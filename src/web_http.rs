//! Bounded blocking HTTP/1.1 client for dashboard relay routes.
//!
//! The web dashboard talks to a handful of optional external services (ElevenLabs,
//! OpenAI-compatible speech endpoints, MCP probes, Hugging Face, provider catalogs).
//! Those routes already run inside `spawn_blocking` workers; this module gives them one
//! small transport over the crate's existing [`crate::tls`] client without adding a
//! third-party HTTP stack. Every request is bounded in time and response size, and no
//! credential is ever included in an error string.

use crate::tls::{HttpStream, TlsClient};
use std::io::{BufRead, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// A fully-read HTTP response. Header names keep their wire casing; look them up with
/// [`HttpResult::header`].
#[derive(Clone, Debug)]
pub(crate) struct HttpResult {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResult {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub(crate) fn json(&self) -> Result<serde_json::Value, String> {
        serde_json::from_slice(&self.body)
            .map_err(|error| format!("invalid JSON response: {error}"))
    }

    pub(crate) fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Parsed absolute URL. Only `http` and `https` are accepted; userinfo is rejected so
/// credentials never end up in error text or a `Host` header.
#[derive(Clone, Debug)]
pub(crate) struct ParsedUrl {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedUrl {
    pub(crate) fn parse(url: &str) -> Result<Self, String> {
        let url = url.trim();
        let (secure, rest) = if let Some(rest) = url.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err("url must start with http:// or https://".to_owned());
        };
        let (authority, path) = match rest.find(['/', '?', '#']) {
            Some(index) => (&rest[..index], rest[index..].to_owned()),
            None => (rest, "/".to_owned()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err("invalid url authority".to_owned());
        }
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            let end = stripped
                .find(']')
                .ok_or_else(|| "invalid IPv6 url authority".to_owned())?;
            let host = stripped[..end].to_owned();
            let tail = &stripped[end + 1..];
            let port = if let Some(port) = tail.strip_prefix(':') {
                port.parse::<u16>()
                    .map_err(|_| "invalid url port".to_owned())?
            } else if tail.is_empty() {
                if secure {
                    443
                } else {
                    80
                }
            } else {
                return Err("invalid url authority".to_owned());
            };
            (host, port)
        } else if let Some((host, port)) = authority.rsplit_once(':') {
            let port = port
                .parse::<u16>()
                .map_err(|_| "invalid url port".to_owned())?;
            (host.to_owned(), port)
        } else {
            (authority.to_owned(), if secure { 443 } else { 80 })
        };
        if host.is_empty() {
            return Err("invalid url host".to_owned());
        }
        let path = if path.is_empty() {
            "/".to_owned()
        } else {
            // Strip a fragment; it is never sent on the wire.
            path.split('#').next().unwrap_or("/").to_owned()
        };
        Ok(Self {
            secure,
            host,
            port,
            path,
        })
    }

    pub(crate) fn host_header(&self) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default = if self.secure { 443 } else { 80 };
        if self.port == default {
            host
        } else {
            format!("{host}:{}", self.port)
        }
    }

    pub(crate) fn join(&self, path: &str) -> String {
        let scheme = if self.secure { "https" } else { "http" };
        format!(
            "{scheme}://{}{}",
            self.host_header(),
            normalize_base_path(&self.path, path)
        )
    }
}

/// Join a base path (for example `/v1` or `/v1/`) and an endpoint path (`/audio/speech`).
fn normalize_base_path(base: &str, path: &str) -> String {
    let base = base.trim_end_matches('/');
    let path = path.trim_start_matches('/');
    if path.is_empty() {
        if base.is_empty() {
            "/".to_owned()
        } else {
            base.to_owned()
        }
    } else if base.is_empty() {
        format!("/{path}")
    } else {
        format!("{base}/{path}")
    }
}

/// Perform one bounded HTTP request.
pub(crate) fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
    max_body: usize,
) -> Result<HttpResult, String> {
    let parsed = ParsedUrl::parse(url)?;
    let address = format!("{}:{}", parsed.host, parsed.port);
    let mut last_error = None;
    let mut stream = None;
    let addresses: Vec<_> = address
        .to_socket_addrs()
        .map_err(|error| format!("could not resolve {}: {error}", parsed.host))?
        .collect();
    for socket in addresses {
        match TcpStream::connect_timeout(&socket, timeout) {
            Ok(tcp) => {
                stream = Some(tcp);
                break;
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    let tcp = stream.ok_or_else(|| {
        format!(
            "could not connect to {}: {}",
            parsed.host,
            last_error.unwrap_or_else(|| "no addresses".to_owned())
        )
    })?;
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));

    let client = if parsed.secure {
        Some(TlsClient::from_system_roots().map_err(|error| error.to_string())?)
    } else {
        None
    };
    let mut stream =
        HttpStream::establish(parsed.secure, tcp, &parsed.host, timeout, client.as_ref())
            .map_err(|error| error.to_string())?;

    let mut head = String::new();
    head.push_str(method);
    head.push(' ');
    head.push_str(&parsed.path);
    head.push_str(" HTTP/1.1\r\n");
    head.push_str(&format!("Host: {}\r\n", parsed.host_header()));
    head.push_str("User-Agent: hermes-web/1.0\r\n");
    head.push_str("Accept-Encoding: identity\r\n");
    head.push_str("Connection: close\r\n");
    let mut has_content_type = false;
    for (key, value) in headers {
        if key.eq_ignore_ascii_case("host")
            || key.eq_ignore_ascii_case("content-length")
            || key.eq_ignore_ascii_case("connection")
        {
            continue;
        }
        if key.eq_ignore_ascii_case("content-type") {
            has_content_type = true;
        }
        head.push_str(&format!("{key}: {value}\r\n"));
    }
    if !has_content_type && !body.is_empty() {
        head.push_str("Content-Type: application/octet-stream\r\n");
    }
    if !body.is_empty()
        || matches!(
            method.to_ascii_uppercase().as_str(),
            "POST" | "PUT" | "PATCH"
        )
    {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .and_then(|_| stream.flush())
        .map_err(|error| format!("request write failed: {error}"))?;

    let mut reader = std::io::BufReader::new(stream);
    let mut status_line = String::new();
    read_line_bounded(&mut reader, &mut status_line, 8 * 1024)
        .map_err(|error| format!("response read failed: {error}"))?;
    let status_line = status_line.trim_end_matches(['\r', '\n']);
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err("malformed HTTP response status line".to_owned());
    }
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| "malformed HTTP response status code".to_owned())?;

    let mut response_headers = Vec::new();
    loop {
        let mut line = String::new();
        read_line_bounded(&mut reader, &mut line, 32 * 1024)
            .map_err(|error| format!("response header read failed: {error}"))?;
        if line == "\r\n" || line == "\n" || line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':') {
            response_headers.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let header_value = |name: &str| -> Option<&str> {
        response_headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    };

    let mut body = Vec::new();
    let chunked = header_value("transfer-encoding")
        .map(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("chunked"))
        })
        .unwrap_or(false);
    if chunked {
        loop {
            let mut size_line = String::new();
            read_line_bounded(&mut reader, &mut size_line, 8 * 1024)
                .map_err(|error| format!("chunk header read failed: {error}"))?;
            let size_text = size_line.trim().split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| "malformed chunk size".to_owned())?;
            if size == 0 {
                // Consume optional trailers until the blank line.
                loop {
                    let mut trailer = String::new();
                    let read = read_line_bounded(&mut reader, &mut trailer, 8 * 1024)
                        .map_err(|error| format!("chunk trailer read failed: {error}"))?;
                    if read == 0 || trailer == "\r\n" || trailer == "\n" {
                        break;
                    }
                }
                break;
            }
            if body.len().saturating_add(size) > max_body {
                return Err(format!("response exceeds {max_body} bytes"));
            }
            let start = body.len();
            body.resize(start + size, 0);
            reader
                .read_exact(&mut body[start..])
                .map_err(|error| format!("response body read failed: {error}"))?;
            let mut terminator = [0u8; 2];
            reader
                .read_exact(&mut terminator)
                .map_err(|error| format!("chunk terminator read failed: {error}"))?;
        }
    } else if let Some(length) = header_value("content-length") {
        let length = length
            .parse::<usize>()
            .map_err(|_| "malformed content-length".to_owned())?;
        if length > max_body {
            return Err(format!("response exceeds {max_body} bytes"));
        }
        body.resize(length, 0);
        reader
            .read_exact(&mut body)
            .map_err(|error| format!("response body read failed: {error}"))?;
    } else {
        let mut buffer = [0u8; 16 * 1024];
        loop {
            let read = reader
                .read(&mut buffer)
                .map_err(|error| format!("response body read failed: {error}"))?;
            if read == 0 {
                break;
            }
            if body.len().saturating_add(read) > max_body {
                return Err(format!("response exceeds {max_body} bytes"));
            }
            body.extend_from_slice(&buffer[..read]);
        }
    }

    Ok(HttpResult {
        status,
        headers: response_headers,
        body,
    })
}

fn read_line_bounded(
    reader: &mut impl std::io::BufRead,
    line: &mut String,
    limit: usize,
) -> std::io::Result<usize> {
    let mut bytes = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        let read = reader.read(&mut byte)?;
        if read == 0 {
            break;
        }
        bytes.push(byte[0]);
        if byte[0] == b'\n' {
            break;
        }
        if bytes.len() > limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "line too long",
            ));
        }
    }
    *line = String::from_utf8_lossy(&bytes).into_owned();
    Ok(bytes.len())
}

/// Tiny JSON request convenience wrapper.
pub(crate) fn request_json(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&serde_json::Value>,
    timeout: Duration,
    max_body: usize,
) -> Result<HttpResult, String> {
    let encoded = match body {
        Some(value) => Some(
            serde_json::to_vec(value).map_err(|error| format!("could not encode JSON: {error}"))?,
        ),
        None => None,
    };
    let mut all_headers: Vec<(&str, &str)> = headers.to_vec();
    if encoded.is_some() {
        all_headers.push(("Content-Type", "application/json"));
    }
    request(
        method,
        url,
        &all_headers,
        encoded.as_deref().unwrap_or(&[]),
        timeout,
        max_body,
    )
}

/// Build a `multipart/form-data` body. `fields` are plain text parts; `file` is one
/// binary part with its filename and content type.
pub(crate) fn multipart_body(
    boundary: &str,
    fields: &[(&str, &str)],
    file: Option<(&str, &str, &str, &[u8])>,
) -> Vec<u8> {
    let mut body = Vec::new();
    for (name, value) in fields {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!("Content-Disposition: form-data; name=\"{name}\"\r\n\r\n").as_bytes(),
        );
        body.extend_from_slice(value.as_bytes());
        body.extend_from_slice(b"\r\n");
    }
    if let Some((field, filename, content_type, bytes)) = file {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        body.extend_from_slice(
            format!(
                "Content-Disposition: form-data; name=\"{field}\"; filename=\"{filename}\"\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(format!("Content-Type: {content_type}\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    body
}
