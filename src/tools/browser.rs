//! Browser tool lane: `browser_exec`, `browser_cdp`, `browser_dialog`, and
//! `browser_vault`.
//!
//! Ported from the pinned oracle's `tools/browser_use_cli.py` (schema and
//! argument semantics only), `tools/browser_cdp_tool.py`,
//! `tools/browser_dialog_tool.py`, and `tools/browser_vault_tool.py` at oracle
//! commit `750c82d8c6ea29fe0d431cd71d4baef86692eb64`.
//!
//! Honest host boundary: every one of these tools needs a live browser
//! transport this Rust runtime does not own — the Browser Use CLI engine, a
//! CDP WebSocket/supervisor, or the credential vault plus its page backend.
//! The handlers validate the oracle's schema and semantic arguments, then:
//! - `browser_exec` and `browser_cdp` fail closed with `unsupported_host`
//!   before spawning a process or opening a socket;
//! - `browser_dialog` returns the oracle's exact no-supervisor result
//!   (`{"success": false, "error": "No CDP supervisor is attached..."}`);
//! - `browser_vault` fails closed with `unsupported_host` without reading the
//!   vault, prompting for a credential, or touching a page.
//!
//! No credential, token, one-time code, card field, or page content is ever
//! requested, synthesized, or returned by this lane.

use super::{
    PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode, ToolRegistry,
    ToolSchema,
};
use crate::browser::{
    literal_targets_metadata, normalize_origin, read_profile_login_metadata, redact_cdp_output,
    redact_cdp_url, resolve_cdp_endpoint, url_literal_blocked, url_literals, BrowserError,
    CdpClient, CdpEndpoint,
};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

const BROWSER_EXEC_DEFAULT_TIMEOUT_S: i64 = 300;
const BROWSER_EXEC_MAX_TIMEOUT_S: i64 = 1800;
const BROWSER_EXEC_MIN_TIMEOUT_S: i64 = 5;

const BROWSER_DIALOG_ACTIONS: &[&str] = &["accept", "dismiss"];
const BROWSER_VAULT_ACTIONS: &[&str] = &["list", "fill", "save_login", "enter_code", "unlock"];
const BROWSER_VAULT_BACKENDS: &[&str] = &["onepassword", "bitwarden"];
const BROWSER_VAULT_TARGETS: &[&str] = &["browser", "preview"];

pub(super) fn register_browser_tools(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    let scopes: &[Scope] = &[Scope::Local];
    registry.register(
        "browser_exec",
        "Run Python through the Browser Use CLI engine (browser-harness) and return its output. \
         This Rust runtime has no browser engine: calls validate and then fail closed with \
         unsupported_host; no code is executed and no page changes.",
        browser_exec_schema(),
        scopes,
        browser_exec_handler,
    )?;
    registry.register(
        "browser_cdp",
        "Send a raw Chrome DevTools Protocol (CDP) command. Requires a reachable CDP endpoint \
         (a running Chrome/Brave/Chromium/Edge debug port or browser.cdp_url). This Rust runtime \
         has no CDP transport: calls validate and then fail closed with unsupported_host; no \
         command is sent.",
        browser_cdp_schema(),
        scopes,
        browser_cdp_handler,
    )?;
    registry.register(
        "browser_dialog",
        "Accept or dismiss a native JS dialog (alert/confirm/prompt) blocking the page. \
         Response-only: the CDP supervisor owns the dialog. This Rust runtime never attaches a \
         supervisor, so a validated call returns the oracle's no-supervisor result.",
        browser_dialog_schema(),
        scopes,
        browser_dialog_handler,
    )?;
    registry.register(
        "browser_vault",
        "Fill saved logins, 2FA codes, cards and addresses on the current browser page. Secrets \
         never enter the conversation. This Rust runtime has no credential vault or browser \
         supervisor: calls validate and then fail closed with unsupported_host; no vault is read \
         and no secret is touched.",
        browser_vault_schema(),
        scopes,
        browser_vault_handler,
    )?;
    Ok(())
}

fn browser_exec_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "code",
            PropertySchema::plain_string(),
            "Python using the pre-imported browser helpers.",
        )
        .property_documented(
            "session",
            PropertySchema::plain_string(),
            "Named isolated browser session; reuse the same name for related calls.",
        )
        .property_default(
            "timeout_s",
            PropertySchema::integer(0, BROWSER_EXEC_MAX_TIMEOUT_S),
            "Max seconds to wait for the code to finish.",
            json!(BROWSER_EXEC_DEFAULT_TIMEOUT_S),
        )
        .require("code")
}

