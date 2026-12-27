//! System/portal/linear diagnostics, plugin descriptors, desktop-plugin bridge,
//! gateway-connections registry and delegation routing.

use crate::home::ProfileHome;
use crate::machines::probe_ssh_machine;
use crate::plugins::{discover_plugins, PluginDiscoveryRoot, PluginLifecycle, PluginScope};
use crate::web_common::{
    config_file, config_set, detail, json_body, profile_for, random_hex, read_json_file,
    redact_key, require_method, root_of, write_json_file,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if path == "/api/system/stats" {
        return Some(stats(request));
    }
    if path == "/api/hermex/backend/status"
        || path == "/api/hermex/notices"
        || path == "/api/hermex/announcements"
    {
        return Some(with_profile(home, request, |profile| {
            hermex_backend(request, profile)
        }));
    }
    if path == "/api/portal" {
        return Some(with_profile(home, request, |profile| {
            portal(request, profile)
        }));
    }
    if path == "/api/linear/issue" {
        return Some(with_profile(home, request, |profile| {
            linear_issue(request, profile)
        }));
    }
    if path.starts_with("/api/plugins/") {
        return Some(with_profile(home, request, |profile| {
            plugin_route(request, profile, &path["/api/plugins/".len()..])
        }));
    }
    if path == "/api/desktop-plugins" || path.starts_with("/api/desktop-plugins/") {
        return Some(desktop_plugins(
            request,
            home,
            &path["/api/desktop-plugins".len()..],
        ));
    }
    if path == "/api/gateway-connections" || path.starts_with("/api/gateway-connections/") {
        return Some(gateway_connections(
            request,
            home,
            &path["/api/gateway-connections".len()..],
        ));
    }
    if path == "/api/delegation/routing" || path.starts_with("/api/delegation/") {
        return Some(with_profile(home, request, |profile| {
            delegation(request, profile, &path["/api/delegation".len()..])
        }));
    }
    None
}

fn with_profile(
    home: &ProfileHome,
    request: &Request,
    run: impl FnOnce(&ProfileHome) -> Response,
) -> Response {
    match profile_for(home, request) {
        Ok(profile) => run(&profile),
        Err(response) => response,
    }
}

// ── Hermex backend (notices/announcements/status) ──────────────────────
//
// Official Hermes/Nous notice + update feeds are not used by Hermex. A future
// Hermex service is addressed by its own base URL and Hermex bearer token
// (`HERMEX_BACKEND_URL` / `HERMEX_BACKEND_TOKEN`, or config `hermex.backend` and
// `<home>/hermex-backend-auth.json`). Unconfigured means disabled, never a
// fallback to official endpoints.

