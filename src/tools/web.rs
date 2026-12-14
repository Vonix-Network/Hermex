//! `web_search`, `web_extract`, and `jina_extract` — provider-seamed web lane.
//!
//! Ported from the pinned oracle (`tools/web_tools.py`, `tools/web_tools_extract.py`,
//! `plugins/web/searxng/provider.py`, `utils/url_safety.py`, and the Jina Reader
//! route in `skills/web/blocked-page-recovery/scripts/recover_page.py`) at oracle
//! commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
//!
//! Provider seams are explicit and operator-configured, never invented:
//! - Search requires `SEARXNG_URL` (the oracle's self-hosted SearXNG provider:
//!   `GET {base}/search?q=…&format=json&pageno=1`, results sorted by `score`).
//! - The Jina reader requires `JINA_READER_URL`; `JINA_API_KEY` is sent as a
//!   bearer token when set. No public reader is contacted by default.
//! - `web_extract` fetches targets directly with the bounded std-only HTTP
//!   transport below (the oracle delegates this to vendor extract backends;
//!   those vendor APIs need credentials this build does not have, so direct
//!   fetch is the seam and its limits are stated on every error).
//!
//! The transport speaks `http://` and `https://`; `https` goes through the
//! rustls client in [`crate::tls`], verified against the system roots (or a
//! pinned PEM bundle for fixture tests). There is no plaintext fallback: a
//! certificate failure surfaces as an error entry. Model-supplied URLs are
//! SSRF-gated in production mode (every resolved address is checked against
//! the blocked ranges and the dial uses a checked address); loopback/private
//! targets are reachable only through [`WebProviderConfig::for_fixtures`],
//! which exists for deterministic tests. Operator-configured provider
//! endpoints are trusted to be loopback/private (a self-hosted SearXNG is
//! legitimately local) but the cloud-metadata floor stays blocked in every
//! mode.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use crate::tls::{HttpStream, TlsClient};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::Arc;

/// Maximum request/response body bytes accepted from any one web fetch.
pub const MAX_WEB_BODY_BYTES: usize = 1024 * 1024;
/// Default per-page character budget for extract results (oracle default).
pub const DEFAULT_EXTRACT_CHAR_LIMIT: usize = 15_000;
/// Oracle char-limit floor.
pub const MIN_EXTRACT_CHAR_LIMIT: usize = 2000;
/// Oracle char-limit ceiling.
pub const MAX_EXTRACT_CHAR_LIMIT: usize = 500_000;
/// Maximum results requested from one search (oracle schema maximum).
pub const MAX_SEARCH_RESULTS: usize = 100;
/// Maximum accepted search query length, in characters.
pub const MAX_SEARCH_QUERY_CHARS: usize = 1024;
const MAX_REDIRECTS: usize = 5;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const SIXTEEN_KIB: usize = 16 * 1024;

const SEARCH_DESCRIPTION: &str = "Search the web: returns titles, URLs and snippets. Read pages with web_extract. The query is passed through to the configured backend, so operators such as site:domain, filetype:pdf, intitle:word, -term, and \"exact phrase\" may work when the backend supports them.";
const EXTRACT_DESCRIPTION: &str = "Extract content from web page URLs. Returns clean page content in markdown/text (no LLM summarization — fast). Also works with PDF URLs (arxiv papers, documents) — pass the PDF link directly. Pages within the char budget (default 15000) return whole; larger pages return a head+tail window with a footer telling you the full text's saved file path and the read_file call to page through the omitted middle. Inline images appear as [IMAGE: alt] placeholders; real image URLs are kept as links. If a URL fails, times out, or needs JS, login or clicks, use a browser tool instead.";
const JINA_DESCRIPTION: &str = "Extract content from one web page URL through an explicitly configured Jina reader endpoint (JINA_READER_URL, optional JINA_API_KEY). Returns clean page text. Fails closed when no reader endpoint is configured; never contacts a public reader by default.";

/// Explicit operator configuration for the web lane.
///
/// `search_endpoint` is a SearXNG base URL (oracle `SEARXNG_URL` env seam),
/// `reader_endpoint` is a Jina-reader base URL (requests are
/// `GET {reader}/{target-url}`), and `reader_api_key` is sent only as an
/// `Authorization: Bearer …` header to that endpoint. Loopback/private fetch
/// targets are refused unless constructed through [`Self::for_fixtures`];
/// provider endpoints themselves may be loopback/private in every mode,
/// subject to the cloud-metadata floor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebProviderConfig {
    search_endpoint: Option<String>,
    reader_endpoint: Option<String>,
    reader_api_key: Option<String>,
    allow_loopback_targets: bool,
    tls_roots_pem: Option<String>,
}

impl WebProviderConfig {
    /// Read the oracle env seams: `SEARXNG_URL`, `JINA_READER_URL`,
    /// `JINA_API_KEY`. Empty values count as unset. Production mode.
    pub fn from_env() -> Self {
        Self {
            search_endpoint: env_trimmed("SEARXNG_URL"),
            reader_endpoint: env_trimmed("JINA_READER_URL"),
            reader_api_key: env_trimmed("JINA_API_KEY"),
            allow_loopback_targets: false,
            tls_roots_pem: None,
        }
    }

    /// Deterministic loopback-fixture configuration for tests: model-supplied
    /// targets may resolve to loopback/private addresses (still never to the
    /// cloud-metadata floor), and the given endpoints are used as-is.
    /// Test-only: production construction goes through [`Self::from_env`]
    /// or [`Self::default`].
    pub fn for_fixtures(
        search_endpoint: impl Into<String>,
        reader_endpoint: impl Into<String>,
    ) -> Self {
        Self {
            search_endpoint: Some(search_endpoint.into()),
            reader_endpoint: Some(reader_endpoint.into()),
            reader_api_key: None,
            allow_loopback_targets: true,
            tls_roots_pem: None,
        }
    }

    /// Pin the TLS root store for `https` fetches (PEM bundle). Fixture tests
    /// use this to trust a generated certificate authority; production leaves
    /// it unset and verifies against the system roots.
    pub fn with_tls_roots_pem(mut self, pem: impl Into<String>) -> Self {
        self.tls_roots_pem = Some(pem.into());
        self
    }

    /// Attach the reader bearer key (sent only to the configured reader
    /// endpoint; never echoed into results or errors by these handlers).
    pub fn with_reader_api_key(mut self, key: impl Into<String>) -> Self {
        let key = key.into();
        self.reader_api_key = if key.trim().is_empty() {
            None
        } else {
            Some(key)
        };
        self
    }

    /// Whether a search provider endpoint is configured.
    pub fn has_search_provider(&self) -> bool {
        self.search_endpoint
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
    }

