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
use serde_json::{json, Value};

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

fn browser_cdp_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let method = string_arg(arguments, "method").unwrap_or("");
    if method.is_empty() {
        return Err(ToolError::invalid_argument(
            "'method' is required (e.g. 'Target.getTargets')",
        ));
    }
    Err(unsupported(
        "browser_cdp",
        "a live Chrome DevTools Protocol (CDP) endpoint/WebSocket transport",
    ))
}

fn browser_dialog_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let action = string_arg(arguments, "action").unwrap_or("");
    if !BROWSER_DIALOG_ACTIONS.contains(&action) {
        return Err(ToolError::invalid_argument(format!(
            "action must be one of {}.",
            BROWSER_DIALOG_ACTIONS.join(", ")
        )));
    }
    // Exact oracle result when no supervisor is attached to the task. The
    // Rust runtime never attaches one, so this is the truthful answer, not a
    // synthesized dialog success.
    Ok(json!({
        "success": false,
        "error": "No CDP supervisor is attached to this task: no browser session has been \
                  started yet. Call browser_exec or /browser connect first.",
    }))
}

fn browser_vault_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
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
            // Oracle returns a success:false JSON refusal for a bad target.
            return Ok(json!({
                "success": false,
                "error_type": "invalid_target",
                "error": "target must be 'browser' or 'preview'.",
            }));
        }
    }
    if action == "unlock" {
        let backend = string_arg(arguments, "backend").unwrap_or("");
        if !BROWSER_VAULT_BACKENDS.contains(&backend) {
            return Ok(json!({
                "success": false,
                "error": format!("No unlockable vault backend named {backend:?}."),
            }));
        }
    }
    Err(ToolError::new(
        ToolErrorCode::UnsupportedHost,
        "browser_vault requires the local credential vault backends and a browser/supervisor \
         page backend; neither is available in this Rust runtime. No vault was read and no \
         secret was touched; the validated call was not executed.",
    ))
}
