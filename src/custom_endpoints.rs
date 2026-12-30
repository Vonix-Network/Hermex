//! Persistent custom provider endpoints.
//!
//! Upstream keeps custom endpoints as `providers.<id>` entries in `config.yaml` and points
//! `model.provider` at that named entry. Hermex's first desktop implementation only wrote a
//! sidecar `custom-endpoints.json`, which the model picker, runtime and `/api/model/set` did not
//! read; a saved provider therefore vanished from the picker after restart and could not be
//! routed. This module owns the shared read/write path and also reads the legacy sidecar so
//! existing profiles keep their saved endpoints and migrate them on the next save/activate.

use crate::config_store::{ConfigLayer, ConfigStore, OnReadError};
use crate::home::ProfileHome;
use serde_json::{json, Map, Value};
use std::path::PathBuf;

pub fn legacy_file(home: &ProfileHome) -> PathBuf {
    home.home.join("custom-endpoints.json")
}

pub fn load_legacy(home: &ProfileHome) -> Vec<Value> {
    std::fs::read_to_string(legacy_file(home))
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default()
}

fn save_legacy(home: &ProfileHome, endpoints: &[Value]) -> Result<(), String> {
    let path = legacy_file(home);
    if endpoints.is_empty() {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("remove custom-endpoints.json failed: {error}")),
        }
        return Ok(());
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(
        &tmp,
        serde_json::to_vec_pretty(endpoints).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|error| error.to_string())
}

