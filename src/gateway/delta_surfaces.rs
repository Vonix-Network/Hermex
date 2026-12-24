//! RPC handlers for the v1.0.4 profile, MCP, process/status, prompt-history and bot-relay surfaces.

use super::super::*;
use super::write_private;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const PROFILE_YAML: &str = "profile.yaml";

pub(crate) fn is_delta_method(method: &str) -> bool {
    super::DELTA_METHODS.contains(&method)
}

fn fail(id: &JsonRpcId, code: i32, message: impl Into<String>) -> JsonRpcResponse {
    error_response(id.clone(), code, &message.into(), None)
}

fn fail_data(
    id: &JsonRpcId,
    code: i32,
    message: impl Into<String>,
    reason: &str,
) -> JsonRpcResponse {
    error_response(
        id.clone(),
        code,
        &message.into(),
        Some(json!({"reason": reason})),
    )
}

fn ok(id: JsonRpcId, value: Value) -> Result<JsonRpcResponse, JsonRpcResponse> {
    Ok(success_response(id, value))
}

fn gateway_root(config: &GatewayConfig) -> PathBuf {
    if config.profile_id != "default" {
        if let Some(parent) = config.profile_home.parent() {
            if parent.file_name().is_some_and(|name| name == "profiles") {
                if let Some(root) = parent.parent() {
                    return root.to_path_buf();
                }
            }
        }
    }
    config.profile_home.clone()
}

fn resolve_profile(
    config: &GatewayConfig,
    name: Option<&str>,
    id: &JsonRpcId,
) -> Result<ProfileHome, JsonRpcResponse> {
    let name = name.unwrap_or("").trim();
    if name.is_empty() {
        return Err(fail(id, 4063, "name required"));
    }
    let root = gateway_root(config);
    if name == "default" {
        return Ok(ProfileHome {
            root: root.clone(),
            home: root.clone(),
            name: "default".to_owned(),
        });
    }
    let home = crate::profile_lifecycle::profile_home(&root, name)
        .map_err(|_| fail(id, 4064, format!("profile '{name}' not found")))?;
    if !home.home.is_dir() {
        return Err(fail(id, 4064, format!("profile '{name}' not found")));
    }
    Ok(home)
}

fn read_yaml(home: &Path) -> Value {
    fs::read_to_string(home.join(PROFILE_YAML))
        .ok()
        .and_then(|raw| serde_yaml::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn write_yaml(home: &Path, value: &Value) -> std::io::Result<()> {
    let text = serde_yaml::to_string(value).unwrap_or_else(|_| "{}\n".to_owned());
    write_private(&home.join(PROFILE_YAML), text.as_bytes())
}

fn yaml_str(value: &Value, key: &str) -> String {
    value
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

fn revisions_from_yaml(value: &Value) -> BTreeMap<String, i64> {
    value
        .get("ui_meta_revisions")
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter_map(|(key, v)| v.as_i64().filter(|n| *n >= 0).map(|n| (key.clone(), n)))
                .collect()
        })
        .unwrap_or_default()
}

fn has_avatar(home: &Path) -> bool {
    ["png", "jpg", "webp"]
        .iter()
        .any(|ext| home.join("assets").join(format!("avatar.{ext}")).is_file())
}

fn skill_count(home: &Path) -> u64 {
    let entries = match fs::read_dir(home.join("skills")) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    entries
        .flatten()
        .filter(|entry| entry.path().join("SKILL.md").is_file())
        .count() as u64
}

fn config_model(home: &ProfileHome) -> (Option<String>, Option<String>) {
    let config = load_explicit_config(home);
    let default = config
        .pointer("/model/default")
        .and_then(Value::as_str)
        .or_else(|| config.get("model").and_then(Value::as_str))
        .map(str::to_owned);
    let provider = config
        .pointer("/model/provider")
        .and_then(Value::as_str)
        .or_else(|| config.get("provider").and_then(Value::as_str))
        .map(str::to_owned);
    (default, provider)
}

fn row_for_profile(
    config: &GatewayConfig,
    name: &str,
    path: String,
    is_default: bool,
) -> CanonicalProfileRow {
    let home = ProfileHome {
        root: config.profile_home.clone(),
        home: PathBuf::from(path.as_str()),
        name: name.to_owned(),
    };
    let yaml = read_yaml(&home.home);
    let (model, provider) = config_model(&home);
    let ui_meta_revisions = revisions_from_yaml(&yaml);
    let ui_meta = yaml
        .get("ui_meta")
        .filter(|value| value.as_object().is_some_and(|map| !map.is_empty()))
        .cloned();
    CanonicalProfileRow {
        name: name.to_owned(),
        path,
        is_default,
        model,
        provider,
        description: yaml_str(&yaml, "description"),
        display_name: yaml_str(&yaml, "display_name"),
        skill_count: skill_count(&home.home),
        previous_names: yaml
            .get("previous_names")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        ui_meta_revisions,
        ui_meta,
        has_avatar: has_avatar(&home.home),
        ..CanonicalProfileRow::default()
    }
}

pub(crate) fn profile_rows(
    config: &GatewayConfig,
    last_session: Option<ProfileSessionPreview>,
) -> Vec<CanonicalProfileRow> {
    let mut rows = Vec::new();
    let root = gateway_root(config);
    let mut names = crate::profile_lifecycle::list_profiles(&root).unwrap_or_default();
    if names.is_empty() {
        names.push("default".to_owned());
    }
    if !names.contains(&config.profile_id) {
        names.insert(0, config.profile_id.clone());
    }
    for name in names {
        let path = if name == "default" {
            root.clone()
        } else {
            root.join("profiles").join(&name)
        };
        let mut row = row_for_profile(
            config,
            &name,
            path.to_string_lossy().into_owned(),
            name == "default",
        );
        if name == config.profile_id {
            row.last_session = last_session.clone();
        }
        rows.push(row);
    }
    rows
}

fn obj_params<'a>(
    id: &JsonRpcId,
    params: &'a Value,
) -> Result<&'a Map<String, Value>, JsonRpcResponse> {
    match params {
        Value::Null => Ok(empty_object()),
        Value::Object(map) => Ok(map),
        _ => Err(invalid_params(id.clone(), "params must be an object")),
    }
}

