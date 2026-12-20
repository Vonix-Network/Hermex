//! Profile-scoped encrypted vault store (`<profile_home>/vault/vault.json.enc`).
//!
//! On-disk format matches the Python oracle's `agent/vault_store.py`: a Fernet token
//! (urlsafe-base64 `0x80 || timestamp || IV || AES-128-CBC(PKCS7(json)) || HMAC-SHA256`)
//! encrypted with the urlsafe-base64 32-byte key in `vault.key` (0600). AES-128 and the
//! HMAC are implemented here because the crate's dependency set has neither cipher crate.

use crate::home::ProfileHome;
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

const VAULT_KINDS: [&str; 3] = ["login", "payment", "address"];
const LOGIN_IDENTIFIER_TYPES: [&str; 3] = ["email", "phone", "username"];
const PAYMENT_FIELDS: [&str; 6] = [
    "card_number",
    "cardholder_name",
    "exp_month",
    "exp_year",
    "cvc",
    "billing_postal_code",
];
const ADDRESS_FIELDS: [&str; 6] = [
    "address_line1",
    "address_line2",
    "city",
    "state",
    "postal_code",
    "country",
];
const PAYMENT_REQUIRED: [&str; 4] = ["card_number", "exp_month", "exp_year", "cvc"];
const ADDRESS_REQUIRED: [&str; 4] = ["address_line1", "city", "postal_code", "country"];
const OTP_ALGOS: [&str; 3] = ["SHA1", "SHA256", "SHA512"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VaultError {
    Message(String),
    Conflict(String),
}

impl VaultError {
    fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

impl std::fmt::Display for VaultError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Message(message) | Self::Conflict(message) => f.write_str(message),
        }
    }
}

fn io_err(error: io::Error) -> VaultError {
    VaultError::msg(error.to_string())
}

// ---------------------------------------------------------------------------
// Locking and layout
// ---------------------------------------------------------------------------

static PROCESS_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

fn process_lock() -> &'static Mutex<()> {
    &PROCESS_LOCK
}

struct VaultLock {
    _guard: MutexGuard<'static, ()>,
    _file: fs::File,
}

fn vault_dir(home: &ProfileHome) -> PathBuf {
    home.home.join("vault")
}

struct Layout {
    base: PathBuf,
    vault: PathBuf,
    key: PathBuf,
    lock: PathBuf,
}

impl Layout {
    fn new(home: &ProfileHome) -> Self {
        let base = vault_dir(home);
        Self {
            vault: base.join("vault.json.enc"),
            key: base.join("vault.key"),
            lock: base.join(".vault.lock"),
            base,
        }
    }
}

fn lock_vault(home: &ProfileHome) -> Result<(VaultLock, Layout), VaultError> {
    let guard = process_lock()
        .lock()
        .map_err(|_| VaultError::msg("vault lock is poisoned"))?;
    let layout = Layout::new(home);
    crate::home::ensure_private_tree(&layout.base, Some(&layout.base))
        .map_err(|error| VaultError::msg(error.to_string()))?;
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&layout.lock)
        .map_err(io_err)?;
    #[cfg(target_os = "linux")]
    {
        rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive).map_err(|error| {
            VaultError::msg(io::Error::from_raw_os_error(error.raw_os_error()).to_string())
        })?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No portable cross-process lock in the dependency set outside Linux. The process mutex
        // and atomic rename still keep a single writer from tearing the ciphertext.
    }
    Ok((
        VaultLock {
            _guard: guard,
            _file: file,
        },
        layout,
    ))
}

fn has_ciphertext(path: &Path) -> bool {
    fs::metadata(path)
        .map(|meta| meta.len() > 0)
        .unwrap_or(false)
}

fn decode_key(text: &[u8]) -> Result<[u8; 32], VaultError> {
    let trimmed = std::str::from_utf8(text)
        .map_err(|_| VaultError::msg("vault.key is not a valid Fernet key"))?
        .trim();
    let raw = URL_SAFE_NO_PAD
        .decode(trimmed.trim_end_matches('='))
        .map_err(|_| VaultError::msg("vault.key is not a valid Fernet key"))?;
    let key: [u8; 32] = raw
        .try_into()
        .map_err(|_| VaultError::msg("vault.key is not a valid Fernet key"))?;
    Ok(key)
}

fn load_key(layout: &Layout, create: bool) -> Result<Option<[u8; 32]>, VaultError> {
    if layout.key.exists() {
        let bytes = fs::read(&layout.key).map_err(io_err)?;
        return Ok(Some(decode_key(&bytes)?));
    }
    if has_ciphertext(&layout.vault) {
        return Err(VaultError::msg(format!(
            "The vault key could not be found ({} is missing). vault.json.enc in {} was left untouched.",
            layout.key.display(),
            layout.base.display()
        )));
    }
    if !create {
        return Ok(None);
    }
    let mut key = [0u8; 32];
    use rand::RngCore;
    rand::rngs::OsRng.fill_bytes(&mut key);
    let encoded = URL_SAFE.encode(key);
    crate::util::atomic::write_atomic(&layout.key, encoded.as_bytes()).map_err(io_err)?;
    Ok(Some(key))
}