fn browser_cdp_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "method",
            PropertySchema::plain_string(),
            "CDP method name, e.g. 'Target.getTargets', 'Runtime.evaluate', \
             'Page.handleJavaScriptDialog'.",
        )
        .property_documented(
            "params",
            PropertySchema::object(),
            "Method-specific parameters as a JSON object. Omit or pass {} for methods that take \
             no parameters.",
        )
        .property_documented(
            "target_id",
            PropertySchema::plain_string(),
            "Optional target/tab ID from Target.getTargets. Mutually exclusive with frame_id.",
        )
        .property_documented(
            "frame_id",
            PropertySchema::plain_string(),
            "Optional out-of-process iframe frame id from Page.getFrameTree; routes through the \
             CDP supervisor.",
        )
        .property_default(
            "timeout",
            PropertySchema::number(1.0, 300.0),
            "Timeout in seconds.",
            json!(30.0),
        )
        .require("method")
}

fn browser_dialog_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::string_enum(BROWSER_DIALOG_ACTIONS),
            "'accept' clicks OK / returns the prompt text. 'dismiss' clicks Cancel / returns null \
             from prompt(). For beforeunload dialogs: 'accept' allows the navigation, 'dismiss' \
             keeps the page.",
        )
        .property_default(
            "prompt_text",
            PropertySchema::plain_string(),
            "Response string for a prompt() dialog. Ignored for other dialog types.",
            json!(""),
        )
        .property_documented(
            "dialog_id",
            PropertySchema::plain_string(),
            "Specific dialog to respond to, from the candidate ids a previous call listed.",
        )
        .require("action")
}

fn browser_vault_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::string_enum(BROWSER_VAULT_ACTIONS),
            "list (saved handles), fill, save_login, enter_code, or unlock.",
        )
        .property_documented(
            "handle",
            PropertySchema::plain_string(),
            "fill / enter_code: a handle from list.",
        )
        .property_documented(
            "backend",
            PropertySchema::plain_string_enum(BROWSER_VAULT_BACKENDS),
            "unlock only.",
        )
        .property_documented(
            "label",
            PropertySchema::plain_string(),
            "save_login only: short site name (default: the host).",
        )
        .property_documented(
            "target",
            PropertySchema::plain_string_enum(BROWSER_VAULT_TARGETS),
            "fill / save_login / enter_code: 'preview' = the Desktop in-app browser page beside \
             the chat, 'browser' = the managed automation browser.",
        )
        .require("action")
}

fn string_arg<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

fn unsupported(tool: &str, detail: &str) -> ToolError {
    ToolError::new(
        ToolErrorCode::UnsupportedHost,
        format!(
            "{tool} requires {detail}; no such host transport is available in this Rust runtime. \
             The validated call was not executed and no external state was changed."
        ),
    )
}

/// Oracle `_no_code_error`: an empty/whitespace `code` never reaches the CLI.
fn browser_exec_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let code = string_arg(arguments, "code").unwrap_or("");
    if code.trim().is_empty() {
        return Err(ToolError::invalid_argument(
            "No code provided. Pass Python that uses the pre-imported helpers, e.g. \
             new_tab(\"https://example.com\") then print(page_info()).",
        ));
    }
    if let Some(session) = string_arg(arguments, "session") {
        if !session.is_empty() && !valid_session_name(session) {
            return Err(ToolError::invalid_argument(format!(
                "Invalid session name {session:?}: use 1-64 letters, digits, dashes, or \
                 underscores (e.g. 'r7k2')."
            )));
        }
    }
    let _timeout = arguments
        .get("timeout_s")
        .and_then(Value::as_i64)
        .unwrap_or(BROWSER_EXEC_DEFAULT_TIMEOUT_S)
        .clamp(BROWSER_EXEC_MIN_TIMEOUT_S, BROWSER_EXEC_MAX_TIMEOUT_S);
    Err(unsupported(
        "browser_exec",
        "the Browser Use CLI engine (browser-harness) and a live browser",
    ))
}

/// Oracle `_SESSION_RE`: `^[A-Za-z0-9][A-Za-z0-9_-]{0,63}$`.
fn valid_session_name(session: &str) -> bool {
    let bytes = session.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_alphanumeric()) {
        return false;
    }
    bytes[1..]
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

const CDP_DOCS_URL: &str = "https://chromedevtools.github.io/devtools-protocol/";
const CDP_PRIVATE_PAGE_ALLOWED_METHODS: &[&str] = &[
    "Browser.getVersion",
    "Target.getTargets",
    "Target.attachToTarget",
    "Target.detachFromTarget",
    "Target.createTarget",
    "Target.activateTarget",
    "Target.closeTarget",
    "Page.navigate",
    "Page.reload",
    "Page.stopLoading",
];
const CDP_NON_FETCHING_METHODS: &[&str] = &[
    "Network.setBlockedURLs",
    "Network.setRequestInterception",
    "Fetch.enable",
    "Page.handleJavaScriptDialog",
    "Network.setCookie",
    "Network.setCookies",
    "Network.deleteCookies",
    "Storage.setCookies",
];