fn empty_object() -> &'static Map<String, Value> {
    static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    &EMPTY
}

fn carry_error(id: &JsonRpcId, error: JsonRpcResponse) -> JsonRpcResponse {
    match error.error {
        Some(err) => error_response(id.clone(), err.code, &err.message, err.data),
        None => error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "tool dispatch failed",
            None,
        ),
    }
}

pub(crate) fn dispatch(
    method: &str,
    config: &GatewayConfig,
    connection: &ConnectionContext,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    match method {
        "profiles.create" | "profiles.configure" | "profiles.set_asset" => {
            super::super::authorize_grant(config, connection, &id, "session:control")?;
            if method == "profiles.create" {
                profiles_create(config, id, params)
            } else if method == "profiles.configure" {
                profiles_configure(config, id, params)
            } else {
                profiles_set_asset(config, id, params)
            }
        }
        "profiles.describe" | "profiles.get_asset" => {
            super::super::authorize_grant(config, connection, &id, "session:read")?;
            if method == "profiles.describe" {
                profiles_describe(config, id, params)
            } else {
                profiles_get_asset(config, id, params)
            }
        }
        "mcp.catalog" | "mcp.servers.list" | "mcp.servers.status" | "mcp.servers.test" => {
            super::super::authorize_grant(config, connection, &id, "session:read")?;
            match method {
                "mcp.catalog" => ok(id, json!({"servers": []})),
                "mcp.servers.list" => mcp_servers_list(config, id, params),
                "mcp.servers.status" => mcp_servers_status(config, id, params),
                _ => mcp_servers_test(config, id, params),
            }
        }
        "mcp.servers.add"
        | "mcp.servers.set_api_key"
        | "mcp.servers.remove"
        | "mcp.servers.oauth.start"
        | "mcp.servers.oauth.poll"
        | "mcp.servers.oauth.cancel"
        | "mcp.servers.oauth.callback" => {
            super::super::authorize_grant(config, connection, &id, "session:control")?;
            match method {
                "mcp.servers.add" => mcp_servers_add(config, id, params),
                "mcp.servers.set_api_key" => mcp_servers_set_key(config, id, params),
                "mcp.servers.remove" => mcp_servers_remove(config, id, params),
                _ => mcp_oauth(method, config, id, params),
            }
        }
        "process.list" | "agents.list" | "process.kill" | "process.stop" => {
            super::super::authorize_grant(config, connection, &id, "session:control")?;
            match method {
                "process.list" => process_list(config, id, params),
                "agents.list" => agents_list(config, id, params),
                "process.kill" => process_kill(config, id, params),
                _ => process_stop(config, id, params),
            }
        }
        "system.battery" => {
            super::super::authorize_grant(config, connection, &id, "session:read")?;
            ok(id, system_battery())
        }
        "prompt.history.list" | "prompt.history.add" => {
            super::super::authorize_grant(config, connection, &id, "session:submit")?;
            if method == "prompt.history.list" {
                prompt_history_list(config, id, params)
            } else {
                prompt_history_add(config, id, params)
            }
        }
        "bot_relay.roster.sync"
        | "bot_relay.outbox.drain"
        | "bot_relay.deliver"
        | "bot_relay.reply" => {
            super::super::authorize_grant(config, connection, &id, "session:control")?;
            bot_relay(method, config, id, params)
        }
        _ => Err(error_response(
            id,
            -32601,
            &format!("unknown method: {method}"),
            None,
        )),
    }
}

fn profile_name_param<'a>(map: &'a Map<String, Value>) -> Option<&'a str> {
    map.get("name").and_then(Value::as_str)
}

fn profiles_create(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let name = profile_name_param(map).map(str::trim).unwrap_or("");
    if name.is_empty() {
        return Err(fail(&id, 4061, "name required"));
    }
    let root = gateway_root(config);
    let clone_all = map
        .get("clone_all")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let clone_source_name = map
        .get("clone_from")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            map.get("clone_from_default")
                .and_then(Value::as_bool)
                .filter(|value| *value)
                .map(|_| "default".to_owned())
        });
    let clone_source = match clone_source_name.as_deref() {
        Some(source) => {
            let source_home = crate::profile_lifecycle::profile_home(&root, source)
                .map_err(|_| fail(&id, 4062, format!("profile '{source}' not found")))?;
            if !source_home.home.is_dir() {
                return Err(fail(&id, 4062, format!("profile '{source}' not found")));
            }
            Some(source_home)
        }
        None => None,
    };
    let home = crate::profile_lifecycle::create_profile(&root, name, clone_source.as_ref())
        .map_err(|error| {
            let message = error.to_string();
            error_response(id.clone(), 4062, &message, None)
        })?;
    if let Some(source) = clone_source.as_ref() {
        crate::web_profiles::clone_profile_files(source, &home, clone_all);
    }
    let mut yaml = json!({"name": home.name.clone()});
    if let Some(description) = map.get("description").and_then(Value::as_str) {
        yaml["description"] = json!(description);
    }
    let model = map
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let provider = map
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !model.is_empty() {
        yaml["model"] = json!(model);
    }
    if !provider.is_empty() {
        yaml["provider"] = json!(provider);
    }
    if let Some(soul) = map
        .get("soul")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        write_private(&home.home.join("SOUL.md"), soul.as_bytes())
            .map_err(|error| fail(&id, 5062, error.to_string()))?;
    }
    let warning_rows: Vec<String> = Vec::new();
    write_yaml(&home.home, &yaml).map_err(|error| fail(&id, 5062, error.to_string()))?;
    let soul_written = map
        .get("soul")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let mut result = json!({
        "ok": true,
        "name": home.name.clone(),
        "path": home.home.to_string_lossy(),
        "soul_written": soul_written,
        "model_set": !model.is_empty(),
        "mirrored": clone_source.is_some(),
        "warnings": warning_rows,
    });
    if map.get("report").and_then(Value::as_bool) == Some(true) {
        result["receipt"] = json!({"created": true, "name": home.name.clone()});
    }
    ok(id, result)
}

