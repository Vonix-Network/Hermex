//! Discord platform adapter: inbound shaping, mention/allowlist policy,
//! outbound chunking, retries, dedupe, and slash interactions.
//!
//! Contract: [`crate::platforms`]. This is a bounded adapter, not a Gateway
//! websocket client. Inbound payloads are the JSON object a Gateway
//! `MESSAGE_CREATE` event carries; delivery speaks Discord's REST message
//! endpoint over a verified rustls session (`https://`) or a plain
//! `TcpStream` (`http://`).
//!
//! Transport boundary: `deliver` sends `https://` through the rustls client so
//! the bot token never crosses a plaintext link, and accepts `http://` only
//! for `localhost`, `127.0.0.1`, or `[::1]`. Loopback HTTP is what the test
//! suite drives.
//!
//! Policy is fail-closed. Empty allowlists deny; they never mean "allow all".
//! A DM needs both the explicit `allow_direct_messages` opt-in and a channel
//! allowlist that covers its channel (or `*`), because a DM has no guild to
//! compare and the channel id is not known to the operator in advance.

use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, InboundMessage, OutboundMessage,
    PlatformAdapter, TurnRequest,
};
use crate::tls::HttpStream;
use rand::Rng;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Discord's per-message character cap.
pub const DISCORD_MAX_MESSAGE_CHARS: usize = 2000;
/// Discord's embed-description cap, in characters.
pub const DISCORD_MAX_EMBED_DESCRIPTION_CHARS: usize = 4096;
/// Discord's embed-title cap, in characters.
pub const DISCORD_MAX_EMBED_TITLE_CHARS: usize = 256;

/// Gateway intents needed to receive guild messages, DMs, and their content:
/// `GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT`. The last is
/// privileged and must also be enabled in the Discord developer portal.
pub const REQUIRED_INTENTS: u64 = (1 << 0) | (1 << 9) | (1 << 12) | (1 << 15);

const MAX_INBOUND_ATTACHMENTS: usize = 10;
const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;
const MAX_REPLY_ATTEMPTS: usize = 16;
const MAX_COMMAND_NAME_CHARS: usize = 64;

/// Result of handling one interaction payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InteractionOutcome {
    /// Not an interaction this adapter consumes (unknown type, duplicate id,
    /// unauthorized channel, bot author, malformed body).
    Ignore,
    /// A slash command the adapter accepts; drive this turn.
    Turn(Box<TurnRequest>),
    /// A command that is not in `known_commands`. The caller posts
    /// [`RefusalPayload::response_body`] back to Discord.
    Refusal(RefusalPayload),
    /// A secure-input button clicked by the person the agent asked: answer Discord
    /// with [`SecretFormModal::response_body`] (interaction callback type 9).
    Modal(SecretFormModal),
    /// The requester submitted the secret modal. Save the value with
    /// `secure_input::answer_request` and answer ephemerally; never log it.
    SecretSubmitted(SecretSubmission),
}

impl InteractionOutcome {
    pub fn turn(&self) -> Option<&TurnRequest> {
        match self {
            Self::Turn(turn) => Some(turn),
            _ => None,
        }
    }
}

/// The modal form a secure-input button opens. Carries no secret (none exists yet).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretFormModal {
    pub request_id: String,
    pub name: String,
}

/// The secret typed into the modal by its requester. `value` redacts its `Debug` output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretSubmission {
    pub request_id: String,
    pub name: String,
    pub value: crate::config::SecretValue,
}

/// A secure-form card registered by [`DiscordAdapter::begin_secret_form`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretForm {
    pub request_id: String,
    pub name: String,
    pub reason: String,
    pub requester_id: String,
    pub channel_id: String,
}

/// Why a secure-form card was refused before sending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretFormError {
    InvalidId(&'static str),
    InvalidValue(String),
    TooMany,
}

impl std::fmt::Display for SecretFormError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidId(field) => write!(formatter, "{field} is not a Discord id"),
            Self::InvalidValue(reason) => formatter.write_str(reason),
            Self::TooMany => formatter.write_str("too many secure forms are waiting"),
        }
    }
}

impl std::error::Error for SecretFormError {}

/// Discord interaction custom-id namespace for the secure-input form.
pub const SECURE_INPUT_CUSTOM_PREFIX: &str = "hermes_secure_input";
pub const SECURE_INPUT_OPEN_PREFIX: &str = "hermes_secure_input:open:";
pub const SECURE_INPUT_VALUE_PREFIX: &str = "hermes_secure_input:value:";
/// Discord's modal text-input cap. The plugin store accepts more; the modal cannot send more.
pub const SECURE_INPUT_MODAL_MAX_VALUE: usize = 4000;
const MAX_PENDING_SECRET_FORMS: usize = 16;
const SECURE_INPUT_MODAL_TEXT_LIMIT: usize = 45;
const SECURE_INPUT_REASON_LIMIT: usize = 300;

impl SecretFormModal {
    /// Discord interaction callback body (`type: 9` = MODAL). The input's own custom_id names
    /// the same request so the submit can be matched without trusting client state.
    pub fn response_body(&self) -> Value {
        let title = format!("Secure input: {}", self.name);
        let title: String = title.chars().take(SECURE_INPUT_MODAL_TEXT_LIMIT).collect();
        json!({
            "type": 9,
            "data": {
                "custom_id": format!("{SECURE_INPUT_VALUE_PREFIX}{}", self.request_id),
                "title": title,
                "components": [{
                    "type": 1,
                    "components": [{
                        "type": 4,
                        "custom_id": format!("{SECURE_INPUT_VALUE_PREFIX}{}", self.request_id),
                        "label": "Secret value",
                        "style": 1,
                        "min_length": 1,
                        "max_length": SECURE_INPUT_MODAL_MAX_VALUE,
                        "required": true,
                        "placeholder": "Type or paste the secret; it is not posted in chat"
                    }]
                }]
            }
        })
    }
}

/// Ephemeral confirmation (callback type 4, `flags: 64`) sent after the modal submit.
pub fn secret_form_saved_response(name: &str) -> Value {
    json!({
        "type": 4,
        "data": {
            "content": format!("Saved securely. Hermes sees only {{{{secret:{name}}}}} — the value was not posted in chat."),
            "flags": 64
        }
    })
}