#[derive(Clone, Debug)]
struct BrowserConfig {
    cdp_url_raw: String,
    allow_private_urls: bool,
    use_real_profile: bool,
}

struct PendingDialog {
    id: String,
    dialog_type: String,
    message: String,
    default_prompt: String,
    opened_at: f64,
    frame_id: Option<String>,
    cdp_session_id: Option<String>,
}

impl PendingDialog {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id,
            "type": self.dialog_type,
            "message": self.message,
            "default_prompt": self.default_prompt,
            "opened_at": self.opened_at,
            "frame_id": self.frame_id,
        })
    }
}

struct SupervisorState {
    endpoint: String,
    target_id: Option<String>,
    sequence: u64,
    pending: Vec<PendingDialog>,
}

static SUPERVISORS: LazyLock<Mutex<HashMap<String, SupervisorState>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn supervisors() -> &'static Mutex<HashMap<String, SupervisorState>> {
    &SUPERVISORS
}

fn profile_key(context: &ToolContext) -> String {
    context
        .profile_home()
        .map(|home| home.root.to_string_lossy().into_owned())
        .unwrap_or_else(|| "default".to_string())
}

fn profile_home_dir(context: &ToolContext) -> Option<PathBuf> {
    context.profile_home().map(|home| home.home.clone())
}

fn load_browser_config(context: &ToolContext) -> BrowserConfig {
    let mut cdp_config = String::new();
    let mut allow_private = false;
    let mut use_real_profile = false;
    if let Some(home) = profile_home_dir(context) {
        let path = home.join("config.yaml");
        if let Ok(text) = std::fs::read_to_string(path) {
            if let Ok(yaml) = serde_yaml::from_str::<serde_yaml::Value>(&text) {
                if let Ok(doc) = serde_json::to_value(&yaml) {
                    if let Some(browser) = doc.get("browser") {
                        cdp_config = browser
                            .get("cdp_url")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        allow_private = browser
                            .get("allow_private_urls")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        use_real_profile = browser
                            .get("use_real_profile")
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                    }
                }
            }
        }
    }
    let env_cdp = std::env::var("BROWSER_CDP_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_default();
    BrowserConfig {
        cdp_url_raw: if env_cdp.is_empty() {
            cdp_config.trim().to_string()
        } else {
            env_cdp
        },
        allow_private_urls: allow_private,
        use_real_profile,
    }
}

fn param_url_literals(value: &Value, key: &str) -> Vec<String> {
    match value {
        Value::String(text) => {
            let mut out = Vec::new();
            let trimmed = text.trim();
            if key == "url" && !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
            out.extend(url_literals(text, true));
            out
        }
        Value::Object(map) => map
            .iter()
            .flat_map(|(child_key, child)| param_url_literals(child, child_key))
            .collect(),
        Value::Array(items) => items
            .iter()
            .flat_map(|item| param_url_literals(item, key))
            .collect(),
        _ => Vec::new(),
    }
}

fn fetched_param_urls(method: &str, params: &Value) -> Vec<String> {
    if method.starts_with("Input.") || CDP_NON_FETCHING_METHODS.contains(&method) {
        return Vec::new();
    }
    let mut seen = std::collections::HashSet::new();
    param_url_literals(params, "")
        .into_iter()
        .filter(|url| seen.insert(url.clone()))
        .collect()
}

fn method_guard_blocked<F: Fn(&str) -> bool>(
    method: &str,
    params: &Value,
    blocked: &F,
) -> Option<String> {
    match method {
        "Page.navigate" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if !url.is_empty() && blocked(url) {
                Some(url.to_string())
            } else {
                None
            }
        }
        "Target.createTarget" => {
            let url = params
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if url.eq_ignore_ascii_case("about:blank") {
                None
            } else if !url.is_empty() && blocked(url) {
                Some(url.to_string())
            } else {
                None
            }
        }
        "Runtime.evaluate" => {
            let expression = params
                .get("expression")
                .and_then(Value::as_str)
                .unwrap_or("");
            url_literals(expression, false)
                .into_iter()
                .find(|literal| blocked(literal))
        }
        _ => None,
    }
}

fn blocked_cdp_payload(message: String, method: &str) -> Value {
    json!({
        "error": message,
        "method": method,
        "cdp_docs": CDP_DOCS_URL,
    })
}

#[derive(Debug)]
enum CdpCallFailure {
    Timeout(String),
    Blocked(String),
    Runtime(String),
    WebSocket(String),
    Unexpected(String),
}