fn hermex_backend_base(home: &ProfileHome) -> String {
    let env = std::env::var("HERMEX_BACKEND_URL").unwrap_or_default();
    let configured = config_file(home);
    let from_config = configured
        .get("hermex")
        .and_then(|value| value.get("backend"))
        .and_then(|value| value.get("base_url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let base = if env.trim().is_empty() { from_config } else { &env };
    base.trim().trim_end_matches('/').to_owned()
}

fn hermex_backend_token(home: &ProfileHome) -> Option<String> {
    if let Ok(token) = std::env::var("HERMEX_BACKEND_TOKEN") {
        let token = token.trim().to_owned();
        if !token.is_empty() {
            return Some(token);
        }
    }
    let doc = read_json_file(&home.home.join("hermex-backend-auth.json"))?;
    let token = doc.get("access_token").and_then(Value::as_str)?.trim();
    (!token.is_empty()).then(|| token.to_owned())
}

fn hermex_backend(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let base = hermex_backend_base(home);
    let token = hermex_backend_token(home);
    let configured = !base.is_empty() && token.is_some();
    if request.path == "/api/hermex/backend/status" {
        return Response::json(
            200,
            &json!({
                "backend": "hermex",
                "configured": configured,
                "base_url": base,
                "auth_configured": token.is_some(),
                "auth_scheme": "hermex_bearer",
                "official_hermes_pulls": "disabled",
                "notices_source": if configured { "hermex_backend" } else { "disabled" },
                "announcements_source": if configured { "hermex_backend" } else { "disabled" },
                "updates_source": "hermex_releases",
            }),
        );
    }
    if !configured {
        let reason = if base.is_empty() {
            "Hermex backend not configured; official Hermes/Nous notice feeds are disabled."
        } else {
            "Hermex backend token not configured; official Hermes/Nous notice feeds are disabled."
        };
        return Response::json(
            200,
            &json!({
                "notices": [],
                "enabled": false,
                "source": "disabled",
                "reason": reason,
            }),
        );
    }
    let token = token.unwrap_or_default();
    let suffix = if request.path == "/api/hermex/announcements" {
        "/v1/announcements"
    } else {
        "/v1/notices"
    };
    let authorization = format!("Bearer {token}");
    let headers = [("Authorization", authorization.as_str())];
    match crate::web_http::request_json(
        "GET",
        &format!("{base}{suffix}"),
        &headers,
        None,
        Duration::from_secs(10),
        2 * 1024 * 1024,
    ) {
        Ok(result) if result.is_success() => match result.json() {
            Ok(value) => Response::json(200, &value),
            Err(error) => detail(502, format!("Hermex backend returned invalid JSON: {error}")),
        },
        Ok(result) => detail(
            502,
            format!("Hermex backend answered HTTP {}.", result.status),
        ),
        Err(error) => detail(502, format!("Could not reach Hermex backend: {error}")),
    }
}

// ── diagnostics ────────────────────────────────────────────────────────

fn proc_value(path: &str, key: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(key) {
            let digits: String = rest.chars().filter(|c| c.is_ascii_digit()).collect();
            return digits.parse().ok();
        }
    }
    None
}

fn stats(request: &Request) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let mut info = Map::new();
    info.insert("system".to_owned(), json!(std::env::consts::OS));
    info.insert("release".to_owned(), json!(""));
    info.insert("version".to_owned(), json!(""));
    info.insert("platform".to_owned(), json!(std::env::consts::OS));
    info.insert("arch".to_owned(), json!(std::env::consts::ARCH));
    info.insert(
        "hostname".to_owned(),
        json!(std::env::var("HOSTNAME")
            .or_else(
                |_| fs::read_to_string("/proc/sys/kernel/hostname").map(|s| s.trim().to_owned())
            )
            .unwrap_or_default()),
    );
    info.insert("python_version".to_owned(), json!("rust"));
    info.insert("python_impl".to_owned(), json!("rust"));
    info.insert(
        "hermes_version".to_owned(),
        json!(env!("CARGO_PKG_VERSION")),
    );
    info.insert(
        "cpu_count".to_owned(),
        json!(std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)),
    );
    #[cfg(target_os = "linux")]
    {
        if let Some(load) = fs::read_to_string("/proc/loadavg").ok().and_then(|text| {
            let values: Vec<f64> = text
                .split_whitespace()
                .take(3)
                .filter_map(|part| part.parse().ok())
                .collect();
            (values.len() == 3).then_some(values)
        }) {
            info.insert("load_avg".to_owned(), json!(load));
        }
        if let (Some(total), Some(available)) = (
            proc_value("/proc/meminfo", "MemTotal:").map(|kb| kb * 1024),
            proc_value("/proc/meminfo", "MemAvailable:").map(|kb| kb * 1024),
        ) {
            let used = total.saturating_sub(available);
            let percent = if total > 0 {
                used as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            info.insert(
                "memory".to_owned(),
                json!({"total": total, "available": available, "used": used, "percent": percent}),
            );
        }
        if let Some(uptime) = fs::read_to_string("/proc/uptime").ok().and_then(|text| {
            text.split_whitespace()
                .next()
                .and_then(|v| v.parse::<f64>().ok())
        }) {
            info.insert("uptime_seconds".to_owned(), json!(uptime as u64));
        }
        let pid = std::process::id();
        let rss_pages = fs::read_to_string(format!("/proc/{pid}/statm"))
            .ok()
            .and_then(|text| text.split_whitespace().nth(1).and_then(|v| v.parse().ok()))
            .unwrap_or(0);
        let page_size = 4096u64;
        let create_time = fs::metadata(format!("/proc/{pid}"))
            .ok()
            .and_then(|meta| meta.created().ok())
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let threads = fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|text| {
                text.lines().find_map(|line| {
                    line.strip_prefix("Threads:")
                        .and_then(|rest| rest.trim().parse::<u64>().ok())
                })
            })
            .unwrap_or(1);
        info.insert(
            "process".to_owned(),
            json!({"pid": pid, "rss": rss_pages * page_size, "create_time": create_time, "num_threads": threads}),
        );
    }
    info.insert("cpu_percent".to_owned(), json!(0.0));
    info.insert("psutil".to_owned(), json!(false));
    Response::json(200, &Value::Object(info))
}

fn portal(request: &Request, _home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    // Hermex Router is the local placeholder; no local Nous Portal endpoint is called or reported.
    Response::json(
        200,
        &json!({
            "logged_in": false,
            "portal_url": null,
            "inference_url": null,
            "provider": "hermex-router",
            "free_tier": false,
            "account_tier": null,
            "subscription_url": null,
            "coming_soon": true,
            "router_name": "Hermex Router",
            "note": "Hermex Router is coming soon. Local Nous Portal support has been removed; connect to a remote Hermes instance for Nous Portal.",
            "features": [],
        }),
    )
}

fn linear_issue(request: &Request, _home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let workspace = request.query_param("workspace").unwrap_or("").trim();
    let identifier = request.query_param("identifier").unwrap_or("").trim();
    let valid_workspace = !workspace.is_empty()
        && workspace
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    let valid_identifier = !identifier.is_empty()
        && identifier
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && identifier.chars().any(|c| c.is_ascii_digit());
    if !valid_workspace || !valid_identifier {
        return detail(400, "Invalid Linear issue reference.");
    }
    let connected = std::env::var("LINEAR_API_KEY").is_ok_and(|key| !key.trim().is_empty());
    if !connected {
        return detail(404, "Linear is not connected.");
    }
    detail(502, "Linear cannot answer right now.")
}

// ── plugins ────────────────────────────────────────────────────────────