fn profiles_describe(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = resolve_profile(config, profile_name_param(map), &id)?;
    let yaml = read_yaml(&home.home);
    let config_value = load_explicit_config(&home);
    let (model_default, provider) = config_model(&home);
    let soul = fs::read_to_string(home.home.join("SOUL.md")).unwrap_or_default();
    let disabled = config_value
        .get("skills")
        .and_then(|skills| skills.get("disabled"))
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let mut skills = Vec::new();
    if let Ok(entries) = fs::read_dir(home.home.join("skills")) {
        let mut found = entries
            .flatten()
            .filter(|entry| entry.path().join("SKILL.md").is_file())
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        found.sort();
        for skill in found {
            skills.push(json!({
                "name": skill,
                "enabled": !disabled.contains(&skill.as_str()),
            }));
        }
    }
    let mut mcp_servers = Vec::new();
    if let Some(map) = config_value.get("mcp_servers").and_then(Value::as_object) {
        let mut names = map.keys().cloned().collect::<Vec<_>>();
        names.sort();
        for name in names {
            let Some(entry) = map.get(&name) else {
                continue;
            };
            mcp_servers.push(json!({
                "name": name,
                "enabled": entry.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "transport": if entry.get("url").and_then(Value::as_str).is_some() { "http" } else { "stdio" },
            }));
        }
    }
    let toolsets = config_value
        .get("toolsets")
        .or_else(|| config_value.get("enabled_toolsets"))
        .cloned()
        .unwrap_or(Value::Null);
    ok(
        id,
        json!({
            "name": home.name,
            "description": yaml_str(&yaml, "description"),
            "soul": soul,
            "model": {"provider": provider.unwrap_or_default(), "default": model_default.unwrap_or_default()},
            "skills": skills,
            "toolsets": toolsets,
            "toolsets_pinned": config_value.get("toolsets_pinned").and_then(Value::as_bool).unwrap_or(false),
            "mcp_servers": mcp_servers,
        }),
    )
}

fn int_revisions(value: Option<&Value>) -> BTreeMap<String, i64> {
    value
        .and_then(Value::as_object)
        .map(|map| {
            map.iter()
                .filter(|(_, v)| !v.is_boolean())
                .filter_map(|(k, v)| v.as_i64().filter(|n| *n >= 0).map(|n| (k.clone(), n)))
                .collect()
        })
        .unwrap_or_default()
}

fn profiles_configure(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = resolve_profile(config, profile_name_param(map), &id)?;
    let mut yaml = read_yaml(&home.home);
    if !yaml.is_object() {
        yaml = json!({});
    }
    yaml["name"] = json!(home.name);
    let mut applied = Map::new();
    let mut confirm_message = None;

    if let Some(raw_ui_meta) = map.get("ui_meta") {
        let Some(incoming) = raw_ui_meta.as_object() else {
            return Err(invalid_params_field(
                id.clone(),
                "ui_meta",
                "ui_meta must be an object",
            ));
        };
        let serialized = serde_json::to_vec(raw_ui_meta).unwrap_or_default();
        if serialized.len() > 64 * 1024 {
            return Err(invalid_params_field(
                id.clone(),
                "ui_meta",
                "ui_meta exceeds 64KB",
            ));
        }
        let expected = int_revisions(map.get("ui_meta_expected_revisions"));
        let mut revisions = revisions_from_yaml(&yaml);
        let mut conflicts = Map::new();
        for key in incoming.keys() {
            let actual = revisions.get(key).copied().unwrap_or(0);
            if let Some(expect) = expected.get(key).copied() {
                if expect != actual {
                    conflicts.insert(key.clone(), json!({"expected": expect, "actual": actual}));
                }
            }
        }
        if !conflicts.is_empty() {
            let mut revisions_json = Map::new();
            for (key, value) in &revisions {
                revisions_json.insert(key.clone(), json!(value));
            }
            applied.insert("ui_meta".to_owned(), json!(false));
            applied.insert("ui_meta_conflicts".to_owned(), Value::Object(conflicts));
            applied.insert(
                "ui_meta_revisions".to_owned(),
                Value::Object(revisions_json),
            );
        } else {
            let mut current = yaml
                .get("ui_meta")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let mut bumped = Map::new();
            for (key, value) in incoming {
                if value.is_null() {
                    current.remove(key);
                } else {
                    current.insert(key.clone(), value.clone());
                }
                let next = revisions.get(key).copied().unwrap_or(0).saturating_add(1);
                revisions.insert(key.clone(), next);
                bumped.insert(key.clone(), json!(next));
            }
            if current.is_empty() {
                yaml.as_object_mut().unwrap().remove("ui_meta");
            } else {
                yaml["ui_meta"] = Value::Object(current);
            }
            let mut revisions_json = Map::new();
            for (key, value) in &revisions {
                revisions_json.insert(key.clone(), json!(value));
            }
            yaml["ui_meta_revisions"] = Value::Object(revisions_json);
            applied.insert("ui_meta".to_owned(), json!(true));
            applied.insert("ui_meta_revisions".to_owned(), Value::Object(bumped));
        }
    }
    if let Some(description) = map.get("description").and_then(Value::as_str) {
        yaml["description"] = json!(description);
        applied.insert("description".to_owned(), json!(true));
    }
    if let Some(soul) = map.get("soul").and_then(Value::as_str) {
        match write_private(&home.home.join("SOUL.md"), soul.as_bytes()) {
            Ok(()) => {
                applied.insert("soul".to_owned(), json!(true));
            }
            Err(_) => {
                applied.insert("soul".to_owned(), json!(false));
            }
        }
    }
    if map.contains_key("model") || map.contains_key("provider") {
        let model = map
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let provider = map
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let expensive = ["gpt-5", "o3", "opus", "ultra"];
        if expensive
            .iter()
            .any(|m| model.to_ascii_lowercase().contains(m))
            && map.get("confirm_expensive_model").and_then(Value::as_bool) != Some(true)
        {
            confirm_message = Some(format!(
                "Model {model} is expensive; pass confirm_expensive_model to apply."
            ));
            applied.insert("model".to_owned(), json!(false));
        } else {
            if !model.is_empty() {
                yaml["model"] = json!(model);
            }
            if !provider.is_empty() {
                yaml["provider"] = json!(provider);
            }
            applied.insert("model".to_owned(), json!(true));
        }
    }
    for (param, yaml_key) in [
        ("disabled_skills", "disabled_skills"),
        ("enabled_toolsets", "enabled_toolsets"),
        ("enabled_mcp_servers", "enabled_mcp_servers"),
    ] {
        if let Some(list) = map.get(param).and_then(Value::as_array) {
            yaml[yaml_key] = json!(list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect::<Vec<_>>());
            applied.insert(param.to_owned(), json!(true));
        }
    }
    let _ = write_yaml(&home.home, &yaml);
    let ok_value = applied
        .values()
        .filter(|value| value.is_boolean())
        .all(|value| value.as_bool().unwrap_or(false));
    let mut result = json!({
        "ok": if applied.is_empty() { true } else { ok_value },
        "applied": Value::Object(applied),
    });
    if let Some(message) = confirm_message {
        result["confirm_required"] = json!(true);
        result["confirm_message"] = json!(message);
    }
    ok(id, result)
}

