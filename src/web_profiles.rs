//! Profile lifecycle routes: active selection, metadata, soul, setup command, export/import and
//! desktop overlays. Resolution and archive work reuse `profile_lifecycle`.

use crate::home::ProfileHome;
use crate::profile_lifecycle;
use crate::web_common::{
    atomic_write_text, detail, json_body, random_hex, read_json_file, require_method,
    write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

const PROFILE_CACHE_TTL: Duration = Duration::from_secs(5);
const PROFILE_CACHE_MAX: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    Some(FileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    })
}

fn sensitive_stamp(path: &Path) -> Option<FileStamp> {
    match file_stamp(path) {
        Some(stamp) => Some(stamp),
        None => Some(FileStamp {
            len: 0,
            modified: None,
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ProfileFingerprint(Vec<(String, Vec<Option<FileStamp>>)>);

/// Fingerprint of every input a profile-scoped read can observe. Ordered so `all` scans and
/// single-profile scans produce different stamps.
fn profile_fingerprint(root: &ProfileHome, targets: &[ProfileHome]) -> ProfileFingerprint {
    let active = root
        .active_profile()
        .ok()
        .flatten()
        .unwrap_or_else(|| root.name.clone());
    let names = profile_lifecycle::list_profiles(&root.root)
        .unwrap_or_else(|_| vec!["default".to_owned()])
        .join(",");
    let mut entries = targets
        .iter()
        .map(|profile| {
            let state = profile.state_path();
            let wal = with_suffix(&state, "-wal");
            let config = profile.config_path();
            let env_file = profile.home.join(".env");
            let skills = profile.home.join("skills");
            let meta = profile.home.join("profile.yaml");
            let stamps = vec![
                file_stamp(&state),
                file_stamp(&wal),
                sensitive_stamp(&config),
                sensitive_stamp(&meta),
                sensitive_stamp(&env_file),
                file_stamp(&skills),
                file_stamp(&profile.home.join("sessions-meta.json")),
                file_stamp(&profile.home.join("projects.db")),
            ];
            (profile.name.clone(), stamps)
        })
        .collect::<Vec<_>>();
    entries.push((format!("__active__:{active}"), Vec::new()));
    entries.push((format!("__list__:{names}"), Vec::new()));
    ProfileFingerprint(entries)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut raw = path.as_os_str().to_os_string();
    raw.push(suffix);
    PathBuf::from(raw)
}

struct ProfileCacheEntry {
    key: String,
    fingerprint: ProfileFingerprint,
    at: Instant,
    value: Value,
}

static PROFILE_CACHE: std::sync::Mutex<Vec<ProfileCacheEntry>> = std::sync::Mutex::new(Vec::new());
static PROFILE_CACHE_REFRESH: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn clear_profile_cache() {
    if let Ok(mut cache) = PROFILE_CACHE.lock() {
        cache.clear();
    }
}

fn cache_lookup(key: &str, fingerprint: &ProfileFingerprint) -> Option<Value> {
    let now = Instant::now();
    let mut cache = PROFILE_CACHE.lock().ok()?;
    cache.retain(|entry| now.saturating_duration_since(entry.at) < PROFILE_CACHE_TTL);
    cache
        .iter()
        .find(|entry| entry.key == key && entry.fingerprint == *fingerprint)
        .map(|entry| entry.value.clone())
}

fn cache_store(key: String, fingerprint: ProfileFingerprint, value: &Value) {
    if let Ok(mut cache) = PROFILE_CACHE.lock() {
        cache.retain(|entry| entry.key != key || entry.fingerprint != fingerprint);
        cache.push(ProfileCacheEntry {
            key,
            fingerprint,
            at: Instant::now(),
            value: value.clone(),
        });
        if cache.len() > PROFILE_CACHE_MAX {
            let excess = cache.len() - PROFILE_CACHE_MAX;
            cache.drain(0..excess);
        }
    }
}

/// Acquire the singleflight refresh lock after a fast-path cache check. Returns the existing
/// cached payload when another caller populated the same fingerprint while we waited.
fn begin_profile_scan(
    key: &str,
    fingerprint: &ProfileFingerprint,
) -> (std::sync::MutexGuard<'static, ()>, Option<Value>) {
    if let Some(cached) = cache_lookup(key, fingerprint) {
        let guard = PROFILE_CACHE_REFRESH
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        return (guard, Some(cached));
    }
    let guard = PROFILE_CACHE_REFRESH
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let cached = cache_lookup(key, fingerprint);
    (guard, cached)
}

fn query_cache_key(request: &Request) -> String {
    // Query order is not semantic; normalize so `?a=1&b=2` and `?b=2&a=1` share an entry.
    let mut pairs: BTreeMap<&str, &str> = BTreeMap::new();
    for (name, value) in &request.query {
        pairs.insert(name.as_str(), value.as_str());
    }
    let mut key = request.path.clone();
    for (name, value) in pairs {
        key.push('\u{1f}');
        key.push_str(name);
        key.push('=');
        key.push_str(value);
    }
    key
}

fn resolve(root: &ProfileHome, name: &str) -> Result<ProfileHome, Response> {
    let name = name.trim();
    if name.is_empty() {
        return Err(detail(404, "Profile not found"));
    }
    let profile = root
        .for_name(name)
        .map_err(|_| detail(404, format!("Profile '{name}' not found")))?;
    if !profile.home.is_dir() && name != "default" {
        return Err(detail(404, format!("Profile '{name}' not found")));
    }
    Ok(profile)
}

fn meta_path(profile: &ProfileHome) -> PathBuf {
    profile.home.join("profile.yaml")
}

fn read_meta(profile: &ProfileHome) -> Value {
    let path = meta_path(profile);
    let Ok(text) = fs::read_to_string(&path) else {
        return json!({});
    };
    let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return json!({});
    };
    serde_json::to_value(yaml).unwrap_or_else(|_| json!({}))
}

fn write_meta(profile: &ProfileHome, meta: &Value) -> Result<(), String> {
    let mut text = serde_yaml::to_string(meta).map_err(|error| error.to_string())?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    let result = crate::web_common::atomic_write_text(&meta_path(profile), &text);
    clear_profile_cache();
    result
}

fn soul_content(profile: &ProfileHome) -> (String, bool) {
    let path = profile.soul_file();
    match fs::read_to_string(&path) {
        Ok(text) => (text.trim_start_matches('\u{feff}').to_owned(), true),
        Err(_) => (String::new(), false),
    }
}

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path == "/api/profiles" || path == "/api/profiles/" {
        return Some(profiles_root(request, home));
    }
    if !path.starts_with("/api/profiles/") {
        return None;
    }
    let rest = &path["/api/profiles/".len()..];
    if rest == "sessions" || rest.starts_with("sessions/") {
        return Some(sessions_routes(request, home, rest));
    }
    if rest.is_empty() {
        return None;
    }
    Some(route(request, home, rest))
}

fn profile_payload(root: &ProfileHome, name: &str) -> Value {
    let profile = match root.for_name(name) {
        Ok(profile) => profile,
        Err(_) => return json!({}),
    };
    let meta = read_meta(&profile);
    let route = crate::web_server::configured_provider_route(&profile);
    let skill_count = fs::read_dir(profile.home.join("skills"))
        .map(|entries| entries.flatten().count())
        .unwrap_or(0);
    let display_name = meta
        .get("display_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    json!({
        "name": profile.name,
        "path": profile.home.to_string_lossy(),
        "is_default": profile.is_default(),
        "active": root.active_profile().ok().flatten().as_deref().unwrap_or("default") == profile.name,
        "model": route.as_ref().map(|route| route.model.clone()),
        "provider": route.as_ref().map(|route| route.provider.clone()),
        "has_env": profile.home.join(".env").is_file(),
        "skill_count": skill_count,
        "gateway_running": false,
        "description": meta.get("description").and_then(Value::as_str).unwrap_or(""),
        "description_auto": meta.get("description_auto").and_then(Value::as_bool).unwrap_or(false),
        "display_name": display_name,
        "bot_title": meta.get("bot_title").and_then(Value::as_str).unwrap_or(""),
        "ui_meta": meta.get("ui_meta").cloned().unwrap_or_else(|| json!({})),
        "distribution_name": meta.get("distribution_name").cloned().unwrap_or(Value::Null),
        "distribution_version": meta.get("distribution_version").cloned().unwrap_or(Value::Null),
        "distribution_source": meta.get("distribution_source").cloned().unwrap_or(Value::Null),
        "has_alias": false,
    })
}

fn profiles_root(request: &Request, root: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let key = format!("profiles:{}", root.root.display());
            let targets = profile_targets(root, Some(&root.name));
            let fingerprint = profile_fingerprint(root, &targets);
            let (_refresh, cached) = begin_profile_scan(&key, &fingerprint);
            if let Some(cached) = cached {
                return Response::json(200, &cached);
            }
            let names = profile_lifecycle::list_profiles(&root.root)
                .unwrap_or_else(|_| vec!["default".to_owned()]);
            let profiles: Vec<Value> = names
                .iter()
                .map(|name| profile_payload(root, name))
                .collect();
            let payload = json!({"profiles": profiles, "unfinished_deletes": []});
            cache_store(key, fingerprint, &payload);
            Response::json(200, &payload)
        }
        "POST" => create_profile_route(request, root),
        _ => detail(405, "Method Not Allowed"),
    }
}

