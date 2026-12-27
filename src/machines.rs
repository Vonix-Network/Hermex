//! `hermes machines` and the shared gateway-connections registry.
//!
//! The registry lives at `<root>/gateway-connections.json` and is shared with
//! Desktop and the Webapp. This port owns the SSH/local subset used by the
//! CLI; unknown fields of remote/cloud rows are carried through untouched.

use crate::error::AppError;
use crate::home::ProfileHome;
use clap::{Args, Subcommand};
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command as ProcessCommand, Stdio};
use std::time::Duration;

pub const REGISTRY_VERSION: u64 = 2;
pub const LOCAL_CONNECTION_ID: &str = "local";
pub const LABEL_MAX: usize = 64;
pub const RESERVED_DEVICE_NAMES: &[&str] = &["agent", "user"];
const RESERVED_REMOTE_PROFILES: &[&str] = &["hermes", "test", "tmp", "root", "sudo"];

#[derive(Debug, Clone)]
pub struct MachineError(pub String);

impl std::fmt::Display for MachineError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for MachineError {}

type MachineResult<T> = Result<T, MachineError>;

fn err(message: impl Into<String>) -> MachineError {
    MachineError(message.into())
}

#[derive(Debug, Args)]
pub struct MachinesArgs {
    #[command(subcommand)]
    pub command: Option<MachinesCommand>,
}

#[derive(Debug, Subcommand)]
pub enum MachinesCommand {
    /// List saved machines
    #[command(alias = "ls")]
    List {
        #[arg(long)]
        json: bool,
    },
    /// Add an SSH machine to the shared registry
    Add {
        label: String,
        target: String,
        #[arg(long, default_value = "")]
        key: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long = "hermes-path", default_value = "")]
        hermes_path: String,
        #[arg(long = "remote-profile", default_value = "")]
        remote_profile: String,
        #[arg(long = "no-agent")]
        no_agent: bool,
        #[arg(long = "no-test")]
        no_test: bool,
        #[arg(long)]
        json: bool,
    },
    /// Remove a saved machine
    #[command(alias = "rm")]
    Remove {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Test SSH reachability for saved machine(s)
    #[command(alias = "check")]
    Test {
        name: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Allow the agent to run tools on a saved SSH machine
    Allow {
        name: String,
        #[arg(long)]
        json: bool,
    },
    /// Disable agent tool access on a saved SSH machine
    Deny {
        name: String,
        #[arg(long)]
        json: bool,
    },
}

/// Normalized public SSH target fields.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub host: String,
    pub user: Option<String>,
    pub port: Option<u16>,
}

impl SshTarget {
    fn to_json(&self) -> Value {
        let mut map = Map::new();
        map.insert("host".into(), json!(self.host));
        if let Some(user) = &self.user {
            map.insert("user".into(), json!(user));
        }
        if let Some(port) = self.port {
            map.insert("port".into(), json!(port));
        }
        Value::Object(map)
    }
}

pub fn validate_port(port: i64) -> MachineResult<u16> {
    if !(1..=65535).contains(&port) {
        return Err(err(format!("Unsafe SSH port: {port} (must be 1-65535).")));
    }
    Ok(port as u16)
}

fn valid_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.contains(char::is_whitespace)
        || host
            .chars()
            .any(|c| matches!(c, '/' | '\\' | '?' | '#' | '@' | '%') || c.is_control())
    {
        return false;
    }
    true
}

fn valid_user(user: &str) -> bool {
    !user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn validate_ssh_target(host: &str, user: &str, port: u16) -> MachineResult<()> {
    if !valid_host(host) {
        return Err(err(format!("Unsafe SSH host: {host:?}.")));
    }
    if !user.is_empty() && !valid_user(user) {
        return Err(err(format!("Unsafe SSH user: {user:?}.")));
    }
    validate_port(i64::from(port))?;
    Ok(())
}

pub fn validate_key_path(key_path: &str) -> MachineResult<()> {
    if key_path.trim().is_empty() {
        return Ok(());
    }
    let raw = key_path.trim();
    let path = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").ok_or_else(|| err("HOME is not set."))?;
        PathBuf::from(home).join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !path.is_absolute() {
        return Err(err(format!("SSH key path must be absolute: {key_path:?}.")));
    }
    let metadata = fs::metadata(&path)
        .map_err(|_| err(format!("SSH key file not found: {}", path.display())))?;
    if !metadata.is_file() {
        return Err(err(format!(
            "SSH key path is not a regular file: {}",
            path.display()
        )));
    }
    Ok(())
}

/// Parse `ssh://[user@]host[:port]` or `[user@]host[:port]`.
pub fn parse_ssh_target(raw: &str, explicit_port: Option<i64>) -> MachineResult<SshTarget> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(err(
            "SSH target is required (e.g. ssh://user@host or devbox).",
        ));
    }
    let explicit = explicit_port.map(validate_port).transpose()?;
    let (host, user, port) = if let Some((scheme, rest)) = text.split_once("://") {
        if !scheme.eq_ignore_ascii_case("ssh") {
            return Err(err(format!("Expected an ssh:// target, got {scheme}://.")));
        }
        let (authority, tail) = match rest.find(['/', '?', '#']) {
            Some(index) => (&rest[..index], &rest[index..]),
            None => (rest, ""),
        };
        if !tail.is_empty() && tail != "/" {
            return Err(err(
                "SSH target must not include a path, query, or fragment.",
            ));
        }
        let (userinfo, hostport) = match authority.rsplit_once('@') {
            Some((userinfo, hostport)) => (Some(userinfo), hostport),
            None => (None, authority),
        };
        let user = if let Some(userinfo) = userinfo {
            if userinfo.contains(':') {
                return Err(err(
                    "Do not put a password in an ssh:// target; use SSH keys or ssh-agent.",
                ));
            }
            userinfo.to_owned()
        } else {
            String::new()
        };
        let (host, url_port) = split_ssh_host(hostport)?;
        let port = match explicit {
            Some(port) => port,
            None => match url_port {
                Some(port) => port,
                None => 22,
            },
        };
        (host, user, port)
    } else {
        let cleaned = text
            .strip_prefix("ssh ")
            .or_else(|| text.strip_prefix("SSH "))
            .unwrap_or(text)
            .trim();
        let (host, user, parsed_port) = split_ssh_user_host(cleaned)?;
        let port = match explicit {
            Some(port) => port,
            None => parsed_port.unwrap_or(22),
        };
        (host, user, port)
    };
    validate_ssh_target(&host, &user, port)?;
    Ok(SshTarget {
        host,
        user: (!user.is_empty()).then_some(user),
        port: (port != 22).then_some(port),
    })
}

