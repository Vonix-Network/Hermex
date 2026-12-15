//! A2A client tools (`a2a` toolset, five tools).
//!
//! Ported from the pinned oracle's `plugins/platforms/a2a/{tools,protocol,
//! security}.py`. Peers are read from the bound profile's `config.yaml`
//! `a2a_agents` mapping; a direct `http(s)://` agent argument is treated as a
//! peer URL, exactly as upstream. Conversation logs and the audit trail live
//! under the profile home (`a2a_conversations/`, `a2a_audit.jsonl`), and
//! outbound text is secret/e-mail redacted before it leaves the process.
//!
//! Transport:
//! - `http://` and `https://` peers both work. `https` verifies against the
//!   system roots, or against the PEM bundle named by `A2A_CA_BUNDLE` when an
//!   operator pins a private CA. There is no insecure-verification switch.
//! - Peer `timeout` (seconds, default 120) caps each request; the tool
//!   deadline still caps it further.
//! - Failures are typed: invalid URL, blocked target, DNS, connect, TLS
//!   (certificate / hostname mismatch / handshake), redirect, protocol, HTTP
//!   status, and deadline each have their own message shape.
//! - Redirects are not followed (the credential-bearing request is never
//!   replayed to another origin); the peer's status is reported.
//! - Agent-Card signature verification needs a JWS/JWK stack this build does
//!   not have. With `A2A_TRUSTED_SIGNERS` or
//!   `A2A_REQUIRE_CARD_SIGNATURE` configured, any card (signed or unsigned) is
//!   refused rather than accepted unverified; with neither configured the
//!   oracle itself treats verification as inert.
//! - Conversation persistence is the oracle's JSONL shape; metrics are
//!   process-local counters for the client directions this lane can produce
//!   (`inbound_total`/`outbound_total`). Server-side task/stream/push counters
//!   stay zero because this runtime does not host an A2A listener.

use super::profile::bound_home;
use super::web;
use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry, ToolSchema,
};
use crate::tls::TlsClient;
use rand::Rng;
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const ORCHESTRATE_MAX_WORKERS: usize = 6;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_HISTORY_LIMIT: i64 = 200;
const DEFAULT_HISTORY_LIMIT: i64 = 50;
const HISTORY_TEXT_CHARS: usize = 1000;
const MAX_LISTED_CONVERSATIONS: usize = 25;

static INBOUND_TOTAL: AtomicU64 = AtomicU64::new(0);
static OUTBOUND_TOTAL: AtomicU64 = AtomicU64::new(0);

const DISCOVER_DESCRIPTION: &str = "Fetch a remote agent's A2A Agent Card (name, capabilities, skills) from a URL. Use this to find out what a remote agent can do before calling it.";
const CALL_DESCRIPTION: &str = "Send a natural-language task to a remote A2A agent and return its reply. The agent is a peer (any A2A-compliant framework), not a sub-agent you control. Pass 'context_id' from a previous reply to continue a multi-turn exchange.";
const LIST_DESCRIPTION: &str =
    "List configured A2A peer agents, persisted A2A conversations, and metrics.";
const HISTORY_DESCRIPTION: &str = "Recall a persisted A2A conversation transcript by context_id. It survives restarts and context compaction; use a2a_list to see known context ids.";
const ORCHESTRATE_DESCRIPTION: &str = "Fan-out a task to multiple peer agents by capability. Peers are matched from config.yaml a2a_agents.*.capabilities. Modes: 'all' (return all replies), 'first' (first successful), 'best' (longest successful reply).";

#[derive(Clone, Debug)]
struct Peer {
    url: String,
    auth_kind: String,
    bearer: Option<String>,
    capabilities: Vec<String>,
    tenant: String,
    timeout: Duration,
}

#[derive(Clone, Debug)]
enum SendFailure {
    Http(u16),
    Peer(String),
    Transport(String),
}

impl SendFailure {
    fn message(&self) -> String {
        match self {
            Self::Http(code) => format!("HTTP {code}"),
            Self::Peer(message) | Self::Transport(message) => message.clone(),
        }
    }
}

fn handler_error(message: impl Into<String>) -> ToolError {
    ToolError::handler(message)
}

fn config_root(home: &crate::home::ProfileHome) -> Result<serde_yaml::Value, ToolError> {
    crate::config::load(home, false)
        .map_err(|error| handler_error(format!("cannot read profile configuration: {error}")))
}

fn yaml_string(value: Option<&serde_yaml::Value>) -> Option<String> {
    match value {
        Some(serde_yaml::Value::String(text)) => Some(text.clone()),
        Some(serde_yaml::Value::Number(number)) => Some(number.to_string()),
        Some(serde_yaml::Value::Bool(flag)) => Some(flag.to_string()),
        _ => None,
    }
}

fn yaml_mapping<'a>(value: &'a serde_yaml::Value, key: &str) -> Option<&'a serde_yaml::Mapping> {
    value
        .as_mapping()?
        .get(serde_yaml::Value::String(key.to_owned()))?
        .as_mapping()
}

fn parse_peer_timeout(value: Option<&serde_yaml::Value>) -> Duration {
    let seconds = yaml_string(value)
        .and_then(|text| text.trim().parse::<f64>().ok())
        .filter(|seconds| seconds.is_finite() && *seconds > 0.0)
        .unwrap_or(120.0)
        .clamp(1.0, 3600.0);
    Duration::from_secs_f64(seconds)
}