    /// Whether a Jina reader endpoint is configured.
    pub fn has_reader_provider(&self) -> bool {
        self.reader_endpoint
            .as_deref()
            .is_some_and(|v| !v.trim().is_empty())
    }

    fn ssrf_mode(&self) -> SsrfMode {
        if self.allow_loopback_targets {
            SsrfMode::Fixture
        } else {
            SsrfMode::Production
        }
    }

    /// TLS client for `https` hops: the pinned bundle when configured, else
    /// the cached system-root client.
    fn tls_client(&self) -> Result<TlsClient, String> {
        match &self.tls_roots_pem {
            Some(pem) => TlsClient::from_pem_roots(pem.as_bytes())
                .map_err(|error| format!("web lane TLS roots: {error}")),
            None => crate::tls::system_client().map_err(|error| error.to_string()),
        }
    }
}

fn env_trimmed(name: &str) -> Option<String> {
    match std::env::var(name) {
        Ok(value) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            }
        }
        Err(_) => None,
    }
}

// ── URL model ───────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
enum Host {
    Name(String),
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl Host {
    fn as_str(&self) -> String {
        match self {
            Host::Name(name) => name.clone(),
            Host::V4(ip) => ip.to_string(),
            Host::V6(ip) => format!("[{ip}]"),
        }
    }

    fn is_blocked_hostname(&self) -> bool {
        match self {
            Host::Name(name) => matches!(
                name.as_str(),
                "metadata" | "metadata.google.internal" | "metadata.goog"
            ),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedUrl {
    scheme: String,
    host: Host,
    port: u16,
    path: String,
    query: Option<String>,
}

impl ParsedUrl {
    fn default_port(scheme: &str) -> u16 {
        if scheme == "https" {
            443
        } else {
            80
        }
    }

    fn host_header(&self) -> String {
        format!("{}:{}", self.host.as_str(), self.port)
    }

    /// The TLS server name: the DNS name, or the bare IP literal (no
    /// brackets) so rustls can match it against an IP SAN.
    fn tls_name(&self) -> String {
        match &self.host {
            Host::Name(name) => name.clone(),
            Host::V4(ip) => ip.to_string(),
            Host::V6(ip) => ip.to_string(),
        }
    }

    fn request_target(&self) -> String {
        let path = if self.path.is_empty() {
            "/".to_owned()
        } else {
            self.path.clone()
        };
        match &self.query {
            Some(query) if !query.is_empty() => format!("{path}?{query}"),
            _ => path,
        }
    }

    fn to_url_string(&self) -> String {
        format!(
            "{}://{}{}",
            self.scheme,
            self.host_header(),
            self.request_target()
        )
    }
}

/// Strict URL parse for model-supplied targets and configured endpoints.
/// Error strings never echo query or userinfo material.
fn parse_url(raw: &str) -> Result<ParsedUrl, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("URL is empty".to_owned());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return Err("URL contains whitespace, control, or backslash characters".to_owned());
    }
    // Fragments are never sent to a server; a fragment-only input has no
    // scheme/host at all and is rejected by the scheme check below.
    let head = trimmed.split('#').next().unwrap_or("");
    if head.is_empty() {
        return Err("URL is fragment-only and names no resource".to_owned());
    }
    let (scheme_raw, rest) = head
        .split_once("://")
        .ok_or_else(|| "URL must include an http:// or https:// scheme".to_owned())?;
    let scheme: String = scheme_raw
        .chars()
        .take(16)
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        .collect::<String>()
        .to_ascii_lowercase();
    if scheme != scheme_raw.to_ascii_lowercase() || scheme_raw.len() > 16 {
        return Err("URL scheme is malformed".to_owned());
    }
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported URL scheme '{scheme}'"));
    }
    let (authority, path_and_query) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, "/"),
    };
    if authority.is_empty() {
        return Err("URL has no host".to_owned());
    }
    if authority.contains('@') {
        return Err("URL contains credentials in the authority".to_owned());
    }
    let (host, port) = parse_authority(authority, &scheme)?;
    let (path, query) = match path_and_query.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (path_and_query.to_owned(), None),
    };
    Ok(ParsedUrl {
        scheme,
        host,
        port,
        path: if path.is_empty() {
            "/".to_owned()
        } else {
            path
        },
        query,
    })
}

fn parse_authority(authority: &str, scheme: &str) -> Result<(Host, u16), String> {
    let default_port = ParsedUrl::default_port(scheme);
    if let Some(stripped) = authority.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err("IPv6 host is missing its closing bracket".to_owned());
        };
        let inside = &stripped[..close];
        let after = &stripped[close + 1..];
        let port = parse_port_suffix(after, default_port)?;
        let ip: Ipv6Addr = inside
            .parse()
            .map_err(|_| "IPv6 host is not a valid address".to_owned())?;
        return Ok((Host::V6(ip), port));
    }
    if authority.contains(':') {
        let (host_part, port_part) = authority
            .rsplit_once(':')
            .ok_or_else(|| "URL authority is malformed".to_owned())?;
        if host_part.contains(':') {
            return Err(
                "URL host with multiple colons must be a bracketed IPv6 literal".to_owned(),
            );
        }
        let port: u16 = port_part
            .parse()
            .map_err(|_| "URL port is not a valid number".to_owned())?;
        if port == 0 {
            return Err("URL port must not be 0".to_owned());
        }
        return Ok((parse_host_name(host_part)?, port));
    }
    Ok((parse_host_name(authority)?, default_port))
}

fn parse_port_suffix(after: &str, default_port: u16) -> Result<u16, String> {
    if after.is_empty() {
        return Ok(default_port);
    }
    let Some(digits) = after.strip_prefix(':') else {
        return Err("URL authority has trailing characters after the host".to_owned());
    };
    let port: u16 = digits
        .parse()
        .map_err(|_| "URL port is not a valid number".to_owned())?;
    if port == 0 {
        return Err("URL port must not be 0".to_owned());
    }
    Ok(port)
}

fn parse_host_name(raw_host: &str) -> Result<Host, String> {
    let decoded = percent_decode(raw_host)
        .ok_or_else(|| "URL host has invalid percent-encoding".to_owned())?;
    let lower = decoded.to_ascii_lowercase();
    let name = lower.trim_end_matches('.');
    if name.is_empty() {
        return Err("URL has no host".to_owned());
    }
    if !name.is_ascii() {
        return Err("internationalized hostnames are not supported by this transport".to_owned());
    }
    // Digit/dot-only hosts must be strict dotted quads; anything else
    // (octal, hex, short forms) is a parser-differential SSRF risk.
    if name.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return parse_strict_ipv4(name).map(Host::V4);
    }
    let valid = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'));
    if !valid || name.contains("..") || name.starts_with('.') {
        return Err("URL host contains invalid characters".to_owned());
    }
    Ok(Host::Name(name.to_owned()))
}