fn copy_entry(source: &Path, target: &Path) -> std::io::Result<()> {
    let metadata = std::fs::symlink_metadata(source)?;
    if metadata.file_type().is_symlink() {
        let resolved = std::fs::canonicalize(source)?;
        if resolved.is_dir() {
            return copy_tree_contents(&resolved, target);
        }
        std::fs::copy(&resolved, target)?;
        return Ok(());
    }
    if metadata.is_dir() {
        std::fs::create_dir_all(target)?;
        if let Ok(entries) = std::fs::read_dir(source) {
            for entry in entries.flatten() {
                copy_entry(&entry.path(), &target.join(entry.file_name()))?;
            }
        }
        return Ok(());
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, target)?;
    Ok(())
}

fn copy_tree_contents(source: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(target)?;
    for entry in std::fs::read_dir(source)?.flatten() {
        copy_entry(&entry.path(), &target.join(entry.file_name()))?;
    }
    Ok(())
}

pub(crate) fn clone_profile_files(source: &ProfileHome, target: &ProfileHome, clone_all: bool) {
    let allowed = [
        "config.yaml",
        "config.json",
        "SOUL.md",
        ".env",
        "skills",
        "memories",
        "cron",
        "plugins",
    ];
    let excluded = [
        "state.db",
        "state.db-wal",
        "state.db-shm",
        "sessions-meta.json",
        "projects.db",
        "projects.db-wal",
        "projects.db-shm",
        "active_profile",
        "gateway.lock",
    ];
    let Ok(entries) = std::fs::read_dir(&source.home) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if excluded.iter().any(|item| *item == name) {
            continue;
        }
        if !clone_all && !allowed.iter().any(|item| *item == name) {
            continue;
        }
        let _ = copy_entry(&entry.path(), &target.home.join(name.as_ref()));
    }
}

const CHANNEL_PLATFORM_IDS: &[&str] = &[
    "telegram",
    "discord",
    "whatsapp",
    "whatsapp_cloud",
    "slack",
    "signal",
    "mattermost",
    "matrix",
    "email",
    "sms",
    "api_server",
    "webhook",
    "msgraph_webhook",
    "bluebubbles",
    "relay",
    "homeassistant",
    "yuanbao",
    "dingtalk",
    "wecom",
    "wecom_callback",
    "weixin",
    "qqbot",
    "feishu",
];

fn profile_auth(profile: &ProfileHome) -> PathBuf {
    profile.home.join("auth.json")
}

fn raw_config(profile: &ProfileHome) -> Value {
    if !profile.config_path().is_file() {
        return json!({});
    }
    crate::config::parse_config_mapping(&profile.config_path())
        .map(|value| serde_json::to_value(value).unwrap_or_else(|_| json!({})))
        .unwrap_or_else(|_| json!({}))
}

fn write_raw_config(profile: &ProfileHome, value: &Value) -> Result<(), String> {
    let yaml: serde_yaml::Value =
        serde_json::from_value(value.clone()).map_err(|error| error.to_string())?;
    crate::config::atomic_write(&profile.config_path(), &yaml).map_err(|error| error.to_string())
}

fn read_env_pairs(path: &Path) -> Vec<(String, String)> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut pairs = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let trimmed = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }
        pairs.push((
            key.to_owned(),
            value.trim().trim_matches('"').trim_matches('\'').to_owned(),
        ));
    }
    pairs
}

fn env_has_values(path: &Path) -> bool {
    read_env_pairs(path)
        .iter()
        .any(|(_, value)| !value.is_empty())
}

fn env_key_is_channel(key: &str, source: Option<&ProfileHome>) -> bool {
    if key == "GATEWAY_ALLOW_ALL_USERS"
        || key == "GATEWAY_ALLOWED_USERS"
        || key.starts_with("GATEWAY_RELAY_")
    {
        return true;
    }
    if key.starts_with("QQ_") {
        return true;
    }
    let shared = key.starts_with("EMAIL_") || key.starts_with("TWILIO_");
    if shared {
        let policy = [
            "_ALLOWED_USERS",
            "_ALLOW_ALL_USERS",
            "_ALLOWED_CHATS",
            "_HOME_CHANNEL",
            "_HOME_ADDRESS",
        ]
        .iter()
        .any(|marker| key.contains(marker));
        if policy {
            return true;
        }
        let platform = if key.starts_with("TWILIO_") {
            "sms"
        } else {
            "email"
        };
        let active = match source {
            Some(source) => {
                let config = raw_config(source);
                let section_enabled = config
                    .get("platforms")
                    .and_then(|value| value.get(platform))
                    .or_else(|| config.get(platform));
                if let Some(value) = section_enabled {
                    if value.get("enabled").and_then(Value::as_bool) == Some(false) {
                        false
                    } else {
                        true
                    }
                } else {
                    let env = read_env_pairs(&source.env_path());
                    let has = |name: &str| env.iter().any(|(k, v)| k == name && !v.is_empty());
                    if platform == "email" {
                        has("EMAIL_ADDRESS") && has("EMAIL_PASSWORD")
                    } else {
                        has("TWILIO_ACCOUNT_SID") && has("TWILIO_AUTH_TOKEN")
                    }
                }
            }
            None => false,
        };
        if !active {
            return false;
        }
    }
    CHANNEL_PLATFORM_IDS.iter().any(|id| {
        let prefix = format!("{}_", id.to_ascii_uppercase().replace('-', "_"));
        key.starts_with(&prefix)
    })
}

fn strip_channel_env_file(path: &Path, source: Option<&ProfileHome>) -> bool {
    let Ok(text) = fs::read_to_string(path) else {
        return false;
    };
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut kept = Vec::new();
    let mut removed = false;
    for line in body.lines() {
        let trimmed = line.trim();
        let key = if trimmed.is_empty() || trimmed.starts_with('#') {
            None
        } else {
            let content = trimmed
                .strip_prefix("export ")
                .map(str::trim_start)
                .unwrap_or(trimmed);
            content
                .split_once('=')
                .map(|(key, _)| key.trim())
                .filter(|key| !key.is_empty())
        };
        if key.is_some_and(|key| env_key_is_channel(key, source)) {
            removed = true;
        } else {
            kept.push(line);
        }
    }
    if !removed {
        return false;
    }
    let mut output = kept.join("\n");
    if body.ends_with('\n') || !kept.is_empty() {
        output.push('\n');
    }
    atomic_write_text(path, &output).is_ok()
}

fn strip_channel_config(profile: &ProfileHome) -> bool {
    let mut config = raw_config(profile);
    let Some(object) = config.as_object_mut() else {
        return false;
    };
    let mut removed = false;
    if object.remove("platforms").is_some()
        || object.remove("multiplex_profiles").is_some()
        || object.remove("profile_routes").is_some()
    {
        removed = true;
    }
    for id in CHANNEL_PLATFORM_IDS {
        if object.remove(*id).is_some() {
            removed = true;
        }
    }
    if let Some(gateway) = object.get_mut("gateway").and_then(Value::as_object_mut) {
        for key in ["platforms", "multiplex_profiles", "profile_routes"] {
            if gateway.remove(key).is_some() {
                removed = true;
            }
        }
        for id in CHANNEL_PLATFORM_IDS {
            if gateway.remove(*id).is_some() {
                removed = true;
            }
        }
        if gateway.is_empty() {
            object.remove("gateway");
        }
    }
    if removed {
        let _ = write_raw_config(profile, &config);
    }
    removed
}

fn remove_path(path: &Path) {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            let _ = fs::remove_file(path);
        } else {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn strip_channel_state(profile: &ProfileHome) {
    let fixed = [
        "platforms",
        "pairing",
        "whatsapp",
        "gateway",
        "channel_directory.json",
        "channel_aliases.json",
    ];
    for name in fixed {
        remove_path(&profile.home.join(name));
    }
    let prefixes: Vec<String> = CHANNEL_PLATFORM_IDS
        .iter()
        .map(|id| format!("{id}_"))
        .collect();
    if let Ok(entries) = fs::read_dir(&profile.home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if prefixes.iter().any(|prefix| name.starts_with(prefix)) {
                remove_path(&entry.path());
            }
        }
    }
}

#[cfg(unix)]
fn make_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(metadata) = fs::metadata(path) {
        let mut permissions = metadata.permissions();
        permissions.set_mode(0o600);
        let _ = fs::set_permissions(path, permissions);
    }
}

#[cfg(not(unix))]
fn make_private(_path: &Path) {}