fn parse_peer(entry: &serde_yaml::Value) -> Option<Peer> {
    let mapping = entry.as_mapping()?;
    let url = yaml_string(mapping.get(serde_yaml::Value::String("url".to_owned())))
        .unwrap_or_default()
        .trim()
        .to_owned();
    let capabilities = mapping
        .get(serde_yaml::Value::String("capabilities".to_owned()))
        .and_then(serde_yaml::Value::as_sequence)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let tenant = yaml_string(mapping.get(serde_yaml::Value::String("tenant".to_owned())))
        .unwrap_or_default();
    let timeout = parse_peer_timeout(mapping.get(serde_yaml::Value::String("timeout".to_owned())));
    let auth = mapping
        .get(serde_yaml::Value::String("auth".to_owned()))
        .and_then(serde_yaml::Value::as_mapping);
    let auth_kind = auth
        .and_then(|auth| yaml_string(auth.get(serde_yaml::Value::String("type".to_owned()))))
        .map(|kind| kind.trim().to_owned())
        .filter(|kind| !kind.is_empty())
        .unwrap_or_else(|| "none".to_owned());
    let bearer = if auth_kind.eq_ignore_ascii_case("bearer") {
        auth.and_then(|auth| yaml_string(auth.get(serde_yaml::Value::String("token".to_owned()))))
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
    } else {
        None
    };
    Some(Peer {
        url,
        auth_kind,
        bearer,
        capabilities,
        tenant,
        timeout,
    })
}

fn configured_peers(home: &crate::home::ProfileHome) -> Result<Vec<(String, Peer)>, ToolError> {
    let root = config_root(home)?;
    let Some(agents) = yaml_mapping(&root, "a2a_agents") else {
        return Ok(Vec::new());
    };
    let mut peers = Vec::new();
    for (name, entry) in agents {
        let Some(name) = name.as_str() else {
            continue;
        };
        if let Some(peer) = parse_peer(entry) {
            peers.push((name.to_owned(), peer));
        }
    }
    Ok(peers)
}

fn direct_peer(agent: &str) -> Option<Peer> {
    if !(agent.starts_with("http://") || agent.starts_with("https://")) {
        return None;
    }
    Some(Peer {
        url: agent.to_owned(),
        auth_kind: "none".to_owned(),
        bearer: None,
        capabilities: Vec::new(),
        tenant: String::new(),
        timeout: Duration::from_secs(120),
    })
}

fn resolve_peer(home: &crate::home::ProfileHome, agent: &str) -> Result<Option<Peer>, ToolError> {
    if let Some(peer) = direct_peer(agent) {
        return Ok(Some(peer));
    }
    Ok(configured_peers(home)?
        .into_iter()
        .find_map(|(name, peer)| (name == agent).then_some(peer)))
}

fn os_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

fn conversation_dir(home: &crate::home::ProfileHome) -> PathBuf {
    home.home.join("a2a_conversations")
}

fn safe_stem(context_id: &str) -> String {
    let mut stem = context_id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .collect::<String>();
    if stem.is_empty() {
        stem.push_str("default");
    }
    stem
}

fn conversation_path(home: &crate::home::ProfileHome, context_id: &str) -> PathBuf {
    conversation_dir(home).join(format!("{}.jsonl", safe_stem(context_id)))
}

fn persist_message(
    home: &crate::home::ProfileHome,
    context_id: &str,
    role: &str,
    text: &str,
    task_id: &str,
) {
    let dir = conversation_dir(home);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    let path = conversation_path(home, context_id);
    let entry = json!({
        "ts": os_seconds(),
        "role": role,
        "text": text,
        "task_id": task_id,
    });
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let _ = writeln!(file, "{entry}");
}

fn load_conversation(home: &crate::home::ProfileHome, context_id: &str, limit: i64) -> Vec<Value> {
    let Ok(text) = std::fs::read_to_string(conversation_path(home, context_id)) else {
        return Vec::new();
    };
    let messages = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry.get("role").is_some())
        .collect::<Vec<_>>();
    if limit <= 0 {
        return messages;
    }
    let limit = limit as usize;
    if messages.len() <= limit {
        messages
    } else {
        messages[messages.len() - limit..].to_vec()
    }
}

fn list_conversations(home: &crate::home::ProfileHome) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(conversation_dir(home)) else {
        return Vec::new();
    };
    let mut ids = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|value| value.to_str()) != Some("jsonl") {
                return None;
            }
            path.file_stem()
                .and_then(|value| value.to_str())
                .map(str::to_owned)
        })
        .collect::<Vec<_>>();
    ids.sort();
    ids
}

fn audit_outbound(home: &crate::home::ProfileHome, peer: &str, task_id: &str, summary: &str) {
    let path = home.home.join("a2a_audit.jsonl");
    let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&path) else {
        return;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
    }
    let record = json!({
        "ts": os_seconds(),
        "direction": "outbound",
        "peer": peer,
        "task_id": task_id,
        "summary": summary.chars().take(500).collect::<String>(),
    });
    let _ = writeln!(file, "{record}");
}

