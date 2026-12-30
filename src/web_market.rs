//! Hermex Market routes: the coming-soon Hermex library, direct Hermes plugin downloads, and
//! profile-scoped agent rebuild/deploy/test/install/share workflows.
//!
//! Everything here is bounded and local-first: downloads come from pinned GitHub sources (or an
//! explicitly enabled local fixture source for tests), rebuild jobs stream into a per-job
//! workspace, and sharing only writes a self-contained repository layout on disk — nothing is
//! uploaded anywhere.

use crate::home::ProfileHome;
use crate::plugins::{audit_plugin_dir, parse_manifest_file, PluginLifecycle, PluginManifest};
use crate::web_common::{
    atomic_write_text, config_file, detail, json_body, now_secs, profile_for, random_hex,
    read_json_file, require_method, write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const REASONING_LEVELS: &[&str] = &[
    "none",
    "minimal",
    "low",
    "medium",
    "high",
    "xhigh",
    "max",
    "ultra",
    "persistent",
];
const DEFAULT_CATALOG_URL: &str = "https://hermes-agent.nousresearch.com/docs/api/plugins.json";
const MAX_BODY_BYTES: usize = 64 * 1024;
const MAX_CATALOG_ENTRIES: usize = 500;
const MAX_CATALOG_BYTES: usize = 2 * 1024 * 1024;
const MAX_DOWNLOAD_FILES: usize = 4096;
const MAX_DOWNLOAD_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CANDIDATE_FILES: usize = 2048;
const MAX_CANDIDATE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_LOG_TAIL: usize = 16 * 1024;
const MAX_SUBDIR_BYTES: usize = 200;
const MAX_MODELS_PER_PROFILE: usize = 64;
const MAX_PROFILES: usize = 64;
const MAX_DEPLOYMENTS_LIST: usize = 100;

static STATE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
static RUNNING: LazyLock<Mutex<HashMap<String, u32>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

type ApiResult<T> = Result<T, (u16, String)>;

fn err(status: u16, message: impl Into<String>) -> (u16, String) {
    (status, message.into())
}

pub(crate) fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path != "/api/market" && !path.starts_with("/api/market/") {
        return None;
    }
    Some(route(request, home, path))
}

fn route(request: &Request, home: &ProfileHome, path: &str) -> Response {
    if request.body.len() > MAX_BODY_BYTES {
        return detail(413, "request body too large");
    }
    match path {
        "/api/market/overview" => overview_route(request, home),
        "/api/market/hermes/catalog" => catalog_route(request, home),
        "/api/market/hermes/download" => download_route(request, home),
        "/api/market/deployments" => deployments_route(request, home),
        _ => {
            if let Some(rest) = path.strip_prefix("/api/market/deployments/") {
                let segments: Vec<&str> = rest.split('/').filter(|part| !part.is_empty()).collect();
                return match segments.as_slice() {
                    [id] => deployment_get_route(request, home, id),
                    [id, "install"] => deployment_install_route(request, home, id),
                    [id, "share"] => deployment_share_route(request, home, id),
                    [id, "cancel"] => deployment_cancel_route(request, home, id),
                    _ => detail(404, "Not found"),
                };
            }
            detail(404, "Not found")
        }
    }
}

// ── shared helpers ─────────────────────────────────────────────────────────

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
        .unwrap_or(false)
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn safe_slug(value: &str) -> String {
    let mut out = String::new();
    for character in value.chars() {
        let lower = character.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() || matches!(lower, '-' | '_' | '.') {
            out.push(lower);
        } else if !out.ends_with('-') {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out
        .trim_matches(|character| character == '-' || character == '.')
        .to_owned();
    if trimmed.is_empty() {
        "plugin".to_owned()
    } else {
        trimmed
    }
}

fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

fn is_github_url(value: &str) -> bool {
    let Some(rest) = value.trim().strip_prefix("https://github.com/") else {
        return false;
    };
    if rest.contains(['?', '#', '@']) {
        return false;
    }
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let parts: Vec<&str> = rest.split('/').collect();
    parts.len() == 2
        && parts.iter().all(|part| {
            !part.is_empty()
                && *part != "."
                && *part != ".."
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        })
}

fn validate_subdir(raw: &str) -> ApiResult<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.len() > MAX_SUBDIR_BYTES {
        return Err(err(400, "subdir is too long"));
    }
    if raw.contains('\\') || raw.chars().any(char::is_control) {
        return Err(err(400, "subdir contains a forbidden character"));
    }
    if raw.starts_with('/') || raw.ends_with('/') {
        return Err(err(400, "subdir must be a relative path"));
    }
    let mut parts = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." || segment == ".git" {
            return Err(err(400, "subdir contains an unsafe path segment"));
        }
        if segment.len() > 128
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
        {
            return Err(err(
                400,
                format!("subdir contains an invalid path segment: {segment}"),
            ));
        }
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

fn validate_sha(raw: Option<&str>) -> ApiResult<Option<String>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    if raw.len() != 40 || !raw.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(err(400, "sha must be a 40-character hexadecimal commit"));
    }
    Ok(Some(raw.to_ascii_lowercase()))
}

fn validate_plugin_name(name: &str) -> ApiResult<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 128
        || trimmed
            .chars()
            .any(|character| character.is_control() || character == '/' || character == '\\')
    {
        return Err(err(400, "invalid plugin name"));
    }
    Ok(trimmed.to_owned())
}

fn humanize_name(name: &str) -> String {
    name.replace(['-', '_'], " ")
        .split_whitespace()
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn same_repo(left: &str, right: &str) -> bool {
    fn normalize(value: &str) -> String {
        let trimmed = value.trim().trim_end_matches('/');
        let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
        trimmed.to_ascii_lowercase()
    }
    normalize(left) == normalize(right)
}

fn derive_name_from_repo(repo: &str) -> String {
    let cleaned = repo.trim().trim_end_matches('/');
    let cleaned = cleaned.strip_suffix(".git").unwrap_or(cleaned);
    let cleaned = cleaned.strip_prefix("file://").unwrap_or(cleaned);
    let last = cleaned
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or("plugin");
    if last.is_empty() || last.len() > 128 {
        "plugin".to_owned()
    } else {
        last.to_owned()
    }
}

fn reference_for(repo: &str, sha: &str, subdir: &str) -> Value {
    let original = if subdir.is_empty() {
        format!("{repo}@{sha}")
    } else {
        format!("{repo}@{sha}#{subdir}")
    };
    json!({
        "repo": repo,
        "sha": sha,
        "subdir": subdir,
        "original": original,
    })
}

// ── overview ───────────────────────────────────────────────────────────────

fn overview_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    Response::json(
        200,
        &json!({
            "sections": [
                {
                    "id": "hermex",
                    "title": "Hermex",
                    "status": "coming_soon",
                    "label": "Coming soon",
                    "description": "Native Hermex plugins, verified rebuilds, and curated agent blueprints are on the way. This library will host Hermex-reviewed packages with provenance, tests, and one-click deploys.",
                    "features": [
                        "Verified Hermex plugins",
                        "Agent blueprints",
                        "One-click deploys",
                        "Share rebuilt plugins with provenance"
                    ]
                },
                {
                    "id": "hermes",
                    "title": "Hermes",
                    "status": "available",
                    "label": "Direct downloads",
                    "description": "Download Hermes plugins directly from pinned upstream sources, or deploy an agent to rebuild one against the Hermex plugin API, test it, install it, and prepare it for sharing.",
                    "features": [
                        "Pinned upstream downloads",
                        "Agent-driven rebuilds with profile, model, and reasoning selection",
                        "Tested candidates before install",
                        "Self-contained share layouts"
                    ]
                }
            ],
            "deploy": {
                "title": "Deploy an agent to rebuild a Hermes plugin",
                "description": "The agent audits the original plugin, rebuilds it against the Hermex plugin API in an isolated workspace, runs validation and tests, and only marks the result installable when the checks pass.",
                "reasoning_levels": REASONING_LEVELS,
                "profiles": overview_profiles(home),
            }
        }),
    )
}

fn overview_profiles(home: &ProfileHome) -> Vec<Value> {
    let mut names = crate::profile_lifecycle::list_profiles(&home.root).unwrap_or_default();
    names.push(home.name.clone());
    names.sort();
    names.dedup();
    names.truncate(MAX_PROFILES);
    let mut profiles = Vec::new();
    for name in names {
        let Ok(profile) = home.for_name(&name) else {
            continue;
        };
        if !profile.home.is_dir() && !profile.is_default() {
            continue;
        }
        profiles.push(profile_overview(&profile));
    }
    profiles
}

fn profile_display_name(profile: &ProfileHome) -> String {
    let path = profile.home.join("profile.yaml");
    let Ok(text) = fs::read_to_string(path) else {
        return profile.name.clone();
    };
    let Ok(parsed) = serde_yaml::from_str::<serde_yaml::Value>(&text) else {
        return profile.name.clone();
    };
    let value = serde_json::to_value(parsed).unwrap_or(Value::Null);
    value
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|display| !display.is_empty() && display.len() <= 200)
        .map(str::to_owned)
        .unwrap_or_else(|| profile.name.clone())
}

fn push_model(out: &mut BTreeSet<String>, value: &str) {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.len() > 200
        || trimmed.chars().any(|character| character.is_control())
    {
        return;
    }
    if out.len() < MAX_MODELS_PER_PROFILE * 4 {
        out.insert(trimmed.to_owned());
    }
}