fn read_items(layout: &Layout) -> Result<Vec<Value>, VaultError> {
    if !has_ciphertext(&layout.vault) {
        return Ok(Vec::new());
    }
    let blob = fs::read(&layout.vault).map_err(io_err)?;
    let key = load_key(layout, false)?.ok_or_else(|| {
        VaultError::msg(format!(
            "The vault key could not be found ({} is missing). vault.json.enc in {} was left untouched.",
            layout.key.display(),
            layout.base.display()
        ))
    })?;
    let plaintext = fernet_decrypt(&key, &blob).map_err(|_| {
        VaultError::msg("vault file could not be decrypted (key mismatch or corruption)")
    })?;
    let data: Value = serde_json::from_slice(&plaintext)
        .map_err(|_| VaultError::msg("vault file is corrupted (invalid JSON)"))?;
    let Some(object) = data.as_object() else {
        return Err(VaultError::msg(
            "vault file is corrupted (unexpected shape)",
        ));
    };
    match object.get("items") {
        Some(Value::Array(items)) => Ok(items.clone()),
        _ => Ok(Vec::new()),
    }
}

fn write_items(layout: &Layout, items: &[Value]) -> Result<(), VaultError> {
    let key = load_key(layout, true)?.ok_or_else(|| VaultError::msg("vault key unavailable"))?;
    let payload = serde_json::to_vec(&json!({"version": 1, "items": items}))
        .map_err(|error| VaultError::msg(format!("cannot serialize vault: {error}")))?;
    let blob = fernet_encrypt(&key, &payload)?;
    crate::util::atomic::write_atomic(&layout.vault, &blob).map_err(io_err)
}

// ---------------------------------------------------------------------------
// Public operations (called from `compat.rs`)
// ---------------------------------------------------------------------------

pub(crate) fn list_items(home: &ProfileHome) -> Result<Vec<Value>, VaultError> {
    let (_lock, layout) = lock_vault(home)?;
    let items = read_items(&layout)?;
    Ok(items.iter().map(meta_from_record).collect())
}

pub(crate) fn add_item(
    home: &ProfileHome,
    params: &Map<String, Value>,
) -> Result<String, VaultError> {
    let secret = match params.get("secret") {
        Some(Value::Object(secret)) if !secret.is_empty() => secret,
        _ => return Err(VaultError::msg("secret payload is required")),
    };
    let kind = py_text(params.get("kind")).trim().to_owned();
    let label = py_text(params.get("label"));
    let origin = match params.get("origin") {
        None | Some(Value::Null) => None,
        Some(value) => Some(py_text(Some(value))),
    };
    let fields = validate(kind.as_str(), &label, secret, origin.as_deref())?;
    let id = new_item_id();
    let mut record = Map::new();
    record.insert("id".into(), json!(id));
    record.insert("kind".into(), json!(kind));
    for (name, value) in fields {
        record.insert(name.to_owned(), value);
    }
    record.insert("created_at".into(), json!(now_iso8601()));
    let (_lock, layout) = lock_vault(home)?;
    let mut items = read_items(&layout)?;
    items.push(Value::Object(record));
    write_items(&layout, &items)?;
    Ok(id)
}

