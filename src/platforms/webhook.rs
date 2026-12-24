//! Webhook platform adapter (routes, signature families, filters, idempotency)
//! and the email platform adapter (sender authentication, allowlists, SMTP).
//!
//! Signature behavior mirrors upstream: GitHub/GitLab/Linear/Svix/Standard
//! Webhooks/generic V2 accepted; body-only V1 rejected; bad signatures answer
//! the same 404 as an unknown route. `INSECURE_NO_AUTH` is loopback-only and
//! is enforced both by [`WebhookAdapter::validate`] and at request time.

use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, OutboundMessage, PlatformAdapter,
    TurnRequest,
};
use base64::Engine as _;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const INSECURE_NO_AUTH: &str = "INSECURE_NO_AUTH";
const MAX_TEMPLATE_RAW_CHARS: usize = 4000;
const MAX_TEMPLATE_VALUE_CHARS: usize = 2000;
const REPLAY_WINDOW_SECS: i64 = 300;
const IDEMPOTENCY_TTL_SECS: u64 = 3600;
pub const LEDGER_FILENAME: &str = "webhook_replay_receipts.json";
pub const MAX_RECEIPTS: usize = 4096;
pub const DEFAULT_WINDOW_SECONDS: f64 = 30.0;
pub const DEFAULT_MAX_WAIT_SECONDS: f64 = 300.0;
pub const DEFAULT_MAX_EVENTS: usize = 20;
const MAX_EVENTS_CEILING: usize = 200;
static REPLAY_LOCK: Mutex<()> = Mutex::new(());
const DELIVERY_ID_HEADERS: [&str; 4] =
    ["X-GitHub-Delivery", "svix-id", "webhook-id", "X-Request-ID"];

fn usable_secret(secret: Option<&str>) -> Option<&str> {
    secret.filter(|value| !value.trim().is_empty())
}

pub fn is_loopback_host(host: Option<&str>) -> bool {
    let Some(host) = host else { return false };
    matches!(
        host.trim().to_ascii_lowercase().as_str(),
        "127.0.0.1" | "localhost" | "::1" | "ip6-localhost" | "ip6-loopback"
    )
}

fn header_get<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .filter(|value| !value.is_empty())
}

fn header_delivery_id(headers: &[(String, String)]) -> String {
    for name in DELIVERY_ID_HEADERS {
        if let Some(value) = header_get(headers, name) {
            return value.to_string();
        }
    }
    let mut bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut out = String::with_capacity(32);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn sha256_digest(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut out = String::with_capacity(71);
    out.push_str("sha256:");
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hex_hmac(secret: &str, data: &[u8]) -> String {
    let mac = hmac_sha256(secret.as_bytes(), data);
    let mut out = String::with_capacity(64);
    for byte in mac {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    for byte in key_block.iter().map(|byte| byte ^ 0x36) {
        inner.update([byte]);
    }
    inner.update(message);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    for byte in key_block.iter().map(|byte| byte ^ 0x5c) {
        outer.update([byte]);
    }
    outer.update(inner_digest);
    let result = outer.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

pub(crate) fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

/// Signature headers for the CLI's batch-control POST, mirroring the oracle's
/// `_test_signature_headers`: pinned provider routes sign like that provider,
/// and every other route gets a timestamp-bound V2 signature. `timestamp` is
/// Unix seconds; it is only used by the V2 scheme.
pub fn batch_control_headers(
    signature_pin: Option<&str>,
    secret: &str,
    body: &[u8],
    timestamp: i64,
) -> Vec<(String, String)> {
    let body_mac = hex_hmac(secret, body);
    match signature_pin {
        Some("github") => vec![
            (
                "X-Hub-Signature-256".to_string(),
                format!("sha256={body_mac}"),
            ),
            ("X-GitHub-Event".to_string(), "test".to_string()),
        ],
        Some("linear") => vec![("Linear-Signature".to_string(), body_mac)],
        Some("gitlab") => vec![
            ("X-Gitlab-Token".to_string(), secret.to_string()),
            ("X-Gitlab-Event".to_string(), "test".to_string()),
        ],
        _ => {
            let timestamp = timestamp.to_string();
            let mut signed = Vec::with_capacity(timestamp.len() + 1 + body.len());
            signed.extend_from_slice(timestamp.as_bytes());
            signed.push(b'.');
            signed.extend_from_slice(body);
            vec![
                (
                    "X-Webhook-Signature-V2".to_string(),
                    hex_hmac(secret, &signed),
                ),
                ("X-Webhook-Timestamp".to_string(), timestamp),
            ]
        }
    }
}

fn timestamp_fresh(raw: &str) -> bool {
    let Ok(timestamp) = raw.trim().parse::<i64>() else {
        return false;
    };
    (unix_now() - timestamp).abs() <= REPLAY_WINDOW_SECS
}

fn validate_svix_signature(
    body: &[u8],
    secret: &str,
    msg_id: &str,
    timestamp: &str,
    signature_header: &str,
) -> bool {
    if msg_id.is_empty() || timestamp.is_empty() || signature_header.is_empty() || secret.is_empty()
    {
        return false;
    }
    if !timestamp_fresh(timestamp) {
        return false;
    }
    let key: Vec<u8> = if let Some(encoded) = secret.strip_prefix("whsec_") {
        let Ok(decoded) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
            return false;
        };
        if decoded
            .iter()
            .all(|byte| matches!(byte, b'\0' | b' ' | b'\t' | b'\r' | b'\n' | 0x0b | 0x0c))
        {
            return false;
        }
        decoded
    } else {
        secret.as_bytes().to_vec()
    };
    let mut signed = Vec::with_capacity(msg_id.len() + timestamp.len() + body.len() + 2);
    signed.extend_from_slice(msg_id.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(timestamp.as_bytes());
    signed.push(b'.');
    signed.extend_from_slice(body);
    let expected = base64::engine::general_purpose::STANDARD.encode(hmac_sha256(&key, &signed));
    for candidate in signature_header.split_whitespace() {
        let Some((version, signature)) = candidate.split_once(',') else {
            continue;
        };
        if version == "v1" && constant_time_eq(signature.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }
    false
}

fn signature_pin_known(pin: Option<&str>) -> bool {
    matches!(
        pin,
        None | Some("generic") | Some("github") | Some("gitlab") | Some("linear")
    )
}

fn family_allowed(family: &str, pin: Option<&str>) -> bool {
    match pin {
        None => matches!(family, "v2" | "standard" | "github" | "gitlab" | "linear"),
        Some("generic") => matches!(family, "v2" | "standard"),
        Some("github") => family == "github",
        Some("gitlab") => matches!(family, "gitlab" | "standard"),
        Some("linear") => family == "linear",
        _ => false,
    }
}

/// Returns the authenticated signature family, or `None` on any failure.
pub fn verify_webhook_signature(
    headers: &[(String, String)],
    body: &[u8],
    secret: &str,
    pin: Option<&str>,
) -> Option<String> {
    if secret.is_empty() || !signature_pin_known(pin) {
        return None;
    }
    let svix = [
        header_get(headers, "svix-id").unwrap_or(""),
        header_get(headers, "svix-timestamp").unwrap_or(""),
        header_get(headers, "svix-signature").unwrap_or(""),
    ];
    let svix_values: [String; 3] = if !svix.iter().any(|value| !value.is_empty())
        && header_get(headers, "webhook-signature").is_some()
    {
        [
            header_get(headers, "webhook-id").unwrap_or("").to_string(),
            header_get(headers, "webhook-timestamp")
                .unwrap_or("")
                .to_string(),
            header_get(headers, "webhook-signature")
                .unwrap_or("")
                .to_string(),
        ]
    } else {
        [
            svix[0].to_string(),
            svix[1].to_string(),
            svix[2].to_string(),
        ]
    };
    let present = [
        ("standard", svix.iter().any(|value| !value.is_empty())),
        ("linear", header_get(headers, "linear-signature").is_some()),
        (
            "github",
            header_get(headers, "X-Hub-Signature-256").is_some(),
        ),
        ("gitlab", header_get(headers, "X-Gitlab-Token").is_some()),
        (
            "v2",
            header_get(headers, "X-Webhook-Signature-V2").is_some(),
        ),
        ("v1", header_get(headers, "X-Webhook-Signature").is_some()),
    ];
    let Some(family) = present
        .iter()
        .find(|(_, present)| *present)
        .map(|(name, _)| *name)
    else {
        return None;
    };
    if family == "v1" || !family_allowed(family, pin) {
        return None;
    }
    let valid = match family {
        "standard" => validate_svix_signature(
            body,
            secret,
            &svix_values[0],
            &svix_values[1],
            &svix_values[2],
        ),
        "linear" => constant_time_eq(
            header_get(headers, "linear-signature")
                .unwrap_or("")
                .as_bytes(),
            hex_hmac(secret, body).as_bytes(),
        ),
        "github" => constant_time_eq(
            header_get(headers, "X-Hub-Signature-256")
                .unwrap_or("")
                .as_bytes(),
            format!("sha256={}", hex_hmac(secret, body)).as_bytes(),
        ),
        "gitlab" => constant_time_eq(
            header_get(headers, "X-Gitlab-Token")
                .unwrap_or("")
                .as_bytes(),
            secret.as_bytes(),
        ),
        "v2" => {
            let Some(timestamp) = header_get(headers, "X-Webhook-Timestamp") else {
                return None;
            };
            if !timestamp_fresh(timestamp) {
                return None;
            }
            let mut signed = Vec::with_capacity(timestamp.len() + 1 + body.len());
            signed.extend_from_slice(timestamp.as_bytes());
            signed.push(b'.');
            signed.extend_from_slice(body);
            constant_time_eq(
                header_get(headers, "X-Webhook-Signature-V2")
                    .unwrap_or("")
                    .as_bytes(),
                hex_hmac(secret, &signed).as_bytes(),
            )
        }
        _ => false,
    };
    valid.then(|| family.to_string())
}

fn delivery_id_for(family: Option<&str>, headers: &[(String, String)], body: &[u8]) -> String {
    match family {
        Some("standard") => header_get(headers, "svix-id")
            .or_else(|| header_get(headers, "webhook-id"))
            .map(str::to_string)
            .unwrap_or_else(|| header_delivery_id(headers)),
        Some("v2") => {
            let timestamp = header_get(headers, "X-Webhook-Timestamp").unwrap_or("");
            let mut signed = Vec::with_capacity(timestamp.len() + 1 + body.len());
            signed.extend_from_slice(timestamp.as_bytes());
            signed.push(b'.');
            signed.extend_from_slice(body);
            sha256_digest(&signed)
        }
        Some("github") | Some("linear") | Some("gitlab") => sha256_digest(body),
        _ => header_delivery_id(headers),
    }
}

fn parse_body(raw: &[u8]) -> Option<Value> {
    if let Ok(value) = serde_json::from_slice::<Value>(raw) {
        return Some(value);
    }
    let text = std::str::from_utf8(raw).ok()?;
    let mut object = Map::new();
    for pair in text.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(key)?;
        let value = percent_decode(value)?;
        if value.is_empty() {
            continue;
        }
        object.insert(key, Value::String(value));
    }
    Some(Value::Object(object))
}

fn percent_decode(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' => {
                if index + 2 >= bytes.len() {
                    return None;
                }
                let high = (bytes[index + 1] as char).to_digit(16)?;
                let low = (bytes[index + 2] as char).to_digit(16)?;
                out.push((high * 16 + low) as u8);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

// ---------------------------------------------------------------------------
// Declarative filters (including a tiny regex subset: literals, ., ^, $, *,
// +, ?, [], groups, alternation, escapes, {m,n}).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum RegexAtom {
    Start,
    End,
    Any,
    Literal(char),
    Class {
        negated: bool,
        items: Vec<(char, char)>,
    },
    Group(RegexAlt),
}

#[derive(Clone, Debug)]
struct RegexTok {
    atom: RegexAtom,
    min: usize,
    max: Option<usize>,
}

type RegexSeq = Vec<RegexTok>;
type RegexAlt = Vec<RegexSeq>;

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
}

impl RegexParser {
    fn parse(src: &str) -> Result<RegexAlt, ()> {
        let mut parser = Self {
            chars: src.chars().collect(),
            pos: 0,
        };
        let alt = parser.parse_alt(false)?;
        if parser.pos != parser.chars.len() {
            return Err(());
        }
        Ok(alt)
    }

    fn parse_alt(&mut self, in_group: bool) -> Result<RegexAlt, ()> {
        let mut alternatives = Vec::new();
        loop {
            alternatives.push(self.parse_seq()?);
            if self.peek() == Some('|') {
                self.pos += 1;
                continue;
            }
            if in_group {
                if self.peek() != Some(')') {
                    return Err(());
                }
                self.pos += 1;
            } else if self.peek() == Some(')') {
                return Err(());
            }
            break;
        }
        Ok(alternatives)
    }

    fn parse_seq(&mut self) -> Result<RegexSeq, ()> {
        let mut seq = Vec::new();
        while let Some(ch) = self.peek() {
            if ch == '|' || ch == ')' {
                break;
            }
            let atom = self.parse_atom()?;
            let (min, max) = self.parse_quantifier()?;
            seq.push(RegexTok { atom, min, max });
        }
        Ok(seq)
    }

    fn parse_atom(&mut self) -> Result<RegexAtom, ()> {
        let ch = self.next().ok_or(())?;
        match ch {
            '^' => Ok(RegexAtom::Start),
            '$' => Ok(RegexAtom::End),
            '.' => Ok(RegexAtom::Any),
            '(' => {
                if self.peek() == Some('?') {
                    self.pos += 1;
                    if self.peek() == Some(':') {
                        self.pos += 1;
                    } else {
                        return Err(());
                    }
                }
                let inner = self.parse_alt(true)?;
                Ok(RegexAtom::Group(inner))
            }
            '[' => self.parse_class(),
            '\\' => {
                let escaped = self.next().ok_or(())?;
                Ok(match escaped {
                    'd' | 'D' | 'w' | 'W' | 's' | 'S' => RegexAtom::Class {
                        negated: escaped.is_uppercase(),
                        items: match escaped.to_ascii_lowercase() {
                            'd' => vec![('0', '9')],
                            'w' => vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')],
                            _ => vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')],
                        },
                    },
                    other => RegexAtom::Literal(other),
                })
            }
            '*' | '+' | '?' | '{' => Err(()),
            other => Ok(RegexAtom::Literal(other)),
        }
    }

    fn parse_class(&mut self) -> Result<RegexAtom, ()> {
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            let ch = self.next().ok_or(())?;
            if ch == ']' && !first {
                break;
            }
            first = false;
            let ch = if ch == '\\' {
                let escaped = self.next().ok_or(())?;
                match escaped {
                    'd' => {
                        items.push(('0', '9'));
                        continue;
                    }
                    'w' => {
                        items.extend([('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')]);
                        continue;
                    }
                    's' => {
                        items.extend([(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')]);
                        continue;
                    }
                    other => other,
                }
            } else {
                ch
            };
            if self.peek() == Some('-') {
                if self
                    .chars
                    .get(self.pos + 1)
                    .copied()
                    .is_some_and(|c| c != ']')
                {
                    self.pos += 1;
                    let end = self.next().ok_or(())?;
                    let end = if end == '\\' {
                        self.next().ok_or(())?
                    } else {
                        end
                    };
                    items.push((ch, end));
                    continue;
                }
            }
            items.push((ch, ch));
        }
        Ok(RegexAtom::Class { negated, items })
    }

    fn parse_quantifier(&mut self) -> Result<(usize, Option<usize>), ()> {
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                Ok((0, None))
            }
            Some('+') => {
                self.pos += 1;
                Ok((1, None))
            }
            Some('?') => {
                self.pos += 1;
                Ok((0, Some(1)))
            }
            Some('{') => {
                let start = self.pos;
                self.pos += 1;
                let mut min_text = String::new();
                while let Some(ch) = self.peek() {
                    if ch.is_ascii_digit() {
                        min_text.push(ch);
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
                if min_text.is_empty() {
                    self.pos = start;
                    return Ok((1, Some(1)));
                }
                let min = min_text.parse().map_err(|_| ())?;
                let max = match self.peek() {
                    Some('}') => {
                        self.pos += 1;
                        Some(min)
                    }
                    Some(',') => {
                        self.pos += 1;
                        let mut max_text = String::new();
                        while let Some(ch) = self.peek() {
                            if ch.is_ascii_digit() {
                                max_text.push(ch);
                                self.pos += 1;
                            } else {
                                break;
                            }
                        }
                        if self.peek() != Some('}') {
                            return Err(());
                        }
                        self.pos += 1;
                        if max_text.is_empty() {
                            None
                        } else {
                            Some(max_text.parse().map_err(|_| ())?)
                        }
                    }
                    _ => return Err(()),
                };
                Ok((min, max))
            }
            _ => Ok((1, Some(1))),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }
}

fn regex_atom_positions(
    atom: &RegexAtom,
    chars: &[char],
    positions: &HashSet<usize>,
) -> HashSet<usize> {
    let mut next = HashSet::new();
    for &pos in positions {
        match atom {
            RegexAtom::Start => {
                if pos == 0 {
                    next.insert(pos);
                }
            }
            RegexAtom::End => {
                if pos == chars.len() {
                    next.insert(pos);
                }
            }
            RegexAtom::Literal(expected) => {
                if chars.get(pos) == Some(expected) {
                    next.insert(pos + 1);
                }
            }
            RegexAtom::Any => {
                if pos < chars.len() && chars[pos] != '\n' {
                    next.insert(pos + 1);
                }
            }
            RegexAtom::Class { negated, items } => {
                if let Some(&ch) = chars.get(pos) {
                    let matched = items.iter().any(|(start, end)| ch >= *start && ch <= *end);
                    if matched != *negated {
                        next.insert(pos + 1);
                    }
                }
            }
            RegexAtom::Group(alt) => {
                for end in regex_alt_matches(alt, chars, pos) {
                    next.insert(end);
                }
            }
        }
    }
    next
}

fn regex_seq_matches(seq: &RegexSeq, chars: &[char], start: usize) -> HashSet<usize> {
    let mut current = HashSet::new();
    current.insert(start);
    for token in seq {
        let mut reachable = HashSet::new();
        let mut layer = current.clone();
        let mut count = 0usize;
        loop {
            if count >= token.min {
                reachable.extend(layer.iter().copied());
            }
            if let Some(max) = token.max {
                if count >= max {
                    break;
                }
            } else if count > chars.len() {
                break;
            }
            let next = regex_atom_positions(&token.atom, chars, &layer);
            if next.is_empty() {
                break;
            }
            count += 1;
            if count > token.min && next == layer && count > chars.len() + 2 {
                break;
            }
            layer = next;
            if layer.is_empty() {
                break;
            }
            if token.max.is_none() && count > chars.len() + 1 {
                break;
            }
        }
        current = reachable;
        if current.is_empty() {
            break;
        }
    }
    current
}

fn regex_alt_matches(alt: &RegexAlt, chars: &[char], start: usize) -> HashSet<usize> {
    let mut out = HashSet::new();
    for seq in alt {
        out.extend(regex_seq_matches(seq, chars, start));
    }
    out
}

pub fn regex_is_match(pattern: &str, text: &str) -> bool {
    let Ok(alt) = RegexParser::parse(pattern) else {
        return false;
    };
    let chars: Vec<char> = text.chars().collect();
    for start in 0..=chars.len() {
        if !regex_alt_matches(&alt, &chars, start).is_empty() {
            return true;
        }
    }
    false
}

fn python_str(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(text) => text.clone(),
        other => canonical_json(other),
    }
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<_> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| format!("{}: {}", json!(key), canonical_json(&map[key])))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(", "))
        }
        other => match other {
            Value::Null => "null".into(),
            Value::Bool(value) => {
                if *value {
                    "true".into()
                } else {
                    "false".into()
                }
            }
            _ => other.to_string(),
        },
    }
}

fn stringify_filter_value(value: Option<&Value>) -> String {
    match value {
        None => String::new(),
        Some(value) => python_str(value),
    }
}

fn op_contains(value: Option<&Value>, needle: &Value) -> bool {
    let Some(value) = value else { return false };
    match value {
        Value::Array(items) => items.iter().any(|item| item == needle),
        Value::Object(map) => needle
            .as_str()
            .map(|key| map.contains_key(key))
            .unwrap_or(false),
        _ => stringify_filter_value(Some(value)).contains(&python_str(needle)),
    }
}

fn load_filter_file_values(path_value: &Value) -> Vec<Value> {
    let Some(path) = path_value.as_str().map(str::trim).filter(|p| !p.is_empty()) else {
        return Vec::new();
    };
    let expanded = if let Some(rest) = path.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => path.to_string(),
        }
    } else {
        path.to_string()
    };
    let Ok(raw) = std::fs::read_to_string(&expanded) else {
        return Vec::new();
    };
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    if let Ok(Value::Array(items)) = serde_json::from_str::<Value>(raw) {
        return items;
    }
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) {
        return map.keys().cloned().map(Value::String).collect();
    }
    if serde_json::from_str::<Value>(raw).is_ok() {
        if let Ok(value) = serde_json::from_str::<Value>(raw) {
            return vec![value];
        }
    }
    raw.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| Value::String(line.to_string()))
        .collect()
}