fn parse_strict_ipv4(text: &str) -> Result<Ipv4Addr, String> {
    let invalid = || "URL host is not a valid IPv4 address".to_owned();
    let parts: Vec<&str> = text.split('.').collect();
    if parts.len() != 4 {
        return Err(invalid());
    }
    let mut octets = [0u8; 4];
    for (index, part) in parts.iter().enumerate() {
        if part.is_empty() || part.len() > 3 || (part.len() > 1 && part.starts_with('0')) {
            return Err(invalid());
        }
        octets[index] = part.parse().map_err(|_| invalid())?;
    }
    Ok(Ipv4Addr::from(octets))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
            let value = u8::from_str_radix(hex, 16).ok()?;
            out.push(value);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(char::from(byte));
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Query parameter names that mark a URL as secret-bearing (the oracle's
/// exfiltration refusal is pattern-based; this lane uses the deterministic
/// parameter-name plus token-shape subset below).
const SECRET_QUERY_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "access_token",
    "auth_token",
    "token",
    "secret",
    "password",
    "passwd",
    "signature",
    "sig",
    "key",
    "session_key",
    "client_secret",
];

fn url_carries_secret(raw: &str) -> bool {
    let decoded = percent_decode(raw).unwrap_or_else(|| raw.to_owned());
    let lower = decoded.to_ascii_lowercase();
    // Token shapes anywhere in the (decoded) URL.
    for marker in ["sk-", "ghp_", "gho_", "akia", "xoxb-", "xoxp-", "bearer "] {
        if lower.contains(marker) {
            return true;
        }
    }
    let Some(query) = decoded.split_once('?').map(|(_, query)| query) else {
        return false;
    };
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        let name = pair.split_once('=').map_or(pair, |(name, _)| name);
        let name_lower = name.trim().to_ascii_lowercase();
        let has_value = pair
            .split_once('=')
            .is_some_and(|(_, value)| !value.is_empty());
        if has_value && SECRET_QUERY_KEYS.contains(&name_lower.as_str()) {
            return true;
        }
    }
    false
}

fn url_has_credentials(raw: &str) -> bool {
    let Some((_, rest)) = raw.split_once("://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or(rest);
    authority.contains('@')
}

// ── SSRF policy ─────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SsrfMode {
    /// Model-supplied targets: every non-global range blocked.
    Production,
    /// Deterministic test fixtures: loopback/private allowed, floor intact.
    Fixture,
    /// Operator-configured provider endpoints: trusted networks allowed,
    /// floor intact.
    Operator,
}

const BLOCKED_V4_METADATA: &[(u8, u8, u8, u8)] = &[
    (169, 254, 169, 254),
    (169, 254, 170, 2),
    (169, 254, 169, 253),
    (100, 100, 100, 200),
];

fn embedded_ipv4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let seg = ip.segments();
    let tail = Ipv4Addr::new(
        (seg[6] >> 8) as u8,
        (seg[6] & 0xff) as u8,
        (seg[7] >> 8) as u8,
        (seg[7] & 0xff) as u8,
    );
    // IPv4-mapped ::ffff:a.b.c.d and translated ::ffff:0:a.b.c.d share the
    // 0:0:0:0:0:0xffff prefix reading used by the oracle floor check.
    if seg[..5] == [0, 0, 0, 0, 0] && seg[5] == 0xffff {
        return Some(tail);
    }
    // NAT64 well-known 64:ff9b::/96.
    if seg[0] == 0x0064 && seg[1] == 0xff9b && seg[2..6] == [0, 0, 0, 0] {
        return Some(tail);
    }
    // Deprecated IPv4-compatible ::a.b.c.d (excluding :: and ::1).
    if seg[..6] == [0, 0, 0, 0, 0, 0]
        && tail != Ipv4Addr::new(0, 0, 0, 0)
        && tail != Ipv4Addr::new(0, 0, 0, 1)
    {
        return Some(tail);
    }
    None
}

fn v4_in(ip: Ipv4Addr, base: (u8, u8, u8, u8), prefix_bits: u32) -> bool {
    let value = u32::from(ip);
    let base_value = u32::from(Ipv4Addr::new(base.0, base.1, base.2, base.3));
    if prefix_bits == 0 {
        return true;
    }
    let mask = u32::MAX << (32 - prefix_bits);
    value & mask == base_value & mask
}

fn v4_always_blocked(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    BLOCKED_V4_METADATA.contains(&(o[0], o[1], o[2], o[3]))
}

fn v4_block_reason(ip: Ipv4Addr, mode: SsrfMode) -> Option<&'static str> {
    if v4_always_blocked(ip) {
        return Some("cloud metadata address");
    }
    let unspecified = ip == Ipv4Addr::UNSPECIFIED;
    let multicast = (ip.octets()[0] & 0xf0) == 0xe0;
    if unspecified || multicast {
        return Some("private or internal network address");
    }
    match mode {
        SsrfMode::Operator => None,
        SsrfMode::Fixture => {
            if v4_in(ip, (169, 254, 0, 0), 16)
                || v4_in(ip, (100, 64, 0, 0), 10)
                || v4_in(ip, (192, 0, 2, 0), 24)
                || v4_in(ip, (198, 51, 100, 0), 24)
                || v4_in(ip, (203, 0, 113, 0), 24)
                || v4_in(ip, (198, 18, 0, 0), 15)
                || v4_in(ip, (240, 0, 0, 0), 4)
                || v4_in(ip, (0, 0, 0, 0), 8)
            {
                Some("private or internal network address")
            } else {
                None
            }
        }
        SsrfMode::Production => {
            let blocked = ip.is_loopback()
                || v4_in(ip, (10, 0, 0, 0), 8)
                || v4_in(ip, (172, 16, 0, 0), 12)
                || v4_in(ip, (192, 168, 0, 0), 16)
                || v4_in(ip, (169, 254, 0, 0), 16)
                || v4_in(ip, (100, 64, 0, 0), 10)
                || v4_in(ip, (192, 0, 0, 0), 24)
                || v4_in(ip, (192, 0, 2, 0), 24)
                || v4_in(ip, (198, 51, 100, 0), 24)
                || v4_in(ip, (203, 0, 113, 0), 24)
                || v4_in(ip, (198, 18, 0, 0), 15)
                || v4_in(ip, (240, 0, 0, 0), 4)
                || v4_in(ip, (0, 0, 0, 0), 8);
            blocked.then_some("private or internal network address")
        }
    }
}