pub(crate) fn update_item(
    home: &ProfileHome,
    params: &Map<String, Value>,
) -> Result<String, VaultError> {
    let item_id = py_text(params.get("id"));
    if item_id.is_empty() {
        return Err(VaultError::msg("id is required"));
    }
    let secret_updates = match params.get("secret") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(secret)) => secret.clone(),
        Some(_) => return Err(VaultError::msg("secret must be an object")),
    };
    let label = match params.get("label") {
        None | Some(Value::Null) => None,
        Some(value) => Some(py_text(Some(value))),
    };
    let origin = match params.get("origin") {
        None | Some(Value::Null) => None,
        Some(value) => Some(py_text(Some(value))),
    };
    let expected_revision = match params.get("expected_revision") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.clone()),
    };

    let (_lock, layout) = lock_vault(home)?;
    let mut items = read_items(&layout)?;
    let index = items
        .iter()
        .position(|record| record.get("id").and_then(Value::as_str) == Some(item_id.as_str()))
        .ok_or_else(|| VaultError::msg(format!("no vault item with id '{item_id}'")))?;
    let rec = items[index]
        .as_object()
        .cloned()
        .ok_or_else(|| VaultError::msg("vault record is corrupted"))?;
    let revision = rec.get("revision").and_then(Value::as_i64).unwrap_or(0);
    if let Some(expected) = expected_revision {
        let matches = match expected {
            Value::Number(number) => number.as_i64() == Some(revision),
            Value::Bool(flag) => i64::from(flag) == revision,
            _ => false,
        };
        if !matches {
            return Err(VaultError::Conflict(
                "This item changed. Reopen it before saving.".to_owned(),
            ));
        }
    }
    let kind = rec
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut merged = rec
        .get("secret")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if kind == "login" {
        merged.insert(
            "identifier_type".into(),
            rec.get("identifier_type").cloned().unwrap_or(Value::Null),
        );
        merged.insert(
            "identifier".into(),
            rec.get("identifier").cloned().unwrap_or(Value::Null),
        );
    }
    for (key, value) in secret_updates {
        let empty = value.is_null() || matches!(&value, Value::String(text) if text.is_empty());
        if empty {
            if key == "identifier" || key == "password" {
                merged.insert(key, json!(""));
            } else {
                merged.remove(&key);
            }
        } else {
            merged.insert(key, value);
        }
    }
    let label_value = match label {
        Some(label) => label,
        None => rec
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
    };
    let origin_value = match origin {
        Some(origin) => Some(origin),
        None => rec.get("origin").and_then(Value::as_str).map(str::to_owned),
    };
    let fields = validate(&kind, &label_value, &merged, origin_value.as_deref())?;
    let mut updated = rec;
    for (name, value) in fields {
        updated.insert(name.to_owned(), value);
    }
    updated.insert("revision".into(), json!(revision + 1));
    updated.insert("updated_at".into(), json!(now_iso8601()));
    items[index] = Value::Object(updated);
    write_items(&layout, &items)?;
    Ok(item_id)
}

pub(crate) fn remove_item(home: &ProfileHome, item_id: &str) -> Result<bool, VaultError> {
    let (_lock, layout) = lock_vault(home)?;
    let items = read_items(&layout)?;
    let before = items.len();
    let remaining: Vec<Value> = items
        .into_iter()
        .filter(|record| record.get("id").and_then(Value::as_str) != Some(item_id))
        .collect();
    if remaining.len() == before {
        return Ok(false);
    }
    write_items(&layout, &remaining)?;
    Ok(true)
}

pub(crate) fn scrub_secret_from_text(text: &str, secret: &Map<String, Value>) -> String {
    let mut scrubbed = text.to_owned();
    for value in secret.values() {
        if let Value::String(value) = value {
            if value.chars().count() >= 3 && scrubbed.contains(value.as_str()) {
                scrubbed = scrubbed.replace(value.as_str(), "[REDACTED]");
            }
        }
    }
    scrub_password_echoes(&scrubbed)
}

/// Collapse `password=...` / `password: ...` tokens like the oracle's regex scrub.
fn scrub_password_echoes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        if text[index..].starts_with("password") {
            let mut cursor = index + "password".len();
            if cursor < bytes.len() && (bytes[cursor] == b'\'' || bytes[cursor] == b'"') {
                cursor += 1;
            }
            let mut saw_sep = false;
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            if cursor < bytes.len() && matches!(bytes[cursor], b':' | b'=') {
                saw_sep = true;
                cursor += 1;
            }
            while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t') {
                cursor += 1;
            }
            if saw_sep {
                out.push_str(&text[index..cursor]);
                out.push_str("[REDACTED]");
                while cursor < bytes.len() && !bytes[cursor].is_ascii_whitespace() {
                    cursor += 1;
                }
                index = cursor;
                continue;
            }
        }
        let ch = text[index..].chars().next().unwrap();
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn new_item_id() -> String {
    use rand::RngCore;
    let mut bytes = [0u8; 6];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    let mut id = String::from("vault_");
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

fn now_iso8601() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Micros, false)
}

fn meta_from_record(record: &Value) -> Value {
    let mut out = Map::new();
    let get_str = |key: &str| record.get(key).and_then(Value::as_str).unwrap_or("");
    out.insert("id".into(), json!(get_str("id")));
    out.insert("kind".into(), json!(get_str("kind")));
    out.insert("label".into(), json!(get_str("label")));
    out.insert(
        "origin".into(),
        match record.get("origin") {
            Some(Value::String(origin)) => json!(origin),
            _ => Value::Null,
        },
    );
    out.insert("created_at".into(), json!(get_str("created_at")));
    out.insert(
        "revision".into(),
        json!(record.get("revision").and_then(Value::as_i64).unwrap_or(0)),
    );
    let identifier = record
        .get("identifier")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty());
    if let Some(identifier) = identifier {
        out.insert("identifier".into(), json!(identifier));
        out.insert(
            "identifier_type".into(),
            match record.get("identifier_type") {
                Some(Value::String(kind)) => json!(kind),
                _ => Value::Null,
            },
        );
    }
    let has_otp = record
        .get("secret")
        .and_then(Value::as_object)
        .and_then(|secret| secret.get("otp_secret"))
        .is_some_and(truthy);
    if has_otp {
        out.insert("has_otp".into(), json!(true));
    }
    Value::Object(out)
}