fn plugin_route(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let parts: Vec<&str> = rest.split('/').collect();
    let name = parts.first().copied().unwrap_or("");
    if name.is_empty() {
        return detail(404, "Plugin not found");
    }
    match parts.get(1).copied() {
        Some("status") => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let state = plugin_state(home, name);
            Response::json(200, &json!({"name": name, "state": state}))
        }
        None => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let lifecycle = PluginLifecycle::open(&home.home).ok();
            let entries = lifecycle
                .as_ref()
                .and_then(|lifecycle| lifecycle.list().ok())
                .unwrap_or_default();
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.key == name || entry.name == name)
            {
                let status = match entry.status {
                    crate::plugins::PluginLifecycleStatus::Enabled => "enabled",
                    crate::plugins::PluginLifecycleStatus::Disabled => "disabled",
                    crate::plugins::PluginLifecycleStatus::Inactive => "inactive",
                };
                return Response::json(
                    200,
                    &json!({"key": entry.key, "name": entry.name, "version": entry.version, "status": status}),
                );
            }
            let report = discover_plugins(&[PluginDiscoveryRoot::new(
                PluginScope::User,
                home.home.join("plugins"),
            )]);
            if let Some(plugin) = report
                .plugins
                .iter()
                .find(|plugin| plugin.key == name || plugin.manifest.name == name)
            {
                return Response::json(
                    200,
                    &json!({
                        "key": plugin.key,
                        "name": plugin.manifest.name,
                        "version": plugin.manifest.version,
                        "description": plugin.manifest.description,
                        "status": "not enabled",
                        "source": plugin.scope.as_str(),
                    }),
                );
            }
            detail(404, format!("Plugin not found: {name}"))
        }
        Some(_) => detail(404, "Plugin route not found"),
    }
}

fn plugin_state(home: &ProfileHome, name: &str) -> &'static str {
    let Ok(lifecycle) = PluginLifecycle::open(&home.home) else {
        return "unknown";
    };
    if let Ok(entries) = lifecycle.list() {
        if let Some(entry) = entries
            .iter()
            .find(|entry| entry.key == name || entry.name == name)
        {
            return match entry.status {
                crate::plugins::PluginLifecycleStatus::Enabled => "enabled",
                crate::plugins::PluginLifecycleStatus::Disabled => "disabled",
                crate::plugins::PluginLifecycleStatus::Inactive => "inactive",
            };
        }
    }
    let report = discover_plugins(&[PluginDiscoveryRoot::new(
        PluginScope::User,
        home.home.join("plugins"),
    )]);
    if report
        .plugins
        .iter()
        .any(|plugin| plugin.key == name || plugin.manifest.name == name)
    {
        "not enabled"
    } else {
        "not installed"
    }
}

// ── desktop plugins ────────────────────────────────────────────────────

fn desktop_plugins_root(home: &ProfileHome) -> PathBuf {
    root_of(home).root.join("desktop-plugins")
}

fn is_contained_relative(relative: &Path) -> bool {
    !relative.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

fn desktop_plugins(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    let root = desktop_plugins_root(home);
    match rest {
        "/root" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &json!({"root": root.to_string_lossy()}))
        }
        "/reconcile" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            reconcile_desktop_plugins(&root)
        }
        "/adopt" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let name = body
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let profile = body
                .get("profile")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if name.is_empty() || profile.is_empty() {
                return detail(400, "name and profile are required");
            }
            detail(
                404,
                format!("Desktop half not found for package {name} in profile {profile}"),
            )
        }
        "/list" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let raw = request.query_param("path").unwrap_or("");
            let target = Path::new(raw);
            if !is_contained_relative(target) || target.components().count() > 1 {
                return detail(404, "Not a desktop plugin folder");
            }
            let dir = if raw.is_empty() {
                root
            } else {
                root.join(target)
            };
            let Ok(entries) = fs::read_dir(&dir) else {
                return detail(404, "Not a desktop plugin folder");
            };
            let mut rows: Vec<(String, Value)> = entries
                .filter_map(Result::ok)
                .map(|entry| {
                    let name = entry.file_name().to_string_lossy().to_string();
                    let path = dir.join(&name);
                    let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
                    (name.clone(), json!({"name": name, "path": path.to_string_lossy(), "isDirectory": is_dir}))
                })
                .collect();
            rows.sort_by(|a, b| a.0.cmp(&b.0));
            Response::json(
                200,
                &json!({"entries": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>()}),
            )
        }
        "/read" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            let raw = request.query_param("path").unwrap_or("");
            let target = Path::new(raw);
            if !is_contained_relative(target) {
                return detail(404, "Not a desktop plugin path");
            }
            let components: Vec<Component<'_>> = target.components().collect();
            if components.len() != 2 {
                return detail(404, "Not a desktop plugin path");
            }
            let dir_name = components[0].as_os_str().to_string_lossy().to_string();
            let file_name = components[1].as_os_str().to_string_lossy().to_string();
            if !matches!(
                file_name.as_str(),
                "plugin.js" | ".hermes-package.json" | ".hermes-install-origin.json"
            ) {
                return detail(404, "Not a desktop plugin file");
            }
            let path = root.join(&dir_name).join(&file_name);
            let Ok(meta) = fs::symlink_metadata(&path) else {
                return detail(404, "Not a desktop plugin file");
            };
            if !meta.file_type().is_file() {
                return detail(404, "Not a desktop plugin file");
            }
            if meta.len() > 16 * 1024 * 1024 {
                return detail(413, "Plugin source exceeds 16 MiB");
            }
            let Ok(bytes) = fs::read(&path) else {
                return detail(404, "Not a desktop plugin file");
            };
            let text = String::from_utf8_lossy(&bytes);
            Response::json(
                200,
                &json!({
                    "byteSize": meta.len(),
                    "path": path.to_string_lossy(),
                    "text": text,
                    "truncated": false,
                }),
            )
        }
        _ => detail(404, "Not a desktop plugin path"),
    }
}

