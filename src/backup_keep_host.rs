//! Keep-host backup support for messaging settings (v1.0.5 delta).
//!
//! Mirrors upstream `hermes_cli/backup_keep_host/{messaging,policy}.py` for the
//! pieces Hermes needs in Rust: host-owned env merging and switching transferred
//! messaging bots off.

use serde_json::{json, Map, Value as JsonValue};
use serde_yaml::Value as YamlValue;
use std::collections::{BTreeMap, BTreeSet};

/// Top-level `config.yaml` sections the hosting platform provisions.
pub const HOST_CONFIG_KEYS: &[&str] = &[
    "model",
    "providers",
    "fallback_providers",
    "fallback",
    "auxiliary",
    "nous",
    "auth",
    "web",
    "image_gen",
    "video_gen",
    "tts",
    "stt",
    "dashboard",
    "webapp",
    "cron",
    "max_concurrent_sessions",
    "max_live_sessions",
];

pub const HOST_CONFIG_KEY_SET: &[&str] = HOST_CONFIG_KEYS;
pub const HOST_ENV_PREFIXES: &[&str] = &["NOUS_", "HERMES_", "TOOL_GATEWAY_"];
pub const HOST_ENV_NAMES: &[&str] = &["API_SERVER_KEY"];
pub const NON_BOT_PLATFORMS: &[&str] = &["api_server", "webhook", "msgraph_webhook", "local"];

/// `(platform id, label, credential / enable env names)` for messaging bots.
pub const BUILTIN_BOT_PLATFORMS: &[(&str, &str, &[&str])] = &[
    ("telegram", "Telegram", &["TELEGRAM_BOT_TOKEN"]),
    ("discord", "Discord", &["DISCORD_BOT_TOKEN"]),
    ("whatsapp", "WhatsApp", &["WHATSAPP_ENABLED"]),
    (
        "whatsapp_cloud",
        "WhatsApp Cloud",
        &[
            "WHATSAPP_CLOUD_PHONE_NUMBER_ID",
            "WHATSAPP_CLOUD_ACCESS_TOKEN",
        ],
    ),
    ("slack", "Slack", &["SLACK_BOT_TOKEN"]),
    ("signal", "Signal", &["SIGNAL_HTTP_URL"]),
    ("mattermost", "Mattermost", &["MATTERMOST_TOKEN"]),
    (
        "matrix",
        "Matrix",
        &["MATRIX_ACCESS_TOKEN", "MATRIX_PASSWORD"],
    ),
    (
        "email",
        "Email",
        &[
            "EMAIL_ADDRESS",
            "EMAIL_PASSWORD",
            "EMAIL_IMAP_HOST",
            "EMAIL_SMTP_HOST",
        ],
    ),
    ("sms", "SMS", &["TWILIO_ACCOUNT_SID"]),
    (
        "bluebubbles",
        "BlueBubbles",
        &["BLUEBUBBLES_SERVER_URL", "BLUEBUBBLES_PASSWORD"],
    ),
    ("relay", "Relay", &["GATEWAY_RELAY_URL"]),
    (
        "google_chat",
        "Google Chat",
        &["GOOGLE_CHAT_SERVICE_ACCOUNT"],
    ),
    ("teams", "Teams", &["TEAMS_APP_ID", "TEAMS_APP_PASSWORD"]),
    ("irc", "IRC", &["IRC_SERVER"]),
    ("line", "Line", &["LINE_CHANNEL_ACCESS_TOKEN"]),
    ("ntfy", "ntfy", &["NTFY_TOPIC"]),
    ("simplex", "SimpleX", &["SIMPLEX_WS_URL"]),
    ("buzz", "Buzz", &["BUZZ_TOKEN"]),
    ("photon", "Photon", &["PHOTON_TOKEN"]),
    ("raft", "Raft", &["RAFT_TOKEN"]),
    ("a2a", "A2A", &["A2A_ENABLED"]),
];

/// Config sections that are never a shorthand platform block.
const KNOWN_TOP_LEVEL_SECTIONS: &[&str] = &[
    "model",
    "providers",
    "fallback_providers",
    "fallback",
    "auxiliary",
    "nous",
    "auth",
    "web",
    "image_gen",
    "video_gen",
    "tts",
    "stt",
    "dashboard",
    "webapp",
    "cron",
    "max_concurrent_sessions",
    "max_live_sessions",
    "gateway",
    "platforms",
    "display",
    "plugins",
    "skills",
    "agent",
    "terminal",
    "browser",
    "memory",
    "mcp",
    "logging",
    "security",
    "tools",
    "toolsets",
    "compression",
    "session",
    "approvals",
    "delegation",
    "voice",
    "stt_provider",
    "tts_provider",
    "gateway_timeouts",
    "honcho",
    "status_bar",
];