fn strip_single_use_auth_grants(auth_path: &Path) -> Vec<String> {
    let Some(singleton) = auth_path
        .parent()
        .map(|parent| parent.join(".anthropic_oauth.json"))
    else {
        return Vec::new();
    };
    remove_path(&singleton);
    let Ok(text) = fs::read_to_string(auth_path) else {
        return Vec::new();
    };
    let Ok(mut store) = serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) else {
        return Vec::new();
    };
    let Some(root) = store.as_object_mut() else {
        return Vec::new();
    };
    let mut stripped = std::collections::BTreeSet::new();
    let mut changed = false;
    const SINGLE_USE: &[&str] = &["anthropic", "openai-codex", "xai-oauth"];
    let forkable = |provider: &str, entry: &Value| -> bool {
        let Some(row) = entry.as_object() else {
            return false;
        };
        let refresh = row
            .get("refresh_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| !value.is_empty());
        if provider == "nous" {
            // Local Nous Portal support is removed; never fork its stored credentials.
            return true;
        }
        let auth_type = row
            .get("auth_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let access_token = row
            .get("access_token")
            .and_then(Value::as_str)
            .unwrap_or("");
        auth_type == "oauth" || refresh || access_token.starts_with("sk-ant-oat")
    };
    if let Some(pool) = root
        .get_mut("credential_pool")
        .and_then(Value::as_object_mut)
    {
        for provider in SINGLE_USE {
            let Some(Value::Array(entries)) = pool.get(*provider) else {
                continue;
            };
            let kept: Vec<Value> = entries
                .iter()
                .filter(|entry| !forkable(provider, entry))
                .cloned()
                .collect();
            if kept.len() != entries.len() {
                changed = true;
                stripped.insert((*provider).to_owned());
                if kept.is_empty() {
                    pool.remove(*provider);
                } else {
                    pool.insert((*provider).to_owned(), Value::Array(kept));
                }
            }
        }
    }
    if let Some(providers) = root.get_mut("providers").and_then(Value::as_object_mut) {
        for provider in ["openai-codex", "xai-oauth"] {
            let refresh = providers.get(provider).is_some_and(|block| {
                let tokens = block
                    .get("tokens")
                    .filter(|tokens| tokens.is_object())
                    .unwrap_or(block);
                tokens
                    .get("refresh_token")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .is_some_and(|value| !value.is_empty())
            });
            if refresh {
                providers.remove(provider);
                changed = true;
                stripped.insert(provider.to_owned());
            }
        }
    }
    if changed {
        if let Ok(text) = serde_json::to_string_pretty(&store) {
            let _ = atomic_write_text(auth_path, &text);
        }
    }
    stripped.into_iter().collect()
}

fn strip_bearer_prefix(token: &str) -> &str {
    let trimmed = token.trim();
    if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
        trimmed[7..].trim()
    } else {
        trimmed
    }
}

fn mcp_env_key(name: &str) -> String {
    let suffix: String = name
        .to_ascii_uppercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let suffix = suffix.trim_matches('_');
    format!("MCP_{suffix}_API_KEY")
}

fn upsert_env_value(path: &Path, key: &str, value: &str) -> Result<(), String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let body = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut lines: Vec<String> = body.lines().map(str::to_owned).collect();
    let prefix_export = "export ";
    let mut replaced = false;
    for line in &mut lines {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let content = trimmed
            .strip_prefix(prefix_export)
            .map(str::trim_start)
            .unwrap_or(trimmed);
        if content
            .split_once('=')
            .is_some_and(|(name, _)| name.trim() == key)
        {
            *line = format!("{key}={value}");
            replaced = true;
            break;
        }
    }
    if !replaced {
        lines.push(format!("{key}={value}"));
    }
    let mut output = lines.join("\n");
    output.push('\n');
    atomic_write_text(path, &output)
}

fn normalize_mcp_server(
    server: &Value,
) -> Result<(String, Value, Option<(String, String)>), String> {
    let Some(object) = server.as_object() else {
        return Err("server must be an object".to_owned());
    };
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "Server name is required".to_owned())?
        .to_owned();
    let url = object
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let command = object
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let auth = object
        .get("auth")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase();
    let bearer_token = object
        .get("bearer_token")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if url.is_empty() == command.is_empty() {
        return Err("Provide exactly one of URL (HTTP/SSE) or command (stdio)".to_owned());
    }
    if !matches!(auth.as_str(), "none" | "header" | "oauth") {
        return Err(format!("Unsupported auth mode: {auth}"));
    }
    let args_nonempty = object
        .get("args")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty());
    let env_nonempty = object
        .get("env")
        .and_then(Value::as_object)
        .is_some_and(|items| !items.is_empty());
    let mut entry = serde_json::Map::new();
    let mut token = None;
    if !url.is_empty() {
        if args_nonempty {
            return Err("Arguments are only supported for stdio MCP servers".to_owned());
        }
        if env_nonempty {
            return Err(
                "Environment variables are only supported for stdio MCP servers".to_owned(),
            );
        }
        if auth == "header" {
            let normalized = strip_bearer_prefix(bearer_token.as_deref().unwrap_or(""));
            if normalized.is_empty() || normalized.eq_ignore_ascii_case("bearer") {
                return Err("Bearer token is required".to_owned());
            }
            let key = mcp_env_key(&name);
            entry.insert(
                "headers".to_owned(),
                json!({"Authorization": format!("Bearer ${{{key}}}")}),
            );
            token = Some((key, normalized.to_owned()));
        } else if bearer_token.is_some() {
            return Err("Bearer token requires header authentication".to_owned());
        }
        entry.insert("url".to_owned(), json!(url));
        if auth == "oauth" {
            entry.insert("auth".to_owned(), json!("oauth"));
        }
    } else {
        if auth != "none" || bearer_token.is_some() {
            return Err("HTTP authentication is not supported for stdio MCP servers".to_owned());
        }
        entry.insert("command".to_owned(), json!(command));
        if let Some(args) = object
            .get("args")
            .and_then(Value::as_array)
            .filter(|items| !items.is_empty())
        {
            let args: Vec<String> = args
                .iter()
                .map(|item| item.as_str().map(str::to_owned))
                .collect::<Option<_>>()
                .ok_or_else(|| "Arguments must be strings".to_owned())?;
            entry.insert("args".to_owned(), json!(args));
        }
        if let Some(env) = object
            .get("env")
            .and_then(Value::as_object)
            .filter(|items| !items.is_empty())
        {
            let env: serde_json::Map<String, Value> = env
                .iter()
                .map(|(key, value)| {
                    value
                        .as_str()
                        .map(|value| (key.clone(), Value::String(value.to_owned())))
                        .ok_or_else(|| "Environment values must be strings".to_owned())
                })
                .collect::<Result<_, _>>()?;
            entry.insert("env".to_owned(), Value::Object(env));
        }
    }
    Ok((name, Value::Object(entry), token))
}