fn reconcile_desktop_plugins(root: &Path) -> Response {
    let mut touched: Vec<Value> = Vec::new();
    let mut refused: Vec<Value> = Vec::new();
    if let Err(error) = fs::create_dir_all(root) {
        return detail(500, error.to_string());
    }
    let Ok(entries) = fs::read_dir(root) else {
        return detail(500, "Unable to read the desktop plugin directory.");
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            fs::symlink_metadata(entry.path())
                .map(|meta| meta.file_type().is_dir() && !meta.file_type().is_symlink())
                .unwrap_or(false)
        })
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    for name in names {
        if !is_contained_relative(Path::new(&name)) {
            refused.push(json!({"name": name, "reason": "invalid plugin folder name"}));
            continue;
        }
        let dir = root.join(&name);
        let manifest = dir.join(".hermes-package.json");
        let plugin = dir.join("plugin.js");
        if !plugin.is_file() {
            refused.push(json!({
                "name": name,
                "path": dir.to_string_lossy(),
                "reason": "missing plugin.js",
            }));
            continue;
        }
        let manifest_value = fs::read_to_string(&manifest)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        match manifest_value {
            Some(value) if value.is_object() => {
                touched.push(json!({
                    "name": name,
                    "path": dir.to_string_lossy(),
                    "package": value,
                }));
            }
            Some(_) => refused.push(json!({
                "name": name,
                "path": dir.to_string_lossy(),
                "reason": ".hermes-package.json must be an object",
            })),
            None => refused.push(json!({
                "name": name,
                "path": dir.to_string_lossy(),
                "reason": "missing or invalid .hermes-package.json",
            })),
        }
    }
    Response::json(200, &json!({"touched": touched, "refused": refused}))
}

// ── gateway connections ────────────────────────────────────────────────

const CONNECTIONS_FILE: &str = "gateway-connections.json";

fn normalize_registry(raw: Value) -> Map<String, Value> {
    let parsed = raw.as_object().cloned().unwrap_or_default();
    let prior = parsed
        .get("quarantined")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut connections: Vec<Value> = parsed
        .get("connections")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|entry| entry.is_object())
        .collect();
    if !connections
        .iter()
        .any(|entry| entry.get("kind").and_then(Value::as_str) == Some("local"))
    {
        connections.insert(
            0,
            json!({"id": "local", "kind": "local", "label": "This device"}),
        );
    }
    let ids: Vec<String> = connections
        .iter()
        .filter_map(|entry| entry.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let primary = parsed
        .get("primary")
        .and_then(Value::as_str)
        .filter(|id| ids.iter().any(|known| known == id))
        .unwrap_or("local")
        .to_owned();
    let last_used = parsed
        .get("lastUsed")
        .and_then(Value::as_str)
        .filter(|id| ids.iter().any(|known| known == id))
        .unwrap_or(&primary)
        .to_owned();
    let launch_mode = if parsed.get("launchMode").and_then(Value::as_str) == Some("last-used") {
        "last-used"
    } else {
        "primary"
    };
    let mut out = Map::new();
    out.insert("version".to_owned(), json!(2));
    out.insert("primary".to_owned(), json!(primary));
    out.insert("launchMode".to_owned(), json!(launch_mode));
    out.insert("lastUsed".to_owned(), json!(last_used));
    out.insert("connections".to_owned(), Value::Array(connections));
    if !prior.is_empty() {
        out.insert("quarantined".to_owned(), Value::Array(prior));
    }
    out
}

fn read_registry(home: &ProfileHome) -> Map<String, Value> {
    let path = root_of(home).root.join(CONNECTIONS_FILE);
    let raw = read_json_file(&path).unwrap_or_else(|| json!({}));
    normalize_registry(raw)
}

fn write_registry(home: &ProfileHome, registry: &Map<String, Value>) -> Result<(), String> {
    let path = root_of(home).root.join(CONNECTIONS_FILE);
    write_json_file(&path, &Value::Object(registry.clone()))
}

fn public_connection(entry: &Value) -> Value {
    let mut row = entry.as_object().cloned().unwrap_or_default();
    let token = row.remove("token");
    let headers = row.remove("headers");
    row.remove("ownerTokens");
    let plain_token = match &token {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Object(map)) => {
            if map.get("encoding").and_then(Value::as_str) == Some("safeStorage") {
                String::new()
            } else {
                map.get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            }
        }
        _ => String::new(),
    };
    let token_set = !plain_token.is_empty()
        || token
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|map| map.get("encoding"))
            .and_then(Value::as_str)
            == Some("safeStorage");
    let header_names: Vec<String> = headers
        .as_ref()
        .and_then(Value::as_object)
        .map(|map| map.keys().cloned().collect())
        .unwrap_or_default();
    row.insert("tokenSet".to_owned(), json!(token_set));
    row.insert(
        "tokenPreview".to_owned(),
        if plain_token.is_empty() {
            Value::Null
        } else {
            json!(redact_key(&plain_token))
        },
    );
    row.insert("headerNames".to_owned(), json!(header_names));
    Value::Object(row)
}