fn platform_value(raw: &str) -> String {
    raw.trim()
        .to_lowercase()
        .replace('-', "_")
        .replace(' ', "_")
}

pub fn host_env_key(name: &str) -> bool {
    HOST_ENV_NAMES.contains(&name)
        || HOST_ENV_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
}

fn env_name(line: &str) -> String {
    let body = line.trim();
    if body.is_empty() || body.starts_with('#') || !body.contains('=') {
        return String::new();
    }
    let without_export = body.strip_prefix("export ").unwrap_or(body);
    without_export
        .split_once('=')
        .map(|(name, _)| name.trim())
        .unwrap_or("")
        .to_owned()
}

fn host_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| host_env_key(&env_name(line)))
        .map(str::to_owned)
        .collect()
}

/// Archive `.env` with every host-owned name set to the destination's line (in place),
/// dropped when the destination lacks it, and destination-only host lines appended.
pub fn merge_env(archive_text: &str, host_text: &str) -> String {
    let archive = archive_text
        .strip_prefix('\u{feff}')
        .unwrap_or(archive_text);
    let host = host_lines(host_text.strip_prefix('\u{feff}').unwrap_or(host_text));
    if host_lines(archive) == host {
        return archive_text.to_owned();
    }
    let mut remaining: BTreeMap<String, String> = BTreeMap::new();
    for line in &host {
        remaining.insert(env_name(line), line.clone());
    }
    let mut out: Vec<String> = Vec::new();
    for line in archive
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
    {
        let name = env_name(line);
        if host_env_key(&name) {
            if let Some(replacement) = remaining.remove(&name) {
                out.push(replacement);
            }
        } else {
            out.push(line.to_owned());
        }
    }
    // Preserve trailing blank lines from split('\n') only as actual text.
    if archive.ends_with('\n') {
        out.pop();
    }
    for line in remaining.into_values() {
        out.push(line);
    }
    format!("{}\n", out.join("\n"))
}

fn is_truthy_value(value: &str) -> bool {
    let lower = value.trim().to_lowercase();
    !matches!(
        lower.as_str(),
        "" | "0" | "false" | "no" | "off" | "none" | "null"
    )
}

/// Parse physical dotenv lines; resolves `${VAR}` and `${env:VAR}` from file assignments
/// only, never the importing process's environment.
fn dotenv_values(text: &str) -> BTreeMap<String, Option<String>> {
    let mut raw: Vec<(String, Option<String>)> = Vec::new();
    for line in text.lines() {
        let body = line.trim();
        if body.is_empty() || body.starts_with('#') {
            continue;
        }
        let body = body.strip_prefix("export ").unwrap_or(body);
        let Some((name, value)) = body.split_once('=') else {
            continue;
        };
        let name = name.trim().to_owned();
        if name.is_empty() {
            continue;
        }
        let value = value.trim();
        let value = if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
            value[1..value.len() - 1].to_owned()
        } else if value.len() >= 2 && value.starts_with('\'') && value.ends_with('\'') {
            value.to_owned()
        } else {
            // Unquoted trailing comment.
            value
                .split_once(" #")
                .map(|(value, _)| value.trim())
                .unwrap_or(value)
                .to_owned()
        };
        raw.push((name, Some(value)));
    }
    let mut resolved: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (name, value) in &raw {
        resolved.insert(name.clone(), value.clone());
    }
    let lookup = |name: &str,
                  current: &BTreeMap<String, Option<String>>,
                  visiting: &mut BTreeSet<String>|
     -> Option<String> {
        if !visiting.insert(name.to_owned()) {
            return None;
        }
        let result = current
            .get(name)
            .cloned()
            .flatten()
            .map(|value| resolve_refs(&value, current, visiting));
        visiting.remove(name);
        result
    };
    let mut out = BTreeMap::new();
    for (name, value) in &raw {
        let Some(value) = value else {
            out.insert(name.clone(), None);
            continue;
        };
        let mut visiting = BTreeSet::new();
        visiting.insert(name.clone());
        out.insert(
            name.clone(),
            Some(resolve_refs(value, &resolved, &mut visiting)),
        );
    }
    let _ = lookup;
    out
}