fn create_profile_route(request: &Request, root: &ProfileHome) -> Response {
    clear_profile_cache();
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(name) = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return detail(400, "name is required");
    };
    let explicit_source = body
        .get("clone_from")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let clone_all = body
        .get("clone_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_from_default = body
        .get("clone_from_default")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let no_skills = body
        .get("no_skills")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_channels = body
        .get("clone_channels")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mirror_credentials = body
        .get("mirror_credentials")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let share_auth_requested = body
        .get("share_auth")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let (clone_from, clone_config): (Option<String>, bool) = if !explicit_source.is_empty() {
        (Some(explicit_source.clone()), !clone_all)
    } else if clone_all {
        (Some("default".to_owned()), false)
    } else if clone_from_default {
        (Some("default".to_owned()), true)
    } else {
        (None, false)
    };
    let cloning = clone_from.is_some();
    if no_skills && cloning {
        return detail(
            400,
            "--no-skills is mutually exclusive with --clone / --clone-from / --clone-all (cloning explicitly copies skills from the source profile).",
        );
    }
    if clone_channels && !cloning {
        return detail(
            400,
            "--clone-channels only applies to a clone (--clone / --clone-from or --clone-all).",
        );
    }
    let source = match clone_from.as_deref() {
        Some(source) => match resolve(root, source) {
            Ok(profile) => Some(profile),
            Err(_) => return detail(404, format!("Profile '{source}' not found")),
        },
        None => None,
    };
    let profile = match profile_lifecycle::create_profile(&root.root, name, None) {
        Ok(profile) => profile,
        Err(error) => return error_response(error),
    };
    let mut warnings = Vec::new();
    if let Some(source) = source.as_ref() {
        if clone_all || clone_config {
            clone_profile_files(source, &profile, clone_all);
        }
        if clone_all && !clone_channels {
            strip_channel_state(&profile);
        }
        make_private(&profile.env_path());
        if profile.config_path().is_file() {
            make_private(&profile.config_path());
        }
        if profile_auth(&profile).is_file() {
            make_private(&profile_auth(&profile));
        }
        if !clone_channels {
            if profile.env_path().is_file() {
                strip_channel_env_file(&profile.env_path(), Some(source));
            }
            strip_channel_config(&profile);
        }
    }
    let mut kept_root: Vec<String> = Vec::new();
    let auth_home = if cloning {
        match source.as_ref() {
            Some(source) if profile_auth(source).is_file() => profile_auth(source),
            _ => root.root.join("auth.json"),
        }
    } else if profile_auth(root).is_file() {
        profile_auth(root)
    } else {
        root.root.join("auth.json")
    };
    let auth_home_is_root = auth_home == root.root.join("auth.json");
    if clone_all && profile_auth(&profile).is_file() {
        kept_root = strip_single_use_auth_grants(&profile_auth(&profile));
    }
    if mirror_credentials {
        if env_has_values(&root.env_path()) && !env_has_values(&profile.env_path()) {
            match fs::copy(root.env_path(), profile.env_path()) {
                Ok(_) => {
                    make_private(&profile.env_path());
                    if !clone_channels {
                        strip_channel_env_file(&profile.env_path(), Some(root));
                    }
                }
                Err(error) => warnings.push(format!(".env copy: {error}")),
            }
        }
        let share_auth = share_auth_requested && auth_home_is_root;
        if !share_auth && !profile_auth(&profile).exists() && auth_home.is_file() {
            match fs::copy(&auth_home, profile_auth(&profile)) {
                Ok(_) => {
                    make_private(&profile_auth(&profile));
                    kept_root = strip_single_use_auth_grants(&profile_auth(&profile));
                }
                Err(error) => warnings.push(format!("auth.json copy: {error}")),
            }
        }
        if !clone_all && profile_auth(&profile).is_file() && kept_root.is_empty() && !share_auth {
            kept_root = strip_single_use_auth_grants(&profile_auth(&profile));
        }
        let mut target_config = raw_config(&profile);
        let launch_config = raw_config(root);
        let mut config_changed = false;
        if let (Some(target_object), Some(launch_object)) =
            (target_config.as_object_mut(), launch_config.as_object())
        {
            for section in ["stt", "tts", "voice"] {
                if let Some(value) = launch_object.get(section) {
                    let present = value.as_object().is_some_and(|object| !object.is_empty())
                        || value.as_str().is_some_and(|text| !text.trim().is_empty());
                    if present && !target_object.contains_key(section) {
                        target_object.insert(section.to_owned(), value.clone());
                        config_changed = true;
                    }
                }
            }
        }
        if config_changed {
            if let Err(error) = write_raw_config(&profile, &target_config) {
                warnings.push(format!("voice sections: {error}"));
            }
        }
        if !kept_root.is_empty() && !auth_home_is_root {
            let keyed: Vec<String> = kept_root
                .iter()
                .filter(|provider| {
                    fs::read_to_string(profile_auth(&profile))
                        .ok()
                        .and_then(|text| {
                            serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).ok()
                        })
                        .and_then(|store| {
                            store
                                .get("credential_pool")
                                .and_then(|pool| pool.get(provider.as_str()))
                                .and_then(Value::as_array)
                                .map(|rows| !rows.is_empty())
                        })
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            let default_uses: Vec<String> = kept_root
                .iter()
                .filter(|provider| !keyed.contains(provider))
                .cloned()
                .collect();
            for (names, uses) in [
                (default_uses, "the default profile's login"),
                (keyed, "the credential copied with it"),
            ] {
                if !names.is_empty() {
                    warnings.push(format!(
                        "subscription logins not carried over ({}): the profile uses {}; run `hermes -p {} auth add <provider>` to sign it in separately",
                        names.join(", "),
                        uses,
                        name
                    ));
                }
            }
        }
    }
    if no_skills {
        let _ = crate::web_common::atomic_write_text(
            &profile.home.join(".no-bundled-skills"),
            "This profile opted out of bundled-skill seeding (`hermes profile create --no-skills`).\nDelete this file to re-enable sync on the next `hermes update`.\n",
        );
    }
    let mut meta = read_meta(&profile);
    if let Some(description) = body.get("description").and_then(Value::as_str) {
        if !description.trim().is_empty() {
            if let Some(object) = meta.as_object_mut() {
                object.insert("description".to_owned(), json!(description.trim()));
                object.insert("description_auto".to_owned(), json!(false));
            }
            if let Err(error) = write_meta(&profile, &meta) {
                warnings.push(error);
            }
        }
    }
    let soul_set = body.get("soul").and_then(Value::as_str);
    if let Some(soul) = soul_set {
        if let Err(error) = crate::web_common::atomic_write_text(&profile.soul_file(), soul) {
            warnings.push(error);
        }
    }
    let mut model_set = false;
    let mut model_error = String::new();
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !provider.is_empty() && !model.is_empty() {
        let mut config = raw_config(&profile);
        if !config.is_object() {
            config = json!({});
        }
        let mut synthetic_json = json!({"model": {"provider": provider, "default": model}});
        if let Some(providers) = config.get("providers") {
            synthetic_json["providers"] = providers.clone();
        }
        if let Some(custom_providers) = config.get("custom_providers") {
            synthetic_json["custom_providers"] = custom_providers.clone();
        }
        let synthetic: serde_yaml::Value =
            serde_json::from_value(synthetic_json).unwrap_or(serde_yaml::Value::Null);
        match crate::config::validate_model_route(&synthetic) {
            Ok(_) => {
                let object = config.as_object_mut().expect("object");
                let mut model_section = object
                    .get("model")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                model_section.insert("provider".to_owned(), json!(provider));
                model_section.insert("default".to_owned(), json!(model));
                object.insert("model".to_owned(), Value::Object(model_section));
                match write_raw_config(&profile, &config) {
                    Ok(()) => model_set = true,
                    Err(error) => model_error = error,
                }
            }
            Err(error) => {
                model_error = match error {
                    crate::error::AppError::Config(message)
                        if message.starts_with("Unknown provider") =>
                    {
                        format!("Unknown provider '{provider}'.")
                    }
                    crate::error::AppError::Config(message) => message,
                    other => other.to_string(),
                };
            }
        }
    } else if mirror_credentials {
        let target = raw_config(&profile);
        let already_pinned = target
            .get("model")
            .and_then(|model| {
                Some(
                    model
                        .get("provider")
                        .and_then(Value::as_str)
                        .is_some_and(|value| !value.is_empty())
                        && model
                            .get("default")
                            .and_then(Value::as_str)
                            .is_some_and(|value| !value.is_empty()),
                )
            })
            .unwrap_or(false);
        if !already_pinned {
            let launch = raw_config(root);
            if let Some(launch_model) = launch.get("model").and_then(Value::as_object) {
                let launch_provider = launch_model
                    .get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let launch_default = launch_model
                    .get("default")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !launch_provider.is_empty() && !launch_default.is_empty() {
                    let mut config = target;
                    if !config.is_object() {
                        config = json!({});
                    }
                    let object = config.as_object_mut().expect("object");
                    let mut model_section = object
                        .get("model")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    model_section.insert("provider".to_owned(), json!(launch_provider));
                    model_section.insert("default".to_owned(), json!(launch_default));
                    object.insert("model".to_owned(), Value::Object(model_section));
                    if let Err(error) = write_raw_config(&profile, &config) {
                        warnings.push(format!("model inherit: {error}"));
                    }
                }
            }
        }
    }
    let mut mcp_written = 0u64;
    if let Some(servers) = body.get("mcp_servers").and_then(Value::as_array) {
        let mut config = raw_config(&profile);
        if !config.is_object() {
            config = json!({});
        }
        let mut tokens: Vec<(String, String)> = Vec::new();
        let object = config.as_object_mut().expect("object");
        let entry = object
            .entry("mcp_servers".to_owned())
            .or_insert_with(|| json!({}));
        if let Some(mcp) = entry.as_object_mut() {
            for server in servers {
                let Ok((server_name, clean, token)) = normalize_mcp_server(server) else {
                    continue;
                };
                if let Some(token) = token {
                    tokens.push(token);
                }
                mcp.insert(server_name, clean);
                mcp_written += 1;
            }
        }
        if mcp_written > 0 {
            for (key, value) in &tokens {
                if let Err(error) = upsert_env_value(&profile.env_path(), key, value) {
                    warnings.push(format!("MCP server bearer token: {error}"));
                }
            }
            if let Err(error) = write_raw_config(&profile, &config) {
                warnings.push(format!("MCP servers: {error}"));
                mcp_written = 0;
            }
        }
    }
    let mut skills_disabled = 0u64;
    if let Some(keep) = body
        .get("keep_skills")
        .and_then(Value::as_array)
        .filter(|items| !items.is_empty())
    {
        let keep: std::collections::BTreeSet<String> = keep
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        let mut installed = Vec::new();
        let skills_root = profile.home.join("skills");
        if skills_root.is_dir() {
            let mut stack = vec![skills_root];
            while let Some(directory) = stack.pop() {
                if let Ok(entries) = std::fs::read_dir(&directory) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if path.is_dir() {
                            stack.push(path);
                        } else if path.file_name().and_then(|name| name.to_str())
                            == Some("SKILL.md")
                        {
                            if let Some(parent) =
                                path.parent().and_then(|parent| parent.file_name())
                            {
                                if let Some(name) = parent.to_str() {
                                    installed.push(name.to_owned());
                                }
                            }
                        }
                    }
                }
            }
        }
        installed.sort();
        installed.dedup();
        let mut config = raw_config(&profile);
        if !config.is_object() {
            config = json!({});
        }
        let mut disabled: std::collections::BTreeSet<String> = config
            .get("skills")
            .and_then(|skills| skills.get("disabled"))
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let mut newly = Vec::new();
        for skill in installed {
            if !keep.contains(&skill) && !disabled.contains(&skill) {
                disabled.insert(skill.clone());
                newly.push(skill);
            }
        }
        skills_disabled = newly.len() as u64;
        if skills_disabled > 0 {
            let object = config.as_object_mut().expect("object");
            let skills = object
                .entry("skills".to_owned())
                .or_insert_with(|| json!({}));
            if let Some(map) = skills.as_object_mut() {
                map.insert(
                    "disabled".to_owned(),
                    json!(disabled.into_iter().collect::<Vec<_>>()),
                );
            }
            if let Err(error) = write_raw_config(&profile, &config) {
                warnings.push(format!("skill selection: {error}"));
                skills_disabled = 0;
            }
        }
    }
    let hub_installs: Vec<Value> = body
        .get("hub_skills")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(|identifier| {
                    let pid = match crate::web_common::spawn_action(
                        &profile,
                        "skills-install",
                        &[
                            "-p",
                            profile.name.as_str(),
                            "skills",
                            "install",
                            identifier,
                            "--yes",
                        ],
                    ) {
                        Ok(Some(pid)) => json!(pid),
                        _ => Value::Null,
                    };
                    json!({"identifier": identifier, "pid": pid})
                })
                .collect()
        })
        .unwrap_or_default();
    Response::json(
        200,
        &json!({
            "ok": true,
            "name": profile.name,
            "path": profile.home.to_string_lossy(),
            "model_set": model_set,
            "model_error": model_error,
            "mcp_written": mcp_written,
            "skills_disabled": skills_disabled,
            "hub_installs": hub_installs,
            "soul_set": soul_set.is_some(),
            "warnings": warnings,
        }),
    )
}