/// Message PATCH body that closes the prompt card after the secret was saved.
pub fn secret_form_closed_patch(name: &str) -> Value {
    json!({
        "content": format!("Answered privately — the secure form for {name} is closed."),
        "embeds": [],
        "components": []
    })
}

/// Message PATCH body when the form timed out unanswered.
pub fn secret_form_expired_patch(name: &str) -> Value {
    json!({
        "content": format!("Secure form for {name} expired. Ask Hermes to request it again."),
        "embeds": [],
        "components": []
    })
}

/// The interaction callback payload for a refused command: an ephemeral
/// message, so an unknown command is answered instead of silently dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefusalPayload {
    pub text: String,
}

impl RefusalPayload {
    pub fn response_body(&self) -> Value {
        json!({
            "type": 4,
            "data": {
                "content": self.text,
                "flags": 64,
            }
        })
    }
}

pub struct DiscordAdapter {
    config: AdapterConfig,
    seen: BoundedLru,
    deliveries: DeliveryLedger,
    secret_forms: VecDeque<SecretForm>,
}

impl DiscordAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        let capacity = config.dedupe_capacity.max(1);
        Self {
            config,
            seen: BoundedLru::new(capacity),
            deliveries: DeliveryLedger::new(capacity),
            secret_forms: VecDeque::new(),
        }
    }

    pub fn config(&self) -> &AdapterConfig {
        &self.config
    }

    /// Shape one interaction. Component/modal interactions in the secure-input namespace are
    /// handled by [`Self::begin_secret_form`]'s state machine; type 2 (APPLICATION_COMMAND)
    /// keeps the existing slash-command path.
    pub fn handle_interaction(&mut self, payload: &Value) -> InteractionOutcome {
        if matches!(
            payload.get("type").and_then(Value::as_u64),
            Some(3) | Some(5)
        ) {
            return self.handle_secret_form_interaction(payload);
        }
        let Some(parsed) = parse_interaction(payload) else {
            return InteractionOutcome::Ignore;
        };
        if parsed.author_is_bot || parsed.inbound.author_id == self.config.bot_user_id {
            return InteractionOutcome::Ignore;
        }
        if self.seen.seen(&parsed.inbound.raw_id) {
            return InteractionOutcome::Ignore;
        }
        if !self.admitted(&parsed.inbound) {
            return InteractionOutcome::Ignore;
        }
        if self.is_known_command(&parsed.command) {
            let command = Some(parsed.command.clone());
            let turn = TurnRequest::from_inbound(parsed.inbound, parsed.text, command);
            InteractionOutcome::Turn(Box::new(turn))
        } else {
            InteractionOutcome::Refusal(RefusalPayload {
                text: self.unknown_command_text(&parsed.command),
            })
        }
    }

    /// Register a secure-form card and return the Discord message body to POST to
    /// `/channels/{channel_id}/messages`. The card names the variable and reason; no secret is
    /// stored here until the requester submits the modal.
    pub fn begin_secret_form(
        &mut self,
        request_id: &str,
        name: &str,
        reason: &str,
        requester_id: &str,
        channel_id: &str,
    ) -> Result<Value, SecretFormError> {
        if request_id.is_empty()
            || request_id.len() > 64
            || !request_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        {
            return Err(SecretFormError::InvalidValue(
                "request id is malformed".to_owned(),
            ));
        }
        crate::secure_input::check_name(name).map_err(SecretFormError::InvalidValue)?;
        if !is_discord_id(requester_id) {
            return Err(SecretFormError::InvalidId("requester id"));
        }
        if !is_discord_id(channel_id) {
            return Err(SecretFormError::InvalidId("channel id"));
        }
        if self.secret_forms.len() >= MAX_PENDING_SECRET_FORMS {
            return Err(SecretFormError::TooMany);
        }
        self.secret_forms
            .retain(|form| form.request_id != request_id);
        let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
        let reason: String = reason.chars().take(SECURE_INPUT_REASON_LIMIT).collect();
        let form = SecretForm {
            request_id: request_id.to_owned(),
            name: name.to_owned(),
            reason: reason.clone(),
            requester_id: requester_id.to_owned(),
            channel_id: channel_id.to_owned(),
        };
        let description = if reason.is_empty() {
            "The agent needs this secret to continue.".to_owned()
        } else {
            reason
        };
        let body = json!({
            "content": format!(
                "<@{requester_id}> — Hermes is asking for **{name}**. Use the button to open a private form; the value is never posted in this channel."
            ),
            "allowed_mentions": {"users": [requester_id]},
            "embeds": [{
                "title": format!("Hermes is asking for {name}"),
                "description": description,
                "color": 15_844_367_u32
            }],
            "components": [{
                "type": 1,
                "components": [{
                    "type": 2,
                    "style": 1,
                    "label": "Enter secret privately",
                    "custom_id": format!("{SECURE_INPUT_OPEN_PREFIX}{request_id}")
                }]
            }]
        });
        self.secret_forms.push_back(form);
        Ok(body)
    }

    /// Pending secure-form cards waiting for a button click or modal submit.
    pub fn pending_secret_forms(&self) -> usize {
        self.secret_forms.len()
    }

    fn handle_secret_form_interaction(&mut self, payload: &Value) -> InteractionOutcome {
        let Some(object) = payload.as_object() else {
            return InteractionOutcome::Ignore;
        };
        let interaction_type = object.get("type").and_then(Value::as_u64);
        let Some(data) = object.get("data").and_then(Value::as_object) else {
            return InteractionOutcome::Ignore;
        };
        let Some(custom_id) = data.get("custom_id").and_then(Value::as_str) else {
            return InteractionOutcome::Ignore;
        };
        let (kind, request_id) =
            if let Some(rest) = custom_id.strip_prefix(SECURE_INPUT_OPEN_PREFIX) {
                ("open", rest)
            } else if let Some(rest) = custom_id.strip_prefix(SECURE_INPUT_VALUE_PREFIX) {
                ("value", rest)
            } else {
                return InteractionOutcome::Ignore;
            };
        let Some(raw_id) = id_field(object.get("id")) else {
            return InteractionOutcome::Ignore;
        };
        let Some(channel_id) = id_field(object.get("channel_id")) else {
            return InteractionOutcome::Ignore;
        };
        if !is_discord_id(&raw_id) || !is_discord_id(&channel_id) {
            return InteractionOutcome::Ignore;
        }
        let member = object.get("member").and_then(Value::as_object);
        let user = member
            .and_then(|member| member.get("user"))
            .and_then(Value::as_object)
            .or_else(|| object.get("user").and_then(Value::as_object));
        let Some(user) = user else {
            return InteractionOutcome::Ignore;
        };
        let Some(author_id) = id_field(user.get("id")) else {
            return InteractionOutcome::Ignore;
        };
        let author_is_bot = user.get("bot").and_then(Value::as_bool).unwrap_or(false);
        if author_is_bot || author_id == self.config.bot_user_id {
            return InteractionOutcome::Ignore;
        }
        if self.seen.seen(&raw_id) {
            return InteractionOutcome::Ignore;
        }
        let guild_id = object
            .get("guild_id")
            .and_then(id_value)
            .filter(|value| is_discord_id(value));
        let inbound = InboundMessage {
            platform: "discord".into(),
            guild_id: guild_id.clone(),
            channel_id: channel_id.clone(),
            parent_channel_id: object
                .get("channel")
                .and_then(Value::as_object)
                .and_then(|channel| channel.get("parent_id"))
                .and_then(id_value)
                .filter(|value| is_discord_id(value)),
            author_id: author_id.clone(),
            author_name: author_id.clone(),
            text: String::new(),
            attachments: Vec::new(),
            reply_to: None,
            raw_id,
            is_direct: guild_id.is_none(),
        };
        if !self.admitted(&inbound) {
            return InteractionOutcome::Ignore;
        }
        let Some(form) = self
            .secret_forms
            .iter()
            .find(|form| form.request_id == request_id)
            .cloned()
        else {
            return InteractionOutcome::Refusal(RefusalPayload {
                text: "This secure form is no longer open. Ask Hermes to request it again."
                    .to_owned(),
            });
        };
        if form.requester_id != author_id || form.channel_id != channel_id {
            return InteractionOutcome::Refusal(RefusalPayload {
                text: "Only the person the agent asked can use this secure form.".to_owned(),
            });
        }
        match (interaction_type, kind) {
            (Some(3), "open") => InteractionOutcome::Modal(SecretFormModal {
                request_id: form.request_id,
                name: form.name,
            }),
            (Some(5), "value") => {
                let Some(value) = modal_text_value(data, custom_id) else {
                    return InteractionOutcome::Refusal(RefusalPayload {
                        text: "Not saved: the value is empty.".to_owned(),
                    });
                };
                let trimmed = value.trim();
                if trimmed.is_empty() {
                    return InteractionOutcome::Refusal(RefusalPayload {
                        text: "Not saved: the value is empty.".to_owned(),
                    });
                }
                if trimmed.chars().count() > SECURE_INPUT_MODAL_MAX_VALUE {
                    return InteractionOutcome::Refusal(RefusalPayload {
                        text: format!(
                            "Not saved: the value is longer than {SECURE_INPUT_MODAL_MAX_VALUE} characters."
                        ),
                    });
                }
                self.secret_forms
                    .retain(|pending| pending.request_id != form.request_id);
                InteractionOutcome::SecretSubmitted(SecretSubmission {
                    request_id: form.request_id,
                    name: form.name,
                    value: crate::config::SecretValue::new(trimmed.to_owned()),
                })
            }
            _ => InteractionOutcome::Ignore,
        }
    }

    fn admitted(&self, inbound: &InboundMessage) -> bool {
        let channel_allowed = list_allows(&self.config.allowed_channels, &inbound.channel_id)
            || inbound
                .parent_channel_id
                .as_deref()
                .map(|parent| list_allows(&self.config.allowed_channels, parent))
                .unwrap_or(false);
        if !channel_allowed {
            return false;
        }
        match inbound.guild_id.as_deref() {
            Some(guild_id) => list_allows(&self.config.allowed_guilds, guild_id),
            None => self.config.trigger.allow_direct_messages,
        }
    }

    fn is_known_command(&self, name: &str) -> bool {
        self.config
            .known_commands
            .iter()
            .any(|entry| entry.trim().trim_start_matches('/') == name)
    }

    fn unknown_command_text(&self, name: &str) -> String {
        let known = self
            .config
            .known_commands
            .iter()
            .map(|entry| {
                let trimmed = entry.trim();
                if trimmed.starts_with('/') {
                    trimmed.to_string()
                } else {
                    format!("/{trimmed}")
                }
            })
            .filter(|entry| entry.chars().count() > 1)
            .collect::<Vec<_>>();
        if known.is_empty() {
            format!("Unknown command: /{name}. No slash commands are enabled.")
        } else {
            format!("Unknown command: /{name}. Supported: {}", known.join(", "))
        }
    }

    /// Text the agent should see, plus the command name when a trigger was a
    /// prefix command. `None` means the message is ambient conversation.
    fn trigger(&self, parsed: &ParsedMessage) -> Option<(String, Option<String>)> {
        let text = parsed.inbound.text.clone();
        if parsed.inbound.is_direct {
            return Some((text, None));
        }
        if let Some(prefix) = self
            .config
            .trigger
            .command_prefix
            .as_deref()
            .filter(|prefix| !prefix.is_empty())
        {
            if let Some(rest) = strip_command_prefix(&text, prefix) {
                let rest = rest.trim_start();
                if !rest.is_empty() {
                    let name = rest
                        .split_whitespace()
                        .next()
                        .unwrap_or_default()
                        .chars()
                        .take(MAX_COMMAND_NAME_CHARS)
                        .collect::<String>();
                    return Some((rest.to_string(), Some(name)));
                }
            }
        }
        if parsed.mentions_bot || !self.config.trigger.require_mention {
            Some((text, None))
        } else {
            None
        }
    }

    fn compose(
        &self,
        outbound: &OutboundMessage,
    ) -> Result<(String, Option<Value>), DeliveryError> {
        let mut text = outbound.text.trim_end().to_string();
        let mut embed = None;
        if let Some(tool) = &outbound.tool_output {
            let title = truncate_chars(tool.title.trim(), DISCORD_MAX_EMBED_TITLE_CHARS);
            let body = truncate_chars(&tool.body, DISCORD_MAX_EMBED_DESCRIPTION_CHARS);
            if self.config.embeds_for_tool_output {
                embed = Some(json!({
                    "title": title,
                    "description": body,
                }));
            } else {
                text.push_str("\n\n");
                if !title.is_empty() {
                    text.push_str("**");
                    text.push_str(&title);
                    text.push_str("**\n");
                }
                text.push_str("~~~~\n");
                text.push_str(&tool.body);
                text.push_str("\n~~~~");
            }
        }
        if text.is_empty() && embed.is_none() {
            return Err(DeliveryError::InvalidMessage(
                "outbound message has no text, tool output, or embed".into(),
            ));
        }
        Ok((text, embed))
    }

    fn send_chunk(
        &self,
        channel_id: &str,
        content: &str,
        reply_to: Option<&str>,
        embed: Option<&Value>,
    ) -> Result<String, DeliveryError> {
        let mut payload = Map::new();
        payload.insert("content".into(), json!(content));
        // Provider output never pings @everyone/@here or roles implicitly.
        payload.insert("allowed_mentions".into(), json!({ "parse": [] }));
        if let Some(reply_to) = reply_to {
            payload.insert(
                "message_reference".into(),
                json!({
                    "message_id": reply_to,
                    "fail_if_not_exists": false,
                }),
            );
        }
        if let Some(embed) = embed {
            payload.insert("embeds".into(), json!([embed]));
        }
        let body = serde_json::to_vec(&payload)
            .map_err(|error| DeliveryError::InvalidMessage(format!("encode payload: {error}")))?;

        let max_attempts = self.config.max_attempts.clamp(1, MAX_REPLY_ATTEMPTS);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.post_message(channel_id, &body) {
                Ok(reply) => {
                    if (200..300).contains(&reply.status) {
                        return Ok(response_message_id(&reply.body));
                    }
                    let summary = self.summarize(&reply.body);
                    if reply.status == 429 {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::RateLimited {
                                attempts: attempt,
                                body: summary,
                            });
                        }
                        let wait = self
                            .retry_after(&reply)
                            .unwrap_or_else(|| self.backoff(attempt));
                        std::thread::sleep(wait);
                        continue;
                    }
                    if (500..600).contains(&reply.status) {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::ServerError {
                                status: reply.status,
                                attempts: attempt,
                                body: summary,
                            });
                        }
                        std::thread::sleep(self.backoff(attempt));
                        continue;
                    }
                    return Err(DeliveryError::Permanent {
                        status: reply.status,
                        body: summary,
                    });
                }
                Err(error @ DeliveryError::Transport(_)) => {
                    if attempt >= max_attempts {
                        return Err(error);
                    }
                    std::thread::sleep(self.backoff(attempt));
                }
                Err(other) => return Err(other),
            }
        }
    }

    fn retry_after(&self, reply: &HttpReply) -> Option<Duration> {
        let seconds = serde_json::from_slice::<Value>(&reply.body)
            .ok()
            .and_then(|value| value.get("retry_after").cloned())
            .and_then(json_seconds)
            .or_else(|| {
                reply
                    .header("retry-after")
                    .and_then(|value| value.trim().parse::<f64>().ok())
            })?;
        if !seconds.is_finite() || seconds <= 0.0 {
            return Some(Duration::ZERO);
        }
        let ceiling = self.config.retry_after_ceiling.as_secs_f64();
        if ceiling <= 0.0 {
            return Some(Duration::ZERO);
        }
        Some(Duration::from_secs_f64(seconds.min(ceiling)))
    }

    fn backoff(&self, attempt: usize) -> Duration {
        let base_ms = self.config.retry_base.as_millis().max(1) as u64;
        let cap_ms = self.config.retry_max.as_millis().max(1) as u64;
        let shift = attempt.saturating_sub(1).min(6) as u32;
        let nominal = base_ms.saturating_mul(1u64 << shift).min(cap_ms);
        // +/- 50% jitter so a fleet of adapters does not retry in lockstep.
        let jitter = rand::thread_rng().gen_range(50u64..=150u64);
        Duration::from_millis((nominal.saturating_mul(jitter) / 100).max(1))
    }

    fn summarize(&self, body: &[u8]) -> String {
        let text = String::from_utf8_lossy(body);
        let redacted = self.redact(&text);
        let one_line = redacted
            .chars()
            .map(|character| {
                if character.is_control() {
                    ' '
                } else {
                    character
                }
            })
            .collect::<String>()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        truncate_chars(one_line.trim(), MAX_ERROR_BODY_CHARS)
    }

    fn redact(&self, text: &str) -> String {
        let token = self.config.bot_token.expose();
        if token.is_empty() {
            text.to_string()
        } else {
            text.replace(token, "[REDACTED]")
        }
    }

    fn post_message(&self, channel_id: &str, body: &[u8]) -> Result<HttpReply, DeliveryError> {
        let endpoint = Endpoint::parse(&self.config.api_base)?;
        let path = format!("{}/channels/{channel_id}/messages", endpoint.path_prefix);
        let address = format!("{}:{}", endpoint.host, endpoint.port);
        let addresses = address
            .to_socket_addrs()
            .map_err(|error| DeliveryError::Transport(format!("resolve API base: {error}")))?
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Err(DeliveryError::Transport(
                "API base resolved no address".into(),
            ));
        }
        let mut stream = None;
        let mut last_error = None;
        for candidate in &addresses {
            match TcpStream::connect_timeout(candidate, self.config.http_timeout) {
                Ok(value) => {
                    stream = Some(value);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = stream.ok_or_else(|| {
            DeliveryError::Transport(format!(
                "connect API base: {}",
                last_error
                    .map(|error| error.to_string())
                    .unwrap_or_else(|| "no address".into())
            ))
        })?;
        let mut stream = HttpStream::establish(
            endpoint.secure,
            tcp,
            &endpoint.host,
            self.config.http_timeout,
            None,
        )
        .map_err(|error| DeliveryError::Transport(self.redact(&error.to_string())))?;
        stream
            .set_read_timeout(Some(self.config.http_timeout))
            .map_err(|error| DeliveryError::Transport(format!("read timeout setup: {error}")))?;
        stream
            .set_write_timeout(Some(self.config.http_timeout))
            .map_err(|error| DeliveryError::Transport(format!("write timeout setup: {error}")))?;

        let head = format!(
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bot {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nUser-Agent: hermes-agent-rs/{}\r\nConnection: close\r\n\r\n",
            endpoint.host_header(),
            self.config.bot_token.expose(),
            body.len(),
            env!("CARGO_PKG_VERSION"),
        );
        stream
            .write_all(head.as_bytes())
            .map_err(|error| DeliveryError::Transport(format!("request write: {error}")))?;
        stream
            .write_all(body)
            .map_err(|error| DeliveryError::Transport(format!("request body write: {error}")))?;
        stream
            .shutdown(std::net::Shutdown::Write)
            .map_err(|error| DeliveryError::Transport(format!("request shutdown: {error}")))?;

        let mut reader = BufReader::new(stream);
        read_response(&mut reader).map_err(|error| DeliveryError::Transport(self.redact(&error)))
    }
}

impl PlatformAdapter for DiscordAdapter {
    fn platform(&self) -> &'static str {
        "discord"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let parsed = parse_message(message, &self.config.bot_user_id)?;
        if self.seen.seen(&parsed.inbound.raw_id) {
            return None;
        }
        if parsed.author_is_bot || parsed.inbound.author_id == self.config.bot_user_id {
            return None;
        }
        if !self.admitted(&parsed.inbound) {
            return None;
        }
        let (text, command) = self.trigger(&parsed)?;
        if text.trim().is_empty() && parsed.inbound.attachments.is_empty() {
            return None;
        }
        Some(TurnRequest::from_inbound(parsed.inbound, text, command))
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        if !is_discord_id(&outbound.channel_id) {
            return Err(DeliveryError::InvalidMessage(
                "channel id is not a Discord id".into(),
            ));
        }
        if let Some(reply_to) = outbound.reply_to.as_deref() {
            if !is_discord_id(reply_to) {
                return Err(DeliveryError::InvalidMessage(
                    "reply reference is not a Discord id".into(),
                ));
            }
        }
        let delivery_key = outbound.delivery_id.as_deref();
        if let Some(key) = delivery_key {
            if let Some(ack) = self.deliveries.completed(key) {
                return Ok(ack.clone());
            }
        }
        let (text, embed) = self.compose(outbound)?;
        let chunks = chunk_message(&text, DISCORD_MAX_MESSAGE_CHARS);
        let mut progress = delivery_key
            .map(|key| self.deliveries.progress(key))
            .unwrap_or_default();
        if progress.next_chunk > chunks.len() {
            progress = DeliveryProgress::default();
        }
        for index in progress.next_chunk..chunks.len() {
            let reply_to = if index == 0 {
                outbound.reply_to.as_deref()
            } else {
                None
            };
            let embed = if index == 0 { embed.as_ref() } else { None };
            let message_id =
                self.send_chunk(&outbound.channel_id, &chunks[index], reply_to, embed)?;
            progress.message_ids.push(message_id);
            progress.next_chunk = index + 1;
            if let Some(key) = delivery_key {
                self.deliveries.record_progress(key, progress.clone());
            }
        }
        let ack = DeliveryAck {
            message_ids: progress.message_ids,
            chunks: chunks.len(),
        };
        if let Some(key) = delivery_key {
            self.deliveries.complete(key, ack.clone());
        }
        Ok(ack)
    }
}

// ---------------------------------------------------------------------------
// Inbound shaping
// ---------------------------------------------------------------------------

struct ParsedMessage {
    inbound: InboundMessage,
    author_is_bot: bool,
    mentions_bot: bool,
}

struct ParsedInteraction {
    inbound: InboundMessage,
    text: String,
    command: String,
    author_is_bot: bool,
}

fn parse_message(raw: &Value, bot_user_id: &str) -> Option<ParsedMessage> {
    let object = raw.as_object()?;
    let raw_id = id_field(object.get("id"))?;
    let channel_id = id_field(object.get("channel_id"))?;
    let author = object.get("author")?.as_object()?;
    let author_id = id_field(author.get("id"))?;
    if !is_discord_id(&raw_id) || !is_discord_id(&channel_id) || !is_discord_id(&author_id) {
        return None;
    }
    let guild_id = object
        .get("guild_id")
        .and_then(id_value)
        .filter(|value| is_discord_id(value));
    let parent_channel_id = object
        .get("channel")
        .and_then(Value::as_object)
        .and_then(|channel| channel.get("parent_id"))
        .and_then(id_value)
        .filter(|value| is_discord_id(value));
    let content = object.get("content").and_then(Value::as_str).unwrap_or("");
    let mention_names = mention_names(object.get("mentions"));
    let mentions_bot = !bot_user_id.is_empty()
        && (mention_names.contains_key(bot_user_id) || contains_user_mention(content, bot_user_id));
    let author_is_bot = author.get("bot").and_then(Value::as_bool).unwrap_or(false);
    let author_name = object
        .get("member")
        .and_then(Value::as_object)
        .and_then(|member| member.get("nick"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            author
                .get("global_name")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| author.get("username").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| author_id.clone());
    let reply_to = object
        .get("referenced_message")
        .and_then(Value::as_object)
        .and_then(|referenced| referenced.get("id"))
        .and_then(id_value)
        .or_else(|| {
            object
                .get("message_reference")
                .and_then(Value::as_object)
                .and_then(|reference| reference.get("message_id"))
                .and_then(id_value)
        })
        .filter(|value| is_discord_id(value));
    let attachments = parse_attachments(object.get("attachments"));
    let text = resolve_mentions(content, &mention_names);
    Some(ParsedMessage {
        inbound: InboundMessage {
            platform: "discord".into(),
            guild_id: guild_id.clone(),
            channel_id,
            parent_channel_id,
            author_id,
            author_name,
            text,
            attachments,
            reply_to,
            raw_id,
            is_direct: guild_id.is_none(),
        },
        author_is_bot,
        mentions_bot,
    })
}

fn parse_interaction(raw: &Value) -> Option<ParsedInteraction> {
    let object = raw.as_object()?;
    if object.get("type").and_then(Value::as_u64) != Some(2) {
        return None;
    }
    let raw_id = id_field(object.get("id"))?;
    let channel_id = id_field(object.get("channel_id"))?;
    if !is_discord_id(&raw_id) || !is_discord_id(&channel_id) {
        return None;
    }
    let guild_id = object
        .get("guild_id")
        .and_then(id_value)
        .filter(|value| is_discord_id(value));
    let member = object.get("member").and_then(Value::as_object);
    let user = member
        .and_then(|member| member.get("user"))
        .and_then(Value::as_object)
        .or_else(|| object.get("user").and_then(Value::as_object))?;
    let author_id = id_field(user.get("id"))?;
    if !is_discord_id(&author_id) {
        return None;
    }
    let data = object.get("data")?.as_object()?;
    let command = data
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty() && name.chars().count() <= MAX_COMMAND_NAME_CHARS)?
        .to_string();
    let author_name = member
        .and_then(|member| member.get("nick"))
        .and_then(Value::as_str)
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            user.get("global_name")
                .and_then(Value::as_str)
                .filter(|value| !value.trim().is_empty())
        })
        .or_else(|| user.get("username").and_then(Value::as_str))
        .map(str::to_string)
        .unwrap_or_else(|| author_id.clone());
    let parent_channel_id = object
        .get("channel")
        .and_then(Value::as_object)
        .and_then(|channel| channel.get("parent_id"))
        .and_then(id_value)
        .filter(|value| is_discord_id(value));
    let mut text = format!("/{command}");
    let rendered = render_interaction_options(data.get("options"));
    if !rendered.is_empty() {
        text.push(' ');
        text.push_str(&rendered.join(" "));
    }
    Some(ParsedInteraction {
        inbound: InboundMessage {
            platform: "discord".into(),
            guild_id: guild_id.clone(),
            channel_id,
            parent_channel_id,
            author_id,
            author_name,
            text: text.clone(),
            attachments: Vec::new(),
            reply_to: None,
            raw_id,
            is_direct: guild_id.is_none(),
        },
        text,
        command,
        author_is_bot: user.get("bot").and_then(Value::as_bool).unwrap_or(false),
    })
}