fn split_ssh_host(hostport: &str) -> MachineResult<(String, Option<u16>)> {
    let hostport = hostport.trim();
    if hostport.is_empty() {
        return Err(err("SSH target needs a host."));
    }
    if let Some(after) = hostport.strip_prefix('[') {
        let (inside, rest) = after
            .split_once(']')
            .ok_or_else(|| err(format!("Invalid SSH target: {hostport:?}")))?;
        if inside.is_empty() || inside.contains(char::is_whitespace) {
            return Err(err(format!("Invalid SSH target: {hostport:?}")));
        }
        let port = if rest.is_empty() {
            None
        } else if let Some(port) = rest.strip_prefix(':') {
            Some(parse_port(port)?)
        } else {
            return Err(err(format!("Invalid SSH target: {hostport:?}")));
        };
        return Ok((inside.to_ascii_lowercase(), port));
    }
    let colon_count = hostport.matches(':').count();
    if colon_count > 1 {
        return Err(err(format!("Invalid SSH target: {hostport:?}")));
    }
    if let Some((host, port)) = hostport.rsplit_once(':') {
        if host.is_empty() || port.is_empty() {
            return Err(err(format!("Invalid SSH target: {hostport:?}")));
        }
        return Ok((host.to_ascii_lowercase(), Some(parse_port(port)?)));
    }
    Ok((hostport.to_ascii_lowercase(), None))
}

fn split_ssh_user_host(text: &str) -> MachineResult<(String, String, Option<u16>)> {
    let (user, rest) = match text.rsplit_once('@') {
        Some((user, rest)) => (user.to_owned(), rest),
        None => (String::new(), text),
    };
    if user.contains(':') {
        return Err(err(
            "Do not put a password in an SSH target; use SSH keys or ssh-agent.",
        ));
    }
    let (host, port) = split_ssh_host(rest)?;
    Ok((host, user, port))
}

fn parse_port(raw: &str) -> MachineResult<u16> {
    let port: i64 = raw
        .parse()
        .map_err(|_| err(format!("Invalid SSH port in target: {raw:?}.")))?;
    validate_port(port)
}

fn label_key(label: &str) -> String {
    label.trim().to_lowercase()
}

fn unique_label(candidate: &str, taken: &[String]) -> String {
    let used: BTreeSet<String> = taken.iter().map(|label| label_key(label)).collect();
    let base = candidate.trim();
    let base: String = base.chars().take(LABEL_MAX - 4).collect();
    if !used.contains(&label_key(&base)) {
        return base;
    }
    let mut n = 2;
    loop {
        let next = format!("{base} {n}");
        if !used.contains(&label_key(&next)) {
            return next;
        }
        n += 1;
    }
}

pub fn label_slug(label: &str) -> String {
    let mut slug = String::new();
    let mut last_dash = false;
    for ch in label.trim().to_lowercase().chars() {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            slug.push(ch);
            last_dash = false;
        } else if !last_dash && !slug.is_empty() {
            slug.push('-');
            last_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    slug.truncate(48);
    if slug.is_empty() {
        "connection".to_owned()
    } else {
        slug
    }
}

pub fn connection_id_for_label(label: &str, taken: &[String]) -> String {
    let used: BTreeSet<&str> = taken.iter().map(String::as_str).collect();
    let base = label_slug(label);
    if !used.contains(base.as_str()) && base != LOCAL_CONNECTION_ID {
        return base;
    }
    let mut n = 2;
    loop {
        let candidate = format!("{base}-{n}");
        if !used.contains(candidate.as_str()) && candidate != LOCAL_CONNECTION_ID {
            return candidate;
        }
        n += 1;
    }
}

pub fn store_path(home: &ProfileHome) -> PathBuf {
    home.root.join("gateway-connections.json")
}

fn local_connection() -> Value {
    json!({"id": LOCAL_CONNECTION_ID, "kind": "local", "label": "This machine"})
}

fn normalize_ssh_entry(entry: &mut Map<String, Value>) {
    if let Some(Value::String(host)) = entry.get("host") {
        let host = host.trim().to_lowercase();
        entry.insert("host".into(), json!(host));
    }
    if let Some(Value::String(user)) = entry.get("user") {
        let user = user.trim().to_owned();
        if user.is_empty() {
            entry.remove("user");
        } else {
            entry.insert("user".into(), json!(user));
        }
    }
    let port = entry.get("port").and_then(Value::as_i64).unwrap_or(22);
    if port == 22 {
        entry.remove("port");
    } else {
        entry.insert("port".into(), json!(port));
    }
    for key in ["keyPath", "remoteHermesPath", "remoteProfile"] {
        if entry
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|value| value.trim().is_empty())
        {
            entry.remove(key);
        }
    }
    if entry.get("agentExec").and_then(Value::as_bool) != Some(true) {
        entry.remove("agentExec");
    }
}

/// Normalize a registry document (secrets included for the server side).
pub fn normalize_registry(doc: Option<&Value>) -> Value {
    let mut connections: Vec<Value> = Vec::new();
    let mut seen_ids: BTreeSet<String> = BTreeSet::new();
    if let Some(rows) = doc
        .and_then(|doc| doc.get("connections"))
        .and_then(Value::as_array)
    {
        for row in rows {
            let Some(mut map) = row.as_object().cloned() else {
                continue;
            };
            let id = map
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let kind = map
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if id.is_empty()
                || id == "user"
                || id == "agent"
                || !matches!(kind.as_str(), "local" | "ssh" | "remote" | "cloud")
            {
                continue;
            }
            if !seen_ids.insert(id.clone()) {
                continue;
            }
            if kind == "ssh" {
                normalize_ssh_entry(&mut map);
            }
            map.insert("id".into(), json!(id));
            connections.push(Value::Object(map));
        }
    }
    if !seen_ids.contains(LOCAL_CONNECTION_ID) {
        connections.insert(0, local_connection());
        seen_ids.insert(LOCAL_CONNECTION_ID.into());
    }
    let primary = doc
        .and_then(|doc| doc.get("primary"))
        .and_then(Value::as_str)
        .filter(|id| seen_ids.contains(*id))
        .unwrap_or(LOCAL_CONNECTION_ID)
        .to_owned();
    let last_used = doc
        .and_then(|doc| doc.get("lastUsed"))
        .and_then(Value::as_str)
        .filter(|id| seen_ids.contains(*id))
        .unwrap_or(&primary)
        .to_owned();
    let launch_mode = doc
        .and_then(|doc| doc.get("launchMode"))
        .and_then(Value::as_str)
        .unwrap_or("last_used");
    json!({
        "version": REGISTRY_VERSION,
        "primary": primary,
        "launchMode": launch_mode,
        "lastUsed": last_used,
        "connections": connections,
    })
}