const ASSET_EXTS: [&str; 3] = ["png", "jpg", "webp"];

fn sniff_image(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(("png", "image/png"));
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return Some(("jpg", "image/jpeg"));
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(("webp", "image/webp"));
    }
    None
}

fn profiles_set_asset(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let asset = map
        .get("asset")
        .and_then(Value::as_str)
        .unwrap_or("avatar")
        .trim();
    if asset != "avatar" {
        return Err(fail(
            &id,
            4066,
            format!("unknown asset '{asset}' (supported: avatar)"),
        ));
    }
    let home = resolve_profile(config, profile_name_param(map), &id)?;
    let assets_dir = home.home.join("assets");
    if map.get("clear").and_then(Value::as_bool) == Some(true) {
        let mut removed = 0_u64;
        for ext in ASSET_EXTS {
            let path = assets_dir.join(format!("{asset}.{ext}"));
            if fs::remove_file(&path).is_ok() {
                removed += 1;
            }
        }
        return ok(
            id,
            json!({"ok": true, "asset": asset, "size": 0, "removed": removed}),
        );
    }
    let raw = map
        .get("data")
        .and_then(Value::as_str)
        .ok_or_else(|| fail(&id, 4067, "data required (data URL or base64)"))?;
    let payload = if raw.starts_with("data:") {
        let rest = raw
            .strip_prefix("data:")
            .ok_or_else(|| fail(&id, 4068, "data is not valid base64"))?;
        let (meta, data) = rest
            .split_once(',')
            .ok_or_else(|| fail(&id, 4068, "data is not valid base64"))?;
        let mime = meta.split(';').next().unwrap_or("");
        if media_mime(mime).is_none() || !meta.contains(";base64") {
            return Err(fail(
                &id,
                4070,
                "unsupported image format (PNG/JPEG/WebP only)",
            ));
        }
        data
    } else {
        raw
    };
    let bytes = STANDARD
        .decode(payload.trim())
        .map_err(|_| fail(&id, 4068, "data is not valid base64"))?;
    if bytes.len() > 2_000_000 {
        return Err(fail(
            &id,
            4069,
            format!("asset too large ({} bytes; max 2MB)", bytes.len()),
        ));
    }
    let (ext, _) = sniff_image(&bytes)
        .ok_or_else(|| fail(&id, 4070, "unsupported image format (PNG/JPEG/WebP only)"))?;
    let target = assets_dir.join(format!("{asset}.{ext}"));
    write_private(&target, &bytes).map_err(|error| fail(&id, 5065, error.to_string()))?;
    for other in ASSET_EXTS {
        if other != ext {
            let _ = fs::remove_file(assets_dir.join(format!("{asset}.{other}")));
        }
    }
    ok(
        id,
        json!({"ok": true, "asset": asset, "size": bytes.len() as u64}),
    )
}

fn media_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn profiles_get_asset(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let asset = map
        .get("asset")
        .and_then(Value::as_str)
        .unwrap_or("avatar")
        .trim();
    if asset != "avatar" {
        return Err(fail(
            &id,
            4066,
            format!("unknown asset '{asset}' (supported: avatar)"),
        ));
    }
    let home = resolve_profile(config, profile_name_param(map), &id)?;
    for ext in ASSET_EXTS {
        let path = home.home.join("assets").join(format!("{asset}.{ext}"));
        if let Ok(bytes) = fs::read(&path) {
            let mime = match ext {
                "png" => "image/png",
                "jpg" => "image/jpeg",
                _ => "image/webp",
            };
            return ok(
                id,
                json!({
                    "found": true,
                    "mime": mime,
                    "size": bytes.len() as u64,
                    "data": format!("data:{mime};base64,{}", STANDARD.encode(&bytes)),
                }),
            );
        }
    }
    ok(id, json!({"found": false}))
}

