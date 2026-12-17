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