#[derive(Clone)]
enum FilterValue {
    Missing,
    Present(Value),
}

fn resolve_filter_field(
    field: &Value,
    payload: &Value,
    event_type: &str,
    headers: &[(String, String)],
) -> FilterValue {
    let Some(field) = field.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return FilterValue::Missing;
    };
    let parts: Vec<&str> = field.split('.').filter(|part| !part.is_empty()).collect();
    let Some((first, rest)) = parts.split_first() else {
        return FilterValue::Missing;
    };
    let context_value = |name: &str| -> Option<Value> {
        match name {
            "payload" => Some(
                payload
                    .get("payload")
                    .cloned()
                    .unwrap_or_else(|| payload.clone()),
            ),
            "event" | "event_type" => Some(Value::String(event_type.to_string())),
            "headers" => {
                let mut map = Map::new();
                for (key, value) in headers {
                    map.insert(key.to_ascii_lowercase(), Value::String(value.clone()));
                }
                Some(Value::Object(map))
            }
            _ => None,
        }
    };
    let mut value = match context_value(first) {
        Some(value) => value,
        None => match payload {
            Value::Object(map) => match map.get(*first) {
                Some(value) => value.clone(),
                None => return FilterValue::Missing,
            },
            _ => return FilterValue::Missing,
        },
    };
    for part in rest {
        match step_filter_value(value, part) {
            FilterValue::Present(next) => value = next,
            FilterValue::Missing => return FilterValue::Missing,
        }
    }
    FilterValue::Present(value)
}

fn step_filter_value(value: Value, part: &str) -> FilterValue {
    match value {
        Value::Object(map) => match map.get(part) {
            Some(value) => FilterValue::Present(value.clone()),
            None => FilterValue::Missing,
        },
        Value::Array(items) => {
            if let Ok(index) = part.parse::<usize>() {
                if let Some(value) = items.get(index) {
                    return FilterValue::Present(value.clone());
                }
            }
            FilterValue::Missing
        }
        _ => FilterValue::Missing,
    }
}

fn filter_matches(
    spec: &Value,
    payload: &Value,
    event_type: &str,
    headers: &[(String, String)],
) -> bool {
    let Some(object) = spec.as_object() else {
        return false;
    };
    for (key, combine_all) in [("all", true), ("any", false)] {
        if let Some(items) = object.get(key) {
            let Some(items) = items.as_array() else {
                return false;
            };
            return if combine_all {
                items
                    .iter()
                    .all(|item| filter_matches(item, payload, event_type, headers))
            } else {
                items
                    .iter()
                    .any(|item| filter_matches(item, payload, event_type, headers))
            };
        }
    }
    if let Some(inner) = object.get("not") {
        return !filter_matches(inner, payload, event_type, headers);
    }
    let resolved = resolve_filter_field(
        object.get("field").unwrap_or(&Value::Null),
        payload,
        event_type,
        headers,
    );
    let value = match &resolved {
        FilterValue::Present(value) => Some(value),
        FilterValue::Missing => None,
    };
    if !object.contains_key("exists")
        && object.get("missing").and_then(Value::as_bool) == Some(true)
    {
        return matches!(resolved, FilterValue::Missing);
    }
    if let Some(arg) = object.get("exists") {
        let truthy = match arg {
            Value::Bool(value) => *value,
            Value::Null => false,
            Value::Number(number) => number.as_f64().unwrap_or(0.0) != 0.0,
            Value::String(text) => !text.is_empty(),
            _ => true,
        };
        return value.is_some() == truthy;
    }
    if let Some(arg) = object.get("equals") {
        return value.is_some_and(|value| value == arg);
    }
    if let Some(arg) = object.get("not_equals") {
        return value.map(|value| value != arg).unwrap_or(true);
    }
    if let Some(arg) = object.get("contains") {
        return op_contains(value, arg);
    }
    if let Some(arg) = object.get("in") {
        return value.is_some_and(|value| {
            arg.as_array()
                .is_some_and(|items| items.iter().any(|item| item == value))
        });
    }
    if let Some(arg) = object.get("in_file") {
        let values = load_filter_file_values(arg);
        return value.is_some_and(|value| values.iter().any(|item| item == value));
    }
    if let Some(arg) = object.get("regex") {
        let Some(value) = value else { return false };
        let pattern = python_str(arg);
        return regex_is_match(&pattern, &stringify_filter_value(Some(value)));
    }
    false
}

fn route_filters_match(
    filters: Option<&Value>,
    payload: &Value,
    event_type: &str,
    headers: &[(String, String)],
) -> bool {
    let Some(filters) = filters else { return true };
    if filters.is_null() {
        return true;
    }
    if let Some(items) = filters.as_array() {
        return items
            .iter()
            .all(|spec| filter_matches(spec, payload, event_type, headers));
    }
    if filters.is_object() {
        return filter_matches(filters, payload, event_type, headers);
    }
    false
}

