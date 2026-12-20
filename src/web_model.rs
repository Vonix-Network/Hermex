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
        // Preserve existing model keys while setting the primary model.
        let mut cfg = config_file(home);
        if !cfg.is_object() {
            cfg = json!({});
        }
        let model_section = cfg
            .as_object_mut()
            .expect("object")
            .entry("model")
            .or_insert_with(|| json!({}));
        if !model_section.is_object() {
            *model_section = json!({});
        }
        model_section
            .as_object_mut()
            .expect("object")
            .insert("default".to_owned(), json!(model));
        if !provider.is_empty() {
            model_section
                .as_object_mut()
                .expect("object")
                .insert("provider".to_owned(), json!(provider));
        }
        if !base_url.is_empty() {
            model_section
                .as_object_mut()
                .expect("object")
                .insert("base_url".to_owned(), json!(base_url));
        }
        if let Err(error) = crate::web_common::write_config_file(home, &cfg) {
            return detail(500, error);
        }
        if let Some(effort) = body.get("reasoning_effort").and_then(Value::as_str) {
            let _ = config_set(home, "model.reasoning_effort", json!(effort));
        }
        return Response::json(
            200,
            &json!({"ok": true, "scope": "main", "provider": provider, "model": model}),
        );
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