fn collect_model_value(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => push_model(out, text),
        Value::Array(items) => {
            for item in items.iter().take(MAX_MODELS_PER_PROFILE * 2) {
                if let Some(text) = item.as_str() {
                    push_model(out, text);
                }
            }
        }
        Value::Object(map) => {
            for key in ["default", "model", "default_model", "selected", "current"] {
                if let Some(text) = map.get(key).and_then(Value::as_str) {
                    push_model(out, text);
                }
            }
            for key in ["models", "available_models", "model_options"] {
                if let Some(items) = map.get(key).and_then(Value::as_array) {
                    for item in items.iter().take(MAX_MODELS_PER_PROFILE * 2) {
                        match item {
                            Value::String(text) => push_model(out, text),
                            Value::Object(entry) => {
                                if let Some(text) = entry
                                    .get("id")
                                    .or_else(|| entry.get("name"))
                                    .or_else(|| entry.get("model"))
                                    .and_then(Value::as_str)
                                {
                                    push_model(out, text);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn profile_model_route(profile: &ProfileHome, config: &Value) -> (String, String) {
    let mut provider = String::new();
    let mut model = String::new();
    if let Some(route) = crate::web_server::configured_provider_route(profile) {
        provider = route.provider;
        model = route.model;
    }
    let model_value = config.get("model");
    if provider.trim().is_empty() {
        provider = model_value
            .and_then(|value| value.get("provider"))
            .and_then(Value::as_str)
            .or_else(|| config.get("provider").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_owned();
    }
    if model.trim().is_empty() {
        if let Some(value) = model_value {
            match value {
                Value::String(text) => model = text.trim().to_owned(),
                Value::Object(map) => {
                    model = map
                        .get("default")
                        .or_else(|| map.get("model"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_owned();
                }
                _ => {}
            }
        }
    }
    if model.trim().is_empty() {
        model = config
            .get("default_model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
    }
    (
        truncate_text(provider.trim(), 120),
        truncate_text(model.trim(), 200),
    )
}

fn profile_overview(profile: &ProfileHome) -> Value {
    let config = config_file(profile);
    let (provider, model) = profile_model_route(profile, &config);
    let mut models = BTreeSet::new();
    if !model.is_empty() {
        push_model(&mut models, &model);
    }
    if let Some(value) = config.get("model") {
        collect_model_value(value, &mut models);
    }
    if let Some(value) = config.get("models") {
        collect_model_value(value, &mut models);
    }
    if let Some(value) = config.get("default_model") {
        collect_model_value(value, &mut models);
    }
    if let Some(providers) = config.get("providers").and_then(Value::as_object) {
        for value in providers.values().take(64) {
            collect_model_value(value, &mut models);
        }
    }
    if let Some(providers) = config.get("custom_providers").and_then(Value::as_array) {
        for value in providers.iter().take(64) {
            collect_model_value(value, &mut models);
        }
    }
    let models: Vec<String> = models.into_iter().take(MAX_MODELS_PER_PROFILE).collect();
    json!({
        "name": profile.name,
        "display_name": profile_display_name(profile),
        "provider": provider,
        "model": model,
        "models": models,
    })
}

// ── Hermes catalog ─────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn make_entry(
    name: &str,
    title: &str,
    description: &str,
    repo: &str,
    sha: &str,
    subdir: &str,
    version: &str,
    maintainer: &str,
    tier: &str,
    category: &str,
    requires_hermes: &str,
    docs_url: &str,
    license: &str,
    platforms: &[&str],
    tools: &[&str],
    hooks: &[&str],
    requirements: &[&str],
    tags: &[&str],
) -> Value {
    json!({
        "name": name,
        "title": title,
        "description": description,
        "overview": description,
        "repo": repo,
        "sha": sha,
        "subdir": subdir,
        "version": version,
        "maintainer": maintainer,
        "author": maintainer,
        "tier": tier,
        "category": category,
        "requires_hermes": requires_hermes,
        "requiresHermes": requires_hermes,
        "docs_url": docs_url,
        "license": license,
        "platforms": platforms,
        "tools": tools,
        "hooks": hooks,
        "requirements": requirements,
        "tags": tags,
        "reference": reference_for(repo, sha, subdir),
    })
}

fn builtin_entries() -> Vec<Value> {
    let commit = crate::operations::UPSTREAM_COMMIT;
    let upstream_repo = "https://github.com/NousResearch/hermes-agent";
    let security_docs = format!("{upstream_repo}/tree/{commit}/plugins/security-guidance");
    let cleanup_docs = format!("{upstream_repo}/tree/{commit}/plugins/disk-cleanup");
    let platforms = ["linux", "macos", "windows"];
    vec![
        make_entry(
            "security-guidance",
            "Security Guidance",
            "Append security warnings to file-write tool results when the new content contains known-dangerous patterns (unsafe deserialization, command injection, XSS sinks, disabled TLS verification, CI/CD injection, and more). Non-blocking guidance the model can act on.",
            upstream_repo,
            commit,
            "plugins/security-guidance",
            "0.1.0",
            "NousResearch (patterns from Anthropic claude-plugins-official)",
            "official",
            "security",
            ">=0.17",
            &security_docs,
            "Apache-2.0",
            &platforms,
            &[],
            &["transform_tool_result", "pre_tool_call"],
            &[],
            &["security", "guardrails", "static-analysis", "hooks"],
        ),
        make_entry(
            "disk-cleanup",
            "Disk Cleanup",
            "Auto-track and clean up ephemeral files (test scripts, temp outputs, cron logs) created during Hermes sessions. Runs via plugin hooks — no agent action required.",
            upstream_repo,
            commit,
            "plugins/disk-cleanup",
            "2.0.0",
            "@LVT382009 (original), NousResearch (plugin port)",
            "official",
            "maintenance",
            ">=0.17",
            &cleanup_docs,
            "MIT",
            &platforms,
            &[],
            &["pre_tool_call", "post_tool_call", "on_session_end"],
            &[],
            &["cleanup", "disk", "housekeeping", "hooks"],
        ),
        make_entry(
            "secure-env-ingress",
            "Secure Env Ingress",
            "Secure ENV: Telegram HTTPS forms for login/password, TOTP keys, payment card storage and protected iframe fill, verification codes and passcodes, .env secrets, and trusted operations.",
            "https://github.com/web3blind/hermes-secure-env-plugin",
            "8874c96fb85bd09aae680ae88c9b3c16c22ee5ae",
            "secure_env_ingress",
            "0.8.7",
            "web3blind",
            "community",
            "security",
            ">=0.22.2",
            "https://github.com/web3blind/hermes-secure-env-plugin",
            "",
            &platforms,
            &[
                "secure_env_vault",
                "secure_login_fill",
                "secure_payment_fill",
                "secure_operation",
            ],
            &["pre_gateway_dispatch"],
            &[],
            &["security", "secrets", "telegram", "forms"],
        ),
        make_entry(
            "hermes-secure-fill",
            "Hermes Secure Fill",
            "Owner-configured HTTPS field filling with exact-match tool-text redaction.",
            "https://github.com/sykuang/hermes-secure-fill",
            "062819701cc46230217a76108224194e1c22b12e",
            "",
            "1.0.0",
            "sykuang",
            "community",
            "security",
            ">=1.0.0",
            "https://github.com/sykuang/hermes-secure-fill",
            "MIT",
            &platforms,
            &["secure_fill", "secure_fill_chat"],
            &["transform_tool_result"],
            &[],
            &["security", "fill", "redaction", "secrets"],
        ),
    ]
}

fn catalog_cache_path(profile: &ProfileHome) -> PathBuf {
    profile.home.join("market").join("hermes-catalog.json")
}

fn catalog_url() -> String {
    std::env::var("HERMEX_MARKET_CATALOG_URL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_CATALOG_URL.to_owned())
}

fn json_string(raw: &Value, keys: &[&str], max_chars: usize) -> Option<String> {
    for key in keys {
        if let Some(text) = raw.get(*key).and_then(Value::as_str) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                let cleaned: String = trimmed
                    .chars()
                    .filter(|character| !character.is_control() || matches!(character, '\n' | '\t'))
                    .collect();
                if !cleaned.trim().is_empty() {
                    return Some(truncate_text(cleaned.trim(), max_chars));
                }
            }
        }
    }
    None
}

fn json_string_list(raw: &Value, keys: &[&str], max_items: usize) -> Vec<String> {
    for key in keys {
        let Some(value) = raw.get(*key) else {
            continue;
        };
        let mut items: Vec<String> = Vec::new();
        match value {
            Value::Array(entries) => {
                for entry in entries.iter().take(max_items * 2) {
                    if let Some(text) = entry.as_str() {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                            items.push(truncate_text(trimmed, 120));
                        }
                    }
                }
            }
            Value::String(text) => {
                for part in text.split(',').take(max_items * 2) {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() && !trimmed.chars().any(char::is_control) {
                        items.push(truncate_text(trimmed, 120));
                    }
                }
            }
            _ => {}
        }
        if !items.is_empty() {
            let mut seen = BTreeSet::new();
            items.retain(|item| seen.insert(item.to_ascii_lowercase()));
            items.truncate(max_items);
            return items;
        }
    }
    Vec::new()
}

fn json_capability_list(raw: &Value, keys: &[&str], cap_keys: &[&str]) -> Vec<String> {
    let mut items = json_string_list(raw, keys, 64);
    if items.is_empty() {
        if let Some(caps) = raw.get("capabilities").and_then(Value::as_object) {
            for cap_key in cap_keys {
                if let Some(value) = caps.get(*cap_key) {
                    let nested = json_string_list(&json!({ "v": value }), &["v"], 64);
                    if !nested.is_empty() {
                        items = nested;
                        break;
                    }
                }
            }
        }
    }
    items
}

fn normalize_catalog_entry(raw: &Value) -> Option<Value> {
    if !raw.is_object() {
        return None;
    }
    let name = json_string(raw, &["name", "id"], 128)?;
    let name = name.trim().to_owned();
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.chars().any(char::is_control)
    {
        return None;
    }
    let repo = json_string(
        raw,
        &["repo", "repository", "repo_url", "repoUrl", "source_repo"],
        512,
    )?;
    if !is_github_url(&repo) {
        return None;
    }
    let repo = repo.trim_end_matches('/').to_owned();
    let sha = json_string(raw, &["sha", "commit", "pin", "rev"], 80)
        .map(|value| value.to_ascii_lowercase())
        .filter(|value| value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .unwrap_or_default();
    let subdir = json_string(raw, &["subdir", "subdirectory", "path"], 200)
        .and_then(|value| validate_subdir(&value).ok())
        .unwrap_or_default();
    let title = json_string(raw, &["title", "display_name", "displayName"], 200)
        .unwrap_or_else(|| humanize_name(&name));
    let description = json_string(raw, &["description", "summary"], 4000).unwrap_or_default();
    let version = json_string(raw, &["version"], 80).unwrap_or_default();
    let maintainer = json_string(raw, &["maintainer", "author", "owner"], 200).unwrap_or_default();
    let tier = json_string(raw, &["tier"], 40).unwrap_or_else(|| "community".to_owned());
    let category =
        json_string(raw, &["category"], 80).unwrap_or_else(|| "uncategorized".to_owned());
    let requires_hermes =
        json_string(raw, &["requires_hermes", "requiresHermes"], 80).unwrap_or_default();
    let docs_url = json_string(raw, &["docs_url", "docsUrl", "docs", "homepage"], 512)
        .unwrap_or_else(|| repo.clone());
    let license = json_string(raw, &["license"], 120).unwrap_or_default();
    let platforms = json_string_list(raw, &["platforms"], 16);
    let tools = json_capability_list(
        raw,
        &["tools", "provides_tools", "providesTools"],
        &["provides_tools", "providesTools"],
    );
    let hooks = json_capability_list(
        raw,
        &["hooks", "provides_hooks", "providesHooks"],
        &["provides_hooks", "providesHooks"],
    );
    let requirements = json_capability_list(
        raw,
        &["requirements", "requires_env", "requiresEnv"],
        &["requires_env", "requiresEnv"],
    );
    let tags = json_string_list(raw, &["tags", "keywords"], 24);
    let original = raw
        .get("reference")
        .and_then(|reference| reference.get("original"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= 600)
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if subdir.is_empty() {
                format!("{repo}@{sha}")
            } else {
                format!("{repo}@{sha}#{subdir}")
            }
        });
    let reference = json!({
        "repo": repo,
        "sha": sha,
        "subdir": subdir,
        "original": original,
    });
    Some(json!({
        "name": name,
        "title": title,
        "description": description,
        "overview": description,
        "repo": repo,
        "sha": sha,
        "subdir": subdir,
        "version": version,
        "maintainer": maintainer,
        "author": maintainer,
        "tier": tier,
        "category": category,
        "requires_hermes": requires_hermes,
        "requiresHermes": requires_hermes,
        "docs_url": docs_url,
        "license": license,
        "platforms": platforms,
        "tools": tools,
        "hooks": hooks,
        "requirements": requirements,
        "tags": tags,
        "reference": reference,
    }))
}

fn entry_name(entry: &Value) -> String {
    entry
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn cached_catalog(profile: &ProfileHome) -> (Vec<Value>, Option<i64>) {
    let Some(doc) = read_json_file(&catalog_cache_path(profile)) else {
        return (Vec::new(), None);
    };
    let fetched_at = doc.get("fetched_at").and_then(Value::as_i64);
    let rows = doc
        .get("entries")
        .and_then(Value::as_array)
        .cloned()
        .or_else(|| doc.as_array().cloned())
        .unwrap_or_default();
    let mut entries = Vec::new();
    for row in rows.iter().take(MAX_CATALOG_ENTRIES) {
        if let Some(entry) = normalize_catalog_entry(row) {
            entries.push(entry);
        }
    }
    (entries, fetched_at)
}

fn merged_catalog(profile: &ProfileHome) -> (Vec<Value>, String, Option<i64>) {
    let builtins = builtin_entries();
    let (cached, cached_fetched) = cached_catalog(profile);
    let has_cache = !cached.is_empty();
    let mut by_name: BTreeMap<String, Value> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for entry in &builtins {
        let key = entry_name(entry).to_ascii_lowercase();
        if !key.is_empty() && !by_name.contains_key(&key) {
            order.push(key.clone());
        }
        if !key.is_empty() {
            by_name.insert(key, entry.clone());
        }
    }
    for entry in cached {
        let key = entry_name(&entry).to_ascii_lowercase();
        if key.is_empty() {
            continue;
        }
        if !by_name.contains_key(&key) {
            order.push(key.clone());
        }
        by_name.insert(key, entry);
    }
    let mut entries = Vec::new();
    for key in order {
        if let Some(entry) = by_name.remove(&key) {
            entries.push(entry);
        }
    }
    if has_cache {
        (entries, "cache".to_owned(), cached_fetched)
    } else {
        (entries, "builtin".to_owned(), None)
    }
}

fn filter_catalog(entries: Vec<Value>, query: &str) -> Vec<Value> {
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.to_lowercase())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        return entries;
    }
    entries
        .into_iter()
        .filter(|entry| {
            let mut haystack = String::new();
            for key in ["name", "title", "description", "category"] {
                if let Some(text) = entry.get(key).and_then(Value::as_str) {
                    haystack.push_str(text);
                    haystack.push(' ');
                }
            }
            if let Some(tags) = entry.get("tags").and_then(Value::as_array) {
                for tag in tags {
                    if let Some(text) = tag.as_str() {
                        haystack.push_str(text);
                        haystack.push(' ');
                    }
                }
            }
            let lower = haystack.to_lowercase();
            terms.iter().all(|term| lower.contains(term))
        })
        .collect()
}

fn lookup_catalog_entry(profile: &ProfileHome, name: &str) -> Option<Value> {
    let wanted = name.trim().to_ascii_lowercase();
    if wanted.is_empty() {
        return None;
    }
    let (entries, _, _) = merged_catalog(profile);
    entries
        .into_iter()
        .find(|entry| entry_name(entry).to_ascii_lowercase() == wanted)
}

fn refresh_catalog(
    profile: &ProfileHome,
    url: &str,
) -> Result<(Vec<Value>, i64, Option<String>), String> {
    let result = crate::web_http::request_json(
        "GET",
        url,
        &[("Accept", "application/json")],
        None,
        Duration::from_secs(10),
        MAX_CATALOG_BYTES,
    )
    .map_err(|message| format!("catalog fetch failed: {message}"))?;
    if !result.is_success() {
        return Err(format!("catalog fetch failed with HTTP {}", result.status));
    }
    let document = result
        .json()
        .map_err(|message| format!("invalid catalog JSON: {message}"))?;
    let rows: Vec<Value> = if let Some(items) = document.as_array() {
        items.clone()
    } else if let Some(object) = document.as_object() {
        object
            .get("entries")
            .or_else(|| object.get("plugins"))
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                "catalog response must be an array or an object with entries/plugins".to_owned()
            })?
    } else {
        return Err(
            "catalog response must be an array or an object with entries/plugins".to_owned(),
        );
    };
    let mut normalized = Vec::new();
    let mut seen = BTreeSet::new();
    for row in rows.iter().take(MAX_CATALOG_ENTRIES * 4) {
        if let Some(entry) = normalize_catalog_entry(row) {
            let key = entry_name(&entry).to_ascii_lowercase();
            if !key.is_empty() && seen.insert(key) {
                normalized.push(entry);
            }
        }
        if normalized.len() >= MAX_CATALOG_ENTRIES {
            break;
        }
    }
    let fetched_at = now_secs();
    let cache = json!({
        "entries": normalized,
        "source": url,
        "fetched_at": fetched_at,
    });
    let warning = write_json_file(&catalog_cache_path(profile), &cache)
        .err()
        .map(|message| format!("catalog fetched but could not be cached: {message}"));
    let (entries, _, _) = merged_catalog(profile);
    Ok((entries, fetched_at, warning))
}

fn catalog_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let query = request.query_param("q").unwrap_or("").trim().to_lowercase();
    let refresh = request
        .query_param("refresh")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false);
    if refresh {
        let url = catalog_url();
        return match refresh_catalog(&profile, &url) {
            Ok((entries, fetched_at, warning)) => {
                let entries = filter_catalog(entries, &query);
                let count = entries.len();
                let mut body = json!({
                    "entries": entries,
                    "count": count,
                    "source": url,
                    "fetched_at": fetched_at,
                });
                if let Some(warning) = warning {
                    body["error"] = json!(warning);
                }
                Response::json(200, &body)
            }
            Err(message) => {
                let (entries, source, fetched_at) = merged_catalog(&profile);
                let entries = filter_catalog(entries, &query);
                let count = entries.len();
                Response::json(
                    200,
                    &json!({
                        "entries": entries,
                        "count": count,
                        "source": source,
                        "fetched_at": fetched_at,
                        "error": message,
                    }),
                )
            }
        };
    }
    let (entries, source, fetched_at) = merged_catalog(&profile);
    let entries = filter_catalog(entries, &query);
    let count = entries.len();
    Response::json(
        200,
        &json!({
            "entries": entries,
            "count": count,
            "source": source,
            "fetched_at": fetched_at,
        }),
    )
}

// ── downloads ──────────────────────────────────────────────────────────────

#[derive(Clone)]
struct PluginSpec {
    name: String,
    title: String,
    description: String,
    repo: String,
    sha: Option<String>,
    subdir: String,
    license: String,
    reference: Value,
}

impl PluginSpec {
    fn slug(&self) -> String {
        safe_slug(&self.name)
    }
}

enum RepoSource {
    Remote(String),
    Local(PathBuf),
}

/// Git for Windows does not understand the `\\?\` verbatim prefix returned by
/// `std::fs::canonicalize`; strip it before handing a local fixture path to git.
fn local_clone_arg(path: &Path) -> OsString {
    #[cfg(windows)]
    {
        let text = path.to_string_lossy();
        if let Some(rest) = text.strip_prefix(r"\\?\") {
            if let Some(unc) = rest.strip_prefix(r"UNC\") {
                return OsString::from(format!(r"\\{unc}"));
            }
            return OsString::from(rest);
        }
    }
    path.as_os_str().to_os_string()
}

fn validate_repo_source(repo: &str) -> ApiResult<RepoSource> {
    let repo = repo.trim();
    if repo.is_empty() {
        return Err(err(400, "repo is required"));
    }
    if is_github_url(repo) {
        return Ok(RepoSource::Remote(repo.trim_end_matches('/').to_owned()));
    }
    let non_local_scheme =
        (repo.contains("://") && !repo.starts_with("file://")) || repo.starts_with("git@");
    if non_local_scheme || !env_flag("HERMEX_MARKET_ALLOW_LOCAL_SOURCES") {
        return Err(err(
            400,
            "repo must be an https://github.com/<owner>/<repo> URL",
        ));
    }
    let raw: String = if let Some(rest) = repo.strip_prefix("file://") {
        #[cfg(windows)]
        {
            rest.trim_start_matches('/').to_owned()
        }
        #[cfg(not(windows))]
        {
            rest.to_owned()
        }
    } else {
        repo.to_owned()
    };
    let path = PathBuf::from(&raw);
    if !path.is_absolute() {
        return Err(err(
            400,
            "local source must be an absolute path or file:// URL",
        ));
    }
    let canonical =
        fs::canonicalize(&path).map_err(|_| err(400, format!("local source not found: {repo}")))?;
    if !canonical.is_dir() {
        return Err(err(400, "local source must be a directory"));
    }
    Ok(RepoSource::Local(canonical))
}

fn map_opt_text(
    map: &Map<String, Value>,
    key: &str,
    max_chars: usize,
) -> ApiResult<Option<String>> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed
                .chars()
                .any(|character| character.is_control() && !matches!(character, '\n' | '\t' | '\r'))
            {
                return Err(err(400, format!("{key} contains control characters")));
            }
            if trimmed.chars().count() > max_chars {
                return Err(err(400, format!("{key} is too long")));
            }
            if trimmed.is_empty() {
                Ok(Some(String::new()))
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(err(400, format!("{key} must be a string"))),
    }
}

fn entry_text(entry: &Value, key: &str) -> String {
    entry
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

fn resolve_spec(home: &ProfileHome, raw: &Value) -> ApiResult<PluginSpec> {
    let mut name: String;
    let mut repo = String::new();
    let mut sha_raw: Option<String> = None;
    let mut subdir_raw: Option<String> = None;
    let mut description = String::new();
    let mut title = String::new();
    let mut license = String::new();

    if let Some(text) = raw.as_str() {
        name = validate_plugin_name(text)?;
    } else if let Some(map) = raw.as_object() {
        name = map_opt_text(map, "name", 128)?.unwrap_or_default();
        repo = map_opt_text(map, "repo", 512)?.unwrap_or_default();
        sha_raw = map_opt_text(map, "sha", 80)?;
        subdir_raw = map_opt_text(map, "subdir", MAX_SUBDIR_BYTES)?;
        description = map_opt_text(map, "description", 4000)?.unwrap_or_default();
        title = map_opt_text(map, "title", 200)?.unwrap_or_default();
        license = map_opt_text(map, "license", 200)?.unwrap_or_default();
    } else {
        return Err(err(
            400,
            "plugin must be a plugin name or an object with source fields",
        ));
    }

    if name.is_empty() && repo.is_empty() {
        return Err(err(400, "plugin name or repo is required"));
    }
    if !name.is_empty() {
        name = validate_plugin_name(&name)?;
    }
    let lookup = if !name.is_empty() {
        lookup_catalog_entry(home, &name)
    } else {
        None
    };
    if repo.is_empty() {
        let Some(entry) = lookup.as_ref() else {
            return Err(err(404, format!("Unknown Hermes catalog plugin: {name}")));
        };
        repo = entry_text(entry, "repo");
        if sha_raw.is_none() {
            sha_raw = Some(entry_text(entry, "sha"));
        }
        if subdir_raw.is_none() {
            subdir_raw = Some(entry_text(entry, "subdir"));
        }
        if description.is_empty() {
            description = entry_text(entry, "description");
        }
        if title.is_empty() {
            title = entry_text(entry, "title");
        }
        if license.is_empty() {
            license = entry_text(entry, "license");
        }
    } else if let Some(entry) = lookup.as_ref() {
        if same_repo(&entry_text(entry, "repo"), &repo) {
            if sha_raw.is_none() {
                sha_raw = Some(entry_text(entry, "sha"));
            }
            if subdir_raw.is_none() {
                subdir_raw = Some(entry_text(entry, "subdir"));
            }
            if description.is_empty() {
                description = entry_text(entry, "description");
            }
            if title.is_empty() {
                title = entry_text(entry, "title");
            }
            if license.is_empty() {
                license = entry_text(entry, "license");
            }
        }
    }
    if repo.is_empty() {
        return Err(err(400, "repo is required"));
    }
    validate_repo_source(&repo)?;
    let sha = validate_sha(sha_raw.as_deref())?;
    let subdir = validate_subdir(subdir_raw.as_deref().unwrap_or(""))?;
    if name.is_empty() {
        name = derive_name_from_repo(&repo);
    }
    let name = validate_plugin_name(&name)?;
    if title.is_empty() {
        title = humanize_name(&name);
    }
    let reference = lookup
        .as_ref()
        .filter(|entry| {
            same_repo(&entry_text(entry, "repo"), &repo)
                && entry
                    .get("reference")
                    .and_then(|value| value.get("subdir"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    == subdir
                && sha.as_deref().is_none_or(|sha| {
                    entry
                        .get("sha")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .eq_ignore_ascii_case(sha)
                })
        })
        .and_then(|entry| entry.get("reference").cloned())
        .unwrap_or_else(|| reference_for(&repo, sha.as_deref().unwrap_or(""), &subdir));
    Ok(PluginSpec {
        name,
        title,
        description: truncate_text(&description, 4000),
        repo: repo.trim().to_owned(),
        sha,
        subdir,
        license: truncate_text(&license, 200),
        reference,
    })
}

struct CopyStats {
    files: usize,
    bytes: u64,
}

fn copy_tree_checked(
    source: &Path,
    target: &Path,
    max_files: usize,
    max_bytes: u64,
) -> Result<CopyStats, String> {
    let mut stats = CopyStats { files: 0, bytes: 0 };
    copy_tree_inner(source, target, "", true, &mut stats, max_files, max_bytes)?;
    Ok(stats)
}

fn copy_tree_inner(
    source: &Path,
    target: &Path,
    relative: &str,
    is_root: bool,
    stats: &mut CopyStats,
    max_files: usize,
    max_bytes: u64,
) -> Result<(), String> {
    fs::create_dir_all(target)
        .map_err(|error| format!("could not create {}: {error}", target.display()))?;
    let mut entries: Vec<fs::DirEntry> = fs::read_dir(source)
        .map_err(|error| format!("could not read {}: {error}", source.display()))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("could not read {}: {error}", source.display()))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let name_os = entry.file_name();
        let name = name_os
            .to_str()
            .ok_or_else(|| "source tree contains a non-UTF-8 file name".to_owned())?;
        if name == ".git" {
            continue;
        }
        if name.is_empty() || name == "." || name == ".." {
            return Err("source tree contains an unsafe file name".to_owned());
        }
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("could not inspect {}: {error}", path.display()))?;
        let file_type = metadata.file_type();
        if file_type.is_symlink() {
            return Err(format!(
                "refusing symlink in source tree: {}",
                if relative.is_empty() {
                    name.to_owned()
                } else {
                    format!("{relative}/{name}")
                }
            ));
        }
        let next_relative = if relative.is_empty() {
            name.to_owned()
        } else {
            format!("{relative}/{name}")
        };
        if file_type.is_dir() {
            copy_tree_inner(
                &path,
                &target.join(&name_os),
                &next_relative,
                false,
                stats,
                max_files,
                max_bytes,
            )?;
        } else if file_type.is_file() {
            stats.files += 1;
            if stats.files > max_files {
                return Err(format!("source tree exceeds {max_files} files"));
            }
            stats.bytes = stats.bytes.saturating_add(metadata.len());
            if stats.bytes > max_bytes {
                return Err(format!("source tree exceeds {max_bytes} bytes"));
            }
            fs::copy(&path, target.join(&name_os))
                .map_err(|error| format!("could not copy {next_relative}: {error}"))?;
        } else {
            return Err(format!(
                "source tree contains an unsupported file type: {next_relative}"
            ));
        }
    }
    let _ = is_root;
    Ok(())
}

fn run_git(args: &[OsString], cwd: Option<&Path>) -> ApiResult<String> {
    let mut command = crate::util::hidden_command("git");
    if let Some(cwd) = cwd {
        command.current_dir(cwd);
    }
    command.args(args).stdin(Stdio::null());
    let output = command
        .output()
        .map_err(|error| err(500, format!("could not run git: {error}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = truncate_text(stderr.trim(), 600);
        return Err(err(
            422,
            if message.is_empty() {
                "git command failed".to_owned()
            } else {
                format!("git failed: {message}")
            },
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

struct DownloadResult {
    path: PathBuf,
    source_path: PathBuf,
    files: usize,
    manifest_description: String,
    metadata: Value,
}

fn manifest_description_in(dir: &Path) -> String {
    for name in ["plugin.yaml", "plugin.yml"] {
        let path = dir.join(name);
        if path.is_file() {
            if let Ok(manifest) = parse_manifest_file(&path) {
                return manifest.description;
            }
        }
    }
    String::new()
}

fn download_matches(metadata: &Value, spec: &PluginSpec, source: &RepoSource, dir: &Path) -> bool {
    if !dir.join("source").is_dir() {
        return false;
    }
    let meta_repo = metadata.get("repo").and_then(Value::as_str).unwrap_or("");
    let repo_ok = match source {
        RepoSource::Remote(_) => same_repo(meta_repo, &spec.repo),
        RepoSource::Local(canonical) => {
            let meta_path = PathBuf::from(meta_repo);
            fs::canonicalize(&meta_path).ok().as_deref() == Some(canonical.as_path())
                || same_repo(meta_repo, &spec.repo)
        }
    };
    if !repo_ok {
        return false;
    }
    let meta_subdir = metadata.get("subdir").and_then(Value::as_str).unwrap_or("");
    if meta_subdir != spec.subdir {
        return false;
    }
    let meta_sha = metadata.get("sha").and_then(Value::as_str).unwrap_or("");
    let requested_sha = metadata
        .get("requested_sha")
        .and_then(Value::as_str)
        .unwrap_or("");
    match spec.sha.as_deref() {
        Some(sha) => meta_sha.eq_ignore_ascii_case(sha) || requested_sha.eq_ignore_ascii_case(sha),
        None => requested_sha.is_empty(),
    }
}

fn download_result_from_metadata(dir: &Path, metadata: Value) -> DownloadResult {
    let files = metadata.get("files").and_then(Value::as_u64).unwrap_or(0) as usize;
    let manifest_description = metadata
        .get("manifest_description")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    DownloadResult {
        path: dir.to_path_buf(),
        source_path: dir.join("source"),
        files,
        manifest_description,
        metadata,
    }
}

fn download_plugin(profile: &ProfileHome, spec: &PluginSpec) -> ApiResult<DownloadResult> {
    let source = validate_repo_source(&spec.repo)?;
    let slug = spec.slug();
    let sha8 = spec
        .sha
        .as_deref()
        .map(|sha| sha[..8].to_owned())
        .unwrap_or_else(|| "head".to_owned());
    let downloads_root = profile.home.join("market").join("downloads");
    let final_dir = downloads_root.join(format!("{slug}-{sha8}"));
    let metadata_path = final_dir.join(".hermex-market-download.json");
    if let Some(metadata) = read_json_file(&metadata_path) {
        if download_matches(&metadata, spec, &source, &final_dir) {
            return Ok(download_result_from_metadata(&final_dir, metadata));
        }
    }
    fs::create_dir_all(&downloads_root).map_err(|error| {
        err(
            500,
            format!("could not create market downloads directory: {error}"),
        )
    })?;
    let temp_dir = downloads_root.join(format!(".tmp-{}", random_hex(8)));
    fs::create_dir_all(&temp_dir).map_err(|error| {
        err(
            500,
            format!("could not create temporary download directory: {error}"),
        )
    })?;
    let outcome: ApiResult<DownloadResult> = (|| {
        let clone_dir = temp_dir.join("clone");
        let source_arg: OsString = match &source {
            RepoSource::Remote(url) => OsString::from(url),
            RepoSource::Local(path) => local_clone_arg(path),
        };
        let clone_args = vec![
            OsString::from("clone"),
            OsString::from("--quiet"),
            OsString::from("--no-checkout"),
            OsString::from("--"),
            source_arg,
            clone_dir.as_os_str().to_os_string(),
        ];
        run_git(&clone_args, None)?;
        let rev = spec.sha.clone().unwrap_or_else(|| "HEAD".to_owned());
        run_git(
            &[
                OsString::from("-C"),
                clone_dir.as_os_str().to_os_string(),
                OsString::from("checkout"),
                OsString::from("--quiet"),
                OsString::from(&rev),
            ],
            None,
        )?;
        let head = run_git(
            &[
                OsString::from("-C"),
                clone_dir.as_os_str().to_os_string(),
                OsString::from("rev-parse"),
                OsString::from("HEAD"),
            ],
            None,
        )?
        .to_ascii_lowercase();
        if head.len() != 40 || !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(err(422, "could not resolve the checked-out commit"));
        }
        if let Some(requested) = spec.sha.as_deref() {
            if head != requested {
                return Err(err(
                    422,
                    format!("requested commit {requested} was not checked out (got {head})"),
                ));
            }
        }
        let clone_canonical = fs::canonicalize(&clone_dir)
            .map_err(|error| err(500, format!("could not resolve clone directory: {error}")))?;
        let selected = if spec.subdir.is_empty() {
            clone_canonical.clone()
        } else {
            let candidate = clone_canonical.join(&spec.subdir);
            let canonical = fs::canonicalize(&candidate).map_err(|_| {
                err(
                    422,
                    format!("subdir '{}' was not found in the repository", spec.subdir),
                )
            })?;
            if !canonical.starts_with(&clone_canonical) || !canonical.is_dir() {
                return Err(err(
                    422,
                    format!("subdir '{}' escapes the repository", spec.subdir),
                ));
            }
            canonical
        };
        let source_dir = temp_dir.join("source");
        let stats = copy_tree_checked(
            &selected,
            &source_dir,
            MAX_DOWNLOAD_FILES,
            MAX_DOWNLOAD_BYTES,
        )
        .map_err(|message| err(422, message))?;
        let manifest_description = manifest_description_in(&source_dir);
        let reference = if spec.sha.is_some()
            && spec
                .reference
                .get("repo")
                .and_then(Value::as_str)
                .is_some_and(|repo| same_repo(repo, &spec.repo))
            && spec
                .reference
                .get("subdir")
                .and_then(Value::as_str)
                .unwrap_or("")
                == spec.subdir
            && spec
                .reference
                .get("sha")
                .and_then(Value::as_str)
                .is_some_and(|sha| !sha.is_empty())
        {
            spec.reference.clone()
        } else {
            reference_for(&spec.repo, &head, &spec.subdir)
        };
        let downloaded_at = now_secs();
        let metadata = json!({
            "name": spec.name,
            "title": spec.title,
            "description": spec.description,
            "repo": spec.repo,
            "sha": head,
            "requested_sha": spec.sha,
            "subdir": spec.subdir,
            "license": spec.license,
            "files": stats.files,
            "bytes": stats.bytes,
            "downloaded_at": downloaded_at,
            "manifest_description": manifest_description,
            "reference": reference,
            "entry": {
                "name": spec.name,
                "title": spec.title,
                "description": spec.description,
                "license": spec.license,
                "reference": reference,
            },
        });
        write_json_file(&temp_dir.join(".hermex-market-download.json"), &metadata)
            .map_err(|message| err(500, format!("could not write download metadata: {message}")))?;
        let _ = fs::remove_dir_all(&clone_dir);
        if final_dir.exists() {
            fs::remove_dir_all(&final_dir).map_err(|error| {
                err(
                    500,
                    format!("could not replace previous download directory: {error}"),
                )
            })?;
        }
        fs::rename(&temp_dir, &final_dir).map_err(|error| {
            err(
                500,
                format!("could not finalize downloaded source directory: {error}"),
            )
        })?;
        Ok(DownloadResult {
            path: final_dir.clone(),
            source_path: final_dir.join("source"),
            files: stats.files,
            manifest_description,
            metadata,
        })
    })();
    if outcome.is_err() {
        let _ = fs::remove_dir_all(&temp_dir);
    }
    outcome
}

fn download_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !body.is_object() {
        return detail(400, "request body must be a JSON object");
    }
    let plugin_value = body.get("plugin").cloned().unwrap_or_else(|| body.clone());
    let spec = match resolve_spec(&profile, &plugin_value) {
        Ok(spec) => spec,
        Err((status, message)) => return detail(status, message),
    };
    match download_plugin(&profile, &spec) {
        Ok(download) => {
            let sha = download
                .metadata
                .get("sha")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let reference = download
                .metadata
                .get("reference")
                .cloned()
                .unwrap_or_else(|| spec.reference.clone());
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "name": spec.name,
                    "repo": spec.repo,
                    "sha": sha,
                    "subdir": spec.subdir,
                    "path": download.path.to_string_lossy(),
                    "source_path": download.source_path.to_string_lossy(),
                    "files": download.files,
                    "manifest_description": download.manifest_description,
                    "reference": reference,
                }),
            )
        }
        Err((status, message)) => detail(status, message),
    }
}

// ── deployments ────────────────────────────────────────────────────────────

fn target_profile(
    home: &ProfileHome,
    request: &Request,
    requested: Option<&str>,
) -> ApiResult<ProfileHome> {
    if let Some(name) = requested.map(str::trim).filter(|name| !name.is_empty()) {
        let profile = home
            .for_name(name)
            .map_err(|_| err(404, format!("Unknown profile: {name}")))?;
        if !profile.home.is_dir() && !profile.is_default() {
            return Err(err(404, format!("Unknown profile: {name}")));
        }
        return Ok(profile);
    }
    if let Some(name) = request
        .query_param("profile")
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let profile = home
            .for_name(name)
            .map_err(|_| err(404, format!("Unknown profile: {name}")))?;
        if !profile.home.is_dir() && !profile.is_default() {
            return Err(err(404, format!("Unknown profile: {name}")));
        }
        return Ok(profile);
    }
    let active = home
        .active_profile()
        .ok()
        .flatten()
        .unwrap_or_else(|| home.name.clone());
    if let Ok(profile) = home.for_name(&active) {
        if profile.home.is_dir() || profile.is_default() {
            return Ok(profile);
        }
    }
    Ok(home.clone())
}

fn parse_optional_model(body: &Value) -> ApiResult<Option<String>> {
    match body.get("model") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(err(400, "model must not be empty"));
            }
            if trimmed.len() > 200 || trimmed.chars().any(char::is_control) {
                return Err(err(400, "model is invalid"));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(err(400, "model must be a string")),
    }
}

fn parse_optional_reasoning(body: &Value) -> ApiResult<Option<String>> {
    match body.get("reasoning") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return Err(err(400, "reasoning must not be empty"));
            }
            if !REASONING_LEVELS.contains(&trimmed) {
                return Err(err(
                    400,
                    format!(
                        "Unsupported reasoning level '{trimmed}'; expected one of: {}",
                        REASONING_LEVELS.join(", ")
                    ),
                ));
            }
            Ok(Some(trimmed.to_owned()))
        }
        Some(_) => Err(err(400, "reasoning must be a string")),
    }
}

