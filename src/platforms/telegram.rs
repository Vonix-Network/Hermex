//! Telegram platform adapter: Bot API `Update` shaping, mention/allowlist
//! policy, outbound chunking, retries, dedupe, and streamed edits.
//!
//! Contract: [`crate::platforms`]. Inbound payloads are the JSON object a
//! Bot API `getUpdates`/webhook delivery carries (`message`,
//! `edited_message`, or `callback_query`). Delivery speaks `sendMessage` over
//! a verified rustls session (`https://`) or a plain `TcpStream` (`http://`,
//! loopback only, for scripted tests).
//!
//! Policy is fail-closed. Empty allowlists deny; they never mean "allow all".
//! A direct message needs both the explicit `allow_direct_messages` opt-in and
//! a channel allowlist that covers its chat id (or `*`).
//!
//! `bot_user_id` for this adapter is the bot's `@username` (with or without
//! the leading `@`) or its numeric Telegram user id. Either form recognizes a
//! `mention` entity, a `text_mention` entity, a `/command@botname` entity, and
//! a reply whose `from` is the bot.
//!
//! Attachment URLs are `telegram://file/<file_id>`: the Bot API exposes file
//! content only through a follow-up `getFile`, so the adapter hands the
//! runtime the id instead of inventing a download URL.

use super::discord::chunk_message;
use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, InboundMessage, OutboundMessage,
    PlatformAdapter, TurnRequest,
};
use crate::tls::HttpStream;
use rand::Rng;
use serde_json::{json, Map, Value};
use std::collections::{HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// The Bot API's per-message cap, in UTF-16 code units (the unit Telegram
/// counts; [`chunk_telegram_message`] converts a character budget into a
/// chunk limit that cannot overflow it).
pub const TELEGRAM_MAX_MESSAGE_CHARS: usize = 4096;

/// The Bot API base. Operators pass it through
/// [`AdapterConfig::with_api_base`](crate::platforms::AdapterConfig::with_api_base).
pub const TELEGRAM_API_BASE: &str = "https://api.telegram.org";

const MAX_INBOUND_ATTACHMENTS: usize = 10;
const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;
const MAX_REPLY_ATTEMPTS: usize = 16;
const MAX_COMMAND_NAME_CHARS: usize = 64;
const MAX_CHAT_ID_CHARS: usize = 20;

/// A refusal from `editMessageText`. `TooOld` is the typed answer for a
/// message Telegram will not edit any more; callers post a fresh message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelegramEditError {
    TooOld {
        body: String,
    },
    TooLong {
        units: usize,
    },
    InvalidMessage(String),
    Permanent {
        status: u16,
        body: String,
    },
    RateLimited {
        attempts: usize,
        body: String,
    },
    ServerError {
        status: u16,
        attempts: usize,
        body: String,
    },
    Transport(String),
}

impl Display for TelegramEditError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooOld { body } => write!(formatter, "message is too old to edit: {body}"),
            Self::TooLong { units } => write!(
                formatter,
                "edit text is {units} UTF-16 units; the Bot API cap is {TELEGRAM_MAX_MESSAGE_CHARS}"
            ),
            Self::InvalidMessage(message) => write!(formatter, "invalid edit: {message}"),
            Self::Permanent { status, body } => {
                write!(formatter, "permanent HTTP {status}: {body}")
            }
            Self::RateLimited { attempts, body } => {
                write!(formatter, "rate limited after {attempts} attempts: {body}")
            }
            Self::ServerError {
                status,
                attempts,
                body,
            } => write!(
                formatter,
                "server error HTTP {status} after {attempts} attempts: {body}"
            ),
            Self::Transport(message) => write!(formatter, "transport error: {message}"),
        }
    }
}

impl std::error::Error for TelegramEditError {}

/// Parse-mode policy for one outbound text. MarkdownV2 is used only when the
/// text carries a balanced code fence, and the text is escaped for it:
/// outside fences every MarkdownV2 metacharacter is escaped, inside fences only
/// `\` and `` ` `` are escaped. Prose renders unchanged; formatting inside it
/// is not interpreted, so a stray `_` or `*` can never make Telegram refuse
/// the send. Returns the text to send and the `parse_mode` to select.
pub fn format_outbound_text(text: &str) -> (String, Option<&'static str>) {
    if has_balanced_fence(text) {
        (format_markdown_v2(text), Some("MarkdownV2"))
    } else {
        (text.to_string(), None)
    }
}

