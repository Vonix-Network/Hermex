//! Auxiliary model slots, Mixture-of-Agents config and `/api/model/set` assignment.

use crate::home::ProfileHome;
use crate::web_common::{
    config_file, config_get, config_set, detail, json_body, profile_for, require_method,
};
use crate::web_server::{Request, Response};
use serde_json::{json, Map, Value};

const AUX_TASK_SLOTS: [&str; 11] = [
    "vision",
    "compression",
    "approval",
    "mcp",
    "title_generation",
    "review",
    "voice_chat",
    "triage_specifier",
    "kanban_decomposer",
    "profile_describer",
    "curator",
];

pub fn handle(request: &Request, home: &ProfileHome) -> Option<Response> {
    let path = request.path.as_str();
    if !matches!(
        path,
        "/api/model/auxiliary" | "/api/model/moa" | "/api/model/set"
    ) {
        return None;
    }
    let profile = match profile_for(home, request) {
        Ok(profile) => profile,
        Err(response) => return Some(response),
    };
    Some(match path {
        "/api/model/auxiliary" => auxiliary(request, &profile),
        "/api/model/moa" => moa(request, &profile),
        _ => set_model(request, &profile),
    })
}

fn auxiliary(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["GET"]) {
        return response;
    }
    let cfg = config_file(home);
    let aux = cfg.get("auxiliary").and_then(Value::as_object);
    let tasks: Vec<Value> = AUX_TASK_SLOTS
        .iter()
        .map(|slot| {
            let slot_cfg = aux
                .and_then(|aux| aux.get(*slot))
                .and_then(Value::as_object);
            let provider = slot_cfg
                .and_then(|cfg| cfg.get("provider"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or("auto");
            let model = slot_cfg
                .and_then(|cfg| cfg.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let base_url = slot_cfg
                .and_then(|cfg| cfg.get("base_url"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let reasoning_effort = slot_cfg
                .and_then(|cfg| cfg.get("reasoning_effort"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty());
            let local_endpoint = base_url.contains("localhost")
                || base_url.contains("127.0.0.1")
                || base_url.contains("0.0.0.0")
                || base_url.contains("::1");
            json!({
                "task": slot,
                "provider": provider,
                "model": model,
                "base_url": base_url,
                "reasoning_effort": reasoning_effort,
                "local_endpoint": local_endpoint,
            })
        })
        .collect();
    let model_cfg = cfg.get("model").cloned().unwrap_or_else(|| json!({}));
    Response::json(
        200,
        &json!({
            "tasks": tasks,
            "main": {
                "provider": model_cfg.get("provider").and_then(Value::as_str).unwrap_or(""),
                "model": model_cfg.get("default").and_then(Value::as_str)
                    .or_else(|| model_cfg.get("model").and_then(Value::as_str)).unwrap_or(""),
            },
        }),
    )
}

/// Apply a main-scope model assignment. Shared by `/api/model/set` for both the desktop route
/// dispatcher and the web API route. Named custom providers keep their `providers.<id>` URL and
/// `.env` key reference; switching to a normal provider clears stale custom fields.
pub(crate) fn set_main_model(home: &ProfileHome, body: &Value) -> Result<Value, (u16, String)> {
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if model.is_empty() {
        return Err((400, "model is required".to_owned()));
    }
    if !provider.is_empty() {
        if let Some(message) = crate::provider::runtime::removed_provider_message(&provider) {
            return Err((400, message.to_owned()));
        }
    }
    let submitted_base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let custom_entry = if provider.eq_ignore_ascii_case("custom") {
        submitted_base_url
            .as_deref()
            .and_then(|url| crate::custom_endpoints::provider_entry_by_base_url(home, url))
    } else if !provider.is_empty() {
        crate::custom_endpoints::provider_entry(home, &provider)
    } else {
        None
    };
    let custom_entry_id = custom_entry
        .as_ref()
        .and_then(|entry| entry.get("id").and_then(Value::as_str))
        .map(str::to_owned);
    let target_provider = if provider.is_empty() {
        crate::custom_endpoints::read_raw_config(home)
            .get("model")
            .and_then(Value::as_object)
            .and_then(|model| model.get("provider"))
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned()
    } else if !provider.eq_ignore_ascii_case("custom") {
        custom_entry_id.clone().unwrap_or_else(|| provider.clone())
    } else {
        provider.clone()
    };
    let is_custom = provider.eq_ignore_ascii_case("custom")
        || target_provider.eq_ignore_ascii_case("custom")
        || custom_entry.is_some()
        || (!target_provider.is_empty()
            && crate::custom_endpoints::provider_entry(home, &target_provider).is_some());
    let base_url = submitted_base_url.or_else(|| {
        custom_entry
            .as_ref()
            .and_then(|entry| entry.get("base_url").and_then(Value::as_str))
            .map(str::to_owned)
    });
    let api_mode = body
        .get("api_mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            custom_entry
                .as_ref()
                .and_then(|entry| entry.get("api_mode").and_then(Value::as_str))
                .map(str::to_owned)
                .filter(|value| !value.is_empty())
        });
    let endpoint_key_env = custom_entry
        .as_ref()
        .and_then(|entry| entry.get("key_env").and_then(Value::as_str))
        .map(str::to_owned);
    let submitted_key = body
        .get("api_key")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let mut raw = crate::custom_endpoints::read_raw_config(home);
    let Some(root) = raw.as_object_mut() else {
        return Err((500, "config root is not an object".to_owned()));
    };
    {
        let model_section = root.entry("model".to_owned()).or_insert_with(|| json!({}));
        if !model_section.is_object() {
            *model_section = json!({});
        }
        let Some(section) = model_section.as_object_mut() else {
            return Err((500, "model config is not an object".to_owned()));
        };
        if !target_provider.is_empty() {
            section.insert("provider".to_owned(), json!(target_provider));
        }
        section.insert("default".to_owned(), json!(model));
        section.remove("api_key");
        section.remove("transport");
        if is_custom {
            if let Some(url) = &base_url {
                section.insert("base_url".to_owned(), json!(url));
            }
            if let Some(mode) = &api_mode {
                section.insert("api_mode".to_owned(), json!(mode));
            } else {
                section.remove("api_mode");
            }
        } else {
            for field in ["base_url", "api_mode", "key_env"] {
                section.remove(field);
            }
        }
        if let Some(effort) = body
            .get("reasoning_effort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            section.insert("reasoning_effort".to_owned(), json!(effort));
        }
    }
    if is_custom {
        let existing_key_env = root
            .get("model")
            .and_then(Value::as_object)
            .and_then(|model| model.get("key_env"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let key_env = endpoint_key_env
            .clone()
            .or(existing_key_env)
            .unwrap_or_else(|| {
                let id = if target_provider.eq_ignore_ascii_case("custom")
                    || target_provider.is_empty()
                {
                    "CUSTOM"
                } else {
                    target_provider.as_str()
                };
                crate::custom_endpoints::default_key_env(id)
            });
        if let Some(api_key) = submitted_key {
            let mut env = crate::web_server::read_profile_env(&home.home);
            env.insert(key_env.clone(), api_key);
            crate::web_server::write_profile_env(&home.home, &env).map_err(|error| (500, error))?;
            if !target_provider.eq_ignore_ascii_case("custom") && !target_provider.is_empty() {
                if let Some(entry) = root
                    .get_mut("providers")
                    .and_then(Value::as_object_mut)
                    .and_then(|providers| {
                        providers
                            .iter_mut()
                            .find(|(key, _)| key.eq_ignore_ascii_case(&target_provider))
                            .map(|(_, entry)| entry)
                    })
                    .and_then(Value::as_object_mut)
                {
                    entry.insert("key_env".into(), json!(key_env));
                    entry.remove("api_key");
                }
            }
            if let Some(section) = root.get_mut("model").and_then(Value::as_object_mut) {
                section.insert("key_env".into(), json!(key_env));
            }
        } else if endpoint_key_env.is_some()
            || root
                .get("model")
                .and_then(Value::as_object)
                .and_then(|model| model.get("key_env"))
                .and_then(Value::as_str)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
            || crate::web_server::read_profile_env(&home.home)
                .get(&key_env)
                .map(|value| !value.trim().is_empty())
                .unwrap_or(false)
        {
            if let Some(section) = root.get_mut("model").and_then(Value::as_object_mut) {
                section.insert("key_env".into(), json!(key_env));
            }
        }
    }
    let stored_base_url = root
        .get("model")
        .and_then(Value::as_object)
        .and_then(|model| model.get("base_url"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    crate::custom_endpoints::write_raw_config(home, &raw).map_err(|error| (500, error))?;
    Ok(json!({
        "ok": true,
        "scope": "main",
        "provider": target_provider,
        "model": model,
        "base_url": stored_base_url,
    }))
}

fn normalize_preset(raw: &Value) -> Value {
    let slot = |value: Option<&Value>| -> Value {
        let Some(object) = value.and_then(Value::as_object) else {
            return json!({"provider": "", "model": "", "enabled": true});
        };
        let mut out = Map::new();
        out.insert(
            "provider".to_owned(),
            object.get("provider").cloned().unwrap_or_else(|| json!("")),
        );
        out.insert(
            "model".to_owned(),
            object.get("model").cloned().unwrap_or_else(|| json!("")),
        );
        if let Some(effort) = object
            .get("reasoning_effort")
            .filter(|value| !value.is_null())
        {
            out.insert("reasoning_effort".to_owned(), effort.clone());
        }
        out.insert(
            "enabled".to_owned(),
            object
                .get("enabled")
                .and_then(Value::as_bool)
                .map(Value::Bool)
                .unwrap_or(Value::Bool(true)),
        );
        Value::Object(out)
    };
    let mut references: Vec<Value> = raw
        .get("reference_models")
        .and_then(Value::as_array)
        .map(|items| items.iter().map(|slot_cfg| slot(Some(slot_cfg))).collect())
        .unwrap_or_default();
    if references.is_empty() {
        references = vec![
            json!({"provider": "openai-codex", "model": "gpt-6.1-sol", "enabled": true}),
            json!({"provider": "openrouter", "model": "deepseek/deepseek-v4-pro", "enabled": true}),
        ];
    }
    let aggregator = match raw.get("aggregator") {
        Some(value)
            if value
                .get("model")
                .and_then(Value::as_str)
                .map(|v| !v.is_empty())
                .unwrap_or(false) =>
        {
            slot(Some(value))
        }
        _ => {
            json!({"provider": "openrouter", "model": "anthropic/claude-opus-4.8", "enabled": true})
        }
    };
    let mut out = Map::new();
    out.insert("reference_models".to_owned(), Value::Array(references));
    out.insert("aggregator".to_owned(), aggregator);
    for key in [
        "reference_temperature",
        "aggregator_temperature",
        "reference_timeout",
        "fanout",
    ] {
        if let Some(value) = raw.get(key).filter(|value| !value.is_null()) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out.insert(
        "degraded_reference_policy".to_owned(),
        json!(raw
            .get("degraded_reference_policy")
            .and_then(Value::as_str)
            .filter(|value| matches!(*value, "loud" | "silent"))
            .unwrap_or("loud")),
    );
    out.insert(
        "enabled".to_owned(),
        json!(raw.get("enabled").and_then(Value::as_bool).unwrap_or(true)),
    );
    Value::Object(out)
}

fn normalize_moa(raw: &Value) -> Value {
    let mut presets = Map::new();
    if let Some(map) = raw.get("presets").and_then(Value::as_object) {
        for (name, preset) in map {
            let name = name.trim();
            if !name.is_empty() {
                presets.insert(name.to_owned(), normalize_preset(preset));
            }
        }
    }
    if presets.is_empty() {
        presets.insert("default".to_owned(), normalize_preset(raw));
    }
    let default_name = raw
        .get("default_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .map(str::to_owned)
        .or_else(|| presets.keys().next().cloned())
        .unwrap_or_else(|| "default".to_owned());
    let active_name = raw
        .get("active_preset")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| presets.contains_key(*name))
        .unwrap_or("")
        .to_owned();
    let default_preset = presets
        .get(&default_name)
        .cloned()
        .unwrap_or_else(|| json!({}));
    let mut out = Map::new();
    out.insert("default_preset".to_owned(), json!(default_name));
    out.insert("active_preset".to_owned(), json!(active_name));
    out.insert("presets".to_owned(), Value::Object(presets));
    for key in [
        "reference_models",
        "aggregator",
        "reference_temperature",
        "aggregator_temperature",
        "reference_timeout",
        "degraded_reference_policy",
        "fanout",
        "enabled",
    ] {
        if let Some(value) = default_preset.get(key) {
            out.insert(key.to_owned(), value.clone());
        }
    }
    out.insert(
        "privacy_filter".to_owned(),
        json!(raw
            .get("privacy_filter")
            .and_then(Value::as_str)
            .unwrap_or("none")),
    );
    Value::Object(out)
}

fn moa(request: &Request, home: &ProfileHome) -> Response {
    match request.method.as_str() {
        "GET" | "HEAD" => {
            let raw = config_file(home)
                .get("moa")
                .cloned()
                .unwrap_or_else(|| json!({}));
            Response::json(200, &normalize_moa(&raw))
        }
        "PUT" | "POST" => {
            let body = match json_body(request) {
                Ok(body) => body,
                Err(response) => return response,
            };
            let body = body.as_object().cloned().unwrap_or_default();
            let mut normalized = normalize_moa(&Value::Object(body));
            if let Some(existing) = config_file(home)
                .get("moa")
                .and_then(|moa| moa.get("privacy_filter"))
            {
                normalized
                    .as_object_mut()
                    .expect("object")
                    .insert("privacy_filter".to_owned(), existing.clone());
            }
            if let Err(error) = config_set(home, "moa", normalized.clone()) {
                return detail(500, error);
            }
            let mut response = normalized.as_object().cloned().unwrap_or_default();
            response.insert("ok".to_owned(), json!(true));
            Response::json(200, &Value::Object(response))
        }
        _ => detail(405, "Method Not Allowed"),
    }
}

fn set_model(request: &Request, home: &ProfileHome) -> Response {
    if let Err(response) = require_method(request, &["POST"]) {
        return response;
    }
    let body = match json_body(request) {
        Ok(body) => body,
        Err(response) => return response,
    };
    let scope = body
        .get("scope")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let provider = body
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let base_url = body
        .get("base_url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let task = body
        .get("task")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !matches!(scope.as_str(), "main" | "auxiliary") {
        return detail(400, "scope must be 'main' or 'auxiliary'");
    }
    if scope == "auxiliary" && !AUX_TASK_SLOTS.contains(&task.as_str()) {
        return detail(400, format!("Unknown auxiliary task: {task}"));
    }
    if model.is_empty() && scope == "main" {
        return detail(400, "model is required");
    }
    if scope == "main" {
        return match set_main_model(home, &body) {
            Ok(value) => Response::json(200, &value),
            Err((status, message)) => detail(status, message),
        };
    }
    let prefix = format!("auxiliary.{task}");
    if !provider.is_empty() {
        if let Err(error) = config_set(home, &format!("{prefix}.provider"), json!(provider)) {
            return detail(500, error);
        }
    }
    if let Err(error) = config_set(home, &format!("{prefix}.model"), json!(model)) {
        return detail(500, error);
    }
    if !base_url.is_empty() {
        if let Err(error) = config_set(home, &format!("{prefix}.base_url"), json!(base_url)) {
            return detail(500, error);
        }
    }
    if let Some(effort) = body.get("reasoning_effort") {
        if effort.is_null() {
            let _ = crate::web_common::config_unset(home, &format!("{prefix}.reasoning_effort"));
        } else if let Err(error) =
            config_set(home, &format!("{prefix}.reasoning_effort"), effort.clone())
        {
            return detail(500, error);
        }
    }
    let _ = config_get(&config_file(home), &prefix);
    Response::json(
        200,
        &json!({"ok": true, "scope": "auxiliary", "task": task, "provider": provider, "model": model}),
    )
}
