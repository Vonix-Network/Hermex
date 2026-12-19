//! `web_search`, `web_extract`, and `jina_extract` — provider-seamed web lane.
//!
//! Ported from the pinned oracle (`tools/web_tools.py`, `tools/web_tools_extract.py`,
//! `tools/web_result_cache.py`, `tools/web_tools_truncate.py`,
//! `plugins/web/searxng/provider.py`, `utils/url_safety.py`, and the Jina Reader
//! route in `skills/web/blocked-page-recovery/scripts/recover_page.py`).
//!
//! Provider seams are explicit and operator-configured, never invented:
//! - Search requires `SEARXNG_URL` (the oracle's self-hosted SearXNG provider:
//!   `GET {base}/search?q=…&format=json&pageno=1`, results sorted by `score`).
//!   A call with no provider configured is refused before any cache lookup.
//! - The Jina reader requires `JINA_READER_URL`; `JINA_API_KEY` is sent as a
//!   bearer token when set. No public reader is contacted by default.
//! - `web_extract` fetches targets directly with the bounded std-only HTTP
//!   transport below (the oracle delegates this to vendor extract backends;
//!   those vendor APIs need credentials this build does not have, so direct
//!   fetch is the seam and its limits are stated on every error).
//!
//! Caching matches the oracle's two tiers: an in-memory, single-flighted
//! search memo keyed on (provider, normalized query, limit bucket of
//! 10/20/50/100), and a disk-backed extract cache keyed on
//! sha256(url, format, provider). Both honor `web.cache_enabled` and
//! `web.cache_ttl_minutes` (default 20, clamped 1–1440). Only successful
//! responses cache; extract hits re-run the truncation pipeline.
//!
//! Pages over the char budget become a 75% head / 25% tail window snapped to
//! line boundaries, plus a footer naming the stored full text under
//! `cache/web` and the `read_file` call that pages the omitted middle. Inline
//! base64 images become `[IMAGE: alt]` placeholders and unambiguous binary
//! payloads are refused with their type.
//!
//! Blocked pages (403/429/451, or a WAF interstitial) try the oracle skill's
//! recovery ladder when configured: Wayback, archive.today rotation, then the
//! configured Jina reader. Every route validates byte floors and rejects
//! interstitials/redirect stubs; a win is marked `recovered` with its
//! provenance so an archived copy is never passed off as live.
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
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use crate::tls::{HttpStream, TlsClient, TlsError};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
/// Ceiling on the full-text copy written under `cache/web` for one page.
pub const MAX_STORED_TEXT_CHARS: usize = 2_000_000;
const MAX_REDIRECTS: usize = 5;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const SIXTEEN_KIB: usize = 16 * 1024;
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_TTL_MINUTES: f64 = 20.0;
/// Requested result counts round UP to a bucket so near-identical calls share
/// one cache entry (oracle `_LIMIT_BUCKETS`).
const LIMIT_BUCKETS: [usize; 4] = [10, 20, 50, 100];
const EXTRACT_INDEX_FILENAME: &str = "extract-index.json";
const EXTRACT_INDEX_MAX_ENTRIES: usize = 500;
/// Cache-key provider label for the direct-fetch extract seam.
const DIRECT_EXTRACT_PROVIDER: &str = "direct";
const DIRECT_EXTRACT_FORMAT: &str = "markdown";

const INTERSTITIAL_TITLES: &[&str] = &[
    "just a moment",
    "redirecting",
    "google search",
    "attention required",
    "access denied",
    "are you a robot",
    "one more step",
];
/// Titles strong enough to trigger automatic recovery on a 200/503 page.
/// The broader interstitial list also rejects these pages as recovered
/// bodies, but a live page titled "Access denied" is not evidence of a WAF.
const CHALLENGE_TITLES: &[&str] = &[
    "just a moment",
    "attention required",
    "are you a robot",
    "one more step",
    "enable javascript and cookies to continue",
];
const ARCHIVE_TODAY_DEFAULT_BASES: &[&str] = &[
    "https://archive.ph",
    "https://archive.md",
    "https://archive.li",
    "https://archive.is",
];
const RECOVERY_MIN_BODY_BYTES: usize = 3072;
const RECOVERY_MIN_READER_BYTES: usize = 512;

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
///
/// Blocked-page recovery mirrors the oracle skill ladder: the Wayback
/// availability API (and its `/web/2/` redirect form), the archive.today
/// domain rotation, then the configured Jina reader. `from_env` enables the
/// public archive routes; `for_fixtures` leaves them unset unless a test
/// pins them, so an offline test never reaches a third-party host.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WebProviderConfig {
    search_endpoint: Option<String>,
    reader_endpoint: Option<String>,
    reader_api_key: Option<String>,
    wayback_base: Option<String>,
    archive_today_bases: Vec<String>,
    cache_dir: Option<PathBuf>,
    allow_loopback_targets: bool,
    tls_roots_pem: Option<String>,
}

impl WebProviderConfig {
    /// Read the oracle env seams: `SEARXNG_URL`, `JINA_READER_URL`,
    /// `JINA_API_KEY`. Empty values count as unset. Production mode, with
    /// the public archive routes enabled for blocked-page recovery.
    pub fn from_env() -> Self {
        Self {
            search_endpoint: env_trimmed("SEARXNG_URL"),
            reader_endpoint: env_trimmed("JINA_READER_URL"),
            reader_api_key: env_trimmed("JINA_API_KEY"),
            wayback_base: Some("https://archive.org".to_owned()),
            archive_today_bases: ARCHIVE_TODAY_DEFAULT_BASES
                .iter()
                .map(|base| (*base).to_owned())
                .collect(),
            cache_dir: None,
            allow_loopback_targets: false,
            tls_roots_pem: None,
        }
    }

    /// Deterministic loopback-fixture configuration for tests: model-supplied
    /// targets may resolve to loopback/private addresses (still never to the
    /// cloud-metadata floor), and the given endpoints are used as-is.
    /// Archive recovery is off unless a test pins a route, so fixtures never
    /// contact a third-party host.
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
            wayback_base: None,
            archive_today_bases: Vec::new(),
            cache_dir: None,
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

    /// Pin the Wayback base URL for blocked-page recovery (tests; production
    /// uses `https://archive.org`).
    pub fn with_wayback_base(mut self, base: impl Into<String>) -> Self {
        self.wayback_base = Some(base.into());
        self
    }

    /// Pin the archive.today rotation for blocked-page recovery (tests;
    /// production uses the public archive.ph/md/li/is hosts).
    pub fn with_archive_today_bases<I, S>(mut self, bases: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.archive_today_bases = bases.into_iter().map(Into::into).collect();
        self
    }

    /// Pin the extract-cache directory (tests). Production resolves it under
    /// the bound profile root; an unbound runtime has no extract cache.
    pub fn with_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(dir.into());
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

    /// Whether any blocked-page recovery route is configured.
    fn recovery_enabled(&self) -> bool {
        self.has_reader_provider()
            || self.wayback_base.is_some()
            || !self.archive_today_bases.is_empty()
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
        None,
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

/// Typed failure from one request attempt. The web lane renders it as text;
/// the A2A lane maps each class to its own user-facing failure.
#[derive(Clone, Debug)]
pub(super) enum RequestFailure {
    Deadline,
    Cancelled,
    Connect(String),
    Tls(TlsError),
    Io(String),
    Protocol(String),
}

impl std::fmt::Display for RequestFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Deadline => formatter.write_str("tool execution deadline expired"),
            Self::Cancelled => formatter.write_str("tool execution was cancelled"),
            Self::Connect(message) | Self::Io(message) | Self::Protocol(message) => {
                formatter.write_str(message)
            }
            Self::Tls(error) => write!(formatter, "{error}"),
        }
    }
}

fn check_context(context: &ToolContext) -> Result<(), RequestFailure> {
    context.check().map_err(|error| match error.code {
        ToolErrorCode::Timeout => RequestFailure::Deadline,
        ToolErrorCode::Cancelled => RequestFailure::Cancelled,
        _ => RequestFailure::Protocol(error.message),
    })
}