fn resolve_refs(
    value: &str,
    values: &BTreeMap<String, Option<String>>,
    visiting: &mut BTreeSet<String>,
) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let reference = &after[..end];
        let name = reference.strip_prefix("env:").unwrap_or(reference);
        let replacement = if visiting.insert(name.to_owned()) {
            let computed = values
                .get(name)
                .and_then(|value| value.clone())
                .map(|nested| resolve_refs(&nested, values, visiting));
            visiting.remove(name);
            computed
        } else {
            None
        };
        match replacement {
            Some(resolved) => out.push_str(&resolved),
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn env_on(values: &BTreeMap<String, Option<String>>) -> BTreeSet<String> {
    let mut on = BTreeSet::new();
    for (name, value) in values {
        let Some(value) = value.as_deref() else {
            continue;
        };
        if !value.is_empty() && (!name.ends_with("_ENABLED") || is_truthy_value(value)) {
            on.insert(name.clone());
        }
    }
    on
}

/// One bot definition: id, card label, env names that turn it on.
#[derive(Debug, Clone)]
pub struct BotDefinition {
    pub id: String,
    pub label: String,
    pub env_names: Vec<String>,
}

pub fn builtin_bots() -> Vec<BotDefinition> {
    BUILTIN_BOT_PLATFORMS
        .iter()
        .map(|(id, label, names)| BotDefinition {
            id: (*id).into(),
            label: (*label).into(),
            env_names: names.iter().map(|name| (*name).into()).collect(),
        })
        .collect()
}

/// Parse legacy `gateway.json` base-layer `platforms.<id>.enabled` flags.
pub fn legacy_flags(raw: &[u8]) -> BTreeMap<String, JsonValue> {
    let text = String::from_utf8_lossy(raw);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(data) = serde_json::from_str::<JsonValue>(text) else {
        return BTreeMap::new();
    };
    let Some(platforms) = data.get("platforms").and_then(JsonValue::as_object) else {
        return BTreeMap::new();
    };
    platforms
        .iter()
        .filter_map(|(id, block)| {
            let block = block.as_object()?;
            block
                .get("enabled")
                .map(|enabled| (platform_value(id), enabled.clone()))
        })
        .collect()
}

fn declared_platforms(
    cfg: &YamlValue,
    legacy: Option<&BTreeMap<String, JsonValue>>,
) -> BTreeSet<String> {
    let mut ids: BTreeSet<String> = legacy
        .into_iter()
        .flat_map(|map| map.keys().cloned())
        .collect();
    for section in [cfg, cfg.get("gateway").unwrap_or(&YamlValue::Null)] {
        if let Some(platforms) = section.get("platforms").and_then(YamlValue::as_mapping) {
            for key in platforms.keys() {
                if let Some(id) = key.as_str() {
                    ids.insert(platform_value(id));
                }
            }
        }
    }
    ids.into_iter()
        .filter(|id| {
            !KNOWN_TOP_LEVEL_SECTIONS.contains(&id.as_str())
                && !NON_BOT_PLATFORMS.contains(&id.as_str())
        })
        .collect()
}

fn mapping_get_mut<'a>(value: &'a mut YamlValue, key: &str) -> Option<&'a mut YamlValue> {
    value
        .as_mapping_mut()?
        .get_mut(YamlValue::String(key.to_owned()))
}

fn blocks<'a>(cfg: &'a YamlValue, pid: &str) -> Vec<&'a YamlValue> {
    let mut out = Vec::new();
    let mut push_holder = |holder: Option<&'a YamlValue>| {
        if let Some(holder) = holder.and_then(YamlValue::as_mapping) {
            for (key, block) in holder {
                if key.as_str().is_some_and(|key| platform_value(key) == pid) && block.is_mapping()
                {
                    out.push(block);
                }
            }
        }
    };
    push_holder(cfg.get("platforms"));
    push_holder(Some(cfg));
    let gateway = cfg.get("gateway");
    push_holder(gateway);
    push_holder(gateway.and_then(|gateway| gateway.get("platforms")));
    out
}

fn yaml_flag_enabled(flag: &YamlValue, env: &BTreeMap<String, Option<String>>) -> bool {
    match flag {
        YamlValue::Bool(value) => *value,
        YamlValue::Number(number) => number.as_i64().unwrap_or(0) != 0,
        YamlValue::String(text) => {
            let mut visiting = BTreeSet::new();
            let expanded = resolve_refs(text, env, &mut visiting);
            is_truthy_value(&expanded)
        }
        _ => false,
    }
}

fn json_truthy(value: &JsonValue) -> bool {
    match value {
        JsonValue::Bool(value) => *value,
        JsonValue::Number(number) => number.as_i64().unwrap_or(0) != 0,
        JsonValue::String(text) => is_truthy_value(text),
        _ => false,
    }
}