fn format_cdp_failure(failure: CdpCallFailure, endpoint: &str, timeout_s: f64) -> String {
    match failure {
        CdpCallFailure::Timeout(detail) => {
            format!(
                "CDP call timed out after {}s: {}",
                timeout_s,
                redact_cdp_url(&detail)
            )
        }
        CdpCallFailure::Blocked(message) | CdpCallFailure::Runtime(message) => {
            redact_cdp_url(&message)
        }
        CdpCallFailure::WebSocket(message) => format!(
            "WebSocket error talking to CDP at {}: {}. The browser may have disconnected — try \
             '/browser connect' again.",
            redact_cdp_url(endpoint),
            redact_cdp_url(&message)
        ),
        CdpCallFailure::Unexpected(message) => {
            format!("Unexpected error: {}", redact_cdp_url(&message))
        }
    }
}

enum PageProbeResult {
    Public,
    Private(String),
    Unverified,
}

async fn probe_current_page_private_url(
    endpoint: &str,
    target_id: Option<&str>,
) -> PageProbeResult {
    let cdp_endpoint = CdpEndpoint::new(endpoint);
    let mut client = match CdpClient::connect(&cdp_endpoint, Duration::from_secs(5)).await {
        Ok(client) => client,
        Err(_) => return PageProbeResult::Unverified,
    };
    client.set_call_timeout(Duration::from_secs(5));
    let infos = match client.targets().await {
        Ok(infos) => infos,
        Err(_) => return PageProbeResult::Unverified,
    };
    if let Some(target_id) = target_id {
        if let Some(acted) = infos.iter().find(|info| info.id == target_id) {
            let url = acted.url.trim();
            if !url.is_empty() && url_literal_blocked(url) {
                return PageProbeResult::Private(url.to_string());
            }
            if !url.is_empty() && acted.target_type == "page" {
                return PageProbeResult::Public;
            }
        }
    }
    const ORIGINLESS: &[&str] = &[
        "about:",
        "chrome:",
        "chrome-untrusted:",
        "chrome-search:",
        "devtools:",
        "edge:",
        "brave:",
    ];
    match infos
        .iter()
        .filter(|info| info.target_type == "page")
        .map(|info| info.url.trim())
        .find(|url| {
            !url.is_empty()
                && !ORIGINLESS.iter().any(|prefix| url.starts_with(prefix))
                && url_literal_blocked(url)
        }) {
        Some(url) => PageProbeResult::Private(url.to_string()),
        None => PageProbeResult::Public,
    }
}

fn run_cdp_call(
    endpoint: String,
    method: String,
    params: Value,
    target_id: Option<String>,
    timeout_s: f64,
    need_page_probe: bool,
) -> Result<(Value, Vec<Value>), CdpCallFailure> {
    let thread = std::thread::Builder::new()
        .name("browser-cdp-call".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    return Err(CdpCallFailure::Unexpected(format!(
                        "could not start the CDP runtime: {error}"
                    )))
                }
            };
            runtime.block_on(async move {
                if need_page_probe {
                    match probe_current_page_private_url(&endpoint, target_id.as_deref()).await {
                        PageProbeResult::Public => {}
                        PageProbeResult::Private(blocked) => {
                            return Err(CdpCallFailure::Blocked(format!(
                                "Blocked: page URL targets a private or internal address ({blocked}). \
                                 Raw CDP method '{}' could expose private page content or state.",
                                method
                            )));
                        }
                        PageProbeResult::Unverified => {
                            return Err(CdpCallFailure::Blocked(format!(
                                "Blocked: could not read the browser's targets to verify that raw CDP \
                                 method {} cannot reach a private or internal page.",
                                py_repr(&method)
                            )));
                        }
                    }
                }
                let cdp_endpoint = CdpEndpoint::new(endpoint.clone());
                let mut client = match CdpClient::connect(&cdp_endpoint, Duration::from_secs_f64(timeout_s)).await {
                    Ok(client) => client,
                    Err(error) => {
                        return Err(match error {
                            BrowserError::Timeout { .. } => CdpCallFailure::Timeout(format!(
                                "Timed out connecting to {endpoint}"
                            )),
                            other => CdpCallFailure::WebSocket(other.to_string()),
                        })
                    }
                };
                client.set_call_timeout(Duration::from_secs_f64(timeout_s));
                let mut session_id: Option<String> = None;
                if let Some(target) = target_id.as_deref() {
                    match client
                        .call(
                            "Target.attachToTarget",
                            json!({"targetId": target, "flatten": true}),
                        )
                        .await
                    {
                        Ok(result) => {
                            match result
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .filter(|value| !value.is_empty())
                            {
                                Some(value) => session_id = Some(value.to_string()),
                                None => {
                                    return Err(CdpCallFailure::Runtime(
                                        "Target.attachToTarget did not return a sessionId".to_string(),
                                    ))
                                }
                            }
                        }
                        Err(BrowserError::Protocol { code, message }) => {
                            return Err(CdpCallFailure::Runtime(format!(
                                "Target.attachToTarget failed: {code} {message}"
                            )))
                        }
                        Err(BrowserError::Timeout { .. }) => {
                            return Err(CdpCallFailure::Timeout(format!(
                                "Timed out attaching to target {target}"
                            )))
                        }
                        Err(other) => {
                            return Err(CdpCallFailure::WebSocket(other.to_string()))
                        }
                    }
                }
                let result = match client
                    .call_with_session(&method, params, session_id.as_deref())
                    .await
                {
                    Ok(result) => result,
                    Err(BrowserError::Protocol { code, message }) => {
                        return Err(CdpCallFailure::Runtime(format!(
                            "CDP error: {code} {message}"
                        )))
                    }
                    Err(BrowserError::Timeout { .. }) => {
                        return Err(CdpCallFailure::Timeout(format!(
                            "Timed out waiting for response to {method}"
                        )))
                    }
                    Err(other) => {
                        return Err(CdpCallFailure::WebSocket(other.to_string()))
                    }
                };
                let events = client.drain_events();
                let _ = client.close().await;
                Ok((result, events))
            })
        })
        .map_err(|error| CdpCallFailure::Unexpected(format!("could not spawn CDP call: {error}")))?;
    match thread.join() {
        Ok(result) => result,
        Err(_) => Err(CdpCallFailure::Unexpected(
            "the CDP call thread panicked".to_string(),
        )),
    }
}