pub fn read_raw_config(home: &ProfileHome) -> Value {
    let store = ConfigStore::for_home(home.home.clone());
    store
        .read(ConfigLayer::Raw, OnReadError::Empty, false, true)
        .ok()
        .and_then(|value| serde_json::to_value(value).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub fn write_raw_config(home: &ProfileHome, value: &Value) -> Result<(), String> {
    let raw = serde_yaml::to_value(value).map_err(|error| error.to_string())?;
    let store = ConfigStore::for_home(home.home.clone());
    crate::config::atomic_write(&store.config_path(), &raw).map_err(|error| error.to_string())?;
    store.invalidate();
    Ok(())
}

pub fn slugify(raw: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for character in raw.trim().chars() {
        if character.is_ascii_alphanumeric() {
            if dash && !out.is_empty() {
                out.push('-');
            }
            dash = false;
            out.push(character.to_ascii_lowercase());
        } else {
            dash = true;
        }
    }
    if out.is_empty() {
        "custom".to_owned()
    } else {
        out
    }
}

pub fn default_key_env(id: &str) -> String {
    format!(
        "CUSTOM_ENDPOINT_{}_API_KEY",
        id.replace(['-', '.', ' '], "_").to_ascii_uppercase()
    )
}

fn clean_base_url(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_owned()
}

fn base_url_of(entry: &Value) -> String {
    entry
        .get("base_url")
        .or_else(|| entry.get("url"))
        .or_else(|| entry.get("api"))
        .and_then(Value::as_str)
        .map(clean_base_url)
        .unwrap_or_default()
}

fn models_of(entry: &Value) -> Vec<String> {
    let mut models = Vec::new();
    let mut push = |raw: &str| {
        let id = raw.trim();
        if !id.is_empty() && !models.iter().any(|existing| existing == id) {
            models.push(id.to_owned());
        }
    };
    match entry.get("models") {
        Some(Value::Array(items)) => {
            for item in items {
                if let Some(id) = item
                    .as_str()
                    .or_else(|| item.get("id").and_then(Value::as_str))
                {
                    push(id);
                }
            }
        }
        Some(Value::Object(map)) => {
            for id in map.keys() {
                push(id);
            }
        }
        _ => {}
    }
    for key in ["model_details", "models"] {
        if let Some(Value::Array(items)) = entry.get(key) {
            for item in items {
                if let Some(id) = item.get("id").and_then(Value::as_str) {
                    push(id);
                }
            }
        }
    }
    if let Some(model) = entry
        .get("model")
        .or_else(|| entry.get("default_model"))
        .and_then(Value::as_str)
    {
        push(model);
    }
    models
}

fn model_of(entry: &Value, models: &[String]) -> String {
    entry
        .get("model")
        .or_else(|| entry.get("default_model"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| models.first().cloned())
        .unwrap_or_default()
}

fn api_mode_of(entry: &Value) -> String {
    entry
        .get("api_mode")
        .or_else(|| entry.get("transport"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn discover_models_of(entry: &Value) -> bool {
    entry
        .get("discover_models")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn context_length_of(entry: &Value, model: &str) -> Option<u64> {
    if let Some(value) = entry.get("context_length").and_then(Value::as_u64) {
        if value > 0 {
            return Some(value);
        }
    }
    entry
        .get("models")
        .and_then(Value::as_object)
        .and_then(|models| models.get(model))
        .and_then(|row| row.get("context_length"))
        .and_then(Value::as_u64)
        .filter(|value| *value > 0)
}

fn model_details_of(entry: &Value, models: &[String], model: &str) -> Vec<Value> {
    if let Some(Value::Array(details)) = entry.get("model_details") {
        if !details.is_empty() {
            return details.clone();
        }
    }
    models
        .iter()
        .map(|id| {
            let context = entry
                .get("models")
                .and_then(Value::as_object)
                .and_then(|map| map.get(id))
                .and_then(|row| row.get("context_length"))
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
                .or_else(|| {
                    (id == model)
                        .then(|| context_length_of(entry, model))
                        .flatten()
                });
            json!({
                "id": id,
                "label": id,
                "context_length": context,
            })
        })
        .collect()
}

/// Normalize a raw `providers.<id>` or legacy sidecar object into the flat shape used by the
/// picker/runtime. Returns `None` when the entry carries no endpoint URL.
pub fn normalize_entry(id: &str, raw: &Value, source: &str) -> Option<Value> {
    let base_url = base_url_of(raw);
    if base_url.is_empty() {
        return None;
    }
    let models = models_of(raw);
    let model = model_of(raw, &models);
    let mut normalized = match raw.as_object() {
        Some(object) => object.clone(),
        None => Map::new(),
    };
    normalized.insert("id".into(), json!(id));
    normalized.insert(
        "name".into(),
        json!(raw
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(id)),
    );
    normalized.insert("base_url".into(), json!(base_url));
    normalized.insert("model".into(), json!(model));
    normalized.insert("models".into(), json!(models));
    normalized.insert(
        "model_details".into(),
        json!(model_details_of(raw, &models, &model)),
    );
    normalized.insert("api_mode".into(), json!(api_mode_of(raw)));
    normalized.insert("discover_models".into(), json!(discover_models_of(raw)));
    normalized.insert(
        "context_length".into(),
        json!(context_length_of(raw, &model)),
    );
    normalized.insert("source".into(), json!(source));
    let scope = if crate::provider_log::endpoint_is_remote(&base_url) {
        "remote"
    } else {
        "local"
    };
    normalized.insert("endpoint_scope".into(), json!(scope));
    normalized.insert("is_remote".into(), json!(scope == "remote"));
    Some(Value::Object(normalized))
}

fn custom_provider_matches(id: &str, raw: &Value, requested: &str) -> bool {
    let requested_slug = slugify(requested);
    let mut candidates = vec![id.trim().to_owned()];
    for field in ["name", "provider_key", "id"] {
        if let Some(value) = raw.get(field).and_then(Value::as_str) {
            candidates.push(value.trim().to_owned());
        }
    }
    candidates.iter().any(|candidate| {
        !candidate.is_empty()
            && (candidate.eq_ignore_ascii_case(requested) || slugify(candidate) == requested_slug)
    })
}

/// Legacy `custom_providers` entries (list or dict form) with a stable provider id.
fn custom_providers_entries(config: &Value) -> Vec<(String, Value)> {
    let mut entries = Vec::new();
    match config.get("custom_providers") {
        Some(Value::Array(items)) => {
            for (index, raw) in items.iter().enumerate() {
                if !raw.is_object() {
                    continue;
                }
                let id = raw
                    .get("provider_key")
                    .or_else(|| raw.get("id"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        let slug =
                            slugify(raw.get("name").and_then(Value::as_str).unwrap_or_default());
                        if slug.is_empty() {
                            format!("custom-{index}")
                        } else {
                            slug
                        }
                    });
                entries.push((id, raw.clone()));
            }
        }
        Some(Value::Object(map)) => {
            for (id, raw) in map {
                if raw.is_object() {
                    entries.push((id.clone(), raw.clone()));
                }
            }
        }
        _ => {}
    }
    entries
}

fn provider_entry_from_config_json(config: &Value, provider: &str) -> Option<Value> {
    let requested = provider
        .trim()
        .strip_prefix("custom:")
        .unwrap_or(provider.trim())
        .to_ascii_lowercase();
    if requested.is_empty() || requested == "custom" {
        return None;
    }
    if let Some(providers) = config.get("providers").and_then(Value::as_object) {
        for (id, raw) in providers {
            if custom_provider_matches(id, raw, &requested) {
                return normalize_entry(id, raw, "providers");
            }
        }
    }
    for (id, raw) in custom_providers_entries(config) {
        if custom_provider_matches(&id, &raw, &requested) {
            return normalize_entry(&id, &raw, "custom_providers");
        }
    }
    None
}

/// Resolve a named custom provider from a YAML config value (no profile home needed).
pub fn provider_entry_from_config(
    config_value: &serde_yaml::Value,
    provider: &str,
) -> Option<Value> {
    let config = serde_json::to_value(config_value).ok()?;
    provider_entry_from_config_json(&config, provider)
}

/// Resolve a custom provider by id/name from config.yaml, then the legacy sidecar.
pub fn provider_entry(home: &ProfileHome, provider: &str) -> Option<Value> {
    let raw_config = read_raw_config(home);
    if let Some(entry) = provider_entry_from_config_json(&raw_config, provider) {
        return Some(entry);
    }
    let requested = provider
        .trim()
        .strip_prefix("custom:")
        .unwrap_or(provider.trim())
        .to_ascii_lowercase();
    if requested.is_empty() || requested == "custom" {
        return None;
    }
    for raw in load_legacy(home) {
        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                slugify(raw.get("name").and_then(Value::as_str).unwrap_or("custom"))
            });
        let name = raw.get("name").and_then(Value::as_str).unwrap_or(&id);
        if id.eq_ignore_ascii_case(&requested) || slugify(name) == requested {
            let mut entry = normalize_entry(&id, &raw, "legacy-file")?;
            let env_name = raw
                .get("key_env")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| default_key_env(&id));
            if entry
                .get("key_env")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .is_empty()
            {
                let env = crate::web_server::read_profile_env(&home.home);
                if env
                    .get(&env_name)
                    .map(|value| !value.trim().is_empty())
                    .unwrap_or(false)
                {
                    if let Some(object) = entry.as_object_mut() {
                        object.insert("key_env".into(), json!(env_name));
                    }
                }
            }
            return Some(entry);
        }
    }
    None
}

/// Find the custom endpoint matching a base URL (used for bare `provider: custom` routes).
pub fn provider_entry_by_base_url(home: &ProfileHome, base_url: &str) -> Option<Value> {
    let wanted = clean_base_url(base_url);
    if wanted.is_empty() {
        return None;
    }
    let raw_config = read_raw_config(home);
    if let Some(providers) = raw_config.get("providers").and_then(Value::as_object) {
        for (id, raw) in providers {
            if let Some(entry) = normalize_entry(id, raw, "providers") {
                if entry
                    .get("base_url")
                    .and_then(Value::as_str)
                    .map(|url| url.eq_ignore_ascii_case(&wanted))
                    .unwrap_or(false)
                {
                    return Some(entry);
                }
            }
        }
    }
    for (id, raw) in custom_providers_entries(&raw_config) {
        if let Some(entry) = normalize_entry(&id, &raw, "custom_providers") {
            if entry
                .get("base_url")
                .and_then(Value::as_str)
                .map(|url| url.eq_ignore_ascii_case(&wanted))
                .unwrap_or(false)
            {
                return Some(entry);
            }
        }
    }
    for raw in load_legacy(home) {
        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                slugify(raw.get("name").and_then(Value::as_str).unwrap_or("custom"))
            });
        if let Some(entry) = normalize_entry(&id, &raw, "legacy-file") {
            if entry
                .get("base_url")
                .and_then(Value::as_str)
                .map(|url| url.eq_ignore_ascii_case(&wanted))
                .unwrap_or(false)
            {
                return Some(entry);
            }
        }
    }
    None
}

fn config_model_section(raw: &Value) -> (String, String, String) {
    let Some(model) = raw.get("model") else {
        return (String::new(), String::new(), String::new());
    };
    match model {
        Value::String(name) => (String::new(), name.trim().to_owned(), String::new()),
        Value::Object(map) => (
            map.get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            map.get("default")
                .or_else(|| map.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
            map.get("base_url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .trim_end_matches('/')
                .to_owned(),
        ),
        _ => (String::new(), String::new(), String::new()),
    }
}

fn key_present(home: &ProfileHome, entry: &Value, id: &str) -> (bool, Option<String>) {
    let env = crate::web_server::read_profile_env(&home.home);
    let key_env = entry
        .get("key_env")
        .or_else(|| entry.get("api_key_env"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(name) = &key_env {
        if env
            .get(name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
        {
            return (true, Some(format!("${{{name}}}")));
        }
    }
    if entry
        .get("api_key")
        .and_then(Value::as_str)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return (true, Some("••••••••".to_owned()));
    }
    let fallback = default_key_env(id);
    if env
        .get(&fallback)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        return (true, Some(format!("${{{fallback}}}")));
    }
    (false, None)
}

fn provider_matches(
    model_provider: &str,
    id: &str,
    base_url: &str,
    current_base_url: &str,
) -> bool {
    let provider = model_provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        return false;
    }
    if provider == id.to_ascii_lowercase()
        || provider == format!("custom:{}", id.to_ascii_lowercase())
        || provider == slugify(id)
    {
        return true;
    }
    provider == "custom"
        && !base_url.is_empty()
        && base_url.eq_ignore_ascii_case(current_base_url.trim_end_matches('/'))
}

fn api_shape(
    home: &ProfileHome,
    entry: &Value,
    model_provider: &str,
    current_base_url: &str,
) -> Value {
    let id = entry.get("id").and_then(Value::as_str).unwrap_or("custom");
    let base_url = entry.get("base_url").and_then(Value::as_str).unwrap_or("");
    let is_current = provider_matches(model_provider, id, base_url, current_base_url)
        || (id == "custom"
            && model_provider.eq_ignore_ascii_case("custom")
            && !base_url.is_empty());
    let (has_api_key, api_key_preview) = key_present(home, entry, id);
    let mut shape = entry.clone();
    if let Some(object) = shape.as_object_mut() {
        object.insert("has_api_key".into(), json!(has_api_key));
        object.insert("api_key_preview".into(), json!(api_key_preview));
        object.insert("is_current".into(), json!(is_current));
    }
    shape
}

/// All custom endpoints for the provider settings panel, including legacy sidecar entries that
/// have not been migrated into `providers:` yet.
pub fn list_endpoints(home: &ProfileHome) -> Vec<Value> {
    let raw_config = read_raw_config(home);
    let (model_provider, _current_model, current_base_url) = config_model_section(&raw_config);
    let mut endpoints: Vec<Value> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    if let Some(providers) = raw_config.get("providers").and_then(Value::as_object) {
        for (id, raw) in providers {
            let Some(entry) = normalize_entry(id, raw, "providers") else {
                continue;
            };
            seen.push(id.to_ascii_lowercase());
            endpoints.push(api_shape(home, &entry, &model_provider, &current_base_url));
        }
    }
    for (id, raw) in custom_providers_entries(&raw_config) {
        if seen
            .iter()
            .any(|existing| existing == &id.to_ascii_lowercase())
        {
            continue;
        }
        let Some(entry) = normalize_entry(&id, &raw, "custom_providers") else {
            continue;
        };
        seen.push(id.to_ascii_lowercase());
        endpoints.push(api_shape(home, &entry, &model_provider, &current_base_url));
    }
    for raw in load_legacy(home) {
        let id = raw
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| {
                slugify(raw.get("name").and_then(Value::as_str).unwrap_or("custom"))
            });
        if seen
            .iter()
            .any(|existing| existing == &id.to_ascii_lowercase())
        {
            continue;
        }
        let Some(mut entry) = normalize_entry(&id, &raw, "legacy-file") else {
            continue;
        };
        let env_name = raw
            .get("key_env")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| default_key_env(&id));
        let env = crate::web_server::read_profile_env(&home.home);
        if entry
            .get("key_env")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
            && env
                .get(&env_name)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        {
            if let Some(object) = entry.as_object_mut() {
                object.insert("key_env".into(), json!(env_name));
            }
        }
        seen.push(id.to_ascii_lowercase());
        endpoints.push(api_shape(home, &entry, &model_provider, &current_base_url));
    }
    let bare_custom = model_provider.eq_ignore_ascii_case("custom")
        && !current_base_url.is_empty()
        && !endpoints
            .iter()
            .any(|entry| entry.get("is_current").and_then(Value::as_bool) == Some(true));
    if bare_custom {
        let (_, current_model, _) = config_model_section(&raw_config);
        let model_block = raw_config.get("model").cloned().unwrap_or(json!({}));
        let mut direct = normalize_entry(
            "custom",
            &json!({
                "name": "Custom",
                "base_url": current_base_url,
                "model": current_model,
                "models": if current_model.is_empty() { vec![] } else { vec![current_model.clone()] },
                "api_mode": model_block.get("api_mode").cloned().unwrap_or(json!("")),
                "discover_models": true,
                "key_env": model_block.get("key_env").cloned().unwrap_or(Value::Null),
                "api_key": model_block.get("api_key").cloned().unwrap_or(Value::Null),
            }),
            "direct-config",
        )
        .unwrap_or_else(|| json!({}));
        let (has_api_key, api_key_preview) = key_present(home, &direct, "custom");
        if let Some(object) = direct.as_object_mut() {
            object.insert("has_api_key".into(), json!(has_api_key));
            object.insert("api_key_preview".into(), json!(api_key_preview));
            object.insert("is_current".into(), json!(true));
        }
        endpoints.insert(0, direct);
    }
    endpoints
}

pub fn snapshot(home: &ProfileHome) -> Value {
    let raw_config = read_raw_config(home);
    let (provider, model, base_url) = config_model_section(&raw_config);
    json!({
        "current": {
            "provider": provider,
            "model": model,
            "base_url": base_url,
        },
        "endpoints": list_endpoints(home),
    })
}

fn providers_map_mut(raw: &mut Value) -> &mut Map<String, Value> {
    if !raw.is_object() {
        *raw = json!({});
    }
    let root = raw.as_object_mut().expect("config root object");
    let providers = root
        .entry("providers".to_owned())
        .or_insert_with(|| json!({}));
    if !providers.is_object() {
        *providers = json!({});
    }
    providers.as_object_mut().expect("providers object")
}

fn find_provider_key(providers: &Map<String, Value>, requested: &str) -> Option<String> {
    if requested.trim().is_empty() {
        return None;
    }
    let requested = requested.trim();
    providers
        .keys()
        .find(|key| key.eq_ignore_ascii_case(requested) || slugify(key) == slugify(requested))
        .cloned()
}

fn legacy_entry(legacy: &[Value], requested: &str) -> Option<usize> {
    let requested = requested.trim();
    if requested.is_empty() {
        return None;
    }
    legacy.iter().position(|entry| {
        let id = entry.get("id").and_then(Value::as_str).unwrap_or("").trim();
        let name = entry.get("name").and_then(Value::as_str).unwrap_or("");
        id.eq_ignore_ascii_case(requested)
            || slugify(id) == slugify(requested)
            || slugify(name) == slugify(requested)
    })
}

fn config_entry_from_normalized(
    home: &ProfileHome,
    entry: &Value,
    id: &str,
) -> Result<Value, String> {
    let mut object = Map::new();
    object.insert(
        "name".into(),
        json!(entry
            .get("name")
            .and_then(Value::as_str)
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(id)),
    );
    let base_url = entry
        .get("base_url")
        .and_then(Value::as_str)
        .map(clean_base_url)
        .unwrap_or_default();
    object.insert("base_url".into(), json!(base_url));
    let model = entry
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if !model.is_empty() {
        object.insert("model".into(), json!(model));
    }
    let api_mode = entry
        .get("api_mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !api_mode.is_empty() {
        object.insert("api_mode".into(), json!(api_mode));
    }
    object.insert("discover_models".into(), json!(discover_models_of(entry)));
    let mut models = Map::new();
    if let Some(existing) = entry.get("models").and_then(Value::as_object) {
        for (model_id, row) in existing {
            if model_id.trim().is_empty() {
                continue;
            }
            models.insert(
                model_id.clone(),
                if row.is_object() {
                    row.clone()
                } else {
                    json!({})
                },
            );
        }
    }
    for model_id in models_of(entry) {
        models.entry(model_id).or_insert_with(|| json!({}));
    }
    if let Some(context) = context_length_of(entry, &model) {
        object.insert("context_length".into(), json!(context));
        if let Some(row) = models.get_mut(&model).and_then(Value::as_object_mut) {
            row.insert("context_length".into(), json!(context));
        }
    }
    object.insert("models".into(), Value::Object(models));

    // Never write a plaintext API key to config.yaml; reference an env variable instead.
    let mut env = crate::web_server::read_profile_env(&home.home);
    let env_name = entry
        .get("key_env")
        .or_else(|| entry.get("api_key_env"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_key_env(id));
    let plaintext = entry
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if let Some(key) = plaintext {
        env.insert(env_name.clone(), key.to_owned());
        crate::web_server::write_profile_env(&home.home, &env)?;
        object.insert("key_env".into(), json!(env_name));
    } else if entry
        .get("key_env")
        .or_else(|| entry.get("api_key_env"))
        .and_then(Value::as_str)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        object.insert("key_env".into(), json!(env_name));
    } else if env
        .get(&env_name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
    {
        object.insert("key_env".into(), json!(env_name));
    }
    if let Some(headers) = entry.get("extra_headers").cloned() {
        if headers.is_object() {
            object.insert("extra_headers".into(), headers);
        }
    }
    Ok(Value::Object(object))
}

fn update_model_assignment(
    root: &mut Map<String, Value>,
    id: &str,
    model: &str,
    base_url: &str,
    api_mode: &str,
    key_env: Option<&str>,
    force_provider: bool,
) {
    let current_provider = root
        .get("model")
        .and_then(Value::as_object)
        .and_then(|model| model.get("provider"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let names_endpoint = current_provider.eq_ignore_ascii_case(id)
        || current_provider.eq_ignore_ascii_case(&format!("custom:{id}"))
        || (current_provider.eq_ignore_ascii_case("custom")
            && root
                .get("model")
                .and_then(Value::as_object)
                .and_then(|model| model.get("base_url"))
                .and_then(Value::as_str)
                .map(|url| url.trim_end_matches('/').eq_ignore_ascii_case(base_url))
                .unwrap_or(false));
    if !force_provider && !names_endpoint {
        return;
    }
    let model_section = root.entry("model".to_owned()).or_insert_with(|| json!({}));
    if !model_section.is_object() {
        *model_section = json!({});
    }
    let Some(section) = model_section.as_object_mut() else {
        return;
    };
    if force_provider {
        section.insert("provider".into(), json!(id));
    }
    if !model.is_empty() {
        section.insert("default".into(), json!(model));
    }
    if !base_url.is_empty() {
        section.insert("base_url".into(), json!(base_url));
    } else {
        section.remove("base_url");
    }
    section.remove("api_key");
    if api_mode.is_empty() {
        section.remove("api_mode");
    } else {
        section.insert("api_mode".into(), json!(api_mode));
    }
    match key_env.filter(|value| !value.trim().is_empty()) {
        Some(env_name) => {
            section.insert("key_env".into(), json!(env_name));
        }
        None => {
            section.remove("key_env");
        }
    }
}

/// Save (create or edit) a custom endpoint. Persists `providers.<id>` in `config.yaml`, stores the
/// API key in `.env` and, when requested, points `model.*` at the named provider.
pub fn save_endpoint(home: &ProfileHome, body: &Value) -> Result<Value, String> {
    let name = body
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .trim_end_matches('/')
        .to_owned();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if name.is_empty() {
        return Err("name required".into());
    }
    if base_url.is_empty()
        || !(base_url.starts_with("http://") || base_url.starts_with("https://"))
        || base_url
            .split_once("://")
            .map(|(_, rest)| rest.is_empty())
            .unwrap_or(true)
    {
        return Err("base_url must include scheme and host".into());
    }
    if model.is_empty() {
        return Err("model required".into());
    }

    let mut raw = read_raw_config(home);
    if !raw.is_object() {
        raw = json!({});
    }
    let requested_id = body
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let providers = providers_map_mut(&mut raw);
    let mut existing_key = find_provider_key(providers, requested_id);
    if existing_key.is_none() && requested_id.is_empty() {
        existing_key = providers
            .iter()
            .find(|(_, entry)| {
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|existing| existing.trim().eq_ignore_ascii_case(&name))
                    .unwrap_or(false)
            })
            .map(|(key, _)| key.clone());
    }
    let legacy = load_legacy(home);
    let legacy_index = if existing_key.is_none() {
        if !requested_id.is_empty() {
            legacy_entry(&legacy, requested_id)
        } else {
            legacy.iter().position(|entry| {
                entry
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|existing| existing.trim().eq_ignore_ascii_case(&name))
                    .unwrap_or(false)
            })
        }
    } else {
        None
    };
    let legacy_raw = legacy_index.and_then(|index| legacy.get(index)).cloned();
    let id = existing_key.clone().unwrap_or_else(|| {
        let base = if !requested_id.is_empty() {
            requested_id
        } else {
            name.as_str()
        };
        let slug = slugify(base);
        if slug.is_empty() {
            "custom".to_owned()
        } else {
            slug
        }
    });
    let existing_normalized = existing_key
        .as_ref()
        .and_then(|key| providers.get(key))
        .and_then(|raw| normalize_entry(&id, raw, "providers"))
        .or_else(|| {
            legacy_raw
                .as_ref()
                .and_then(|raw| normalize_entry(&id, raw, "legacy-file"))
        });
    let mut entry = match existing_normalized {
        Some(entry) => config_entry_from_normalized(home, &entry, &id)?,
        None => json!({}),
    };
    let object = entry.as_object_mut().expect("entry object");
    object.insert("name".into(), json!(name));
    object.insert("base_url".into(), json!(base_url));
    object.insert("model".into(), json!(model));
    object.insert(
        "discover_models".into(),
        json!(body
            .get("discover_models")
            .and_then(Value::as_bool)
            .unwrap_or(true)),
    );
    if let Some(api_mode) = body.get("api_mode") {
        match api_mode.as_str().map(str::trim) {
            Some(mode) if !mode.is_empty() => {
                object.insert("api_mode".into(), json!(mode.to_ascii_lowercase()));
                object.remove("transport");
            }
            Some(_) => {
                object.remove("api_mode");
                object.remove("transport");
            }
            None if api_mode.is_null() => {}
            None => {}
        }
    }
    // Merge the discovered model catalogue (preserve existing per-model rows/context pins).
    let mut model_rows = object
        .get("models")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    if let Some(Value::Array(models)) = body.get("models") {
        for item in models {
            if let Some(model_id) = item
                .as_str()
                .or_else(|| item.get("id").and_then(Value::as_str))
            {
                let model_id = model_id.trim();
                if !model_id.is_empty() {
                    model_rows
                        .entry(model_id.to_owned())
                        .or_insert_with(|| json!({}));
                }
            }
        }
    }
    if let Some(Value::Array(details)) = body.get("model_details") {
        for detail in details {
            let Some(model_id) = detail.get("id").and_then(Value::as_str) else {
                continue;
            };
            let model_id = model_id.trim();
            if model_id.is_empty() {
                continue;
            }
            let row = model_rows
                .entry(model_id.to_owned())
                .or_insert_with(|| json!({}));
            let Some(row_obj) = row.as_object_mut() else {
                continue;
            };
            if let Some(context) = detail
                .get("context_length")
                .and_then(Value::as_u64)
                .filter(|value| *value > 0)
            {
                row_obj.insert("context_length".into(), json!(context));
            }
            for field in ["canonical_model", "reasoning_effort"] {
                if let Some(value) = detail
                    .get(field)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                {
                    row_obj.insert(field.into(), json!(value));
                }
            }
        }
    }
    model_rows.entry(model.clone()).or_insert_with(|| json!({}));
    object.insert("models".into(), Value::Object(model_rows));
    if let Some(context) = body.get("context_length") {
        match context.as_u64() {
            Some(value) if value > 0 => {
                object.insert("context_length".into(), json!(value));
                if let Some(row) = object
                    .get_mut("models")
                    .and_then(Value::as_object_mut)
                    .and_then(|models| models.get_mut(&model))
                    .and_then(Value::as_object_mut)
                {
                    row.insert("context_length".into(), json!(value));
                }
            }
            _ => {
                object.remove("context_length");
                if let Some(row) = object
                    .get_mut("models")
                    .and_then(Value::as_object_mut)
                    .and_then(|models| models.get_mut(&model))
                    .and_then(Value::as_object_mut)
                {
                    row.remove("context_length");
                }
            }
        }
    }
    let env_name = object
        .get("key_env")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_key_env(&id));
    let submitted_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut env = crate::web_server::read_profile_env(&home.home);
    if let Some(key) = submitted_key {
        if key.starts_with("${") || key.contains('•') {
            return Err("api_key must be the provider key, not a stored preview".into());
        }
        env.insert(env_name.clone(), key);
        crate::web_server::write_profile_env(&home.home, &env)?;
        object.insert("key_env".into(), json!(env_name));
        object.remove("api_key");
    } else if let Some(key) = object
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
    {
        env.insert(env_name.clone(), key);
        crate::web_server::write_profile_env(&home.home, &env)?;
        object.insert("key_env".into(), json!(env_name));
        object.remove("api_key");
    } else if object
        .get("key_env")
        .and_then(Value::as_str)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
        || env
            .get(&env_name)
            .map(|value| !value.trim().is_empty())
            .unwrap_or(false)
    {
        object.insert("key_env".into(), json!(env_name));
        object.remove("api_key");
    }
    let entry = Value::Object(object.clone());
    let api_mode = entry
        .get("api_mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let key_env = entry
        .get("key_env")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let make_default = body
        .get("make_default")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    if let Some(old_key) = existing_key.take() {
        providers.remove(&old_key);
    }
    providers.insert(id.clone(), entry);
    if let Some(root) = raw.as_object_mut() {
        update_model_assignment(
            root,
            &id,
            &model,
            &base_url,
            &api_mode,
            key_env.as_deref(),
            make_default,
        );
    }
    write_raw_config(home, &raw)?;
    if let Some(index) = legacy_entry(&legacy, &id) {
        let mut remaining = legacy;
        remaining.remove(index);
        save_legacy(home, &remaining)?;
    }
    if let Some(index) = legacy_entry(&load_legacy(home), &name) {
        let mut remaining = load_legacy(home);
        remaining.remove(index);
        save_legacy(home, &remaining)?;
    }
    let mut result = snapshot(home);
    if let Some(object) = result.as_object_mut() {
        object.insert("ok".into(), json!(true));
        object.insert("id".into(), json!(id));
        object.insert("provider".into(), json!(id));
        object.insert("model".into(), json!(model));
    }
    Ok(result)
}

/// Move a legacy `custom-endpoints.json` row into `providers.<id>` without changing the main model
/// assignment. Used when the model picker selects a saved endpoint that only exists in the legacy
/// sidecar (for example a profile saved by the earlier desktop build).
pub fn ensure_provider_in_config(home: &ProfileHome, provider: &str) -> Result<(), String> {
    let Some(entry) = provider_entry(home, provider) else {
        return Ok(());
    };
    let id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(provider)
        .to_owned();
    if id.eq_ignore_ascii_case("custom") {
        return Ok(());
    }
    let mut raw = read_raw_config(home);
    if !raw.is_object() {
        raw = json!({});
    }
    let providers = providers_map_mut(&mut raw);
    if find_provider_key(providers, &id).is_some() {
        return Ok(());
    }
    let config_entry = config_entry_from_normalized(home, &entry, &id)?;
    providers.insert(id.clone(), config_entry);
    write_raw_config(home, &raw)?;
    let legacy = load_legacy(home);
    if let Some(index) = legacy_entry(&legacy, &id) {
        let mut remaining = legacy;
        remaining.remove(index);
        save_legacy(home, &remaining)?;
    }
    Ok(())
}

/// Point the main model assignment at a saved endpoint (migrating legacy sidecar entries into
/// `providers.<id>` on the way).
pub fn activate_endpoint(home: &ProfileHome, id: &str) -> Result<Option<(String, String)>, String> {
    let Some(entry) = provider_entry(home, id) else {
        return Ok(None);
    };
    let endpoint_id = entry
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or(id)
        .to_owned();
    let model = entry
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let base_url = entry
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if base_url.is_empty() || model.is_empty() {
        return Err("saved endpoint is missing a base URL or model".into());
    }
    let mut raw = read_raw_config(home);
    if !raw.is_object() {
        raw = json!({});
    }
    let providers = providers_map_mut(&mut raw);
    let existing_key = find_provider_key(providers, &endpoint_id);
    let config_entry = config_entry_from_normalized(home, &entry, &endpoint_id)?;
    if let Some(old_key) = existing_key {
        providers.remove(&old_key);
    }
    providers.insert(endpoint_id.clone(), config_entry.clone());
    let api_mode = config_entry
        .get("api_mode")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let key_env = config_entry
        .get("key_env")
        .and_then(Value::as_str)
        .map(str::to_owned);
    if let Some(root) = raw.as_object_mut() {
        update_model_assignment(
            root,
            &endpoint_id,
            &model,
            &base_url,
            &api_mode,
            key_env.as_deref(),
            true,
        );
    }
    write_raw_config(home, &raw)?;
    let legacy = load_legacy(home);
    if let Some(index) = legacy_entry(&legacy, &endpoint_id) {
        let mut remaining = legacy;
        remaining.remove(index);
        save_legacy(home, &remaining)?;
    }
    Ok(Some((endpoint_id, model)))
}

pub fn delete_endpoint(home: &ProfileHome, id: &str) -> Result<(), String> {
    let mut raw = read_raw_config(home);
    if let Some(object) = raw.as_object_mut() {
        if let Some(providers) = object.get_mut("providers").and_then(Value::as_object_mut) {
            if let Some(key) = find_provider_key(providers, id) {
                providers.remove(&key);
            }
        }
        let model_section = object.get_mut("model").and_then(Value::as_object_mut);
        if let Some(section) = model_section {
            let current_provider = section
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if current_provider.eq_ignore_ascii_case(id)
                || current_provider.eq_ignore_ascii_case(&format!("custom:{id}"))
            {
                for field in ["provider", "base_url", "api_key", "key_env", "api_mode"] {
                    section.remove(field);
                }
            }
        }
    }
    write_raw_config(home, &raw)?;
    let legacy = load_legacy(home);
    if let Some(index) = legacy_entry(&legacy, id) {
        let mut remaining = legacy;
        remaining.remove(index);
        save_legacy(home, &remaining)?;
    }
    Ok(())
}