fn registry_path_for_home(home: &ProfileHome) -> PathBuf {
    store_path(home)
}

fn read_doc(path: &Path) -> Option<Value> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub fn read_registry(home: &ProfileHome) -> Value {
    let path = registry_path_for_home(home);
    let doc = read_doc(&path);
    let mut reg = normalize_registry(doc.as_ref());
    let revision = doc
        .as_ref()
        .and_then(|doc| doc.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    reg["revision"] = json!(revision);
    reg
}

pub fn find_connection(home: &ProfileHome, id: &str) -> Option<Value> {
    read_registry(home)
        .get("connections")
        .and_then(Value::as_array)
        .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())
}

fn atomic_json_write(path: &Path, value: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        std::process::id()
    ));
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    Ok(())
}

/// Keep unknown top-level keys (quarantined rows etc.) across mutations.
fn carried_doc(path: &Path, registry: &Value) -> Value {
    let existing = read_doc(path);
    let mut out = Map::new();
    out.insert("version".into(), json!(REGISTRY_VERSION));
    let revision = existing
        .as_ref()
        .and_then(|doc| doc.get("revision"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        + 1;
    out.insert("revision".into(), json!(revision));
    if let Some(existing) = existing.as_ref().and_then(Value::as_object) {
        for key in ["quarantined", "cloudSync"] {
            if let Some(value) = existing.get(key) {
                out.insert(key.into(), value.clone());
            }
        }
    }
    for (key, value) in registry.as_object().into_iter().flatten() {
        out.insert(key.clone(), value.clone());
    }
    Value::Object(out)
}

pub fn public_registry(registry: &Value) -> Value {
    let connections = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|entry| {
            let mut map = entry.as_object().cloned().unwrap_or_default();
            let token = map
                .remove("token")
                .and_then(|token| {
                    if let Some(value) = token.as_str() {
                        Some(value.to_owned())
                    } else {
                        token
                            .get("encoding")
                            .and_then(Value::as_str)
                            .filter(|encoding| *encoding != "safeStorage")
                            .and_then(|_| token.get("value").and_then(Value::as_str))
                            .map(str::to_owned)
                    }
                })
                .unwrap_or_default();
            let header_names: Vec<String> = map
                .remove("headers")
                .and_then(|headers| {
                    headers
                        .as_object()
                        .map(|headers| headers.keys().cloned().collect())
                })
                .unwrap_or_default();
            map.remove("ownerTokens");
            map.insert("tokenSet".into(), json!(!token.is_empty()));
            map.insert(
                "tokenPreview".into(),
                if token.is_empty() {
                    Value::Null
                } else if token.len() <= 8 {
                    json!("set")
                } else {
                    json!(format!("...{}", &token[token.len() - 6..]))
                },
            );
            map.insert("headerNames".into(), json!(header_names));
            Value::Object(map)
        })
        .collect::<Vec<_>>();
    json!({
        "version": registry["version"],
        "primary": registry["primary"],
        "launchMode": registry["launchMode"],
        "lastUsed": registry["lastUsed"],
        "secureTokenStorage": true,
        "connections": connections,
        "quarantined": registry["quarantined"].as_array().cloned().unwrap_or_default().iter().map(|q| {
            json!({
                "reason": q.get("reason").and_then(Value::as_str).unwrap_or("unknown"),
                "label": q.get("entry").and_then(|entry| entry.get("label")).and_then(Value::as_str).unwrap_or(""),
            })
        }).collect::<Vec<_>>(),
    })
}

fn check_label(label: &str, input_id: Option<&str>, registry: &Value) -> MachineResult<()> {
    if label.is_empty() {
        return Err(err("Connection label is required."));
    }
    if label.chars().count() > LABEL_MAX {
        return Err(err(format!(
            "Connection label must be at most {LABEL_MAX} characters."
        )));
    }
    if label.chars().any(char::is_control) {
        return Err(err("Connection label contains control characters."));
    }
    let key = label_key(label);
    for row in registry["connections"].as_array().into_iter().flatten() {
        if row["id"] == input_id.unwrap_or("") {
            continue;
        }
        if row["label"]
            .as_str()
            .is_some_and(|existing| label_key(existing) == key)
        {
            return Err(err(format!(
                "A connection labelled \"{label}\" already exists."
            )));
        }
    }
    Ok(())
}

fn ssh_key(entry: &Value) -> (String, String, u16) {
    let host = entry["host"].as_str().unwrap_or("").to_lowercase();
    let user = entry["user"].as_str().unwrap_or("").trim().to_owned();
    let port = entry["port"].as_i64().unwrap_or(22) as u16;
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host
    };
    (host, user, port)
}

