//! Hermes Mail (`hermes mail`, upstream v1.1.3 `hermes_cli/mail_ui.py` +
//! `tools/hermes_mail_native.py`).
//!
//! Calls Nous Portal's bearer-authenticated `POST /api/v1/hermes-mail/control`
//! route with the signed-in user's Nous OAuth access token. Human-facing only:
//! mutations refuse a process a Hermex turn started (the turn-lineage markers)
//! and interactive actions require a real terminal, matching upstream.
//!
//! Token / Portal resolution mirrors upstream `read_nous_access_token` and
//! `resolve_nous_portal_base_url`: `TOOL_GATEWAY_USER_TOKEN` (or
//! `HERMEX_NOUS_ACCESS_TOKEN` / `NOUS_ACCESS_TOKEN`) first, then the profile's
//! `auth.json` Nous provider state (or credential pool entry); the Portal base
//! URL is `HERMES_PORTAL_BASE_URL` / `NOUS_PORTAL_BASE_URL` /
//! `HERMEX_PORTAL_BASE_URL`, then the stored `portal_base_url`, then
//! `https://portal.nousresearch.com`.

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::web_http;
use clap::{Args, Subcommand};
use serde_json::{json, Value};
use std::io::{IsTerminal, Write};
use std::time::Duration;

pub const DEFAULT_PORTAL_URL: &str = "https://portal.nousresearch.com";
const CONTROL_PATH: &str = "/api/v1/hermes-mail/control";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;

/// Upstream `_READ_KINDS`: actions that change nothing, so a lost answer can be
/// asked for again safely.
const READ_KINDS: &[&str] = &[
    "status",
    "sync_state",
    "list_threads",
    "get_thread",
    "list_drafts",
    "access_list_list",
    "calendar_agenda",
    "smart_labels_get",
    "get_attachment_url",
    "subscribe_link",
];
const AMBIGUOUS_STATUSES: &[u16] = &[502, 503, 504];
const OUTCOME_UNKNOWN: &str =
    "Could not confirm whether Hermes Mail completed this action — check status or Sent mail before trying again.";
pub const AGENT_REFUSAL: &str = "Only a person can do this in Hermes Mail, and this command was started by a Hermes agent. Run `hermex mail` in your own terminal or open Mail in Hermes Desktop.";
const TTY_REFUSAL: &str = "Hermes Mail interactive controls require a real terminal (TTY). Run `hermex mail` directly in your terminal or open Mail in Hermes Desktop.";
const AUTH_HINT: &str = "Sign in to Nous first (`hermex login`) to use Hermes Mail.";
const EXPIRED_HINT: &str = "Your Nous session expired. Run `hermex login` to sign in again.";

#[derive(Debug, Clone, PartialEq)]
pub struct MailControlResponse {
    pub view: Option<Value>,
    pub links: Option<Value>,
    pub expires_at: Option<String>,
    pub sync_state: Option<Value>,
}

#[derive(Debug, Clone, Args)]
pub struct MailArgs {
    #[command(subcommand)]
    pub command: Option<MailCommand>,
}

#[derive(Debug, Clone, Subcommand)]
pub enum MailCommand {
    /// Show current Hermes Mail address, mode, and counts
    Status,
    /// Claim your permanent Hermes Mail address
    Claim {
        /// Preferred permanent handle before @domain
        username: Option<String>,
    },
    /// Show or rotate private calendar subscription links
    Calendar {
        /// Rotate the private calendar subscription token
        #[arg(long)]
        rotate: bool,
    },
}

fn clean(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

/// Read one key from the process environment or the profile `.env` file.
fn env_value(home: &ProfileHome, key: &str) -> Option<String> {
    if let Ok(value) = std::env::var(key) {
        if let Some(value) = clean(Some(&value)) {
            return Some(value);
        }
    }
    let text = std::fs::read_to_string(home.env_path()).ok()?;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        if name.trim() == key {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            if let Some(value) = clean(Some(value)) {
                return Some(value);
            }
        }
    }
    None
}