fn deployment_state_path(job_dir: &Path) -> PathBuf {
    job_dir.join("state.json")
}

fn update_state(job_dir: &Path, mutate: impl FnOnce(&mut Value)) -> Result<Value, String> {
    let _guard = STATE_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let path = deployment_state_path(job_dir);
    let mut state = read_json_file(&path).unwrap_or_else(|| json!({}));
    mutate(&mut state);
    write_json_file(&path, &state)?;
    Ok(state)
}

fn tail_file(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = fs::File::open(path) else {
        return String::new();
    };
    let Ok(metadata) = file.metadata() else {
        return String::new();
    };
    let length = metadata.len();
    let start = length.saturating_sub(max_bytes as u64);
    if start > 0 && file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buffer = Vec::new();
    if file
        .take(max_bytes as u64)
        .read_to_end(&mut buffer)
        .is_err()
    {
        return String::new();
    }
    String::from_utf8_lossy(&buffer).into_owned()
}

fn candidate_manifest(candidate_dir: &Path) -> Result<PluginManifest, String> {
    for name in ["plugin.yaml", "plugin.yml"] {
        let path = candidate_dir.join(name);
        if path.is_file() {
            return parse_manifest_file(&path).map_err(|error| error.to_string());
        }
    }
    Err("candidate has no plugin.yaml or plugin.yml manifest".to_owned())
}