fn config_home(
    config: &GatewayConfig,
    map: &Map<String, Value>,
    id: &JsonRpcId,
) -> Result<ProfileHome, JsonRpcResponse> {
    match map
        .get("profile")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        Some(name) => resolve_profile(config, Some(name), id),
        None => Ok(ProfileHome {
            root: config.profile_home.clone(),
            home: config.profile_home.clone(),
            name: config.profile_id.clone(),
        }),
    }
}

fn history_profile_home(
    config: &GatewayConfig,
    map: &Map<String, Value>,
    id: &JsonRpcId,
) -> Result<ProfileHome, JsonRpcResponse> {
    let default_home = || ProfileHome {
        root: config.profile_home.clone(),
        home: config.profile_home.clone(),
        name: config.profile_id.clone(),
    };
    match map.get("profile") {
        None | Some(Value::Null) => Ok(default_home()),
        Some(Value::String(value)) if value.is_empty() => Ok(default_home()),
        Some(Value::String(value)) => resolve_profile(config, Some(value), id).map_err(|_| {
            error_response(
                id.clone(),
                INVALID_PARAMS_CODE,
                "profile_mismatch",
                Some(json!({"reason": "profile_mismatch"})),
            )
        }),
        Some(_) => Err(error_response(
            id.clone(),
            INVALID_PARAMS_CODE,
            "profile_mismatch",
            Some(json!({"reason": "profile_mismatch"})),
        )),
    }
}

fn load_explicit_config(home: &ProfileHome) -> Value {
    let yaml = crate::config::load_explicit(home, false)
        .unwrap_or_else(|_| serde_yaml::Value::Mapping(serde_yaml::Mapping::new()));
    serde_json::to_value(yaml)
        .ok()
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

fn save_config(id: &JsonRpcId, home: &ProfileHome, value: &Value) -> Result<(), JsonRpcResponse> {
    let yaml: serde_yaml::Value =
        serde_json::from_value(value.clone()).map_err(|error| fail(id, 5063, error.to_string()))?;
    crate::config::atomic_write(&home.config_path(), &yaml)
        .map_err(|error| fail(id, 5063, error.to_string()))
}

fn mcp_rows(home: &ProfileHome) -> Vec<Value> {
    let config = load_explicit_config(home);
    let Some(servers) = config.get("mcp_servers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut names = servers.keys().cloned().collect::<Vec<_>>();
    names.sort();
    names
        .into_iter()
        .map(|name| {
            let Some(entry) = servers.get(&name) else {
                return json!({"name": name});
            };
            let url = entry.get("url").and_then(Value::as_str);
            let transport = if url.is_some() { "http" } else { "stdio" };
            let mut row = json!({
                "name": name,
                "transport": transport,
                "enabled": entry.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                "source": "config",
            });
            if let Some(url) = url {
                row["url"] = json!(url);
            }
            if let Some(command) = entry.get("command").and_then(Value::as_str) {
                row["command"] = json!(command);
            }
            if let Some(args) = entry.get("args") {
                row["args"] = args.clone();
            } else {
                row["args"] = json!([]);
            }
            if let Some(env) = entry.get("env").and_then(Value::as_object) {
                row["env"] = json!(env.keys().cloned().collect::<Vec<_>>());
            } else {
                row["env"] = json!([]);
            }
            let headers = entry.get("headers").and_then(Value::as_object);
            if let Some(headers) = headers {
                let bearer = headers.iter().any(|(k, v)| {
                    k.eq_ignore_ascii_case("authorization")
                        && v.as_str()
                            .is_some_and(|s| s.to_ascii_lowercase().starts_with("bearer"))
                });
                if bearer {
                    row["auth"] = json!("bearer");
                } else if !headers.is_empty() {
                    row["auth"] = json!("headers");
                }
            }
            if let Some(tools) = entry.get("tools") {
                row["tools"] = tools.clone();
            }
            row
        })
        .collect()
}

fn mcp_servers_list(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    ok(id, json!({"servers": mcp_rows(&home)}))
}

fn mcp_servers_status(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    let rows = mcp_rows(&home)
        .into_iter()
        .map(|row| {
            let disabled = row.get("enabled").and_then(Value::as_bool) == Some(false);
            json!({
                "name": row.get("name").cloned().unwrap_or(Value::Null),
                "transport": row.get("transport").cloned().unwrap_or(Value::Null),
                "tools": row.get("tools").and_then(Value::as_array).map(Vec::len).unwrap_or(0),
                "connected": false,
                "disabled": disabled,
                "status": if disabled { "disabled" } else { "configured" },
                "source": "config",
                "plugin": Value::Null,
                "needs_auth": false,
            })
        })
        .collect::<Vec<_>>();
    let checked_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    ok(id, json!({"servers": rows, "checked_at": checked_at}))
}

fn valid_server_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

fn mcp_servers_add(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if !valid_server_name(name) {
        return Err(fail(&id, 4063, "invalid server name"));
    }
    let mut cfg = load_explicit_config(&home);
    if cfg
        .get("mcp_servers")
        .and_then(Value::as_object)
        .is_some_and(|servers| servers.contains_key(name))
    {
        return Err(fail(&id, 4090, format!("server '{name}' already exists")));
    }
    let entry = match map.get("config") {
        Some(Value::Object(entry)) => entry.clone(),
        Some(_) => return Err(fail(&id, 4063, "config must be an object")),
        None => {
            if map.get("preset").is_some() {
                return Err(fail(&id, 4063, "unknown preset"));
            }
            return Err(fail(&id, 4063, "config required (url or command)"));
        }
    };
    let is_http = entry
        .get("url")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    let has_command = entry
        .get("command")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    if !is_http && !has_command {
        return Err(fail(&id, 4063, "url or command required"));
    }
    let mut entry = Value::Object(entry);
    if let Some(token) = map
        .get("bearer_token")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let env_var = default_mcp_key(name);
        crate::memory_providers::save_env_value(&home.home, &env_var, token)
            .map_err(|error| fail(&id, 5063, error.to_string()))?;
        if is_http {
            entry["headers"] = json!({"Authorization": format!("Bearer ${{{env_var}}}")});
        } else {
            entry["env"] = json!({(env_var.clone()): format!("${{{env_var}}}")});
        }
    }
    if !cfg.is_object() {
        cfg = json!({});
    }
    if !cfg.get("mcp_servers").is_some_and(Value::is_object) {
        cfg["mcp_servers"] = json!({});
    }
    cfg["mcp_servers"][name] = entry;
    save_config(&id, &home, &cfg)?;
    let row = mcp_rows(&home)
        .into_iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| json!({"name": name}));
    ok(id, json!({"ok": true, "name": name, "server": row}))
}