/// Extract the text value of the modal input whose `custom_id` matches (Discord action-row shape).
fn modal_text_value(data: &Map<String, Value>, custom_id: &str) -> Option<String> {
    let rows = data.get("components")?.as_array()?;
    for row in rows {
        let components = row.get("components").and_then(Value::as_array)?;
        for component in components {
            if component.get("custom_id").and_then(Value::as_str) == Some(custom_id) {
                return component
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }
    }
    None
}

fn parse_attachments(value: Option<&Value>) -> Vec<InboundAttachment> {
    let Some(items) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    for item in items.iter().take(MAX_INBOUND_ATTACHMENTS) {
        let Some(object) = item.as_object() else {
            continue;
        };
        let id = object.get("id").and_then(id_value).unwrap_or_default();
        let filename = object
            .get("filename")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if filename.is_empty() && url.is_empty() {
            continue;
        }
        attachments.push(InboundAttachment {
            id,
            filename,
            mime: object
                .get("content_type")
                .and_then(Value::as_str)
                .map(str::to_string),
            url,
            size: object.get("size").and_then(Value::as_u64).unwrap_or(0),
        });
    }
    attachments
}

fn mention_names(value: Option<&Value>) -> HashMap<String, String> {
    let mut names = HashMap::new();
    let Some(items) = value.and_then(Value::as_array) else {
        return names;
    };
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        let Some(id) = object.get("id").and_then(id_value) else {
            continue;
        };
        let Some(name) = object.get("username").and_then(Value::as_str) else {
            continue;
        };
        if !name.trim().is_empty() {
            names.insert(id, name.trim().to_string());
        }
    }
    names
}