// ---------------------------------------------------------------------------
// Restart-safe replay receipts (oracle: gateway/platforms/webhook_replay.py)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ReplayReceipt {
    pub fresh: bool,
    pub at: f64,
}

fn replay_key(route: &str, delivery_id: &str) -> String {
    format!("{}:{route}:{delivery_id}", route.chars().count())
}

fn replay_ledger_path(home: &Path) -> PathBuf {
    home.join(LEDGER_FILENAME)
}

fn read_replay_ledger(path: &Path) -> Result<HashMap<String, f64>, String> {
    let raw = match std::fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(_) => {
            return Err(format!(
                "replay receipt ledger {} is unreadable",
                path.display()
            ))
        }
    };
    let raw = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    let value: Value = serde_json::from_str(raw)
        .map_err(|_| format!("replay receipt ledger {} is unreadable", path.display()))?;
    let Value::Object(object) = value else {
        return Err(format!(
            "replay receipt ledger {} is not a JSON object",
            path.display()
        ));
    };
    let mut receipts = HashMap::with_capacity(object.len());
    for (key, value) in object {
        if !key.is_empty() && !matches!(value, Value::Number(_)) {
            return Err(format!(
                "replay receipt ledger {} has non-numeric timestamp",
                path.display()
            ));
        }
        let Some(number) = value.as_f64() else {
            return Err(format!(
                "replay receipt ledger {} has non-numeric timestamp",
                path.display()
            ));
        };
        if !number.is_finite() {
            return Err(format!(
                "replay receipt ledger {} has non-finite timestamp",
                path.display()
            ));
        }
        receipts.insert(key, number);
    }
    Ok(receipts)
}