/// True when the text has at least one code fence and every fence is closed.
pub fn has_balanced_fence(text: &str) -> bool {
    let fences = text
        .split('\n')
        .filter(|line| line.trim_start().starts_with("```"))
        .count();
    fences > 0 && fences % 2 == 0
}

/// Escape text for Telegram MarkdownV2, keeping fenced code blocks as fences.
pub fn format_markdown_v2(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut in_code = false;
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            output.push('\n');
        }
        if line.trim_start().starts_with("```") {
            output.push_str(line);
            in_code = !in_code;
            continue;
        }
        for character in line.chars() {
            if in_code {
                if character == '\\' || character == '`' {
                    output.push('\\');
                }
            } else if matches!(
                character,
                '_' | '*'
                    | '['
                    | ']'
                    | '('
                    | ')'
                    | '~'
                    | '`'
                    | '>'
                    | '#'
                    | '+'
                    | '-'
                    | '='
                    | '|'
                    | '{'
                    | '}'
                    | '.'
                    | '!'
                    | '\\'
            ) {
                output.push('\\');
            }
            output.push(character);
        }
    }
    output
}

/// Split Telegram text for delivery. The shared Markdown-aware chunker splits
/// on line, then word boundaries and closes/reopens a fence across the cut; the
/// limit handed to it is reduced by the text's astral-character count so no
/// chunk can exceed Telegram's 4096 **UTF-16** unit cap.
pub fn chunk_telegram_message(text: &str) -> Vec<String> {
    let astral = text
        .chars()
        .filter(|character| *character as u32 > 0xFFFF)
        .count();
    // A chunk of `limit` characters can carry at most `limit + astral` UTF-16
    // units, so `4096 - astral` keeps every chunk inside the Bot API cap. An
    // emoji-only text with more than 4096 astral characters uses half windows:
    // 2048 characters of two units each is still exactly 4096 units.
    let limit = if astral >= TELEGRAM_MAX_MESSAGE_CHARS {
        TELEGRAM_MAX_MESSAGE_CHARS / 2
    } else {
        TELEGRAM_MAX_MESSAGE_CHARS - astral
    }
    .max(1);
    chunk_message(text, limit)
}

pub struct TelegramAdapter {
    config: AdapterConfig,
    seen: BoundedLru,
    deliveries: DeliveryLedger,
}