fn record_supervisor_events(key: &str, endpoint: &str, target_id: Option<&str>, events: &[Value]) {
    let mut guard = supervisors()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let state = guard
        .entry(key.to_string())
        .or_insert_with(|| SupervisorState {
            endpoint: endpoint.to_string(),
            target_id: target_id.map(str::to_string),
            sequence: 0,
            pending: Vec::new(),
        });
    state.endpoint = endpoint.to_string();
    state.target_id = target_id.map(str::to_string);
    for event in events {
        let method = event.get("method").and_then(Value::as_str).unwrap_or("");
        if method != "Page.javascriptDialogOpening" {
            continue;
        }
        let params = event.get("params").cloned().unwrap_or_else(|| json!({}));
        state.sequence += 1;
        state.pending.push(PendingDialog {
            id: format!("d-{}", state.sequence),
            dialog_type: params
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("alert")
                .to_string(),
            message: crate::util::redact::redact_shapes(
                params.get("message").and_then(Value::as_str).unwrap_or(""),
            ),
            default_prompt: crate::util::redact::redact_shapes(
                params
                    .get("defaultPrompt")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ),
            opened_at: chrono::Utc::now().timestamp_millis() as f64 / 1000.0,
            frame_id: params
                .get("frameId")
                .and_then(Value::as_str)
                .map(str::to_string),
            cdp_session_id: event
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_string)
                .or_else(|| target_id.map(str::to_string)),
        });
    }
}