fn v6_block_reason(ip: Ipv6Addr, mode: SsrfMode) -> Option<&'static str> {
    if ip == Ipv6Addr::new(0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x254) {
        return Some("cloud metadata address");
    }
    if let Some(embedded) = embedded_ipv4(ip) {
        return v4_block_reason(embedded, mode);
    }
    let seg = ip.segments();
    let unspecified = ip.is_unspecified();
    let multicast = seg[0] & 0xff00 == 0xff00;
    if unspecified || multicast {
        return Some("private or internal network address");
    }
    let documentation = seg[0] == 0x2001 && seg[1] == 0x0db8;
    let site_local = seg[0] & 0xffc0 == 0xfec0;
    if documentation || site_local {
        return Some("private or internal network address");
    }
    match mode {
        SsrfMode::Operator => None,
        _ => {
            let unique_local = seg[0] & 0xfe00 == 0xfc00;
            let link_local = seg[0] & 0xffc0 == 0xfe80;
            let loopback = ip.is_loopback();
            let blocked =
                link_local || (mode == SsrfMode::Production && (unique_local || loopback));
            blocked.then_some("private or internal network address")
        }
    }
}

fn ip_block_reason(ip: IpAddr, mode: SsrfMode) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => v4_block_reason(v4, mode),
        IpAddr::V6(v6) => v6_block_reason(v6, mode),
    }
}

const BLOCKED_MESSAGE: &str = "Blocked: URL targets a private or internal network address";

/// Resolve and SSRF-check every candidate address. The caller dials from the
/// returned (already checked) list, so no unchecked re-resolution happens.
fn resolve_checked(url: &ParsedUrl, mode: SsrfMode) -> Result<Vec<SocketAddr>, String> {
    if url.host.is_blocked_hostname() {
        return Err(BLOCKED_MESSAGE.to_owned());
    }
    match &url.host {
        Host::V4(ip) => {
            if let Some(reason) = v4_block_reason(*ip, mode) {
                return Err(format!("Blocked: URL targets a {reason}"));
            }
            Ok(vec![SocketAddr::new(IpAddr::V4(*ip), url.port)])
        }
        Host::V6(ip) => {
            if let Some(reason) = v6_block_reason(*ip, mode) {
                return Err(format!("Blocked: URL targets a {reason}"));
            }
            Ok(vec![SocketAddr::new(IpAddr::V6(*ip), url.port)])
        }
        Host::Name(name) => {
            let addresses: Vec<SocketAddr> = (name.as_str(), url.port)
                .to_socket_addrs()
                .map_err(|_| format!("could not resolve host '{name}'"))?
                .collect();
            if addresses.is_empty() {
                return Err(format!("could not resolve host '{name}'"));
            }
            for address in &addresses {
                if let Some(reason) = ip_block_reason(address.ip(), mode) {
                    return Err(format!("Blocked: URL targets a {reason}"));
                }
            }
            Ok(addresses.into_iter().take(16).collect())
        }
    }
}

fn check_target_allowed(url: &ParsedUrl, mode: SsrfMode) -> Result<(), String> {
    resolve_checked(url, mode).map(|_| ())
}

/// Fetch `raw_url` under the production SSRF policy with a byte cap,
/// following redirects hop-by-hop (each hop re-checked). Used by the
/// kanban attachment lane; `http` and `https` are both supported and a TLS
/// failure is reported as an error rather than a synthesized body.
pub(super) fn fetch_with_cap(
    context: &ToolContext,
    raw_url: &str,
    max_body_bytes: usize,
) -> Result<(Vec<u8>, Option<String>), String> {
    let parsed = parse_url(raw_url)?;
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return Err(format!(
            "unsupported URL scheme '{}'; only http/https are allowed",
            parsed.scheme
        ));
    }
    let response = http_get(
        context,
        None,
        &parsed,
        &[],
        "*/*",
        SsrfMode::Production,
        max_body_bytes,
    )?;
    if response.status != 200 {
        return Err(format!("HTTP {}", response.status));
    }
    Ok((response.body, response.content_type))
}

// ── Bounded HTTP/HTTPS transport ────────────────────────────────────────────

struct HttpResponse {
    status: u16,
    content_type: Option<String>,
    body: Vec<u8>,
    final_url: ParsedUrl,
}

fn io_error(context: &str, error: &std::io::Error) -> String {
    format!("{context} ({})", error.kind())
}

fn http_get(
    context: &ToolContext,
    config: Option<&WebProviderConfig>,
    target: &ParsedUrl,
    extra_headers: &[(String, String)],
    accept: &str,
    mode: SsrfMode,
    max_body_bytes: usize,
) -> Result<HttpResponse, String> {
    let mut current = target.clone();
    let mut visited: Vec<String> = Vec::new();
    for _ in 0..=MAX_REDIRECTS {
        context.check().map_err(|error| error.message.clone())?;
        let current_string = current.to_url_string();
        if visited.contains(&current_string) {
            return Err("redirect loop detected".to_owned());
        }
        visited.push(current_string);
        let addresses = resolve_checked(&current, mode)?;
        // The root store is resolved per hop so a redirect may upgrade an
        // `http` target to `https` without ever downgrading the reverse.
        let tls = if current.scheme == "https" {
            Some(match config {
                Some(config) => config.tls_client()?,
                None => crate::tls::system_client().map_err(|error| error.to_string())?,
            })
        } else {
            None
        };
        let response = http_get_once(
            context,
            &current,
            &addresses,
            "GET",
            None,
            extra_headers,
            accept,
            max_body_bytes,
            tls.as_ref(),
        )?;
        if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
            let Some(location) = response.location else {
                return Ok(HttpResponse {
                    status: response.status,
                    content_type: response.content_type,
                    body: response.body,
                    final_url: current,
                });
            };
            let next = resolve_redirect(&current, &location)?;
            // Never downgrade: an https request must not be replayed in clear
            // text because the peer answered with a redirect.
            if current.scheme == "https" && next.scheme != "https" {
                return Err("refusing to follow an https redirect to a non-https URL".to_owned());
            }
            current = next;
            continue;
        }
        return Ok(HttpResponse {
            status: response.status,
            content_type: response.content_type,
            body: response.body,
            final_url: current,
        });
    }
    Err(format!("too many redirects (maximum {MAX_REDIRECTS})"))
}

struct RawResponse {
    status: u16,
    content_type: Option<String>,
    location: Option<String>,
    body: Vec<u8>,
}