fn public_registry(registry: &Map<String, Value>) -> Value {
    let connections: Vec<Value> = registry
        .get("connections")
        .and_then(Value::as_array)
        .map(|entries| entries.iter().map(public_connection).collect())
        .unwrap_or_default();
    let quarantined: Vec<Value> = registry
        .get("quarantined")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let item = item.as_object()?;
                    Some(json!({
                        "reason": item.get("reason").and_then(Value::as_str).unwrap_or("unknown"),
                        "label": item.get("entry").and_then(|entry| entry.get("label")).and_then(Value::as_str).unwrap_or(""),
                    }))
                })
                .collect()
        })
        .unwrap_or_default();
    json!({
        "version": registry.get("version").cloned().unwrap_or_else(|| json!(2)),
        "primary": registry.get("primary").cloned().unwrap_or_else(|| json!("local")),
        "launchMode": registry.get("launchMode").cloned().unwrap_or_else(|| json!("primary")),
        "lastUsed": registry.get("lastUsed").cloned().unwrap_or_else(|| json!("local")),
        "secureTokenStorage": true,
        "connections": connections,
        "quarantined": quarantined,
    })
}

fn answer(registry: &Map<String, Value>, connection: Option<Value>) -> Value {
    let mut out = Map::new();
    out.insert("ok".to_owned(), json!(true));
    if let Some(connection) = connection {
        out.insert("connection".to_owned(), connection);
    }
    out.insert("registry".to_owned(), public_registry(registry));
    Value::Object(out)
}

fn gateway_connections(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    match rest {
        "" => match request.method.as_str() {
            "GET" | "HEAD" => {
                let registry = read_registry(home);
                Response::json(200, &public_registry(&registry))
            }
            "POST" => {
                let body = match json_body(request) {
                    Ok(body) => body,
                    Err(response) => return response,
                };
                let Some(payload) = body.as_object() else {
                    return detail(400, "A connection save needs a JSON object.");
                };
                let mut registry = read_registry(home);
                let existing_idx = payload.get("id").and_then(Value::as_str).and_then(|id| {
                    registry
                        .get("connections")
                        .and_then(Value::as_array)
                        .and_then(|entries| {
                            entries.iter().position(|entry| {
                                entry.get("id").and_then(Value::as_str) == Some(id)
                            })
                        })
                });
                if existing_idx == Some(0) {
                    return detail(400, "The local connection cannot be edited.");
                }
                let label = payload
                    .get("label")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if label.is_empty() {
                    return detail(
                        400,
                        "Every connection needs a name. Give this instance a device name (e.g. \"Homelab\", \"Work laptop\").",
                    );
                }
                let connections = registry
                    .get("connections")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if connections.iter().enumerate().any(|(idx, entry)| {
                    Some(idx) != existing_idx
                        && entry
                            .get("label")
                            .and_then(Value::as_str)
                            .is_some_and(|existing| existing.eq_ignore_ascii_case(&label))
                }) {
                    return detail(400, format!("A connection named \"{label}\" already exists. Connection names must be unique."));
                }
                let kind = payload
                    .get("kind")
                    .and_then(Value::as_str)
                    .unwrap_or("remote");
                if !matches!(kind, "remote" | "cloud" | "ssh") {
                    return detail(400, "Connection kind must be remote, cloud or ssh.");
                }
                let id = payload
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .filter(|id| !id.is_empty())
                    .unwrap_or_else(|| format!("conn-{}", random_hex(6)));
                let existing = existing_idx.and_then(|idx| connections.get(idx).cloned());
                let mut entry = Map::new();
                entry.insert("id".to_owned(), json!(id));
                entry.insert("kind".to_owned(), json!(kind));
                entry.insert("label".to_owned(), json!(label));
                for key in [
                    "url",
                    "name",
                    "org",
                    "host",
                    "user",
                    "remoteProfile",
                    "remoteHermesPath",
                ] {
                    if let Some(value) = payload
                        .get(key)
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                    {
                        entry.insert(key.to_owned(), json!(value));
                    }
                }
                if kind == "remote" || kind == "cloud" {
                    if entry.get("url").is_none() {
                        return detail(400, "Remote gateway URL is required.");
                    }
                    let auth_mode =
                        if payload.get("authMode").and_then(Value::as_str) == Some("oauth") {
                            "oauth"
                        } else {
                            "token"
                        };
                    entry.insert("authMode".to_owned(), json!(auth_mode));
                    let incoming = payload
                        .get("token")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if !incoming.is_empty() {
                        entry.insert("token".to_owned(), json!(incoming));
                    } else if let Some(token) = existing.as_ref().and_then(|row| row.get("token")) {
                        entry.insert("token".to_owned(), token.clone());
                    } else if kind == "remote" && auth_mode != "oauth" {
                        return detail(400, "Remote gateway session token is required.");
                    }
                }
                if kind == "ssh" && entry.get("host").is_none() {
                    return detail(400, "SSH connections need a host.");
                }
                let mut updated = connections.clone();
                match existing_idx {
                    Some(idx) => updated[idx] = Value::Object(entry.clone()),
                    None => updated.push(Value::Object(entry.clone())),
                }
                registry.insert("connections".to_owned(), Value::Array(updated));
                if let Err(error) = write_registry(home, &registry) {
                    return detail(
                        503,
                        format!("gateway connections store is unreadable: {error}"),
                    );
                }
                Response::json(
                    200,
                    &answer(&registry, Some(public_connection(&Value::Object(entry)))),
                )
            }
            _ => detail(405, "Method Not Allowed"),
        },
        "/launch-mode" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let mode = body.get("mode").and_then(Value::as_str).unwrap_or("");
            if !matches!(mode, "primary" | "last-used") {
                return detail(400, "launch mode must be 'primary' or 'last-used'");
            }
            let mut registry = read_registry(home);
            registry.insert("launchMode".to_owned(), json!(mode));
            if let Err(error) = write_registry(home, &registry) {
                return detail(503, error);
            }
            Response::json(200, &answer(&registry, None))
        }
        "/last-used" => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let id = body.get("id").and_then(Value::as_str).unwrap_or("");
            let mut registry = read_registry(home);
            let exists = registry
                .get("connections")
                .and_then(Value::as_array)
                .is_some_and(|entries| {
                    entries
                        .iter()
                        .any(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
                });
            if !exists {
                return detail(404, format!("No connection with id \"{id}\"."));
            }
            registry.insert("lastUsed".to_owned(), json!(id));
            if let Err(error) = write_registry(home, &registry) {
                return detail(503, error);
            }
            Response::json(200, &answer(&registry, None))
        }
        _ => {
            let tail = rest.trim_start_matches('/');
            let parts: Vec<&str> = tail.split('/').collect();
            let id = parts.first().copied().unwrap_or("");
            match parts.get(1).copied() {
                None => {
                    if let Err(response) = require_method(request, &["DELETE"]) {
                        return response;
                    }
                    let mut registry = read_registry(home);
                    let Some(connections) = registry
                        .get_mut("connections")
                        .and_then(Value::as_array_mut)
                    else {
                        return detail(404, format!("No connection with id \"{id}\"."));
                    };
                    let before = connections.len();
                    connections.retain(|entry| entry.get("id").and_then(Value::as_str) != Some(id));
                    if connections.len() == before {
                        return detail(404, format!("No connection with id \"{id}\"."));
                    }
                    if let Err(error) = write_registry(home, &registry) {
                        return detail(503, error);
                    }
                    Response::json(200, &answer(&registry, None))
                }
                Some("primary") => {
                    if let Err(response) = require_method(request, &["POST"]) {
                        return response;
                    }
                    let mut registry = read_registry(home);
                    let exists = registry
                        .get("connections")
                        .and_then(Value::as_array)
                        .is_some_and(|entries| {
                            entries
                                .iter()
                                .any(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
                        });
                    if !exists {
                        return detail(404, format!("No connection with id \"{id}\"."));
                    }
                    registry.insert("primary".to_owned(), json!(id));
                    if let Err(error) = write_registry(home, &registry) {
                        return detail(503, error);
                    }
                    Response::json(200, &answer(&registry, None))
                }
                Some("oauth") => {
                    gateway_connection_oauth(request, home, &id, parts.get(2).copied())
                }
                Some("test") => gateway_connection_test(request, home, &id),
                Some(_) => detail(404, "not found"),
            }
        }
    }
}