fn render_interaction_options(value: Option<&Value>) -> Vec<String> {
    let mut parts = Vec::new();
    render_options(value, &mut parts);
    parts
}

fn render_options(value: Option<&Value>, parts: &mut Vec<String>) {
    let Some(items) = value.and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let Some(object) = item.as_object() else {
            continue;
        };
        if matches!(object.get("type").and_then(Value::as_u64), Some(1 | 2)) {
            if let Some(name) = object.get("name").and_then(Value::as_str) {
                let name = name.trim();
                if !name.is_empty() {
                    parts.push(name.to_string());
                }
            }
            render_options(object.get("options"), parts);
        } else if let Some(value) = object.get("value") {
            let rendered = match value {
                Value::String(value) => value.clone(),
                Value::Number(value) => value.to_string(),
                Value::Bool(value) => value.to_string(),
                _ => continue,
            };
            let rendered = rendered.trim();
            if !rendered.is_empty() {
                parts.push(rendered.to_string());
            }
        }
    }
}

/// Rewrite `<@id>`, `<@!id>`, `<@&id>`, and `<#id>` into tokens the agent can
/// read. Unknown users keep their id so nothing is silently dropped.
pub fn resolve_mentions(content: &str, names: &HashMap<String, String>) -> String {
    let mut output = String::with_capacity(content.len());
    let mut rest = content;
    while let Some(position) = rest.find('<') {
        output.push_str(&rest[..position]);
        let tail = &rest[position..];
        if let Some((consumed, rendered)) = mention_token(tail, names) {
            output.push_str(&rendered);
            rest = &tail[consumed..];
        } else {
            output.push('<');
            rest = &tail[1..];
        }
    }
    output.push_str(rest);
    output
}