/// `cfg` with every messaging bot it would run switched off, and the labels switched off.
pub fn messaging_off(
    cfg: &YamlValue,
    env_text: &str,
    bots: Option<&[BotDefinition]>,
    legacy: Option<&BTreeMap<String, JsonValue>>,
) -> (YamlValue, Vec<String>) {
    let builtin;
    let bots: &[BotDefinition] = match bots {
        Some(bots) => bots,
        None => {
            builtin = builtin_bots();
            &builtin
        }
    };
    let assignments = dotenv_values(env_text);
    let enabled_env = env_on(&assignments);
    let mut out = cfg.clone();
    let bot_map: BTreeMap<String, &BotDefinition> =
        bots.iter().map(|bot| (bot.id.clone(), bot)).collect();
    let extra: BTreeSet<String> = declared_platforms(cfg, legacy)
        .into_iter()
        .filter(|id| !bot_map.contains_key(id))
        .collect();
    let mut off = Vec::new();
    let mut candidates: Vec<String> = bots.iter().map(|bot| bot.id.clone()).collect();
    candidates.extend(extra);
    for pid in candidates {
        let (label, names): (String, Vec<String>) = match bot_map.get(&pid) {
            Some(bot) => (bot.label.clone(), bot.env_names.clone()),
            None => (pid.clone(), Vec::new()),
        };
        let blocks = blocks(&out, &pid);
        let flags: Vec<YamlValue> = blocks
            .iter()
            .filter_map(|block| block.get("enabled").cloned())
            .collect();
        let legacy_on = legacy
            .and_then(|map| map.get(&pid))
            .is_some_and(json_truthy);
        let any_enabled = flags
            .iter()
            .any(|flag| yaml_flag_enabled(flag, &assignments));
        let env_token = names.iter().any(|name| enabled_env.contains(name));
        if !(any_enabled || (flags.is_empty() && (legacy_on || env_token))) {
            continue;
        }
        // Remove `enabled` from every block the gateway reads for this id.
        for holder_path in [
            vec!["platforms"],
            vec![],
            vec!["gateway"],
            vec!["gateway", "platforms"],
        ] {
            let Some(cursor) = holder_path
                .iter()
                .try_fold(&mut out as &mut YamlValue, |node, segment| {
                    mapping_get_mut(node, segment)
                })
            else {
                continue;
            };
            let Some(mapping) = cursor.as_mapping_mut() else {
                continue;
            };
            let matching_keys: Vec<YamlValue> = mapping
                .keys()
                .filter(|key| key.as_str().is_some_and(|key| platform_value(key) == pid))
                .cloned()
                .collect();
            for key in matching_keys {
                if let Some(block) = mapping.get_mut(&key).and_then(YamlValue::as_mapping_mut) {
                    block.remove(YamlValue::String("enabled".into()));
                }
            }
        }
        // Off is `platforms.<pid>.enabled: false`.
        if !out.get("platforms").is_some_and(YamlValue::is_mapping) {
            out.as_mapping_mut().unwrap().insert(
                YamlValue::String("platforms".into()),
                YamlValue::Mapping(Default::default()),
            );
        }
        let platforms = out
            .as_mapping_mut()
            .unwrap()
            .get_mut(YamlValue::String("platforms".into()))
            .unwrap()
            .as_mapping_mut()
            .unwrap();
        let platform_key = platforms
            .keys()
            .find(|key| key.as_str().is_some_and(|key| platform_value(key) == pid))
            .cloned()
            .unwrap_or_else(|| YamlValue::String(pid.clone()));
        let entry = platforms
            .entry(platform_key)
            .or_insert_with(|| YamlValue::Mapping(Default::default()));
        if !entry.is_mapping() {
            *entry = YamlValue::Mapping(Default::default());
        }
        entry
            .as_mapping_mut()
            .unwrap()
            .insert(YamlValue::String("enabled".into()), YamlValue::Bool(false));
        off.push(label);
    }
    (out, off)
}

/// JSON-config convenience for callers that hold config as `serde_json::Value`.
pub fn messaging_off_json(
    cfg: &JsonValue,
    env_text: &str,
    bots: Option<&[BotDefinition]>,
    legacy: Option<&BTreeMap<String, JsonValue>>,
) -> (JsonValue, Vec<String>) {
    let yaml: YamlValue = serde_yaml::to_value(cfg).unwrap_or(YamlValue::Null);
    let (out, off) = messaging_off(&yaml, env_text, bots, legacy);
    (serde_json::to_value(out).unwrap_or(JsonValue::Null), off)
}

/// `config.yaml` with every host-owned top-level section taken from *host_cfg*
/// (removed when the destination lacks it) and all other archive sections kept.
pub fn merge_config(archive_cfg: &JsonValue, host_cfg: &JsonValue) -> JsonValue {
    let mut merged = archive_cfg.as_object().cloned().unwrap_or_default();
    let host = host_cfg.as_object();
    for key in HOST_CONFIG_KEYS {
        match host.and_then(|host| host.get(*key)) {
            Some(value) => {
                merged.insert((*key).to_owned(), value.clone());
            }
            None => {
                merged.remove(*key);
            }
        }
    }
    JsonValue::Object(merged)
}