fn entrypoint_exists(plugin_dir: &Path, manifest: &PluginManifest) -> bool {
    let relative = Path::new(&manifest.entrypoint);
    if relative.is_absolute()
        || relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return false;
    }
    let path = plugin_dir.join(relative);
    path.is_file() && path.starts_with(plugin_dir)
}

fn find_candidate_dirs(workspace: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut seen = BTreeSet::new();
    let mut push = |dir: PathBuf| {
        if let Ok(canonical) = fs::canonicalize(&dir) {
            if seen.insert(canonical.clone()) {
                found.push(canonical);
            }
        }
    };
    for name in ["plugin.yaml", "plugin.yml"] {
        if workspace.join(name).is_file() {
            push(workspace.to_path_buf());
            break;
        }
    }
    let plugins_root = workspace.join("plugins");
    if plugins_root.is_dir() {
        fn walk(dir: &Path, depth: usize, push: &mut impl FnMut(PathBuf)) {
            if depth == 0 {
                return;
            }
            let has_manifest =
                dir.join("plugin.yaml").is_file() || dir.join("plugin.yml").is_file();
            if has_manifest {
                push(dir.to_path_buf());
                return;
            }
            let Ok(entries) = fs::read_dir(dir) else {
                return;
            };
            let mut children: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.is_dir())
                .collect();
            children.sort();
            for child in children {
                let name = child
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("");
                if name.starts_with('.')
                    || matches!(
                        name,
                        "node_modules" | "tests" | "test" | "__pycache__" | "venv" | "docs"
                    )
                {
                    continue;
                }
                walk(&child, depth - 1, push);
            }
        }
        walk(&plugins_root, 3, &mut push);
    }
    found
}