fn plain_connection_token(entry: &Value) -> String {
    match entry.get("token") {
        Some(Value::String(value)) => value.clone(),
        Some(Value::Object(map)) => map
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    }
}

fn gateway_connection_test(request: &Request, home: &ProfileHome, id: &str) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let registry = read_registry(home);
    let entry = registry
        .get("connections")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        })
        .cloned();
    let Some(entry) = entry else {
        return detail(404, format!("No connection with id \"{id}\"."));
    };
    let kind = entry
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("remote");
    match kind {
        "local" => Response::json(
            200,
            &json!({
                "ok": true,
                "reachable": true,
                "baseUrl": Value::Null,
                "version": env!("CARGO_PKG_VERSION"),
            }),
        ),
        "ssh" => {
            let probe = probe_ssh_machine(&entry, 8);
            let value = probe.value;
            if value.get("ok").and_then(Value::as_bool) != Some(true) {
                let message = value
                    .get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("SSH probe failed")
                    .to_owned();
                let error_kind = value
                    .get("error_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                return Response::json(
                    502,
                    &json!({"detail": {"message": message, "kind": error_kind}}),
                );
            }
            if value.get("gateway_online").and_then(Value::as_bool) != Some(true) {
                let state = value
                    .get("gateway_state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned();
                return Response::json(
                    502,
                    &json!({
                        "detail": {
                            "message": format!(
                                "SSH host is reachable, but the gateway is offline (state: {state})."
                            ),
                            "kind": "gateway-offline",
                        }
                    }),
                );
            }
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "reachable": true,
                    "baseUrl": value["target"].as_str().unwrap_or(""),
                    "version": Value::Null,
                    "hostname": value.get("hostname").cloned().unwrap_or(Value::Null),
                    "gatewayOnline": true,
                    "gatewayState": value.get("gateway_state").cloned().unwrap_or(Value::Null),
                    "gatewayHealthUrl": value.get("gateway_health_url").cloned().unwrap_or(Value::Null),
                }),
            )
        }
        _ => {
            let base_url = entry
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .trim_end_matches('/')
                .to_owned();
            if base_url.is_empty() {
                return detail(400, "This connection has no gateway address.");
            }
            let auth_mode = entry
                .get("authMode")
                .and_then(Value::as_str)
                .unwrap_or("token");
            let mut headers: Vec<(String, String)> = Vec::new();
            if let Some(extra) = entry.get("headers").and_then(Value::as_object) {
                for (name, value) in extra {
                    if let Some(value) = value.as_str() {
                        headers.push((name.clone(), value.to_owned()));
                    }
                }
            }
            if auth_mode == "oauth" {
                let token = entry
                    .get("accessToken")
                    .or_else(|| entry.get("oauthAccessToken"))
                    .or_else(|| entry.pointer("/tokens/accessToken"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if token.is_empty() {
                    return detail(
                        400,
                        "This connection is not signed in. Sign in to it first.",
                    );
                }
                headers.push(("Authorization".into(), format!("Bearer {token}")));
            } else {
                let token = plain_connection_token(&entry);
                if token.trim().is_empty() {
                    return detail(
                        400,
                        "This connection has no saved session token. Edit the connection and paste one.",
                    );
                }
                headers.push(("X-Hermes-Session-Token".into(), token));
            }
            let header_refs: Vec<(&str, &str)> = headers
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            let url = format!("{base_url}/api/status");
            let response = match crate::web_http::request_json(
                "GET",
                &url,
                &header_refs,
                None,
                Duration::from_secs(8),
                1_048_576,
            ) {
                Ok(response) => response,
                Err(error) => {
                    return detail(502, format!("Could not reach the gateway: {error}"));
                }
            };
            if response.status == 401 || response.status == 403 {
                return detail(
                    502,
                    format!(
                        "The gateway refused the saved credential (HTTP {}).",
                        response.status
                    ),
                );
            }
            if response.status >= 400 {
                return detail(
                    502,
                    format!("The gateway answered HTTP {}.", response.status),
                );
            }
            let body = response.json().unwrap_or_else(|_| json!({}));
            let version = body
                .get("version")
                .or_else(|| body.get("displayVersion"))
                .cloned()
                .unwrap_or(Value::Null);
            Response::json(
                200,
                &json!({
                    "ok": true,
                    "reachable": true,
                    "baseUrl": base_url,
                    "version": version,
                    "gatewayRunning": body.get("gateway_running").cloned().unwrap_or(Value::Null),
                    "gatewayState": body.get("gateway_state").cloned().unwrap_or(Value::Null),
                }),
            )
        }
    }
}