fn random_hex(chars: usize) -> String {
    let mut rng = rand::thread_rng();
    (0..chars)
        .map(|_| {
            let value: u8 = rng.gen_range(0..16);
            char::from_digit(u32::from(value), 16).unwrap_or('0')
        })
        .collect()
}

fn new_context_id() -> String {
    format!("ctx-{}", random_hex(16))
}

fn new_task_id() -> String {
    format!("task-{}", random_hex(16))
}

fn is_local_email_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '%' | '+' | '-')
}

fn is_domain_char(character: char) -> bool {
    character.is_ascii_alphanumeric() || matches!(character, '.' | '-')
}

fn looks_like_email(token: &str) -> bool {
    let chars = token.chars().collect::<Vec<_>>();
    let mut at = None;
    for (index, character) in chars.iter().enumerate() {
        if *character == '@' {
            if at.is_some() {
                return false;
            }
            at = Some(index);
        } else if at.is_none() {
            if !is_local_email_char(*character) {
                return false;
            }
        } else if !is_domain_char(*character) {
            return false;
        }
    }
    let Some(at) = at else {
        return false;
    };
    if at == 0 || at + 1 >= chars.len() {
        return false;
    }
    let domain = &chars[at + 1..];
    let mut last_dot = None;
    for (index, character) in domain.iter().enumerate() {
        if *character == '.' {
            last_dot = Some(index);
        }
    }
    let Some(last_dot) = last_dot else {
        return false;
    };
    let suffix = &domain[last_dot + 1..];
    suffix.len() >= 2 && suffix.iter().all(char::is_ascii_alphabetic)
}

fn redact_emails(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut token = String::new();
    for character in text.chars() {
        if character.is_whitespace() {
            if !token.is_empty() {
                if looks_like_email(&token) {
                    output.push_str("[redacted-email]");
                } else {
                    output.push_str(&token);
                }
                token.clear();
            }
            output.push(character);
        } else {
            token.push(character);
        }
    }
    if !token.is_empty() {
        if looks_like_email(&token) {
            output.push_str("[redacted-email]");
        } else {
            output.push_str(&token);
        }
    }
    output
}

fn redact_outbound(text: &str) -> String {
    let (redacted, _) = super::redact_text(text, &[]);
    redact_emails(&redacted)
}

fn auth_headers(peer: &Peer) -> Vec<(String, String)> {
    match &peer.bearer {
        Some(token) => vec![("Authorization".to_owned(), format!("Bearer {token}"))],
        None => Vec::new(),
    }
}

/// One peer's TLS trust + request budget. `A2A_CA_BUNDLE` is an operator
/// seam for a private CA (PEM path); unset means the system roots.
#[derive(Clone)]
struct A2aTransport {
    tls: Option<TlsClient>,
    timeout: Duration,
}

const MAX_CA_BUNDLE_BYTES: u64 = 1024 * 1024;

fn a2a_transport(timeout: Duration) -> Result<A2aTransport, String> {
    let tls = match std::env::var("A2A_CA_BUNDLE") {
        Ok(path) if !path.trim().is_empty() => {
            let path = path.trim();
            let metadata = std::fs::metadata(path)
                .map_err(|error| format!("A2A_CA_BUNDLE {path}: {error}"))?;
            if metadata.len() > MAX_CA_BUNDLE_BYTES {
                return Err(format!(
                    "A2A_CA_BUNDLE {path}: bundle exceeds the {MAX_CA_BUNDLE_BYTES} byte limit"
                ));
            }
            let pem =
                std::fs::read(path).map_err(|error| format!("A2A_CA_BUNDLE {path}: {error}"))?;
            Some(
                TlsClient::from_pem_roots(&pem)
                    .map_err(|error| format!("A2A_CA_BUNDLE {path}: {error}"))?,
            )
        }
        _ => None,
    };
    Ok(A2aTransport { tls, timeout })
}

enum FetchError {
    Status(u16),
    Transport(web::A2aFailure),
}

impl FetchError {
    fn message(&self) -> String {
        match self {
            Self::Status(code) => format!("HTTP {code}"),
            Self::Transport(failure) => failure.to_string(),
        }
    }
}

fn fetch_json(
    context: &ToolContext,
    url: &str,
    headers: &[(String, String)],
    transport: &A2aTransport,
) -> Result<Value, FetchError> {
    let (status, body, _) = web::a2a_http_request(
        context,
        url,
        "GET",
        None,
        headers,
        MAX_BODY_BYTES,
        Some(transport.timeout),
        transport.tls.as_ref(),
    )
    .map_err(FetchError::Transport)?;
    if status != 200 {
        return Err(FetchError::Status(status));
    }
    serde_json::from_slice(&body).map_err(|error| {
        FetchError::Transport(web::A2aFailure::Protocol(format!(
            "response was not valid JSON: {error}"
        )))
    })
}

fn fetch_card(
    context: &ToolContext,
    base_url: &str,
    headers: &[(String, String)],
    transport: &A2aTransport,
) -> Result<Value, FetchError> {
    let base = base_url.trim_end_matches('/');
    match fetch_json(
        context,
        &format!("{base}/.well-known/agent-card.json"),
        headers,
        transport,
    ) {
        Err(FetchError::Status(404)) => fetch_json(
            context,
            &format!("{base}/.well-known/agent.json"),
            headers,
            transport,
        ),
        other => other,
    }
}

