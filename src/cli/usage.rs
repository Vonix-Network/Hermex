//! `hermex usage`: account rate-limit windows for Codex / Anthropic / OpenRouter.

use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider::auth::HttpOAuthTransport;
use crate::provider::runtime as provider_runtime;
use clap::Args;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Args)]
pub struct UsageArgs {
    /// Provider to query (default: the configured provider)
    #[arg(long)]
    pub provider: Option<String>,
    /// Emit the stable JSON snapshot document
    #[arg(long)]
    pub json: bool,
}

pub struct UsageWindow {
    pub label: String,
    pub used_percent: f64,
    pub resets_at: Option<String>,
    pub detail: Option<String>,
}

pub struct UsageSnapshot {
    pub provider: String,
    pub source: String,
    pub title: String,
    pub plan: Option<String>,
    pub windows: Vec<UsageWindow>,
    pub details: Vec<String>,
    pub unavailable_reason: Option<String>,
}

fn configured_provider(home: &ProfileHome) -> Option<String> {
    let config_value = config::load(home, false).ok()?;
    config::get(&config_value, "model.provider")
        .and_then(serde_yaml::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| provider_runtime::canonical_provider(value))
}

fn get_json(url: &str, headers: &[(String, String)]) -> Result<Value, AppError> {
    let http = HttpOAuthTransport;
    let response = http
        .get_with_headers(url, headers, Duration::from_secs(15))
        .map_err(|error| AppError::Provider(format!("usage fetch failed: {error}")))?;
    if response.status != 200 {
        let body = String::from_utf8_lossy(&response.body);
        return Err(AppError::Provider(format!(
            "usage endpoint returned HTTP {}: {}",
            response.status,
            body.trim().chars().take(200).collect::<String>()
        )));
    }
    serde_json::from_slice(&response.body)
        .map_err(|_| AppError::Provider("usage endpoint returned non-JSON".into()))
}

fn number(value: Option<&Value>) -> Option<f64> {
    value.and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_u64().map(|n| n as f64))
            .or_else(|| {
                value
                    .as_str()
                    .and_then(|text| text.trim().parse::<f64>().ok())
            })
    })
}