fn mention_token(tail: &str, names: &HashMap<String, String>) -> Option<(usize, String)> {
    let inner = tail.strip_prefix('<')?;
    if let Some(rest) = inner.strip_prefix("@&") {
        let (id, consumed) = take_mention_id(rest)?;
        return Some((consumed + 3, format!("@role:{id}")));
    }
    if let Some(rest) = inner.strip_prefix('#') {
        let (id, consumed) = take_mention_id(rest)?;
        return Some((consumed + 2, format!("#channel:{id}")));
    }
    let rest = inner.strip_prefix('@')?;
    let (rest, nick) = match rest.strip_prefix('!') {
        Some(stripped) => (stripped, true),
        None => (rest, false),
    };
    let (id, consumed) = take_mention_id(rest)?;
    let rendered = names
        .get(&id)
        .map(|name| format!("@{name}"))
        .unwrap_or_else(|| format!("@user:{id}"));
    Some((consumed + 2 + if nick { 1 } else { 0 }, rendered))
}

fn take_mention_id(rest: &str) -> Option<(String, usize)> {
    let end = rest.find('>')?;
    let id = &rest[..end];
    if id.is_empty() || !id.chars().all(|character| character.is_ascii_digit()) {
        return None;
    }
    Some((id.to_string(), end + 1))
}