/// One HTTP/HTTPS JSON request for the A2A client lane.
///
/// Peers are operator-configured (or an explicit model-passed URL), so the
/// operator SSRF policy applies: private/loopback peers are legitimate,
/// the cloud-metadata floor stays blocked. `https` peers verify against the
/// system roots. Redirects are not followed here; a peer that redirects is
/// reported by status instead of having its credential-bearing request
/// replayed to another origin.
pub(super) fn a2a_http_request(
    context: &ToolContext,
    raw_url: &str,
    method: &str,
    body: Option<&[u8]>,
    extra_headers: &[(String, String)],
    max_body_bytes: usize,
) -> Result<(u16, Vec<u8>, Option<String>), String> {
    let parsed = parse_url(raw_url)?;
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return Err(format!("unsupported URL scheme '{}'", parsed.scheme));
    }
    let addresses = resolve_checked(&parsed, SsrfMode::Operator)?;
    let response = http_get_once(
        context,
        &parsed,
        &addresses,
        method,
        body,
        extra_headers,
        "application/json",
        max_body_bytes,
        None,
    )?;
    if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Err(format!(
            "peer redirected with HTTP {}; redirects are not followed",
            response.status
        ));
    }
    Ok((response.status, response.body, response.content_type))
}

#[allow(clippy::too_many_arguments)]
fn http_get_once(
    context: &ToolContext,
    url: &ParsedUrl,
    addresses: &[SocketAddr],
    method: &str,
    body: Option<&[u8]>,
    extra_headers: &[(String, String)],
    accept: &str,
    max_body_bytes: usize,
    tls: Option<&TlsClient>,
) -> Result<RawResponse, String> {
    let mut last_error: Option<String> = None;
    let mut stream: Option<TcpStream> = None;
    for address in addresses {
        context.check().map_err(|error| error.message.clone())?;
        let remaining = context.remaining();
        if remaining.is_zero() {
            return Err("tool execution deadline expired".to_owned());
        }
        match TcpStream::connect_timeout(address, remaining) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_error = Some(io_error("connect failed", &error)),
        }
    }
    let tcp = stream.ok_or_else(|| last_error.unwrap_or_else(|| "connect failed".to_owned()))?;
    let remaining = context.remaining();
    if remaining.is_zero() {
        return Err("tool execution deadline expired".to_owned());
    }
    let mut stream =
        HttpStream::establish(url.scheme == "https", tcp, &url.tls_name(), remaining, tls)
            .map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(remaining))
        .map_err(|error| io_error("could not set read timeout", &error))?;
    stream
        .set_write_timeout(Some(remaining))
        .map_err(|error| io_error("could not set write timeout", &error))?;
    let mut request = format!(
        "{method} {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: hermes-agent-rs-web/1.0\r\nAccept: {}\r\nAccept-Encoding: identity\r\nConnection: close\r\n",
        url.request_target(),
        url.host_header(),
        accept,
    );
    for (name, value) in extra_headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str("Content-Type: application/json\r\n");
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| io_error("request write failed", &error))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .map_err(|error| io_error("request write failed", &error))?;
    }
    let mut reader = BufReader::with_capacity(SIXTEEN_KIB, stream);
    let (status, headers) = read_status_and_headers(context, &mut reader)?;
    let body = read_body(context, &mut reader, &headers, max_body_bytes)?;
    Ok(RawResponse {
        status,
        content_type: headers.get("content-type").cloned(),
        location: headers.get("location").cloned(),
        body,
    })
}

fn read_status_and_headers(
    context: &ToolContext,
    reader: &mut impl BufRead,
) -> Result<(u16, BTreeMap<String, String>), String> {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut total = 0usize;
    let mut status: Option<u16> = None;
    loop {
        context.check().map_err(|error| error.message.clone())?;
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| io_error("response read failed", &error))?;
        if read == 0 {
            return Err("response ended before headers completed".to_owned());
        }
        total += read;
        if total > MAX_HEADER_BYTES {
            return Err("response headers exceed the size limit".to_owned());
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if status.is_none() {
            let mut parts = trimmed.splitn(3, ' ');
            let _version = parts.next();
            let code = parts
                .next()
                .ok_or_else(|| "malformed HTTP status line".to_owned())?;
            status = Some(
                code.parse()
                    .map_err(|_| "malformed HTTP status line".to_owned())?,
            );
            continue;
        }
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            headers
                .entry(name.trim().to_ascii_lowercase())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    Ok((
        status.ok_or_else(|| "missing HTTP status".to_owned())?,
        headers,
    ))
}

fn read_body(
    context: &ToolContext,
    reader: &mut impl BufRead,
    headers: &BTreeMap<String, String>,
    max_body_bytes: usize,
) -> Result<Vec<u8>, String> {
    let chunked = headers
        .get("transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"));
    if chunked {
        return read_chunked_body(context, reader, max_body_bytes);
    }
    let content_length: Option<usize> = headers
        .get("content-length")
        .and_then(|value| value.trim().parse().ok());
    if let Some(length) = content_length {
        if length > max_body_bytes {
            return Err(response_too_large(max_body_bytes));
        }
    }
    let mut body: Vec<u8> = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        context.check().map_err(|error| error.message.clone())?;
        let read = reader
            .read(&mut buffer)
            .map_err(|error| io_error("response read failed", &error))?;
        if read == 0 {
            break;
        }
        if body.len() + read > max_body_bytes {
            return Err(response_too_large(max_body_bytes));
        }
        body.extend_from_slice(&buffer[..read]);
        if let Some(length) = content_length {
            if body.len() >= length {
                break;
            }
        }
    }
    Ok(body)
}

fn read_chunked_body(
    context: &ToolContext,
    reader: &mut impl BufRead,
    max_body_bytes: usize,
) -> Result<Vec<u8>, String> {
    let mut body: Vec<u8> = Vec::new();
    loop {
        context.check().map_err(|error| error.message.clone())?;
        let mut size_line = String::new();
        let read = reader
            .read_line(&mut size_line)
            .map_err(|error| io_error("response read failed", &error))?;
        if read == 0 {
            return Err("chunked response ended mid-body".to_owned());
        }
        let size_text = size_line.trim().split(';').next().unwrap_or("");
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "malformed chunked response".to_owned())?;
        if size == 0 {
            // Consume trailers until the blank line.
            loop {
                let mut trailer = String::new();
                let read = reader
                    .read_line(&mut trailer)
                    .map_err(|error| io_error("response read failed", &error))?;
                if read == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            break;
        }
        if body.len() + size > max_body_bytes {
            return Err(response_too_large(max_body_bytes));
        }
        let start = body.len();
        body.resize(start + size, 0);
        reader
            .read_exact(&mut body[start..])
            .map_err(|error| io_error("response read failed", &error))?;
        let mut crlf = String::new();
        reader
            .read_line(&mut crlf)
            .map_err(|error| io_error("response read failed", &error))?;
    }
    Ok(body)
}

fn response_too_large(max_body_bytes: usize) -> String {
    format!("response exceeds the {max_body_bytes} byte limit")
}