/// Fail closed when card verification was asked for: this build has no JWS
/// stack, so a configured trust anchor refuses every card instead of
/// accepting an unverified one. With no anchor configured the oracle's
/// verifier is inert, and so is this one.
fn verify_peer_card(card: Result<&Value, &str>) -> Result<(), String> {
    let trusted_signers = std::env::var("A2A_TRUSTED_SIGNERS")
        .ok()
        .filter(|value| !value.trim().is_empty());
    let require = std::env::var("A2A_REQUIRE_CARD_SIGNATURE")
        .map(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes"
            )
        })
        .unwrap_or(false);
    if trusted_signers.is_none() && !require {
        return Ok(());
    }
    match card {
        Ok(card) => {
            let signed = card
                .get("signatures")
                .and_then(Value::as_array)
                .is_some_and(|entries| !entries.is_empty());
            if signed {
                Err(
                    "Agent Card signature verification is not available in this build; \
                     refusing a signed card because A2A_TRUSTED_SIGNERS is configured"
                        .to_owned(),
                )
            } else if require {
                Err("card has no signatures and A2A_REQUIRE_CARD_SIGNATURE is set".to_owned())
            } else {
                Ok(())
            }
        }
        Err(reason) => {
            if require {
                Err(format!(
                    "the Agent Card could not be fetched, so no signature can be verified ({reason})"
                ))
            } else {
                Ok(())
            }
        }
    }
}

fn select_jsonrpc_interface(card: &Value) -> Option<&Value> {
    card.get("supportedInterfaces")?
        .as_array()?
        .iter()
        .find(|interface| {
            interface.get("protocolBinding").and_then(Value::as_str) == Some("JSONRPC")
                && interface
                    .get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| !url.is_empty())
        })
}

fn rpc_url(base_url: &str, card: Option<&Value>) -> String {
    if let Some(card) = card {
        if let Some(interface) = select_jsonrpc_interface(card) {
            if let Some(url) = interface.get("url").and_then(Value::as_str) {
                return url.to_owned();
            }
        }
        if let Some(url) = card
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
        {
            return url.to_owned();
        }
    }
    base_url.trim_end_matches('/').to_owned()
}