fn contains_user_mention(content: &str, user_id: &str) -> bool {
    if user_id.is_empty() {
        return false;
    }
    content.contains(&format!("<@{user_id}>")) || content.contains(&format!("<@!{user_id}>"))
}

fn strip_command_prefix<'a>(content: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = content.strip_prefix(prefix)?;
    match rest.chars().next() {
        None => Some(rest),
        Some(character) if character.is_whitespace() => Some(rest),
        Some(_) => None,
    }
}

fn list_allows(entries: &[String], id: &str) -> bool {
    entries.iter().any(|entry| entry == "*" || entry == id)
}

fn is_discord_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 32
        && value.chars().all(|character| character.is_ascii_digit())
}

fn id_value(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.is_empty() => Some(value.clone()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn id_field(value: Option<&Value>) -> Option<String> {
    value.and_then(id_value)
}

// ---------------------------------------------------------------------------
// Chunking
// ---------------------------------------------------------------------------

/// Split text into chunks of at most `limit` characters. Splits prefer a line
/// break, then a word break, and only hard-split a word that cannot fit. A
/// split inside a Markdown code fence closes the fence in one chunk and
/// reopens it (with the same language tag) in the next, so every delivered
/// message is valid on its own.
pub fn chunk_message(text: &str, limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let characters = text.chars().collect::<Vec<_>>();
    if characters.len() <= limit {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut start = 0usize;
    let mut fence: Option<String> = None;
    while start < characters.len() {
        let prefix = fence
            .as_ref()
            .map(|language| format!("```{language}\n"))
            .unwrap_or_default();
        let prefix_len = prefix.chars().count();
        if prefix_len + 8 >= limit {
            // A pathological budget cannot carry a fence; fall back to raw
            // character windows rather than looping on an oversized prefix.
            fence = None;
            let end = (start + limit).min(characters.len());
            chunks.push(characters[start..end].iter().collect());
            start = end;
            continue;
        }
        let remaining = &characters[start..];
        let final_body = remaining.iter().collect::<String>();
        let final_fence = fence_state_after(&final_body, fence.as_deref());
        let final_len = prefix_len + remaining.len() + if final_fence.is_some() { 4 } else { 0 };
        if final_len <= limit {
            let mut chunk = prefix;
            chunk.extend(remaining.iter());
            if final_fence.is_some() {
                chunk.push_str("\n```");
            }
            chunks.push(chunk);
            break;
        }
        let capacity = limit - prefix_len;
        let mut body_capacity = capacity;
        let (split, open_after) = loop {
            let max_end = (start + body_capacity).min(characters.len());
            let split = choose_split(&characters, start, max_end);
            let body = characters[start..split].iter().collect::<String>();
            let open_after = fence_state_after(&body, fence.as_deref());
            let chunk_len = prefix_len + (split - start) + if open_after.is_some() { 4 } else { 0 };
            if chunk_len <= limit {
                break (split, open_after);
            }
            let overflow = chunk_len - limit;
            body_capacity = body_capacity.saturating_sub(overflow.max(1));
        };
        let body = characters[start..split].iter().collect::<String>();
        let mut chunk = prefix;
        chunk.push_str(&body);
        if open_after.is_some() {
            chunk.push_str("\n```");
        }
        chunks.push(chunk);
        fence = open_after;
        start = split;
        while start < characters.len() && characters[start].is_whitespace() {
            start += 1;
        }
    }
    chunks
}

/// Pick the last line break, then the last space, in `[start, end)`. A
/// boundary at `start` itself is useless (it would not shrink the text), so
/// that case falls back to a hard split at `end`.
fn choose_split(characters: &[char], start: usize, end: usize) -> usize {
    let region = &characters[start..end];
    let newline = region.iter().rposition(|character| *character == '\n');
    let space = region.iter().rposition(|character| *character == ' ');
    newline
        .or(space)
        .map(|offset| start + offset)
        .filter(|index| *index > start)
        .unwrap_or(end)
}

fn fence_state_after(body: &str, initial: Option<&str>) -> Option<String> {
    let mut state = initial.map(str::to_string);
    for line in body.split('\n') {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix("```") else {
            continue;
        };
        match state {
            Some(_) => state = None,
            None => state = Some(rest.trim().to_string()),
        }
    }
    state
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

struct Endpoint {
    secure: bool,
    host: String,
    port: u16,
    path_prefix: String,
}

impl Endpoint {
    fn parse(api_base: &str) -> Result<Self, DeliveryError> {
        let (secure, rest) = if let Some(rest) = api_base.strip_prefix("https://") {
            (true, rest)
        } else if let Some(rest) = api_base.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(DeliveryError::UnsupportedTransport(
                "API base must start with http:// or https://".into(),
            ));
        };
        if rest.contains('@')
            || rest.contains('?')
            || rest.contains('#')
            || rest
                .chars()
                .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(DeliveryError::InvalidMessage(
                "API base contains unsupported components".into(),
            ));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = parse_authority(authority, secure)?;
        if !secure && !matches!(host.as_str(), "localhost" | "127.0.0.1" | "[::1]") {
            return Err(DeliveryError::UnsupportedTransport(format!(
                "plain HTTP is restricted to loopback; {host} would send the bot token in clear text"
            )));
        }
        let path = path.trim_end_matches('/');
        let path_prefix = if path.is_empty() {
            String::new()
        } else {
            format!("/{path}")
        };
        Ok(Self {
            secure,
            host,
            port,
            path_prefix,
        })
    }

    fn host_header(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

/// Split `host[:port]` (or `[v6][:port]`). `https` defaults to port 443;
/// plain `http` keeps the explicit-port requirement.
fn parse_authority(authority: &str, secure: bool) -> Result<(String, u16), DeliveryError> {
    if let Some(stripped) = authority.strip_prefix('[') {
        let Some(close) = stripped.find(']') else {
            return Err(DeliveryError::InvalidMessage(
                "API base has an unterminated IPv6 host".into(),
            ));
        };
        let host = format!("[{}]", &stripped[..close]);
        let port = match &stripped[close + 1..] {
            "" if secure => 443,
            "" => {
                return Err(DeliveryError::InvalidMessage(
                    "API base must include an explicit port".into(),
                ))
            }
            suffix => {
                let suffix = suffix.strip_prefix(':').ok_or_else(|| {
                    DeliveryError::InvalidMessage("API base has an invalid authority".into())
                })?;
                parse_port(suffix)?
            }
        };
        return Ok((host, port));
    }
    if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') || host.is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "API base has an invalid host".into(),
            ));
        }
        return Ok((host.to_string(), parse_port(port)?));
    }
    if secure {
        if authority.is_empty() {
            return Err(DeliveryError::InvalidMessage("API base has no host".into()));
        }
        return Ok((authority.to_string(), 443));
    }
    Err(DeliveryError::InvalidMessage(
        "API base must include an explicit port".into(),
    ))
}

fn parse_port(raw: &str) -> Result<u16, DeliveryError> {
    let port = raw
        .parse::<u16>()
        .map_err(|_| DeliveryError::InvalidMessage("API base has an invalid port".into()))?;
    if port == 0 {
        return Err(DeliveryError::InvalidMessage(
            "API base cannot use port 0".into(),
        ));
    }
    Ok(port)
}

struct HttpReply {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

fn read_response(reader: &mut impl BufRead) -> Result<HttpReply, String> {
    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let read = reader
            .read_until(b'\n', &mut line)
            .map_err(|error| format!("response header read: {error}"))?;
        if read == 0 {
            return Err("response ended before its headers".into());
        }
        head.extend_from_slice(&line);
        if head.len() > MAX_RESPONSE_HEAD_BYTES {
            return Err("response headers exceed the bound".into());
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
    }
    let head = String::from_utf8(head).map_err(|_| "response headers are not UTF-8".to_string())?;
    let mut lines = head.lines();
    let status_line = lines
        .next()
        .ok_or_else(|| "response has no status line".to_string())?;
    let mut parts = status_line.split_whitespace();
    let protocol = parts.next().unwrap_or_default();
    if !protocol.starts_with("HTTP/") {
        return Err("response has an invalid protocol".into());
    }
    let status = parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| "response has an invalid status".to_string())?;
    let mut headers = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        headers.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
    }
    let chunked = headers.iter().any(|(name, value)| {
        name == "transfer-encoding" && value.to_ascii_lowercase().contains("chunked")
    });
    let content_length = headers
        .iter()
        .find(|(name, _)| name == "content-length")
        .and_then(|(_, value)| value.parse::<usize>().ok());
    let mut body = Vec::new();
    if chunked {
        read_chunked(reader, &mut body)?;
    } else {
        let limit = content_length
            .unwrap_or(MAX_RESPONSE_BODY_BYTES)
            .min(MAX_RESPONSE_BODY_BYTES);
        reader
            .take(limit as u64)
            .read_to_end(&mut body)
            .map_err(|error| format!("response body read: {error}"))?;
    }
    Ok(HttpReply {
        status,
        headers,
        body,
    })
}