fn write_replay_ledger(path: &Path, receipts: &HashMap<String, f64>) -> Result<(), String> {
    let Some(parent) = path.parent() else {
        return Err(format!(
            "replay receipt ledger {} is unreadable",
            path.display()
        ));
    };
    std::fs::create_dir_all(parent)
        .map_err(|_| format!("replay receipt ledger {} is unreadable", path.display()))?;
    let sorted: serde_json::Map<String, Value> = receipts
        .iter()
        .map(|(key, value)| (key.clone(), json!(value)))
        .collect();
    let serialized = serde_json::to_vec(&Value::Object(sorted))
        .map_err(|_| format!("replay receipt ledger {} is unreadable", path.display()))?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let temp = parent.join(format!(
        ".{LEDGER_FILENAME}.{}.{nanos}.tmp",
        std::process::id()
    ));
    std::fs::write(&temp, serialized).map_err(|_| {
        let _ = std::fs::remove_file(&temp);
        format!("replay receipt ledger {} is unreadable", path.display())
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&temp, path).map_err(|_| {
        let _ = std::fs::remove_file(&temp);
        format!("replay receipt ledger {} is unreadable", path.display())
    })
}

/// Record a replay receipt unless a fresh one already exists for `(route, delivery_id)`.
pub fn claim_replay_receipt(
    home: &Path,
    route: &str,
    delivery_id: &str,
    now: f64,
    ttl: f64,
) -> Result<ReplayReceipt, String> {
    let path = replay_ledger_path(home);
    let key = replay_key(route, delivery_id);
    let _guard = REPLAY_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut receipts: HashMap<String, f64> = read_replay_ledger(&path)?
        .into_iter()
        .filter(|(_, at)| now - at < ttl)
        .collect();
    if let Some(at) = receipts.get(&key).copied() {
        return Ok(ReplayReceipt { fresh: false, at });
    }
    receipts.insert(key, now);
    if receipts.len() > MAX_RECEIPTS {
        let mut ordered: Vec<(String, f64)> = receipts.into_iter().collect();
        ordered.sort_by(|left, right| {
            left.1
                .partial_cmp(&right.1)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        let keep = ordered.len() - MAX_RECEIPTS;
        receipts = ordered.into_iter().skip(keep).collect();
    }
    write_replay_ledger(&path, &receipts)?;
    Ok(ReplayReceipt {
        fresh: true,
        at: now,
    })
}

/// Forget receipts whose effect never started, so a resend is processed.
pub fn release_replay_receipts(
    home: &Path,
    route: &str,
    delivery_ids: &[String],
) -> Result<(), String> {
    let path = replay_ledger_path(home);
    let _guard = REPLAY_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let mut receipts = read_replay_ledger(&path)?;
    let mut dropped = false;
    for delivery_id in delivery_ids {
        if receipts.remove(&replay_key(route, delivery_id)).is_some() {
            dropped = true;
        }
    }
    if dropped {
        write_replay_ledger(&path, &receipts)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Batched cron_job events (oracle: gateway/platforms/webhook_batch.py)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedEvent {
    pub delivery_id: String,
    pub route_name: String,
    pub event_type: String,
    pub prompt: String,
}

type BatchKey = (String, String);

#[derive(Clone, Debug)]
struct PendingBatch {
    first_at: f64,
    events: Vec<QueuedEvent>,
    due_at: f64,
    ready: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchState {
    pub pending: usize,
    pub delivery_ids: Vec<String>,
    pub running: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AddOutcome {
    pub state: BatchState,
    pub queued: bool,
    pub full: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FlushOutcome {
    pub state: BatchState,
    pub flushed: usize,
    pub started: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadyBatch {
    pub profile: String,
    pub job_ref: String,
    pub events: Vec<QueuedEvent>,
}

impl ReadyBatch {
    pub fn key(&self) -> (String, String) {
        (self.profile.clone(), self.job_ref.clone())
    }
}

fn json_number(value: Option<&Value>, default: f64) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(default)
}

fn batch_settings(batch: &Value) -> (f64, f64, usize) {
    let window = json_number(batch.get("window_seconds"), DEFAULT_WINDOW_SECONDS);
    let max_wait = json_number(batch.get("max_wait_seconds"), DEFAULT_MAX_WAIT_SECONDS);
    let max_events = batch
        .get("max_events")
        .and_then(Value::as_u64)
        .map(|value| value as usize)
        .unwrap_or(DEFAULT_MAX_EVENTS);
    (window, max_wait, max_events)
}

/// Startup validation of a route's `batch` block; `cron_job` routes only.
pub fn validate_batch_config(route: &WebhookRoute) -> Result<(), String> {
    let Some(batch) = route.batch.as_ref() else {
        return Ok(());
    };
    if batch.is_null() {
        return Ok(());
    }
    let Some(batch) = batch.as_object() else {
        return Err(format!(
            "[webhook] Route '{}' batch must be a mapping (window_seconds, max_wait_seconds, max_events).",
            route.name
        ));
    };
    let has_cron_job = route.cron_job.as_ref().is_some_and(value_truthy);
    if !has_cron_job {
        return Err(format!(
            "[webhook] Route '{}' sets batch without cron_job. Batching queues events for one cron job run; agent routes use coalesce instead.",
            route.name
        ));
    }
    for name in ["window_seconds", "max_wait_seconds"] {
        if let Some(value) = batch.get(name) {
            if value.is_null() {
                continue;
            }
            let valid = matches!(value, Value::Number(number) if number.as_f64().is_some_and(|v| v.is_finite() && v > 0.0));
            if !valid {
                return Err(format!(
                    "[webhook] Route '{}' batch.{name} must be a positive number, got {}.",
                    route.name,
                    python_repr(value)
                ));
            }
        }
    }
    if let Some(value) = batch.get("max_events") {
        if !value.is_null() {
            let valid = matches!(value, Value::Number(number) if number.as_i64().is_some_and(|v| (1..=MAX_EVENTS_CEILING as i64).contains(&v)));
            if !valid {
                return Err(format!(
                    "[webhook] Route '{}' batch.max_events must be an integer from 1 to {MAX_EVENTS_CEILING}, got {}.",
                    route.name,
                    python_repr(value)
                ));
            }
        }
    }
    Ok(())
}

fn python_repr(value: &Value) -> String {
    match value {
        Value::String(text) => format!(
            "'{}'",
            text.replace('\\', "\\\\")
                .replace('\'', "\\'")
                .replace('\n', "\\n")
                .replace('\r', "\\r")
                .replace('\t', "\\t")
        ),
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        other => python_str(other),
    }
}

/// One queue per routed profile (`""` = the gateway's own) and job reference.
pub fn batch_key(profile: Option<&str>, job_ref: &str) -> (String, String) {
    (profile.unwrap_or("").to_string(), job_ref.to_string())
}

pub fn batch_context(events: &[QueuedEvent]) -> String {
    if events.len() == 1 {
        let event = &events[0];
        return format!(
            "This run was triggered by webhook event '{}' on route '{}' (not the schedule).\n\n{}",
            event.event_type, event.route_name, event.prompt
        );
    }
    let mut parts = vec![format!(
        "This run was triggered by {} webhook events (not the schedule), queued together for one run. Handle every one of them.",
        events.len()
    )];
    for (index, event) in events.iter().enumerate() {
        parts.push(format!(
            "### Event {} of {}: '{}' on route '{}' (delivery {})\n{}",
            index + 1,
            events.len(),
            event.event_type,
            event.route_name,
            event.delivery_id,
            event.prompt
        ));
    }
    parts.join("\n\n")
}

struct CronEventBatcher {
    clock: Box<dyn Fn() -> f64 + Send + Sync>,
    pending: HashMap<BatchKey, PendingBatch>,
    order: Vec<BatchKey>,
    running: HashSet<BatchKey>,
    ready_runs: VecDeque<(BatchKey, Vec<QueuedEvent>)>,
}

impl CronEventBatcher {
    fn new(clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        Self {
            clock: Box::new(clock),
            pending: HashMap::new(),
            order: Vec::new(),
            running: HashSet::new(),
            ready_runs: VecDeque::new(),
        }
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    fn status(&self, key: &BatchKey) -> BatchState {
        let batch = self.pending.get(key);
        BatchState {
            pending: batch.map_or(0, |batch| batch.events.len()),
            delivery_ids: batch
                .map(|batch| {
                    batch
                        .events
                        .iter()
                        .map(|event| event.delivery_id.clone())
                        .collect()
                })
                .unwrap_or_default(),
            running: self.running.contains(key),
        }
    }

    fn add(&mut self, key: BatchKey, event: QueuedEvent, settings: &Value) -> AddOutcome {
        let now = self.now();
        let (window, max_wait, max_events) = batch_settings(settings);
        if !self.pending.contains_key(&key) {
            self.pending.insert(
                key.clone(),
                PendingBatch {
                    first_at: now,
                    events: Vec::new(),
                    due_at: now + window,
                    ready: false,
                },
            );
            self.order.push(key.clone());
        }
        if self.pending.get(&key).is_some_and(|batch| {
            batch.events.iter().any(|held| {
                (held.route_name.as_str(), held.delivery_id.as_str())
                    == (event.route_name.as_str(), event.delivery_id.as_str())
            })
        }) {
            return AddOutcome {
                state: self.status(&key),
                queued: false,
                full: false,
            };
        }
        if self
            .pending
            .get(&key)
            .is_some_and(|batch| batch.events.len() >= max_events)
        {
            return AddOutcome {
                state: self.status(&key),
                queued: false,
                full: true,
            };
        }
        let should_settle = {
            let batch = self.pending.get_mut(&key).expect("pending batch exists");
            batch.events.push(event);
            if batch.events.len() >= max_events {
                true
            } else {
                let delay = window.min((batch.first_at + max_wait - now).max(0.0));
                if !batch.ready {
                    batch.due_at = now + delay;
                }
                false
            }
        };
        if should_settle {
            self.settle(&key);
        }
        AddOutcome {
            state: self.status(&key),
            queued: true,
            full: false,
        }
    }

    fn flush(&mut self, key: &BatchKey) -> FlushOutcome {
        let Some(batch) = self.pending.get(key).cloned() else {
            return FlushOutcome {
                state: self.status(key),
                flushed: 0,
                started: false,
            };
        };
        let count = batch.events.len();
        self.settle(key);
        FlushOutcome {
            state: self.status(key),
            flushed: count,
            started: !self.pending.contains_key(key),
        }
    }

    fn settle(&mut self, key: &BatchKey) {
        if !self.pending.contains_key(key) {
            return;
        }
        if self.running.contains(key) {
            if let Some(batch) = self.pending.get_mut(key) {
                batch.ready = true;
            }
            return;
        }
        let Some(batch) = self.pending.remove(key) else {
            return;
        };
        self.order.retain(|queued| queued != key);
        self.ready_runs.push_back((key.clone(), batch.events));
        self.running.insert(key.clone());
    }

    fn flush_due(&mut self) {
        let now = self.now();
        let due: Vec<BatchKey> = self
            .order
            .iter()
            .filter(|key| {
                self.pending
                    .get(*key)
                    .is_some_and(|batch| !batch.ready && batch.due_at <= now)
            })
            .cloned()
            .collect();
        for key in due {
            self.settle(&key);
        }
    }

    fn take_ready_run(&mut self) -> Option<ReadyBatch> {
        let (key, events) = self.ready_runs.pop_front()?;
        Some(ReadyBatch {
            profile: key.0,
            job_ref: key.1,
            events,
        })
    }

    fn finish_run(&mut self, key: &BatchKey) {
        self.running.remove(key);
        if self.pending.get(key).is_some_and(|batch| batch.ready) {
            self.settle(key);
        }
    }
}

// ---------------------------------------------------------------------------
// Routes and the webhook adapter
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct WebhookRoute {
    pub name: String,
    pub secret: Option<String>,
    pub enabled: bool,
    pub prompt: String,
    pub events: Vec<String>,
    pub filters: Option<Value>,
    pub signature: Option<String>,
    pub deliver: String,
    pub deliver_only: bool,
    pub cron_job: Option<Value>,
    pub batch: Option<Value>,
    pub profile: String,
}

impl WebhookRoute {
    pub fn new(name: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            secret: None,
            enabled: true,
            prompt: prompt.into(),
            events: Vec::new(),
            filters: None,
            signature: None,
            deliver: "log".into(),
            deliver_only: false,
            cron_job: None,
            batch: None,
            profile: "default".into(),
        }
    }

    pub fn with_secret(mut self, secret: impl Into<String>) -> Self {
        self.secret = Some(secret.into());
        self
    }

    pub fn with_signature(mut self, signature: impl Into<String>) -> Self {
        self.signature = Some(signature.into());
        self
    }

    pub fn with_events(mut self, events: &[&str]) -> Self {
        self.events = events.iter().map(|event| (*event).to_string()).collect();
        self
    }

    pub fn with_filters(mut self, filters: Value) -> Self {
        self.filters = Some(filters);
        self
    }

    pub fn with_deliver(mut self, deliver: impl Into<String>) -> Self {
        self.deliver = deliver.into();
        self
    }

    pub fn with_deliver_only(mut self, deliver_only: bool) -> Self {
        self.deliver_only = deliver_only;
        self
    }

    pub fn with_cron_job(mut self, cron_job: impl Into<Value>) -> Self {
        self.cron_job = Some(cron_job.into());
        self
    }

    pub fn with_batch(mut self, batch: Value) -> Self {
        self.batch = Some(batch);
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_profile(mut self, profile: impl Into<String>) -> Self {
        self.profile = profile.into();
        self
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WebhookResponse {
    pub status: u16,
    pub body: Value,
    pub turn: Option<TurnRequest>,
}

impl WebhookResponse {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status,
            body,
            turn: None,
        }
    }
}

pub struct WebhookAdapter {
    config: AdapterConfig,
    routes: HashMap<String, WebhookRoute>,
    host: Option<String>,
    global_secret: Option<String>,
    rate_limit: usize,
    max_body_bytes: usize,
    rate_hits: HashMap<String, VecDeque<Instant>>,
    seen: HashMap<(String, String, String), f64>,
    order: VecDeque<((String, String, String), f64)>,
    replay_base_dir: Option<PathBuf>,
    batcher: CronEventBatcher,
}

impl WebhookAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        let global_secret = {
            let token = config.bot_token.expose();
            if token.is_empty() {
                None
            } else {
                Some(token.to_string())
            }
        };
        Self {
            config,
            routes: HashMap::new(),
            host: None,
            global_secret,
            rate_limit: 30,
            max_body_bytes: 1_048_576,
            rate_hits: HashMap::new(),
            seen: HashMap::new(),
            order: VecDeque::new(),
            replay_base_dir: None,
            batcher: CronEventBatcher::new(now_seconds),
        }
    }

    /// Enable restart-safe replay receipts for non-durable routes under `home` (the
    /// default profile's Hermes home; other routes use `home/<profile>`).
    pub fn with_replay_dir(mut self, home: impl Into<PathBuf>) -> Self {
        self.replay_base_dir = Some(home.into());
        self
    }

    pub fn with_clock(mut self, clock: impl Fn() -> f64 + Send + Sync + 'static) -> Self {
        self.batcher = CronEventBatcher::new(clock);
        self
    }

    pub fn with_host(mut self, host: impl Into<String>) -> Self {
        self.host = Some(host.into());
        self
    }

    pub fn with_global_secret(mut self, secret: impl Into<String>) -> Self {
        self.global_secret = Some(secret.into());
        self
    }

    pub fn with_rate_limit(mut self, limit: usize) -> Self {
        self.rate_limit = limit.max(1);
        self
    }

    pub fn with_max_body_bytes(mut self, limit: usize) -> Self {
        self.max_body_bytes = limit;
        self
    }

    pub fn add_route(&mut self, route: WebhookRoute) -> &mut Self {
        self.routes.insert(route.name.clone(), route);
        self
    }

    pub fn route(&self, name: &str) -> Option<&WebhookRoute> {
        self.routes.get(name)
    }

    pub fn validate(&self) -> Result<(), String> {
        for route in self.routes.values() {
            let secret = route
                .secret
                .as_deref()
                .or(self.global_secret.as_deref())
                .filter(|value| !value.trim().is_empty());
            if secret.is_none() {
                return Err(format!("Route '{}' is missing an HMAC secret", route.name));
            }
            if secret == Some(INSECURE_NO_AUTH) && !is_loopback_host(self.host.as_deref()) {
                return Err(format!(
                    "Route '{}' uses INSECURE_NO_AUTH on a non-loopback host",
                    route.name
                ));
            }
            if route
                .signature
                .as_deref()
                .is_some_and(|pin| !signature_pin_known(Some(pin)))
            {
                return Err(format!(
                    "Route '{}' has an invalid signature pin",
                    route.name
                ));
            }
            if route.deliver_only {
                if route.deliver.trim().is_empty() || route.deliver == "log" {
                    return Err(format!(
                        "Route '{}' deliver_only requires a delivery target other than log",
                        route.name
                    ));
                }
                if route.cron_job.is_some() {
                    return Err(format!(
                        "Route '{}' cannot be both deliver_only and cron_job",
                        route.name
                    ));
                }
            }
            validate_batch_config(route)?;
        }
        Ok(())
    }

    pub fn health(&self) -> Value {
        json!({"status": "ok", "platform": "webhook"})
    }

    pub fn handle_request(
        &mut self,
        route_name: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> WebhookResponse {
        self.handle_request_for_profile(route_name, None, headers, body)
    }

    fn authenticate_request(
        &self,
        route_name: &str,
        profile: Option<&str>,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<(WebhookRoute, Option<String>, String), WebhookResponse> {
        let Some(route) = self.routes.get(route_name).cloned() else {
            return Err(WebhookResponse::new(
                404,
                json!({"error": format!("Unknown route: {route_name}")}),
            ));
        };
        let request_profile = profile.unwrap_or("default");
        let configured_profile = route.profile.trim();
        if configured_profile.is_empty() || configured_profile != request_profile {
            return Err(WebhookResponse::new(
                404,
                json!({"error": format!("Unknown route: {route_name}")}),
            ));
        }
        if !route.enabled {
            return Err(WebhookResponse::new(
                403,
                json!({"error": format!("Route disabled: {route_name}")}),
            ));
        }
        if let Some(value) = header_get(headers, "content-length") {
            if value
                .trim()
                .parse::<usize>()
                .is_ok_and(|length| length > self.max_body_bytes)
            {
                return Err(WebhookResponse::new(
                    413,
                    json!({"error": "Payload too large"}),
                ));
            }
        }
        if body.len() > self.max_body_bytes {
            return Err(WebhookResponse::new(
                413,
                json!({"error": "Payload too large"}),
            ));
        }
        let effective_secret = route
            .secret
            .as_deref()
            .or(self.global_secret.as_deref())
            .and_then(|value| usable_secret(Some(value)));
        let Some(secret) = effective_secret else {
            return Err(WebhookResponse::new(
                403,
                json!({"error": "Webhook route is missing an HMAC secret"}),
            ));
        };
        if !signature_pin_known(route.signature.as_deref()) {
            return Err(WebhookResponse::new(
                403,
                json!({"error": "Webhook route has an invalid signature pin"}),
            ));
        }
        let family = if secret == INSECURE_NO_AUTH {
            if !is_loopback_host(self.host.as_deref()) {
                return Err(WebhookResponse::new(
                    403,
                    json!({"error": "Webhook route is missing an HMAC secret"}),
                ));
            }
            None
        } else {
            let Some(family) =
                verify_webhook_signature(headers, body, secret, route.signature.as_deref())
            else {
                return Err(WebhookResponse::new(
                    404,
                    json!({"error": format!("Unknown route: {route_name}")}),
                ));
            };
            Some(family)
        };
        let delivery_id = delivery_id_for(family.as_deref(), headers, body);
        Ok((route, family, delivery_id))
    }

    pub fn handle_request_for_profile(
        &mut self,
        route_name: &str,
        profile: Option<&str>,
        headers: &[(String, String)],
        body: &[u8],
    ) -> WebhookResponse {
        let (route, _family, delivery_id) =
            match self.authenticate_request(route_name, profile, headers, body) {
                Ok(value) => value,
                Err(response) => return response,
            };
        let request_profile = profile.unwrap_or("default");
        self.batcher.flush_due();
        if !self.record_rate_limit(route_name, Instant::now()) {
            return WebhookResponse::new(429, json!({"error": "Rate limit exceeded"}));
        }
        let Some(payload) = parse_body(body) else {
            return WebhookResponse::new(400, json!({"error": "Cannot parse body"}));
        };
        let event_type = header_get(headers, "X-GitHub-Event")
            .or_else(|| header_get(headers, "X-GitLab-Event"))
            .map(str::to_string)
            .or_else(|| {
                payload
                    .get("event_type")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .or_else(|| {
                payload
                    .get("type")
                    .and_then(Value::as_str)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "unknown".into());
        if !route.events.is_empty() && !route.events.iter().any(|event| event == &event_type) {
            return WebhookResponse::new(200, json!({"status": "ignored", "event": event_type}));
        }
        if !route_filters_match(route.filters.as_ref(), &payload, &event_type, headers) {
            return WebhookResponse::new(
                200,
                json!({"status": "ignored", "reason": "filter", "route": route_name}),
            );
        }
        let prompt = render_prompt(&route.prompt, &payload, &event_type, route_name);
        let non_durable = route.deliver_only
            || route
                .cron_job
                .as_ref()
                .is_some_and(|value| value_truthy(value));
        match self.claim_delivery(request_profile, route_name, &delivery_id, non_durable) {
            Ok(true) => {}
            Ok(false) => {
                return WebhookResponse::new(
                    200,
                    json!({"status": "duplicate", "delivery_id": delivery_id}),
                )
            }
            Err(()) => {
                return WebhookResponse::new(
                    503,
                    json!({"error": "Replay receipt unavailable; retry this delivery"}),
                )
            }
        }
        if let Some(job) = route.cron_job.as_ref().filter(|value| value_truthy(value)) {
            let job_ref = match job {
                Value::String(text) => text.clone(),
                other => python_str(other),
            };
            if route.batch.as_ref().is_some_and(Value::is_object) {
                let batch = route.batch.as_ref().expect("batch object checked");
                let key = batch_key(profile, &job_ref);
                let outcome = self.batcher.add(
                    key,
                    QueuedEvent {
                        delivery_id: delivery_id.clone(),
                        route_name: route_name.to_string(),
                        event_type: event_type.clone(),
                        prompt,
                    },
                    batch,
                );
                if outcome.full {
                    self.release_deliveries(profile, route_name, &[delivery_id.clone()]);
                    return WebhookResponse::new(
                        429,
                        json!({
                            "route": route_name,
                            "cron_job": job_ref,
                            "event": event_type,
                            "delivery_id": delivery_id,
                            "pending": outcome.state.pending,
                            "running": outcome.state.running,
                            "status": "error",
                            "error": "Batch queue is full",
                        }),
                    );
                }
                return WebhookResponse::new(
                    202,
                    json!({
                        "route": route_name,
                        "cron_job": job_ref,
                        "event": event_type,
                        "delivery_id": delivery_id,
                        "pending": outcome.state.pending,
                        "running": outcome.state.running,
                        "status": "queued",
                    }),
                );
            }
            return WebhookResponse::new(
                202,
                json!({
                    "status": "accepted",
                    "route": route_name,
                    "cron_job": job_ref,
                    "event": event_type,
                    "delivery_id": delivery_id,
                }),
            );
        }
        if route.deliver_only {
            if route.deliver == "log" {
                return WebhookResponse::new(
                    200,
                    json!({
                        "status": "delivered",
                        "route": route_name,
                        "target": route.deliver,
                        "delivery_id": delivery_id,
                    }),
                );
            }
            self.release_deliveries(profile, route_name, &[delivery_id.clone()]);
            return WebhookResponse::new(
                502,
                json!({
                    "status": "error",
                    "error": "Delivery failed",
                    "delivery_id": delivery_id,
                }),
            );
        }
        let session_chat_id = webhook_session_chat_id(request_profile, route_name, &delivery_id);
        let turn = TurnRequest {
            platform: "webhook".into(),
            source: "webhook".into(),
            session_key: session_chat_id.clone(),
            guild_id: None,
            channel_id: session_chat_id,
            parent_channel_id: None,
            author_id: format!("webhook:{route_name}"),
            author_name: route_name.to_string(),
            text: prompt,
            attachments: Vec::new(),
            reply_to: None,
            raw_id: delivery_id.clone(),
            command: None,
        };
        let mut response = WebhookResponse::new(
            202,
            json!({
                "status": "accepted",
                "route": route_name,
                "event": event_type,
                "delivery_id": delivery_id,
            }),
        );
        response.turn = Some(turn);
        response
    }

    pub fn handle_batch_control(
        &mut self,
        route_name: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> WebhookResponse {
        self.handle_batch_control_for_profile(route_name, None, headers, body)
    }

    pub fn handle_batch_control_for_profile(
        &mut self,
        route_name: &str,
        profile: Option<&str>,
        headers: &[(String, String)],
        body: &[u8],
    ) -> WebhookResponse {
        let (route, _family, _delivery_id) =
            match self.authenticate_request(route_name, profile, headers, body) {
                Ok(value) => value,
                Err(response) => return response,
            };
        if !route.batch.as_ref().is_some_and(Value::is_object) {
            return WebhookResponse::new(
                404,
                json!({"error": format!("Route {route_name} has no batch queue")}),
            );
        }
        self.batcher.flush_due();
        let payload = if body.iter().all(u8::is_ascii_whitespace) {
            json!({})
        } else {
            parse_body(body).unwrap_or(Value::Null)
        };
        let action = match &payload {
            Value::Object(map) => match map.get("action") {
                Some(Value::String(action)) => Some(action.clone()),
                Some(_) => None,
                None => Some("status".to_string()),
            },
            _ => None,
        };
        let job_ref = python_str(route.cron_job.as_ref().unwrap_or(&Value::Null));
        let key = batch_key(profile, &job_ref);
        match action.as_deref() {
            Some("flush") => {
                let outcome = self.batcher.flush(&key);
                WebhookResponse::new(
                    200,
                    json!({
                        "route": route_name,
                        "cron_job": key.1,
                        "pending": outcome.state.pending,
                        "delivery_ids": outcome.state.delivery_ids,
                        "running": outcome.state.running,
                        "flushed": outcome.flushed,
                        "started": outcome.started,
                    }),
                )
            }
            Some("status") => {
                let state = self.batcher.status(&key);
                WebhookResponse::new(
                    200,
                    json!({
                        "route": route_name,
                        "cron_job": key.1,
                        "pending": state.pending,
                        "delivery_ids": state.delivery_ids,
                        "running": state.running,
                    }),
                )
            }
            _ => WebhookResponse::new(400, json!({"error": "action must be 'status' or 'flush'"})),
        }
    }

    /// Hand the oldest ready batch to the cron runner. The batch is marked running
    /// until [`Self::finish_batch`] is called; if the run is not claimed, release its
    /// deliveries with [`Self::release_deliveries`] so provider retries are accepted.
    pub fn take_ready_batch(&mut self) -> Option<ReadyBatch> {
        self.batcher.take_ready_run()
    }

    pub fn finish_batch(&mut self, profile: &str, job_ref: &str) {
        self.batcher
            .finish_run(&(profile.to_string(), job_ref.to_string()));
    }

    pub fn flush_due_batches(&mut self) {
        self.batcher.flush_due();
    }

    /// Forget deliveries whose effect never happened (memory and disk receipt).
    pub fn release_deliveries(
        &mut self,
        profile: Option<&str>,
        route: &str,
        delivery_ids: &[String],
    ) {
        if let Ok(Some(home)) = self.replay_home_for(profile.unwrap_or("default")) {
            let _ = release_replay_receipts(&home, route, delivery_ids);
        }
        let profile = profile
            .filter(|value| !value.is_empty())
            .unwrap_or("default");
        for delivery_id in delivery_ids {
            let key = (profile.to_string(), route.to_string(), delivery_id.clone());
            self.seen.remove(&key);
        }
    }

    fn replay_home_for(&self, profile: &str) -> Result<Option<PathBuf>, String> {
        let Some(base) = self.replay_base_dir.as_ref() else {
            return Ok(None);
        };
        if profile.is_empty() || profile == "default" {
            return Ok(Some(base.clone()));
        }
        if profile
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            && profile != ".."
        {
            return Ok(Some(base.join(profile)));
        }
        Err("invalid profile name for replay receipt ledger".into())
    }

    fn claim_delivery(
        &mut self,
        profile: &str,
        route: &str,
        delivery_id: &str,
        non_durable: bool,
    ) -> Result<bool, ()> {
        let now = now_seconds();
        let key = (
            profile.to_string(),
            route.to_string(),
            delivery_id.to_string(),
        );
        if let Some(seen_at) = self.seen.get(&key).copied() {
            if now - seen_at < IDEMPOTENCY_TTL_SECS as f64 {
                return Ok(false);
            }
            self.seen.remove(&key);
        }
        if non_durable {
            if let Some(home) = self.replay_home_for(profile).map_err(|_| ())? {
                let receipt = claim_replay_receipt(
                    &home,
                    route,
                    delivery_id,
                    now,
                    IDEMPOTENCY_TTL_SECS as f64,
                )
                .map_err(|_| ())?;
                self.remember_delivery(profile, route, delivery_id, receipt.at, now);
                return Ok(receipt.fresh);
            }
        }
        self.remember_delivery(profile, route, delivery_id, now, now);
        Ok(true)
    }

    fn remember_delivery(
        &mut self,
        profile: &str,
        route: &str,
        delivery_id: &str,
        accepted_at: f64,
        now: f64,
    ) {
        let key = (
            profile.to_string(),
            route.to_string(),
            delivery_id.to_string(),
        );
        self.seen.remove(&key);
        self.seen.insert(key.clone(), accepted_at);
        self.order.push_back((key, accepted_at));
        let cap = (self.rate_limit * 2).max(128);
        if self.seen.len() > cap {
            let ttl = IDEMPOTENCY_TTL_SECS as f64;
            let mut keep = VecDeque::new();
            while let Some((key, seen_at)) = self.order.pop_front() {
                if now - seen_at < ttl {
                    if self.seen.get(&key) == Some(&seen_at) {
                        keep.push_back((key, seen_at));
                    }
                } else if self.seen.get(&key) == Some(&seen_at) {
                    self.seen.remove(&key);
                }
            }
            self.order = keep;
        }
    }

    fn record_rate_limit(&mut self, route_name: &str, now: Instant) -> bool {
        let window = self.rate_hits.entry(route_name.to_string()).or_default();
        while let Some(front) = window.front().copied() {
            if now.duration_since(front) > Duration::from_secs(60) {
                window.pop_front();
            } else {
                break;
            }
        }
        if window.len() >= self.rate_limit {
            return false;
        }
        window.push_back(now);
        true
    }
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn value_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(value) => value.as_f64().is_some_and(|value| value != 0.0),
        Value::String(value) => !value.is_empty(),
        Value::Array(value) => !value.is_empty(),
        Value::Object(value) => !value.is_empty(),
    }
}

fn json_compact(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| value.to_string())
}

/// Render a prompt template with dot-notation payload access.
pub fn render_prompt(
    template: &str,
    payload: &Value,
    event_type: &str,
    route_name: &str,
) -> String {
    if template.is_empty() {
        let pretty =
            serde_json::to_string_pretty(payload).unwrap_or_else(|_| json_compact(payload));
        let truncated: String = pretty.chars().take(MAX_TEMPLATE_RAW_CHARS).collect();
        return format!(
            "Webhook event '{event_type}' on route '{route_name}':\n\n```json\n{truncated}\n```"
        );
    }
    let chars: Vec<char> = template.chars().collect();
    let mut output = String::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '{' {
            let mut end = index + 1;
            while end < chars.len()
                && (chars[end].is_ascii_alphanumeric() || chars[end] == '_' || chars[end] == '.')
            {
                end += 1;
            }
            if end < chars.len() && chars[end] == '}' && end > index + 1 {
                let key: String = chars[index + 1..end].iter().collect();
                let replacement = if key == "__raw__" {
                    let pretty = serde_json::to_string_pretty(payload)
                        .unwrap_or_else(|_| json_compact(payload));
                    pretty
                        .chars()
                        .take(MAX_TEMPLATE_RAW_CHARS)
                        .collect::<String>()
                } else if key == "event_type" {
                    event_type.to_string()
                } else {
                    let mut current = Some(payload);
                    let mut missing = false;
                    for part in key.split('.') {
                        match current {
                            Some(Value::Object(map)) => match map.get(part) {
                                Some(value) => current = Some(value),
                                None => {
                                    missing = true;
                                    break;
                                }
                            },
                            _ => {
                                missing = true;
                                break;
                            }
                        }
                    }
                    if missing {
                        format!("{{{key}}}")
                    } else {
                        match current {
                            Some(Value::Object(_)) | Some(Value::Array(_)) => {
                                let pretty = serde_json::to_string_pretty(current.unwrap())
                                    .unwrap_or_default();
                                pretty.chars().take(MAX_TEMPLATE_VALUE_CHARS).collect()
                            }
                            Some(value) => match value {
                                Value::String(text) => text.clone(),
                                other => python_str(other),
                            },
                            None => format!("{{{key}}}"),
                        }
                    }
                };
                output.push_str(&replacement);
                index = end + 1;
                continue;
            }
        }
        output.push(chars[index]);
        index += 1;
    }
    output
}

pub fn webhook_session_chat_id(profile: &str, route: &str, delivery_id: &str) -> String {
    let payload = json!([profile, route, delivery_id]);
    let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload).unwrap_or_default());
    format!("webhook:v2:{encoded}")
}

pub fn route_from_chat_id(chat_id: &str) -> Option<String> {
    if let Some(token) = chat_id.strip_prefix("webhook:v2:") {
        let decoded = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(token)
            .ok()?;
        let value: Value = serde_json::from_slice(&decoded).ok()?;
        let route = value.get(1).and_then(Value::as_str)?;
        return Some(route.to_string());
    }
    if let Some(rest) = chat_id.strip_prefix("webhook:") {
        let route = rest.split(':').next()?;
        if !route.is_empty() {
            return Some(route.to_string());
        }
    }
    None
}

impl PlatformAdapter for WebhookAdapter {
    fn platform(&self) -> &'static str {
        "webhook"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let route_name = message.get("route").and_then(Value::as_str)?;
        let route = self.routes.get(route_name)?;
        let profile = message
            .get("profile")
            .and_then(Value::as_str)
            .unwrap_or("default");
        let delivery_id = match message.get("delivery_id") {
            Some(Value::String(text)) => text.clone(),
            Some(other) => python_str(other),
            None => header_delivery_id(&[]),
        };
        let payload = message
            .get("payload")
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let event_type = message
            .get("event_type")
            .or_else(|| message.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let prompt = render_prompt(&route.prompt, &payload, event_type, route_name);
        let session_chat_id = webhook_session_chat_id(profile, route_name, &delivery_id);
        Some(TurnRequest {
            platform: "webhook".into(),
            source: "webhook".into(),
            session_key: session_chat_id.clone(),
            guild_id: None,
            channel_id: session_chat_id,
            parent_channel_id: None,
            author_id: format!("webhook:{route_name}"),
            author_name: route_name.to_string(),
            text: prompt,
            attachments: Vec::new(),
            reply_to: None,
            raw_id: delivery_id,
            command: None,
        })
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        let route_name = route_from_chat_id(&outbound.channel_id).ok_or_else(|| {
            DeliveryError::InvalidMessage("channel id is not a webhook conversation id".into())
        })?;
        let Some(route) = self.routes.get(&route_name) else {
            return Err(DeliveryError::Permanent {
                status: 404,
                body: format!("webhook route not configured: {route_name}"),
            });
        };
        if route.deliver == "log" {
            return Ok(DeliveryAck {
                message_ids: Vec::new(),
                chunks: usize::from(!outbound.text.is_empty()),
            });
        }
        Err(DeliveryError::UnsupportedTransport(format!(
            "webhook delivery target '{}' requires gateway routing",
            route.deliver
        )))
    }
}

// ---------------------------------------------------------------------------
// Email adapter
// ---------------------------------------------------------------------------

pub const EMAIL_MAX_MESSAGE_LENGTH: usize = 50_000;
const MAX_FROM_LEN: usize = 2048;
const NOREPLY_PATTERNS: [&str; 13] = [
    "noreply",
    "no-reply",
    "no_reply",
    "donotreply",
    "do-not-reply",
    "mailer-daemon",
    "postmaster",
    "bounce",
    "notifications@",
    "automated@",
    "auto-confirm",
    "auto-reply",
    "automailer",
];

pub fn normalize_security(value: &str, default: &str) -> String {
    let raw = value.trim().to_ascii_lowercase().replace(['-', '_'], "");
    match raw.as_str() {
        "tls" | "ssl" | "implicit" => "tls".into(),
        "starttls" => "starttls".into(),
        "plain" | "none" => "plain".into(),
        _ => default.to_string(),
    }
}

pub fn strip_html(html: &str) -> String {
    let mut text = html.to_string();
    text = replace_tag_ci(&text, "br", "\n");
    text = replace_open_tag_ci(&text, "p", "\n");
    text = replace_close_tag_ci(&text, "p", "\n");
    text = strip_tags(&text);
    text = text.replace("&nbsp;", " ");
    text = text.replace("&amp;", "&");
    text = text.replace("&lt;", "<");
    text = text.replace("&gt;", ">");
    while text.contains("\n\n\n") {
        text = text.replace("\n\n\n", "\n\n");
    }
    text.trim().to_string()
}

fn replace_tag_ci(text: &str, tag: &str, replacement: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = format!("<{tag}");
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(&needle) {
        let start = cursor + relative;
        let after = start + needle.len();
        let boundary_ok = lower
            .as_bytes()
            .get(after)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'-');
        if !boundary_ok {
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        // `<br\s*/?>` only.
        let mut end = after;
        let bytes = lower.as_bytes();
        while end < bytes.len() && bytes[end].is_ascii_whitespace() {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'/' {
            end += 1;
        }
        if end < bytes.len() && bytes[end] == b'>' {
            out.push_str(&text[cursor..start]);
            out.push_str(replacement);
            cursor = end + 1;
        } else {
            out.push_str(&text[cursor..after]);
            cursor = after;
        }
    }
    out.push_str(&text[cursor..]);
    out
}

fn replace_open_tag_ci(text: &str, tag: &str, replacement: &str) -> String {
    replace_generic_tag_ci(text, &format!("<{tag}"), false, replacement)
}

fn replace_close_tag_ci(text: &str, tag: &str, replacement: &str) -> String {
    replace_generic_tag_ci(text, &format!("</{tag}"), true, replacement)
}

fn replace_generic_tag_ci(text: &str, prefix: &str, close: bool, replacement: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::new();
    let mut cursor = 0;
    while let Some(relative) = lower[cursor..].find(prefix) {
        let start = cursor + relative;
        let after = start + prefix.len();
        let boundary_ok = lower
            .as_bytes()
            .get(after)
            .is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'-');
        let Some(close_rel) = lower[after..].find('>') else {
            break;
        };
        if !boundary_ok {
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        let end = after + close_rel;
        if close {
            // `</p>` has no attributes.
            if lower[after..end].trim().is_empty() {
                out.push_str(&text[cursor..start]);
                out.push_str(replacement);
            } else {
                out.push_str(&text[cursor..=end]);
            }
        } else {
            out.push_str(&text[cursor..start]);
            out.push_str(replacement);
        }
        cursor = end + 1;
    }
    out.push_str(&text[cursor..]);
    out
}

fn strip_tags(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out
}

pub fn is_automated_sender(address: &str, headers: &[(String, String)]) -> bool {
    let lower = address.to_ascii_lowercase();
    if NOREPLY_PATTERNS
        .iter()
        .any(|pattern| lower.contains(pattern))
    {
        return true;
    }
    if let Some(value) = header_get(headers, "Auto-Submitted") {
        if value.to_ascii_lowercase() != "no" {
            return true;
        }
    }
    if let Some(value) = header_get(headers, "Precedence") {
        if matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "bulk" | "list" | "junk"
        ) {
            return true;
        }
    }
    if header_get(headers, "X-Auto-Response-Suppress").is_some_and(|value| !value.is_empty()) {
        return true;
    }
    header_get(headers, "List-Unsubscribe").is_some_and(|value| !value.is_empty())
}

fn ascii_lower(text: &str) -> String {
    text.chars()
        .map(|ch| {
            if ch.is_ascii_uppercase() {
                ch.to_ascii_lowercase()
            } else {
                ch
            }
        })
        .collect()
}

fn strip_comments(text: &str) -> String {
    let mut current = text.to_string();
    loop {
        let chars: Vec<char> = current.chars().collect();
        let mut out = String::with_capacity(current.len());
        let mut index = 0;
        let mut changed = false;
        while index < chars.len() {
            if chars[index] == '(' {
                let mut depth = 0usize;
                let mut end = index;
                while end < chars.len() {
                    match chars[end] {
                        '(' => depth += 1,
                        ')' => {
                            depth = depth.saturating_sub(1);
                            if depth == 0 {
                                end += 1;
                                break;
                            }
                        }
                        _ => {}
                    }
                    end += 1;
                }
                if depth == 0 {
                    out.push(' ');
                    changed = true;
                    index = end;
                    continue;
                }
            }
            out.push(chars[index]);
            index += 1;
        }
        if !changed {
            return out;
        }
        current = out;
    }
}

fn is_valid_addr_spec(addr: &str) -> bool {
    if addr.is_empty()
        || addr.chars().any(|ch| {
            ch.is_whitespace()
                || matches!(ch, '"' | ',' | ';' | ':' | '<' | '>' | '(' | ')' | '\\')
                || ch.is_control()
        })
    {
        return false;
    }
    let mut parts = addr.split('@');
    let Some(local) = parts.next() else {
        return false;
    };
    let Some(domain) = parts.next() else {
        return false;
    };
    if parts.next().is_some() || local.is_empty() || domain.is_empty() {
        return false;
    }
    !domain.starts_with('.') && !domain.ends_with('.')
}

/// Bare ASCII-lowercased addr-spec from a `From:` value; hostile or multi-mailbox input yields "".
pub fn extract_email_address(raw: &str) -> String {
    // Unfold RFC 5322 folded lines.
    let mut unfolded = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut cursor = 0;
    while cursor < chars.len() {
        if chars[cursor] == '\r' && chars.get(cursor + 1) == Some(&'\n') {
            let mut next = cursor + 2;
            while next < chars.len() && matches!(chars[next], ' ' | '\t') {
                next += 1;
            }
            if next > cursor + 2 {
                unfolded.push(' ');
                cursor = next;
                continue;
            }
        }
        unfolded.push(chars[cursor]);
        cursor += 1;
    }
    let value = unfolded.trim().to_string();
    if value.chars().count() > MAX_FROM_LEN || value.matches('(').count() > 64 {
        return String::new();
    }
    let without_comments = strip_comments(&value);
    let mut addr = String::new();
    // Try one bracketed address (with optional display).
    if let Some(open) = value.find('<') {
        if let Some(close) = value[open + 1..].find('>').map(|offset| open + 1 + offset) {
            let after = value[close + 1..].trim();
            let before = &value[..open];
            if after.is_empty() && !before.contains('<') && !value[close + 1..].contains('<') {
                let bracketed = value[open + 1..close].trim();
                if !bracketed.is_empty() && !bracketed.chars().any(char::is_whitespace) {
                    let display_clean = strip_comments(before).trim().to_string();
                    let display_no_quotes = if display_clean.len() >= 2
                        && display_clean.starts_with('"')
                        && display_clean.ends_with('"')
                    {
                        Some(&display_clean[1..display_clean.len() - 1])
                    } else {
                        None
                    };
                    let display_valid = if let Some(inner) = display_no_quotes {
                        !inner.contains('"')
                    } else {
                        !display_clean.contains('"')
                    };
                    let display_ok = display_valid
                        && !display_clean
                            .chars()
                            .any(|ch| matches!(ch, ';' | ':' | '(' | ')'))
                        && (!display_clean.contains('@')
                            || ascii_lower(display_clean.trim()) == ascii_lower(bracketed));
                    if display_ok {
                        addr = bracketed.to_string();
                    }
                }
            }
        }
    }
    if addr.is_empty() {
        let cleaned = without_comments.trim();
        if cleaned.contains('<') || cleaned.contains('>') {
            return String::new();
        }
        if cleaned.contains('"') {
            return String::new();
        }
        if cleaned.contains(',') || cleaned.contains(';') || cleaned.contains(':') {
            return String::new();
        }
        if cleaned.split_whitespace().count() != 1 {
            return String::new();
        }
        addr = cleaned.to_string();
    }
    let addr = ascii_lower(addr.trim());
    if is_valid_addr_spec(&addr) {
        addr
    } else {
        String::new()
    }
}

fn domain_of(address: &str) -> String {
    ascii_lower(
        &address
            .rsplit_once('@')
            .map(|(_, domain)| domain)
            .unwrap_or(""),
    )
}

/// DMARC/SPF/DKIM properties may carry either a bare domain or an address.
fn authentication_domain(value: &str) -> String {
    let lowered = ascii_lower(value.trim());
    let domain = lowered
        .rsplit_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or(&lowered);
    domain.trim_end_matches('.').to_string()
}

fn domains_aligned(left: &str, right: &str) -> bool {
    let a = ascii_lower(left.trim()).trim_end_matches('.').to_string();
    let b = ascii_lower(right.trim()).trim_end_matches('.').to_string();
    !a.is_empty()
        && !b.is_empty()
        && (a == b || a.ends_with(&format!(".{b}")) || b.ends_with(&format!(".{a}")))
}

fn ar_clauses(text: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = text.chars().collect();
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    let mut quoted = false;
    let mut i = 0;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '\\' && (quoted || depth > 0) {
            if quoted {
                current.push(ch);
                if let Some(next) = chars.get(i + 1) {
                    current.push(*next);
                }
            }
            i += 2;
            continue;
        }
        if quoted {
            quoted = ch != '"';
            current.push(ch);
        } else if depth > 0 {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        current.push(' ');
                    }
                }
                _ => {}
            }
        } else {
            match ch {
                '(' => depth = 1,
                '"' => {
                    quoted = true;
                    current.push(ch);
                }
                ')' => return None,
                ';' => {
                    clauses.push(std::mem::take(&mut current));
                }
                _ => current.push(ch),
            }
        }
        i += 1;
    }
    if quoted || depth > 0 {
        return None;
    }
    clauses.push(current);
    Some(clauses)
}

fn auth_props(text: &str) -> Vec<(String, String)> {
    const NAMES: [&str; 5] = [
        "header.from",
        "header.d",
        "smtp.mailfrom",
        "smtp.from",
        "envelope-from",
    ];
    let chars: Vec<char> = text.chars().collect();
    let mut props = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let mut token = String::new();
        let mut consumed = false;
        while i < chars.len() && !chars[i].is_whitespace() && chars[i] != ';' {
            if chars[i] == '"' {
                let mut j = i + 1;
                while j < chars.len() {
                    if chars[j] == '\\' {
                        j += 2;
                        continue;
                    }
                    if chars[j] == '"' {
                        j += 1;
                        break;
                    }
                    j += 1;
                }
                token.extend(chars[i..j].iter());
                i = j;
            } else if chars[i] == '=' {
                let name = token.trim().to_string();
                i += 1;
                let mut value = String::new();
                while i < chars.len() && !chars[i].is_whitespace() && chars[i] != ';' {
                    if chars[i] == '"' {
                        let mut j = i + 1;
                        while j < chars.len() {
                            if chars[j] == '\\' {
                                if let Some(next) = chars.get(j + 1) {
                                    value.push(*next);
                                }
                                j += 2;
                                continue;
                            }
                            if chars[j] == '"' {
                                j += 1;
                                break;
                            }
                            value.push(chars[j]);
                            j += 1;
                        }
                        i = j;
                    } else {
                        value.push(chars[i]);
                        i += 1;
                    }
                }
                let lower = name.to_ascii_lowercase();
                if NAMES.contains(&lower.as_str()) {
                    let value =
                        if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
                            value[1..value.len() - 1].to_string()
                        } else {
                            value
                        };
                    props.push((lower, value.trim_matches('"').to_string()));
                }
                token.clear();
                consumed = true;
                break;
            } else {
                token.push(chars[i]);
                i += 1;
            }
        }
        if !consumed {
            while i < chars.len() && !chars[i].is_whitespace() {
                i += 1;
            }
        }
        while i < chars.len() && chars[i].is_whitespace() {
            i += 1;
        }
    }
    props
}

fn auth_clause_verdict(clause: &str) -> Option<(String, String)> {
    let trimmed = clause.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    let method = ["dmarc", "dkim", "spf"]
        .iter()
        .find(|name| lower.starts_with(**name))?;
    let mut rest = &trimmed[method.len()..];
    rest = rest.trim_start();
    rest = rest.strip_prefix('=')?;
    rest = rest.trim_start();
    let verdict: String = rest
        .chars()
        .take_while(|ch| ch.is_ascii_alphabetic())
        .collect();
    if verdict.is_empty() {
        return None;
    }
    Some(((*method).to_string(), verdict.to_ascii_lowercase()))
}

/// `(authenticated, reason)` from the first `Authentication-Results` header.
pub fn verify_sender_authentication(
    headers: &[(String, String)],
    from_addr: &str,
    authserv_id: &str,
) -> (bool, String) {
    let from_domain = domain_of(from_addr);
    if from_domain.is_empty() {
        return (false, "missing From domain".into());
    }
    let Some(raw) = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Authentication-Results"))
        .map(|(_, value)| value.as_str())
    else {
        return (false, "no Authentication-Results header".into());
    };
    let trusted = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let Some(clauses) = ar_clauses(&trusted) else {
        return (
            false,
            "unbalanced quote or comment in Authentication-Results".into(),
        );
    };
    if authserv_id.is_empty() {
        return (
            false,
            "authserv-id is not configured; refusing to trust Authentication-Results".into(),
        );
    }
    if clauses
        .first()
        .map(|clause| clause.trim().to_ascii_lowercase())
        .unwrap_or_default()
        != authserv_id.to_ascii_lowercase()
    {
        return (
            false,
            "no Authentication-Results from trusted authserv-id".into(),
        );
    }
    let mut results: HashMap<String, Vec<(String, Vec<(String, String)>)>> = HashMap::new();
    for clause in &clauses {
        if let Some((method, verdict)) = auth_clause_verdict(clause) {
            results
                .entry(method)
                .or_default()
                .push((verdict, auth_props(clause)));
        }
    }
    let aligned = |props: &[(String, String)], names: &[&str], required: bool| -> bool {
        let domains: Vec<String> = props
            .iter()
            .filter(|(name, _)| names.contains(&name.as_str()))
            .map(|(_, value)| authentication_domain(value))
            .collect();
        (required || !domains.is_empty())
            && domains
                .iter()
                .all(|domain| domains_aligned(domain, &from_domain))
    };
    if results.get("dmarc").map(Vec::len).unwrap_or(0) > 1 {
        return (false, "ambiguous dmarc result".into());
    }
    if results
        .get("dmarc")
        .into_iter()
        .flatten()
        .any(|(verdict, props)| verdict == "pass" && aligned(props, &["header.from"], false))
    {
        return (true, "dmarc=pass".into());
    }
    if let Some(spf) = results.get("spf").filter(|entries| entries.len() == 1) {
        let (verdict, props) = &spf[0];
        if verdict == "pass"
            && aligned(
                props,
                &["smtp.mailfrom", "smtp.from", "envelope-from"],
                true,
            )
        {
            return (true, "spf=pass aligned".into());
        }
    }
    if results
        .get("dkim")
        .into_iter()
        .flatten()
        .any(|(verdict, props)| {
            let names = if props.iter().any(|(name, _)| name == "header.d") {
                vec!["header.d"]
            } else {
                vec!["header.from"]
            };
            verdict == "pass" && aligned(props, &names, true)
        })
    {
        return (true, "dkim=pass aligned".into());
    }
    let truncated: String = trusted.chars().take(120).collect();
    (false, format!("authentication failed ({truncated})"))
}

#[derive(Clone, Debug)]
pub struct ComposedEmail {
    pub message_id: String,
    pub message: String,
}

fn sanitize_header(value: &str) -> String {
    value
        .chars()
        .map(|ch| if ch == '\r' || ch == '\n' { ' ' } else { ch })
        .collect::<String>()
        .trim()
        .to_string()
}

pub fn reply_subject(subject: &str) -> String {
    let trimmed = subject.trim();
    if trimmed.is_empty() {
        "Hermes Agent".into()
    } else if ascii_lower(trimmed).starts_with("re:") {
        trimmed.to_string()
    } else {
        format!("Re: {trimmed}")
    }
}

pub fn compose_email_message(
    from: &str,
    to: &str,
    subject: &str,
    body: &str,
    in_reply_to: Option<&str>,
    references: Option<&str>,
) -> ComposedEmail {
    let mut bytes = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut bytes);
    let mut suffix = String::new();
    for byte in bytes {
        suffix.push_str(&format!("{byte:02x}"));
    }
    let domain = from
        .rsplit_once('@')
        .map(|(_, domain)| sanitize_header(domain))
        .filter(|domain| !domain.is_empty())
        .unwrap_or_else(|| "localhost".into());
    let message_id = format!("<hermes-{suffix}@{domain}>");
    let mut headers = String::new();
    headers.push_str(&format!("From: {}\r\n", sanitize_header(from)));
    headers.push_str(&format!("To: {}\r\n", sanitize_header(to)));
    headers.push_str(&format!("Subject: {}\r\n", sanitize_header(subject)));
    headers.push_str(&format!("Date: {}\r\n", chrono::Utc::now().to_rfc2822()));
    headers.push_str(&format!("Message-ID: {message_id}\r\n"));
    headers.push_str("MIME-Version: 1.0\r\n");
    headers.push_str("Content-Type: text/plain; charset=utf-8\r\n");
    headers.push_str("Content-Transfer-Encoding: 8bit\r\n");
    if let Some(reply_to) = in_reply_to
        .map(sanitize_header)
        .filter(|value| !value.is_empty())
    {
        headers.push_str(&format!("In-Reply-To: {reply_to}\r\n"));
        let refs = references
            .map(sanitize_header)
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| reply_to.clone());
        headers.push_str(&format!("References: {refs}\r\n"));
    }
    headers.push_str("\r\n");
    let normalized_body = body.replace('\n', "\r\n");
    ComposedEmail {
        message_id,
        message: format!("{headers}{normalized_body}"),
    }
}