fn split_path_query(input: &str) -> (String, Option<String>) {
    match input.split_once('?') {
        Some((path, query)) => (path.to_owned(), Some(query.to_owned())),
        None => (input.to_owned(), None),
    }
}

fn normalize_dot_segments(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for segment in path.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }
    let joined = segments.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        "/".to_owned()
    } else {
        joined
    }
}

fn resolve_redirect(current: &ParsedUrl, location: &str) -> Result<ParsedUrl, String> {
    let loc = location.trim().split('#').next().unwrap_or("").trim();
    if loc.is_empty() {
        return Err("redirect has an empty Location".to_owned());
    }
    if loc.contains("://") {
        return parse_url(loc);
    }
    if let Some(rest) = loc.strip_prefix("//") {
        return parse_url(&format!("{}://{rest}", current.scheme));
    }
    let mut next = current.clone();
    if let Some(query) = loc.strip_prefix('?') {
        next.query = Some(query.to_owned());
        return Ok(next);
    }
    let (path, query) = split_path_query(loc);
    if path.starts_with('/') {
        next.path = normalize_dot_segments(&path);
    } else {
        let base_dir = match current.path.rfind('/') {
            Some(index) => &current.path[..=index],
            None => "/",
        };
        next.path = normalize_dot_segments(&format!("{base_dir}{path}"));
    }
    next.query = query;
    Ok(next)
}

// ── Content extraction ──────────────────────────────────────────────────────

fn extractable_content_type(content_type: Option<&str>) -> bool {
    let Some(content_type) = content_type else {
        return true;
    };
    let main = content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    main.starts_with("text/")
        || matches!(
            main.as_str(),
            "application/xhtml+xml" | "application/json" | "application/xml" | "image/svg+xml"
        )
}

fn safe_content_type_label(content_type: Option<&str>) -> String {
    let Some(content_type) = content_type else {
        return "unknown".to_owned();
    };
    let main = content_type.split(';').next().unwrap_or("").trim();
    let cleaned: String = main
        .chars()
        .take(64)
        .filter(|c| c.is_ascii_graphic() && *c != ' ')
        .collect();
    if cleaned.is_empty() {
        "unknown".to_owned()
    } else {
        cleaned
    }
}

fn truncate_head_tail(content: &str, char_limit: usize) -> String {
    let total = content.chars().count();
    if total <= char_limit {
        return content.to_owned();
    }
    let head_chars = char_limit * 3 / 4;
    let tail_chars = char_limit - head_chars;
    let mut out = String::with_capacity(content.len());
    out.extend(content.chars().take(head_chars));
    out.push_str(&format!(
        "\n... [TRUNCATED: page exceeds {char_limit} characters; showing head and tail] ...\n"
    ));
    let skip = total - tail_chars;
    out.extend(content.chars().skip(skip));
    out
}

fn find_ascii_ci(haystack: &str, needle: &str, from: usize) -> Option<usize> {
    let hay = haystack.as_bytes();
    let needle_bytes = needle.as_bytes();
    if needle_bytes.is_empty() || haystack.len() < needle_bytes.len() || from > haystack.len() {
        return None;
    }
    (from..=haystack.len() - needle_bytes.len())
        .find(|start| hay[*start..*start + needle_bytes.len()].eq_ignore_ascii_case(needle_bytes))
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end_offset) = after.find(';') else {
            out.push('&');
            rest = after;
            continue;
        };
        let entity = &after[..end_offset];
        let decoded: Option<String> = match entity {
            "amp" => Some("&".to_owned()),
            "lt" => Some("<".to_owned()),
            "gt" => Some(">".to_owned()),
            "quot" => Some("\"".to_owned()),
            "apos" | "#39" => Some("'".to_owned()),
            "nbsp" => Some(" ".to_owned()),
            _ => parse_numeric_entity(entity),
        };
        match decoded {
            Some(text) => {
                out.push_str(&text);
                rest = &after[end_offset + 1..];
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn parse_numeric_entity(entity: &str) -> Option<String> {
    let digits = entity.strip_prefix('#')?;
    let value = if let Some(hex) = digits
        .strip_prefix('x')
        .or_else(|| digits.strip_prefix('X'))
    {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        digits.parse().ok()?
    };
    char::from_u32(value).map(|c| c.to_string())
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for c in input.chars() {
        if c.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(c);
        }
    }
    out
}

fn strip_raw_text_elements(html: &str) -> String {
    let mut out = html.to_owned();
    for tag in ["script", "style"] {
        while let Some(open_start) = find_ascii_ci(&out, &format!("<{tag}"), 0) {
            let Some(open_end) = out[open_start..].find('>') else {
                out.truncate(open_start);
                break;
            };
            let open_end = open_start + open_end + 1;
            let close_needle = format!("</{tag}");
            match find_ascii_ci(&out, &close_needle, open_end) {
                Some(close_start) => {
                    let close_end = match out[close_start..].find('>') {
                        Some(offset) => close_start + offset + 1,
                        None => out.len(),
                    };
                    out.replace_range(open_start..close_end, " ");
                }
                None => {
                    out.truncate(open_start);
                    break;
                }
            }
        }
    }
    out
}

fn extract_title(html: &str) -> String {
    let Some(start) = find_ascii_ci(html, "<title", 0) else {
        return String::new();
    };
    let Some(open_rel) = html[start..].find('>') else {
        return String::new();
    };
    let content_start = start + open_rel + 1;
    let Some(end) = find_ascii_ci(html, "</title", content_start) else {
        return String::new();
    };
    let raw = &html[content_start..end];
    let title = collapse_whitespace(&decode_entities(raw));
    title.chars().take(500).collect()
}

const BLOCK_TAGS: &[&str] = &[
    "address",
    "article",
    "aside",
    "blockquote",
    "br",
    "dd",
    "div",
    "dl",
    "dt",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "li",
    "main",
    "nav",
    "ol",
    "p",
    "pre",
    "section",
    "table",
    "td",
    "th",
    "tr",
    "ul",
];

fn html_to_text(html: &str) -> String {
    let without_raw = strip_raw_text_elements(html);
    let mut out = String::with_capacity(without_raw.len());
    let bytes = without_raw.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'<' {
            let Some(close_rel) = without_raw[index..].find('>') else {
                break;
            };
            let tag_inner = without_raw[index + 1..index + close_rel].trim();
            let tag_name: String = tag_inner
                .trim_start_matches('/')
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .to_ascii_lowercase();
            if BLOCK_TAGS.contains(&tag_name.as_str()) {
                out.push('\n');
            }
            index += close_rel + 1;
        } else {
            // Push one full UTF-8 char.
            let rest = &without_raw[index..];
            let mut char_iter = rest.chars();
            if let Some(c) = char_iter.next() {
                out.push(c);
                index += c.len_utf8();
            } else {
                break;
            }
        }
    }
    let decoded = decode_entities(&out);
    let mut lines: Vec<String> = Vec::new();
    let mut previous_blank = true;
    for line in decoded.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !previous_blank {
                lines.push(String::new());
                previous_blank = true;
            }
        } else {
            lines.push(trimmed.to_owned());
            previous_blank = false;
        }
    }
    while lines.last().is_some_and(String::is_empty) {
        lines.pop();
    }
    lines.join("\n")
}