fn profile_targets(root: &ProfileHome, wanted: Option<&str>) -> Vec<ProfileHome> {
    if let Some(name) = wanted.filter(|name| !name.is_empty() && *name != "all") {
        return root.for_name(name).ok().into_iter().collect();
    }
    profile_lifecycle::list_profiles(&root.root)
        .unwrap_or_else(|_| vec!["default".to_owned()])
        .into_iter()
        .filter_map(|name| root.for_name(&name).ok())
        .collect()
}

fn decode_query_value(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok();
                if let Some(byte) = hex.and_then(|text| u8::from_str_radix(text, 16).ok()) {
                    out.push(byte);
                    index += 3;
                    continue;
                }
                out.push(bytes[index]);
                index += 1;
            }
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn query_value(request: &Request, name: &str) -> Option<String> {
    request.query_param(name).map(decode_query_value)
}

fn is_active_session(session: &crate::persistence::SessionSummary, now: i64) -> bool {
    session.ended_at.is_none() && now - session.last_active_at < 300
}

fn session_row(
    profile: &ProfileHome,
    meta: &serde_json::Map<String, Value>,
    session: &crate::persistence::SessionSummary,
    now: i64,
) -> Value {
    let mut row = json!({
        "id": session.id,
        "title": session.title.clone().unwrap_or_default(),
        "profile": profile.name,
        "is_default_profile": profile.is_default(),
        "model": session.model,
        "started_at": session.started_at,
        "ended_at": session.ended_at,
        "end_reason": session.end_reason,
        "archived": session.archived,
        "message_count": session.message_count,
        "last_active_at": session.last_active_at,
        "last_active": session.last_active_at,
        "is_active": is_active_session(session, now),
    });
    crate::web_sessions::apply_session_meta_with_meta(meta, &mut row);
    row
}

fn sessions_routes(request: &Request, root: &ProfileHome, rest: &str) -> Response {
    if rest == "sessions/sidebar" {
        if let Err(response) = require_method(request, &["GET"]) {
            return response;
        }
        let cache_key = query_cache_key(request);
        let cache_targets =
            profile_targets(root, query_value(request, "recents_profile").as_deref());
        let cache_fingerprint = profile_fingerprint(root, &cache_targets);
        let (_refresh, cached) = begin_profile_scan(&cache_key, &cache_fingerprint);
        if let Some(cached) = cached {
            return Response::json(200, &cached);
        }
        fn csv_values(raw: Option<String>) -> Vec<String> {
            raw.unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        }
        fn recency_sort(
            left: &crate::persistence::SessionSummary,
            right: &crate::persistence::SessionSummary,
        ) -> std::cmp::Ordering {
            right
                .last_active_at
                .cmp(&left.last_active_at)
                .then_with(|| right.started_at.cmp(&left.started_at))
                .then_with(|| left.id.cmp(&right.id))
        }
        let recents_profile =
            query_value(request, "recents_profile").unwrap_or_else(|| "all".to_owned());
        let recents_limit = query_value(request, "recents_limit")
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(20)
            .clamp(1, 500);
        let cron_limit = query_value(request, "cron_limit")
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(50)
            .clamp(1, 500);
        let messaging_limit = query_value(request, "messaging_limit")
            .and_then(|raw| raw.parse::<usize>().ok())
            .unwrap_or(100)
            .clamp(1, 500);
        let recents_exclude = csv_values(query_value(request, "recents_exclude"));
        let messaging_exclude = csv_values(query_value(request, "messaging_exclude"));
        let now = crate::web_common::now_secs();
        let mut rows = Vec::new();
        let mut cron_rows = Vec::new();
        let mut messaging_rows = Vec::new();
        let mut messaging_total = 0usize;
        let mut truncated = serde_json::Map::new();
        let mut usage = serde_json::Map::new();
        let mut errors = Vec::new();
        for profile in profile_targets(root, Some(&recents_profile)) {
            if !profile.state_path().try_exists().unwrap_or(false) {
                continue;
            }
            match crate::persistence::SessionStore::open(&profile) {
                Ok(store) => match store.list(5000) {
                    Ok(sessions) => {
                        let meta = read_session_meta(&profile);
                        let usage_by_session = store.usage_totals_all().unwrap_or_default();
                        let mut eligible: Vec<crate::persistence::SessionSummary> = Vec::new();
                        let mut cron: Vec<crate::persistence::SessionSummary> = Vec::new();
                        let mut messaging: Vec<crate::persistence::SessionSummary> = Vec::new();
                        let mut tokens = 0u64;
                        let mut cost = 0.0f64;
                        for session in sessions {
                            if let Some(totals) = usage_by_session.get(&session.id) {
                                tokens = tokens.saturating_add(totals.total_tokens);
                                cost += totals.cost_usd.unwrap_or(0.0);
                            }
                            let entry = meta.get(&session.id).cloned().unwrap_or(Value::Null);
                            let hidden = entry
                                .get("hidden")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let pinned = entry
                                .get("pinned")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            let source = entry
                                .get("source")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|source| !source.is_empty())
                                .unwrap_or("cli");
                            if hidden || session.archived {
                                continue;
                            }
                            if session.message_count == 0 && !pinned {
                                continue;
                            }
                            if source == "cron" && session.message_count > 0 {
                                cron.push(session.clone());
                            } else if source != "cli"
                                && session.message_count > 0
                                && !messaging_exclude.iter().any(|item| item == source)
                            {
                                messaging.push(session.clone());
                            }
                            if recents_exclude.iter().any(|item| item == source) {
                                continue;
                            }
                            eligible.push(session);
                        }
                        let count = eligible.len();
                        truncated.insert(profile.name.clone(), json!(count >= recents_limit));
                        usage.insert(
                            profile.name.clone(),
                            json!({
                                "tokens": tokens,
                                "cost_usd": cost,
                                "sessions": count,
                            }),
                        );
                        eligible.sort_by(recency_sort);
                        for session in eligible.into_iter().take(recents_limit) {
                            rows.push(session_row(&profile, &meta, &session, now));
                        }
                        cron.sort_by(recency_sort);
                        for session in cron.into_iter().take(cron_limit) {
                            cron_rows.push(session_row(&profile, &meta, &session, now));
                        }
                        messaging.sort_by(recency_sort);
                        messaging_total += messaging.len();
                        for session in messaging.into_iter().take(messaging_limit) {
                            messaging_rows.push(session_row(&profile, &meta, &session, now));
                        }
                    }
                    Err(error) => {
                        errors.push(json!({"profile": profile.name, "error": error.to_string()}))
                    }
                },
                Err(error) => {
                    errors.push(json!({"profile": profile.name, "error": error.to_string()}))
                }
            }
        }
        rows.sort_by(|left, right| {
            let left = left.get("last_active").and_then(Value::as_i64).unwrap_or(0);
            let right = right
                .get("last_active")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            right.cmp(&left)
        });
        rows.truncate(recents_limit);
        cron_rows.sort_by(|left, right| {
            let left = left.get("last_active").and_then(Value::as_i64).unwrap_or(0);
            let right = right
                .get("last_active")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            right.cmp(&left)
        });
        cron_rows.truncate(cron_limit);
        messaging_rows.sort_by(|left, right| {
            let left = left.get("last_active").and_then(Value::as_i64).unwrap_or(0);
            let right = right
                .get("last_active")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            right.cmp(&left)
        });
        messaging_rows.truncate(messaging_limit);
        let payload = json!({
            "recents": {
                "sessions": rows,
                "profiles_truncated": Value::Object(truncated),
                "profiles_usage": Value::Object(usage),
            },
            "cron": {"sessions": cron_rows},
            "messaging": {"sessions": messaging_rows, "total": messaging_total},
            "errors": errors,
            "storage": [],
        });
        if errors.is_empty() {
            cache_store(cache_key, cache_fingerprint, &payload);
        }
        return Response::json(200, &payload);
    }
    if rest == "sessions/pull-requests" {
        if let Err(response) = require_method(request, &["POST"]) {
            return response;
        }
        let body = match json_body(request) {
            Ok(body) => body,
            Err(response) => return response,
        };
        let mut wanted: Vec<String> = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        if let Some(items) = body.get("ids").and_then(Value::as_array) {
            for id in items
                .iter()
                .filter_map(Value::as_str)
                .filter(|id| !id.is_empty())
            {
                if wanted.len() >= 2000 {
                    break;
                }
                if seen.insert(id.to_owned()) {
                    wanted.push(id.to_owned());
                }
            }
        }
        let mut pull_requests = serde_json::Map::new();
        if !wanted.is_empty() {
            for profile in profile_targets(root, request.query_param("profile")) {
                if !profile.state_path().try_exists().unwrap_or(false) {
                    continue;
                }
                let Ok(store) = crate::persistence::SessionStore::open(&profile) else {
                    continue;
                };
                for session_id in &wanted {
                    let Ok(messages) = store.read_messages(session_id) else {
                        continue;
                    };
                    let mut hit = None;
                    for message in messages {
                        let Some((number, url)) = find_pr_url(&message.content) else {
                            continue;
                        };
                        hit = Some(json!({"number": number, "url": url}));
                    }
                    if let Some(value) = hit {
                        pull_requests.insert(session_id.clone(), value);
                    }
                }
            }
        }
        return Response::json(
            200,
            &json!({"pull_requests": Value::Object(pull_requests), "scanned": wanted}),
        );
    }
    if rest == "sessions" {
        if let Err(response) = require_method(request, &["GET"]) {
            return response;
        }
        let cache_key = query_cache_key(request);
        let cache_targets = profile_targets(root, query_value(request, "profile").as_deref());
        let cache_fingerprint = profile_fingerprint(root, &cache_targets);
        let (_refresh, cached) = begin_profile_scan(&cache_key, &cache_fingerprint);
        if let Some(cached) = cached {
            return Response::json(200, &cached);
        }
        let limit = match query_value(request, "limit") {
            Some(raw) => match raw.parse::<i64>() {
                Ok(value) if (0..=500).contains(&value) => value as usize,
                _ => return detail(400, "limit must be between 0 and 500"),
            },
            None => 20,
        };
        let offset = match query_value(request, "offset") {
            Some(raw) => match raw.parse::<i64>() {
                Ok(value) if value >= 0 => value as usize,
                _ => return detail(400, "offset must be >= 0"),
            },
            None => 0,
        };
        let min_messages = query_value(request, "min_messages")
            .and_then(|raw| raw.parse::<i64>().ok())
            .unwrap_or(0)
            .max(0);
        let profile_filter = query_value(request, "profile");
        let archived = query_value(request, "archived").unwrap_or_else(|| "exclude".to_owned());
        if !matches!(archived.as_str(), "exclude" | "only" | "include") {
            return detail(400, "archived must be one of: exclude, only, include");
        }
        let order = query_value(request, "order").unwrap_or_else(|| "recent".to_owned());
        if !matches!(order.as_str(), "created" | "recent") {
            return detail(400, "order must be one of: created, recent");
        }
        let search_raw = query_value(request, "search").unwrap_or_default();
        let search = search_raw.trim().to_lowercase();
        let active_before =
            query_value(request, "active_before").and_then(|raw| raw.parse::<f64>().ok());
        let max_messages =
            query_value(request, "max_messages").and_then(|raw| raw.parse::<i64>().ok());
        let exclude_pinned = matches!(
            query_value(request, "exclude_pinned").as_deref(),
            Some("1" | "true" | "True" | "yes")
        );
        let source_filter = query_value(request, "source").filter(|value| !value.trim().is_empty());
        let split_sources = |raw: Option<String>| -> Vec<String> {
            raw.unwrap_or_default()
                .split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        };
        let sources_filter = split_sources(query_value(request, "sources"));
        let exclude_sources = split_sources(query_value(request, "exclude_sources"));
        let now = crate::web_common::now_secs();
        let mut merged: Vec<(i64, String, Value)> = Vec::new();
        let mut totals = serde_json::Map::new();
        let mut errors = Vec::new();
        for profile in profile_targets(root, profile_filter.as_deref()) {
            if !profile.state_path().try_exists().unwrap_or(false) {
                totals.insert(profile.name.clone(), json!(0));
                continue;
            }
            let meta = read_session_meta(&profile);
            let opened = crate::persistence::SessionStore::open(&profile);
            match opened {
                Ok(store) => match store.list(u32::MAX) {
                    Ok(sessions) => {
                        let mut count = 0usize;
                        for session in sessions {
                            if archived == "exclude" && session.archived {
                                continue;
                            }
                            if archived == "only" && !session.archived {
                                continue;
                            }
                            if session.message_count < min_messages {
                                continue;
                            }
                            let source = meta
                                .get(&session.id)
                                .and_then(|entry| entry.get("source"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|source| !source.is_empty())
                                .unwrap_or("cli");
                            if let Some(expected) = source_filter.as_deref() {
                                if source != expected {
                                    continue;
                                }
                            }
                            if !sources_filter.is_empty()
                                && !sources_filter.iter().any(|item| item == source)
                            {
                                continue;
                            }
                            if exclude_sources.iter().any(|item| item == source) {
                                continue;
                            }
                            if let Some(maximum) = max_messages {
                                if session.message_count > maximum {
                                    continue;
                                }
                            }
                            if let Some(before) = active_before {
                                if !(session.last_active_at > 0
                                    && (session.last_active_at as f64) < before)
                                {
                                    continue;
                                }
                            }
                            let row = session_row(&profile, &meta, &session, now);
                            if !search.is_empty() {
                                let title = row
                                    .get("title")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_lowercase();
                                let haystack = format!("{title}\n{}", session.id.to_lowercase());
                                if !haystack.contains(&search) {
                                    let preview = store
                                        .read_messages(&session.id)
                                        .ok()
                                        .and_then(|messages| messages.into_iter().next())
                                        .map(|message| message.content)
                                        .unwrap_or_default()
                                        .to_lowercase();
                                    if !preview.contains(&search) {
                                        continue;
                                    }
                                }
                            }
                            if exclude_pinned
                                && row.get("pinned").and_then(Value::as_bool).unwrap_or(false)
                            {
                                continue;
                            }
                            count += 1;
                            let primary = if order == "created" {
                                session.started_at
                            } else {
                                session.last_active_at
                            };
                            merged.push((primary, session.id.clone(), row));
                        }
                        totals.insert(profile.name.clone(), json!(count));
                    }
                    Err(error) => {
                        errors.push(json!({"profile": profile.name, "error": error.to_string()}))
                    }
                },
                Err(error) => {
                    errors.push(json!({"profile": profile.name, "error": error.to_string()}))
                }
            }
        }
        merged.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        let total = merged.len();
        let window: Vec<Value> = merged
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|(_, _, row)| row)
            .collect();
        let mut payload = json!({
            "sessions": window,
            "total": total,
            "profile_totals": Value::Object(totals),
            "limit": limit,
            "offset": offset,
            "errors": errors,
            "storage": [],
        });
        if !search_raw.trim().is_empty() {
            if let Some(object) = payload.as_object_mut() {
                object.insert("search".to_owned(), json!(search_raw.trim()));
            }
        }
        if errors.is_empty() {
            cache_store(cache_key, cache_fingerprint, &payload);
        }
        return Response::json(200, &payload);
    }
    detail(404, "not found")
}