pub struct EmailAdapter {
    config: AdapterConfig,
    address: String,
    allowed_senders: Vec<String>,
    allow_all: bool,
    authserv_id: String,
    trust_from_header: bool,
    smtp_host: Option<String>,
    smtp_port: u16,
    smtp_security: String,
    seen: VecDeque<String>,
    subjects: HashMap<String, String>,
    message_ids: HashMap<String, String>,
    delivery_order: VecDeque<String>,
    delivery_acks: HashMap<String, DeliveryAck>,
}

impl EmailAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        Self {
            address: config.bot_user_id.trim().to_string(),
            config,
            allowed_senders: Vec::new(),
            allow_all: false,
            authserv_id: String::new(),
            trust_from_header: false,
            smtp_host: None,
            smtp_port: 25,
            smtp_security: "tls".into(),
            seen: VecDeque::new(),
            subjects: HashMap::new(),
            message_ids: HashMap::new(),
            delivery_order: VecDeque::new(),
            delivery_acks: HashMap::new(),
        }
    }

    pub fn with_address(mut self, address: impl Into<String>) -> Self {
        self.address = address.into().trim().to_string();
        self
    }

    pub fn with_allowed_senders(mut self, senders: &[&str]) -> Self {
        self.allowed_senders = senders.iter().map(|value| (*value).to_string()).collect();
        self
    }

    pub fn with_allow_all(mut self, allow: bool) -> Self {
        self.allow_all = allow;
        self
    }

    pub fn with_authserv_id(mut self, authserv_id: impl Into<String>) -> Self {
        self.authserv_id = authserv_id.into();
        self
    }

    pub fn with_trust_from_header(mut self, trust: bool) -> Self {
        self.trust_from_header = trust;
        self
    }

    pub fn with_smtp_host(mut self, host: impl Into<String>, port: u16) -> Self {
        self.smtp_host = Some(host.into());
        self.smtp_port = port;
        self
    }

    pub fn with_security(mut self, security: impl Into<String>) -> Self {
        self.smtp_security = security.into();
        self
    }

    fn remember_seen(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        if self.seen.iter().any(|existing| existing == id) {
            return true;
        }
        self.seen.push_back(id.to_string());
        let capacity = self.config.dedupe_capacity.max(1);
        while self.seen.len() > capacity {
            self.seen.pop_front();
        }
        false
    }

    fn sender_granted(&self, sender: &str) -> bool {
        if !self.allowed_senders.is_empty() {
            return self.allowed_senders.iter().any(|entry| {
                let lowered = ascii_lower(entry.trim());
                if !lowered.contains('@') {
                    return false;
                }
                lowered == sender
            });
        }
        self.allow_all
    }
}