/// Save or update one connection (public shape returned with `prepare`).
pub fn save_connection(home: &ProfileHome, payload: &Value) -> MachineResult<(Value, Value)> {
    let path = registry_path_for_home(home);
    let mut registry = normalize_registry(read_doc(&path).as_ref());
    let object = payload
        .as_object()
        .ok_or_else(|| err("A connection save needs a JSON object."))?;
    let requested_id = object
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty());
    let existing = requested_id.and_then(|id| {
        registry["connections"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == id).cloned())
    });
    let kind = object
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| err("Unknown connection kind: undefined"))?;
    let raw_label = object
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let taken_labels: Vec<String> = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["id"] != requested_id.unwrap_or(""))
        .filter_map(|row| row["label"].as_str().map(str::to_owned))
        .collect();
    // A new row gets a unique label; an edit must keep the same label (or collide-check).
    let label = if existing.is_none() {
        if raw_label.is_empty() {
            return Err(err("Connection label is required."));
        }
        // Explicit duplicate labels on create are refused by upstream; preserve that.
        check_label(raw_label, None, &registry)?;
        unique_label(raw_label, &taken_labels)
    } else {
        check_label(raw_label, requested_id, &registry)?;
        raw_label.to_owned()
    };
    if kind == "local" {
        return Err(err("The local connection cannot be edited."));
    }
    let taken_ids: Vec<String> = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| row["id"].as_str().map(str::to_owned))
        .collect();
    let id = match requested_id {
        Some(id) => {
            if id == LOCAL_CONNECTION_ID {
                return Err(err(
                    "The id \"local\" is reserved for the local connection.",
                ));
            }
            id.to_owned()
        }
        None => connection_id_for_label(&label, &taken_ids),
    };
    let entry = match kind {
        "ssh" => {
            let host = object
                .get("host")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_lowercase();
            if host.is_empty() {
                return Err(err("SSH connections need a host."));
            }
            let user = object
                .get("user")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let port = object.get("port").and_then(Value::as_i64).unwrap_or(22);
            if !(1..=65535).contains(&port) {
                return Err(err(format!("Unsafe SSH port: {port} (must be 1-65535).")));
            }
            validate_ssh_target(&host, &user, port as u16)?;
            let key_path = object
                .get("keyPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if !key_path.is_empty() {
                validate_key_path(key_path)?;
            }
            let remote_profile = object
                .get("remoteProfile")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if RESERVED_REMOTE_PROFILES
                .iter()
                .any(|reserved| reserved.eq_ignore_ascii_case(remote_profile))
            {
                return Err(err(format!(
                    "Remote profile name {remote_profile:?} is reserved."
                )));
            }
            let mut entry = json!({"id": id, "kind": "ssh", "label": label, "host": host});
            if !user.is_empty() {
                entry["user"] = json!(user);
            }
            if port != 22 {
                entry["port"] = json!(port);
            }
            if !key_path.is_empty() {
                entry["keyPath"] = json!(key_path);
            }
            if let Some(value) = object
                .get("remoteHermesPath")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                entry["remoteHermesPath"] = json!(value);
            }
            if !remote_profile.is_empty() {
                entry["remoteProfile"] = json!(remote_profile);
            }
            if object.get("agentExec") == Some(&json!(true)) {
                if RESERVED_DEVICE_NAMES.contains(&id.as_str()) {
                    return Err(err(format!(
                        "The machine id \"{id}\" is reserved; pick another label."
                    )));
                }
                entry["agentExec"] = json!(true);
            }
            // Duplicate SSH target check.
            let key = ssh_key(&entry);
            for row in registry["connections"].as_array().into_iter().flatten() {
                if row["kind"] == "ssh" && row["id"] != id && ssh_key(row) == key {
                    return Err(err(format!(
                        "A connection to this SSH host already exists (\"{}\").",
                        row["label"].as_str().unwrap_or("")
                    )));
                }
            }
            entry
        }
        "remote" | "cloud" => {
            let mut merged = object.clone();
            if let Some(existing) = existing.as_ref() {
                // Preserve fields an edit did not carry.
                for field in [
                    "url",
                    "authMode",
                    "org",
                    "name",
                    "host",
                    "keyPath",
                    "remoteHermesPath",
                    "remoteProfile",
                    "agentExec",
                    "headers",
                    "token",
                ] {
                    if !merged.contains_key(field) {
                        if let Some(value) = existing.get(field) {
                            merged[field] = value.clone();
                        }
                    }
                }
            }
            if merged.get("kind").and_then(Value::as_str) != Some(kind) {
                merged["kind"] = json!(kind);
            }
            let mut out = Map::new();
            out.insert("id".into(), json!(id));
            out.insert("kind".into(), json!(kind));
            out.insert("label".into(), json!(label));
            if let Some(url) = merged
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|url| !url.is_empty())
            {
                out.insert("url".into(), json!(url.trim_end_matches('/')));
            }
            let auth_mode =
                if kind == "cloud" && merged.get("token").map(Value::is_null).unwrap_or(true) {
                    "oauth"
                } else if merged.get("authMode").and_then(Value::as_str) == Some("oauth") {
                    "oauth"
                } else {
                    "token"
                };
            out.insert("authMode".into(), json!(auth_mode));
            for field in ["name", "org", "token", "headers"] {
                if let Some(value) = merged.get(field) {
                    if !value.is_null() {
                        out.insert(field.into(), value.clone());
                    }
                }
            }
            if kind == "remote" && auth_mode != "oauth" {
                let has_token = out
                    .get("token")
                    .and_then(Value::as_str)
                    .is_some_and(|t| !t.is_empty());
                if !has_token {
                    return Err(err("Remote gateway session token is required."));
                }
            }
            Value::Object(out)
        }
        other => return Err(err(format!("Unknown connection kind: {other}"))),
    };
    let entry_id = entry["id"].as_str().unwrap_or("").to_owned();
    let mut rows: Vec<Value> = registry["connections"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if let Some(index) = rows.iter().position(|row| row["id"] == entry_id) {
        rows[index] = entry.clone();
    } else {
        rows.push(entry.clone());
    }
    registry["connections"] = json!(rows);
    let doc = carried_doc(&path, &registry);
    atomic_json_write(&path, &doc)
        .map_err(|error| err(format!("Could not write connection registry: {error}")))?;
    let public = public_registry(&registry)["connections"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["id"] == entry["id"]).cloned())
        .unwrap_or_else(|| json!({}));
    Ok((public, doc))
}

pub fn remove_connection(home: &ProfileHome, id: &str) -> MachineResult<Value> {
    let path = registry_path_for_home(home);
    let mut registry = normalize_registry(read_doc(&path).as_ref());
    let Some(target) = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|row| row["id"] == id)
        .cloned()
    else {
        return Err(err(format!("No connection with id \"{id}\".")));
    };
    if target["kind"] == "local" {
        return Err(err("The local connection cannot be removed."));
    }
    let rows: Vec<Value> = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|row| row["id"] != id)
        .cloned()
        .collect();
    registry["connections"] = json!(rows);
    if registry["primary"] == id {
        registry["primary"] = json!(LOCAL_CONNECTION_ID);
    }
    if registry["lastUsed"] == id {
        registry["lastUsed"] = registry["primary"].clone();
    }
    let doc = carried_doc(&path, &registry);
    atomic_json_write(&path, &doc)
        .map_err(|error| err(format!("Could not write connection registry: {error}")))?;
    Ok(target)
}

fn resolve_entry(home: &ProfileHome, name: &str) -> MachineResult<Value> {
    let needle = name.trim();
    if needle.is_empty() {
        return Err(err("Machine name or id is required."));
    }
    let registry = read_registry(home);
    for row in registry["connections"].as_array().into_iter().flatten() {
        if row["id"] == needle {
            return Ok(row.clone());
        }
    }
    let key = label_key(needle);
    for row in registry["connections"].as_array().into_iter().flatten() {
        if row["label"]
            .as_str()
            .is_some_and(|label| label_key(label) == key)
        {
            return Ok(row.clone());
        }
    }
    Err(err(format!("No saved machine matching \"{needle}\".")))
}