fn find_pr_url(content: &str) -> Option<(u64, String)> {
    let parsed: Value = serde_json::from_str(content).ok()?;
    let output = parsed.as_object()?.get("output")?.as_str()?.trim();
    let rest = output.strip_prefix("https://github.com/")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let mut parts = rest.split('/');
    let owner = parts.next()?;
    let repository = parts.next()?;
    let pull = parts.next()?;
    let number = parts.next()?;
    if pull != "pull" || parts.next().is_some() {
        return None;
    }
    let valid_segment = |segment: &str| {
        !segment.is_empty()
            && segment
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
    };
    if !valid_segment(owner) || !valid_segment(repository) {
        return None;
    }
    if number.is_empty() || !number.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    Some((number.parse::<u64>().ok()?, output.to_owned()))
}

fn route(request: &Request, root: &ProfileHome, rest: &str) -> Response {
    if rest == "active" {
        return active(request, root);
    }
    if rest == "import" {
        return import(request, root);
    }
    if rest == "projects/tree" {
        return projects_tree(request, root);
    }
    let parts: Vec<&str> = rest.split('/').collect();
    let name = parts[0];
    if name.is_empty() || name.contains("..") {
        return detail(404, "Profile not found");
    }
    let profile = match resolve(root, name) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    match parts.get(1).copied() {
        None => match request.method.as_str() {
            "GET" | "HEAD" => {
                let meta = read_meta(&profile);
                let (soul, soul_exists) = soul_content(&profile);
                let important = fs::read_to_string(profile.home.join("IMPORTANT.md"))
                    .ok()
                    .map(|text| json!(text))
                    .unwrap_or(Value::Null);
                let info = profile_payload(root, &profile.name);
                Response::json(
                    200,
                    &json!({
                        "name": profile.name,
                        "path": profile.home.to_string_lossy(),
                        "description": meta.get("description").cloned().unwrap_or_else(|| json!("")),
                        "description_auto": meta.get("description_auto").and_then(Value::as_bool).unwrap_or(false),
                        "display_name": meta.get("display_name").cloned().unwrap_or(Value::Null),
                        "soul_exists": soul_exists,
                        "files": {
                            "soul": if soul_exists { json!(soul) } else { Value::Null },
                            "IMPORTANT.md": important,
                        },
                        "info": info,
                    }),
                )
            }
            "PATCH" => rename(request, root, &profile),
            "DELETE" => delete(request, root, &profile),
            "PUT" => {
                // PUT `/api/profiles/{name}` supports updating description too.
                let Some(attr) = parts.get(1) else {
                    return detail(404, "not found");
                };
                let _ = attr;
                detail(405, "Method Not Allowed")
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("soul") => match request.method.as_str() {
            "GET" | "HEAD" => {
                let (content, exists) = soul_content(&profile);
                Response::json(200, &json!({"content": content, "exists": exists}))
            }
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(content) = body.get("content").and_then(Value::as_str) else {
                    return detail(400, "content is required");
                };
                match crate::web_common::atomic_write_text(&profile.soul_file(), content) {
                    Ok(()) => Response::json(200, &json!({"ok": true})),
                    Err(error) => detail(500, error),
                }
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("setup-command") => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(
                200,
                &json!({
                    "command": if profile.is_default() {
                        "hermes setup".to_owned()
                    } else {
                        format!("{} setup", profile.name)
                    }
                }),
            )
        }
        Some("description") => {
            if let Err(response) = require_method(request, &["PUT"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let text = body
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            let mut meta = read_meta(&profile);
            if !meta.is_object() {
                meta = json!({});
            }
            let object = meta.as_object_mut().expect("object");
            object.insert("description".to_owned(), json!(text));
            object.insert("description_auto".to_owned(), json!(false));
            match write_meta(&profile, &meta) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "description": text, "description_auto": false}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("describe-auto") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let meta = read_meta(&profile);
            let description = meta
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            Response::json(
                200,
                &json!({
                    "ok": false,
                    "reason": "Auto-description requires a configured auxiliary model.",
                    "description": description,
                    "description_auto": false,
                }),
            )
        }
        Some("model") => {
            if let Err(response) = require_method(request, &["PUT"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let provider = body
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let model = body
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if provider.is_empty() || model.is_empty() {
                return detail(400, "provider and model are required");
            }
            let mut config = crate::web_common::config_file(&profile);
            if !config.is_object() {
                config = json!({});
            }
            let object = config.as_object_mut().expect("object");
            let model_cfg = object.entry("model").or_insert_with(|| json!({}));
            if !model_cfg.is_object() {
                *model_cfg = json!({});
            }
            let model_obj = model_cfg.as_object_mut().expect("object");
            model_obj.insert("provider".to_owned(), json!(provider));
            model_obj.insert("default".to_owned(), json!(model));
            match crate::web_common::write_config_file(&profile, &config) {
                Ok(()) => Response::json(
                    200,
                    &json!({"ok": true, "provider": provider, "model": model}),
                ),
                Err(error) => detail(500, error),
            }
        }
        Some("open-terminal") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let command = if profile.is_default() {
                "hermes setup".to_owned()
            } else {
                format!("{} setup", profile.name)
            };
            Response::json(
                200,
                &json!({"ok": false, "command": command, "detail": "Opening a terminal requires a desktop session."}),
            )
        }
        Some("export") => export_route(request, root, &profile, parts.get(2).copied()),
        Some("desktop-overlay") => match request.method.as_str() {
            "GET" | "HEAD" => {
                let path = profile.home.join("desktop.json");
                if !path.is_file() {
                    return Response::json(200, &json!({"exists": false, "desktop": null}));
                }
                match read_json_file(&path) {
                    Some(desktop) => Response::json(
                        200,
                        &json!({"exists": true, "desktop": desktop, "name": profile.name, "ok": true, "path": profile.home.to_string_lossy()}),
                    ),
                    None => detail(500, "desktop.json is unreadable"),
                }
            }
            "PUT" | "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let desktop = body.get("desktop").cloned().unwrap_or(body);
                match write_json_file(&profile.home.join("desktop.json"), &desktop) {
                    Ok(()) => Response::json(
                        200,
                        &json!({
                            "exists": true,
                            "desktop": desktop,
                            "name": profile.name,
                            "ok": true,
                            "path": profile.home.to_string_lossy(),
                        }),
                    ),
                    Err(error) => detail(500, error),
                }
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some(_) => detail(404, "not found"),
    }
}

fn active(request: &Request, root: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let active = root
                .active_profile()
                .ok()
                .flatten()
                .unwrap_or_else(|| "default".to_owned());
            let current = if root.is_default() {
                "default".to_owned()
            } else {
                root.name.clone()
            };
            Response::json(200, &json!({"active": active, "current": current}))
        }
        "POST" | "PUT" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let raw = body.get("name").or_else(|| body.get("profile"));
            let name = match raw {
                Some(Value::Null) => "default",
                Some(Value::String(text)) if !text.trim().is_empty() => text.trim(),
                _ => return detail(400, "name is required"),
            };
            let profile = match resolve(root, name) {
                Ok(profile) => profile,
                Err(response) => return response,
            };
            if profile.is_default() {
                let _ = fs::remove_file(root.root.join("active_profile"));
            } else {
                match crate::web_common::atomic_write_text(
                    &root.root.join("active_profile"),
                    &format!("{}\n", profile.name),
                ) {
                    Ok(()) => {}
                    Err(error) => return detail(500, error),
                }
            }
            clear_profile_cache();
            Response::json(200, &json!({"ok": true, "active": profile.name}))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn rename(request: &Request, root: &ProfileHome, profile: &ProfileHome) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let Some(new_name) = body
        .get("new_name")
        .or_else(|| body.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return detail(400, "new_name is required");
    };
    match profile_lifecycle::rename_profile(&root.root, &profile.name, new_name) {
        Ok(renamed) => {
            clear_profile_cache();
            let display_name = if renamed.is_default() {
                Some(new_name.trim().to_owned())
            } else {
                None
            };
            let mut body =
                json!({"ok": true, "name": renamed.name, "path": renamed.home.to_string_lossy()});
            if let (Some(display_name), Some(object)) = (display_name, body.as_object_mut()) {
                object.insert("display_name".to_owned(), json!(display_name));
            }
            Response::json(200, &body)
        }
        Err(error) => error_response(error),
    }
}

fn delete(request: &Request, root: &ProfileHome, profile: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["DELETE"]) {
        return response;
    }
    let result = profile_lifecycle::delete_profile(&root.root, &profile.name);
    clear_profile_cache();
    match result {
        Ok(path) => Response::json(200, &json!({"ok": true, "path": path.to_string_lossy()})),
        Err(error) => error_response(error),
    }
}

fn error_response(error: crate::error::AppError) -> Response {
    let message = error.to_string();
    let lower = message.to_ascii_lowercase();
    let status = if lower.contains("not found") || lower.contains("unknown profile") {
        404
    } else if lower.contains("invalid")
        || lower.contains("cannot")
        || lower.contains("exists")
        || lower.contains("already")
    {
        400
    } else {
        500
    };
    detail(status, message)
}

fn export_route(
    request: &Request,
    root: &ProfileHome,
    profile: &ProfileHome,
    sub: Option<&str>,
) -> Response {
    if request.method != "POST" {
        return detail(405, "Method Not Allowed");
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let output = if sub == Some("download") {
        let dir = root.root.join("exports");
        if let Err(error) = fs::create_dir_all(&dir) {
            return detail(500, error.to_string());
        }
        dir.join(format!("{}-{}.tar.gz", profile.name, random_hex(4)))
    } else if let Some(output) = body
        .get("output")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        PathBuf::from(output)
    } else {
        match profile_lifecycle::default_export_path(root, &profile.name) {
            Ok(path) => path,
            Err(error) => return error_response(error),
        }
    };
    let archive = match profile_lifecycle::export_profile(root, &profile.name, &output) {
        Ok(path) => path,
        Err(error) => return error_response(error),
    };
    if sub == Some("download") {
        match fs::read(&archive) {
            Ok(bytes) => {
                let _ = fs::remove_file(&archive);
                Response::bytes(200, "application/gzip", bytes).header(
                    "content-disposition",
                    &format!(
                        "attachment; filename=\"{}\"",
                        archive
                            .file_name()
                            .and_then(|v| v.to_str())
                            .unwrap_or("profile.tar.gz")
                    ),
                )
            }
            Err(error) => detail(500, error.to_string()),
        }
    } else {
        Response::json(
            200,
            &json!({"ok": true, "archive": archive.to_string_lossy()}),
        )
    }
}

fn import(request: &Request, root: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let archive = body
        .get("archive")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if archive.is_empty() {
        return detail(400, "archive path is required");
    }
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let imported = profile_lifecycle::import_profile(&root.root, Path::new(archive), name);
    clear_profile_cache();
    match imported {
        Ok(profile) => {
            let overlay_path = profile.home.join("desktop.json");
            let desktop = if overlay_path.is_file() {
                read_json_file(&overlay_path)
            } else {
                None
            };
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "name": profile.name,
                    "path": profile.home.to_string_lossy(),
                    "desktop": desktop,
                }),
            )
        }
        Err(error) => error_response(error),
    }
}