// ── delegation ─────────────────────────────────────────────────────────

fn gateway_connection_oauth(
    request: &Request,
    home: &ProfileHome,
    id: &str,
    action: Option<&str>,
) -> Response {
    let registry = read_registry(home);
    let entry = registry
        .get("connections")
        .and_then(Value::as_array)
        .and_then(|entries| {
            entries
                .iter()
                .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
        })
        .cloned();
    let Some(entry) = entry else {
        return detail(404, format!("No connection with id \"{id}\"."));
    };
    match action {
        None => match request.method.as_str() {
            "GET" | "HEAD" => {
                let pending = entry
                    .get("pendingAttemptIds")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let completed = entry
                    .get("completedAttemptIds")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                Response::json(
                    200,
                    &json!({
                        "signedIn": entry.get("signedIn").and_then(Value::as_bool).unwrap_or(false),
                        "pending": !pending.is_empty(),
                        "pendingAttemptIds": pending,
                        "completedAttemptIds": completed,
                        "connectionId": id,
                    }),
                )
            }
            "DELETE" => {
                let mut registry = read_registry(home);
                if let Some(entries) = registry
                    .get_mut("connections")
                    .and_then(Value::as_array_mut)
                {
                    if let Some(entry) = entries
                        .iter_mut()
                        .find(|entry| entry.get("id").and_then(Value::as_str) == Some(id))
                    {
                        if let Some(object) = entry.as_object_mut() {
                            object.insert("signedIn".to_owned(), json!(false));
                            object.insert("pendingAttemptIds".to_owned(), json!([]));
                            object.insert("completedAttemptIds".to_owned(), json!([]));
                        }
                    }
                }
                if let Err(error) = write_registry(home, &registry) {
                    return detail(503, error);
                }
                Response::json(
                    200,
                    &json!({"ok": true, "signedIn": false, "connectionId": id}),
                )
            }
            _ => detail(405, "Method Not Allowed"),
        },
        Some("start") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(
                503,
                "Gateway connection OAuth requires the remote gateway's OAuth handshake, which this build does not implement.",
            )
        }
        Some("complete") => {
            if let Err(response) = require_method(request, &["POST"]) {
                return response;
            }
            detail(
                503,
                "Gateway connection OAuth completion requires the remote gateway's OAuth handshake, which this build does not implement.",
            )
        }
        Some(_) => detail(404, "not found"),
    }
}