/// The budget for one request: the tool deadline, capped by a caller or peer
/// timeout when one is configured.
fn effective_timeout(
    context: &ToolContext,
    cap: Option<Duration>,
) -> Result<Duration, RequestFailure> {
    check_context(context)?;
    let remaining = context.remaining();
    if remaining.is_zero() {
        return Err(RequestFailure::Deadline);
    }
    Ok(match cap {
        Some(cap) if !cap.is_zero() && cap < remaining => cap,
        _ => remaining,
    })
}

#[allow(clippy::too_many_arguments)]
fn http_get(
    context: &ToolContext,
    config: Option<&WebProviderConfig>,
    target: &ParsedUrl,
    extra_headers: &[(String, String)],
    accept: &str,
    mode: SsrfMode,
    max_body_bytes: usize,
    cap: Option<Duration>,
) -> Result<HttpResponse, String> {
    let mut current = target.clone();
    let mut visited: Vec<String> = Vec::new();
    for _ in 0..=MAX_REDIRECTS {
        check_context(context).map_err(|error| error.to_string())?;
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
            cap,
        )
        .map_err(|error| error.to_string())?;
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
/// system roots or the PEM bundle named by `A2A_CA_BUNDLE`. Redirects are not
/// followed here; a peer that redirects is reported by status instead of
/// having its credential-bearing request replayed to another origin.
pub(super) fn a2a_http_request(
    context: &ToolContext,
    raw_url: &str,
    method: &str,
    body: Option<&[u8]>,
    extra_headers: &[(String, String)],
    max_body_bytes: usize,
    timeout: Option<Duration>,
    tls: Option<&TlsClient>,
) -> Result<(u16, Vec<u8>, Option<String>), A2aFailure> {
    let parsed = parse_url(raw_url).map_err(A2aFailure::InvalidUrl)?;
    if parsed.scheme != "http" && parsed.scheme != "https" {
        return Err(A2aFailure::InvalidUrl(format!(
            "unsupported URL scheme '{}'",
            parsed.scheme
        )));
    }
    let addresses = resolve_checked(&parsed, SsrfMode::Operator).map_err(|message| {
        if message.starts_with("Blocked:") {
            A2aFailure::Blocked(message)
        } else if message.starts_with("could not resolve") {
            A2aFailure::Dns(message)
        } else {
            A2aFailure::InvalidUrl(message)
        }
    })?;
    let response = http_get_once(
        context,
        &parsed,
        &addresses,
        method,
        body,
        extra_headers,
        "application/json",
        max_body_bytes,
        tls,
        timeout,
    )
    .map_err(A2aFailure::from)?;
    if matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return Err(A2aFailure::Redirect(response.status));
    }
    Ok((response.status, response.body, response.content_type))
}

/// Typed A2A request failure. Every class has a distinct user-facing shape;
/// none carries a credential.
#[derive(Clone, Debug)]
pub(super) enum A2aFailure {
    InvalidUrl(String),
    Blocked(String),
    Dns(String),
    Connect(String),
    Tls(TlsError),
    Redirect(u16),
    Io(String),
    Protocol(String),
    Deadline,
    Cancelled,
}

impl From<RequestFailure> for A2aFailure {
    fn from(failure: RequestFailure) -> Self {
        match failure {
            RequestFailure::Deadline => Self::Deadline,
            RequestFailure::Cancelled => Self::Cancelled,
            RequestFailure::Connect(message) => Self::Connect(message),
            RequestFailure::Tls(error) => Self::Tls(error),
            RequestFailure::Io(message) => Self::Io(message),
            RequestFailure::Protocol(message) => Self::Protocol(message),
        }
    }
}

impl std::fmt::Display for A2aFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidUrl(message)
            | Self::Blocked(message)
            | Self::Dns(message)
            | Self::Connect(message)
            | Self::Io(message)
            | Self::Protocol(message) => formatter.write_str(message),
            Self::Tls(error) => write!(formatter, "{error}"),
            Self::Redirect(code) => write!(
                formatter,
                "peer redirected with HTTP {code}; redirects are not followed"
            ),
            Self::Deadline => formatter.write_str("tool execution deadline expired"),
            Self::Cancelled => formatter.write_str("request was cancelled"),
        }
    }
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
    cap: Option<Duration>,
) -> Result<RawResponse, RequestFailure> {
    let mut last_error: Option<String> = None;
    let mut stream: Option<TcpStream> = None;
    for address in addresses {
        check_context(context)?;
        let budget = effective_timeout(context, cap)?;
        match TcpStream::connect_timeout(address, budget) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_error = Some(io_error("connect failed", &error)),
        }
    }
    let tcp = stream.ok_or_else(|| {
        RequestFailure::Connect(last_error.unwrap_or_else(|| "connect failed".to_owned()))
    })?;
    let budget = effective_timeout(context, cap)?;
    let mut stream =
        HttpStream::establish(url.scheme == "https", tcp, &url.tls_name(), budget, tls)
            .map_err(RequestFailure::Tls)?;
    stream
        .set_read_timeout(Some(budget))
        .map_err(|error| RequestFailure::Io(io_error("could not set read timeout", &error)))?;
    stream
        .set_write_timeout(Some(budget))
        .map_err(|error| RequestFailure::Io(io_error("could not set write timeout", &error)))?;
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
        .map_err(|error| RequestFailure::Io(io_error("request write failed", &error)))?;
    if let Some(body) = body {
        stream
            .write_all(body)
            .map_err(|error| RequestFailure::Io(io_error("request write failed", &error)))?;
    }
    let mut reader = BufReader::with_capacity(SIXTEEN_KIB, stream);
    let (status, headers) =
        read_status_and_headers(context, &mut reader).map_err(RequestFailure::Protocol)?;
    let body = read_body(context, &mut reader, &headers, max_body_bytes)
        .map_err(RequestFailure::Protocol)?;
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

// ── Result cache ────────────────────────────────────────────────────────────

/// Cache policy read from the bound profile's `web:` section. Defaults match
/// the oracle: cache on, 20-minute TTL, 15k extract budget, no exempt hosts.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WebSettings {
    cache_enabled: bool,
    ttl: Duration,
    exempt_hosts: Vec<String>,
    extract_char_limit: usize,
}

impl Default for WebSettings {
    fn default() -> Self {
        Self {
            cache_enabled: true,
            ttl: Duration::from_secs((DEFAULT_TTL_MINUTES * 60.0) as u64),
            exempt_hosts: Vec::new(),
            extract_char_limit: DEFAULT_EXTRACT_CHAR_LIMIT,
        }
    }
}

fn web_config_section(context: &ToolContext) -> Option<Value> {
    let home = context.profile_home()?;
    let config = crate::config::load(home.as_ref(), false).ok()?;
    let value = serde_json::to_value(config).ok()?;
    value.get("web").cloned()
}

/// User-managed website blocklist policy (`security.website_blocklist` plus the managed overlay).
/// Policy errors fail open (matching the oracle); rules are evaluated only when explicitly enabled.
#[derive(Clone, Debug)]
struct WebsiteBlock {
    host: String,
    rule: String,
    source: String,
}

impl WebsiteBlock {
    fn message(&self) -> String {
        format!(
            "Blocked by website policy: '{}' matched rule '{}' from {}",
            self.host, self.rule, self.source
        )
    }

    fn metadata(&self) -> Value {
        json!({"host": self.host, "rule": self.rule, "source": self.source})
    }
}

fn normalize_policy_host(raw: &str) -> Option<String> {
    let host = raw.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    Some(host.strip_prefix("www.").unwrap_or(&host).to_owned())
}

fn normalize_policy_rule(raw: &str) -> Option<String> {
    let mut value = raw.trim().to_ascii_lowercase();
    if value.is_empty() || value.starts_with('#') {
        return None;
    }
    if let Some((_, rest)) = value.split_once("://") {
        value = rest.split('/').next().unwrap_or("").to_owned();
    } else {
        value = value.split('/').next().unwrap_or("").to_owned();
    }
    normalize_policy_host(&value)
}

fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    let (mut p, mut t) = (0usize, 0usize);
    let (mut star, mut mark) = (usize::MAX, 0usize);
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = p;
            p += 1;
            mark = t;
        } else if star != usize::MAX {
            p = star + 1;
            mark += 1;
            t = mark;
        } else {
            return false;
        }
    }
    while p < pattern.len() && pattern[p] == b'*' {
        p += 1;
    }
    p == pattern.len()
}

fn policy_host_matches(host: &str, pattern: &str) -> bool {
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    if pattern.contains('*') {
        return wildcard_match(pattern.as_bytes(), host.as_bytes());
    }
    host == pattern || host.ends_with(&format!(".{pattern}"))
}

fn read_shared_blocklist(path: &Path) -> Vec<String> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.trim_start_matches('\u{feff}')
        .lines()
        .filter_map(normalize_policy_rule)
        .collect()
}

fn website_policy_rules(context: &ToolContext) -> Option<Vec<(String, String)>> {
    let home = context.profile_home()?;
    let config = crate::config::load_unexpanded(home.as_ref(), false).ok()?;
    let value = serde_json::to_value(config).ok()?;
    let blocklist = value
        .get("security")
        .and_then(|security| security.get("website_blocklist"))
        .and_then(Value::as_object)?;
    let enabled = blocklist
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !enabled {
        return None;
    }
    let domains = blocklist
        .get("domains")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let shared_files = blocklist
        .get("shared_files")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut rules: Vec<(String, String)> = Vec::new();
    for domain in domains.iter().filter_map(Value::as_str) {
        if let Some(rule) = normalize_policy_rule(domain) {
            rules.push((rule, "config".to_owned()));
        }
    }
    for shared in shared_files.iter().filter_map(Value::as_str) {
        let trimmed = shared.trim();
        if trimmed.is_empty() {
            continue;
        }
        let expanded = if let Some(rest) = trimmed.strip_prefix("~/") {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(rest))
                .unwrap_or_else(|| PathBuf::from(trimmed))
        } else {
            PathBuf::from(trimmed)
        };
        let path = if expanded.is_absolute() {
            expanded
        } else {
            home.root.join(expanded)
        };
        let source = path.to_string_lossy().into_owned();
        for rule in read_shared_blocklist(&path) {
            rules.push((rule, source.clone()));
        }
    }
    Some(rules)
}

fn website_policy_block(context: &ToolContext, raw_host: &str) -> Option<WebsiteBlock> {
    let host = normalize_policy_host(raw_host)?;
    let rules = website_policy_rules(context)?;
    rules.into_iter().find_map(|(rule, source)| {
        policy_host_matches(&host, &rule).then(|| WebsiteBlock {
            host: host.clone(),
            rule,
            source,
        })
    })
}