fn value_headers(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(value) = value else {
        return Vec::new();
    };
    match value {
        Value::Object(map) => map
            .iter()
            .filter_map(|(key, value)| match value {
                Value::String(text) => Some((key.clone(), text.clone())),
                Value::Array(items) => items
                    .first()
                    .and_then(Value::as_str)
                    .map(|text| (key.clone(), text.to_string())),
                Value::Number(number) => Some((key.clone(), number.to_string())),
                Value::Bool(flag) => Some((key.clone(), flag.to_string())),
                _ => None,
            })
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                let pair = item.as_array()?;
                let key = pair.first()?.as_str()?;
                let value = pair.get(1)?.as_str()?;
                Some((key.to_string(), value.to_string()))
            })
            .collect(),
        _ => Vec::new(),
    }
}

fn header_value_ci_join(headers: &[(String, String)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.clone())
}

fn parse_display_name(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if let Some(open) = raw.find('<') {
        let display = strip_comments(&raw[..open]).trim().to_string();
        let display = display
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(&display)
            .trim()
            .to_string();
        if !display.is_empty() {
            return Some(display);
        }
    }
    None
}

impl PlatformAdapter for EmailAdapter {
    fn platform(&self) -> &'static str {
        "email"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let mut headers = value_headers(message.get("headers"));
        for key in [
            "From",
            "To",
            "Subject",
            "Message-ID",
            "In-Reply-To",
            "Authentication-Results",
            "Auto-Submitted",
            "Precedence",
            "X-Auto-Response-Suppress",
            "List-Unsubscribe",
        ] {
            if let Some(Value::String(value)) = message.get(key) {
                if header_value_ci_join(&headers, key).is_none() {
                    headers.push((key.to_string(), value.clone()));
                }
            }
        }
        if let Some(Value::String(value)) = message.get("authentication_results") {
            if header_value_ci_join(&headers, "Authentication-Results").is_none() {
                headers.push(("Authentication-Results".into(), value.clone()));
            }
        }
        let from_raw = message
            .get("from")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| header_value_ci_join(&headers, "From"))
            .unwrap_or_default();
        let sender = extract_email_address(&from_raw);
        if sender.is_empty() {
            return None;
        }
        if !self.address.is_empty() && ascii_lower(&self.address) == sender {
            return None;
        }
        if is_automated_sender(&sender, &headers) {
            return None;
        }
        if !self.sender_granted(&sender) {
            return None;
        }
        let require_auth = !self.trust_from_header;
        if require_auth {
            let (authenticated, _reason) =
                verify_sender_authentication(&headers, &sender, &self.authserv_id);
            if !authenticated {
                return None;
            }
        }
        let subject = message
            .get("subject")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| header_value_ci_join(&headers, "Subject"))
            .unwrap_or_default();
        let body = message
            .get("body")
            .or_else(|| message.get("text"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| message.get("html").and_then(Value::as_str).map(strip_html))
            .unwrap_or_default();
        let message_id = message
            .get("message_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| header_value_ci_join(&headers, "Message-ID"))
            .unwrap_or_default();
        if !message_id.is_empty() && self.remember_seen(&message_id) {
            return None;
        }
        let in_reply_to = message
            .get("in_reply_to")
            .and_then(Value::as_str)
            .map(str::to_string)
            .or_else(|| header_value_ci_join(&headers, "In-Reply-To"));
        let text = if !subject.trim().is_empty() && !ascii_lower(subject.trim()).starts_with("re:")
        {
            format!("[Subject: {subject}]\n\n{body}")
        } else {
            body
        };
        let mut attachments = Vec::new();
        if let Some(items) = message.get("attachments").and_then(Value::as_array) {
            for (index, item) in items.iter().enumerate() {
                let filename = item
                    .get("filename")
                    .and_then(Value::as_str)
                    .unwrap_or("attachment")
                    .to_string();
                let mime = item
                    .get("mime")
                    .or_else(|| item.get("content_type"))
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let size = item.get("size").and_then(Value::as_u64).unwrap_or(0);
                let url = item
                    .get("url")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("{message_id}:{index}"));
                attachments.push(InboundAttachment {
                    id,
                    filename,
                    mime,
                    url,
                    size,
                });
            }
        }
        let author_name = parse_display_name(&from_raw).unwrap_or_else(|| sender.clone());
        self.subjects.insert(sender.clone(), subject);
        if !message_id.is_empty() {
            self.message_ids.insert(sender.clone(), message_id.clone());
        }
        Some(TurnRequest {
            platform: "email".into(),
            source: "email".into(),
            session_key: format!("email:{sender}"),
            guild_id: None,
            channel_id: sender.clone(),
            parent_channel_id: None,
            author_id: sender.clone(),
            author_name,
            text,
            attachments,
            reply_to: in_reply_to,
            raw_id: message_id,
            command: None,
        })
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        let recipient = extract_email_address(&outbound.channel_id);
        if recipient.is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "recipient is not a single email address".into(),
            ));
        }
        if self.address.is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "email sender address is not configured".into(),
            ));
        }
        if let Some(key) = outbound.delivery_id.as_deref() {
            if let Some(ack) = self.delivery_acks.get(key) {
                return Ok(ack.clone());
            }
        }
        let host = self.smtp_host.clone().ok_or_else(|| {
            DeliveryError::UnsupportedTransport("email SMTP host is not configured".into())
        })?;
        let security = normalize_security(&self.smtp_security, "tls");
        if security != "plain" {
            return Err(DeliveryError::UnsupportedTransport(format!(
                "email SMTP security '{security}' is not supported by this adapter"
            )));
        }
        if !matches!(
            host.trim().to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "::1"
        ) {
            return Err(DeliveryError::UnsupportedTransport(
                "plain SMTP is restricted to loopback".into(),
            ));
        }
        let mut body = outbound.text.clone();
        if let Some(tool) = &outbound.tool_output {
            body.push_str("\n\n");
            if !tool.title.trim().is_empty() {
                body.push_str(tool.title.trim());
                body.push('\n');
            }
            body.push_str(&tool.body);
        }
        let chunks = super::discord::chunk_message(&body, EMAIL_MAX_MESSAGE_LENGTH);
        let chunks = if chunks.is_empty() {
            vec![String::new()]
        } else {
            chunks
        };
        let subject = self
            .subjects
            .get(&recipient)
            .map(|subject| reply_subject(subject))
            .unwrap_or_else(|| "Hermes Agent".into());
        let original_id = self.message_ids.get(&recipient).cloned();
        let mut message_ids = Vec::new();
        for chunk in &chunks {
            let composed = compose_email_message(
                &self.address,
                &recipient,
                &subject,
                chunk,
                original_id.as_deref(),
                original_id.as_deref(),
            );
            let attempts = self.config.max_attempts.clamp(1, 8);
            let mut attempt = 0usize;
            loop {
                attempt += 1;
                match smtp_send(
                    &host,
                    self.smtp_port,
                    &self.address,
                    &recipient,
                    &composed.message,
                    self.config.http_timeout,
                ) {
                    Ok(()) => break,
                    Err(error @ DeliveryError::ServerError { .. }) if attempt < attempts => {
                        std::thread::sleep(self.config.retry_base);
                        let _ = error;
                    }
                    Err(error @ DeliveryError::Transport(_)) if attempt < attempts => {
                        std::thread::sleep(self.config.retry_base);
                        let _ = error;
                    }
                    Err(error) => return Err(error),
                }
            }
            message_ids.push(composed.message_id);
        }
        let ack = DeliveryAck {
            message_ids,
            chunks: chunks.len(),
        };
        if let Some(key) = outbound.delivery_id.as_deref() {
            self.delivery_acks.insert(key.to_string(), ack.clone());
            self.delivery_order.push_back(key.to_string());
            let capacity = self.config.dedupe_capacity.max(1);
            while self.delivery_order.len() > capacity {
                if let Some(oldest) = self.delivery_order.pop_front() {
                    self.delivery_acks.remove(&oldest);
                }
            }
        }
        Ok(ack)
    }
}