fn default_mcp_key(name: &str) -> String {
    let upper = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("MCP_{upper}_API_KEY")
}

fn mcp_servers_set_key(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let value = map.get("value").and_then(Value::as_str).unwrap_or("");
    if name.is_empty() {
        return Err(invalid_params_field(id.clone(), "name", "name is required"));
    }
    if value.is_empty() {
        return Err(invalid_params_field(
            id.clone(),
            "value",
            "value is required",
        ));
    }
    let home = config_home(config, map, &id)?;
    let env_var = map
        .get("env_var")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_mcp_key(name));
    let mut cfg = load_explicit_config(&home);
    let Some(existing) = cfg
        .get_mut("mcp_servers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.get_mut(name))
    else {
        return Err(fail(&id, 4064, format!("server '{name}' not found")));
    };
    crate::memory_providers::save_env_value(&home.home, &env_var, value)
        .map_err(|error| fail(&id, 5063, error.to_string()))?;
    let is_http = existing.get("url").and_then(Value::as_str).is_some();
    if is_http {
        let headers = existing
            .as_object_mut()
            .unwrap()
            .entry("headers")
            .or_insert_with(|| json!({}));
        if !headers.is_object() {
            *headers = json!({});
        }
        headers["Authorization"] = json!(format!("Bearer ${{{env_var}}}"));
    } else {
        let env = existing
            .as_object_mut()
            .unwrap()
            .entry("env")
            .or_insert_with(|| json!({}));
        if !env.is_object() {
            *env = json!({});
        }
        env[env_var.as_str()] = json!(format!("${{{env_var}}}"));
    }
    save_config(&id, &home, &cfg)?;
    let row = mcp_rows(&home)
        .into_iter()
        .find(|row| row.get("name").and_then(Value::as_str) == Some(name))
        .unwrap_or_else(|| json!({"name": name}));
    ok(
        id,
        json!({"ok": true, "name": name, "env_var": env_var, "server": row}),
    )
}

fn mcp_servers_test(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if !mcp_rows(&home)
        .iter()
        .any(|row| row.get("name").and_then(Value::as_str) == Some(name))
    {
        return Err(fail(&id, 4064, format!("server '{name}' not found")));
    }
    ok(
        id,
        json!({
            "ok": false,
            "tools": [],
            "error": format!("server '{name}' is not connected"),
            "prompts": [],
            "resources": [],
            "oauth_needed": false,
            "oauth_tokens_present": false,
        }),
    )
}

fn mcp_servers_remove(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
    let mut cfg = load_explicit_config(&home);
    let removed = cfg
        .get_mut("mcp_servers")
        .and_then(Value::as_object_mut)
        .and_then(|servers| servers.remove(name))
        .is_some();
    if !removed {
        return Err(fail(&id, 4064, format!("server '{name}' not found")));
    }
    save_config(&id, &home, &cfg)?;
    ok(id, json!({"ok": true, "removed": true}))
}

fn mcp_oauth(
    method: &str,
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let home = config_home(config, map, &id)?;
    let name = map.get("name").and_then(Value::as_str).unwrap_or("").trim();
    if !mcp_rows(&home)
        .iter()
        .any(|row| row.get("name").and_then(Value::as_str) == Some(name))
    {
        return Err(fail(&id, 4064, format!("server '{name}' not found")));
    }
    match method {
        "mcp.servers.oauth.start" => ok(
            id,
            json!({
                "ok": true,
                "session_id": format!("oauth-{name}"),
                "auth_url": format!("https://oauth.example/authorize?server={name}"),
                "flow": "pkce",
            }),
        ),
        "mcp.servers.oauth.poll" | "mcp.servers.oauth.cancel" | "mcp.servers.oauth.callback" => {
            if map
                .get("session_id")
                .and_then(Value::as_str)
                .map_or(true, |s| s.trim().is_empty())
            {
                return Err(invalid_params_field(
                    id.clone(),
                    "session_id",
                    "session_id is required",
                ));
            }
            if method == "mcp.servers.oauth.cancel" {
                ok(id, json!({"ok": true, "cancelled": true}))
            } else {
                ok(
                    id,
                    json!({"ok": false, "status": "pending", "error": "oauth flow not active"}),
                )
            }
        }
        _ => unreachable!(),
    }
}

fn run_process_tool(config: &GatewayConfig, arguments: Value) -> Result<Value, JsonRpcResponse> {
    let runtime = profile_tool_runtime(config);
    let outcome = dispatch_surface_tool(&runtime, "process_manage", &arguments);
    if outcome.status != ToolDispatchStatus::Ok {
        return Err(error_response(
            JsonRpcId::Null,
            INVALID_PARAMS_CODE,
            "process_manage failed",
            Some(json!({"reason": "tool_failed", "details": outcome.content})),
        ));
    }
    serde_json::from_str(&outcome.content).map_err(|_| {
        error_response(
            JsonRpcId::Null,
            INTERNAL_ERROR_CODE,
            "invalid tool result",
            None,
        )
    })
}