struct ValidationOutcome {
    candidate: Option<Value>,
    tested: bool,
}

fn validate_workspace(
    workspace: &Path,
    job_dir: &Path,
    checks: &mut Vec<Value>,
) -> ValidationOutcome {
    let candidates = find_candidate_dirs(workspace);
    if candidates.is_empty() {
        checks.push(json!({
            "id": "candidate",
            "label": "Hermex plugin directory",
            "passed": false,
            "detail": "No plugin.yaml was found under workspace/plugins/<name>/ or the workspace root",
        }));
        return ValidationOutcome {
            candidate: None,
            tested: false,
        };
    }
    let mut best: Option<(u8, PathBuf)> = None;
    for dir in &candidates {
        if candidate_manifest(dir).is_ok() {
            let manifest = candidate_manifest(dir).expect("checked");
            let report = audit_plugin_dir(dir, Some(&manifest));
            let entry_ok = entrypoint_exists(dir, &manifest);
            let score = u8::from(report.host_ready()) * 4 + u8::from(entry_ok) * 2;
            if best
                .as_ref()
                .is_none_or(|(best_score, _)| score > *best_score)
            {
                best = Some((score, dir.clone()));
            }
        }
    }
    let Some((_, chosen)) = best else {
        let detail_text = format!(
            "Found {} plugin folder(s) but none contained a valid Hermex plugin.yaml",
            candidates.len()
        );
        checks.push(json!({
            "id": "manifest",
            "label": "Valid Hermex manifest",
            "passed": false,
            "detail": detail_text,
        }));
        return ValidationOutcome {
            candidate: None,
            tested: false,
        };
    };
    let candidate_dir = job_dir.join("candidate");
    let _ = fs::remove_dir_all(&candidate_dir);
    if let Err(message) = copy_tree_checked(
        &chosen,
        &candidate_dir,
        MAX_CANDIDATE_FILES,
        MAX_CANDIDATE_BYTES,
    ) {
        checks.push(json!({
            "id": "candidate",
            "label": "Hermex plugin candidate",
            "passed": false,
            "detail": format!("Could not copy the rebuilt plugin candidate: {message}"),
        }));
        let _ = fs::remove_dir_all(&candidate_dir);
        return ValidationOutcome {
            candidate: None,
            tested: false,
        };
    }
    let manifest = match candidate_manifest(&candidate_dir) {
        Ok(manifest) => manifest,
        Err(message) => {
            checks.push(json!({
                "id": "candidate",
                "label": "Hermex plugin candidate",
                "passed": false,
                "detail": format!("Candidate manifest failed after copy: {message}"),
            }));
            let _ = fs::remove_dir_all(&candidate_dir);
            return ValidationOutcome {
                candidate: None,
                tested: false,
            };
        }
    };
    let entry_ok = entrypoint_exists(&candidate_dir, &manifest);
    let report = audit_plugin_dir(&candidate_dir, Some(&manifest));
    let host_ready = report.host_ready();
    checks.push(json!({
        "id": "candidate",
        "label": "Hermex plugin candidate",
        "passed": true,
        "detail": format!("Copied rebuilt plugin '{}' to candidate/", manifest.name),
    }));
    checks.push(json!({
        "id": "manifest",
        "label": "Valid Hermex manifest",
        "passed": true,
        "detail": format!(
            "{} v{} (manifest_version {}, transport {})",
            manifest.name,
            manifest.version,
            manifest.manifest_version,
            manifest.transport.as_str()
        ),
    }));
    checks.push(json!({
        "id": "entrypoint",
        "label": "Entrypoint present",
        "passed": entry_ok,
        "detail": if entry_ok {
            format!("{} is present inside the candidate", manifest.entrypoint)
        } else {
            format!("{} is missing from the candidate", manifest.entrypoint)
        },
    }));
    let isolation_detail = if report.reasons.is_empty() {
        format!("{} (verdict: {})", report.summary(), report.verdict)
    } else {
        format!(
            "{} (verdict: {}); findings: {}",
            report.summary(),
            report.verdict,
            report.reasons.join("; ")
        )
    };
    checks.push(json!({
        "id": "isolation",
        "label": "Host compatibility audit",
        "passed": host_ready,
        "detail": isolation_detail,
    }));
    let tested = entry_ok && host_ready;
    let candidate = json!({
        "dir": candidate_dir.to_string_lossy(),
        "name": manifest.name,
        "version": manifest.version,
        "description": manifest.description,
        "entrypoint": manifest.entrypoint,
        "manifest_version": manifest.manifest_version,
        "capabilities": manifest.capabilities.iter().map(|capability| capability.as_str()).collect::<Vec<_>>(),
        "provides_tools": manifest.provides_tools,
        "provides_hooks": manifest.provides_hooks,
        "requires_env": manifest.requires_env,
        "optional_env": manifest.optional_env,
        "platforms": manifest.platforms,
        "source_dir": chosen.to_string_lossy(),
        "isolation": report.to_value(),
    });
    ValidationOutcome {
        candidate: Some(candidate),
        tested,
    }
}