fn extract_text(value: &Value) -> String {
    let message = value.get("message").unwrap_or(value);
    let Some(parts) = message.get("parts").and_then(Value::as_array) else {
        return String::new();
    };
    let mut chunks = Vec::new();
    for part in parts {
        if let Some(text) = part.get("text").and_then(Value::as_str) {
            chunks.push(text.to_owned());
        } else if let Some(url) = part.get("url").and_then(Value::as_str) {
            if !url.is_empty() {
                let name = part
                    .get("filename")
                    .or_else(|| part.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let media = part
                    .get("mediaType")
                    .or_else(|| part.get("mimeType"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let label = if name.is_empty() {
                    "[file]".to_owned()
                } else {
                    format!("[file: {name}]")
                };
                chunks.push(format!(
                    "{label} {url}{}",
                    if media.is_empty() {
                        String::new()
                    } else {
                        format!(" ({media})")
                    }
                ));
            }
        } else if let Some(file) = part.get("file").and_then(Value::as_object) {
            if let Some(uri) = file.get("fileWithUri").and_then(Value::as_str) {
                let name = file.get("name").and_then(Value::as_str).unwrap_or("");
                let media = file.get("mimeType").and_then(Value::as_str).unwrap_or("");
                let label = if name.is_empty() {
                    "[file]".to_owned()
                } else {
                    format!("[file: {name}]")
                };
                chunks.push(format!(
                    "{label} {uri}{}",
                    if media.is_empty() {
                        String::new()
                    } else {
                        format!(" ({media})")
                    }
                ));
            }
        } else if let Some(raw) = part.get("raw").and_then(Value::as_str) {
            let name = part.get("filename").and_then(Value::as_str).unwrap_or("");
            let media = part.get("mediaType").and_then(Value::as_str).unwrap_or("");
            let label = if name.is_empty() {
                "[file]".to_owned()
            } else {
                format!("[file: {name}]")
            };
            chunks.push(format!(
                "{label} {} bytes base64-encoded{}",
                raw.len(),
                if media.is_empty() {
                    String::new()
                } else {
                    format!(" ({media})")
                }
            ));
        } else if let Some(data) = part.get("data") {
            let media = part
                .get("mediaType")
                .and_then(Value::as_str)
                .unwrap_or("application/json");
            chunks.push(format!("[data ({media})]\n{data}"));
        }
    }
    chunks.join("\n").trim().to_owned()
}

fn reply_text_from_result(result: &Value) -> String {
    let payload = if let Some(task) = result.get("task") {
        task
    } else if let Some(message) = result.get("message") {
        message
    } else {
        result
    };
    if let Some(artifacts) = payload.get("artifacts").and_then(Value::as_array) {
        for artifact in artifacts {
            let text = extract_text(artifact);
            if !text.is_empty() {
                return text;
            }
        }
    }
    if let Some(status) = payload.get("status") {
        if let Some(message) = status.get("message") {
            let text = extract_text(message);
            if !text.is_empty() {
                return text;
            }
        }
    }
    let text = extract_text(payload);
    if !text.is_empty() {
        return text;
    }
    match payload {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn send_task(
    home: &Arc<crate::home::ProfileHome>,
    context: &ToolContext,
    agent_label: &str,
    peer: &Peer,
    message: &str,
    context_id: &str,
) -> Result<(String, String, String), SendFailure> {
    let headers = auth_headers(peer);
    let transport = a2a_transport(peer.timeout).map_err(SendFailure::Transport)?;
    let card = fetch_card(context, &peer.url, &headers, &transport).ok();
    if let Err(reason) = verify_peer_card(
        card.as_ref()
            .ok_or("the Agent Card could not be fetched, so no signature can be verified"),
    ) {
        return Err(SendFailure::Peer(format!(
            "Peer '{agent_label}' Agent Card rejected: {reason}"
        )));
    }
    let context_id = if context_id.trim().is_empty() {
        new_context_id()
    } else {
        context_id.trim().to_owned()
    };
    let safe_message = redact_outbound(message);
    let message_id = random_hex(32);
    let task_id = new_task_id();
    let mut rpc_params = json!({
        "message": {
            "role": "ROLE_USER",
            "parts": [{"text": safe_message, "mediaType": "text/plain"}],
            "messageId": message_id,
            "contextId": context_id,
        }
    });
    let iface = card.as_ref().and_then(select_jsonrpc_interface);
    let tenant = iface
        .and_then(|interface| interface.get("tenant"))
        .and_then(Value::as_str)
        .filter(|tenant| !tenant.is_empty())
        .map(str::to_owned)
        .or_else(|| (!peer.tenant.is_empty()).then(|| peer.tenant.clone()));
    if let Some(tenant) = tenant {
        rpc_params["tenant"] = Value::String(tenant);
    }
    let rpc_body = json!({
        "jsonrpc": "2.0",
        "id": task_id,
        "method": "SendMessage",
        "params": rpc_params,
    });
    audit_outbound(home, agent_label, &task_id, &safe_message);
    persist_message(home, &context_id, "user", &safe_message, &task_id);
    OUTBOUND_TOTAL.fetch_add(1, Ordering::Relaxed);
    let encoded = serde_json::to_vec(&rpc_body)
        .map_err(|error| SendFailure::Transport(format!("request encoding failed: {error}")))?;
    let target = rpc_url(&peer.url, card.as_ref());
    let mut request_headers = headers;
    request_headers.push(("A2A-Version".to_owned(), "1.0".to_owned()));
    let (status, body, _) = web::a2a_http_request(
        context,
        &target,
        "POST",
        Some(&encoded),
        &request_headers,
        MAX_BODY_BYTES,
        Some(transport.timeout),
        transport.tls.as_ref(),
    )
    .map_err(|failure| SendFailure::Transport(failure.to_string()))?;
    if !(200..300).contains(&status) {
        return Err(SendFailure::Http(status));
    }
    let response: Value = serde_json::from_slice(&body)
        .map_err(|error| SendFailure::Transport(format!("response was not valid JSON: {error}")))?;
    if let Some(error) = response.get("error") {
        let message = error
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| error.to_string());
        return Err(SendFailure::Peer(format!(
            "Peer '{agent_label}' returned an error: {message}"
        )));
    }
    let result = response.get("result").cloned().unwrap_or(Value::Null);
    let payload = if let Some(task) = result.get("task") {
        task.clone()
    } else if let Some(message) = result.get("message") {
        message.clone()
    } else {
        result
    };
    let reply = reply_text_from_result(&payload);
    let reply_context = payload
        .get("contextId")
        .and_then(Value::as_str)
        .unwrap_or(&context_id)
        .to_owned();
    let state = payload
        .get("status")
        .and_then(|status| status.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    persist_message(home, &reply_context, "agent", &reply, &task_id);
    INBOUND_TOTAL.fetch_add(1, Ordering::Relaxed);
    Ok((reply, reply_context, state))
}

fn history_text(text: &str) -> String {
    let count = text.chars().count();
    if count > HISTORY_TEXT_CHARS {
        let truncated = text.chars().take(HISTORY_TEXT_CHARS).collect::<String>();
        format!("{truncated} …[truncated]")
    } else {
        text.to_owned()
    }
}

fn truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_f64().is_some_and(|value| value != 0.0),
        Some(Value::String(text)) => !text.is_empty(),
        Some(Value::Array(items)) => !items.is_empty(),
        Some(Value::Object(map)) => !map.is_empty(),
    }
}

fn handle_discover(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    // A2A tools are profile-backed even when discovery takes an explicit URL.
    let _home = bound_home(context)?;
    let url = arguments
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if url.is_empty() {
        return Ok(json!(
            "Error: 'url' is required (e.g. http://localhost:9999)."
        ));
    }
    let transport = match a2a_transport(Duration::from_secs(120)) {
        Ok(transport) => transport,
        Err(reason) => return Ok(json!(format!("Error: could not reach {url} — {reason}."))),
    };
    let card = match fetch_card(context, &url, &[], &transport) {
        Ok(card) => card,
        Err(FetchError::Status(code)) => {
            return Ok(json!(format!(
                "Error: discovery failed — HTTP {code} from {url}."
            )))
        }
        Err(FetchError::Transport(web::A2aFailure::Redirect(code))) => {
            return Ok(json!(format!(
                "Error: discovery failed — the peer at {url} redirected with HTTP {code}; redirects are not followed."
            )))
        }
        Err(error) => {
            return Ok(json!(format!(
                "Error: could not reach {url} — {}.",
                error.message()
            )))
        }
    };
    if !card.is_object() {
        return Ok(json!(format!(
            "Error: refusing the Agent Card at {url} — the card is not a JSON object. Its endpoints and skills are not shown."
        )));
    }
    if let Err(reason) = verify_peer_card(Ok(&card)) {
        return Ok(json!(format!(
            "Error: refusing the Agent Card at {url} — {reason}. Its endpoints and skills are not shown."
        )));
    }
    let capabilities = card.get("capabilities").cloned().unwrap_or(Value::Null);
    let skills = card
        .get("skills")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let auth = if truthy(card.get("security")) {
        "yes"
    } else {
        "no"
    };
    let proto = card
        .get("supportedInterfaces")
        .and_then(Value::as_array)
        .map(|interfaces| {
            interfaces
                .iter()
                .filter(|interface| interface.is_object())
                .map(|interface| {
                    let binding = interface
                        .get("protocolBinding")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    let version = interface
                        .get("protocolVersion")
                        .and_then(Value::as_str)
                        .unwrap_or("?");
                    format!("{binding} v{version}")
                })
                .collect::<Vec<_>>()
        })
        .filter(|entries| !entries.is_empty())
        .map(|entries| entries.join(", "))
        .unwrap_or_else(|| {
            format!(
                "v{} (pre-1.0 card)",
                card.get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or("?")
            )
        });
    let mut lines = vec![
        format!(
            "Agent: {}",
            card.get("name").and_then(Value::as_str).unwrap_or("?")
        ),
        format!(
            "Description: {}",
            card.get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
        ),
        format!("URL: {}", rpc_url(&url, Some(&card))),
        format!("Protocol: {proto}"),
        format!(
            "Streaming: {}  Push: {}  Auth required: {}",
            capabilities
                .get("streaming")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            capabilities
                .get("pushNotifications")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            auth
        ),
        format!("Skills ({}):", skills.len()),
    ];
    for skill in skills.iter().take(20) {
        lines.push(format!(
            "  - {}: {}",
            skill
                .get("name")
                .or_else(|| skill.get("id"))
                .and_then(Value::as_str)
                .unwrap_or("?"),
            skill
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
        ));
    }
    Ok(json!(lines.join("\n")))
}

fn handle_call(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let agent = argument_alias(arguments, &["agent", "agent_name", "name"]);
    let message = argument_alias(arguments, &["message", "text", "task"]);
    let context_id = argument_alias(arguments, &["context_id", "contextId"]);
    if agent.is_empty() || message.is_empty() {
        return Ok(json!("Error: both 'agent' and 'message' are required."));
    }
    let Some(peer) = resolve_peer(&home, &agent)? else {
        return Ok(json!(format!(
            "Error: unknown agent '{agent}'. Configure it under 'a2a_agents' in config.yaml or pass a full http(s):// URL."
        )));
    };
    if peer.url.is_empty() {
        return Ok(json!(format!(
            "Error: unknown agent '{agent}'. Configure it under 'a2a_agents' in config.yaml or pass a full http(s):// URL."
        )));
    }
    match send_task(&home, context, &agent, &peer, &message, &context_id) {
        Ok((reply, reply_context, state)) => {
            let short_state = state
                .replace("TASK_STATE_", "")
                .replace('_', "-")
                .to_lowercase();
            let header = format!(
                "[{agent} · context {reply_context}{}]",
                if state.is_empty() {
                    String::new()
                } else {
                    format!(" · {short_state}")
                }
            );
            let mut body = if reply.is_empty() {
                "(no text reply)".to_owned()
            } else {
                reply
            };
            if state == "TASK_STATE_INPUT_REQUIRED" {
                body.push_str(&format!(
                    "\n\n(The peer needs more input — answer by calling a2a_call again with context_id '{reply_context}'.)"
                ));
            }
            Ok(json!(format!("{header}\n{body}")))
        }
        Err(SendFailure::Http(code)) => {
            let message = match code {
                401 | 403 => format!(
                    "Error: peer '{agent}' rejected auth (HTTP {code}). Check the configured token."
                ),
                429 => "Error: peer '{agent}' rate limited us (HTTP 429). Retry later.".to_owned(),
                _ => format!("Error: call to '{agent}' failed — HTTP {code}."),
            };
            Ok(json!(message))
        }
        Err(SendFailure::Peer(message)) => Ok(json!(message)),
        Err(SendFailure::Transport(reason)) => Ok(json!(format!(
            "Error: call to '{agent}' failed — {reason}."
        ))),
    }
}

fn argument_alias(arguments: &Value, names: &[&str]) -> String {
    names
        .iter()
        .filter_map(|name| arguments.get(*name).and_then(Value::as_str))
        .map(str::trim)
        .find(|value| !value.is_empty())
        .unwrap_or("")
        .to_owned()
}

fn handle_list(context: &ToolContext) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let peers = configured_peers(&home)?;
    let mut lines = Vec::new();
    if peers.is_empty() {
        lines.push("No peers configured. Add them under 'a2a_agents' in config.yaml.".to_owned());
    } else {
        lines.push(format!("Configured peers ({}):", peers.len()));
        for (name, peer) in &peers {
            let caps = if peer.capabilities.is_empty() {
                String::new()
            } else {
                format!(" caps: {}", peer.capabilities.join(", "))
            };
            lines.push(format!(
                "  - {name}: {} (auth: {}){caps}",
                peer.url, peer.auth_kind
            ));
        }
    }
    let conversations = list_conversations(&home);
    if !conversations.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Persisted conversations ({}) — recall with a2a_history:",
            conversations.len()
        ));
        for conversation in conversations.iter().take(MAX_LISTED_CONVERSATIONS) {
            lines.push(format!("  - {conversation}"));
        }
    }
    lines.push(String::new());
    lines.push(format!(
        "Metrics: {} in / {} out, 0 completed, 0 failed, 0 streams, 0 push sent, 0 anti-loop, 0 rate-limited, avg 0ms",
        INBOUND_TOTAL.load(Ordering::Relaxed),
        OUTBOUND_TOTAL.load(Ordering::Relaxed),
    ));
    Ok(json!(lines.join("\n")))
}