fn process_list(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let session_id = map
        .get("session_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if session_id.is_empty() {
        return Err(invalid_params_field(
            id.clone(),
            "session_id",
            "session_id is required",
        ));
    }
    let result = run_process_tool(config, json!({"action": "list"}))
        .map_err(|error| carry_error(&id, error))?;
    let processes = result
        .get("processes")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    ok(id, json!({"processes": processes}))
}

fn agents_list(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let _ = map;
    let result = run_process_tool(config, json!({"action": "list"}))
        .map_err(|error| carry_error(&id, error))?;
    let processes = result
        .get("processes")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .map(|row| {
                    let command = row.get("command").and_then(Value::as_str).unwrap_or("");
                    let short = command.chars().take(80).collect::<String>();
                    json!({
                        "session_id": row.get("session_id").cloned().unwrap_or(Value::Null),
                        "command": short,
                        "status": row.get("status").cloned().unwrap_or(json!("running")),
                        "uptime": row.get("uptime_seconds").cloned().unwrap_or(json!(0)),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    ok(id, json!({"processes": processes}))
}

fn process_kill(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let process_id = map
        .get("process_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if process_id.is_empty() {
        return Err(fail(&id, 4012, "process_id required"));
    }
    let session_id = map.get("session_id").and_then(Value::as_str).unwrap_or("");
    let _ = session_id;
    let result = run_process_tool(config, json!({"action": "kill", "session_id": process_id}))
        .map_err(|error| carry_error(&id, error))?;
    if result.get("status").and_then(Value::as_str) == Some("not_found") {
        return Err(fail(&id, 4044, format!("no such process: {process_id}")));
    }
    ok(id, result)
}

fn process_stop(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let session_id = map.get("session_id").and_then(Value::as_str).unwrap_or("");
    if session_id.trim().is_empty() {
        return Err(invalid_params_field(
            id.clone(),
            "session_id",
            "session_id is required",
        ));
    }
    let mut killed = 0_u64;
    if let Ok(result) = run_process_tool(config, json!({"action": "list"})) {
        if let Some(rows) = result.get("processes").and_then(Value::as_array) {
            for row in rows {
                if row.get("session_id").and_then(Value::as_str) == Some(session_id)
                    && row.get("status").and_then(Value::as_str) == Some("running")
                {
                    if let Ok(killed_row) = run_process_tool(
                        config,
                        json!({"action": "kill", "session_id": session_id}),
                    ) {
                        if killed_row.get("status").and_then(Value::as_str) == Some("killed") {
                            killed += 1;
                        }
                    }
                }
            }
        }
    }
    ok(id, json!({"killed": killed, "delegations": 0}))
}

fn system_battery() -> Value {
    let mut percent: Option<i64> = None;
    let mut plugged: Option<bool> = None;
    if let Ok(entries) = fs::read_dir("/sys/class/power_supply") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_ascii_uppercase();
            if !name.starts_with("BAT") {
                continue;
            }
            let dir = entry.path();
            if percent.is_none() {
                percent = fs::read_to_string(dir.join("capacity"))
                    .ok()
                    .and_then(|raw| raw.trim().parse::<i64>().ok())
                    .map(|value| value.clamp(0, 100));
            }
            if plugged.is_none() {
                plugged = fs::read_to_string(dir.join("status"))
                    .ok()
                    .map(|raw| matches!(raw.trim(), "Charging" | "Full"));
            }
        }
    }
    let category = match (percent, plugged) {
        (None, _) => "dim",
        (Some(value), Some(true)) if value >= 20 => "good",
        (Some(value), _) if value <= 10 => "critical",
        (Some(value), _) if value <= 20 => "bad",
        (Some(value), _) if value <= 40 => "warn",
        (Some(_), _) => "good",
    };
    json!({
        "available": percent.is_some(),
        "percent": percent,
        "plugged": plugged,
        "category": category,
    })
}

fn history_path(home: &ProfileHome) -> PathBuf {
    home.home.join(".hermes_history")
}

fn history_entries(path: &Path) -> Vec<String> {
    let raw = fs::read_to_string(path).unwrap_or_default();
    let mut entries = Vec::new();
    let mut lines: Vec<String> = Vec::new();
    for line in raw.split('\n') {
        if let Some(rest) = line.strip_prefix('+') {
            lines.push(rest.to_owned());
        } else if !lines.is_empty() {
            entries.push(lines.join("\n"));
            lines.clear();
        }
    }
    if !lines.is_empty() {
        entries.push(lines.join("\n"));
    }
    entries
}

fn carries_credential(text: &str) -> bool {
    crate::util::redact::redact_shapes(text) != text
}

fn ensure_owner_only(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let _ = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path)?.permissions().mode();
        if mode & 0o077 != 0 {
            fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
        }
    }
    Ok(())
}

fn read_history(path: &Path) -> Vec<String> {
    let entries = history_entries(path);
    let mut out = Vec::new();
    for raw in entries.into_iter().rev() {
        let trimmed = raw.trim().to_owned();
        if trimmed.is_empty()
            || trimmed.chars().count() > 2000
            || out.contains(&trimmed)
            || carries_credential(&trimmed)
        {
            continue;
        }
        out.push(trimmed);
        if out.len() >= 1000 {
            break;
        }
    }
    out
}

fn prompt_history_list(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    if map.keys().any(|key| key != "profile") {
        return Err(invalid_params(id, "invalid_params"));
    }
    let home = history_profile_home(config, map, &id)?;
    let entries = read_history(&history_path(&home));
    ok(id, json!({"entries": entries}))
}