// ---------------------------------------------------------------------------
// Validation (mirrors `VaultStore._validated`)
// ---------------------------------------------------------------------------

fn validate(
    kind: &str,
    label: &str,
    secret: &Map<String, Value>,
    origin: Option<&str>,
) -> Result<Vec<(&'static str, Value)>, VaultError> {
    if !VAULT_KINDS.contains(&kind) {
        return Err(VaultError::msg(format!(
            "unknown vault kind '{kind}' (expected one of ('login', 'payment', 'address'))"
        )));
    }
    let label = label.trim();
    if label.is_empty() {
        return Err(VaultError::msg("label is required"));
    }
    let mut norm_origin: Option<String> = None;
    let mut identifier: Option<String> = None;
    let mut identifier_type: Option<String> = None;
    let mut secret = secret.clone();
    if kind == "login" {
        let origin = origin.filter(|value| !value.is_empty());
        let Some(origin) = origin else {
            return Err(VaultError::msg("origin is required for login items"));
        };
        norm_origin = Some(normalize_origin(origin)?);
        let id_type = secret.remove("identifier_type").unwrap_or(Value::Null);
        let Some(id_type) = id_type
            .as_str()
            .filter(|value| LOGIN_IDENTIFIER_TYPES.contains(value))
        else {
            return Err(VaultError::msg(
                "identifier_type must be one of ('email', 'phone', 'username')",
            ));
        };
        identifier_type = Some(id_type.to_owned());
        let identifier_text = secret
            .remove("identifier")
            .map(|value| py_text_owned(&value))
            .unwrap_or_default();
        let identifier_text = identifier_text.trim().to_owned();
        let password = secret.get("password").filter(|value| truthy(value));
        if identifier_text.is_empty() || password.is_none() {
            return Err(VaultError::msg(
                "login items require identifier and password",
            ));
        }
        identifier = Some(identifier_text);
        let otp_secret = normalize_otp_secret(
            &secret
                .get("otp_secret")
                .map(py_text_owned)
                .unwrap_or_default(),
        )?;
        let mut clean = Map::new();
        clean.insert("password".into(), password.cloned().unwrap());
        if !otp_secret.is_empty() {
            clean.insert("otp_secret".into(), json!(otp_secret));
        }
        secret = clean;
    } else {
        let allowed: &[&str] = if kind == "payment" {
            &PAYMENT_FIELDS
        } else {
            &ADDRESS_FIELDS
        };
        let required: &[&str] = if kind == "payment" {
            &PAYMENT_REQUIRED
        } else {
            &ADDRESS_REQUIRED
        };
        let mut clean = Map::new();
        for (key, value) in &secret {
            if !allowed.contains(&key.as_str()) {
                continue;
            }
            let text = py_text_owned(value);
            if !text.trim().is_empty() {
                clean.insert(key.clone(), json!(text));
            }
        }
        let missing: Vec<&str> = required
            .iter()
            .copied()
            .filter(|field| !clean.contains_key(*field))
            .collect();
        if !missing.is_empty() {
            return Err(VaultError::msg(format!(
                "{kind} items require {}",
                missing.join(", ")
            )));
        }
        if let Some(origin) = origin.filter(|value| !value.is_empty()) {
            norm_origin = Some(normalize_origin(origin)?);
        }
        secret = clean;
    }
    Ok(vec![
        ("label", json!(label)),
        (
            "origin",
            norm_origin.map(Value::String).unwrap_or(Value::Null),
        ),
        (
            "identifier_type",
            identifier_type.map(Value::String).unwrap_or(Value::Null),
        ),
        (
            "identifier",
            identifier.map(Value::String).unwrap_or(Value::Null),
        ),
        ("secret", Value::Object(secret)),
    ])
}

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|value| value != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(map) => !map.is_empty(),
    }
}

fn py_text(value: Option<&Value>) -> String {
    value.map(py_text_owned).unwrap_or_default()
}