fn read_chunked(reader: &mut impl BufRead, body: &mut Vec<u8>) -> Result<(), String> {
    loop {
        let mut line = String::new();
        let read = reader
            .read_line(&mut line)
            .map_err(|error| format!("chunk size read: {error}"))?;
        if read == 0 {
            return Err("chunked response ended before its size line".into());
        }
        let size_text = line.trim().split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size_text, 16)
            .map_err(|_| "chunked response has an invalid size".to_string())?;
        if size == 0 {
            loop {
                let mut trailer = String::new();
                let read = reader
                    .read_line(&mut trailer)
                    .map_err(|error| format!("chunk trailer read: {error}"))?;
                if read == 0 || trailer.trim().is_empty() {
                    break;
                }
            }
            return Ok(());
        }
        let remaining = MAX_RESPONSE_BODY_BYTES.saturating_sub(body.len());
        let take = size.min(remaining);
        reader
            .take(take as u64)
            .read_to_end(body)
            .map_err(|error| format!("chunked body read: {error}"))?;
        if take < size || body.len() >= MAX_RESPONSE_BODY_BYTES {
            return Ok(());
        }
        let mut boundary = [0u8; 2];
        reader
            .read_exact(&mut boundary)
            .map_err(|error| format!("chunk boundary read: {error}"))?;
        if boundary != *b"\r\n" {
            return Err("chunked response has a malformed boundary".into());
        }
    }
}