fn browser_cdp_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let method = string_arg(arguments, "method").unwrap_or("");
    let frame_id = string_arg(arguments, "frame_id");
    let key = profile_key(context);
    if let Some(frame_id) = frame_id {
        let guard = supervisors()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(state) = guard.get(&key) {
            let _ = state;
            return Ok(blocked_cdp_payload(
                format!(
                    "frame_id '{frame_id}' not found in supervisor state. Call Page.getFrameTree \
                     to see the current frames."
                ),
                method,
            ));
        }
        return Ok(blocked_cdp_payload(
            format!(
                "No CDP supervisor is attached for task '{key}'. Call browser_exec or \
                 /browser connect first so the supervisor can attach; Page.getFrameTree lists \
                 the frame ids you can pass here."
            ),
            method,
        ));
    }
    if method.is_empty() {
        return Err(ToolError::invalid_argument(
            "'method' is required (e.g. 'Target.getTargets')",
        ));
    }
    let config = load_browser_config(context);
    if config.cdp_url_raw.is_empty() {
        return Err(unsupported(
            "browser_cdp",
            "a live Chrome DevTools Protocol (CDP) endpoint (set BROWSER_CDP_URL or \
             browser.cdp_url in config.yaml) and its WebSocket transport",
        ));
    }
    let endpoint = resolve_cdp_endpoint(&config.cdp_url_raw);
    let lowered = endpoint.to_ascii_lowercase();
    if !lowered.starts_with("ws://") && !lowered.starts_with("wss://") {
        return Ok(json!({
            "error": format!(
                "CDP endpoint is not a WebSocket URL: {:?}. Expected ws://... or wss://... — the \
                 /browser connect resolver should have rewritten this. Check that a \
                 Chromium-family browser is actually listening on the debug port.",
                redact_cdp_url(&endpoint)
            ),
            "method": method,
            "cdp_docs": CDP_DOCS_URL,
        }));
    }
    let params = match arguments.get("params") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(other) => {
            return Err(ToolError::invalid_argument(format!(
                "'params' must be an object/dict, got {}",
                match other {
                    Value::String(_) => "str",
                    Value::Number(_) => "int",
                    Value::Bool(_) => "bool",
                    Value::Array(_) => "list",
                    _ => "value",
                }
            )))
        }
    };
    let target_id = string_arg(arguments, "target_id")
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let timeout_s = arguments
        .get("timeout")
        .and_then(Value::as_f64)
        .filter(|value| *value > 0.0)
        .unwrap_or(30.0)
        .clamp(1.0, 300.0);

    let guard_active = !config.allow_private_urls && !config.cdp_url_raw.is_empty();
    if guard_active {
        if let Some(literal) = method_guard_blocked(method, &params, &url_literal_blocked) {
            let message = match method {
                "Page.navigate" => format!(
                    "Blocked: CDP Page.navigate target is a private or internal address ({literal})."
                ),
                "Target.createTarget" => format!(
                    "Blocked: CDP Target.createTarget url is a private or internal address ({literal})."
                ),
                "Runtime.evaluate" => format!(
                    "Blocked: CDP Runtime.evaluate expression targets a private or internal address ({literal})."
                ),
                _ => String::new(),
            };
            if !message.is_empty() {
                return Ok(blocked_cdp_payload(message, method));
            }
        }
    }
    let literals = fetched_param_urls(method, &params);
    if let Some(metadata) = literals
        .iter()
        .find(|literal| literal_targets_metadata(literal))
    {
        return Ok(blocked_cdp_payload(
            format!("Blocked: CDP {method} targets a cloud metadata endpoint ({metadata})."),
            method,
        ));
    }
    if guard_active
        && !matches!(
            method,
            "Page.navigate" | "Target.createTarget" | "Runtime.evaluate"
        )
    {
        if let Some(literal) = literals.iter().find(|literal| {
            let lower = literal.to_ascii_lowercase();
            (lower.starts_with("http://") || lower.starts_with("https://"))
                && url_literal_blocked(literal)
        }) {
            return Ok(blocked_cdp_payload(
                format!(
                    "Blocked: CDP {method} params target a private or internal address ({literal})."
                ),
                method,
            ));
        }
    }
    let need_page_probe = guard_active && !CDP_PRIVATE_PAGE_ALLOWED_METHODS.contains(&method);

    match run_cdp_call(
        endpoint.clone(),
        method.to_string(),
        params,
        target_id.clone(),
        timeout_s,
        need_page_probe,
    ) {
        Ok((result, events)) => {
            record_supervisor_events(&key, &endpoint, target_id.as_deref(), &events);
            let redacted = redact_cdp_output(method, &result);
            let mut out = Map::new();
            out.insert("success".to_string(), json!(true));
            out.insert("method".to_string(), json!(method));
            out.insert("result".to_string(), redacted);
            if let Some(target_id) = target_id {
                out.insert("target_id".to_string(), json!(target_id));
            }
            Ok(Value::Object(out))
        }
        Err(failure) => {
            let blocked = matches!(failure, CdpCallFailure::Blocked(_));
            let message = format_cdp_failure(failure, &endpoint, timeout_s);
            let mut out = Map::new();
            out.insert("error".to_string(), json!(message));
            out.insert("method".to_string(), json!(method));
            if blocked {
                out.insert("cdp_docs".to_string(), json!(CDP_DOCS_URL));
            }
            Ok(Value::Object(out))
        }
    }
}