fn py_text_owned(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Origin normalization (mirrors `agent/vault_store.py::normalize_origin`)
// ---------------------------------------------------------------------------

fn normalize_origin(raw: &str) -> Result<String, VaultError> {
    let value = raw.trim();
    if value.is_empty() {
        return Err(VaultError::msg("origin is required"));
    }
    if !value.contains("://") {
        return Err(VaultError::msg(format!(
            "origin must include a scheme (got '{value}')"
        )));
    }
    let (scheme_raw, rest) = value.split_once("://").unwrap();
    let scheme = scheme_raw.trim().to_ascii_lowercase();
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    if scheme.is_empty() || host_port.is_empty() || host_port.starts_with(':') {
        return Err(VaultError::msg(format!(
            "could not parse origin from '{value}'"
        )));
    }
    let (host, port) = if let Some(after_bracket) = host_port.strip_prefix('[') {
        let Some(close) = after_bracket.find(']') else {
            return Err(VaultError::msg(format!(
                "could not parse origin from '{value}'"
            )));
        };
        let inside = &after_bracket[..close];
        let address: std::net::Ipv6Addr = inside
            .parse()
            .map_err(|_| VaultError::msg(format!("could not parse origin from '{value}'")))?;
        let host = format!("[{}]", serialized_ipv6(&address));
        let suffix = &after_bracket[close + 1..];
        let port = if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port.to_owned())
        } else {
            return Err(VaultError::msg(format!(
                "could not parse origin from '{value}'"
            )));
        };
        (host, port)
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        if host.contains(':') {
            return Err(VaultError::msg(format!(
                "could not parse origin from '{value}'"
            )));
        }
        // A colon after a non-IPv6 host is always a port separator; non-digits are an invalid port.
        (host.to_ascii_lowercase(), Some(port.to_owned()))
    } else {
        (host_port.to_ascii_lowercase(), None)
    };
    if host.is_empty() {
        return Err(VaultError::msg(format!(
            "could not parse origin from '{value}'"
        )));
    }
    let port = match port {
        None => None,
        Some(port) => {
            if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(VaultError::msg(format!("invalid port in origin '{value}'")));
            }
            let parsed: u32 = port
                .parse()
                .map_err(|_| VaultError::msg(format!("invalid port in origin '{value}'")))?;
            if parsed > 65535 {
                return Err(VaultError::msg(format!("invalid port in origin '{value}'")));
            }
            Some(parsed)
        }
    };
    let default_port = match scheme.as_str() {
        "http" => Some(80),
        "https" => Some(443),
        _ => None,
    };
    match port {
        None => Ok(format!("{scheme}://{host}")),
        Some(port) if Some(port) == default_port => Ok(format!("{scheme}://{host}")),
        Some(port) => Ok(format!("{scheme}://{host}:{port}")),
    }
}