fn smtp_read_reply(reader: &mut BufReader<TcpStream>) -> Result<(u16, String), DeliveryError> {
    let mut full = String::new();
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| DeliveryError::Transport(format!("SMTP read: {error}")))?;
        if read == 0 {
            return Err(DeliveryError::Transport("SMTP connection closed".into()));
        }
        full.push_str(&line);
        let bytes = line.as_bytes();
        if bytes.len() >= 4 && bytes[3] == b' ' {
            let code: u16 = line[..3]
                .parse()
                .map_err(|_| DeliveryError::Transport("SMTP malformed reply".into()))?;
            return Ok((code, full));
        }
        if bytes.len() < 4 {
            return Err(DeliveryError::Transport("SMTP malformed reply".into()));
        }
    }
}

fn smtp_expect(
    reader: &mut BufReader<TcpStream>,
    writer: &mut TcpStream,
    command: &str,
    allowed: &[u16],
) -> Result<u16, DeliveryError> {
    writer
        .write_all(command.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|error| DeliveryError::Transport(format!("SMTP write: {error}")))?;
    let (code, text) = smtp_read_reply(reader)?;
    if allowed.contains(&code) {
        return Ok(code);
    }
    if (500..600).contains(&code) {
        Err(DeliveryError::Permanent {
            status: code,
            body: text.trim().to_string(),
        })
    } else {
        Err(DeliveryError::ServerError {
            status: code,
            attempts: 1,
            body: text.trim().to_string(),
        })
    }
}