struct TreeProject {
    id: String,
    label: String,
    path: Option<String>,
    color: Option<String>,
    icon: Option<String>,
    is_auto: bool,
    is_no_project: bool,
    merge_key: String,
    count: u64,
    tokens: u64,
    cost: f64,
    last_active: i64,
    sessions: Vec<(i64, String, Value)>,
}

impl TreeProject {
    fn new(
        id: String,
        label: String,
        path: Option<String>,
        color: Option<String>,
        icon: Option<String>,
        is_auto: bool,
        is_no_project: bool,
        merge_key: String,
    ) -> Self {
        Self {
            id,
            label,
            path,
            color,
            icon,
            is_auto,
            is_no_project,
            merge_key,
            count: 0,
            tokens: 0,
            cost: 0.0,
            last_active: 0,
            sessions: Vec::new(),
        }
    }

    fn into_json(mut self, preview_limit: usize) -> Value {
        self.sessions
            .sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        let session_ids: Vec<String> = self.sessions.iter().map(|(_, id, _)| id.clone()).collect();
        let preview: Vec<Value> = self
            .sessions
            .into_iter()
            .take(preview_limit)
            .map(|(_, _, row)| row)
            .collect();
        json!({
            "id": self.id,
            "label": self.label,
            "name": self.id,
            "path": self.path,
            "color": self.color,
            "icon": self.icon,
            "isAuto": self.is_auto,
            "isNoProject": self.is_no_project,
            "sessionCount": self.count,
            "totalTokens": self.tokens,
            "totalCostUsd": self.cost,
            "lastActive": self.last_active,
            "repos": [],
            "previewSessions": preview,
            "sessionIds": session_ids,
            "mergeKey": self.merge_key,
        })
    }
}