fn build_agent_brief(
    spec: &PluginSpec,
    resolved_sha: &str,
    reference: &Value,
    workspace: &Path,
    profile_name: &str,
    model: Option<&str>,
    reasoning: Option<&str>,
) -> String {
    let slug = spec.slug();
    let original = reference
        .get("original")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let upstream = workspace.join("upstream-source");
    let plugin_target = workspace.join("plugins").join(&slug);
    format!(
        r#"# Hermex Market deployment brief

## Objective
Rebuild the original Hermes plugin `{name}` as a native Hermex plugin inside this workspace, with a valid Hermex manifest, complete documentation and provenance, and real tests. The result is validated and tested before it can be installed.

## Original plugin
- Name: {name}
- Title: {title}
- Description: {description}
- Repository: {repo}
- Commit: {resolved_sha}
- Subdirectory: {subdir}
- Original reference: {original}
- License: {license}

## Workspace
- Upstream source snapshot (read-only reference): {upstream}
- Write the rebuilt plugin under: {plugin_target}
- Profile: {profile_name}
- Model: {model}
- Reasoning: {reasoning}

## Required workflow
1. Audit `{upstream}` completely: read its manifest, README, Python modules, hooks, tools, dependencies, and tests. Identify every externally visible behavior and any platform-specific or credential handling.
2. Map every original feature and capability to the Hermex native plugin API. Hermex plugins are Python packages loaded in-process (`transport: in_process`) with a `plugin.yaml` manifest (`manifest_version: 2`) and an `entrypoint` such as `__init__.py`. Supported manifest capabilities are: `tools.override`, `llm.provider_override`, `llm.model_override`, `llm.agent_id_override`, `llm.profile_override`, `llm.task_override`, `llm.side_question`, `llm.session_fork`, `conversation.cards`, and `gateway.platform_actions`. Declare `provides_tools`, `provides_hooks`, `requires_env`, and `platforms` accurately.
3. Implement the rebuild under `{plugin_target}`:
   - `plugin.yaml`: valid manifest with `name`, `version`, `manifest_version: 2`, `description`, `transport: in_process`, `entrypoint: __init__.py`, `capabilities`, `provides_tools`, `provides_hooks`, `requires_env`, `optional_env`, `platforms`.
   - `__init__.py` and supporting modules implementing the mapped behavior using only the Hermex plugin API and standard/available dependencies. Do not import Hermes-internal packages that Hermex does not provide.
   - `README.md` with sections `Original`, `Provenance`, `Capabilities`, `Installation`, and `References`, naming the original repository, commit, subdirectory, and reference link.
   - Tests (e.g. `tests/test_plugin.py`) that exercise the rebuilt behavior and can run without network access or real credentials.
4. Run the plugin manifest parser and the isolation audit over `{plugin_target}`, then run the tests you wrote. Fix every failure. Do not claim a check passed unless you actually ran it and observed it pass.
5. Only deliver the plugin when `plugin.yaml` parses, the entrypoint exists, the host-compatibility audit has no blocking findings, and tests pass. Do not fabricate results, files, or test output.

## Constraints
- Work only inside `{workspace}`. Never modify files outside this workspace.
- `upstream-source/` is a read-only reference; do not edit it.
- Do not create symlinks, do not embed secrets or tokens, and do not weaken security checks.
- Keep the plugin self-contained and deterministic. If the original relies on unavailable Hermes internals, document the limitation honestly in the README and keep the rebuild installable.
"#,
        name = spec.name,
        title = spec.title,
        description = spec.description,
        repo = spec.repo,
        resolved_sha = resolved_sha,
        subdir = if spec.subdir.is_empty() {
            "(repository root)"
        } else {
            spec.subdir.as_str()
        },
        original = original,
        license = if spec.license.is_empty() {
            "not specified"
        } else {
            spec.license.as_str()
        },
        upstream = upstream.display(),
        plugin_target = plugin_target.display(),
        profile_name = profile_name,
        model = model.unwrap_or("profile default"),
        reasoning = reasoning.unwrap_or("profile default"),
        workspace = workspace.display(),
    )
}

fn spawn_agent_command(args: &[String]) -> (OsString, Vec<OsString>) {
    let override_bin = std::env::var("HERMEX_MARKET_AGENT_BIN")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty());
    let full_args: Vec<OsString> = args.iter().map(OsString::from).collect();
    if let Some(binary) = override_bin {
        #[cfg(windows)]
        {
            let lower = binary.to_ascii_lowercase();
            if lower.ends_with(".cmd") || lower.ends_with(".bat") {
                let mut wrapped = vec![OsString::from("/C"), OsString::from(&binary)];
                wrapped.extend(full_args.iter().cloned());
                return (OsString::from("cmd.exe"), wrapped);
            }
        }
        return (OsString::from(binary), full_args);
    }
    let exe = std::env::current_exe()
        .map(PathBuf::into_os_string)
        .unwrap_or_else(|_| OsString::from("hermex"));
    (exe, full_args)
}

fn deployment_body(state: Value) -> Value {
    let mut body = state.clone();
    if let Some(object) = body.as_object_mut() {
        object.insert("ok".to_owned(), json!(true));
        object.insert("deployment".to_owned(), state);
    }
    body
}

fn augment_job(job_dir: &Path, state: Value) -> Value {
    let mut job = state;
    let log_tail = tail_file(&job_dir.join("agent.log"), MAX_LOG_TAIL);
    let candidate_ok = job
        .get("candidate")
        .and_then(|candidate| candidate.get("dir"))
        .and_then(Value::as_str)
        .map(|dir| {
            let path = PathBuf::from(dir);
            path.is_dir()
                && (path.join("plugin.yaml").is_file() || path.join("plugin.yml").is_file())
        })
        .unwrap_or(false);
    let can_install = job.get("tested").and_then(Value::as_bool).unwrap_or(false)
        && job
            .get("installable")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        && candidate_ok;
    if let Some(object) = job.as_object_mut() {
        object.insert("log_tail".to_owned(), json!(log_tail));
        object.insert("can_install".to_owned(), json!(can_install));
        object.entry("share".to_owned()).or_insert(Value::Null);
    }
    job
}

fn create_deployment(request: &Request, home: &ProfileHome) -> Response {
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    if !body.is_object() {
        return detail(400, "request body must be a JSON object");
    }
    let Some(plugin_value) = body.get("plugin") else {
        return detail(400, "plugin is required");
    };
    let mut spec = match resolve_spec(home, plugin_value) {
        Ok(spec) => spec,
        Err((status, message)) => return detail(status, message),
    };
    let requested_profile = body.get("profile").and_then(Value::as_str);
    let target = match target_profile(home, request, requested_profile) {
        Ok(profile) => profile,
        Err((status, message)) => return detail(status, message),
    };
    let model = match parse_optional_model(&body) {
        Ok(model) => model,
        Err((status, message)) => return detail(status, message),
    };
    let reasoning = match parse_optional_reasoning(&body) {
        Ok(reasoning) => reasoning,
        Err((status, message)) => return detail(status, message),
    };
    let download = match download_plugin(&target, &spec) {
        Ok(download) => download,
        Err((status, message)) => return detail(status, message),
    };
    let resolved_sha = download
        .metadata
        .get("sha")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if spec.description.is_empty() {
        spec.description = download.manifest_description.clone();
    }
    let reference = download
        .metadata
        .get("reference")
        .cloned()
        .unwrap_or_else(|| spec.reference.clone());
    let slug = spec.slug();
    let job_id = format!("dep-{}-{}", now_secs(), random_hex(4));
    let deployments_root = target.home.join("market").join("deployments");
    let job_dir = deployments_root.join(&job_id);
    let workspace = job_dir.join("workspace");
    let workspace_plugins = workspace.join("plugins");
    let upstream_source = workspace.join("upstream-source");
    let setup: ApiResult<()> = (|| {
        fs::create_dir_all(&workspace_plugins).map_err(|error| {
            err(
                500,
                format!("could not create deployment workspace: {error}"),
            )
        })?;
        copy_tree_checked(
            &download.source_path,
            &upstream_source,
            MAX_DOWNLOAD_FILES,
            MAX_DOWNLOAD_BYTES,
        )
        .map_err(|message| err(500, format!("could not stage upstream source: {message}")))?;
        Ok(())
    })();
    if let Err((status, message)) = setup {
        let _ = fs::remove_dir_all(&job_dir);
        return detail(status, message);
    }
    let brief_path = job_dir.join("agent-brief.md");
    let brief = build_agent_brief(
        &spec,
        &resolved_sha,
        &reference,
        &workspace,
        &target.name,
        model.as_deref(),
        reasoning.as_deref(),
    );
    if let Err(message) = atomic_write_text(&brief_path, &brief) {
        let _ = fs::remove_dir_all(&job_dir);
        return detail(500, format!("could not write deployment brief: {message}"));
    }
    let reference_doc = json!({
        "name": spec.name,
        "title": spec.title,
        "description": spec.description,
        "repo": spec.repo,
        "sha": resolved_sha,
        "requested_sha": spec.sha,
        "subdir": spec.subdir,
        "license": spec.license,
        "reference": reference,
        "original": reference.get("original").cloned().unwrap_or(Value::Null),
        "download": {
            "path": download.path.to_string_lossy(),
            "source_path": download.source_path.to_string_lossy(),
            "files": download.files,
        },
        "created_at": now_secs(),
    });
    if let Err(message) = write_json_file(&job_dir.join("reference.json"), &reference_doc) {
        let _ = fs::remove_dir_all(&job_dir);
        return detail(
            500,
            format!("could not write deployment reference: {message}"),
        );
    }
    let created_at = now_secs();
    let mut state = json!({
        "id": job_id,
        "kind": "market_deployment",
        "status": "running",
        "plugin": {
            "name": spec.name,
            "slug": slug,
            "title": spec.title,
            "description": spec.description,
            "repo": spec.repo,
            "sha": resolved_sha,
            "subdir": spec.subdir,
            "license": spec.license,
            "reference": reference,
        },
        "reference": reference_doc,
        "profile": target.name,
        "model": model,
        "reasoning": reasoning,
        "created_at": created_at,
        "started_at": created_at,
        "finished_at": Value::Null,
        "exit_code": Value::Null,
        "pid": Value::Null,
        "job_dir": job_dir.to_string_lossy(),
        "workspace": workspace.to_string_lossy(),
        "brief_path": brief_path.to_string_lossy(),
        "download": {
            "path": download.path.to_string_lossy(),
            "source_path": download.source_path.to_string_lossy(),
            "files": download.files,
        },
        "checks": [],
        "tested": false,
        "installable": false,
        "candidate": Value::Null,
        "installed": false,
        "installed_key": Value::Null,
        "share": Value::Null,
        "cancel_requested": false,
        "error": Value::Null,
    });
    if let Err(message) = write_json_file(&deployment_state_path(&job_dir), &state) {
        let _ = fs::remove_dir_all(&job_dir);
        return detail(500, format!("could not write deployment state: {message}"));
    }

    let log_path = job_dir.join("agent.log");
    let log_file = match fs::File::create(&log_path) {
        Ok(file) => file,
        Err(error) => {
            let message = format!("could not create agent log: {error}");
            if let Ok(updated) = update_state(&job_dir, |value| {
                value["status"] = json!("failed");
                value["finished_at"] = json!(now_secs());
                value["error"] = json!(message);
            }) {
                state = updated;
            }
            return Response::json(201, &deployment_body(state));
        }
    };
    let log_err = match log_file.try_clone() {
        Ok(file) => file,
        Err(error) => {
            let message = format!("could not prepare agent log: {error}");
            if let Ok(updated) = update_state(&job_dir, |value| {
                value["status"] = json!("failed");
                value["finished_at"] = json!(now_secs());
                value["error"] = json!(message);
            }) {
                state = updated;
            }
            return Response::json(201, &deployment_body(state));
        }
    };
    let prompt = format!(
        "Read and follow the Hermex Market deployment brief at {}. Work only inside the workspace at {} and place the finished, validated Hermex plugin under {}/plugins/{}/.",
        brief_path.display(),
        workspace.display(),
        workspace.display(),
        slug
    );
    let mut args: Vec<String> = vec![
        "-p".to_owned(),
        target.name.clone(),
        "chat".to_owned(),
        "-q".to_owned(),
        prompt,
        "-Q".to_owned(),
    ];
    if let Some(model) = model.as_deref() {
        args.push("--model".to_owned());
        args.push(model.to_owned());
    }
    if let Some(reasoning) = reasoning.as_deref() {
        args.push("--reasoning".to_owned());
        args.push(reasoning.to_owned());
    }
    args.extend([
        "--in".to_owned(),
        workspace.to_string_lossy().into_owned(),
        "--tools".to_owned(),
        "--max-tool-rounds".to_owned(),
        "24".to_owned(),
        "--max-turns".to_owned(),
        "32".to_owned(),
        "--yolo".to_owned(),
    ]);
    let (program, full_args) = spawn_agent_command(&args);
    let mut command = crate::util::hidden_command(&program);
    command
        .args(&full_args)
        .current_dir(&workspace)
        .env("HERMEX_HOME", &target.root)
        .env_remove("HERMES_HOME")
        .stdin(Stdio::null())
        .stdout(Stdio::from(log_file))
        .stderr(Stdio::from(log_err));
    match command.spawn() {
        Ok(child) => {
            let pid = child.id();
            RUNNING
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(job_id.clone(), pid);
            if let Ok(updated) = update_state(&job_dir, |value| {
                value["pid"] = json!(pid);
            }) {
                state = updated;
            }
            let monitor_job_dir = job_dir.clone();
            let monitor_workspace = workspace.clone();
            let monitor_id = job_id.clone();
            std::thread::spawn(move || {
                monitor_deployment(monitor_id, monitor_job_dir, monitor_workspace, child);
            });
        }
        Err(error) => {
            let message = format!("failed to start deployment agent: {error}");
            if let Ok(updated) = update_state(&job_dir, |value| {
                value["status"] = json!("failed");
                value["finished_at"] = json!(now_secs());
                value["error"] = json!(message);
            }) {
                state = updated;
            }
        }
    }
    Response::json(201, &deployment_body(state))
}