fn boolish(value: Option<&Value>, default: bool) -> bool {
    match value {
        None | Some(Value::Null) => default,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => match text.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => true,
            "false" | "0" | "no" | "off" => false,
            _ => default,
        },
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

/// Oracle `ttl_seconds`: `web.cache_ttl_minutes`, default 20, clamped 1–1440.
fn ttl_from_web_section(section: Option<&Value>) -> Duration {
    let raw = section
        .and_then(|section| section.get("cache_ttl_minutes"))
        .and_then(|value| match value {
            Value::Number(number) => number.as_f64(),
            Value::String(text) => text.trim().parse::<f64>().ok(),
            _ => None,
        })
        .filter(|minutes| minutes.is_finite())
        .unwrap_or(DEFAULT_TTL_MINUTES);
    let minutes = raw.clamp(1.0, 1440.0);
    Duration::from_secs_f64(minutes * 60.0)
}

fn extract_limit_from_web_section(section: Option<&Value>) -> usize {
    section
        .and_then(|section| section.get("extract_char_limit"))
        .and_then(Value::as_u64)
        .map(|value| (value as usize).clamp(MIN_EXTRACT_CHAR_LIMIT, MAX_EXTRACT_CHAR_LIMIT))
        .unwrap_or(DEFAULT_EXTRACT_CHAR_LIMIT)
}

fn web_settings(context: &ToolContext) -> WebSettings {
    let Some(section) = web_config_section(context) else {
        return WebSettings::default();
    };
    let exempt_hosts = section
        .get("cache_exempt_hosts")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|pattern| !pattern.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    WebSettings {
        cache_enabled: boolish(section.get("cache_enabled"), true),
        ttl: ttl_from_web_section(Some(&section)),
        exempt_hosts,
        extract_char_limit: extract_limit_from_web_section(Some(&section)),
    }
}

fn normalize_query(query: &str) -> String {
    query
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Round a requested result count up to the nearest cache bucket.
fn bucket_limit(limit: usize) -> usize {
    LIMIT_BUCKETS
        .iter()
        .copied()
        .find(|bucket| limit <= *bucket)
        .unwrap_or(*LIMIT_BUCKETS.last().expect("bucket table is non-empty"))
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SearchKey {
    provider: &'static str,
    query: String,
    bucket: usize,
}

#[derive(Default)]
struct SearchMemo {
    entries: HashMap<SearchKey, (Instant, Value)>,
    locks: HashMap<SearchKey, Arc<Mutex<()>>>,
}

static SEARCH_MEMO: LazyLock<Mutex<SearchMemo>> =
    LazyLock::new(|| Mutex::new(SearchMemo::default()));

fn search_memo() -> &'static Mutex<SearchMemo> {
    &SEARCH_MEMO
}

fn memo_lookup(key: &SearchKey, settings: &WebSettings) -> Option<Value> {
    if !settings.cache_enabled {
        return None;
    }
    let now = Instant::now();
    let mut memo = search_memo()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let hit = memo.entries.get(key)?;
    if now >= hit.0 {
        memo.entries.remove(key);
        return None;
    }
    Some(hit.1.clone())
}

/// Cache one successful response. The caller passes the un-sliced bucketed
/// response; only `success: true` responses are accepted.
fn memo_store(key: SearchKey, response: &Value, settings: &WebSettings) {
    if !settings.cache_enabled || !response.get("success").is_some_and(boolish_value) {
        return;
    }
    let now = Instant::now();
    let mut memo = search_memo()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Opportunistic expiry sweep bounds the table.
    memo.entries.retain(|_, (expires, _)| now < *expires);
    memo.entries
        .insert(key, (now + settings.ttl, response.clone()));
}

fn boolish_value(value: &Value) -> bool {
    match value {
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
        Value::Null => false,
    }
}

fn memo_flight_lock(key: &SearchKey) -> Arc<Mutex<()>> {
    let mut memo = search_memo()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(lock) = memo.locks.get(key) {
        return Arc::clone(lock);
    }
    // Bound the lock table, but never drop a lock waiters hold (that would
    // mint a second lock for the same key and issue a duplicate paid call).
    if memo.locks.len() > 256 {
        memo.locks
            .retain(|_, lock| Arc::strong_count(lock) > 2 || lock.try_lock().is_err());
    }
    let lock = Arc::new(Mutex::new(()));
    memo.locks.insert(key.clone(), Arc::clone(&lock));
    lock
}

/// Trim a bucketed response down to the caller's requested count.
fn slice_search_response(mut response: Value, limit: usize) -> Value {
    if let Some(web) = response
        .get_mut("data")
        .and_then(|data| data.get_mut("web"))
        .and_then(Value::as_array_mut)
    {
        web.truncate(limit);
    }
    response
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn hex_digest(bytes: &[u8], take: usize) -> String {
    let digest = Sha256::digest(bytes);
    digest
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .take(take)
        .map(|nibble| char::from_digit(u32::from(nibble), 16).unwrap_or('0'))
        .collect()
}

/// Oracle `_url_digest`: format and provider are part of the key (markdown
/// is not HTML, and one backend's rendering is not another's).
fn url_digest(url: &str, format: &str, provider: &str) -> String {
    hex_digest(format!("{url}\n{format}\n{provider}").as_bytes(), 16)
}

fn normalized_content(content: &str) -> String {
    content
        .strip_prefix('\u{feff}')
        .unwrap_or(content)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
}

fn content_sha256(content: &str) -> String {
    let digest = Sha256::digest(normalized_content(content).as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn cache_dir(config: &WebProviderConfig, context: &ToolContext) -> Option<PathBuf> {
    config.cache_dir.clone().or_else(|| {
        context
            .profile_home()
            .map(|home| home.root.join("cache").join("web"))
    })
}

fn host_slug(url: &str) -> String {
    let host = parse_url(url)
        .map(|parsed| parsed.host.as_str())
        .unwrap_or_else(|_| "page".to_owned())
        .replace(':', "_");
    let mut slug = String::new();
    for character in host.chars() {
        if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
            slug.push(character);
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
        if slug.len() >= 60 {
            break;
        }
    }
    let slug = slug.trim_matches('-').to_owned();
    if slug.is_empty() {
        "page".to_owned()
    } else {
        slug
    }
}

fn host_matches_pattern(host: &str, pattern: &str) -> bool {
    let host = host.to_lowercase();
    let host = host.trim_matches('.');
    let pattern = pattern.to_lowercase();
    let pattern = pattern.trim().trim_matches('.').trim_start_matches("*.");
    !pattern.is_empty() && (host == pattern || host.ends_with(&format!(".{pattern}")))
}

fn ip_is_local_dev(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_broadcast()
                || ip.is_documentation()
                || v4_in(ip, (0, 0, 0, 0), 8)
                || v4_in(ip, (240, 0, 0, 0), 4)
        }
        IpAddr::V6(ip) => {
            let seg = ip.segments();
            ip.is_loopback()
                || ip.is_unspecified()
                || seg[0] & 0xfe00 == 0xfc00
                || seg[0] & 0xffc0 == 0xfe80
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
        }
    }
}

fn is_local_dev_host(host: &Host) -> bool {
    match host {
        Host::Name(name) => {
            name == "localhost"
                || name.ends_with(".localhost")
                || name.ends_with(".local")
                || (!name.contains('.') && !name.contains(':'))
        }
        Host::V4(ip) => ip_is_local_dev(IpAddr::V4(*ip)),
        Host::V6(ip) => ip_is_local_dev(IpAddr::V6(*ip)),
    }
}

/// Oracle `_cacheable`: enabled, not a local-dev host, not user-exempted.
fn cacheable(
    config: &WebProviderConfig,
    context: &ToolContext,
    settings: &WebSettings,
    url: &str,
) -> bool {
    if !settings.cache_enabled || cache_dir(config, context).is_none() {
        return false;
    }
    let Ok(parsed) = parse_url(url) else {
        return false;
    };
    // Local-dev hosts are never cached in production. A pinned cache
    // directory is the fixture seam and also opts loopback fixtures in, so
    // cache mechanics can be exercised offline without touching a real cache.
    if is_local_dev_host(&parsed.host) && config.cache_dir.is_none() {
        return false;
    }
    let host = parsed.host.as_str().to_lowercase();
    !settings
        .exempt_hosts
        .iter()
        .any(|pattern| host_matches_pattern(&host, pattern))
}

fn load_extract_index(dir: &Path) -> serde_json::Map<String, Value> {
    let Ok(bytes) = std::fs::read(dir.join(EXTRACT_INDEX_FILENAME)) else {
        return serde_json::Map::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    file.write_all(bytes)
}

fn save_extract_index(dir: &Path, index: &serde_json::Map<String, Value>) {
    let mut entries: Vec<(&String, &Value)> = index.iter().collect();
    if entries.len() > EXTRACT_INDEX_MAX_ENTRIES {
        entries.sort_by(|left, right| {
            let left = left
                .1
                .get("fetched_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let right = right
                .1
                .get("fetched_at")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            right
                .partial_cmp(&left)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        entries.truncate(EXTRACT_INDEX_MAX_ENTRIES);
    }
    let kept: serde_json::Map<String, Value> = entries
        .into_iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let Ok(serialized) = serde_json::to_vec(&Value::Object(kept)) else {
        return;
    };
    let _ = std::fs::create_dir_all(dir);
    let temp = dir.join(format!(
        ".{EXTRACT_INDEX_FILENAME}.tmp-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ));
    if write_private_file(&temp, &serialized).is_ok()
        && std::fs::rename(&temp, dir.join(EXTRACT_INDEX_FILENAME)).is_err()
    {
        let _ = std::fs::remove_file(&temp);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CachedPage {
    title: String,
    content: String,
    final_url: String,
}

fn extract_cache_get(
    config: &WebProviderConfig,
    context: &ToolContext,
    settings: &WebSettings,
    url: &str,
) -> Option<CachedPage> {
    if !cacheable(config, context, settings, url) {
        return None;
    }
    let dir = cache_dir(config, context)?;
    let digest = url_digest(url, DIRECT_EXTRACT_FORMAT, DIRECT_EXTRACT_PROVIDER);
    let entry = load_extract_index(&dir).get(&digest)?.clone();
    let fetched_at = entry.get("fetched_at").and_then(Value::as_f64)?;
    if now_seconds() - fetched_at >= settings.ttl.as_secs_f64() {
        return None;
    }
    let file = entry.get("file").and_then(Value::as_str)?;
    let file_path = PathBuf::from(file);
    // The index is plain JSON on disk; never let a tampered entry read
    // outside this cache directory.
    let root = std::fs::canonicalize(&dir).ok()?;
    let canonical = std::fs::canonicalize(&file_path).ok()?;
    if !canonical.starts_with(&root) {
        return None;
    }
    let bytes = std::fs::read(&canonical).ok()?;
    let content = String::from_utf8_lossy(&bytes).into_owned();
    let content = content
        .strip_prefix('\u{feff}')
        .unwrap_or(&content)
        .to_owned();
    if entry.get("content_sha256").is_some()
        && entry.get("content_sha256").and_then(Value::as_str)
            != Some(content_sha256(&content).as_str())
    {
        return None;
    }
    Some(CachedPage {
        title: entry
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        content,
        final_url: entry
            .get("final_url")
            .and_then(Value::as_str)
            .unwrap_or(url)
            .to_owned(),
    })
}

/// Store one successful extraction's full clean text for TTL reuse. Pages
/// over the stored-text ceiling are not cached (serving a capped copy back as
/// if whole would silently lose the tail). Returns true only when this call
/// wrote the entry.
fn extract_cache_put(
    config: &WebProviderConfig,
    context: &ToolContext,
    settings: &WebSettings,
    url: &str,
    title: &str,
    content: &str,
    final_url: &str,
) -> bool {
    if content.is_empty() || !cacheable(config, context, settings, url) {
        return false;
    }
    if content.chars().count() > MAX_STORED_TEXT_CHARS {
        return false;
    }
    let Some(dir) = cache_dir(config, context) else {
        return false;
    };
    if std::fs::create_dir_all(&dir).is_err() {
        return false;
    }
    let digest = url_digest(url, DIRECT_EXTRACT_FORMAT, DIRECT_EXTRACT_PROVIDER);
    let file_path = dir.join(format!("{}-{digest}.cache.md", host_slug(url)));
    if write_private_file(&file_path, content.as_bytes()).is_err() {
        return false;
    }
    let mut index = load_extract_index(&dir);
    let mut entry = serde_json::Map::new();
    entry.insert("url".to_owned(), Value::String(url.to_owned()));
    entry.insert(
        "file".to_owned(),
        Value::String(file_path.to_string_lossy().into_owned()),
    );
    entry.insert("title".to_owned(), Value::String(title.to_owned()));
    entry.insert("fetched_at".to_owned(), json!(now_seconds()));
    entry.insert(
        "content_sha256".to_owned(),
        Value::String(content_sha256(content)),
    );
    if final_url != url {
        entry.insert("final_url".to_owned(), Value::String(final_url.to_owned()));
    }
    index.insert(digest, Value::Object(entry));
    save_extract_index(&dir, &index);
    true
}

// ── Extraction pipeline ─────────────────────────────────────────────────────

fn format_thousands(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index) % 3 == 0 {
            out.push(',');
        }
        out.push(character);
    }
    out
}

/// Replace inline base64 image blobs (token bombs) with `[IMAGE: alt]`
/// placeholders. Markdown images keep their alt text; parenthesized and bare
/// `data:image/...;base64,` payloads become `[IMAGE]`. Real http(s) markdown
/// image links are untouched.
fn convert_base64_images_to_links(text: &str) -> String {
    if !text.contains("data:image/") {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find("data:image/") {
        let start = cursor + relative;
        let Some(semicolon) = text[start..].find(';') else {
            out.push_str(&text[cursor..start + "data:image/".len()]);
            cursor = start + "data:image/".len();
            continue;
        };
        let semicolon = start + semicolon;
        if !text[semicolon..].starts_with(";base64,") {
            out.push_str(&text[cursor..semicolon + 1]);
            cursor = semicolon + 1;
            continue;
        }
        let payload_start = semicolon + ";base64,".len();
        let mut end = payload_start;
        for character in text[payload_start..].chars() {
            let allowed = character.is_ascii_alphanumeric()
                || matches!(character, '+' | '/' | '=')
                || character.is_ascii_whitespace();
            if !allowed {
                break;
            }
            end += character.len_utf8();
        }
        let before = &text[..start];
        let trimmed = before.trim_end_matches(|character: char| character.is_ascii_whitespace());
        // Python's markdown form requires `](` immediately before the blob;
        // the parenthesised form allows whitespace after `(`.
        let markdown = (trimmed.len() == before.len())
            .then(|| before.strip_suffix("]("))
            .flatten();
        let (span_start, replacement) = if let Some(prefix) = markdown {
            if let Some(alt_open) = prefix.rfind("![") {
                let alt = &prefix[alt_open + 2..];
                if !alt.contains('[') && !alt.contains(']') && !alt.contains('\n') {
                    let alt = alt.trim();
                    (
                        alt_open,
                        if alt.is_empty() {
                            "[IMAGE]".to_owned()
                        } else {
                            format!("[IMAGE: {alt}]")
                        },
                    )
                } else {
                    (start, "[IMAGE]".to_owned())
                }
            } else if trimmed.ends_with('(') {
                (trimmed.len() - 1, "[IMAGE]".to_owned())
            } else {
                (start, "[IMAGE]".to_owned())
            }
        } else if trimmed.ends_with('(') {
            (trimmed.len() - 1, "[IMAGE]".to_owned())
        } else {
            (start, "[IMAGE]".to_owned())
        };
        let span_start = span_start.max(cursor);
        out.push_str(&text[cursor..span_start]);
        out.push_str(&replacement);
        let mut end = end.max(payload_start);
        // Markdown and parenthesised forms include the closing paren in the
        // matched span; leave it behind and the wrapper is broken.
        if span_start < start && text[end..].starts_with(')') {
            end += 1;
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

/// Magic-byte type name for a raw binary body, or `""`. Only the file
/// tools' unambiguous signatures are considered, NUL-stripped on both sides
/// because text transports drop NUL bytes.
fn binary_payload_kind(text: &str) -> &'static str {
    const SIGNATURES: &[(&[u8], &str)] = &[
        (b"\x89PNG\r\n\x1a\n", "PNG image data"),
        (b"\xff\xd8\xff", "JPEG image data"),
        (b"GIF87a", "GIF image data"),
        (b"GIF89a", "GIF image data"),
        (b"PK\x03\x04", "ZIP archive (also docx/xlsx/jar/apk)"),
        (b"PK\x05\x06", "ZIP archive (empty)"),
        (b"\x1f\x8b", "gzip compressed data"),
        (b"BZh", "bzip2 compressed data"),
        (b"\xfd7zXZ\x00", "xz compressed data"),
        (b"7z\xbc\xaf\x27\x1c", "7-Zip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O executable (64-bit)"),
        (b"SQLite format 3\x00", "SQLite database"),
        (b"OggS", "Ogg container"),
        (b"fLaC", "FLAC audio"),
        (b"II*\x00", "TIFF image data (little-endian)"),
        (b"MM\x00*", "TIFF image data (big-endian)"),
    ];
    let mut head: Vec<u8> = Vec::with_capacity(32);
    for character in text.chars().take(32) {
        let code = u32::from(character);
        if code <= 0xff {
            let byte = code as u8;
            if byte != 0 {
                head.push(byte);
            }
        }
    }
    for (prefix, name) in SIGNATURES {
        let needle: Vec<u8> = prefix.iter().copied().filter(|byte| *byte != 0).collect();
        if !needle.is_empty() && head.starts_with(&needle) {
            return name;
        }
    }
    ""
}

/// Write the full page under `cache/web`; absolute path or None (best
/// effort: the truncated content is still returned).
fn store_full_text(
    config: &WebProviderConfig,
    context: &ToolContext,
    url: &str,
    content: &str,
) -> Option<String> {
    let dir = cache_dir(config, context)?;
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!(
        "{}-{}.md",
        host_slug(url),
        hex_digest(url.as_bytes(), 10)
    ));
    let mut stored = content.to_owned();
    if stored.chars().count() > MAX_STORED_TEXT_CHARS {
        let total = stored.chars().count();
        stored = stored.chars().take(MAX_STORED_TEXT_CHARS).collect();
        stored.push_str(&format!(
            "\n\n[... stored copy truncated at {} chars of {}; re-extract a more specific URL for the rest ...]",
            format_thousands(MAX_STORED_TEXT_CHARS),
            format_thousands(total)
        ));
    }
    write_private_file(&path, stored.as_bytes()).ok()?;
    Some(path.to_string_lossy().into_owned())
}

/// Oracle `_truncate_with_footer`: pages over the budget become a ~75% head /
/// ~25% tail window cut on line boundaries, plus a footer naming the stored
/// full text and the `read_file` call that pages the omitted middle.
fn truncate_with_footer(
    config: &WebProviderConfig,
    context: &ToolContext,
    content: &str,
    url: &str,
    char_limit: usize,
) -> String {
    let total = content.chars().count();
    if total <= char_limit {
        return content.to_owned();
    }
    let head_budget = char_limit * 3 / 4;
    let tail_budget = char_limit - head_budget;
    let mut head: String = content.chars().take(head_budget).collect();
    let mut tail: String = content.chars().skip(total - tail_budget).collect();
    if let Some(index) = head.rfind('\n') {
        if head[..index].chars().count() > head_budget / 2 {
            head.truncate(index);
        }
    }
    if let Some(index) = tail.find('\n') {
        if tail[..index].chars().count() < tail_budget / 2 {
            tail = tail[index + 1..].to_owned();
        }
    }
    let head_len = head.chars().count();
    let tail_len = tail.chars().count();
    let stored_path = store_full_text(config, context, url, content);
    let mut footer = vec![
        String::new(),
        format!("{} [TRUNCATED] {}", "─".repeat(8), "─".repeat(8)),
        format!(
            "Showing {} chars (head) + {} chars (tail) of {} total clean characters.",
            format_thousands(head_len),
            format_thousands(tail_len),
            format_thousands(total)
        ),
    ];
    if let Some(stored_path) = stored_path {
        let middle_start_line = head.matches('\n').count() + 2;
        footer.push(format!("Full text saved to: {stored_path}"));
        footer.push(format!(
            "To read the omitted middle: read_file path=\"{stored_path}\" offset={middle_start_line} limit=200  (the file is the complete page; raise/lower offset to page through it)."
        ));
    } else {
        footer.push(
            "Full text could not be stored; re-run web_extract on a more specific URL or open it in the browser for the complete page."
                .to_owned(),
        );
    }
    footer.push("─".repeat(29));
    format!(
        "{head}\n\n[... middle omitted — see footer ...]\n\n{tail}\n{}",
        footer.join("\n")
    )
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

fn document_entry(
    url: &str,
    title: &str,
    content: &str,
    error: Option<&str>,
    recovered: Option<Value>,
) -> Value {
    let mut entry = json!({
        "url": url,
        "title": title,
        "content": content,
    });
    if let Some(error) = error {
        entry["error"] = json!(error);
    }
    if let Some(recovered) = recovered {
        entry["recovered"] = recovered;
    }
    entry
}

fn effective_char_limit(arguments: &Value, context: &ToolContext) -> usize {
    let settings = web_settings(context);
    arguments
        .get("char_limit")
        .and_then(Value::as_u64)
        .map(|value| (value as usize).clamp(MIN_EXTRACT_CHAR_LIMIT, MAX_EXTRACT_CHAR_LIMIT))
        .unwrap_or(settings.extract_char_limit)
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

/// One SearXNG call for up to `fetch_limit` results (the bucket, not the
/// caller's count). Results are score-sorted and positioned 1..N.
fn searxng_search(
    config: &WebProviderConfig,
    context: &ToolContext,
    query: &str,
    fetch_limit: usize,
) -> Result<Value, ToolError> {
    let Some(endpoint_raw) = config
        .search_endpoint
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    else {
        return Err(ToolError::handler(
            "No web search provider configured. Set SEARXNG_URL to a SearXNG instance URL (for example http://localhost:8080) or run `hermes tools` to set one up.",
        ));
    };
    let endpoint = parse_provider_endpoint(endpoint_raw).map_err(|e| {
        ToolError::handler(format!(
            "Error searching web: invalid configured provider endpoint: {e}"
        ))
    })?;
    let mut request_url = provider_url_with_path(&endpoint, "search");
    request_url.query = Some(format!("q={}&format=json&pageno=1", percent_encode(query)));
    let response = http_get(
        context,
        Some(config),
        &request_url,
        &[],
        "application/json",
        SsrfMode::Operator,
        MAX_WEB_BODY_BYTES,
        None,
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
    for (index, (_, mut row)) in rows.into_iter().take(fetch_limit).enumerate() {
        if let Some(position) = row.get_mut("position") {
            *position = json!(index + 1);
        }
        web.push(row);
    }
    Ok(json!({"success": true, "data": {"web": web}}))
}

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
    // The provider-key refusal precedes any cache lookup: a cached result
    // must never paper over a missing provider configuration.
    if !config.has_search_provider() {
        return Err(ToolError::handler(
            "No web search provider configured. Set SEARXNG_URL to a SearXNG instance URL (for example http://localhost:8080) or run `hermes tools` to set one up.",
        ));
    }
    let settings = web_settings(context);
    let key = SearchKey {
        provider: "searxng",
        query: normalize_query(&query),
        bucket: bucket_limit(limit),
    };
    if let Some(hit) = memo_lookup(&key, &settings) {
        context.check()?;
        return Ok(slice_search_response(hit, limit));
    }
    let flight = memo_flight_lock(&key);
    let _guard = flight
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(hit) = memo_lookup(&key, &settings) {
        context.check()?;
        return Ok(slice_search_response(hit, limit));
    }
    let response = searxng_search(config, context, &query, key.bucket)?;
    memo_store(key.clone(), &response, &settings);
    context.check()?;
    Ok(slice_search_response(response, limit))
}

#[derive(Clone, Debug)]
struct ExtractedPage {
    url: String,
    title: String,
    raw_content: String,
    error: Option<String>,
    recovered: Option<Value>,
}

impl ExtractedPage {
    fn failed(url: &str, message: impl Into<String>) -> Self {
        Self {
            url: url.to_owned(),
            title: String::new(),
            raw_content: String::new(),
            error: Some(message.into()),
            recovered: None,
        }
    }
}

fn page_text(body: &[u8], content_type: Option<&str>) -> (String, String) {
    let text = String::from_utf8_lossy(body).into_owned();
    let main_type = content_type
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if main_type == "text/html" || main_type == "application/xhtml+xml" {
        (extract_title(&text), html_to_text(&text))
    } else {
        (String::new(), text.trim().to_owned())
    }
}

#[derive(Clone, Debug)]
struct RecoveredPage {
    route: String,
    provenance: String,
    snapshot_timestamp: Option<String>,
    source_url: String,
    body: Vec<u8>,
    content_type: Option<String>,
}

fn looks_like_challenge(body: &[u8]) -> bool {
    let text = String::from_utf8_lossy(body);
    let title = extract_title(&text).to_lowercase();
    if CHALLENGE_TITLES.iter().any(|marker| title.contains(marker)) {
        return true;
    }
    [
        "cf-browser-verification",
        "cf-challenge",
        "just a moment...",
    ]
    .iter()
    .any(|marker| find_ascii_ci(&text, marker, 0).is_some())
}

fn should_recover(status: u16, body: &[u8]) -> bool {
    matches!(status, 403 | 429 | 451) || (matches!(status, 200 | 503) && looks_like_challenge(body))
}

/// Validate a recovered body before declaring it a win: byte floor,
/// interstitial-title rejection, and the redirect-stub check that catches an
/// AMP cache bouncing back to the original blocked host.
fn recovery_rejection(body: &[u8], floor: usize, target_url: &str) -> Option<String> {
    if body.len() < floor {
        return Some(format!("body_too_small:{}<{floor}", body.len()));
    }
    let text = String::from_utf8_lossy(&body[..body.len().min(65_536)]);
    let title = extract_title(&text).to_lowercase();
    for marker in INTERSTITIAL_TITLES {
        if title.contains(marker) {
            return Some(format!("interstitial_title:{marker}"));
        }
    }
    if body.len() < 8192
        && [
            "http-equiv=\"refresh",
            "http-equiv='refresh",
            "window.location",
            "location.replace",
        ]
        .iter()
        .any(|marker| find_ascii_ci(&text, marker, 0).is_some())
    {
        if let Ok(target) = parse_url(target_url) {
            if text.contains(&target.host.as_str()) {
                return Some("redirect_stub_to_origin".to_owned());
            }
        }
    }
    None
}

fn recovery_marker(
    route: &str,
    provenance: &str,
    snapshot_timestamp: Option<String>,
    source_url: &str,
) -> Value {
    json!({
        "route": route,
        "provenance": provenance,
        "snapshot_timestamp": snapshot_timestamp,
        "source_url": source_url,
    })
}

fn try_wayback(
    config: &WebProviderConfig,
    context: &ToolContext,
    target_url: &str,
) -> Option<RecoveredPage> {
    let base_raw = config.wayback_base.as_deref()?;
    let base = parse_url(base_raw).ok()?;
    let mut discovery = provider_url_with_path(&base, "wayback/available");
    discovery.query = Some(format!("url={}", percent_encode(target_url)));
    let mut snapshot_url = None;
    let mut snapshot_timestamp = None;
    if let Ok(response) = http_get(
        context,
        Some(config),
        &discovery,
        &[],
        "application/json",
        SsrfMode::Operator,
        MAX_WEB_BODY_BYTES,
        Some(RECOVERY_TIMEOUT),
    ) {
        if response.status == 200 {
            if let Ok(data) = serde_json::from_slice::<Value>(&response.body) {
                let closest = data
                    .get("archived_snapshots")
                    .and_then(|value| value.get("closest"));
                let available = closest
                    .and_then(|value| value.get("available"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if let (true, Some(url)) = (
                    available,
                    closest
                        .and_then(|value| value.get("url"))
                        .and_then(Value::as_str),
                ) {
                    snapshot_url =
                        Some(url.replace("http://web.archive.org", "https://web.archive.org"));
                    snapshot_timestamp = closest
                        .and_then(|value| value.get("timestamp"))
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
            }
        }
    }
    if snapshot_url.is_none() {
        // Discovery is rate-limited far more aggressively than snapshot
        // serving; the redirect form bounces to the newest snapshot.
        let base = base_raw.trim_end_matches('/');
        snapshot_url = Some(format!("{base}/web/2/{target_url}"));
    }
    let response = http_get(
        context,
        Some(config),
        &parse_url(snapshot_url.as_deref()?).ok()?,
        &[],
        "text/html,*/*;q=0.8",
        SsrfMode::Operator,
        MAX_WEB_BODY_BYTES,
        Some(RECOVERY_TIMEOUT),
    )
    .ok()?;
    if response.status != 200
        || recovery_rejection(&response.body, RECOVERY_MIN_BODY_BYTES, target_url).is_some()
    {
        return None;
    }
    if snapshot_timestamp.is_none() {
        snapshot_timestamp = extract_wayback_timestamp(&response.final_url.to_url_string());
    }
    Some(RecoveredPage {
        route: "wayback".to_owned(),
        provenance: "snapshot".to_owned(),
        snapshot_timestamp,
        source_url: response.final_url.to_url_string(),
        body: response.body,
        content_type: response.content_type,
    })
}

fn extract_wayback_timestamp(url: &str) -> Option<String> {
    let index = url.find("/web/")?;
    let digits: String = url[index + 5..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    (digits.len() == 14).then_some(digits)
}

fn try_archive_today(
    config: &WebProviderConfig,
    context: &ToolContext,
    target_url: &str,
) -> Option<RecoveredPage> {
    for base in &config.archive_today_bases {
        let fetch_url = format!("{}/newest/{target_url}", base.trim_end_matches('/'));
        let Ok(parsed) = parse_url(&fetch_url) else {
            continue;
        };
        let Ok(response) = http_get(
            context,
            Some(config),
            &parsed,
            &[],
            "text/html,*/*;q=0.8",
            SsrfMode::Operator,
            MAX_WEB_BODY_BYTES,
            Some(RECOVERY_TIMEOUT),
        ) else {
            continue;
        };
        if response.status != 200
            || recovery_rejection(&response.body, RECOVERY_MIN_BODY_BYTES, target_url).is_some()
        {
            continue;
        }
        return Some(RecoveredPage {
            route: format!("archive_today:{}", host_of(base)),
            provenance: "snapshot".to_owned(),
            snapshot_timestamp: None,
            source_url: fetch_url,
            body: response.body,
            content_type: response.content_type,
        });
    }
    None
}

fn host_of(url: &str) -> String {
    parse_url(url)
        .map(|parsed| parsed.host.as_str())
        .unwrap_or_else(|_| url.to_owned())
}

fn try_reader(
    config: &WebProviderConfig,
    context: &ToolContext,
    target_url: &str,
) -> Option<RecoveredPage> {
    let reader_raw = config
        .reader_endpoint
        .as_deref()
        .filter(|value| !value.trim().is_empty())?;
    let reader = parse_provider_endpoint(reader_raw).ok()?;
    let mut request_url = reader.clone();
    let base = reader.path.trim_end_matches('/');
    request_url.path = format!("{base}/{target_url}");
    request_url.query = None;
    let mut headers: Vec<(String, String)> = Vec::new();
    if let Some(key) = config
        .reader_api_key
        .as_deref()
        .filter(|value| !value.trim().is_empty())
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
        Some(RECOVERY_TIMEOUT),
    )
    .ok()?;
    if response.status != 200
        || recovery_rejection(&response.body, RECOVERY_MIN_READER_BYTES, target_url).is_some()
    {
        return None;
    }
    Some(RecoveredPage {
        route: "jina_reader".to_owned(),
        provenance: "live".to_owned(),
        snapshot_timestamp: None,
        source_url: request_url.to_url_string(),
        body: response.body,
        content_type: response.content_type,
    })
}

/// Oracle skill ladder: Wayback, then archive.today rotation, then the
/// configured Jina reader. Every route validates the body before winning.
fn recover_page(
    config: &WebProviderConfig,
    context: &ToolContext,
    target_url: &str,
) -> Option<RecoveredPage> {
    if !config.recovery_enabled() {
        return None;
    }
    try_wayback(config, context, target_url)
        .or_else(|| try_archive_today(config, context, target_url))
        .or_else(|| try_reader(config, context, target_url))
}

fn extract_one(
    config: &WebProviderConfig,
    context: &ToolContext,
    settings: &WebSettings,
    raw_url: &str,
) -> ExtractedPage {
    let parsed = match parse_url(raw_url) {
        Ok(parsed) => parsed,
        Err(message) => return ExtractedPage::failed(raw_url, message),
    };
    if let Some(block) = website_policy_block(context, &parsed.host.as_str()) {
        return ExtractedPage::failed(raw_url, block.message());
    }
    if let Err(message) = check_target_allowed(&parsed, config.ssrf_mode()) {
        return ExtractedPage::failed(raw_url, message);
    }
    if let Some(hit) = extract_cache_get(config, context, settings, raw_url) {
        // A cached page's post-redirect URL is re-judged: a blocklist or an
        // address change after caching must still bite.
        let final_allowed = match parse_url(&hit.final_url) {
            Ok(final_url) => {
                check_target_allowed(&final_url, config.ssrf_mode()).is_ok()
                    && website_policy_block(context, &final_url.host.as_str()).is_none()
            }
            Err(_) => true,
        };
        if final_allowed {
            return ExtractedPage {
                url: raw_url.to_owned(),
                title: hit.title,
                raw_content: hit.content,
                error: None,
                recovered: None,
            };
        }
    }
    let response = match http_get(
        context,
        Some(config),
        &parsed,
        &[],
        "text/html,application/xhtml+xml,text/plain;q=0.8,*/*;q=0.5",
        config.ssrf_mode(),
        MAX_WEB_BODY_BYTES,
        None,
    ) {
        Ok(response) => response,
        Err(message) => return ExtractedPage::failed(raw_url, message),
    };
    let final_url = response.final_url.to_url_string();
    if let Some(block) = website_policy_block(context, &response.final_url.host.as_str()) {
        return ExtractedPage::failed(raw_url, block.message());
    }
    if response.status != 200 || should_recover(response.status, &response.body) {
        if config.recovery_enabled() && should_recover(response.status, &response.body) {
            if let Some(recovered) = recover_page(config, context, raw_url) {
                let (title, content) =
                    page_text(&recovered.body, recovered.content_type.as_deref());
                return ExtractedPage {
                    url: raw_url.to_owned(),
                    title,
                    raw_content: content,
                    error: None,
                    recovered: Some(recovery_marker(
                        &recovered.route,
                        &recovered.provenance,
                        recovered.snapshot_timestamp,
                        &recovered.source_url,
                    )),
                };
            }
        }
        let keep_body = extractable_content_type(response.content_type.as_deref());
        let (_, content) = if keep_body {
            page_text(&response.body, response.content_type.as_deref())
        } else {
            (String::new(), String::new())
        };
        return ExtractedPage {
            url: raw_url.to_owned(),
            title: String::new(),
            raw_content: content,
            error: Some(format!("HTTP {}", response.status)),
            recovered: None,
        };
    }
    if !extractable_content_type(response.content_type.as_deref()) {
        let label = safe_content_type_label(response.content_type.as_deref());
        let message = if label == "application/pdf" {
            "Content type 'application/pdf' cannot be extracted by the built-in transport (PDF extraction requires a configured extract provider)".to_owned()
        } else {
            format!("unsupported content type '{label}'")
        };
        return ExtractedPage {
            url: raw_url.to_owned(),
            title: String::new(),
            raw_content: String::new(),
            error: Some(message),
            recovered: None,
        };
    }
    let (title, content) = page_text(&response.body, response.content_type.as_deref());
    let binary_kind = binary_payload_kind(&content);
    if !binary_kind.is_empty() {
        return ExtractedPage {
            url: raw_url.to_owned(),
            title,
            raw_content: String::new(),
            error: Some(format!(
                "URL returned binary content ({binary_kind}), not a page. Download it with the terminal (curl -L -o) and use read_file (SQLite/Office/PDF auto-extract) or terminal utilities on the file."
            )),
            recovered: None,
        };
    }
    extract_cache_put(
        config, context, settings, raw_url, &title, &content, &final_url,
    );
    ExtractedPage {
        url: raw_url.to_owned(),
        title,
        raw_content: content,
        error: None,
        recovered: None,
    }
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
    let settings = web_settings(context);
    let char_limit = effective_char_limit(arguments, context);
    let mut results: Vec<Value> = Vec::with_capacity(urls.len());
    for url in &urls {
        context.check()?;
        if let Ok(parsed) = parse_url(url) {
            if let Some(block) = website_policy_block(context, &parsed.host.as_str()) {
                let message = block.message();
                let mut entry = document_entry(url, "", "", Some(&message), None);
                entry["blocked_by_policy"] = block.metadata();
                results.push(entry);
                continue;
            }
        }
        let page = extract_one(config, context, &settings, url);
        let error = page.error.clone();
        let content = if page.raw_content.is_empty() {
            // An origin error page keeps its body but stays in the budget.
            String::new()
        } else {
            let cleaned = convert_base64_images_to_links(&page.raw_content);
            truncate_with_footer(config, context, &cleaned, url, char_limit)
        };
        results.push(document_entry(
            &page.url,
            &page.title,
            &content,
            error.as_deref(),
            page.recovered,
        ));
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
    if let Some(block) = website_policy_block(context, &target.host.as_str()) {
        return Err(ToolError::handler(block.message()));
    }
    // The provider seam is checked before any resolution or dial: a missing
    // reader is a configuration refusal, not a network failure.
    let Some(reader_raw) = config
        .reader_endpoint
        .as_deref()
        .filter(|v| !v.trim().is_empty())
    else {
        return Err(ToolError::handler(
            "Jina reader endpoint is not configured. Set JINA_READER_URL to a reader endpoint and optionally JINA_API_KEY.",
        ));
    };
    // The reader dials the target, so gate the target itself in production
    // mode before asking any reader to fetch it.
    check_target_allowed(&target, config.ssrf_mode()).map_err(ToolError::handler)?;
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
        None,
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
    let cleaned = convert_base64_images_to_links(body_text.trim());
    let content = truncate_with_footer(
        config,
        context,
        &cleaned,
        &raw_url,
        effective_char_limit(arguments, context),
    );
    Ok(json!({"results": [document_entry(&raw_url, "", &content, None, None)]}))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_buckets_round_up() {
        assert_eq!(bucket_limit(1), 10);
        assert_eq!(bucket_limit(10), 10);
        assert_eq!(bucket_limit(11), 20);
        assert_eq!(bucket_limit(50), 50);
        assert_eq!(bucket_limit(51), 100);
        assert_eq!(bucket_limit(100), 100);
    }

    #[test]
    fn queries_normalize_case_and_whitespace() {
        assert_eq!(normalize_query("  Rust\t Web  "), "rust web");
    }

    #[test]
    fn ttl_defaults_and_clamps() {
        assert_eq!(ttl_from_web_section(None), Duration::from_secs(1200));
        assert_eq!(
            ttl_from_web_section(Some(&json!({"cache_ttl_minutes": 0}))),
            Duration::from_secs(60)
        );
        assert_eq!(
            ttl_from_web_section(Some(&json!({"cache_ttl_minutes": 5000}))),
            Duration::from_secs(1440 * 60)
        );
        assert_eq!(
            ttl_from_web_section(Some(&json!({"cache_ttl_minutes": "7.5"}))),
            Duration::from_secs(450)
        );
        assert_eq!(
            ttl_from_web_section(Some(&json!({"cache_ttl_minutes": "nonsense"}))),
            Duration::from_secs(1200)
        );
    }

    #[test]
    fn extract_cache_key_carries_format_and_provider() {
        let base = url_digest("https://example.test/a", "markdown", "direct");
        assert_eq!(base.len(), 16);
        assert_ne!(base, url_digest("https://example.test/a", "html", "direct"));
        assert_ne!(
            base,
            url_digest("https://example.test/a", "markdown", "other")
        );
    }

    #[test]
    fn base64_images_become_placeholders() {
        let markdown =
            "before ![chart](data:image/png;base64,AAAA) middle (data:image/jpeg;base64,BBBB) after";
        assert_eq!(
            convert_base64_images_to_links(markdown),
            "before [IMAGE: chart] middle [IMAGE] after"
        );
        assert_eq!(
            convert_base64_images_to_links("![x](data:image/webp;base64,CCCC)"),
            "[IMAGE: x]"
        );
        assert_eq!(
            convert_base64_images_to_links("data:image/gif;base64,R0lGODlh"),
            "[IMAGE]"
        );
        assert_eq!(
            convert_base64_images_to_links("shot ( data:image/png;base64,AAAA ) end"),
            "shot [IMAGE] end"
        );
        // Real image links are untouched.
        let real = "![pic](https://example.test/pic.png)";
        assert_eq!(convert_base64_images_to_links(real), real);
    }

    #[test]
    fn binary_payloads_are_named() {
        assert_eq!(
            binary_payload_kind("SQLite format 3\u{0}rest"),
            "SQLite database"
        );
        assert_eq!(
            binary_payload_kind("PK\u{3}\u{4}rest"),
            "ZIP archive (also docx/xlsx/jar/apk)"
        );
        assert_eq!(
            binary_payload_kind("\u{89}PNG\r\n\u{1a}\nrest"),
            "PNG image data"
        );
        assert_eq!(binary_payload_kind("plain text"), "");
    }

    #[test]
    fn thousands_separators_match_the_oracle_footer() {
        assert_eq!(format_thousands(0), "0");
        assert_eq!(format_thousands(999), "999");
        assert_eq!(format_thousands(1000), "1,000");
        assert_eq!(format_thousands(1234567), "1,234,567");
    }

    #[test]
    fn wayback_timestamps_are_extracted_from_the_final_url() {
        assert_eq!(
            extract_wayback_timestamp("https://web.archive.org/web/20240102030405/https://x/y"),
            Some("20240102030405".to_owned())
        );
        assert_eq!(
            extract_wayback_timestamp("https://web.archive.org/web/2/https://x/y"),
            None
        );
    }

    #[test]
    fn automatic_recovery_requires_a_block_status_or_a_strong_challenge_marker() {
        assert!(should_recover(403, b"blocked"));
        assert!(should_recover(429, b"slow down"));
        assert!(should_recover(451, b"unavailable for legal reasons"));
        assert!(should_recover(
            200,
            b"<html><head><title>Just a moment...</title></head></html>"
        ));
        assert!(should_recover(503, b"cf-challenge"));
        // A live page titled "Access denied" is not a WAF interstitial.
        assert!(!should_recover(
            200,
            b"<html><head><title>Access denied</title></head><body>article</body></html>"
        ));
        assert!(!should_recover(404, b"not found"));
    }

    #[test]
    fn cache_exempt_hosts_match_exact_wildcard_and_bare_suffixes() {
        assert!(host_matches_pattern("mysite.dev", "mysite.dev"));
        assert!(host_matches_pattern("preview.mysite.dev", "mysite.dev"));
        assert!(host_matches_pattern("preview.mysite.dev", "*.mysite.dev"));
        assert!(host_matches_pattern("PREVIEW.MYSITE.DEV", "mysite.dev"));
        assert!(!host_matches_pattern("notmysite.dev", "mysite.dev"));
        assert!(!host_matches_pattern("mysite.dev", ""));
    }

    #[test]
    fn local_dev_hosts_are_recognized() {
        for host in ["localhost", "api.localhost", "printer.local", "intranet"] {
            assert!(
                is_local_dev_host(&Host::Name(host.to_owned())),
                "{host} must be treated as local"
            );
        }
        assert!(!is_local_dev_host(&Host::Name("example.test".to_owned())));
        assert!(is_local_dev_host(&Host::V4(Ipv4Addr::new(127, 0, 0, 1))));
        assert!(is_local_dev_host(&Host::V4(Ipv4Addr::new(10, 1, 2, 3))));
        assert!(!is_local_dev_host(&Host::V4(Ipv4Addr::new(8, 8, 8, 8))));
    }
}