fn declared_projects(
    profile: &ProfileHome,
) -> Result<
    Vec<(
        String,
        String,
        Option<String>,
        Option<String>,
        Option<String>,
    )>,
    String,
> {
    let path = profile.home.join("projects.db");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let connection = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| error.to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT p.id, p.name, p.icon, p.color,
                    COALESCE(
                        NULLIF(p.primary_path, ''),
                        (SELECT f.path FROM project_folders AS f
                          WHERE f.project_id = p.id
                          ORDER BY f.is_primary DESC, f.added_at ASC LIMIT 1)
                    )
               FROM projects AS p
              WHERE p.archived = 0
              ORDER BY p.created_at, p.id",
        )
        .map_err(|error| error.to_string())?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|error| error.to_string())?;
    rows.collect::<Result<Vec<_>, _>>()
        .map_err(|error| error.to_string())
}

fn projects_tree(request: &Request, root: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let cache_key = query_cache_key(request);
    let cache_targets = profile_targets(root, query_value(request, "profile").as_deref());
    let cache_fingerprint = profile_fingerprint(root, &cache_targets);
    let (_refresh, cached) = begin_profile_scan(&cache_key, &cache_fingerprint);
    if let Some(cached) = cached {
        return Response::json(200, &cached);
    }
    let preview_limit = query_value(request, "preview_limit")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(3);
    let session_limit = query_value(request, "session_limit")
        .and_then(|raw| raw.parse::<usize>().ok())
        .unwrap_or(2000)
        .min(2000);
    let mut projects: Vec<TreeProject> = Vec::new();
    let mut scoped_session_ids: Vec<String> = Vec::new();
    let mut errors = Vec::new();
    let now = crate::web_common::now_secs();
    for profile in profile_targets(root, query_value(request, "profile").as_deref()) {
        let declared = match declared_projects(&profile) {
            Ok(declared) => declared,
            Err(error) => {
                errors.push(json!({"profile": profile.name, "error": error}));
                continue;
            }
        };
        if !profile.state_path().try_exists().unwrap_or(false) {
            for (id, name, icon, color, path) in declared {
                let merge_key = path
                    .as_deref()
                    .filter(|value| !value.is_empty())
                    .unwrap_or(&id)
                    .to_owned();
                if projects
                    .iter()
                    .all(|project| project.merge_key != merge_key)
                {
                    projects.push(TreeProject::new(
                        id, name, path, color, icon, false, false, merge_key,
                    ));
                }
            }
            continue;
        }
        let store = match crate::persistence::SessionStore::open(&profile) {
            Ok(store) => store,
            Err(error) => {
                errors.push(json!({"profile": profile.name, "error": error.to_string()}));
                continue;
            }
        };
        let sessions = match store.list(session_limit as u32) {
            Ok(sessions) => sessions,
            Err(error) => {
                errors.push(json!({"profile": profile.name, "error": error.to_string()}));
                continue;
            }
        };
        let mut declared_merge: std::collections::HashMap<String, String> =
            std::collections::HashMap::new();
        for (id, name, icon, color, path) in declared {
            let merge_key = path
                .as_deref()
                .filter(|value| !value.is_empty())
                .unwrap_or(&id)
                .to_owned();
            declared_merge.insert(id.clone(), merge_key.clone());
            if projects
                .iter()
                .all(|project| project.merge_key != merge_key)
            {
                projects.push(TreeProject::new(
                    id, name, path, color, icon, false, false, merge_key,
                ));
            }
        }
        let meta = read_session_meta(&profile);
        let usage_by_session = store.usage_totals_all().unwrap_or_default();
        for session in sessions {
            let entry = meta.get(&session.id).cloned().unwrap_or(Value::Null);
            if entry
                .get("hidden")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let project_id = entry
                .get("project_id")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let (merge_key, node_id, label, path, color, icon, is_auto, is_no_project) =
                if let Some(project_id) = project_id {
                    if let Some(merge_key) = declared_merge.get(&project_id) {
                        if let Some(declared) = projects
                            .iter()
                            .find(|project| &project.merge_key == merge_key)
                        {
                            (
                                declared.merge_key.clone(),
                                declared.id.clone(),
                                declared.label.clone(),
                                declared.path.clone(),
                                declared.color.clone(),
                                declared.icon.clone(),
                                false,
                                false,
                            )
                        } else {
                            (
                                project_id.clone(),
                                project_id.clone(),
                                project_id.clone(),
                                None,
                                None,
                                None,
                                true,
                                false,
                            )
                        }
                    } else {
                        (
                            project_id.clone(),
                            project_id.clone(),
                            project_id.clone(),
                            None,
                            None,
                            None,
                            true,
                            false,
                        )
                    }
                } else {
                    (
                        "__no_project__".to_owned(),
                        "__no_project__".to_owned(),
                        "Home".to_owned(),
                        None,
                        None,
                        None,
                        false,
                        true,
                    )
                };
            scoped_session_ids.push(session.id.clone());
            let row = session_row(&profile, &meta, &session, now);
            let usage = usage_by_session
                .get(&session.id)
                .copied()
                .unwrap_or_default();
            let index = match projects
                .iter()
                .position(|project| project.merge_key == merge_key)
            {
                Some(index) => index,
                None => {
                    projects.push(TreeProject::new(
                        node_id,
                        label,
                        path,
                        color,
                        icon,
                        is_auto,
                        is_no_project,
                        merge_key,
                    ));
                    projects.len() - 1
                }
            };
            let project = &mut projects[index];
            project.count += 1;
            project.tokens = project.tokens.saturating_add(usage.total_tokens);
            project.cost += usage.cost_usd.unwrap_or(0.0);
            project.last_active = project.last_active.max(session.last_active_at);
            project
                .sessions
                .push((session.last_active_at, session.id.clone(), row));
        }
    }
    projects.sort_by(|left, right| {
        right
            .last_active
            .cmp(&left.last_active)
            .then_with(|| left.id.cmp(&right.id))
    });
    let projects: Vec<Value> = projects
        .into_iter()
        .map(|project| project.into_json(preview_limit))
        .collect();
    let payload = json!({
        "projects": projects,
        "active_id": null,
        "scoped_session_ids": scoped_session_ids,
        "errors": errors,
    });
    if errors.is_empty() {
        cache_store(cache_key, cache_fingerprint, &payload);
    }
    Response::json(200, &payload)
}

fn read_session_meta(profile: &ProfileHome) -> serde_json::Map<String, Value> {
    fs::read_to_string(profile.home.join("sessions-meta.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_home(label: &str) -> (ProfileHome, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "hermex-profiles-cache-{}-{label}-{}",
            std::process::id(),
            crate::web_common::random_hex(4)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private root");
        }
        let home = ProfileHome {
            root: root.clone(),
            home: root.clone(),
            name: "default".to_owned(),
        };
        home.ensure().expect("profile home");
        (home, root)
    }

    #[test]
    fn profile_fingerprint_tracks_metadata_changes() {
        let (home, root) = temp_home("fingerprint");
        let targets = vec![home.clone()];
        let before = profile_fingerprint(&home, &targets);
        fs::write(home.state_path(), b"state").expect("write state");
        let after = profile_fingerprint(&home, &targets);
        assert_ne!(before, after, "state.db stamp must change fingerprint");
        let stable = profile_fingerprint(&home, &targets);
        assert_eq!(
            after, stable,
            "unchanged metadata yields the same fingerprint"
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn query_cache_key_is_order_independent() {
        let mut first = Request::for_test(
            "GET",
            "/api/profiles/sessions/sidebar",
            vec![
                ("a".to_owned(), "1".to_owned()),
                ("b".to_owned(), "2".to_owned()),
            ],
        );
        let reordered = Request::for_test(
            "GET",
            "/api/profiles/sessions/sidebar",
            vec![
                ("b".to_owned(), "2".to_owned()),
                ("a".to_owned(), "1".to_owned()),
            ],
        );
        assert_eq!(query_cache_key(&first), query_cache_key(&reordered));
        first.query.push(("c".to_owned(), "3".to_owned()));
        assert_ne!(query_cache_key(&first), query_cache_key(&reordered));
    }

    #[test]
    fn profile_cache_reuses_only_matching_fingerprint_and_clears() {
        let key = "profiles:test-key".to_owned();
        let fp = ProfileFingerprint(vec![("default".to_owned(), Vec::new())]);
        clear_profile_cache();
        assert!(cache_lookup(&key, &fp).is_none());
        cache_store(key.clone(), fp.clone(), &json!({"profiles": ["default"]}));
        assert_eq!(cache_lookup(&key, &fp).unwrap()["profiles"][0], "default");
        let other = ProfileFingerprint(vec![("other".to_owned(), Vec::new())]);
        assert!(cache_lookup(&key, &other).is_none());
        clear_profile_cache();
        assert!(cache_lookup(&key, &fp).is_none());
    }
}