fn smtp_send(
    host: &str,
    port: u16,
    from: &str,
    to: &str,
    message: &str,
    timeout: Duration,
) -> Result<(), DeliveryError> {
    let address = format!("{host}:{port}");
    let addresses: Vec<_> = address
        .to_socket_addrs()
        .map_err(|error| DeliveryError::Transport(format!("resolve SMTP host: {error}")))?
        .collect();
    let mut stream = None;
    let mut last_error = None;
    for candidate in addresses {
        match TcpStream::connect_timeout(&candidate, timeout) {
            Ok(value) => {
                stream = Some(value);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let stream = stream.ok_or_else(|| {
        DeliveryError::Transport(format!(
            "connect SMTP host: {}",
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "no address".into())
        ))
    })?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let mut writer = stream
        .try_clone()
        .map_err(|error| DeliveryError::Transport(format!("SMTP clone: {error}")))?;
    let mut reader = BufReader::new(stream);
    let (code, text) = smtp_read_reply(&mut reader)?;
    if code != 220 {
        return Err(DeliveryError::Permanent {
            status: code,
            body: text.trim().to_string(),
        });
    }
    smtp_expect(&mut reader, &mut writer, "EHLO localhost\r\n", &[250])?;
    smtp_expect(
        &mut reader,
        &mut writer,
        &format!("MAIL FROM:<{from}>\r\n"),
        &[250],
    )?;
    smtp_expect(
        &mut reader,
        &mut writer,
        &format!("RCPT TO:<{to}>\r\n"),
        &[250, 251],
    )?;
    smtp_expect(&mut reader, &mut writer, "DATA\r\n", &[354])?;
    let mut data = String::with_capacity(message.len() + 8);
    for line in message.split("\r\n") {
        if line.starts_with('.') {
            data.push('.');
        }
        data.push_str(line);
        data.push_str("\r\n");
    }
    if !message.ends_with("\r\n") {
        // split above already emitted a line terminator.
    }
    data.push_str(".\r\n");
    writer
        .write_all(data.as_bytes())
        .and_then(|_| writer.flush())
        .map_err(|error| DeliveryError::Transport(format!("SMTP DATA write: {error}")))?;
    let (code, text) = smtp_read_reply(&mut reader)?;
    if code != 250 {
        return if (500..600).contains(&code) {
            Err(DeliveryError::Permanent {
                status: code,
                body: text.trim().to_string(),
            })
        } else {
            Err(DeliveryError::ServerError {
                status: code,
                attempts: 1,
                body: text.trim().to_string(),
            })
        };
    }
    let _ = writer.write_all(b"QUIT\r\n");
    let _ = writer.flush();
    Ok(())
}

// ---------------------------------------------------------------------------
// Shared blocking HTTP transport for platform adapters (owned here, reused by
// whatsapp/signal/matrix modules through `super::webhook::http_request`).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub(crate) struct HttpEndpoint {
    pub secure: bool,
    pub host: String,
    pub port: u16,
    pub prefix: String,
}

pub(crate) fn parse_http_endpoint(api_base: &str) -> Result<HttpEndpoint, DeliveryError> {
    let base = api_base.trim().trim_end_matches('/');
    let (scheme, rest) = base
        .split_once("://")
        .ok_or_else(|| DeliveryError::InvalidMessage(format!("invalid api_base: {api_base}")))?;
    let secure = match scheme.to_ascii_lowercase().as_str() {
        "http" => false,
        "https" => true,
        _ => {
            return Err(DeliveryError::InvalidMessage(format!(
                "invalid api_base scheme: {scheme}"
            )))
        }
    };
    let (authority, path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let close = stripped
            .find(']')
            .ok_or_else(|| DeliveryError::InvalidMessage("invalid IPv6 authority".into()))?;
        let host = stripped[..close].to_string();
        let after = &stripped[close + 1..];
        let port = if let Some(port) = after.strip_prefix(':') {
            port.parse::<u16>()
                .map_err(|_| DeliveryError::InvalidMessage("invalid port".into()))?
        } else if secure {
            443
        } else {
            80
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        let port = port
            .parse::<u16>()
            .map_err(|_| DeliveryError::InvalidMessage("invalid port".into()))?;
        (host.to_string(), port)
    } else {
        (authority.to_string(), if secure { 443 } else { 80 })
    };
    if host.is_empty() {
        return Err(DeliveryError::InvalidMessage(
            "api_base host is empty".into(),
        ));
    }
    if !secure
        && !matches!(
            host.to_ascii_lowercase().as_str(),
            "127.0.0.1" | "localhost" | "::1"
        )
    {
        return Err(DeliveryError::UnsupportedTransport(
            "plain HTTP is restricted to loopback hosts".into(),
        ));
    }
    Ok(HttpEndpoint {
        secure,
        host,
        port,
        prefix: path.to_string(),
    })
}

pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

fn read_http_line<R: BufRead>(reader: &mut R) -> std::io::Result<String> {
    let mut line = String::new();
    let read = reader.read_line(&mut line)?;
    if read == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "connection closed",
        ));
    }
    Ok(line)
}

pub(crate) fn http_request(
    method: &str,
    api_base: &str,
    path: &str,
    headers: &[(String, String)],
    body: Option<&str>,
    timeout: Duration,
) -> Result<HttpResponse, DeliveryError> {
    let endpoint = parse_http_endpoint(api_base)?;
    let address = format!("{}:{}", endpoint.host, endpoint.port);
    let mut tcp = None;
    let mut last_error = None;
    for candidate in std::net::ToSocketAddrs::to_socket_addrs(&address)
        .map_err(|error| DeliveryError::Transport(format!("resolve host: {error}")))?
    {
        match TcpStream::connect_timeout(&candidate, timeout) {
            Ok(stream) => {
                tcp = Some(stream);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let tcp = tcp.ok_or_else(|| {
        DeliveryError::Transport(format!(
            "connect host: {}",
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "no address".into())
        ))
    })?;
    let mut stream =
        crate::tls::HttpStream::establish(endpoint.secure, tcp, &endpoint.host, timeout, None)
            .map_err(|error| DeliveryError::Transport(error.to_string()))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let full_path = format!("{}{}", endpoint.prefix, path);
    let mut request = format!(
        "{method} {full_path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\n",
        endpoint.host, endpoint.port
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    let body_bytes = body.map(str::as_bytes);
    if let Some(bytes) = body_bytes {
        request.push_str(&format!("Content-Length: {}\r\n", bytes.len()));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .map_err(|error| DeliveryError::Transport(format!("write request: {error}")))?;
    if let Some(bytes) = body_bytes {
        stream
            .write_all(bytes)
            .map_err(|error| DeliveryError::Transport(format!("write body: {error}")))?;
    }
    stream
        .flush()
        .map_err(|error| DeliveryError::Transport(format!("flush request: {error}")))?;
    let mut reader = BufReader::new(stream);
    let status_line = read_http_line(&mut reader)
        .map_err(|error| DeliveryError::Transport(format!("read status: {error}")))?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| DeliveryError::Transport("malformed HTTP status line".into()))?;
    let mut response_headers = Vec::new();
    loop {
        let line = read_http_line(&mut reader)
            .map_err(|error| DeliveryError::Transport(format!("read header: {error}")))?;
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':') {
            response_headers.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    let mut response_body = String::new();
    let chunked = response_headers.iter().any(|(name, value)| {
        name.eq_ignore_ascii_case("Transfer-Encoding")
            && value.to_ascii_lowercase().contains("chunked")
    });
    if chunked {
        loop {
            let size_line = read_http_line(&mut reader)
                .map_err(|error| DeliveryError::Transport(format!("read chunk size: {error}")))?;
            let size = usize::from_str_radix(size_line.trim().split(';').next().unwrap_or(""), 16)
                .map_err(|_| DeliveryError::Transport("malformed chunk size".into()))?;
            if size == 0 {
                let _ = read_http_line(&mut reader);
                break;
            }
            let mut chunk = vec![0u8; size];
            reader
                .read_exact(&mut chunk)
                .map_err(|error| DeliveryError::Transport(format!("read chunk: {error}")))?;
            response_body.push_str(&String::from_utf8_lossy(&chunk));
            let _ = read_http_line(&mut reader);
        }
    } else if let Some(length) = response_headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
    {
        let mut bytes = vec![0u8; length];
        reader
            .read_exact(&mut bytes)
            .map_err(|error| DeliveryError::Transport(format!("read body: {error}")))?;
        response_body = String::from_utf8_lossy(&bytes).to_string();
    } else {
        let mut bytes = Vec::new();
        reader
            .read_to_end(&mut bytes)
            .map_err(|error| DeliveryError::Transport(format!("read body: {error}")))?;
        response_body = String::from_utf8_lossy(&bytes).to_string();
    }
    Ok(HttpResponse {
        status,
        headers: response_headers,
        body: response_body,
    })
}
