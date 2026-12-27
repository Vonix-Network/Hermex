//! Provider endpoint classification and local provider-error logging.
//!
//! A custom endpoint on `https://api.deploy.com/api/v1` is a remote provider even though Hermex
//! performs the HTTP call locally. Earlier errors called every HTTP provider "local provider" and
//! labelled the custom endpoint entry "Local / custom endpoint", which made remote provider
//! failures look like local-model failures. Error messages now carry the real provider id, URL and
//! remote/local scope, and failures are appended to `desktop-bridge.log` with enough context to
//! diagnose them without a debugger.

use serde_json::{json, Value};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderScope {
    Local,
    Remote,
}

impl ProviderScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Remote => "remote",
        }
    }
}

/// True when the endpoint URL names a host other than loopback. Plain `http://` remote URLs are
/// rejected by the transport, but classification still reports their host accurately.
pub fn endpoint_is_remote(base_url: &str) -> bool {
    let raw = base_url.trim();
    if raw.is_empty() {
        return false;
    }
    let rest = raw.split_once("://").map(|(_, rest)| rest).unwrap_or(raw);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let hostport = authority.rsplit('@').next().unwrap_or(authority);
    let host = if hostport.starts_with('[') {
        hostport
            .split(']')
            .next()
            .map(|host| host.trim_start_matches('['))
            .unwrap_or(hostport)
    } else {
        hostport.split(':').next().unwrap_or(hostport)
    }
    .to_ascii_lowercase();
    if host.is_empty() {
        return false;
    }
    !(host == "localhost"
        || host == "::1"
        || host == "0.0.0.0"
        || host.starts_with("127.")
        || host.ends_with(".localhost"))
}

/// Classify a configured provider route as local or remote. Hosted catalog providers are remote;
/// loopback endpoints (Ollama, LM Studio, local vLLM, fixtures) are local.
pub fn provider_scope(provider: &str, base_url: &str) -> ProviderScope {
    let base = base_url.trim();
    if !base.is_empty() {
        return if endpoint_is_remote(base) {
            ProviderScope::Remote
        } else {
            ProviderScope::Local
        };
    }
    let id = provider
        .trim()
        .strip_prefix("custom:")
        .unwrap_or(provider.trim())
        .to_ascii_lowercase();
    match id.as_str() {
        "mock" | "local" | "ollama" | "ollama-cloud" | "lmstudio" => ProviderScope::Local,
        _ => ProviderScope::Remote,
    }
}

/// Prefix a provider error with its real route so a remote provider is never reported as local.
/// `"provider returned HTTP status 503"` for `deploy` at `https://api.deploy.com/api/v1` becomes
/// `"remote provider \"deploy\" (https://api.deploy.com/api/v1) returned HTTP status 503"`.
pub fn format_provider_error(provider: &str, base_url: &str, message: &str) -> String {
    let scope = provider_scope(provider, base_url);
    let id = provider
        .trim()
        .strip_prefix("custom:")
        .unwrap_or(provider.trim());
    let name = if id.is_empty() { "custom" } else { id };
    let base = base_url.trim();
    let target = if base.is_empty() {
        String::new()
    } else {
        format!(" ({base})")
    };
    let normalized = message
        .strip_prefix("local provider ")
        .map(|rest| format!("provider {rest}"))
        .unwrap_or_else(|| message.to_owned());
    if let Some(rest) = normalized.strip_prefix("provider ") {
        format!("{} provider \"{name}\"{target} {rest}", scope.as_str())
    } else {
        format!(
            "{} provider \"{name}\"{target}: {normalized}",
            scope.as_str()
        )
    }
}

/// HTTP status carried by a provider error message, when present.
pub fn status_from_message(message: &str) -> Option<u16> {
    for needle in ["HTTP status ", "HTTP "] {
        if let Some(rest) = message.split_once(needle).map(|(_, rest)| rest) {
            let digits: String = rest
                .chars()
                .take_while(|character| character.is_ascii_digit())
                .collect();
            if digits.len() == 3 {
                if let Ok(status) = digits.parse::<u16>() {
                    if (100..=999).contains(&status) {
                        return Some(status);
                    }
                }
            }
        }
    }
    None
}