fn reset_string(value: Option<&Value>) -> Option<String> {
    let value = value?;
    if let Some(number) = value.as_i64() {
        let seconds = if number > 100_000_000_000 {
            number / 1000
        } else {
            number
        };
        return chrono::DateTime::from_timestamp(seconds, 0)
            .map(|time| time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    }
    value.as_str().map(str::to_owned)
}

fn codex_usage(home: &ProfileHome) -> Result<Option<UsageSnapshot>, AppError> {
    let base = provider_runtime::default_base_url("openai-codex")
        .unwrap_or_else(|| "https://chatgpt.com/backend-api/codex".to_owned());
    let (key, mut headers) = match provider_runtime::resolve_auth(home, "openai-codex", &base) {
        Ok((Some(key), headers)) => (key, headers),
        Ok((None, _)) | Err(_) => return Ok(None),
    };
    headers.retain(|(name, _)| {
        !name.eq_ignore_ascii_case("authorization") && !name.eq_ignore_ascii_case("host")
    });
    headers.push(("Authorization".to_owned(), format!("Bearer {key}")));
    headers.push(("Accept".to_owned(), "application/json".to_owned()));
    let url = format!("{}/usage", base.trim_end_matches('/'));
    let payload = match get_json(&url, &headers) {
        Ok(value) => value,
        Err(error) => {
            return Ok(Some(UsageSnapshot {
                provider: "openai-codex".into(),
                source: "usage_api".into(),
                title: "ChatGPT / Codex".into(),
                plan: None,
                windows: Vec::new(),
                details: Vec::new(),
                unavailable_reason: Some(error.to_string()),
            }))
        }
    };
    let rate_limit = payload.get("rate_limit").cloned().unwrap_or(Value::Null);
    let mut windows = Vec::new();
    for (key_name, fallback) in [
        ("primary_window", "Session"),
        ("secondary_window", "Weekly"),
    ] {
        let Some(window) = rate_limit.get(key_name) else {
            continue;
        };
        let Some(used) = number(window.get("used_percent")) else {
            continue;
        };
        let label = number(window.get("limit_window_seconds"))
            .map(|seconds| match seconds as u64 {
                18000 => "Session".to_owned(),
                604800 => "Weekly".to_owned(),
                _ => fallback.to_owned(),
            })
            .unwrap_or_else(|| fallback.to_owned());
        windows.push(UsageWindow {
            label,
            used_percent: used,
            resets_at: reset_string(window.get("reset_at")),
            detail: None,
        });
    }
    let mut details = Vec::new();
    let banked = payload
        .get("rate_limit_reset_credits")
        .and_then(|value| value.get("available_count"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if banked > 0 {
        details.push(format!(
            "You have {banked} reset{} banked - use /usage reset to activate",
            if banked == 1 { "" } else { "s" }
        ));
    }
    if let Some(balance) = payload
        .get("credits")
        .and_then(|credits| credits.get("balance"))
        .and_then(|value| number(Some(value)))
    {
        if payload
            .get("credits")
            .and_then(|credits| credits.get("has_credits"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            details.push(format!("Credits balance: ${balance:.2}"));
        }
    }
    let plan = payload
        .get("plan_type")
        .and_then(Value::as_str)
        .map(|value| {
            let mut chars = value.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                None => String::new(),
            }
        });
    Ok(Some(UsageSnapshot {
        provider: "openai-codex".into(),
        source: "usage_api".into(),
        title: "ChatGPT / Codex".into(),
        plan,
        windows,
        details,
        unavailable_reason: None,
    }))
}

fn anthropic_usage(home: &ProfileHome) -> Result<Option<UsageSnapshot>, AppError> {
    let mut token = std::env::var("CLAUDE_CODE_OAUTH_TOKEN")
        .ok()
        .or_else(|| std::env::var("ANTHROPIC_TOKEN").ok())
        .unwrap_or_default();
    if token.trim().is_empty() {
        if let Ok(text) = std::fs::read_to_string(home.home.join("auth.json")) {
            if let Ok(store) = serde_json::from_str::<Value>(&text) {
                token = store
                    .get("providers")
                    .and_then(|providers| providers.get("anthropic"))
                    .and_then(|state| {
                        state.get("access_token").or_else(|| {
                            state
                                .get("tokens")
                                .and_then(|tokens| tokens.get("access_token"))
                        })
                    })
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
            }
        }
    }
    if token.trim().is_empty() {
        return Ok(None);
    }
    if !token.trim().starts_with("sk-ant-oat") && !token.trim().starts_with("sk-ant-") {
        // API keys do not answer the OAuth usage endpoint.
        return Ok(Some(UsageSnapshot {
            provider: "anthropic".into(),
            source: "oauth_usage_api".into(),
            title: "Anthropic Account".into(),
            plan: None,
            windows: Vec::new(),
            details: Vec::new(),
            unavailable_reason: Some(
                "Anthropic account limits are only available for OAuth-backed Claude accounts."
                    .into(),
            ),
        }));
    }
    let headers = vec![
        (
            "Authorization".to_owned(),
            format!("Bearer {}", token.trim()),
        ),
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
        ("User-Agent".to_owned(), "claude-code/2.1.0".to_owned()),
    ];
    let payload = match get_json("https://api.anthropic.com/api/oauth/usage", &headers) {
        Ok(value) => value,
        Err(error) => {
            return Ok(Some(UsageSnapshot {
                provider: "anthropic".into(),
                source: "oauth_usage_api".into(),
                title: "Anthropic Account".into(),
                plan: None,
                windows: Vec::new(),
                details: Vec::new(),
                unavailable_reason: Some(error.to_string()),
            }))
        }
    };
    let mut windows = Vec::new();
    for (key, label) in [
        ("five_hour", "Current session"),
        ("seven_day", "Current week"),
        ("seven_day_opus", "Opus week"),
        ("seven_day_sonnet", "Sonnet week"),
    ] {
        let Some(window) = payload.get(key) else {
            continue;
        };
        let Some(utilization) = number(window.get("utilization")) else {
            continue;
        };
        windows.push(UsageWindow {
            label: label.to_owned(),
            used_percent: (utilization * 100.0).clamp(0.0, 100.0),
            resets_at: window
                .get("resets_at")
                .and_then(Value::as_str)
                .map(str::to_owned),
            detail: None,
        });
    }
    let mut details = Vec::new();
    if let Some(extra) = payload.get("extra_usage") {
        if extra
            .get("is_enabled")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            if let (Some(used), Some(limit)) = (
                number(extra.get("used_credits")),
                number(extra.get("monthly_limit")),
            ) {
                details.push(format!(
                    "Extra usage: {used:.2} / {limit:.2} {}",
                    extra
                        .get("currency")
                        .and_then(Value::as_str)
                        .unwrap_or("USD")
                ));
            }
        }
    }
    Ok(Some(UsageSnapshot {
        provider: "anthropic".into(),
        source: "oauth_usage_api".into(),
        title: "Anthropic Account".into(),
        plan: None,
        windows,
        details,
        unavailable_reason: None,
    }))
}

fn openrouter_usage(home: &ProfileHome) -> Result<Option<UsageSnapshot>, AppError> {
    let base = provider_runtime::default_base_url("openrouter")
        .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_owned());
    let (key, _) = match provider_runtime::resolve_auth(home, "openrouter", &base) {
        Ok((Some(key), headers)) => (key, headers),
        _ => return Ok(None),
    };
    let headers = vec![
        ("Authorization".to_owned(), format!("Bearer {key}")),
        ("Accept".to_owned(), "application/json".to_owned()),
    ];
    let credits_url = format!("{}/credits", base.trim_end_matches('/'));
    let credits = match get_json(&credits_url, &headers) {
        Ok(value) => value.get("data").cloned().unwrap_or(Value::Null),
        Err(error) => {
            return Ok(Some(UsageSnapshot {
                provider: "openrouter".into(),
                source: "openrouter_api".into(),
                title: "OpenRouter".into(),
                plan: None,
                windows: Vec::new(),
                details: Vec::new(),
                unavailable_reason: Some(error.to_string()),
            }))
        }
    };
    let total_credits = number(credits.get("total_credits")).unwrap_or(0.0);
    let total_usage = number(credits.get("total_usage")).unwrap_or(0.0);
    let mut windows = Vec::new();
    if total_credits > 0.0 {
        windows.push(UsageWindow {
            label: "Credits".into(),
            used_percent: ((total_usage / total_credits) * 100.0).clamp(0.0, 100.0),
            resets_at: None,
            detail: Some(format!(
                "${total_usage:.2} used of ${total_credits:.2} purchased"
            )),
        });
    }
    let key_url = format!("{}/key", base.trim_end_matches('/'));
    let mut details = Vec::new();
    if let Ok(key_data) = get_json(&key_url, &headers) {
        if let Some(limit) = number(key_data.get("data").and_then(|data| data.get("limit"))) {
            if let Some(usage) = number(key_data.get("data").and_then(|data| data.get("usage"))) {
                details.push(format!("Key limit: ${usage:.2} used of ${limit:.2}"));
            }
        }
    }
    Ok(Some(UsageSnapshot {
        provider: "openrouter".into(),
        source: "openrouter_api".into(),
        title: "OpenRouter".into(),
        plan: None,
        windows,
        details,
        unavailable_reason: None,
    }))
}

fn render_human(snapshot: &UsageSnapshot) -> String {
    let mut output = format!("{} ({})\n", snapshot.title, snapshot.provider);
    if let Some(plan) = &snapshot.plan {
        output.push_str(&format!("  Plan: {plan}\n"));
    }
    if let Some(reason) = &snapshot.unavailable_reason {
        output.push_str(&format!("  Unavailable: {reason}\n"));
    }
    for window in &snapshot.windows {
        output.push_str(&format!(
            "  {:<16} {:.0}% used\n",
            window.label, window.used_percent
        ));
        if let Some(reset) = &window.resets_at {
            output.push_str(&format!("  {:<16} resets at {reset}\n", ""));
        }
        if let Some(detail) = &window.detail {
            output.push_str(&format!("  {:<16} {detail}\n", ""));
        }
    }
    for detail in &snapshot.details {
        output.push_str(&format!("  {detail}\n"));
    }
    output
}

pub fn usage_command(home: &ProfileHome, args: UsageArgs) -> Result<String, AppError> {
    let provider =
        match args
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(provider_runtime::canonical_provider)
            .or_else(|| configured_provider(home))
        {
            Some(provider) => provider,
            None => return Err(AppError::InvalidInput(
                "No provider is configured. Pass --provider <slug> or configure a model provider."
                    .into(),
            )),
        };
    let snapshot = match provider.as_str() {
        "openai-codex" => codex_usage(home)?,
        "anthropic" => anthropic_usage(home)?,
        "openrouter" => openrouter_usage(home)?,
        other => {
            return Err(AppError::Provider(format!(
                "No account usage available for provider '{other}': the provider has no usage endpoint."
            )))
        }
    };
    let Some(snapshot) = snapshot else {
        return Err(AppError::Provider(format!(
            "No account usage available for provider '{provider}': no credential is configured for it."
        )));
    };
    if args.json {
        let document = json!({
            "provider": snapshot.provider,
            "source": snapshot.source,
            "title": snapshot.title,
            "plan": snapshot.plan,
            "fetched_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            "windows": snapshot.windows.iter().map(|window| json!({
                "label": window.label,
                "used_percent": window.used_percent,
                "resets_at": window.resets_at,
                "detail": window.detail,
            })).collect::<Vec<_>>(),
            "details": snapshot.details,
            "unavailable_reason": snapshot.unavailable_reason,
        });
        return Ok(format!(
            "{}\n",
            serde_json::to_string_pretty(&document).unwrap()
        ));
    }
    if snapshot.windows.is_empty() && snapshot.details.is_empty() {
        if let Some(reason) = snapshot.unavailable_reason.as_deref() {
            return Err(AppError::Provider(format!(
                "No account usage available for provider '{}': {}.",
                snapshot.provider, reason
            )));
        }
    }
    Ok(render_human(&snapshot))
}