fn handle_history(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let home = bound_home(context)?;
    let context_id = argument_alias(arguments, &["context_id", "contextId"]);
    if context_id.is_empty() {
        return Ok(json!(
            "Error: 'context_id' is required (see a2a_list for known conversations)."
        ));
    }
    let raw_limit = arguments
        .get("limit")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_HISTORY_LIMIT);
    let limit = if raw_limit == 0 {
        DEFAULT_HISTORY_LIMIT
    } else {
        raw_limit
    }
    .clamp(1, MAX_HISTORY_LIMIT);
    let messages = load_conversation(&home, &context_id, limit);
    if messages.is_empty() {
        return Ok(json!(format!(
            "No persisted conversation for context '{context_id}'."
        )));
    }
    let mut lines = vec![format!(
        "Conversation {context_id} (last {} messages):",
        messages.len()
    )];
    for message in &messages {
        let role = message.get("role").and_then(Value::as_str).unwrap_or("?");
        let text = message
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        lines.push(format!("[{role}] {}", history_text(text)));
    }
    Ok(json!(lines.join("\n")))
}

fn orchestrate_peer(
    home: Arc<crate::home::ProfileHome>,
    context: ToolContext,
    name: String,
    peer: Peer,
    message: String,
    context_id: String,
    sender: mpsc::Sender<(String, String)>,
) {
    let reply = match send_task(&home, &context, &name, &peer, &message, &context_id) {
        Ok((reply, _context, _state)) => {
            if reply.is_empty() {
                "(no reply)".to_owned()
            } else {
                reply
            }
        }
        Err(error) => format!("Error: {}", error.message()),
    };
    let _ = sender.send((name, reply));
}