impl TelegramAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        let capacity = config.dedupe_capacity.max(1);
        Self {
            config,
            seen: BoundedLru::new(capacity),
            deliveries: DeliveryLedger::new(capacity),
        }
    }

    pub fn config(&self) -> &AdapterConfig {
        &self.config
    }

    fn admitted(&self, inbound: &InboundMessage) -> bool {
        let allowed = self
            .config
            .allowed_channels
            .iter()
            .any(|entry| entry == "*" || entry == &inbound.channel_id);
        if !allowed {
            return false;
        }
        if inbound.is_direct {
            self.config.trigger.allow_direct_messages
        } else {
            true
        }
    }

    /// Text the agent should see, plus the command name when a trigger was a
    /// prefix command. `None` means the message is ambient conversation.
    fn trigger(&self, parsed: &ParsedUpdate) -> Option<(String, Option<String>)> {
        let text = parsed.inbound.text.clone();
        if parsed.kind == TelegramKind::Callback {
            return Some((text, None));
        }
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
        if parsed.mentions_bot || parsed.reply_to_bot || !self.config.trigger.require_mention {
            Some((text, None))
        } else {
            None
        }
    }

    fn compose(&self, outbound: &OutboundMessage) -> Result<String, DeliveryError> {
        let mut text = outbound.text.trim_end().to_string();
        if let Some(tool) = &outbound.tool_output {
            let title = tool.title.trim();
            if !title.is_empty() {
                text.push_str("\n\n");
                text.push_str(title);
                text.push('\n');
            } else {
                text.push_str("\n\n");
            }
            text.push_str(&tool.body);
        }
        if text.trim().is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "outbound message has no text or tool output".into(),
            ));
        }
        Ok(text)
    }

    fn send_chunk(
        &self,
        chat_id: &str,
        text: &str,
        reply_to: Option<&str>,
        parse_mode: Option<&str>,
    ) -> Result<String, DeliveryError> {
        let mut payload = Map::new();
        payload.insert("chat_id".into(), chat_value(chat_id));
        payload.insert("text".into(), json!(text));
        if let Some(mode) = parse_mode {
            payload.insert("parse_mode".into(), json!(mode));
        }
        if let Some(reply_to) = reply_to {
            if let Ok(message_id) = reply_to.parse::<i64>() {
                payload.insert("reply_to_message_id".into(), json!(message_id));
            }
        }
        let body = serde_json::to_vec(&payload)
            .map_err(|error| DeliveryError::InvalidMessage(format!("encode payload: {error}")))?;

        let max_attempts = self.config.max_attempts.clamp(1, MAX_REPLY_ATTEMPTS);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.post_json("sendMessage", &body) {
                Ok(reply) => {
                    let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
                    let ok = parsed
                        .as_ref()
                        .and_then(|value| value.get("ok"))
                        .and_then(Value::as_bool);
                    if (200..300).contains(&reply.status) && ok != Some(false) {
                        let message_id = parsed
                            .as_ref()
                            .and_then(|value| value.pointer("/result/message_id"))
                            .and_then(id_value)
                            .unwrap_or_default();
                        return Ok(message_id);
                    }
                    let summary = self.summarize(&reply.body);
                    let error_code = parsed
                        .as_ref()
                        .and_then(|value| value.get("error_code"))
                        .and_then(Value::as_u64)
                        .unwrap_or(reply.status as u64);
                    if reply.status == 429 || error_code == 429 {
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

    /// Edit a message the bot sent (the streamed-update path). Telegram
    /// answers a message it will no longer edit with a 400 whose body is
    /// classified as `TooOld`; an edit text over the cap is refused locally.
    pub fn edit_message(
        &mut self,
        chat_id: &str,
        message_id: &str,
        text: &str,
    ) -> Result<(), TelegramEditError> {
        if !is_telegram_chat_id(chat_id) {
            return Err(TelegramEditError::InvalidMessage(
                "chat id is not a Telegram chat id".into(),
            ));
        }
        if !is_positive_id(message_id) {
            return Err(TelegramEditError::InvalidMessage(
                "message id is not a Telegram message id".into(),
            ));
        }
        if self.config.bot_token.is_empty() {
            return Err(TelegramEditError::InvalidMessage(
                "bot token is empty".into(),
            ));
        }
        let (formatted, parse_mode) = format_outbound_text(text);
        let units = utf16_units(&formatted);
        if units > TELEGRAM_MAX_MESSAGE_CHARS {
            return Err(TelegramEditError::TooLong { units });
        }
        let mut payload = Map::new();
        payload.insert("chat_id".into(), chat_value(chat_id));
        payload.insert("message_id".into(), json!(message_id));
        payload.insert("text".into(), json!(formatted));
        if let Some(mode) = parse_mode {
            payload.insert("parse_mode".into(), json!(mode));
        }
        let body = serde_json::to_vec(&payload).map_err(|error| {
            TelegramEditError::InvalidMessage(format!("encode payload: {error}"))
        })?;

        let max_attempts = self.config.max_attempts.clamp(1, MAX_REPLY_ATTEMPTS);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.post_json("editMessageText", &body) {
                Ok(reply) => {
                    let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
                    let ok = parsed
                        .as_ref()
                        .and_then(|value| value.get("ok"))
                        .and_then(Value::as_bool);
                    if (200..300).contains(&reply.status) && ok != Some(false) {
                        return Ok(());
                    }
                    let summary = self.summarize(&reply.body);
                    let error_code = parsed
                        .as_ref()
                        .and_then(|value| value.get("error_code"))
                        .and_then(Value::as_u64)
                        .unwrap_or(reply.status as u64);
                    if reply.status == 429 || error_code == 429 {
                        if attempt >= max_attempts {
                            return Err(TelegramEditError::RateLimited {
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
                            return Err(TelegramEditError::ServerError {
                                status: reply.status,
                                attempts: attempt,
                                body: summary,
                            });
                        }
                        std::thread::sleep(self.backoff(attempt));
                        continue;
                    }
                    if reply.status == 400 && summary.to_ascii_lowercase().contains("too old") {
                        return Err(TelegramEditError::TooOld { body: summary });
                    }
                    return Err(TelegramEditError::Permanent {
                        status: reply.status,
                        body: summary,
                    });
                }
                Err(DeliveryError::Transport(message)) => {
                    if attempt >= max_attempts {
                        return Err(TelegramEditError::Transport(self.redact(&message)));
                    }
                    std::thread::sleep(self.backoff(attempt));
                }
                Err(DeliveryError::RateLimited { attempts, body }) => {
                    return Err(TelegramEditError::RateLimited { attempts, body })
                }
                Err(DeliveryError::ServerError {
                    status,
                    attempts,
                    body,
                }) => {
                    return Err(TelegramEditError::ServerError {
                        status,
                        attempts,
                        body,
                    })
                }
                Err(error) => {
                    return Err(TelegramEditError::Transport(
                        self.redact(&error.to_string()),
                    ))
                }
            }
        }
    }

    fn retry_after(&self, reply: &HttpReply) -> Option<Duration> {
        let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
        let seconds = parsed.as_ref().and_then(telegram_retry_after).or_else(|| {
            reply
                .header("retry-after")
                .and_then(|value| value.trim().parse::<f64>().ok())
        })?;
        clamp_retry_after(seconds, self.config.retry_after_ceiling)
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

    fn post_json(&self, method: &str, body: &[u8]) -> Result<HttpReply, DeliveryError> {
        let endpoint = Endpoint::parse(&self.config.api_base)?;
        // The bot token is part of the Bot API path by design. It never enters
        // an error string; `summarize`/`redact` cover responses.
        let path = format!(
            "{}/bot{}/{}",
            endpoint.path_prefix,
            self.config.bot_token.expose(),
            method
        );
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
            "POST {path} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\nUser-Agent: hermes-agent-rs/{}\r\nConnection: close\r\n\r\n",
            endpoint.host_header(),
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

impl PlatformAdapter for TelegramAdapter {
    fn platform(&self) -> &'static str {
        "telegram"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let parsed = parse_update(message, &self.config.bot_user_id)?;
        if self.seen.seen(&parsed.dedupe_key) {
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
        Some(turn_from_inbound(parsed.inbound, text, command))
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        if !is_telegram_chat_id(&outbound.channel_id) {
            return Err(DeliveryError::InvalidMessage(
                "chat id is not a Telegram chat id".into(),
            ));
        }
        if let Some(reply_to) = outbound.reply_to.as_deref() {
            if !is_positive_id(reply_to) {
                return Err(DeliveryError::InvalidMessage(
                    "reply reference is not a Telegram message id".into(),
                ));
            }
        }
        if self.config.bot_token.is_empty() {
            return Err(DeliveryError::InvalidMessage("bot token is empty".into()));
        }
        let delivery_key = outbound.delivery_id.as_deref();
        if let Some(key) = delivery_key {
            if let Some(ack) = self.deliveries.completed(key) {
                return Ok(ack.clone());
            }
        }
        let text = self.compose(outbound)?;
        let (formatted, parse_mode) = format_outbound_text(&text);
        let chunks = chunk_telegram_message(&formatted);
        if chunks.is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "outbound message produced no chunks".into(),
            ));
        }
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
            let message_id =
                self.send_chunk(&outbound.channel_id, &chunks[index], reply_to, parse_mode)?;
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TelegramKind {
    Message,
    Edit,
    Callback,
}

struct ParsedUpdate {
    kind: TelegramKind,
    inbound: InboundMessage,
    dedupe_key: String,
    author_is_bot: bool,
    mentions_bot: bool,
    reply_to_bot: bool,
}

fn parse_update(raw: &Value, bot_user_id: &str) -> Option<ParsedUpdate> {
    let object = raw.as_object()?;
    if let Some(callback) = object.get("callback_query").and_then(Value::as_object) {
        return parse_callback(callback);
    }
    if let Some(message) = object.get("message").and_then(Value::as_object) {
        return parse_message(message, bot_user_id, TelegramKind::Message);
    }
    if let Some(message) = object.get("edited_message").and_then(Value::as_object) {
        return parse_message(message, bot_user_id, TelegramKind::Edit);
    }
    None
}

fn parse_message(
    message: &Map<String, Value>,
    bot_user_id: &str,
    kind: TelegramKind,
) -> Option<ParsedUpdate> {
    let message_id = positive_id(message.get("message_id"))?;
    let chat = message.get("chat")?.as_object()?;
    let chat_id = chat_id_value(chat.get("id"))?;
    let chat_type = text_field(chat, "type").unwrap_or_default();
    let is_direct = chat_type == "private";
    let from = message.get("from")?.as_object()?;
    let author_id = id_field(from.get("id"))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let author_is_bot = from.get("is_bot").and_then(Value::as_bool).unwrap_or(false);
    let author_name = display_name(from);
    let text = text_field(message, "text")
        .or_else(|| text_field(message, "caption"))
        .unwrap_or_default();
    let attachments = parse_attachments(message);
    let reply = message.get("reply_to_message").and_then(Value::as_object);
    let reply_to = reply
        .and_then(|reply| reply.get("message_id"))
        .and_then(positive_id_value);
    let reply_to_bot = reply
        .map(|reply| reply_from_is_bot(reply, bot_user_id))
        .unwrap_or(false);
    let mentions_bot = mentions_bot(message, &text, bot_user_id);
    let dedupe_key = match kind {
        TelegramKind::Edit => {
            let edit_date = id_field(message.get("edit_date"))?;
            format!("edit:{chat_id}:{message_id}:{edit_date}")
        }
        _ => format!("message:{chat_id}:{message_id}"),
    };
    Some(ParsedUpdate {
        kind,
        inbound: InboundMessage {
            platform: "telegram".into(),
            guild_id: None,
            channel_id: chat_id,
            parent_channel_id: None,
            author_id,
            author_name,
            text,
            attachments,
            reply_to,
            raw_id: message_id,
            is_direct,
        },
        dedupe_key,
        author_is_bot,
        mentions_bot,
        reply_to_bot,
    })
}

fn parse_callback(callback: &Map<String, Value>) -> Option<ParsedUpdate> {
    let callback_id = text_field(callback, "id")?;
    let from = callback.get("from")?.as_object()?;
    let author_id = id_field(from.get("id"))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "unknown".into());
    let author_is_bot = from.get("is_bot").and_then(Value::as_bool).unwrap_or(false);
    let message = callback.get("message")?.as_object()?;
    let chat = message.get("chat")?.as_object()?;
    let chat_id = chat_id_value(chat.get("id"))?;
    let message_id = positive_id(message.get("message_id"))?;
    let is_direct = text_field(chat, "type").as_deref() == Some("private");
    let data = text_field(callback, "data").unwrap_or_default();
    let author_name = display_name(from);
    Some(ParsedUpdate {
        kind: TelegramKind::Callback,
        inbound: InboundMessage {
            platform: "telegram".into(),
            guild_id: None,
            channel_id: chat_id,
            parent_channel_id: None,
            author_id,
            author_name,
            text: data,
            attachments: Vec::new(),
            reply_to: Some(message_id.clone()),
            raw_id: message_id,
            is_direct,
        },
        dedupe_key: format!("callback:{callback_id}"),
        author_is_bot,
        mentions_bot: false,
        reply_to_bot: false,
    })
}

fn parse_attachments(message: &Map<String, Value>) -> Vec<InboundAttachment> {
    let mut attachments = Vec::new();
    if let Some(items) = message.get("photo").and_then(Value::as_array) {
        if let Some(photo) = items.iter().filter_map(Value::as_object).last() {
            push_attachment(&mut attachments, photo, "photo.jpg", Some("image/jpeg"));
        }
    }
    let single = [
        ("document", "document", None),
        ("audio", "audio.mp3", Some("audio/mpeg")),
        ("video", "video.mp4", Some("video/mp4")),
        ("voice", "voice.ogg", Some("audio/ogg")),
        ("video_note", "video-note.mp4", Some("video/mp4")),
        ("animation", "animation.mp4", Some("video/mp4")),
    ];
    for (key, fallback_name, fallback_mime) in single {
        if let Some(file) = message.get(key).and_then(Value::as_object) {
            push_attachment(&mut attachments, file, fallback_name, fallback_mime);
        }
    }
    if let Some(sticker) = message.get("sticker").and_then(Value::as_object) {
        let animated = sticker
            .get("is_animated")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let video = sticker
            .get("is_video")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let (name, mime) = if animated {
            ("sticker.tgs", "application/x-tgsticker")
        } else if video {
            ("sticker.webm", "video/webm")
        } else {
            ("sticker.webp", "image/webp")
        };
        push_attachment(&mut attachments, sticker, name, Some(mime));
    }
    attachments
}

fn push_attachment(
    out: &mut Vec<InboundAttachment>,
    file: &Map<String, Value>,
    fallback_name: &str,
    fallback_mime: Option<&str>,
) {
    if out.len() >= MAX_INBOUND_ATTACHMENTS {
        return;
    }
    let Some(file_id) = text_field(file, "file_id") else {
        return;
    };
    let unique = text_field(file, "file_unique_id").unwrap_or_else(|| file_id.clone());
    let filename = text_field(file, "file_name")
        .or_else(|| text_field(file, "title"))
        .unwrap_or_else(|| fallback_name.to_string());
    out.push(InboundAttachment {
        id: unique,
        filename,
        mime: text_field(file, "mime_type").or_else(|| fallback_mime.map(str::to_string)),
        url: format!("telegram://file/{file_id}"),
        size: file.get("file_size").and_then(Value::as_u64).unwrap_or(0),
    });
}

fn mentions_bot(message: &Map<String, Value>, text: &str, bot_user_id: &str) -> bool {
    let bot = bot_user_id.trim().trim_start_matches('@');
    if bot.is_empty() {
        return false;
    }
    for key in ["entities", "caption_entities"] {
        let Some(entities) = message.get(key).and_then(Value::as_array) else {
            continue;
        };
        for entity in entities {
            let Some(object) = entity.as_object() else {
                continue;
            };
            let offset = object.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
            let length = object.get("length").and_then(Value::as_u64).unwrap_or(0) as usize;
            match object.get("type").and_then(Value::as_str).unwrap_or("") {
                "mention" => {
                    if let Some(fragment) = utf16_slice(text, offset, length) {
                        if fragment.trim_start_matches('@').eq_ignore_ascii_case(bot) {
                            return true;
                        }
                    }
                }
                "text_mention" => {
                    if let Some(user) = object.get("user").and_then(Value::as_object) {
                        if user_matches_bot(user, bot) {
                            return true;
                        }
                    }
                }
                "bot_command" => {
                    if let Some(fragment) = utf16_slice(text, offset, length) {
                        if command_targets_bot(fragment, bot) {
                            return true;
                        }
                    }
                }
                _ => {}
            }
        }
    }
    text.split_whitespace().any(|token| {
        let token = token.trim_matches(|character: char| {
            !character.is_alphanumeric() && character != '_' && character != '@'
        });
        token.trim_start_matches('@').eq_ignore_ascii_case(bot)
    })
}

fn user_matches_bot(user: &Map<String, Value>, bot: &str) -> bool {
    if let Some(id) = id_field(user.get("id")) {
        if id == bot {
            return true;
        }
    }
    text_field(user, "username")
        .map(|username| username.eq_ignore_ascii_case(bot))
        .unwrap_or(false)
}

fn reply_from_is_bot(reply: &Map<String, Value>, bot_user_id: &str) -> bool {
    let bot = bot_user_id.trim().trim_start_matches('@');
    if bot.is_empty() {
        return false;
    }
    reply
        .get("from")
        .and_then(Value::as_object)
        .map(|from| user_matches_bot(from, bot))
        .unwrap_or(false)
}

fn command_targets_bot(fragment: &str, bot: &str) -> bool {
    let Some((_, target)) = fragment.trim().split_once('@') else {
        return false;
    };
    target.eq_ignore_ascii_case(bot)
}

/// Slice by Telegram's UTF-16 entity offsets.
fn utf16_slice(text: &str, offset: usize, length: usize) -> Option<&str> {
    let end_units = offset.checked_add(length)?;
    let mut start = None;
    let mut end = None;
    let mut units = 0usize;
    for (byte, character) in text.char_indices() {
        if units == offset {
            start = Some(byte);
        }
        units += character.len_utf16();
        if units == end_units {
            end = Some(byte + character.len_utf8());
            break;
        }
        if units > end_units {
            return None;
        }
    }
    if start.is_none() && units == offset {
        start = Some(text.len());
    }
    if end.is_none() && units == end_units {
        end = Some(text.len());
    }
    text.get(start?..end?)
}

fn display_name(from: &Map<String, Value>) -> String {
    if let Some(username) = text_field(from, "username") {
        return username;
    }
    let first = text_field(from, "first_name").unwrap_or_default();
    let last = text_field(from, "last_name").unwrap_or_default();
    let combined = format!("{first} {last}").trim().to_string();
    if !combined.is_empty() {
        return combined;
    }
    id_field(from.get("id")).unwrap_or_default()
}

fn turn_from_inbound(
    inbound: InboundMessage,
    text: String,
    command: Option<String>,
) -> TurnRequest {
    let session_key = format!("telegram:{}", inbound.channel_id);
    TurnRequest {
        platform: inbound.platform,
        source: "telegram".into(),
        session_key,
        guild_id: inbound.guild_id,
        channel_id: inbound.channel_id,
        parent_channel_id: inbound.parent_channel_id,
        author_id: inbound.author_id,
        author_name: inbound.author_name,
        text,
        attachments: inbound.attachments,
        reply_to: inbound.reply_to,
        raw_id: inbound.raw_id,
        command,
    }
}

fn strip_command_prefix<'a>(content: &'a str, prefix: &str) -> Option<&'a str> {
    let rest = content.strip_prefix(prefix)?;
    match rest.chars().next() {
        None => Some(rest),
        Some(character) if character.is_whitespace() => Some(rest),
        Some(_) => None,
    }
}

fn text_field(object: &Map<String, Value>, key: &str) -> Option<String> {
    object
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

fn id_value(value: &Value) -> Option<String> {
    match value {
        Value::String(value) if !value.trim().is_empty() => Some(value.trim().to_string()),
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn id_field(value: Option<&Value>) -> Option<String> {
    value.and_then(id_value)
}

fn positive_id(value: Option<&Value>) -> Option<String> {
    id_field(value).filter(|value| is_positive_id(value))
}

fn positive_id_value(value: &Value) -> Option<String> {
    id_value(value).filter(|value| is_positive_id(value))
}

fn chat_id_value(value: Option<&Value>) -> Option<String> {
    let value = match value? {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.trim().to_string(),
        _ => return None,
    };
    if is_telegram_chat_id(&value) {
        Some(value)
    } else {
        None
    }
}

fn is_telegram_chat_id(value: &str) -> bool {
    if let Some(rest) = value.strip_prefix('@') {
        return (4..=32).contains(&rest.len())
            && rest
                .chars()
                .all(|character| character.is_ascii_alphanumeric() || character == '_');
    }
    let digits = value.strip_prefix('-').unwrap_or(value);
    !digits.is_empty()
        && digits.len() <= MAX_CHAT_ID_CHARS
        && digits.chars().all(|character| character.is_ascii_digit())
}

fn is_positive_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_CHAT_ID_CHARS
        && value.chars().all(|character| character.is_ascii_digit())
        && value.chars().any(|character| character != '0')
}

fn chat_value(chat_id: &str) -> Value {
    match chat_id.parse::<i64>() {
        Ok(id) => json!(id),
        Err(_) => json!(chat_id),
    }
}

// ---------------------------------------------------------------------------
// HTTP
// ---------------------------------------------------------------------------

fn clamp_retry_after(seconds: f64, ceiling: Duration) -> Option<Duration> {
    if !seconds.is_finite() || seconds <= 0.0 {
        return Some(Duration::ZERO);
    }
    let ceiling = ceiling.as_secs_f64();
    if ceiling <= 0.0 {
        return Some(Duration::ZERO);
    }
    Some(Duration::from_secs_f64(seconds.min(ceiling)))
}

fn telegram_retry_after(value: &Value) -> Option<f64> {
    value
        .pointer("/parameters/retry_after")
        .and_then(json_seconds)
        .or_else(|| value.get("retry_after").and_then(json_seconds))
        .or_else(|| {
            value
                .get("description")
                .and_then(Value::as_str)
                .and_then(retry_after_from_text)
        })
}

fn retry_after_from_text(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();
    let index = lower.find("retry after ")?;
    lower[index + "retry after ".len()..]
        .split_whitespace()
        .next()?
        .trim_matches(|character: char| !character.is_ascii_digit() && character != '.')
        .parse::<f64>()
        .ok()
}

fn json_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn utf16_units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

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
    acks: std::collections::HashMap<String, DeliveryAck>,
    progress: std::collections::HashMap<String, DeliveryProgress>,
    progress_order: VecDeque<String>,
}

impl DeliveryLedger {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            completed_ids: BoundedLru::new(capacity),
            acks: std::collections::HashMap::new(),
            progress: std::collections::HashMap::new(),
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