fn serialized_ipv6(address: &std::net::Ipv6Addr) -> String {
    let segments = address.segments();
    let mut best_start = 0usize;
    let mut best_len = 1usize;
    let mut index = 0usize;
    while index < 8 {
        if segments[index] != 0 {
            index += 1;
            continue;
        }
        let start = index;
        while index < 8 && segments[index] == 0 {
            index += 1;
        }
        let length = index - start;
        if length > best_len {
            best_start = start;
            best_len = length;
        }
    }
    let mut out = String::new();
    let mut position = 0usize;
    while position < 8 {
        if best_len >= 2 && position == best_start {
            out.push_str("::");
            position += best_len;
            continue;
        }
        if !out.is_empty() && !out.ends_with(':') {
            out.push(':');
        }
        out.push_str(&format!("{:x}", segments[position]));
        position += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// OTP canonicalization (mirrors `agent/vault_store.py::normalize_otp_secret`)
// ---------------------------------------------------------------------------

fn normalize_otp_secret(raw: &str) -> Result<String, VaultError> {
    let mut value = raw.trim().to_owned();
    if value.is_empty() {
        return Ok(String::new());
    }
    let mut digits: i64 = 6;
    let mut period: i64 = 30;
    let mut algo = "SHA1".to_owned();
    if value.contains('|') {
        let params: Vec<&str> = value.split('|').collect();
        if params.len() != 4
            || params[0].is_empty()
            || !params[0].chars().all(is_base32_letter)
            || params[1].is_empty()
            || !params[1].chars().all(|ch| ch.is_ascii_digit())
            || params[2].is_empty()
            || !params[2].chars().all(|ch| ch.is_ascii_digit())
            || params[3].is_empty()
            || !params[3].chars().all(|ch| ch.is_ascii_alphanumeric())
        {
            return Err(VaultError::msg(
                "authenticator key must be a base32 secret or an otpauth:// URI",
            ));
        }
        digits = params[1].parse().unwrap_or(i64::MAX);
        period = params[2].parse().unwrap_or(i64::MAX);
        algo = params[3].to_ascii_uppercase();
        if !(6..=8).contains(&digits) || period <= 0 || !OTP_ALGOS.contains(&algo.as_str()) {
            return Err(VaultError::msg(
                "unsupported authenticator parameters (digits 6-8, period > 0, SHA1/SHA256/SHA512)",
            ));
        }
        value = params[0].to_owned();
    } else if value.to_ascii_lowercase().starts_with("otpauth://") {
        let after = &value["otpauth://".len()..];
        let without_fragment = after.split('#').next().unwrap_or("");
        let (before_query, query) = without_fragment
            .split_once('?')
            .map(|(head, query)| (head, query))
            .unwrap_or((without_fragment, ""));
        let netloc = before_query.split('/').next().unwrap_or("");
        if !netloc.eq_ignore_ascii_case("totp") {
            return Err(VaultError::msg(
                "only otpauth://totp links are supported (counter-based HOTP is not)",
            ));
        }
        let mut secret: Option<String> = None;
        let mut digits_raw: Option<String> = None;
        let mut period_raw: Option<String> = None;
        let mut algo_raw: Option<String> = None;
        let mut seen: BTreeSet<String> = BTreeSet::new();
        for pair in query.split('&') {
            let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
            if value.is_empty() {
                continue;
            }
            let key = percent_decode(key).to_ascii_lowercase();
            if !seen.insert(key.clone()) {
                continue;
            }
            let value = percent_decode(value);
            match key.as_str() {
                "secret" => secret = Some(value),
                "digits" => digits_raw = Some(value),
                "period" => period_raw = Some(value),
                "algorithm" => algo_raw = Some(value),
                _ => {}
            }
        }
        value = secret.unwrap_or_default();
        if let Some(raw_digits) = digits_raw {
            digits = raw_digits
                .trim()
                .parse()
                .map_err(|_| VaultError::msg("otpauth:// digits/period must be integers"))?;
        }
        if let Some(raw_period) = period_raw {
            period = raw_period
                .trim()
                .parse()
                .map_err(|_| VaultError::msg("otpauth:// digits/period must be integers"))?;
        }
        if let Some(raw_algo) = algo_raw {
            algo = raw_algo.to_ascii_uppercase().replace('-', "");
        }
        if !(6..=8).contains(&digits) || period <= 0 || !OTP_ALGOS.contains(&algo.as_str()) {
            return Err(VaultError::msg(
                "unsupported otpauth:// parameters (digits 6-8, period > 0, SHA1/SHA256/SHA512)",
            ));
        }
    }
    let seed = normalize_seed(&value);
    if seed.is_empty() || !seed.chars().all(is_base32_letter) {
        return Err(VaultError::msg(
            "authenticator key must be a base32 secret or an otpauth:// URI",
        ));
    }
    if digits == 6 && period == 30 && algo == "SHA1" {
        Ok(seed)
    } else {
        Ok(format!("{seed}|{digits}|{period}|{algo}"))
    }
}

fn is_base32_letter(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ('2'..='7').contains(&ch)
}

fn normalize_seed(raw: &str) -> String {
    let mut filtered = String::new();
    for ch in raw.chars() {
        if ch.is_whitespace() || ch == '-' {
            continue;
        }
        filtered.push(ch.to_ascii_uppercase());
    }
    filtered.trim_end_matches('=').to_owned()
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hi = hex_nibble(bytes[index + 1]);
                let lo = hex_nibble(bytes[index + 2]);
                if let (Some(hi), Some(lo)) = (hi, lo) {
                    out.push((hi << 4) | lo);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
            }
            b'+' => out.push(b' '),
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Fernet (AES-128-CBC + HMAC-SHA256), compatible with Python's `cryptography`
// ---------------------------------------------------------------------------

const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

const fn invert_sbox() -> [u8; 256] {
    let mut inverse = [0u8; 256];
    let mut index = 0usize;
    while index < 256 {
        inverse[SBOX[index] as usize] = index as u8;
        index += 1;
    }
    inverse
}

const INV_SBOX: [u8; 256] = invert_sbox();

struct Aes128 {
    round_keys: [u8; 176],
}

impl Aes128 {
    fn new(key: &[u8; 16]) -> Self {
        const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
        let mut round_keys = [0u8; 176];
        round_keys[..16].copy_from_slice(key);
        let mut bytes = 16usize;
        let mut rcon_index = 0usize;
        while bytes < 176 {
            let mut temp = [
                round_keys[bytes - 4],
                round_keys[bytes - 3],
                round_keys[bytes - 2],
                round_keys[bytes - 1],
            ];
            if bytes % 16 == 0 {
                temp = [
                    SBOX[temp[1] as usize] ^ RCON[rcon_index],
                    SBOX[temp[2] as usize],
                    SBOX[temp[3] as usize],
                    SBOX[temp[0] as usize],
                ];
                rcon_index += 1;
            }
            for offset in 0..4 {
                round_keys[bytes + offset] = round_keys[bytes - 16 + offset] ^ temp[offset];
            }
            bytes += 4;
        }
        Self { round_keys }
    }

    fn add_round_key(&self, state: &mut [u8; 16], round: usize) {
        let base = round * 16;
        for index in 0..16 {
            state[index] ^= self.round_keys[base + index];
        }
    }

    fn encrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = *block;
        self.add_round_key(&mut state, 0);
        for round in 1..=10 {
            for byte in &mut state {
                *byte = SBOX[*byte as usize];
            }
            shift_rows(&mut state);
            if round != 10 {
                mix_columns(&mut state);
            }
            self.add_round_key(&mut state, round);
        }
        state
    }

    fn decrypt_block(&self, block: &[u8; 16]) -> [u8; 16] {
        let mut state = *block;
        self.add_round_key(&mut state, 10);
        for round in (1..10).rev() {
            inv_shift_rows(&mut state);
            for byte in &mut state {
                *byte = INV_SBOX[*byte as usize];
            }
            self.add_round_key(&mut state, round);
            inv_mix_columns(&mut state);
        }
        inv_shift_rows(&mut state);
        for byte in &mut state {
            *byte = INV_SBOX[*byte as usize];
        }
        self.add_round_key(&mut state, 0);
        state
    }
}

fn shift_rows(state: &mut [u8; 16]) {
    let original = *state;
    state[0] = original[0];
    state[4] = original[4];
    state[8] = original[8];
    state[12] = original[12];
    state[1] = original[5];
    state[5] = original[9];
    state[9] = original[13];
    state[13] = original[1];
    state[2] = original[10];
    state[6] = original[14];
    state[10] = original[2];
    state[14] = original[6];
    state[3] = original[15];
    state[7] = original[3];
    state[11] = original[7];
    state[15] = original[11];
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    let original = *state;
    state[0] = original[0];
    state[4] = original[4];
    state[8] = original[8];
    state[12] = original[12];
    state[1] = original[13];
    state[5] = original[1];
    state[9] = original[5];
    state[13] = original[9];
    state[2] = original[10];
    state[6] = original[14];
    state[10] = original[2];
    state[14] = original[6];
    state[3] = original[7];
    state[7] = original[11];
    state[11] = original[15];
    state[15] = original[3];
}

fn xtime(value: u8) -> u8 {
    let shifted = value << 1;
    if value & 0x80 != 0 {
        shifted ^ 0x1b
    } else {
        shifted
    }
}

fn mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let base = column * 4;
        let a0 = state[base];
        let a1 = state[base + 1];
        let a2 = state[base + 2];
        let a3 = state[base + 3];
        let total = a0 ^ a1 ^ a2 ^ a3;
        state[base] = a0 ^ total ^ xtime(a0 ^ a1);
        state[base + 1] = a1 ^ total ^ xtime(a1 ^ a2);
        state[base + 2] = a2 ^ total ^ xtime(a2 ^ a3);
        state[base + 3] = a3 ^ total ^ xtime(a3 ^ a0);
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut result = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            result ^= a;
        }
        let high = a & 0x80;
        a <<= 1;
        if high != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    result
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let base = column * 4;
        let a0 = state[base];
        let a1 = state[base + 1];
        let a2 = state[base + 2];
        let a3 = state[base + 3];
        state[base] = gf_mul(a0, 14) ^ gf_mul(a1, 11) ^ gf_mul(a2, 13) ^ gf_mul(a3, 9);
        state[base + 1] = gf_mul(a0, 9) ^ gf_mul(a1, 14) ^ gf_mul(a2, 11) ^ gf_mul(a3, 13);
        state[base + 2] = gf_mul(a0, 13) ^ gf_mul(a1, 9) ^ gf_mul(a2, 14) ^ gf_mul(a3, 11);
        state[base + 3] = gf_mul(a0, 11) ^ gf_mul(a1, 13) ^ gf_mul(a2, 9) ^ gf_mul(a3, 14);
    }
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        block[..32].copy_from_slice(&digest);
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    let mut inner_pad = [0u8; 64];
    let mut outer_pad = [0u8; 64];
    for index in 0..64 {
        inner_pad[index] = block[index] ^ 0x36;
        outer_pad[index] = block[index] ^ 0x5c;
    }
    inner.update(inner_pad);
    inner.update(data);
    let inner_digest = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner_digest);
    outer.finalize().into()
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