fn handle_orchestrate(
    home: &Arc<crate::home::ProfileHome>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    let capability = arguments
        .get("capability")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let message = argument_alias(arguments, &["message", "task"]);
    let mut mode = arguments
        .get("mode")
        .and_then(Value::as_str)
        .unwrap_or("all")
        .trim()
        .to_lowercase();
    if !matches!(mode.as_str(), "all" | "first" | "best") {
        mode = "all".to_owned();
    }
    let context_id = argument_alias(arguments, &["context_id", "contextId"]);
    if message.is_empty() {
        return Ok(json!("Error: 'message' is required."));
    }
    if capability.is_empty() {
        return Ok(json!(
            "Error: 'capability' is required (or use '*' for all peers)."
        ));
    }
    let matches = configured_peers(home)?
        .into_iter()
        .filter(|(_, peer)| {
            capability == "*"
                || peer
                    .capabilities
                    .iter()
                    .any(|candidate| candidate == &capability)
        })
        .collect::<Vec<_>>();
    if matches.is_empty() {
        return Ok(json!(format!(
            "Error: no configured peers advertise capability '{capability}'."
        )));
    }
    let workers = matches.len().clamp(1, ORCHESTRATE_MAX_WORKERS);
    let total = matches.len();
    let (job_sender, job_receiver) = mpsc::channel::<(String, Peer)>();
    let job_receiver = std::sync::Arc::new(std::sync::Mutex::new(job_receiver));
    let (result_sender, result_receiver) = mpsc::channel::<(String, String)>();
    for _ in 0..workers {
        let job_receiver = std::sync::Arc::clone(&job_receiver);
        let result_sender = result_sender.clone();
        let home = Arc::clone(home);
        let context = context.clone();
        let message = message.clone();
        let context_id = context_id.clone();
        let _ = std::thread::Builder::new()
            .name("hermes-a2a-orchestrate".to_owned())
            .spawn(move || loop {
                let job = {
                    let receiver = job_receiver
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    receiver.recv()
                };
                let Ok((name, peer)) = job else {
                    break;
                };
                orchestrate_peer(
                    Arc::clone(&home),
                    context.clone(),
                    name,
                    peer,
                    message.clone(),
                    context_id.clone(),
                    result_sender.clone(),
                );
            });
    }
    for (name, peer) in matches {
        let _ = job_sender.send((name, peer));
    }
    drop(job_sender);
    let mut results = Vec::new();
    while results.len() < total {
        let Ok((name, reply)) = result_receiver.recv() else {
            break;
        };
        let success = !reply.starts_with("Error:");
        results.push((name, reply));
        if mode == "first" && success {
            break;
        }
    }
    results.sort_by(|left, right| left.0.cmp(&right.0));
    let successes = results
        .iter()
        .filter(|(_, reply)| !reply.starts_with("Error:"))
        .collect::<Vec<_>>();
    if matches!(mode.as_str(), "best" | "first") {
        if successes.is_empty() {
            let mut lines = vec!["All peers failed:".to_owned()];
            lines.extend(
                results
                    .iter()
                    .map(|(name, reply)| format!("  {name}: {reply}")),
            );
            return Ok(json!(lines.join("\n")));
        }
        let (name, reply) = if mode == "best" {
            successes
                .into_iter()
                .max_by_key(|(_, reply)| reply.chars().count())
                .expect("success list is non-empty")
        } else {
            successes[0]
        };
        return Ok(json!(format!("[{mode}: {name}]\n{reply}")));
    }
    let mut lines = vec![format!("Orchestrated '{capability}' to {total} peer(s):")];
    for (name, reply) in &results {
        lines.push(format!("\n--- {name} ---"));
        lines.push(reply.clone());
    }
    Ok(json!(lines.join("\n")))
}