fn read_auth_json(home: &ProfileHome) -> Option<Value> {
    let bytes = std::fs::read(home.home.join("auth.json")).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn token_from_auth(auth: &Value) -> Option<String> {
    if let Some(nous) = auth.get("providers").and_then(|value| value.get("nous")) {
        for key in ["access_token", "api_key"] {
            if let Some(token) = nous.get(key).and_then(Value::as_str) {
                if let Some(token) = clean(Some(token)) {
                    return Some(token);
                }
            }
        }
    }
    if let Some(pool) = auth
        .get("credential_pool")
        .and_then(|value| value.get("nous"))
        .and_then(Value::as_array)
    {
        for entry in pool {
            for key in ["access_token", "api_key"] {
                if let Some(token) = entry.get(key).and_then(Value::as_str) {
                    if let Some(token) = clean(Some(token)) {
                        return Some(token);
                    }
                }
            }
        }
    }
    None
}

/// Resolve the Nous access token the way upstream `read_nous_access_token` does
/// (environment override first, then the profile's Nous provider state).
pub fn resolve_access_token(home: &ProfileHome) -> Option<String> {
    env_value(home, "TOOL_GATEWAY_USER_TOKEN")
        .or_else(|| env_value(home, "HERMEX_NOUS_ACCESS_TOKEN"))
        .or_else(|| env_value(home, "NOUS_ACCESS_TOKEN"))
        .or_else(|| read_auth_json(home).and_then(|auth| token_from_auth(&auth)))
}

/// Resolve the Portal base URL (environment override, stored state, default).
pub fn resolve_portal_base_url(home: &ProfileHome) -> String {
    if let Some(value) = env_value(home, "HERMES_PORTAL_BASE_URL")
        .or_else(|| env_value(home, "NOUS_PORTAL_BASE_URL"))
        .or_else(|| env_value(home, "HERMEX_PORTAL_BASE_URL"))
    {
        return value.trim_end_matches('/').to_owned();
    }
    if let Some(stored) = read_auth_json(home)
        .as_ref()
        .and_then(|auth| auth.get("providers"))
        .and_then(|providers| providers.get("nous"))
        .and_then(|nous| nous.get("portal_base_url"))
        .and_then(Value::as_str)
        .and_then(|value| clean(Some(value)))
    {
        return stored.trim_end_matches('/').to_owned();
    }
    DEFAULT_PORTAL_URL.to_owned()
}

fn launched_by_turn() -> bool {
    [
        "HERMES_TURN_LINEAGE",
        "HERMEX_TURN_LINEAGE",
        "HERMES_KANBAN_TASK",
    ]
    .iter()
    .any(|name| std::env::var_os(name).is_some())
}

/// Dispatch one Hermes Mail control action on behalf of the signed-in human.
pub fn control(home: &ProfileHome, action: &Value) -> Result<MailControlResponse, String> {
    let kind = action.get("kind").and_then(Value::as_str).unwrap_or("");
    let is_read = READ_KINDS.contains(&kind);
    let token = resolve_access_token(home).ok_or_else(|| AUTH_HINT.to_owned())?;
    let url = format!("{}{}", resolve_portal_base_url(home), CONTROL_PATH);
    let authorization = format!("Bearer {token}");
    let headers = [
        ("Authorization", authorization.as_str()),
        ("Accept", "application/json"),
    ];
    let response = web_http::request_json(
        "POST",
        &url,
        &headers,
        Some(action),
        DEFAULT_TIMEOUT,
        MAX_BODY_BYTES,
    )
    .map_err(|error| format!("Could not reach Hermes Mail: {error}"))?;

    let status = response.status;
    let payload = response.json().ok();

    if status == 401 {
        return Err(EXPIRED_HINT.to_owned());
    }
    let unreadable_answer = status < 400 && payload.is_none();
    let structured_code = payload
        .as_ref()
        .and_then(|value| value.get("code"))
        .and_then(Value::as_str);
    let ambiguous_gateway_status = AMBIGUOUS_STATUSES.contains(&status)
        && (payload.is_none() || structured_code == Some("outcome_unknown"));
    if !is_read && (ambiguous_gateway_status || unreadable_answer) {
        return Err(OUTCOME_UNKNOWN.to_owned());
    }
    if status >= 400 {
        if let Some(payload) = payload.as_ref() {
            let code = payload
                .get("code")
                .or_else(|| payload.get("error"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("http_{status}"));
            let message = payload
                .get("error")
                .or_else(|| payload.get("error_description"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Hermes Mail returned HTTP {status}."));
            let _ = code;
            return Err(message);
        }
        return Err(format!("Hermes Mail returned HTTP {status}."));
    }
    let Some(payload) = payload else {
        return Err("Hermes Mail returned an unexpected response.".to_owned());
    };
    if !payload.is_object() {
        return Err("Hermes Mail returned an unexpected response.".to_owned());
    }
    Ok(MailControlResponse {
        view: payload
            .get("view")
            .filter(|value| value.is_object())
            .cloned(),
        links: payload
            .get("links")
            .filter(|value| value.is_object())
            .cloned(),
        expires_at: payload
            .get("expiresAt")
            .and_then(Value::as_str)
            .map(str::to_owned),
        sync_state: payload
            .get("syncState")
            .filter(|value| value.is_object())
            .cloned(),
    })
}

fn pick_inbox(view: &Value) -> Option<&Value> {
    view.get("inboxes")
        .and_then(Value::as_array)
        .and_then(|inboxes| inboxes.first())
        .filter(|inbox| inbox.is_object())
}

fn text_of<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("")
}

fn list_len(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0)
}

fn render_overview(view: &Value) -> String {
    let Some(inbox) = pick_inbox(view) else {
        let domain = {
            let domain = text_of(view, "defaultDomain");
            if domain.is_empty() {
                "your Hermes Mail domain"
            } else {
                domain
            }
        };
        return format!(
            "Hermes Mail\n  No Hermes Mail address claimed yet.\n  Domain: @{domain}\n  Addresses are permanent once claimed.\n"
        );
    };
    let address = {
        let address = text_of(inbox, "address");
        if address.is_empty() {
            text_of(inbox, "inboxId")
        } else {
            address
        }
    };
    let outbound_mode = text_of(inbox, "outboundMode");
    let outbound_mode = if outbound_mode.is_empty() {
        "draft_first"
    } else {
        outbound_mode
    };
    let wake_policy = {
        let wake = text_of(inbox, "wakePolicy");
        if wake.is_empty() {
            "trusted_only"
        } else {
            wake
        }
    };
    let drafts = list_len(inbox, "drafts");
    let held = list_len(inbox, "held");
    let trusted = inbox
        .get("trustedSenders")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "(none)".to_owned());
    let mode = if outbound_mode == "draft_first" {
        "Draft-first (requires approval)"
    } else {
        "Direct send"
    };
    format!(
        "Hermes Mail\n  Address: {address}\n  Outbound mode: {mode}\n  Inbound wake: {wake_policy}\n  Pending approvals: {drafts}\n  Held mail: {held}\n  Trusted senders: {trusted}\n"
    )
}

fn render_calendar(links: &Value) -> String {
    let field = |key: &str| {
        let value = text_of(links, key);
        if value.is_empty() {
            "-".to_owned()
        } else {
            value.to_owned()
        }
    };
    format!(
        "Hermes Mail Calendar Subscribe Links\n  Google Calendar: {}\n  Apple / Webcal:  {}\n  ICS Feed URL:    {}\n\n  Keep these subscription URLs private.\n",
        field("googleCalendarUrl"),
        field("webcalUrl"),
        field("icsUrl")
    )
}

fn status(home: &ProfileHome) -> Result<Value, String> {
    let response = control(home, &json!({"kind": "status"}))?;
    Ok(response.view.unwrap_or_else(|| json!({})))
}

fn calendar(home: &ProfileHome, inbox: &Value, rotate: bool) -> Result<String, String> {
    let inbox_id = text_of(inbox, "inboxId");
    let kind = if rotate {
        "rotate_subscribe_link"
    } else {
        "subscribe_link"
    };
    let response = control(home, &json!({"kind": kind, "inboxId": inbox_id}))?;
    Ok(render_calendar(
        response.links.as_ref().unwrap_or(&json!({})),
    ))
}

fn read_line(prompt: &str) -> String {
    print!("{prompt}");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    let _ = std::io::stdin().read_line(&mut line);
    line.trim().to_owned()
}

fn handle_approvals(home: &ProfileHome, inbox: &Value, view: &mut Value) -> Result<(), String> {
    let pending = inbox
        .get("drafts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if pending.is_empty() {
        println!("No drafts waiting for approval.");
        return Ok(());
    }
    for (index, draft) in pending.iter().enumerate() {
        let to = draft
            .get("to")
            .and_then(Value::as_array)
            .map(|values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();
        let subject = text_of(draft, "subject");
        let subject = if subject.is_empty() {
            "(no subject)"
        } else {
            subject
        };
        let preview = text_of(draft, "preview");
        let preview: String = preview.chars().take(60).collect();
        println!("{}. {to} | {subject} | {preview}", index + 1);
    }
    let choice = read_line("Draft # to review (blank to go back): ");
    let Ok(index) = choice.parse::<usize>() else {
        return Ok(());
    };
    if index == 0 || index > pending.len() {
        return Ok(());
    }
    let draft = &pending[index - 1];
    let action = read_line("Action [approve/discard/cancel] (approve): ");
    let action = if action.is_empty() {
        "approve".to_owned()
    } else {
        action
    };
    if action == "cancel" {
        return Ok(());
    }
    if action != "approve" && action != "discard" {
        println!("Unknown action {action}.");
        return Ok(());
    }
    let mut payload = json!({
        "kind": action,
        "inboxId": text_of(inbox, "inboxId"),
        "draftId": text_of(draft, "draftId"),
    });
    if action == "approve" {
        let fingerprint = text_of(draft, "fingerprint");
        if fingerprint.is_empty() {
            println!("Refresh status to load the latest draft version before approving.");
            return Ok(());
        }
        payload["fingerprint"] = json!(fingerprint);
    }
    match control(home, &payload) {
        Ok(response) => {
            println!(
                "Draft {}.",
                if action == "approve" {
                    "approved"
                } else {
                    "discarded"
                }
            );
            if let Some(updated) = response.view {
                *view = updated;
            }
        }
        Err(error) => println!("{error}"),
    }
    Ok(())
}

fn handle_held(home: &ProfileHome, inbox: &Value, view: &mut Value) -> Result<(), String> {
    let held = inbox
        .get("held")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    if held.is_empty() {
        println!("No held mail right now.");
        return Ok(());
    }
    for (index, message) in held.iter().enumerate() {
        let from = text_of(message, "from");
        let subject = text_of(message, "subject");
        let subject = if subject.is_empty() {
            "(no subject)"
        } else {
            subject
        };
        let preview = text_of(message, "preview");
        let preview: String = preview.chars().take(60).collect();
        println!("{}. {from} | {subject} | {preview}", index + 1);
    }
    let choice = read_line("Message # to handle (blank to go back): ");
    let Ok(index) = choice.parse::<usize>() else {
        return Ok(());
    };
    if index == 0 || index > held.len() {
        return Ok(());
    }
    let message = &held[index - 1];
    let action = read_line("Action [release/block/cancel] (cancel): ");
    let action = if action.is_empty() {
        "cancel".to_owned()
    } else {
        action
    };
    if action == "cancel" {
        return Ok(());
    }
    if action != "release" && action != "block" {
        println!("Unknown action {action}.");
        return Ok(());
    }
    let mut payload = json!({
        "kind": action,
        "inboxId": text_of(inbox, "inboxId"),
        "eventId": text_of(message, "eventId"),
    });
    if action == "release" {
        let reason = read_line("Reason for release (Verified safe by owner): ");
        payload["reason"] = json!(if reason.is_empty() {
            "Verified safe by owner".to_owned()
        } else {
            reason
        });
    }
    match control(home, &payload) {
        Ok(response) => {
            println!(
                "Message {}.",
                if action == "release" {
                    "released"
                } else {
                    "blocked"
                }
            );
            if let Some(updated) = response.view {
                *view = updated;
            }
        }
        Err(error) => println!("{error}"),
    }
    Ok(())
}

fn handle_compose(home: &ProfileHome, inbox: &Value, view: &mut Value) -> Result<(), String> {
    let to = read_line("To (comma-separated, blank to cancel): ");
    if to.is_empty() {
        return Ok(());
    }
    let recipients = to
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| json!(value))
        .collect::<Vec<_>>();
    let subject = read_line("Subject: ");
    let text = read_line("Message body: ");
    let send_at = read_line("Schedule UTC ISO timestamp (optional, blank to send now): ");
    let mut payload = json!({
        "kind": "compose",
        "mode": if send_at.is_empty() { "send" } else { "schedule" },
        "inboxId": text_of(inbox, "inboxId"),
        "to": recipients,
        "subject": subject,
        "text": text,
        "idempotencyKey": crate::web_common::random_hex(16),
    });
    if !send_at.is_empty() {
        payload["sendAt"] = json!(send_at);
    }
    match control(home, &payload) {
        Ok(response) => {
            println!(
                "{}",
                if send_at.is_empty() {
                    "Message sent."
                } else {
                    "Scheduled draft created."
                }
            );
            if let Some(updated) = response.view {
                *view = updated;
            }
        }
        Err(error) => println!("{error}"),
    }
    Ok(())
}

fn handle_mode_toggle(home: &ProfileHome, inbox: &Value, view: &mut Value) -> Result<(), String> {
    let current = text_of(inbox, "outboundMode");
    let current = if current.is_empty() {
        "draft_first"
    } else {
        current
    };
    let wake = text_of(inbox, "wakePolicy");
    let wake = if wake.is_empty() {
        "trusted_only"
    } else {
        wake
    };
    let next = if current == "direct_send" {
        "draft_first"
    } else {
        "direct_send"
    };
    match control(
        home,
        &json!({
            "kind": "settings",
            "inboxId": text_of(inbox, "inboxId"),
            "outboundMode": next,
            "wakePolicy": wake,
        }),
    ) {
        Ok(response) => {
            println!("Outbound mode set to {next}.");
            if let Some(updated) = response.view {
                *view = updated;
            }
        }
        Err(error) => println!("{error}"),
    }
    Ok(())
}

fn handle_trust(home: &ProfileHome, inbox: &Value, view: &mut Value) -> Result<(), String> {
    let email = read_line("Personal email to trust (blank to cancel): ");
    if email.is_empty() {
        return Ok(());
    }
    let inbox_id = text_of(inbox, "inboxId");
    match control(
        home,
        &json!({"kind": "request_trust_code", "inboxId": inbox_id, "email": email}),
    ) {
        Ok(response) => {
            if let Some(updated) = response.view {
                *view = updated;
            }
            println!("Verification code sent to {email}.");
        }
        Err(error) => {
            println!("{error}");
            return Ok(());
        }
    }
    let code = read_line("Enter 6-digit verification code (blank to cancel): ");
    if code.is_empty() {
        return Ok(());
    }
    match control(
        home,
        &json!({"kind": "verify_trust_code", "inboxId": inbox_id, "email": email, "code": code}),
    ) {
        Ok(response) => {
            println!("{email} is now trusted.");
            if let Some(updated) = response.view {
                *view = updated;
            }
        }
        Err(error) => println!("{error}"),
    }
    Ok(())
}

fn run_interactive_menu(home: &ProfileHome, mut view: Value) -> Result<(), String> {
    loop {
        println!("{}", render_overview(&view));
        let Some(inbox) = pick_inbox(&view).cloned() else {
            let answer = read_line("Claim your permanent Hermes Mail address now? [Y/n]: ");
            if answer.eq_ignore_ascii_case("n") {
                return Ok(());
            }
            let handle = read_line("Handle (leave blank to cancel): ").to_lowercase();
            if handle.is_empty() {
                return Ok(());
            }
            match control(home, &json!({"kind": "claim", "username": handle})) {
                Ok(response) => {
                    if let Some(updated) = response.view {
                        view = updated;
                        continue;
                    }
                    return Ok(());
                }
                Err(error) => {
                    println!("{error}");
                    continue;
                }
            }
        };
        let choice = read_line(
            "Action ([a]pprovals [h]eld [c]ompose [m]ode [t]rust [l]inks [R]otate-cal [r]efresh [q]uit): ",
        );
        match choice.as_str() {
            "a" => handle_approvals(home, &inbox, &mut view)?,
            "h" => handle_held(home, &inbox, &mut view)?,
            "c" => handle_compose(home, &inbox, &mut view)?,
            "m" => handle_mode_toggle(home, &inbox, &mut view)?,
            "t" => handle_trust(home, &inbox, &mut view)?,
            "l" => match calendar(home, &inbox, false) {
                Ok(text) => print!("{text}"),
                Err(error) => println!("{error}"),
            },
            "R" => match calendar(home, &inbox, true) {
                Ok(text) => print!("{text}"),
                Err(error) => println!("{error}"),
            },
            "r" => match status(home) {
                Ok(updated) => view = updated,
                Err(error) => println!("{error}"),
            },
            "q" | "" => return Ok(()),
            other => println!("Unknown action {other}."),
        }
    }
}

/// `hermex mail` entry point.
pub fn mail_command(home: &ProfileHome, args: MailArgs) -> Result<String, AppError> {
    let interactive = std::io::stdin().is_terminal();
    let needs_person = match args.command.as_ref() {
        None => true,
        Some(MailCommand::Status) => false,
        Some(MailCommand::Claim { .. }) => true,
        Some(MailCommand::Calendar { rotate }) => *rotate,
    };
    if needs_person && launched_by_turn() {
        return Err(AppError::InvalidInput(AGENT_REFUSAL.to_owned()));
    }
    if needs_person && !interactive {
        return Err(AppError::InvalidInput(TTY_REFUSAL.to_owned()));
    }
    match args.command {
        Some(MailCommand::Status) => {
            let view = status(home).map_err(AppError::InvalidInput)?;
            Ok(render_overview(&view))
        }
        Some(MailCommand::Claim { username }) => {
            let handle = match username {
                Some(value) if !value.trim().is_empty() => value.trim().to_lowercase(),
                _ => {
                    let handle = read_line("Handle (leave blank to cancel): ").to_lowercase();
                    if handle.is_empty() {
                        let view = status(home).map_err(AppError::InvalidInput)?;
                        return Ok(render_overview(&view));
                    }
                    handle
                }
            };
            let response = control(home, &json!({"kind": "claim", "username": handle}))
                .map_err(AppError::InvalidInput)?;
            Ok(render_overview(
                response.view.as_ref().unwrap_or(&json!({})),
            ))
        }
        Some(MailCommand::Calendar { rotate }) => {
            let view = status(home).map_err(AppError::InvalidInput)?;
            let Some(inbox) = pick_inbox(&view) else {
                return Err(AppError::InvalidInput(
                    "Claim a Hermes Mail address first (`hermex mail claim`).".to_owned(),
                ));
            };
            let text = calendar(home, inbox, rotate).map_err(AppError::InvalidInput)?;
            Ok(text)
        }
        None => {
            let view = status(home).map_err(AppError::InvalidInput)?;
            run_interactive_menu(home, view).map_err(AppError::InvalidInput)?;
            Ok(String::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overview_renders_claimed_inbox_and_empty_state() {
        let empty = json!({"defaultDomain": "mail.example"});
        let text = render_overview(&empty);
        assert!(text.contains("No Hermes Mail address claimed yet."));
        assert!(text.contains("@mail.example"));
        let view = json!({
            "inboxes": [{
                "inboxId": "inbox-1",
                "address": "agent@mail.example",
                "outboundMode": "draft_first",
                "wakePolicy": "trusted_only",
                "drafts": [{"draftId": "d1"}],
                "held": [],
                "trustedSenders": ["owner@example.com"]
            }]
        });
        let text = render_overview(&view);
        assert!(text.contains("Address: agent@mail.example"));
        assert!(text.contains("Outbound mode: Draft-first (requires approval)"));
        assert!(text.contains("Pending approvals: 1"));
        assert!(text.contains("Trusted senders: owner@example.com"));
    }

    #[test]
    fn calendar_renders_all_links() {
        let text = render_calendar(&json!({
            "googleCalendarUrl": "https://g",
            "webcalUrl": "webcal://w",
            "icsUrl": "https://i"
        }));
        assert!(text.contains("Google Calendar: https://g"));
        assert!(text.contains("Apple / Webcal:  webcal://w"));
        assert!(text.contains("ICS Feed URL:    https://i"));
    }

    #[test]
    fn token_resolution_reads_auth_json_provider_and_pool() {
        let auth = json!({"providers": {"nous": {"access_token": "tok-provider"}}});
        assert_eq!(token_from_auth(&auth).as_deref(), Some("tok-provider"));
        let auth = json!({"credential_pool": {"nous": [{"api_key": "tok-pool"}]}});
        assert_eq!(token_from_auth(&auth).as_deref(), Some("tok-pool"));
        assert_eq!(token_from_auth(&json!({})), None);
    }
}