fn pkcs7_pad(data: &[u8]) -> Vec<u8> {
    let padding = 16 - (data.len() % 16);
    let mut padded = Vec::with_capacity(data.len() + padding);
    padded.extend_from_slice(data);
    padded.resize(data.len() + padding, padding as u8);
    padded
}

fn pkcs7_unpad(data: &[u8]) -> Result<&[u8], ()> {
    let Some(&last) = data.last() else {
        return Err(());
    };
    let padding = last as usize;
    if padding == 0 || padding > 16 || padding > data.len() {
        return Err(());
    }
    if data[data.len() - padding..]
        .iter()
        .any(|byte| *byte != last)
    {
        return Err(());
    }
    Ok(&data[..data.len() - padding])
}

fn fernet_encrypt(key: &[u8; 32], plaintext: &[u8]) -> Result<Vec<u8>, VaultError> {
    let (signing_key, encryption_key) = key.split_at(16);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0);
    let mut iv = [0u8; 16];
    use rand::RngCore;
    rand::rngs::OsRng.fill_bytes(&mut iv);
    let cipher = Aes128::new(encryption_key.try_into().unwrap());
    let padded = pkcs7_pad(plaintext);
    let mut token = Vec::with_capacity(1 + 8 + 16 + padded.len() + 32);
    token.push(0x80);
    token.extend_from_slice(&timestamp.to_be_bytes());
    token.extend_from_slice(&iv);
    let mut previous = iv;
    for chunk in padded.chunks_exact(16) {
        let mut block = [0u8; 16];
        for index in 0..16 {
            block[index] = chunk[index] ^ previous[index];
        }
        let encrypted = cipher.encrypt_block(&block);
        token.extend_from_slice(&encrypted);
        previous = encrypted;
    }
    let mac = hmac_sha256(signing_key, &token);
    token.extend_from_slice(&mac);
    Ok(URL_SAFE.encode(token).into_bytes())
}