pub fn append_log(profile_home: &Path, entry: &Value) {
    let _ = std::fs::create_dir_all(profile_home);
    let path = profile_home.join("desktop-bridge.log");
    if let Ok(metadata) = std::fs::metadata(&path) {
        if metadata.len() > 512 * 1024 {
            let rotated = profile_home.join("desktop-bridge.log.1");
            let _ = std::fs::rename(&path, rotated);
        }
    }
    let line = format!("{entry}\n");
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = file.write_all(line.as_bytes());
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

/// Append one failed provider turn to the profile's `desktop-bridge.log`.
#[allow(clippy::too_many_arguments)]
pub fn log_provider_error(
    profile_home: &Path,
    profile: &str,
    session_id: &str,
    durable_session_id: &str,
    provider: &str,
    model: &str,
    base_url: &str,
    reason: &str,
    scope: ProviderScope,
    status: Option<u16>,
    visible_message: &str,
    raw_message: &str,
) {
    let entry = json!({
        "at": now_millis(),
        "kind": "provider-error",
        "message": visible_message,
        "profile": profile,
        "session_id": session_id,
        "durable_session_id": durable_session_id,
        "provider": provider,
        "model": model,
        "provider_scope": scope.as_str(),
        "base_url": base_url,
        "reason": reason,
        "status": status,
        "detail": raw_message,
    });
    append_log(profile_home, &entry);
}

/// Append a custom-endpoint probe failure (Settings Test or model discovery).
pub fn log_endpoint_error(
    profile_home: &Path,
    endpoint_id: &str,
    name: &str,
    base_url: &str,
    transport: &str,
    message: &str,
    status: Option<u16>,
) {
    let scope = if endpoint_is_remote(base_url) {
        ProviderScope::Remote
    } else {
        ProviderScope::Local
    };
    let entry = json!({
        "at": now_millis(),
        "kind": "provider-endpoint-error",
        "message": format!("{} provider \"{}\" ({}) {message}", scope.as_str(), if name.is_empty() { endpoint_id } else { name }, base_url),
        "endpoint_id": endpoint_id,
        "endpoint_name": name,
        "provider_scope": scope.as_str(),
        "base_url": base_url,
        "transport_checked": transport,
        "status": status,
        "detail": message,
    });
    append_log(profile_home, &entry);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_custom_endpoint_is_classified_and_labelled_remote() {
        assert!(endpoint_is_remote("https://api.deploy.com/api/v1"));
        assert!(!endpoint_is_remote("http://127.0.0.1:9350/v1"));
        assert!(!endpoint_is_remote("http://localhost:11434/v1"));
        assert_eq!(
            provider_scope("deploy", "https://api.deploy.com/api/v1"),
            ProviderScope::Remote
        );
        assert_eq!(
            provider_scope("ollama", "http://127.0.0.1:11434/v1"),
            ProviderScope::Local
        );
        let formatted = format_provider_error(
            "deploy",
            "https://api.deploy.com/api/v1",
            "provider returned HTTP status 503",
        );
        assert_eq!(
            formatted,
            "remote provider \"deploy\" (https://api.deploy.com/api/v1) returned HTTP status 503"
        );
        assert!(!formatted.contains("local provider"));
        assert_eq!(status_from_message(&formatted), Some(503));
    }

    #[test]
    fn provider_error_log_has_route_context() {
        let root = std::env::temp_dir().join(format!(
            "hermex-provider-log-{}-{}",
            std::process::id(),
            now_millis()
        ));
        log_provider_error(
            &root,
            "default",
            "session-1",
            "durable-1",
            "deploy",
            "zai-org/glm-5.3-flash",
            "https://api.deploy.com/api/v1",
            "provider_error",
            ProviderScope::Remote,
            Some(503),
            "remote provider \"deploy\" (https://api.deploy.com/api/v1) returned HTTP status 503",
            "provider returned HTTP status 503",
        );
        let text = std::fs::read_to_string(root.join("desktop-bridge.log")).unwrap();
        let line: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(line["kind"], "provider-error");
        assert_eq!(line["provider"], "deploy");
        assert_eq!(line["provider_scope"], "remote");
        assert_eq!(line["status"], 503);
        assert_eq!(line["base_url"], "https://api.deploy.com/api/v1");
        assert_eq!(line["model"], "zai-org/glm-5.3-flash");
        let _ = std::fs::remove_dir_all(root);
    }
}