fn monitor_deployment(id: String, job_dir: PathBuf, workspace: PathBuf, mut child: Child) {
    let wait_result = child.wait();
    let exit_success = matches!(&wait_result, Ok(status) if status.success());
    let exit_code = wait_result.as_ref().ok().and_then(|status| status.code());
    let cancel_requested = read_json_file(&job_dir.join("state.json"))
        .and_then(|state| state.get("cancel_requested").and_then(Value::as_bool))
        .unwrap_or(false);
    let mut checks: Vec<Value> = vec![json!({
        "id": "run",
        "label": "Agent process completed",
        "passed": exit_success,
        "detail": match &wait_result {
            Ok(status) if status.success() => "The deployment agent exited successfully".to_owned(),
            Ok(status) => format!("The deployment agent exited with {status}"),
            Err(error) => format!("Could not wait for the deployment agent: {error}"),
        },
    })];
    let mut candidate = Value::Null;
    let mut tested = false;
    if exit_success {
        let outcome = validate_workspace(&workspace, &job_dir, &mut checks);
        if let Some(value) = outcome.candidate {
            candidate = value;
        }
        tested = outcome.tested;
    }
    let all_checks_passed = checks.iter().all(|check| {
        check
            .get("passed")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let tested = tested && all_checks_passed;
    let status = if cancel_requested {
        "cancelled"
    } else if exit_success {
        "succeeded"
    } else {
        "failed"
    };
    let error = if status == "cancelled" {
        Some("Deployment cancelled".to_owned())
    } else if status == "failed" {
        Some(match &wait_result {
            Ok(status) => format!("deployment agent exited with {status}"),
            Err(error) => format!("deployment agent wait failed: {error}"),
        })
    } else {
        None
    };
    let _ = update_state(&job_dir, |state| {
        state["status"] = json!(status);
        state["exit_code"] = json!(exit_code);
        state["finished_at"] = json!(now_secs());
        state["checks"] = Value::Array(checks);
        state["candidate"] = candidate;
        state["tested"] = json!(tested);
        state["installable"] = json!(tested);
        if let Some(message) = error {
            state["error"] = json!(message);
        }
    });
    RUNNING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&id);
}

fn find_job(
    home: &ProfileHome,
    selected: &ProfileHome,
    explicit_profile: bool,
    id: &str,
) -> ApiResult<(ProfileHome, PathBuf, Value)> {
    if !is_safe_id(id) {
        return Err(err(404, "Deployment not found"));
    }
    if let Some(found) = job_at(selected, id) {
        return Ok(found);
    }
    if !explicit_profile {
        let names = crate::profile_lifecycle::list_profiles(&home.root).unwrap_or_default();
        for name in names {
            if name == selected.name {
                continue;
            }
            if let Ok(profile) = home.for_name(&name) {
                if let Some(found) = job_at(&profile, id) {
                    return Ok(found);
                }
            }
        }
    }
    Err(err(404, "Deployment not found"))
}

fn job_at(profile: &ProfileHome, id: &str) -> Option<(ProfileHome, PathBuf, Value)> {
    let job_dir = profile.home.join("market").join("deployments").join(id);
    if !job_dir.is_dir() {
        return None;
    }
    let state = read_json_file(&deployment_state_path(&job_dir))?;
    Some((profile.clone(), job_dir, state))
}

fn list_jobs(profile: &ProfileHome) -> Vec<Value> {
    let root = profile.home.join("market").join("deployments");
    let Ok(entries) = fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut jobs: Vec<(i64, String, Value)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if !is_safe_id(name) || name.starts_with('.') {
            continue;
        }
        let Some(state) = read_json_file(&deployment_state_path(&path)) else {
            continue;
        };
        let created_at = state.get("created_at").and_then(Value::as_i64).unwrap_or(0);
        jobs.push((created_at, name.to_owned(), state));
    }
    jobs.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
    jobs.truncate(MAX_DEPLOYMENTS_LIST);
    jobs.into_iter().map(|(_, _, state)| state).collect()
}

fn deployments_route(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET", "POST"]) {
        return response;
    }
    if request.method == "POST" {
        return create_deployment(request, home);
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let jobs = list_jobs(&profile);
    let count = jobs.len();
    Response::json(
        200,
        &json!({
            "deployments": jobs,
            "count": count,
        }),
    )
}

fn deployment_get_route(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let explicit = request.query_param("profile").is_some();
    match find_job(home, &profile, explicit, id) {
        Ok((_, job_dir, state)) => Response::json(200, &augment_job(&job_dir, state)),
        Err((status, message)) => detail(status, message),
    }
}

fn deployment_install_route(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let explicit = request.query_param("profile").is_some();
    let (job_profile, job_dir, state) = match find_job(home, &profile, explicit, id) {
        Ok(found) => found,
        Err((status, message)) => return detail(status, message),
    };
    let tested = state
        .get("tested")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && state
            .get("installable")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if !tested {
        return detail(
            409,
            "Deployment has not passed validation; run the agent and tests before installing",
        );
    }
    let Some(candidate) = state
        .get("candidate")
        .and_then(|candidate| candidate.get("dir"))
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
    else {
        return detail(409, "No validated plugin candidate is available");
    };
    if !candidate_dir_contained(&job_dir, &candidate) {
        return detail(
            409,
            "The validated plugin candidate is missing from the deployment",
        );
    }
    let lifecycle = match PluginLifecycle::open(&job_profile.home) {
        Ok(lifecycle) => lifecycle,
        Err(error) => {
            return detail(500, format!("Could not open the plugin lifecycle: {error}"));
        }
    };
    let record = match lifecycle.install(&candidate) {
        Ok(record) => record,
        Err(error) => {
            return detail(409, format!("Plugin install failed: {error}"));
        }
    };
    if let Err(error) = lifecycle.enable(&record.name) {
        return detail(
            500,
            format!(
                "Plugin '{}' was installed but could not be enabled: {error}",
                record.name
            ),
        );
    }
    let state = match update_state(&job_dir, |value| {
        value["installed"] = json!(true);
        value["installed_key"] = json!(record.name);
        value["installed_version"] = json!(record.version);
        value["installed_at"] = json!(now_secs());
        value["install_error"] = Value::Null;
    }) {
        Ok(state) => state,
        Err(message) => {
            return detail(
                500,
                format!(
                    "Plugin was installed but the deployment state could not be saved: {message}"
                ),
            );
        }
    };
    Response::json(
        200,
        &json!({
            "ok": true,
            "installed": true,
            "installed_key": record.name,
            "name": record.name,
            "version": record.version,
            "deployment": state,
        }),
    )
}

fn candidate_dir_contained(job_dir: &Path, candidate: &Path) -> bool {
    let Ok(job_canonical) = fs::canonicalize(job_dir) else {
        return false;
    };
    let Ok(candidate_canonical) = fs::canonicalize(candidate) else {
        return false;
    };
    candidate_canonical.starts_with(&job_canonical)
        && candidate_canonical.is_dir()
        && (candidate_canonical.join("plugin.yaml").is_file()
            || candidate_canonical.join("plugin.yml").is_file())
}