fn response_message_id(body: &[u8]) -> String {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| value.get("id").and_then(id_value))
        .unwrap_or_default()
}

fn json_seconds(value: Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Dedupe
// ---------------------------------------------------------------------------

struct BoundedLru {
    capacity: usize,
    order: VecDeque<String>,
    members: HashSet<String>,
}

impl BoundedLru {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            order: VecDeque::new(),
            members: HashSet::new(),
        }
    }

    /// True when `id` was already present; otherwise inserts it, evicting the
    /// oldest entry past capacity.
    fn seen(&mut self, id: &str) -> bool {
        if self.members.contains(id) {
            return true;
        }
        self.insert(id);
        false
    }

    fn insert(&mut self, id: &str) -> Option<String> {
        if !self.members.insert(id.to_string()) {
            return None;
        }
        self.order.push_back(id.to_string());
        if self.order.len() > self.capacity {
            let evicted = self.order.pop_front();
            if let Some(evicted) = &evicted {
                self.members.remove(evicted);
            }
            return evicted;
        }
        None
    }
}

#[derive(Clone, Debug, Default)]
struct DeliveryProgress {
    next_chunk: usize,
    message_ids: Vec<String>,
}

struct DeliveryLedger {
    capacity: usize,
    completed_ids: BoundedLru,
    acks: HashMap<String, DeliveryAck>,
    progress: HashMap<String, DeliveryProgress>,
    progress_order: VecDeque<String>,
}

impl DeliveryLedger {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            completed_ids: BoundedLru::new(capacity),
            acks: HashMap::new(),
            progress: HashMap::new(),
            progress_order: VecDeque::new(),
        }
    }

    fn completed(&self, id: &str) -> Option<&DeliveryAck> {
        self.acks.get(id)
    }

    fn progress(&self, id: &str) -> DeliveryProgress {
        self.progress.get(id).cloned().unwrap_or_default()
    }

    fn record_progress(&mut self, id: &str, progress: DeliveryProgress) {
        if !self.progress.contains_key(id) {
            self.progress_order.push_back(id.to_string());
        }
        self.progress.insert(id.to_string(), progress);
        while self.progress.len() > self.capacity {
            let Some(oldest) = self.progress_order.pop_front() else {
                break;
            };
            if oldest == id {
                self.progress_order.push_back(oldest);
                break;
            }
            self.progress.remove(&oldest);
        }
    }

    fn complete(&mut self, id: &str, ack: DeliveryAck) {
        self.progress.remove(id);
        if let Some(evicted) = self.completed_ids.insert(id) {
            self.acks.remove(&evicted);
            self.progress.remove(&evicted);
        }
        self.acks.insert(id.to_string(), ack);
    }
}