fn routing_payload(home: &ProfileHome) -> Value {
    let cfg = config_file(home);
    let delegation = cfg.get("delegation").cloned().unwrap_or_else(|| json!({}));
    let configured = delegation
        .get("backend")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("default");
    let blocks = delegation
        .get("backends")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let model_map = blocks
        .get("model_map")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let profile_routes = blocks
        .get("profile_routes")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut options = model_map
        .get("options")
        .cloned()
        .unwrap_or_else(|| json!([]));
    if let Some(rows) = options.as_array_mut() {
        for row in rows {
            if let Some(key) = row.get("api_key").and_then(Value::as_str) {
                if !key.is_empty() {
                    row["api_key"] = json!(redact_key(key));
                }
            }
        }
    }
    let profiles: Vec<String> = profile_names(home);
    json!({
        "configured": configured,
        "blocked_reason": Value::Null,
        "backends": [{
            "name": "default",
            "description": "Run subagents with the core delegation tool.",
            "builtin": true,
            "available": true,
        }],
        "model_map": {
            "options": options,
            "default": model_map.get("default").cloned().filter(|v| !v.is_null()).unwrap_or(Value::Null),
        },
        "profile_routes": {
            "profiles": profile_routes.get("profiles").cloned().unwrap_or_else(|| json!([])),
            "default": profile_routes.get("default").cloned().filter(|v| !v.is_null()).unwrap_or(Value::Null),
        },
        "profiles": profiles,
    })
}

fn profile_names(home: &ProfileHome) -> Vec<String> {
    let root = root_of(home);
    let mut names = Vec::new();
    if root.root.join("profiles").is_dir() {
        if let Ok(entries) = fs::read_dir(root.root.join("profiles")) {
            for entry in entries.filter_map(Result::ok) {
                if entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                    names.push(entry.file_name().to_string_lossy().to_string());
                }
            }
        }
    }
    if !names.iter().any(|name| name == "default") {
        names.insert(0, "default".to_owned());
    }
    names.sort();
    names.dedup();
    names
}

fn delegation(request: &Request, home: &ProfileHome, rest: &str) -> Response {
    match rest {
        "/routing" => {
            if let Err(response) = require_method(request, &["GET"]) {
                return response;
            }
            Response::json(200, &routing_payload(home))
        }
        "/backend" => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let backend = body
                .get("backend")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            let backend = if backend.is_empty() {
                "default".to_owned()
            } else {
                backend
            };
            if backend != "default" {
                return detail(
                    409,
                    format!("Delegation backend '{backend}' is not available for this profile."),
                );
            }
            if let Err(error) = config_set(home, "delegation.backend", json!(backend)) {
                return detail(500, error);
            }
            Response::json(200, &json!({"ok": true, "backend": backend}))
        }
        "/backends/model_map" => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let raw_options = body
                .get("options")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut options = Vec::new();
            let mut names = Vec::new();
            for entry in raw_options {
                let Some(entry) = entry.as_object() else {
                    continue;
                };
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if name.is_empty() {
                    return detail(400, "A model route needs a name.");
                }
                if names.contains(&name) {
                    return detail(
                        400,
                        format!("Two routes are named '{name}'; route names must be unique."),
                    );
                }
                names.push(name);
                options.push(Value::Object(entry.clone()));
            }
            let default = body
                .get("default")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if let Some(default) = &default {
                if !names.contains(default) {
                    return detail(
                        400,
                        format!("Default route '{default}' is not in the list."),
                    );
                }
            }
            let mut block = Map::new();
            block.insert("options".to_owned(), Value::Array(options));
            if let Some(default) = &default {
                block.insert("default".to_owned(), json!(default));
            }
            if let Err(error) =
                config_set(home, "delegation.backends.model_map", Value::Object(block))
            {
                return detail(500, error);
            }
            Response::json(
                200,
                &json!({"ok": true, "model_map": {"options": routing_payload(home).pointer("/model_map/options").cloned().unwrap_or_else(|| json!([])), "default": default}}),
            )
        }
        "/backends/profile_routes" => {
            if let Err(response) = require_method(request, &["PUT", "POST"]) {
                return response;
            }
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let known = profile_names(home);
            let mut profiles = Vec::new();
            let mut names = Vec::new();
            for entry in body
                .get("profiles")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                let Some(entry) = entry.as_object() else {
                    continue;
                };
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if name.is_empty() {
                    return detail(400, "A profile route needs a profile name.");
                }
                if !known.contains(&name) {
                    return detail(400, format!("Profile '{name}' does not exist."));
                }
                if names.contains(&name) {
                    return detail(400, format!("Profile '{name}' is listed twice."));
                }
                names.push(name.clone());
                let mut row = Map::new();
                row.insert("name".to_owned(), json!(name));
                if let Some(description) = entry
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|v| !v.is_empty())
                {
                    row.insert("description".to_owned(), json!(description));
                }
                profiles.push(Value::Object(row));
            }
            let default = body
                .get("default")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            if let Some(default) = &default {
                if !names.contains(default) {
                    return detail(
                        400,
                        format!("Default profile '{default}' is not in the list."),
                    );
                }
            }
            let mut block = Map::new();
            block.insert("profiles".to_owned(), Value::Array(profiles.clone()));
            if let Some(default) = &default {
                block.insert("default".to_owned(), json!(default));
            }
            if let Err(error) = config_set(
                home,
                "delegation.backends.profile_routes",
                Value::Object(block),
            ) {
                return detail(500, error);
            }
            Response::json(
                200,
                &json!({"ok": true, "profile_routes": {"profiles": profiles, "default": default}}),
            )
        }
        _ => detail(404, "not found"),
    }
}