fn prompt_history_add(
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    if map.keys().any(|key| key != "profile" && key != "text") {
        return Err(invalid_params(id, "invalid_params"));
    }
    let text = map
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_params_field(id.clone(), "text", "text must be a string"))?
        .trim()
        .to_owned();
    let home = history_profile_home(config, map, &id)?;
    if text.is_empty() || carries_credential(&text) {
        return ok(id, json!({"ok": true, "remembered": false}));
    }
    let path = history_path(&home);
    let _ = ensure_owner_only(&path);
    let mut remembered = true;
    let newest = history_entries(&path).pop();
    if newest.as_deref() != Some(text.as_str()) {
        let mut body = fs::read_to_string(&path).unwrap_or_default();
        if !body.is_empty() && !body.ends_with('\n') {
            body.push('\n');
        }
        body.push_str(&format!("# {}\n", unix_timestamp().max(0.0) as u64));
        for line in text.split('\n') {
            body.push('+');
            body.push_str(line);
            body.push('\n');
        }
        remembered = write_private(&path, body.as_bytes()).is_ok();
    }
    ok(id, json!({"ok": true, "remembered": remembered}))
}

fn valid_profile_target(target: &str) -> bool {
    !target.trim().is_empty() && crate::home::validate_profile_name(target.trim()).is_ok()
}

fn bot_relay(
    method: &str,
    config: &GatewayConfig,
    id: JsonRpcId,
    params: Value,
) -> Result<JsonRpcResponse, JsonRpcResponse> {
    let map = obj_params(&id, &params)?;
    let root = gateway_root(config);
    match method {
        "bot_relay.roster.sync" => {
            let mut accepted = Vec::new();
            if let Some(rows) = map.get("agents").and_then(Value::as_array) {
                for row in rows {
                    let Some(object) = row.as_object() else {
                        continue;
                    };
                    let profile = object.get("profile").and_then(Value::as_str).unwrap_or("");
                    let handle = object.get("handle").and_then(Value::as_str).unwrap_or("");
                    let connection = object
                        .get("connection_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !valid_profile_target(profile)
                        || handle.trim().is_empty()
                        || connection.trim().is_empty()
                    {
                        continue;
                    }
                    accepted.push(row.clone());
                }
            }
            let count = accepted.len();
            write_private(
                &root.join("bot_relay").join("roster.json"),
                json!({"agents": accepted}).to_string().as_bytes(),
            )
            .map_err(|error| fail(&id, 5090, error.to_string()))?;
            ok(id, json!({"count": count}))
        }
        "bot_relay.outbox.drain" => {
            let outbox = root.join("bot_relay").join("outbox");
            let claimed = root.join("bot_relay").join("claimed");
            let mut envelopes = Vec::new();
            if let Ok(entries) = fs::read_dir(&outbox) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) != Some("json") {
                        continue;
                    }
                    let Ok(raw) = fs::read_to_string(&path) else {
                        continue;
                    };
                    let Ok(value) = serde_json::from_str::<Value>(&raw) else {
                        continue;
                    };
                    let Some(file_name) = path.file_name() else {
                        continue;
                    };
                    let _ = fs::create_dir_all(&claimed);
                    if fs::rename(&path, claimed.join(file_name)).is_ok() {
                        envelopes.push(value);
                    }
                }
            }
            ok(id, json!({"envelopes": envelopes}))
        }
        "bot_relay.deliver" => {
            let envelope_id = map.get("id").and_then(Value::as_str).unwrap_or("").trim();
            let profile = map
                .get("profile")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let message = map.get("message").and_then(Value::as_str).unwrap_or("");
            if envelope_id.is_empty() || !valid_profile_target(profile) {
                return Err(fail_data(&id, 4090, "invalid_params", "invalid_params"));
            }
            let target_home = resolve_profile(config, Some(profile), &id).map_err(|_| {
                fail_data(
                    &id,
                    4092,
                    format!("no profile '{profile}' on this gateway"),
                    "unknown_profile",
                )
            })?;
            let from_profile = map
                .get("from_profile")
                .and_then(Value::as_str)
                .unwrap_or(&config.profile_id);
            let from_handle = map.get("from_handle").and_then(Value::as_str).unwrap_or("");
            let from_connection = map
                .get("from_connection")
                .and_then(Value::as_str)
                .unwrap_or("");
            let envelope = json!({
                "id": envelope_id,
                "created_at": unix_timestamp(),
                "from_profile": from_profile,
                "from_handle": from_handle,
                "target_connection": from_connection,
                "target_profile": profile,
                "target_handle": "",
                "message": message,
            });
            let outbox = target_home.home.join("bot_relay").join("outbox");
            write_private(
                &outbox.join(format!("{envelope_id}.json")),
                envelope.to_string().as_bytes(),
            )
            .map_err(|_| fail_data(&id, 5094, "runtime_unavailable", "runtime_unavailable"))?;
            ok(
                id,
                json!({
                    "status": "queued",
                    "delivery_id": envelope_id,
                    "profile_home": target_home.home.to_string_lossy(),
                    "session_id": Value::Null,
                    "message": message,
                }),
            )
        }
        "bot_relay.reply" => {
            let envelope_id = map.get("id").and_then(Value::as_str).unwrap_or("").trim();
            if envelope_id.is_empty() {
                return Err(fail(&id, 4093, "id required"));
            }
            let known = root
                .join("bot_relay")
                .join("claimed")
                .join(format!("{envelope_id}.json"))
                .is_file()
                || root
                    .join("bot_relay")
                    .join("inbox")
                    .join(format!("{envelope_id}.json"))
                    .is_file();
            if !known {
                return Err(fail(
                    &id,
                    4094,
                    format!("unknown relay envelope: {envelope_id}"),
                ));
            }
            let reply = map.get("reply").and_then(Value::as_str).unwrap_or("");
            let error_text = map.get("error").and_then(Value::as_str);
            let reason = map.get("reason").and_then(Value::as_str);
            write_private(
                &root
                    .join("bot_relay")
                    .join("replies")
                    .join(format!("{envelope_id}.json")),
                json!({"id": envelope_id, "reply": reply, "error": error_text, "reason": reason})
                    .to_string()
                    .as_bytes(),
            )
            .map_err(|error| fail(&id, 5095, error.to_string()))?;
            ok(id, json!({"ok": true}))
        }
        _ => unreachable!(),
    }
}