fn browser_dialog_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let action = string_arg(arguments, "action").unwrap_or("");
    if !BROWSER_DIALOG_ACTIONS.contains(&action) {
        return Err(ToolError::invalid_argument(format!(
            "action must be one of {}.",
            BROWSER_DIALOG_ACTIONS.join(", ")
        )));
    }
    let prompt_text = string_arg(arguments, "prompt_text").unwrap_or("");
    let dialog_id = string_arg(arguments, "dialog_id").filter(|value| !value.is_empty());
    let key = profile_key(context);
    let (endpoint, target_id, dialog) = {
        let mut guard = supervisors()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(state) = guard.get_mut(&key) else {
            return Ok(json!({
                "success": false,
                "error": "No CDP supervisor is attached to this task: no browser session has been \
                          started yet. Call browser_exec or /browser connect first.",
            }));
        };
        if state.pending.is_empty() {
            return Ok(json!({
                "success": false,
                "error": "no dialog is currently open",
            }));
        }
        let selected = if let Some(dialog_id) = dialog_id {
            match state
                .pending
                .iter()
                .position(|dialog| dialog.id == dialog_id)
            {
                Some(index) => index,
                None => {
                    let mut known: Vec<&str> = state
                        .pending
                        .iter()
                        .map(|dialog| dialog.id.as_str())
                        .collect();
                    known.sort_unstable();
                    return Ok(json!({
                        "success": false,
                        "error": format!(
                            "dialog_id '{dialog_id}' not found (known: [{}])",
                            known.join(", ")
                        ),
                    }));
                }
            }
        } else if state.pending.len() > 1 {
            let mut known: Vec<&str> = state
                .pending
                .iter()
                .map(|dialog| dialog.id.as_str())
                .collect();
            known.sort_unstable();
            return Ok(json!({
                "success": false,
                "error": format!(
                    "{} pending dialogs; specify dialog_id. Candidates: [{}]",
                    state.pending.len(),
                    known.join(", ")
                ),
            }));
        } else {
            0
        };
        let dialog = state.pending.remove(selected);
        (
            state.endpoint.clone(),
            state
                .target_id
                .clone()
                .or_else(|| dialog.cdp_session_id.clone()),
            dialog,
        )
    };
    let mut respond_params = Map::new();
    respond_params.insert("accept".to_string(), json!(action == "accept"));
    if dialog.dialog_type == "prompt" && !prompt_text.is_empty() {
        respond_params.insert("promptText".to_string(), json!(prompt_text));
    }
    match run_cdp_call(
        endpoint,
        "Page.handleJavaScriptDialog".to_string(),
        Value::Object(respond_params),
        target_id,
        5.0,
        false,
    ) {
        Ok(_) => Ok(json!({
            "success": true,
            "action": action,
            "dialog": dialog.to_json(),
        })),
        Err(failure) => {
            let message = format_cdp_failure(failure, "", 5.0);
            Ok(json!({"success": false, "error": message}))
        }
    }
}

const VAULT_PREVIEW_UNAVAILABLE: &str = "The in-app browser page could not complete the secure \
vault operation. Keep this chat and its login page open in an updated Hermes Desktop, then retry.";
const VAULT_EMPTY_HINT: &str = "No saved logins. On a login page, call browser_vault \
action=save_login to ask the user to save one. Never type a password yourself or ask for one in \
chat, even if it is shown on the page.";
const VAULT_NO_PAGE_FILL: &str =
    "Could not determine the current page origin. Navigate to the login page first.";
const VAULT_NO_PAGE_SAVE: &str =
    "Open the site's login page first; the login is saved for that page's origin.";
const VAULT_NO_PAGE_CODE: &str = "No page with a code field is open.";

fn preview_unavailable() -> Value {
    json!({
        "success": false,
        "error_type": "preview_unavailable",
        "error": VAULT_PREVIEW_UNAVAILABLE,
    })
}

fn py_repr(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("'{escaped}'")
}

fn unknown_handle_refusal(handle: &str) -> Value {
    json!({
        "success": false,
        "error": format!(
            "No vault item with handle {}. Use browser_vault action=list. To save a \
             credential: run `hermes vault add` in a terminal, or in the desktop app open Settings \
             → Credential Vault.",
            py_repr(handle)
        ),
    })
}

fn profile_snapshot_dirs(home: &std::path::Path) -> Vec<(String, PathBuf)> {
    let root = home.join("browser-profile");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut dirs: Vec<(String, PathBuf)> = entries
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            (name, entry.path())
        })
        .collect();
    dirs.sort_by(|left, right| left.0.cmp(&right.0));
    dirs
}

fn vault_list_items(home: &std::path::Path) -> Vec<(Value, Option<String>)> {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (_browser, dir) in profile_snapshot_dirs(home) {
        for (nav_url, raw_username) in read_profile_login_metadata(&dir) {
            let Some(origin) = normalize_origin(&nav_url) else {
                continue;
            };
            if !origin.starts_with("http://") && !origin.starts_with("https://") {
                continue;
            }
            let handle = format!("browser:{nav_url}\x1f{raw_username}");
            if !seen.insert(handle.clone()) {
                continue;
            }
            let display_username = raw_username.trim();
            let host = origin
                .split_once("://")
                .map(|(_, rest)| rest)
                .unwrap_or(&origin);
            let label = if display_username.is_empty() {
                host.to_string()
            } else {
                format!("{host} ({display_username})")
            };
            let mut entry = Map::new();
            entry.insert("handle".to_string(), json!(handle));
            entry.insert("backend".to_string(), json!("browser"));
            entry.insert("label".to_string(), json!(label));
            entry.insert("kind".to_string(), json!("login"));
            entry.insert("origin".to_string(), json!(origin));
            entry.insert("available".to_string(), json!(true));
            if !raw_username.is_empty() {
                entry.insert("identifier".to_string(), json!(raw_username));
                entry.insert("identifier_type".to_string(), json!("username"));
            }
            items.push((Value::Object(entry), None));
        }
    }
    items
}

fn vault_has_profile_items(config: &BrowserConfig, home: &std::path::Path) -> bool {
    config.use_real_profile || !profile_snapshot_dirs(home).is_empty()
}