fn fernet_decrypt(key: &[u8; 32], token: &[u8]) -> Result<Vec<u8>, ()> {
    let encoded = std::str::from_utf8(token).map_err(|_| ())?;
    let raw = URL_SAFE_NO_PAD
        .decode(encoded.trim().trim_end_matches('='))
        .map_err(|_| ())?;
    if raw.len() < 1 + 8 + 16 + 16 + 32 || raw[0] != 0x80 {
        return Err(());
    }
    let (body, provided_mac) = raw.split_at(raw.len() - 32);
    let (signing_key, encryption_key) = key.split_at(16);
    let expected_mac = hmac_sha256(signing_key, body);
    if !constant_time_eq(&expected_mac, provided_mac) {
        return Err(());
    }
    let iv: [u8; 16] = body[9..25].try_into().map_err(|_| ())?;
    let ciphertext = &body[25..];
    if ciphertext.is_empty() || ciphertext.len() % 16 != 0 {
        return Err(());
    }
    let cipher = Aes128::new(encryption_key.try_into().unwrap());
    let mut plaintext = Vec::with_capacity(ciphertext.len());
    let mut previous = iv;
    for chunk in ciphertext.chunks_exact(16) {
        let block: [u8; 16] = chunk.try_into().map_err(|_| ())?;
        let decrypted = cipher.decrypt_block(&block);
        for index in 0..16 {
            plaintext.push(decrypted[index] ^ previous[index]);
        }
        previous = block;
    }
    let unpadded = pkcs7_unpad(&plaintext).map_err(|_| ())?;
    Ok(unpadded.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes128_block_vector() {
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plaintext: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let expected: [u8; 16] = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let cipher = Aes128::new(&key);
        let encrypted = cipher.encrypt_block(&plaintext);
        assert_eq!(encrypted, expected);
        assert_eq!(cipher.decrypt_block(&encrypted), plaintext);
    }

    #[test]
    fn fernet_roundtrip_and_tamper_rejection() {
        let mut key = [0u8; 32];
        for (index, byte) in key.iter_mut().enumerate() {
            *byte = index as u8;
        }
        let token = fernet_encrypt(&key, b"{\"version\":1,\"items\":[]}").unwrap();
        assert_eq!(
            fernet_decrypt(&key, &token).unwrap(),
            b"{\"version\":1,\"items\":[]}"
        );
        let mut tampered = token.clone();
        let last = tampered.len() - 2;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        assert!(fernet_decrypt(&key, &tampered).is_err());
    }

    #[test]
    fn origin_and_otp_normalization() {
        assert_eq!(
            normalize_origin("HTTPS://Example.COM:443/login").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_origin("http://[2001:db8::1]:8080/").unwrap(),
            "http://[2001:db8::1]:8080"
        );
        assert!(normalize_origin("example.com").is_err());
        assert_eq!(
            normalize_otp_secret("jbsw y3dp ehpk 3pxp").unwrap(),
            "JBSWY3DPEHPK3PXP"
        );
        assert_eq!(
            normalize_otp_secret(
                "otpauth://totp/Test?secret=jbswy3dpehpk3pxp&digits=8&period=30&algorithm=SHA256"
            )
            .unwrap(),
            "JBSWY3DPEHPK3PXP|8|30|SHA256"
        );
        assert!(normalize_otp_secret("otpauth://hotp/Test?secret=JBSWY3DPEHPK3PXP").is_err());
        assert!(normalize_otp_secret("JBSWY3DPEHPK3PXP|6|30|MD5").is_err());
    }
}