fn cap_chars(input: &str, max_chars: usize) -> String {
    input.chars().take(max_chars).collect()
}

fn error_entry(url: &str, message: &str) -> Value {
    json!({"url": url, "title": "", "content": "", "error": message})
}

fn document_entry(url: &str, final_url: &str, title: &str, content: &str) -> Value {
    json!({
        "url": url,
        "title": title,
        "content": content,
        "metadata": {"sourceURL": final_url, "title": title},
    })
}

fn effective_char_limit(arguments: &Value) -> usize {
    arguments
        .get("char_limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_EXTRACT_CHAR_LIMIT, |value| {
            (value as usize).clamp(MIN_EXTRACT_CHAR_LIMIT, MAX_EXTRACT_CHAR_LIMIT)
        })
}

// ── Provider endpoint helpers ───────────────────────────────────────────────

fn parse_provider_endpoint(raw: &str) -> Result<ParsedUrl, String> {
    if raw.contains('#') {
        return Err("provider endpoint must not contain a fragment".to_owned());
    }
    let parsed = parse_url(raw)?;
    if parsed.query.as_ref().is_some_and(|query| !query.is_empty()) {
        return Err("provider endpoint must not contain a query".to_owned());
    }
    Ok(parsed)
}

fn provider_url_with_path(endpoint: &ParsedUrl, suffix: &str) -> ParsedUrl {
    let mut next = endpoint.clone();
    let base = endpoint.path.trim_end_matches('/');
    next.path = format!("{base}/{suffix}");
    next.query = None;
    next
}

// ── Handlers ────────────────────────────────────────────────────────────────

const SECRET_URL_REFUSAL: &str =
    "Blocked: URL contains what appears to be an API key or token. Secrets must not be sent in URLs.";