pub fn machine_target(entry: &Value) -> String {
    let host = entry["host"].as_str().unwrap_or("");
    let user = entry["user"].as_str().unwrap_or("");
    let port = entry["port"].as_i64().unwrap_or(22);
    let base = if user.is_empty() {
        host.to_owned()
    } else {
        format!("{user}@{host}")
    };
    if port != 22 {
        format!("{base}:{port}")
    } else {
        base
    }
}

pub fn format_target(entry: &Value) -> String {
    match entry["kind"].as_str() {
        Some("local") => "this machine".into(),
        Some("ssh") => format!("ssh://{}", machine_target(entry)),
        _ => entry["url"].as_str().unwrap_or("").to_owned(),
    }
}

/// An enabled SSH machine exposed to the agent (`device="<id>"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMachine {
    pub id: String,
    pub label: String,
    pub host: String,
    pub user: String,
    pub port: u16,
    pub key_path: String,
}

impl AgentMachine {
    pub fn target(&self) -> String {
        let base = if self.user.is_empty() {
            self.host.clone()
        } else {
            format!("{}@{}", self.user, self.host)
        };
        if self.port != 22 {
            format!("{base}:{}", self.port)
        } else {
            base
        }
    }
}

pub fn list_agent_machines(home: &ProfileHome) -> Vec<AgentMachine> {
    let registry = read_registry(home);
    let mut rows: Vec<AgentMachine> = registry["connections"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            if entry["kind"] != "ssh" || entry["agentExec"] != json!(true) {
                return None;
            }
            let id = entry["id"].as_str().unwrap_or("").trim().to_owned();
            let host = entry["host"].as_str().unwrap_or("").trim().to_owned();
            if id.is_empty() || host.is_empty() || RESERVED_DEVICE_NAMES.contains(&id.as_str()) {
                return None;
            }
            let user = entry["user"].as_str().unwrap_or("").trim().to_owned();
            let port = entry["port"].as_i64().unwrap_or(22);
            if !(1..=65535).contains(&port) {
                return None;
            }
            let key_path = entry["keyPath"].as_str().unwrap_or("").trim().to_owned();
            if validate_ssh_target(&host, &user, port as u16).is_err() {
                return None;
            }
            if !key_path.is_empty() && validate_key_path(&key_path).is_err() {
                return None;
            }
            let label = entry["label"]
                .as_str()
                .unwrap_or(&id)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            let resolved_label = if label.is_empty() { id.clone() } else { label };
            Some(AgentMachine {
                id,
                label: resolved_label,
                host,
                user,
                port: port as u16,
                key_path,
            })
        })
        .collect();
    rows.sort_by(|left, right| left.id.cmp(&right.id));
    rows
}

pub fn find_agent_machine(home: &ProfileHome, device_id: &str) -> Option<AgentMachine> {
    list_agent_machines(home)
        .into_iter()
        .find(|machine| machine.id == device_id)
}

pub fn ssh_machine_overrides(machine: &AgentMachine) -> Value {
    json!({
        "env_type": "ssh",
        "ssh_host": machine.host,
        "ssh_user": machine.user,
        "ssh_port": machine.port,
        "ssh_key": machine.key_path,
        "ssh_sync_files": false,
        "ssh_passthrough_env": false,
        "ssh_allow_empty_user": true,
    })
}

#[derive(Debug, Clone)]
pub struct ProbeResult {
    pub value: Value,
}

impl ProbeResult {
    pub fn ok(&self) -> bool {
        self.value["ok"].as_bool().unwrap_or(false)
    }
    fn summary(&self) -> String {
        if self.ok() {
            let hermes = if self.value["hermes_installed"].as_bool().unwrap_or(false) {
                format!(
                    "hermes: {}",
                    self.value["hermes_path"].as_str().unwrap_or("")
                )
            } else {
                "hermes: not on PATH".into()
            };
            let gateway = if self.value["gateway_online"].as_bool() == Some(true) {
                " · gateway: online"
            } else if self.value.get("gateway_online").is_some() {
                " · gateway: offline"
            } else {
                ""
            };
            format!(
                "{} {} ({}) · {hermes}{gateway}",
                self.value["os"].as_str().unwrap_or(""),
                self.value["arch"].as_str().unwrap_or(""),
                self.value["hostname"].as_str().unwrap_or("")
            )
        } else {
            format!(
                "[{}] {}",
                self.value["error_kind"].as_str().unwrap_or("unknown"),
                self.value["error"].as_str().unwrap_or("")
            )
        }
    }
}

fn classify_ssh_error(stderr: &str) -> &'static str {
    let lower = stderr.to_lowercase();
    if lower.contains("permission denied") || lower.contains("authentication failed") {
        "auth-failed"
    } else if lower.contains("connection refused") {
        "connection-refused"
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout"
    } else if lower.contains("could not resolve") || lower.contains("name or service not known") {
        "dns-failed"
    } else if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
    {
        "host-key"
    } else if lower.contains("no route to host") || lower.contains("network is unreachable") {
        "network-unreachable"
    } else {
        "unknown"
    }
}