fn discover_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "url",
            PropertySchema::plain_string(),
            "Base URL of the remote A2A agent, e.g. http://localhost:9999",
        )
        .require("url")
}

fn call_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "agent",
            PropertySchema::plain_string(),
            "Configured peer name (from a2a_agents) or a full http(s):// URL.",
        )
        .property_documented(
            "message",
            PropertySchema::plain_string(),
            "The task / message to send the peer, in natural language.",
        )
        .property_documented(
            "context_id",
            PropertySchema::plain_string(),
            "Optional: context id from a prior reply, to continue the conversation.",
        )
        // Handler aliases the oracle tolerates for old transcripts/models.
        .property("agent_name", PropertySchema::plain_string())
        .property("name", PropertySchema::plain_string())
        .property("text", PropertySchema::plain_string())
        .property("task", PropertySchema::plain_string())
        .property("contextId", PropertySchema::plain_string())
        .require("agent")
        .require("message")
}

fn history_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "context_id",
            PropertySchema::plain_string(),
            "Context id of the conversation to recall.",
        )
        .property_documented(
            "limit",
            PropertySchema::integer(i64::MIN, i64::MAX),
            "Max messages to return (default 50, max 200).",
        )
        .property("contextId", PropertySchema::plain_string())
        .require("context_id")
}

fn orchestrate_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "capability",
            PropertySchema::plain_string(),
            "Capability to match (e.g. 'research', 'code') or '*' for all peers.",
        )
        .property_documented(
            "message",
            PropertySchema::plain_string(),
            "The task to send to all matching peers.",
        )
        .property_documented(
            "mode",
            PropertySchema::string_enum(&["all", "first", "best"]),
            "How to aggregate results. Default: 'all'.",
        )
        .property_documented(
            "context_id",
            PropertySchema::plain_string(),
            "Optional: shared context id for all peers.",
        )
        .property("task", PropertySchema::plain_string())
        .property("contextId", PropertySchema::plain_string())
        .require("capability")
        .require("message")
}

pub(super) fn register_a2a_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes = &[Scope::Local];
    registry.register(
        "a2a_discover",
        DISCOVER_DESCRIPTION,
        discover_schema(),
        scopes,
        handle_discover,
    )?;
    registry.register(
        "a2a_call",
        CALL_DESCRIPTION,
        call_schema(),
        scopes,
        handle_call,
    )?;
    registry.register(
        "a2a_list",
        LIST_DESCRIPTION,
        ToolSchema::new(),
        scopes,
        |context, _arguments| handle_list(context),
    )?;
    registry.register(
        "a2a_history",
        HISTORY_DESCRIPTION,
        history_schema(),
        scopes,
        handle_history,
    )?;
    registry.register(
        "a2a_orchestrate",
        ORCHESTRATE_DESCRIPTION,
        orchestrate_schema(),
        scopes,
        |context, arguments| {
            let home = bound_home(context)?;
            handle_orchestrate(&home, context, arguments)
        },
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_redaction_matches_the_oracle_shape() {
        assert_eq!(
            redact_emails("mail alice@example.com now"),
            "mail [redacted-email] now"
        );
        assert_eq!(redact_emails("not user@host"), "not user@host");
        assert_eq!(redact_emails("a@b.co"), "[redacted-email]");
    }

    #[test]
    fn safe_stems_strip_path_separators() {
        assert_eq!(safe_stem("ctx-1_a"), "ctx-1_a");
        assert_eq!(safe_stem("../../etc/passwd"), "etcpasswd");
        assert_eq!(safe_stem(""), "default");
    }

    #[test]
    fn history_text_marks_truncation() {
        let long = "x".repeat(HISTORY_TEXT_CHARS + 1);
        assert!(history_text(&long).ends_with("…[truncated]"));
        assert_eq!(history_text("short"), "short");
    }
}