fn web_search_handler(
    config: &WebProviderConfig,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let query = arguments
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if query.is_empty() {
        return Err(ToolError::handler(
            "web_search needs a non-empty 'query' string.",
        ));
    }
    let limit = arguments
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(5, |value| (value as usize).clamp(1, MAX_SEARCH_RESULTS));
    let Some(endpoint_raw) = config
        .search_endpoint
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    else {
        return Err(ToolError::handler(
            "No web search provider configured. Set SEARXNG_URL to a SearXNG instance URL (for example http://localhost:8080).",
        ));
    };
    let endpoint = parse_provider_endpoint(endpoint_raw).map_err(|e| {
        ToolError::handler(format!(
            "Error searching web: invalid configured provider endpoint: {e}"
        ))
    })?;
    let mut request_url = provider_url_with_path(&endpoint, "search");
    request_url.query = Some(format!("q={}&format=json&pageno=1", percent_encode(&query)));
    let response = http_get(
        context,
        Some(config),
        &request_url,
        &[],
        "application/json",
        SsrfMode::Operator,
        MAX_WEB_BODY_BYTES,
    )
    .map_err(|e| ToolError::handler(format!("Error searching web: {e}")))?;
    if response.status != 200 {
        return Err(ToolError::handler(format!(
            "Error searching web: provider returned HTTP {}",
            response.status
        )));
    }
    let data: Value = serde_json::from_slice(&response.body).map_err(|_| {
        ToolError::handler("Error searching web: could not parse provider response as JSON")
    })?;
    let Some(raw_results) = data.get("results").and_then(Value::as_array) else {
        return Err(ToolError::handler(
            "Error searching web: provider response has no results array",
        ));
    };
    let mut rows: Vec<(f64, Value)> = Vec::new();
    for item in raw_results {
        let Some(url_raw) = item.get("url").and_then(Value::as_str) else {
            continue;
        };
        let url_clean = url_raw.trim().split('#').next().unwrap_or("").trim();
        if url_clean.is_empty() || url_carries_secret(url_clean) || url_has_credentials(url_clean) {
            continue;
        }
        if parse_url(url_clean).is_err() {
            continue;
        }
        let score = item
            .get("score")
            .and_then(Value::as_f64)
            .filter(|score| score.is_finite())
            .unwrap_or(0.0);
        let title = cap_chars(item.get("title").and_then(Value::as_str).unwrap_or(""), 500);
        let description = cap_chars(
            item.get("content").and_then(Value::as_str).unwrap_or(""),
            1000,
        );
        rows.push((
            score,
            json!({
                "title": collapse_whitespace(&title),
                "url": url_clean,
                "description": collapse_whitespace(&description),
                "position": 0,
            }),
        ));
    }
    rows.sort_by(|left, right| {
        right
            .0
            .partial_cmp(&left.0)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    let mut web: Vec<Value> = Vec::new();
    for (index, (_, mut row)) in rows.into_iter().take(limit).enumerate() {
        if let Some(position) = row.get_mut("position") {
            *position = json!(index + 1);
        }
        web.push(row);
    }
    context.check()?;
    Ok(json!({"success": true, "data": {"web": web}}))
}

fn extract_one(
    config: &WebProviderConfig,
    context: &ToolContext,
    raw_url: &str,
    char_limit: usize,
) -> Value {
    let parsed = match parse_url(raw_url) {
        Ok(parsed) => parsed,
        Err(message) => return error_entry(raw_url, &message),
    };
    match check_target_allowed(&parsed, config.ssrf_mode()) {
        Ok(()) => {}
        Err(message) => return error_entry(raw_url, &message),
    }
    let response = match http_get(
        context,
        Some(config),
        &parsed,
        &[],
        "text/html,application/xhtml+xml,text/plain;q=0.8,*/*;q=0.5",
        config.ssrf_mode(),
        MAX_WEB_BODY_BYTES,
    ) {
        Ok(response) => response,
        Err(message) => return error_entry(raw_url, &message),
    };
    if response.status != 200 {
        return error_entry(raw_url, &format!("HTTP {}", response.status));
    }
    if !extractable_content_type(response.content_type.as_deref()) {
        let label = safe_content_type_label(response.content_type.as_deref());
        let message = if label == "application/pdf" {
            "Content type 'application/pdf' cannot be extracted by the built-in transport (PDF extraction requires a configured extract provider)".to_owned()
        } else {
            format!("unsupported content type '{label}'")
        };
        return error_entry(raw_url, &message);
    }
    let body_text = String::from_utf8_lossy(&response.body).into_owned();
    let main_type = response
        .content_type
        .as_deref()
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let (title, content) = if main_type == "text/html" || main_type == "application/xhtml+xml" {
        (extract_title(&body_text), html_to_text(&body_text))
    } else {
        (String::new(), body_text.trim().to_owned())
    };
    let truncated = truncate_head_tail(&content, char_limit);
    document_entry(
        raw_url,
        &response.final_url.to_url_string(),
        &title,
        &truncated,
    )
}

fn web_extract_handler(
    config: &WebProviderConfig,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let urls: Vec<String> = arguments
        .get("urls")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(ToOwned::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if urls.is_empty() {
        return Err(ToolError::handler("web_extract needs at least one URL"));
    }
    // Whole-call refusal for credential/secret-bearing URLs, mirroring the
    // oracle's exfiltration prevention in `_validate_extract_urls`.
    for url in &urls {
        if url_has_credentials(url) || url_carries_secret(url) {
            return Err(ToolError::handler(SECRET_URL_REFUSAL));
        }
    }
    let char_limit = effective_char_limit(arguments);
    let mut results: Vec<Value> = Vec::with_capacity(urls.len());
    for url in &urls {
        context.check()?;
        results.push(extract_one(config, context, url, char_limit));
    }
    Ok(json!({"results": results}))
}

fn jina_extract_handler(
    config: &WebProviderConfig,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let raw_url = arguments
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if url_has_credentials(&raw_url) || url_carries_secret(&raw_url) {
        return Err(ToolError::handler(SECRET_URL_REFUSAL));
    }
    let target =
        parse_url(&raw_url).map_err(|e| ToolError::handler(format!("Invalid URL: {e}")))?;
    // The reader dials the target, so gate the target itself in production
    // mode before asking any reader to fetch it.
    check_target_allowed(&target, config.ssrf_mode()).map_err(ToolError::handler)?;
    let Some(reader_raw) = config
        .reader_endpoint
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    else {
        return Err(ToolError::handler(
            "Jina reader endpoint is not configured. Set JINA_READER_URL to a reader endpoint and optionally JINA_API_KEY.",
        ));
    };
    let reader = parse_provider_endpoint(reader_raw)
        .map_err(|e| ToolError::handler(format!("Invalid configured Jina reader endpoint: {e}")))?;
    let target_for_request = raw_url.split('#').next().unwrap_or("").trim();
    let mut request_url = reader.clone();
    let base = reader.path.trim_end_matches('/');
    request_url.path = format!("{base}/{target_for_request}");
    request_url.query = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(key) = config
        .reader_api_key
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    {
        headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    }
    let response = http_get(
        context,
        Some(config),
        &request_url,
        &headers,
        "text/plain",
        SsrfMode::Operator,
        MAX_WEB_BODY_BYTES,
    )
    .map_err(|e| ToolError::handler(format!("Error extracting content via Jina reader: {e}")))?;
    if response.status != 200 {
        return Err(ToolError::handler(format!(
            "Jina reader returned HTTP {}",
            response.status
        )));
    }
    if !extractable_content_type(response.content_type.as_deref()) {
        return Err(ToolError::handler(format!(
            "Jina reader returned unsupported content type '{}'",
            safe_content_type_label(response.content_type.as_deref())
        )));
    }
    let body_text = String::from_utf8_lossy(&response.body).into_owned();
    let content = truncate_head_tail(body_text.trim(), effective_char_limit(arguments));
    Ok(json!({"results": [document_entry(&raw_url, &raw_url, "", &content)]}))
}

// ── Schemas and registration ────────────────────────────────────────────────

fn web_search_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "query",
            PropertySchema::string(0, MAX_SEARCH_QUERY_CHARS),
            "The search query to look up on the web. You may include backend-supported operators such as site:example.com, filetype:pdf, intitle:word, -term, or \"exact phrase\".",
        )
        .property_default(
            "limit",
            PropertySchema::integer(1, MAX_SEARCH_RESULTS as i64),
            "Maximum number of results to return.",
            json!(5),
        )
        .require("query")
}

fn web_extract_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "urls",
            PropertySchema::string_array(5, 4096),
            "List of URLs to extract content from",
        )
        .property_documented(
            "char_limit",
            PropertySchema::integer(
                MIN_EXTRACT_CHAR_LIMIT as i64,
                MAX_EXTRACT_CHAR_LIMIT as i64,
            ),
            "Optional per-page character budget sent back (default 15000). Pages larger than this are head+tail truncated with the full text stored to disk. Raise it when you need more of a long page inline.",
        )
        .require("urls")
}

fn jina_extract_schema() -> ToolSchema {
    // No jina_extract tool is registered by the pinned oracle's Python
    // registry (the catalogue entry predates/is external to it); this schema
    // follows the catalogue entry plus the oracle's Jina Reader route shape
    // (`GET https://r.jina.ai/<url>` with optional `JINA_API_KEY` bearer).
    ToolSchema::new()
        .property_documented(
            "url",
            PropertySchema::string(1, 4096),
            "URL to read through the configured Jina reader endpoint.",
        )
        .property_documented(
            "char_limit",
            PropertySchema::integer(
                MIN_EXTRACT_CHAR_LIMIT as i64,
                MAX_EXTRACT_CHAR_LIMIT as i64,
            ),
            "Optional character budget sent back (default 15000). Larger pages are head+tail truncated.",
        )
        .require("url")
}

/// Register the three web tools against one provider configuration. The
/// production registry passes [`WebProviderConfig::from_env`]; tests pass
/// [`WebProviderConfig::for_fixtures`].
pub(super) fn register_web_tools(
    registry: &mut ToolRegistry,
    config: WebProviderConfig,
) -> Result<(), RegistryError> {
    let config = Arc::new(config);
    let search_config = Arc::clone(&config);
    registry.register(
        "web_search",
        SEARCH_DESCRIPTION,
        web_search_schema(),
        &[Scope::Local, Scope::Hosted],
        move |context, arguments| web_search_handler(&search_config, context, arguments),
    )?;
    let extract_config = Arc::clone(&config);
    registry.register(
        "web_extract",
        EXTRACT_DESCRIPTION,
        web_extract_schema(),
        &[Scope::Local, Scope::Hosted],
        move |context, arguments| web_extract_handler(&extract_config, context, arguments),
    )?;
    registry.register(
        "jina_extract",
        JINA_DESCRIPTION,
        jina_extract_schema(),
        &[Scope::Local, Scope::Hosted],
        move |context, arguments| jina_extract_handler(&config, context, arguments),
    )?;
    Ok(())
}