fn ssh_error_message(kind: &str, user: &str, host: &str, stderr: &str) -> String {
    let target = if user.is_empty() {
        host.to_owned()
    } else {
        format!("{user}@{host}")
    };
    let detail = stderr.lines().last().unwrap_or("").trim();
    match kind {
        "auth-failed" => format!(
            "SSH authentication failed for {target} (BatchMode=yes; use an SSH key or ssh-agent)."
        ),
        "connection-refused" => format!("SSH connection refused by {target}."),
        "timeout" => format!("SSH connection to {target} timed out."),
        "dns-failed" => format!("Could not resolve SSH host {target}."),
        "host-key" => format!("SSH host key verification failed for {target}."),
        "network-unreachable" => format!("SSH host {target} is unreachable."),
        _ if !detail.is_empty() => format!("SSH probe to {target} failed: {detail}"),
        _ => format!("SSH probe to {target} failed."),
    }
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// POSIX shell fragment that inspects `$home/gateway_state.json` and probes the
/// gateway health endpoint. Expects a shell variable `home` to be set. Emits
/// `GATEWAY_*` key/value lines consumed by [`apply_gateway_probe`] and by the
/// desktop SSH probe (`desktop/tauri/src/ssh.rs`).
pub fn gateway_probe_shell() -> String {
    r#"state_file="$home/gateway_state.json"; gw_state=""; gw_pid=""; gw_listener=""
if [ -f "$state_file" ]; then
  gw_state=$(sed -n 's/.*"gateway_state"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$state_file" 2>/dev/null | head -n 1)
  gw_pid=$(sed -n 's/.*"pid"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p' "$state_file" 2>/dev/null | head -n 1)
  gw_listener=$(sed -n 's/.*"listener_base"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$state_file" 2>/dev/null | head -n 1)
fi
gw_alive=0
if [ -n "$gw_pid" ] && kill -0 "$gw_pid" 2>/dev/null; then gw_alive=1; fi
health_url=""; health_ok=0
probe_gateway_health() {
  [ -z "$1" ] && return 1
  code=""
  if command -v curl >/dev/null 2>&1; then
    code=$(curl -s -o /dev/null -m 2 -w '%{http_code}' "$1" 2>/dev/null || true)
  elif command -v python3 >/dev/null 2>&1; then
    code=$(python3 -c 'import sys,urllib.request; print(urllib.request.urlopen(sys.argv[1], timeout=2).status)' "$1" 2>/dev/null || true)
  fi
  if [ "$code" = "200" ]; then health_ok=1; return 0; fi
  return 1
}
if [ -n "$gw_listener" ]; then health_url="${gw_listener%/}/health"; probe_gateway_health "$health_url" || true; fi
if [ "$health_ok" = "0" ]; then health_url="http://127.0.0.1:8642/health"; probe_gateway_health "$health_url" || true; fi
if [ "$health_ok" = "0" ]; then health_url="http://127.0.0.1:9122/api/status"; probe_gateway_health "$health_url" || true; fi
if [ "$health_ok" = "0" ]; then health_url="http://127.0.0.1:9119/api/health"; probe_gateway_health "$health_url" || true; fi
gw_online=0
if [ "$health_ok" = "1" ]; then
  case "$gw_state" in ""|running|degraded|starting) gw_online=1 ;; esac
fi
printf 'GATEWAY_STATE=%s\nGATEWAY_PID=%s\nGATEWAY_PID_ALIVE=%s\nGATEWAY_HEALTH_URL=%s\nGATEWAY_HEALTH_OK=%s\nGATEWAY_ONLINE=%s\n' "$gw_state" "$gw_pid" "$gw_alive" "$health_url" "$health_ok" "$gw_online"
"#
    .to_owned()
}

/// Parse `GATEWAY_*` lines from a remote probe into structured probe fields.
fn apply_gateway_probe(base: &mut Value, stdout: &str) {
    let mut state = Value::Null;
    let mut pid = Value::Null;
    let mut pid_alive = false;
    let mut health_url = Value::Null;
    let mut health_ok = false;
    let mut online = false;
    for line in stdout.lines().map(str::trim) {
        if let Some(value) = line.strip_prefix("GATEWAY_STATE=") {
            if !value.is_empty() {
                state = json!(value);
            }
        } else if let Some(value) = line.strip_prefix("GATEWAY_PID=") {
            if let Ok(parsed) = value.parse::<u64>() {
                pid = json!(parsed);
            }
        } else if let Some(value) = line.strip_prefix("GATEWAY_PID_ALIVE=") {
            pid_alive = value == "1";
        } else if let Some(value) = line.strip_prefix("GATEWAY_HEALTH_URL=") {
            if !value.is_empty() {
                health_url = json!(value);
            }
        } else if let Some(value) = line.strip_prefix("GATEWAY_HEALTH_OK=") {
            health_ok = value == "1";
        } else if let Some(value) = line.strip_prefix("GATEWAY_ONLINE=") {
            online = value == "1";
        }
    }
    if let Some(object) = base.as_object_mut() {
        object.insert("gateway_state".into(), state);
        object.insert("gateway_pid".into(), pid);
        object.insert("gateway_pid_alive".into(), json!(pid_alive));
        object.insert("gateway_health_url".into(), health_url);
        object.insert("gateway_health_ok".into(), json!(health_ok));
        object.insert("gateway_online".into(), json!(online));
    }
}

fn ssh_probe_script(explicit_home: Option<&str>) -> String {
    let home_setup = match explicit_home.map(str::trim).filter(|value| !value.is_empty()) {
        Some(home) => format!("home={};", shell_single_quote(home)),
        None => r#"home="${HERMES_HOME:-$HOME/.hermes}"; if [ ! -f "$home/gateway_state.json" ] && [ -f "$HOME/.hermex/gateway_state.json" ]; then home="$HOME/.hermex"; fi"#.to_owned(),
    };
    format!(
        "uname -s; uname -m; hostname; command -v hermes 2>/dev/null || true\n{home_setup}\n{}",
        gateway_probe_shell()
    )
}

/// Non-interactive SSH reachability probe. Never panics; failures are data.
pub fn probe_ssh_machine(entry: &Value, timeout_s: u64) -> ProbeResult {
    let id = entry["id"].as_str().unwrap_or("");
    let label = entry["label"].as_str().unwrap_or(id);
    let host = entry["host"].as_str().unwrap_or("").to_owned();
    let user = entry["user"].as_str().unwrap_or("").to_owned();
    let port = entry["port"].as_i64().unwrap_or(22);
    let key_path = entry["keyPath"].as_str().unwrap_or("").trim().to_owned();
    let mut base = json!({"id": id, "label": label, "target": format_target(entry)});
    if let Err(error) = validate_ssh_target(&host, &user, port.max(0) as u16) {
        base["ok"] = json!(false);
        base["error_kind"] = json!("invalid-target");
        base["error"] = json!(error.to_string());
        return ProbeResult { value: base };
    }
    if !key_path.is_empty() {
        if let Err(error) = validate_key_path(&key_path) {
            base["ok"] = json!(false);
            base["error_kind"] = json!("invalid-key");
            base["error"] = json!(error.to_string());
            return ProbeResult { value: base };
        }
    }
    let script = ssh_probe_script(entry.get("remoteHermesPath").and_then(Value::as_str));
    let mut command = ProcessCommand::new("ssh");
    command
        .arg("-o")
        .arg("BatchMode=yes")
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-o")
        .arg(format!("ConnectTimeout={timeout_s}"))
        .arg("-p")
        .arg(port.to_string());
    if !key_path.is_empty() {
        let expanded = if let Some(rest) = key_path.strip_prefix("~/") {
            std::env::var("HOME")
                .map(|home| PathBuf::from(home).join(rest))
                .unwrap_or_else(|_| PathBuf::from(&key_path))
        } else {
            PathBuf::from(&key_path)
        };
        command.arg("-i").arg(expanded);
    }
    let target = if user.is_empty() {
        host.clone()
    } else {
        format!("{user}@{host}")
    };
    command
        .arg(target)
        .arg(script)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let output: Result<std::process::Output, std::io::Error> = match command.spawn() {
        Ok(mut child) => (|| {
            let deadline = std::time::Instant::now() + Duration::from_secs(timeout_s + 5);
            loop {
                match child.try_wait()? {
                    Some(_) => return child.wait_with_output(),
                    None => {
                        if std::time::Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return Err(std::io::Error::new(
                                std::io::ErrorKind::TimedOut,
                                "ssh probe timed out",
                            ));
                        }
                        std::thread::sleep(Duration::from_millis(25));
                    }
                }
            }
        })(),
        Err(error) => Err(error),
    };
    let output = match output {
        Ok(output) => output,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
            base["ok"] = json!(false);
            base["error_kind"] = json!("timeout");
            base["error"] = json!(ssh_error_message("timeout", &user, &host, ""));
            return ProbeResult { value: base };
        }
        Err(error) => {
            base["ok"] = json!(false);
            base["error_kind"] = json!("ssh-unavailable");
            base["error"] = json!(format!("Could not run ssh: {error}"));
            return ProbeResult { value: base };
        }
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() {
        let kind = classify_ssh_error(&stderr);
        base["ok"] = json!(false);
        base["error_kind"] = json!(kind);
        base["error"] = json!(ssh_error_message(kind, &user, &host, &stderr));
        return ProbeResult { value: base };
    }
    let lines: Vec<&str> = stdout.lines().map(str::trim).collect();
    let remote_os = lines.first().copied().unwrap_or("");
    let arch = lines.get(1).copied().unwrap_or("");
    let hostname = lines.get(2).copied().unwrap_or("");
    let hermes_path = lines.get(3).copied().filter(|value| !value.is_empty());
    base["ok"] = json!(true);
    base["os"] = json!(remote_os);
    base["arch"] = json!(arch);
    base["hostname"] = json!(hostname);
    base["hermes_installed"] = json!(hermes_path.is_some());
    base["hermes_path"] = hermes_path.map_or(Value::Null, |value| json!(value));
    apply_gateway_probe(&mut base, &stdout);
    ProbeResult { value: base }
}

fn pretty(value: &Value) -> String {
    serde_json::to_string_pretty(value)
        .map(|text| text + "\n")
        .unwrap_or_else(|_| "{}\n".into())
}

pub fn run(home: &ProfileHome, args: MachinesArgs) -> Result<String, AppError> {
    home.ensure()?;
    let command = args
        .command
        .unwrap_or(MachinesCommand::List { json: false });
    let json = match &command {
        MachinesCommand::List { json }
        | MachinesCommand::Add { json, .. }
        | MachinesCommand::Remove { json, .. }
        | MachinesCommand::Test { json, .. }
        | MachinesCommand::Allow { json, .. }
        | MachinesCommand::Deny { json, .. } => *json,
    };
    let result = run_inner(home, command, json);
    match result {
        Ok(Some(output)) => Ok(output),
        Ok(None) => Ok(String::new()),
        Err(MachineError(message)) => {
            if json {
                // Upstream prints the structured error on stdout and exits 1.
                // AppError carries the text; keep it a single JSON document.
                Ok(pretty(&json!({"ok": false, "error": message})))
            } else {
                Err(AppError::InvalidInput(message))
            }
        }
    }
}

/// Like `run`, but reports whether the operation's exit status is non-zero
/// (failed SSH probe, JSON error payload) so tests can inspect it directly.
pub fn run_with_status(home: &ProfileHome, args: MachinesArgs) -> Result<(String, i32), AppError> {
    home.ensure()?;
    let command = args
        .command
        .unwrap_or(MachinesCommand::List { json: false });
    let json = match &command {
        MachinesCommand::List { json }
        | MachinesCommand::Add { json, .. }
        | MachinesCommand::Remove { json, .. }
        | MachinesCommand::Test { json, .. }
        | MachinesCommand::Allow { json, .. }
        | MachinesCommand::Deny { json, .. } => *json,
    };
    match run_inner(home, command, json) {
        Ok(Some(output)) => Ok((output, 0)),
        Ok(None) => Ok((String::new(), 0)),
        Err(MachineError(message)) => {
            if json {
                Ok((pretty(&json!({"ok": false, "error": message})), 1))
            } else {
                Err(AppError::InvalidInput(message))
            }
        }
    }
}

fn run_inner(
    home: &ProfileHome,
    command: MachinesCommand,
    json_output: bool,
) -> MachineResult<Option<String>> {
    let allow = matches!(&command, MachinesCommand::Allow { .. });
    match command {
        MachinesCommand::List { .. } => {
            let registry = public_registry(&read_registry(home));
            let rows: Vec<Value> = registry["connections"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|entry| {
                    let primary = entry["id"] == registry["primary"];
                    let agent_exec = entry["kind"] == "ssh" && entry["agentExec"] == json!(true);
                    json!({
                        "id": entry["id"],
                        "label": entry["label"],
                        "kind": entry["kind"],
                        "target": format_target(entry),
                        "primary": primary,
                        "agent_exec": agent_exec,
                    })
                })
                .collect();
            if json_output {
                return Ok(Some(pretty(&json!({
                    "primary": registry["primary"],
                    "machines": rows,
                }))));
            }
            let mut lines = Vec::new();
            for row in &rows {
                let id = row["id"].as_str().unwrap_or("");
                let kind = row["kind"].as_str().unwrap_or("");
                let target = row["target"].as_str().unwrap_or("");
                let mut flags = Vec::new();
                if row["primary"].as_bool().unwrap_or(false) {
                    flags.push("primary");
                }
                if kind == "ssh" {
                    flags.push(if row["agent_exec"].as_bool().unwrap_or(false) {
                        "agent:on"
                    } else {
                        "agent:off"
                    });
                }
                let suffix = if flags.is_empty() {
                    String::new()
                } else {
                    format!("  [{}]", flags.join(", "))
                };
                lines.push(format!("{id:<18} {kind:<7} {target}{suffix}"));
            }
            Ok(Some(if lines.is_empty() {
                String::new()
            } else {
                lines.join("\n") + "\n"
            }))
        }
        MachinesCommand::Add {
            label,
            target,
            key,
            port,
            hermes_path,
            remote_profile,
            no_agent,
            no_test,
            ..
        } => {
            let parsed = parse_ssh_target(&target, port.map(i64::from))?;
            let key_path = key.trim();
            if !key_path.is_empty() {
                validate_key_path(key_path)?;
            }
            let mut payload = parsed.to_json();
            let map = payload.as_object_mut().unwrap();
            map.insert("kind".into(), json!("ssh"));
            map.insert("label".into(), json!(label));
            map.insert("agentExec".into(), json!(!no_agent));
            if !key_path.is_empty() {
                map.insert("keyPath".into(), json!(key_path));
            }
            if !hermes_path.trim().is_empty() {
                map.insert("remoteHermesPath".into(), json!(hermes_path.trim()));
            }
            if !remote_profile.trim().is_empty() {
                map.insert("remoteProfile".into(), json!(remote_profile.trim()));
            }
            let (entry, _registry) = save_connection(home, &payload)?;
            let probe = if no_test {
                None
            } else {
                Some(probe_ssh_machine(&entry, 15))
            };
            if json_output {
                let out = json!({
                    "saved": entry,
                    "probe": probe.as_ref().map(|probe| probe.value.clone()),
                });
                return Ok(Some(pretty(&out)));
            }
            let mut lines = vec![format!(
                "Saved machine {} ({}) -> {} [agent:{}]",
                entry["id"].as_str().unwrap_or(""),
                entry["label"].as_str().unwrap_or(""),
                format_target(&entry),
                if entry["agentExec"] == json!(true) {
                    "on"
                } else {
                    "off"
                }
            )];
            if let Some(probe) = &probe {
                let prefix = if probe.ok() {
                    "Reachable: "
                } else {
                    "Probe failed "
                };
                lines.push(format!("{prefix}{}", probe.summary()));
            }
            Ok(Some(lines.join("\n") + "\n"))
        }
        MachinesCommand::Remove { name, .. } => {
            let entry = resolve_entry(home, &name)?;
            let id = entry["id"].as_str().unwrap_or("");
            remove_connection(home, id)?;
            if json_output {
                return Ok(Some(pretty(&json!({
                    "removed": id,
                    "label": entry["label"],
                }))));
            }
            Ok(Some(format!(
                "Removed machine {id} ({}).\n",
                entry["label"].as_str().unwrap_or("")
            )))
        }
        MachinesCommand::Allow { name, .. } | MachinesCommand::Deny { name, .. } => {
            let entry = resolve_entry(home, &name)?;
            if entry["kind"] != "ssh" {
                return Err(err(format!(
                    "Machine \"{}\" is {}, not an SSH machine.",
                    entry["label"].as_str().unwrap_or(""),
                    entry["kind"].as_str().unwrap_or("")
                )));
            }
            let mut payload = json!({
                "id": entry["id"],
                "kind": "ssh",
                "label": entry["label"],
                "agentExec": allow,
            });
            // Carry fixed SSH fields so the update does not lose them.
            for field in [
                "host",
                "user",
                "port",
                "keyPath",
                "remoteHermesPath",
                "remoteProfile",
            ] {
                if let Some(value) = entry.get(field) {
                    payload[field] = value.clone();
                }
            }
            let (updated, _) = save_connection(home, &payload)?;
            if json_output {
                return Ok(Some(pretty(&json!({
                    "machine": updated,
                    "agent_exec": allow,
                }))));
            }
            let state = if allow { "enabled" } else { "disabled" };
            Ok(Some(format!(
                "Agent access {state} for {} ({}).\n",
                updated["id"].as_str().unwrap_or(""),
                updated["label"].as_str().unwrap_or("")
            )))
        }
        MachinesCommand::Test { name, .. } => {
            let entries: Vec<Value> = match name {
                Some(name) => {
                    let entry = resolve_entry(home, &name)?;
                    if entry["kind"] != "ssh" {
                        return Err(err(format!(
                            "Machine \"{}\" is {}; `hermes machines test` probes SSH machines.",
                            entry["label"].as_str().unwrap_or(""),
                            entry["kind"].as_str().unwrap_or("")
                        )));
                    }
                    vec![entry]
                }
                None => read_registry(home)["connections"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|row| row["kind"] == "ssh")
                    .cloned()
                    .collect(),
            };
            if entries.is_empty() {
                if json_output {
                    return Ok(Some(pretty(&json!({"results": []}))));
                }
                return Ok(Some("No SSH machines saved.\n".into()));
            }
            let results: Vec<ProbeResult> = entries
                .iter()
                .map(|entry| probe_ssh_machine(entry, 15))
                .collect();
            if json_output {
                let values: Vec<Value> =
                    results.iter().map(|result| result.value.clone()).collect();
                return Ok(Some(pretty(&json!({"results": values}))));
            }
            let lines: Vec<String> = results
                .iter()
                .map(|result| {
                    format!(
                        "{} {:<18} {}",
                        if result.ok() { "OK  " } else { "FAIL" },
                        result.value["id"].as_str().unwrap_or(""),
                        result.summary()
                    )
                })
                .collect();
            Ok(Some(lines.join("\n") + "\n"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gateway_probe_fields() {
        let mut base = json!({"ok": true});
        apply_gateway_probe(
            &mut base,
            "uname\nx\nhost\nbin\nGATEWAY_STATE=running\nGATEWAY_PID=3959914\nGATEWAY_PID_ALIVE=1\nGATEWAY_HEALTH_URL=http://127.0.0.1:8642/health\nGATEWAY_HEALTH_OK=1\nGATEWAY_ONLINE=1\n",
        );
        assert_eq!(base["gateway_state"], json!("running"));
        assert_eq!(base["gateway_pid"], json!(3_959_914));
        assert_eq!(base["gateway_pid_alive"], json!(true));
        assert_eq!(base["gateway_health_ok"], json!(true));
        assert_eq!(base["gateway_online"], json!(true));
        let mut stopped = json!({"ok": true});
        apply_gateway_probe(&mut stopped, "GATEWAY_STATE=stopped\nGATEWAY_ONLINE=0\n");
        assert_eq!(stopped["gateway_state"], json!("stopped"));
        assert_eq!(stopped["gateway_online"], json!(false));
    }

    #[test]
    fn gateway_probe_shell_checks_state_pid_and_health() {
        let shell = gateway_probe_shell();
        assert!(shell.contains("gateway_state.json"));
        assert!(shell.contains("kill -0"));
        assert!(shell.contains("8642/health"));
        assert!(shell.contains("GATEWAY_ONLINE="));
    }
}