fn build_share_readme(
    state: &Value,
    manifest: &PluginManifest,
    reference: &Value,
    job_dir: &Path,
) -> String {
    let plugin = state.get("plugin").cloned().unwrap_or_else(|| json!({}));
    let plugin_text = |key: &str| -> String {
        plugin
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned()
    };
    let title = {
        let value = plugin_text("title");
        if value.is_empty() {
            humanize_name(&manifest.name)
        } else {
            value
        }
    };
    let description = {
        let value = plugin_text("description");
        if value.is_empty() {
            manifest.description.clone()
        } else {
            value
        }
    };
    let repo = plugin_text("repo");
    let sha = plugin_text("sha");
    let subdir = plugin_text("subdir");
    let license = {
        let value = plugin_text("license");
        if value.is_empty() {
            "not specified".to_owned()
        } else {
            value
        }
    };
    let original = reference
        .get("original")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let profile = state
        .get("profile")
        .and_then(Value::as_str)
        .unwrap_or("default")
        .to_owned();
    let model = state
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("profile default")
        .to_owned();
    let reasoning = state
        .get("reasoning")
        .and_then(Value::as_str)
        .unwrap_or("profile default")
        .to_owned();
    let capabilities: Vec<String> = manifest
        .capabilities
        .iter()
        .map(|capability| capability.as_str().to_owned())
        .collect();
    let list = |items: &[String]| {
        if items.is_empty() {
            "(none)".to_owned()
        } else {
            items.join(", ")
        }
    };
    let mut checks_md = String::new();
    if let Some(checks) = state.get("checks").and_then(Value::as_array) {
        for check in checks {
            let passed = check
                .get("passed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let label = check.get("label").and_then(Value::as_str).unwrap_or("");
            let detail = check.get("detail").and_then(Value::as_str).unwrap_or("");
            checks_md.push_str(&format!(
                "- [{}] {label}: {detail}\n",
                if passed { "x" } else { " " }
            ));
        }
    }
    if checks_md.is_empty() {
        checks_md.push_str("- (no recorded checks)\n");
    }
    let tested = state
        .get("tested")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let installable = state
        .get("installable")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let exit_code = state
        .get("exit_code")
        .map(|value| value.to_string())
        .unwrap_or_else(|| "null".to_owned());
    let status = state
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    format!(
        r#"# {title}

{description}

## Original
- Plugin name: {name}
- Repository: {repo}
- Commit: {sha}
- Subdirectory: {subdir}
- Original reference: {original}
- License: {license}

## Provenance
This Hermex plugin was rebuilt from the original Hermes plugin above by a Hermex Market deployment agent in an isolated workspace.

- Rebuild profile: {profile}
- Model: {model}
- Reasoning: {reasoning}
- Deployment id: {job_id}
- Rebuild status: {status} (exit code: {exit_code})
- Upstream snapshot: copied into the deployment workspace as `upstream-source/`
- Agent brief and job reference: recorded in the deployment directory under `{job_dir}`

## Capabilities
- Manifest: `{manifest_name}` v{version} (manifest_version {manifest_version}, transport {transport})
- Entrypoint: `{entrypoint}`
- Capabilities: {capabilities}
- Tools: {tools}
- Hooks: {hooks}
- Required environment: {requires_env}
- Optional environment: {optional_env}
- Platforms: {platforms}

## Test results
- Tested: {tested}
- Installable: {installable}
- Agent status: {status}
- Exit code: {exit_code}

{checks_md}
## Installation
1. This directory is a self-contained share repository layout; nothing has been uploaded anywhere.
2. To install the rebuilt plugin, point Hermex at `plugin/` (it contains the validated `plugin.yaml` and sources) or copy `plugin/` into your profile's plugins directory through the Hermex plugin lifecycle.
3. For Hermex Desktop, open Capabilities -> Plugins and install the `plugin/` folder with the plugin install flow.

## References
- Original source: {repo}@{sha}{subdir_suffix}
- Original reference: {original}
- License: {license}
"#,
        title = title,
        description = description,
        name = plugin_text("name"),
        repo = repo,
        sha = sha,
        subdir = if subdir.is_empty() {
            "(repository root)"
        } else {
            subdir.as_str()
        },
        original = original,
        license = license,
        profile = profile,
        model = model,
        reasoning = reasoning,
        job_id = state.get("id").and_then(Value::as_str).unwrap_or(""),
        status = status,
        exit_code = exit_code,
        job_dir = job_dir.display(),
        manifest_name = manifest.name,
        version = manifest.version,
        manifest_version = manifest.manifest_version,
        transport = manifest.transport.as_str(),
        entrypoint = manifest.entrypoint,
        capabilities = list(&capabilities),
        tools = list(&manifest.provides_tools),
        hooks = list(&manifest.provides_hooks),
        requires_env = list(&manifest.requires_env),
        optional_env = list(&manifest.optional_env),
        platforms = list(&manifest.platforms),
        tested = tested,
        installable = installable,
        checks_md = checks_md,
        subdir_suffix = if subdir.is_empty() {
            String::new()
        } else {
            format!("#{subdir}")
        },
    )
}

fn deployment_share_route(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let explicit = request.query_param("profile").is_some();
    let (job_profile, job_dir, state) = match find_job(home, &profile, explicit, id) {
        Ok(found) => found,
        Err((status, message)) => return detail(status, message),
    };
    let Some(candidate) = state
        .get("candidate")
        .and_then(|candidate| candidate.get("dir"))
        .and_then(Value::as_str)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
    else {
        return detail(409, "No rebuilt plugin candidate is available to share");
    };
    if !candidate_dir_contained(&job_dir, &candidate) {
        return detail(
            409,
            "The rebuilt plugin candidate is missing from the deployment",
        );
    }
    let manifest = match candidate_manifest(&candidate) {
        Ok(manifest) => manifest,
        Err(message) => {
            return detail(
                409,
                format!("The rebuilt plugin candidate is invalid: {message}"),
            );
        }
    };
    let reference = read_json_file(&job_dir.join("reference.json")).unwrap_or_else(|| {
        json!({
            "name": manifest.name,
            "repo": state.get("plugin").and_then(|plugin| plugin.get("repo")).cloned().unwrap_or(Value::Null),
            "sha": state.get("plugin").and_then(|plugin| plugin.get("sha")).cloned().unwrap_or(Value::Null),
            "subdir": state.get("plugin").and_then(|plugin| plugin.get("subdir")).cloned().unwrap_or(Value::Null),
            "reference": state.get("plugin").and_then(|plugin| plugin.get("reference")).cloned().unwrap_or(Value::Null),
        })
    });
    let shares_root = job_profile.home.join("market").join("shares");
    let share_dir = shares_root.join(id);
    if !is_safe_id(id) || !share_dir.starts_with(&shares_root) {
        return detail(404, "Deployment not found");
    }
    if share_dir.exists() {
        if let Err(error) = fs::remove_dir_all(&share_dir) {
            return detail(
                500,
                format!("Could not replace previous share directory: {error}"),
            );
        }
    }
    if let Err(error) = fs::create_dir_all(&share_dir) {
        return detail(500, format!("Could not create share directory: {error}"));
    }
    let plugin_dir = share_dir.join("plugin");
    if let Err(message) = copy_tree_checked(
        &candidate,
        &plugin_dir,
        MAX_CANDIDATE_FILES,
        MAX_CANDIDATE_BYTES,
    ) {
        let _ = fs::remove_dir_all(&share_dir);
        return detail(
            500,
            format!("Could not copy plugin into share layout: {message}"),
        );
    }
    let shared_at = now_secs();
    let mut reference_doc = reference;
    if let Some(object) = reference_doc.as_object_mut() {
        object.insert("shared_at".to_owned(), json!(shared_at));
        object.insert("share_id".to_owned(), json!(id));
        object.insert(
            "rebuilt_manifest".to_owned(),
            json!({
                "name": manifest.name,
                "version": manifest.version,
                "description": manifest.description,
                "entrypoint": manifest.entrypoint,
                "manifest_version": manifest.manifest_version,
            }),
        );
    }
    if let Err(message) = write_json_file(&share_dir.join("reference.json"), &reference_doc) {
        let _ = fs::remove_dir_all(&share_dir);
        return detail(500, format!("Could not write share reference: {message}"));
    }
    let tests_doc = json!({
        "id": state.get("id").and_then(Value::as_str).unwrap_or(id),
        "status": state.get("status").cloned().unwrap_or(Value::Null),
        "tested": state.get("tested").cloned().unwrap_or(json!(false)),
        "installable": state.get("installable").cloned().unwrap_or(json!(false)),
        "exit_code": state.get("exit_code").cloned().unwrap_or(Value::Null),
        "checks": state.get("checks").cloned().unwrap_or_else(|| json!([])),
        "finished_at": state.get("finished_at").cloned().unwrap_or(Value::Null),
        "shared_at": shared_at,
    });
    if let Err(message) = write_json_file(&share_dir.join("tests.json"), &tests_doc) {
        let _ = fs::remove_dir_all(&share_dir);
        return detail(500, format!("Could not write share tests: {message}"));
    }
    let readme = build_share_readme(&state, &manifest, &reference_doc, &job_dir);
    if let Err(message) = atomic_write_text(&share_dir.join("README.md"), &readme) {
        let _ = fs::remove_dir_all(&share_dir);
        return detail(500, format!("Could not write share README: {message}"));
    }
    let readme_preview = truncate_text(&readme, 6000);
    let reference_repo = reference_doc
        .get("repo")
        .and_then(Value::as_str)
        .or_else(|| {
            state
                .get("plugin")
                .and_then(|plugin| plugin.get("repo"))
                .and_then(Value::as_str)
        })
        .unwrap_or("")
        .to_owned();
    let share = json!({
        "path": share_dir.to_string_lossy(),
        "readme_preview": readme_preview,
        "reference_repo": reference_repo,
        "shared_at": shared_at,
    });
    let state = match update_state(&job_dir, |value| {
        value["share"] = share.clone();
    }) {
        Ok(state) => state,
        Err(message) => {
            return detail(
                500,
                format!("Share layout was written but the deployment state could not be saved: {message}"),
            );
        }
    };
    Response::json(
        200,
        &json!({
            "ok": true,
            "path": share_dir.to_string_lossy(),
            "readme_preview": readme_preview,
            "reference_repo": reference_repo,
            "share": share,
            "deployment": state,
        }),
    )
}

fn kill_process(pid: u32) {
    #[cfg(windows)]
    {
        let mut command = crate::util::hidden_command("taskkill");
        command
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = command.status();
    }
    #[cfg(not(windows))]
    {
        let mut command = crate::util::hidden_command("kill");
        command
            .args(["-TERM", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let _ = command.status();
    }
}

fn deployment_cancel_route(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return response,
    };
    let explicit = request.query_param("profile").is_some();
    let (_, job_dir, state) = match find_job(home, &profile, explicit, id) {
        Ok(found) => found,
        Err((status, message)) => return detail(status, message),
    };
    let status = state.get("status").and_then(Value::as_str).unwrap_or("");
    if status != "running" {
        return detail(409, format!("Deployment is not running (status: {status})"));
    }
    let pid = RUNNING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(id)
        .copied()
        .or_else(|| {
            state
                .get("pid")
                .and_then(Value::as_u64)
                .map(|pid| pid as u32)
        });
    if let Some(pid) = pid {
        kill_process(pid);
    }
    let state = match update_state(&job_dir, |value| {
        value["cancel_requested"] = json!(true);
    }) {
        Ok(state) => state,
        Err(message) => return detail(500, message),
    };
    Response::json(
        200,
        &json!({
            "ok": true,
            "cancelling": true,
            "pid": pid,
            "deployment": state,
        }),
    )
}