/// `auth.json` with the destination's Nous Portal sign-in in place of the
/// archive's own in `providers`, `credential_pool`, and `active_provider`.
pub fn merge_auth(archive_store: &JsonValue, host_store: &JsonValue) -> JsonValue {
    let mut merged = archive_store.as_object().cloned().unwrap_or_default();
    let host = host_store.as_object();
    for section in ["providers", "credential_pool"] {
        let ours = host
            .and_then(|host| host.get(section))
            .and_then(JsonValue::as_object);
        if !merged.get(section).is_some_and(JsonValue::is_object) {
            if !ours.is_some_and(|ours| ours.contains_key("nous")) {
                continue;
            }
            merged.insert(section.to_owned(), JsonValue::Object(Map::new()));
        }
        let theirs = merged
            .get_mut(section)
            .and_then(JsonValue::as_object_mut)
            .expect("section inserted as an object");
        theirs.remove("nous");
        if let Some(nous) = ours.and_then(|ours| ours.get("nous")) {
            theirs.insert("nous".to_owned(), nous.clone());
        }
    }
    let archive_active = merged.get("active_provider").and_then(JsonValue::as_str);
    let host_active = host.and_then(|host| host.get("active_provider"));
    if archive_active == Some("nous") || host_active.and_then(JsonValue::as_str) == Some("nous") {
        merged.insert(
            "active_provider".to_owned(),
            host_active.cloned().unwrap_or(JsonValue::Null),
        );
    }
    JsonValue::Object(merged)
}

/// Payload-free summary used for keep-host config hints.
pub fn kept_keys_summary(cfg: &YamlValue) -> Vec<String> {
    HOST_CONFIG_KEYS
        .iter()
        .filter(|key| cfg.get(**key).is_some())
        .map(|key| (*key).to_owned())
        .collect()
}

pub fn json_map(value: &JsonValue) -> Map<String, JsonValue> {
    value.as_object().cloned().unwrap_or_default()
}

pub fn host_owned_json() -> JsonValue {
    json!({
        "host_config_keys": HOST_CONFIG_KEYS,
        "host_env_prefixes": HOST_ENV_PREFIXES,
        "host_env_names": HOST_ENV_NAMES,
    })
}

/// The home's record of its own imports (`backups/imports.json`).
///
/// Mirrors upstream v1.0.6 `hermes_cli/import_record.py`: the record keeps an
/// undo point, exit status and whether a plain restore may have written files,
/// and protects that local state from being restored from a backup.
pub mod import_record {
    use serde_json::{json, Value};
    use std::fs;
    use std::path::{Component, Path, PathBuf};

    pub const RECORD_NAME: &str = "imports.json";
    pub const KEPT: usize = 20;
    pub const UNFINISHED_MARKER: &str = ".transfer-unfinished";
    pub const LOCK_NAME: &str = "imports.lock";

    fn casefolded(value: &std::ffi::OsStr) -> Option<String> {
        value.to_str().map(str::to_lowercase)
    }

    fn normalize_absolute(path: &Path) -> PathBuf {
        let mut out = PathBuf::new();
        for component in path.components() {
            match component {
                Component::CurDir => {}
                Component::ParentDir => {
                    out.pop();
                }
                other => out.push(other.as_os_str()),
            }
        }
        out
    }