fn browser_vault_handler(context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let action = string_arg(arguments, "action").unwrap_or("");
    if !BROWSER_VAULT_ACTIONS.contains(&action) {
        return Err(ToolError::invalid_argument(format!(
            "Unknown action {action:?}; use list, fill, save_login, enter_code or unlock."
        )));
    }
    if matches!(action, "fill" | "save_login" | "enter_code") {
        let target = arguments
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("browser");
        if !BROWSER_VAULT_TARGETS.contains(&target) {
            return Ok(json!({
                "success": false,
                "error_type": "invalid_target",
                "error": "target must be 'browser' or 'preview'.",
            }));
        }
    }
    if action == "unlock" {
        let backend = string_arg(arguments, "backend").unwrap_or("");
        let display = match backend {
            "onepassword" => "1Password",
            "bitwarden" => "Bitwarden",
            _ => {
                return Ok(json!({
                    "success": false,
                    "error": format!("No unlockable vault backend named {}.", py_repr(backend)),
                }))
            }
        };
        return Ok(json!({
            "success": false,
            "error_type": "unlock_unavailable",
            "error": format!(
                "{display} is locked and this session cannot prompt for the master password \
                 (headless/cron/API). Unlock it from an interactive Hermes session or the Desktop \
                 app first."
            ),
        }));
    }
    let home = profile_home_dir(context);
    let config = load_browser_config(context);
    if action == "list" {
        let Some(home) = home else {
            return Err(ToolError::new(
                ToolErrorCode::UnsupportedHost,
                "browser_vault requires the local credential vault backends and a browser/supervisor \
                 page backend; neither is available in this Rust runtime. No vault was read and no \
                 secret was touched; the validated call was not executed.",
            ));
        };
        let local_vault = home.join("vault").join("vault.json.enc");
        let has_profile = vault_has_profile_items(&config, &home);
        if !has_profile {
            let detail = if local_vault.exists() {
                "browser_vault cannot decrypt the encrypted Hermes vault in this Rust runtime. No \
                 vault was read and no secret was touched; the validated call was not executed."
            } else {
                "browser_vault requires the local credential vault backends and a browser/supervisor \
                 page backend; neither is available in this Rust runtime. No vault was read and no \
                 secret was touched; the validated call was not executed."
            };
            return Err(ToolError::new(ToolErrorCode::UnsupportedHost, detail));
        }
        let items = vault_list_items(&home);
        let mut out = Map::new();
        out.insert("success".to_string(), json!(true));
        out.insert(
            "items".to_string(),
            Value::Array(items.into_iter().map(|(item, _)| item).collect()),
        );
        if out
            .get("items")
            .and_then(Value::as_array)
            .map(|items| items.is_empty())
            .unwrap_or(true)
        {
            out.insert("hint".to_string(), json!(VAULT_EMPTY_HINT));
        }
        return Ok(Value::Object(out));
    }
    if matches!(action, "fill" | "save_login" | "enter_code") {
        let target = arguments
            .get("target")
            .and_then(Value::as_str)
            .unwrap_or("browser");
        if target == "preview" {
            return Ok(preview_unavailable());
        }
    }
    let home = home.ok_or_else(|| {
        ToolError::new(
            ToolErrorCode::UnsupportedHost,
            "browser_vault requires a browser/supervisor page backend; none is available in this \
             Rust runtime. No vault was read and no secret was touched; the validated call was not \
             executed.",
        )
    })?;
    let handle = string_arg(arguments, "handle").unwrap_or("");
    let has_profile = vault_has_profile_items(&config, &home);
    if !has_profile {
        return Err(ToolError::new(
            ToolErrorCode::UnsupportedHost,
            "browser_vault requires the local credential vault backends and a browser/supervisor \
             page backend; neither is available in this Rust runtime. No vault was read and no \
             secret was touched; the validated call was not executed.",
        ));
    }
    match action {
        "fill" => {
            let items = vault_list_items(&home);
            let known = items
                .iter()
                .any(|(item, _)| item.get("handle").and_then(Value::as_str) == Some(handle));
            if !known {
                return Ok(unknown_handle_refusal(handle));
            }
            Ok(json!({
                "success": false,
                "error": VAULT_NO_PAGE_FILL,
            }))
        }
        "save_login" => Ok(json!({
            "success": false,
            "error": VAULT_NO_PAGE_SAVE,
        })),
        "enter_code" => {
            let items = vault_list_items(&home);
            let known = !handle.is_empty()
                && items
                    .iter()
                    .any(|(item, _)| item.get("handle").and_then(Value::as_str) == Some(handle));
            if known {
                Ok(json!({
                    "success": false,
                    "error": VAULT_NO_PAGE_FILL,
                }))
            } else {
                Ok(json!({
                    "success": false,
                    "error": VAULT_NO_PAGE_CODE,
                }))
            }
        }
        _ => unreachable!(),
    }
}