    fn canonicalize_existing_prefix(path: &Path) -> PathBuf {
        let normalized = if path.is_absolute() {
            normalize_absolute(path)
        } else {
            path.to_path_buf()
        };
        let mut current = normalized.clone();
        let mut tail: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if let Ok(mut resolved) = fs::canonicalize(&current) {
                for part in tail.iter().rev() {
                    resolved.push(part);
                }
                return resolved;
            }
            let Some(name) = current.file_name().map(|name| name.to_os_string()) else {
                return normalized;
            };
            tail.push(name);
            let Some(parent) = current.parent().map(Path::to_path_buf) else {
                return normalized;
            };
            current = parent;
        }
    }

    fn resolve_path(path: &Path) -> PathBuf {
        if path.is_absolute() {
            canonicalize_existing_prefix(path)
        } else {
            path.to_path_buf()
        }
    }

    fn real_path(path: &str) -> PathBuf {
        let path = Path::new(path);
        let absolute = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        };
        canonicalize_existing_prefix(&absolute)
    }

    /// Mirrors upstream's cross-process record lock. Non-Linux hosts keep the
    /// file open as the same best-effort serialization this crate uses for auth.
    fn lock_record(home: &Path) -> std::io::Result<fs::File> {
        let path = home.join("backups").join(LOCK_NAME);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .open(&path)?;
        #[cfg(target_os = "linux")]
        {
            rustix::fs::flock(&file, rustix::fs::FlockOperation::LockExclusive)
                .map_err(|error| std::io::Error::from_raw_os_error(error.raw_os_error()))?;
        }
        Ok(file)
    }

    /// True for a library-local import record, lock or unfinished marker that
    /// an import never restores over (`protected_destination` upstream).
    pub fn protected_destination(target: &Path) -> bool {
        let Some(name) = target.file_name().and_then(casefolded) else {
            return false;
        };
        if name != RECORD_NAME && name != LOCK_NAME && name != UNFINISHED_MARKER {
            return false;
        }
        let parent = target.parent().unwrap_or_else(|| Path::new(""));
        let parent = if target.is_absolute() {
            resolve_path(parent)
        } else {
            parent.to_path_buf()
        };
        parent
            .file_name()
            .and_then(casefolded)
            .is_some_and(|name| name == "backups")
    }

    fn truthy(value: &Value) -> bool {
        match value {
            Value::Null => false,
            Value::Bool(value) => *value,
            Value::Number(number) => number.as_f64().is_some_and(|number| number != 0.0),
            Value::String(text) => !text.is_empty(),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
        }
    }

    fn optional_string(value: Option<&Value>) -> Option<Option<String>> {
        match value {
            None | Some(Value::Null) => Some(None),
            Some(Value::String(text)) => Some(Some(text.clone())),
            _ => None,
        }
    }

    fn optional_i64(value: Option<&Value>) -> Option<Option<i64>> {
        match value {
            None | Some(Value::Null) => Some(None),
            Some(value) => value.as_i64().map(Some),
        }
    }

    fn optional_i32(value: Option<&Value>) -> Option<Option<i32>> {
        match value {
            None | Some(Value::Null) => Some(None),
            Some(value) => value
                .as_i64()
                .and_then(|number| i32::try_from(number).ok())
                .map(Some),
        }
    }

    fn optional_object(value: Option<&Value>) -> Option<Option<Value>> {
        match value {
            None | Some(Value::Null) => Some(None),
            Some(value) if value.is_object() => Some(Some(value.clone())),
            Some(_) => None,
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ImportEntry {
        pub action_id: Option<String>,
        pub pid: i64,
        pub start_time: Option<i64>,
        pub keep_host: bool,
        pub undo_archive: Option<String>,
        pub exit_code: Option<i32>,
        pub source: Option<String>,
        pub plain_restore_started: bool,
        /// `"profiles"`: agents added beside this machine's own; `result` holds
        /// what it created, so its undo removes exactly those.
        pub kind: Option<String>,
        pub result: Option<Value>,
    }

    impl ImportEntry {
        pub fn parse(raw: &Value) -> Option<Self> {
            let object = raw.as_object()?;
            let pid = object.get("pid")?.as_i64()?;
            let action_id = optional_string(object.get("action_id"))?;
            let start_time = optional_i64(object.get("start_time"))?;
            let undo_archive = optional_string(object.get("undo_archive"))?;
            let exit_code = optional_i32(object.get("exit_code"))?;
            let source = optional_string(object.get("source"))?;
            let kind = optional_string(object.get("kind"))?;
            let result = optional_object(object.get("result"))?;
            let keep_host = object.get("keep_host").is_some_and(truthy);
            // Older records cannot rule out partial writes.
            let plain_restore_started = object
                .get("plain_restore_started")
                .map(truthy)
                .unwrap_or(true);
            Some(Self {
                action_id,
                pid,
                start_time,
                keep_host,
                undo_archive,
                exit_code,
                source,
                plain_restore_started,
                kind,
                result,
            })
        }

        pub fn to_json(&self) -> Value {
            json!({
                "action_id": &self.action_id,
                "pid": self.pid,
                "start_time": self.start_time,
                "keep_host": self.keep_host,
                "undo_archive": &self.undo_archive,
                "exit_code": self.exit_code,
                "source": &self.source,
                "plain_restore_started": self.plain_restore_started,
                "kind": &self.kind,
                "result": &self.result,
            })
        }

        pub fn finished(&self) -> bool {
            self.exit_code.is_some()
        }

        /// Still running: not finished, and its process is the one registered.
        pub fn live(&self) -> bool {
            if self.finished() {
                return false;
            }
            match self.start_time {
                None => pid_exists(self.pid),
                Some(start_time) => process_start_time(self.pid) == Some(start_time),
            }
        }

        pub fn may_replace(&self) -> bool {
            let started = if self.keep_host {
                self.undo_archive.is_some()
            } else {
                self.plain_restore_started
            };
            started || self.live()
        }

        pub fn status(&self) -> Value {
            let live = self.live();
            json!({
                "action_id": &self.action_id,
                "running": live,
                "exit_code": self.exit_code,
                "interrupted": !live && !self.finished(),
                "undo_archive": &self.undo_archive,
            })
        }
    }

    #[cfg(target_os = "linux")]
    fn pid_exists(pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, rest)) = stat.rsplit_once(')') else {
            return false;
        };
        let Some(state) = rest.split_whitespace().next() else {
            return false;
        };
        state != "Z" && state != "X"
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn pid_exists(pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(not(unix))]
    fn pid_exists(pid: i64) -> bool {
        if pid <= 0 {
            return false;
        }
        let Ok(output) = std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/NH"])
            .output()
        else {
            return false;
        };
        String::from_utf8_lossy(&output.stdout).contains(&pid.to_string())
    }

    #[cfg(target_os = "linux")]
    fn process_start_time(pid: i64) -> Option<i64> {
        if pid <= 0 {
            return None;
        }
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let (_, rest) = stat.rsplit_once(')')?;
        // After `)` field 3 (state) is index 0, so field 22 (starttime) is 19.
        rest.split_whitespace().nth(19)?.parse().ok()
    }

    #[cfg(not(target_os = "linux"))]
    fn process_start_time(_pid: i64) -> Option<i64> {
        None
    }

    pub fn record_path(home: &Path) -> PathBuf {
        home.join("backups").join(RECORD_NAME)
    }

    /// The home's entries, oldest first; a missing or unreadable record has none.
    pub fn read_record(home: &Path) -> Vec<ImportEntry> {
        let Ok(bytes) = fs::read(record_path(home)) else {
            return Vec::new();
        };
        let Ok(text) = std::str::from_utf8(&bytes) else {
            return Vec::new();
        };
        let text = text.strip_prefix('\u{feff}').unwrap_or(text);
        let Ok(Value::Array(items)) = serde_json::from_str::<Value>(text) else {
            return Vec::new();
        };
        items.iter().filter_map(ImportEntry::parse).collect()
    }

    pub fn find(home: &Path, action_id: &str) -> Option<ImportEntry> {
        read_record(home)
            .into_iter()
            .rev()
            .find(|entry| entry.action_id.as_deref() == Some(action_id))
    }

    pub fn running(home: &Path) -> Option<ImportEntry> {
        read_record(home)
            .into_iter()
            .rev()
            .find(|entry| entry.live())
    }

    fn same_archive(left: Option<&str>, right: &str) -> bool {
        left.is_some_and(|left| real_path(left) == real_path(right))
    }

    /// True when *archive* is an undo point this home took and a later import
    /// replaced what it undoes. A stopped import that never reached the write
    /// phase replaces nothing.
    pub fn undo_superseded(home: &Path, archive: &str) -> bool {
        let entries = read_record(home);
        if !entries
            .iter()
            .any(|entry| same_archive(entry.undo_archive.as_deref(), archive))
        {
            return false;
        }
        let Some(latest) = entries.iter().rev().find(|entry| entry.may_replace()) else {
            return false;
        };
        if same_archive(latest.undo_archive.as_deref(), archive) {
            return false;
        }
        // Only continue the same incomplete restore, never a completed undo or
        // an older source.
        if latest.keep_host
            && latest.exit_code != Some(0)
            && !latest.live()
            && same_archive(latest.source.as_deref(), archive)
        {
            let pending = fs::read_to_string(home.join("backups").join(UNFINISHED_MARKER))
                .ok()
                .map(|text| {
                    text.strip_prefix('\u{feff}')
                        .unwrap_or(&text)
                        .trim()
                        .to_owned()
                });
            let Some(pending) = pending else {
                return true;
            };
            return !same_archive(latest.undo_archive.as_deref(), &pending);
        }
        true
    }

    fn atomic_json_write(path: &Path, value: &Value) -> std::io::Result<()> {
        use rand::{rngs::OsRng, RngCore};
        use std::io::Write;

        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let bytes = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
        let temp = parent.join(format!(
            ".{RECORD_NAME}.{}.{:016x}.tmp",
            std::process::id(),
            OsRng.next_u64()
        ));
        let write_result = (|| -> std::io::Result<()> {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()
        })();
        let result = match write_result {
            Ok(()) => fs::rename(&temp, path),
            Err(error) => Err(error),
        };
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result
    }

    fn name_text(value: Option<&Value>) -> String {
        match value {
            None | Some(Value::Null) => "None".to_owned(),
            Some(Value::String(text)) => text.clone(),
            Some(Value::Bool(value)) => {
                if *value {
                    "True".to_owned()
                } else {
                    "False".to_owned()
                }
            }
            Some(Value::Number(number)) => number.to_string(),
            Some(other) => other.to_string(),
        }
    }

    /// A copy of agents (`kind="profiles"`) with an agent its Undo has not
    /// removed: its entry is that Undo's only record, so it is never pruned
    /// like replacement history.
    fn undo_outstanding(entry: &ImportEntry) -> bool {
        if entry.kind.as_deref() != Some("profiles") {
            return false;
        }
        let Some(result) = entry.result.as_ref().and_then(Value::as_object) else {
            return false;
        };
        let undone: std::collections::BTreeSet<String> = result
            .get("undone")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|name| name_text(Some(name)))
            .collect();
        result
            .get("created")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_object)
            .any(|item| !undone.contains(&name_text(item.get("name"))))
    }

    fn write_entries_unlocked(home: &Path, entries: &[ImportEntry]) -> std::io::Result<()> {
        let keep_start = entries.len().saturating_sub(KEPT);
        let mut retained: Vec<&ImportEntry> = entries[..keep_start]
            .iter()
            .filter(|entry| entry.live() || undo_outstanding(entry))
            .collect();
        retained.extend(entries[keep_start..].iter());
        let payload = Value::Array(retained.iter().map(|entry| entry.to_json()).collect());
        atomic_json_write(&record_path(home), &payload)
    }

    /// Persist *entries*, keeping every live entry and every outstanding copy
    /// outside the newest [`KEPT`] window so a burst of starts cannot evict an
    /// active import reservation or the record an Undo still needs.
    pub fn write_record(home: &Path, entries: &[ImportEntry]) -> std::io::Result<()> {
        let _lock = lock_record(home)?;
        write_entries_unlocked(home, entries)
    }

    /// Publish a child import before releasing a dashboard's admission lock.
    pub fn register_child(
        home: &Path,
        action_id: &str,
        pid: i64,
        keep_host: bool,
    ) -> std::io::Result<()> {
        let entry = ImportEntry {
            action_id: Some(action_id.to_owned()),
            pid,
            start_time: process_start_time(pid),
            keep_host,
            undo_archive: None,
            exit_code: None,
            source: None,
            plain_restore_started: false,
            kind: None,
            result: None,
        };
        let _lock = lock_record(home)?;
        let mut entries = read_record(home);
        entries.push(entry);
        write_entries_unlocked(home, &entries)
    }

    /// An operation this dashboard runs itself (no child): live while this
    /// process runs and it has no exit code, so it holds the one-import-at-a-
    /// time reservation.
    pub fn register_in_process(home: &Path, action_id: &str, kind: &str) -> std::io::Result<()> {
        let pid = std::process::id() as i64;
        let entry = ImportEntry {
            action_id: Some(action_id.to_owned()),
            pid,
            start_time: process_start_time(pid),
            keep_host: false,
            undo_archive: None,
            exit_code: None,
            source: None,
            plain_restore_started: false,
            kind: Some(kind.to_owned()),
            result: Some(json!({})),
        };
        let _lock = lock_record(home)?;
        let mut entries = read_record(home);
        entries.push(entry);
        write_entries_unlocked(home, &entries)
    }

    /// Apply *change* to the newest entry *action_id* names; false when absent.
    pub fn update_entry(
        home: &Path,
        action_id: &str,
        change: impl FnOnce(&mut ImportEntry),
    ) -> std::io::Result<bool> {
        let _lock = lock_record(home)?;
        let mut entries = read_record(home);
        for entry in entries.iter_mut().rev() {
            if entry.action_id.as_deref() == Some(action_id) {
                change(entry);
                write_entries_unlocked(home, &entries)?;
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn update_own(home: &Path, change: impl FnOnce(&mut ImportEntry)) -> std::io::Result<()> {
        let _lock = lock_record(home)?;
        let mut entries = read_record(home);
        for entry in entries.iter_mut().rev() {
            if entry.pid == std::process::id() as i64 && !entry.finished() {
                change(entry);
                return write_entries_unlocked(home, &entries);
            }
        }
        Ok(())
    }

    /// After maintenance admission, even a failed restore may have replaced files.
    pub fn record_plain_restore_start(home: &Path) -> std::io::Result<()> {
        if !record_path(home).is_file() {
            return Ok(());
        }
        update_own(home, |entry| entry.plain_restore_started = true)
    }

    /// Called by a `--keep-host` import once it has its undo point.
    pub fn record_undo_point(home: &Path, archive: &Path, source: &Path) -> std::io::Result<()> {
        update_own(home, |entry| {
            entry.undo_archive = Some(archive.to_string_lossy().into_owned());
            entry.source = Some(source.to_string_lossy().into_owned());
        })
    }
}
