//! Slack platform adapter: Events API shaping, signing-secret verification,
//! mention/allowlist policy, outbound chunking, Block Kit tool output,
//! retries, dedupe, and thread ownership.
//!
//! Contract: [`crate::platforms`]. Inbound HTTP deliveries are verified with
//! the Slack signing secret over the raw body (`v0:{timestamp}:{body}`,
//! HMAC-SHA256) and a five-minute timestamp skew; [`SlackAdapter::handle_webhook`]
//! returns a 401-worthy [`SlackWebhookError`] on every failure. URL
//! verification is answered before authentication, as Slack requires.
//!
//! `sha2` exposes SHA-256 but not HMAC in this dependency set, so the HMAC
//! construction here is the RFC 2104 ipad/opad one over `sha2::Sha256`.
//!
//! Policy is fail-closed. An empty channel allowlist denies every message; a
//! direct message needs the explicit `allow_direct_messages` opt-in. A thread
//! reply is admitted without a mention only when the adapter itself delivered
//! the thread root (top-level reply) earlier in this process.
//!
//! `bot_user_id` for this adapter is the app's bot user id (`U...`), used to
//! recognize an `app_mention` event and an inline `<@U...>` mention.

use super::discord::chunk_message;
use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, InboundMessage, OutboundMessage,
    PlatformAdapter, TurnRequest,
};
use crate::config::SecretValue;
use crate::tls::HttpStream;
use rand::Rng;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashSet, VecDeque};
use std::fmt::{Display, Formatter};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// `chat.postMessage`'s text cap in characters.
pub const SLACK_MAX_MESSAGE_CHARS: usize = 4000;
/// A `section` block's practical text cap, leaving room for Slack's own
/// limits; a larger tool body stays in the plain text fallback.
pub const SLACK_MAX_BLOCK_TEXT_CHARS: usize = 2900;
/// Slack's recommended maximum age of a signed request.
pub const SLACK_MAX_SIGNATURE_SKEW_SECS: i64 = 300;
/// The Slack Web API base. Operators pass it through
/// [`AdapterConfig::with_api_base`](crate::platforms::AdapterConfig::with_api_base).
pub const SLACK_API_BASE: &str = "https://slack.com/api";

const MAX_INBOUND_ATTACHMENTS: usize = 10;
const MAX_RESPONSE_HEAD_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BODY_BYTES: usize = 256 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;
const MAX_REPLY_ATTEMPTS: usize = 16;
const MAX_COMMAND_NAME_CHARS: usize = 64;
const MAX_CHALLENGE_CHARS: usize = 256;
const MAX_SLACK_ID_CHARS: usize = 40;
const MAX_HEADER_TEXT_CHARS: usize = 150;

/// What a verified Slack delivery asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlackWebhookOutcome {
    /// `url_verification`: answer with this challenge, no other effect.
    Challenge(String),
    /// An admitted message: drive this turn.
    Turn(Box<TurnRequest>),
    /// A verified payload with no turn (duplicate, unauthorized channel,
    /// ambient message, bot author, or a non-message event).
    Ignore,
}

impl SlackWebhookOutcome {
    pub fn turn(&self) -> Option<&TurnRequest> {
        match self {
            Self::Turn(turn) => Some(turn),
            _ => None,
        }
    }
}

/// A refused HTTP delivery. `status()` is the HTTP status the webhook route
/// must answer with: 401 for any signature/timestamp failure, 400 for a body
/// that is not a Slack payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlackWebhookError {
    Unauthorized(&'static str),
    InvalidPayload(&'static str),
}

impl SlackWebhookError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Unauthorized(_) => 401,
            Self::InvalidPayload(_) => 400,
        }
    }
}

impl Display for SlackWebhookError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unauthorized(reason) => write!(formatter, "unauthorized: {reason}"),
            Self::InvalidPayload(reason) => write!(formatter, "invalid payload: {reason}"),
        }
    }
}

impl std::error::Error for SlackWebhookError {}

/// Why a signed request failed verification. Every variant is a 401 at the
/// HTTP boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlackSignatureError {
    MissingSecret,
    MalformedTimestamp,
    StaleTimestamp { skew_seconds: i64 },
    MalformedSignature,
    Mismatch,
}

impl SlackSignatureError {
    pub fn reason(&self) -> &'static str {
        match self {
            Self::MissingSecret => "signing secret is empty",
            Self::MalformedTimestamp => "X-Slack-Request-Timestamp is missing or not an integer",
            Self::StaleTimestamp { .. } => "X-Slack-Request-Timestamp is outside the allowed skew",
            Self::MalformedSignature => "X-Slack-Signature is not v0=<64 hex>",
            Self::Mismatch => "X-Slack-Signature does not match",
        }
    }
}

impl Display for SlackSignatureError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for SlackSignatureError {}

pub struct SlackAdapter {
    config: AdapterConfig,
    signing_secret: SecretValue,
    seen: BoundedLru,
    deliveries: DeliveryLedger,
    /// Thread roots (and threads the bot has replied into) as `channel:ts`.
    /// A thread reply is admitted without a mention only when its `thread_ts`
    /// is in here.
    bot_threads: BoundedLru,
}

impl SlackAdapter {
    pub fn new(config: AdapterConfig, signing_secret: impl Into<String>) -> Self {
        let capacity = config.dedupe_capacity.max(1);
        Self {
            config,
            signing_secret: SecretValue::new(signing_secret),
            seen: BoundedLru::new(capacity),
            deliveries: DeliveryLedger::new(capacity),
            bot_threads: BoundedLru::new(capacity),
        }
    }

    pub fn config(&self) -> &AdapterConfig {
        &self.config
    }

    /// Verify and handle one raw Events API HTTP delivery. The signature is
    /// checked over `body` exactly as received; a `url_verification` payload
    /// is answered first, without authentication.
    pub fn handle_webhook(
        &mut self,
        timestamp: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<SlackWebhookOutcome, SlackWebhookError> {
        let payload: Value = serde_json::from_slice(body)
            .map_err(|_| SlackWebhookError::InvalidPayload("body is not JSON"))?;
        if payload.get("type").and_then(Value::as_str) == Some("url_verification") {
            let challenge = payload
                .get("challenge")
                .and_then(Value::as_str)
                .filter(|challenge| {
                    !challenge.is_empty() && challenge.chars().count() <= MAX_CHALLENGE_CHARS
                })
                .ok_or(SlackWebhookError::InvalidPayload(
                    "url_verification carries no usable challenge",
                ))?;
            return Ok(SlackWebhookOutcome::Challenge(challenge.to_string()));
        }
        self.verify_webhook(timestamp, signature, body)?;
        Ok(match self.handle_inbound(&payload) {
            Some(turn) => SlackWebhookOutcome::Turn(Box::new(turn)),
            None => SlackWebhookOutcome::Ignore,
        })
    }

    /// Check the signing secret and timestamp skew without shaping the event.
    pub fn verify_webhook(
        &self,
        timestamp: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<(), SlackWebhookError> {
        let now = unix_now().ok_or(SlackWebhookError::Unauthorized(
            "system clock is before the epoch",
        ))?;
        verify_slack_signature(
            self.signing_secret.expose(),
            timestamp,
            signature,
            body,
            now,
        )
        .map_err(|error| SlackWebhookError::Unauthorized(error.reason()))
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

    fn trigger(&self, parsed: &ParsedEvent) -> Option<(String, Option<String>)> {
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
        if parsed.mentioned_bot {
            return Some((text, None));
        }
        if let Some(root) = parsed.thread_root.as_deref() {
            if self
                .bot_threads
                .contains(&thread_key(&parsed.inbound.channel_id, root))
            {
                return Some((text, None));
            }
        }
        if !self.config.trigger.require_mention {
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
        let mut blocks = None;
        if let Some(tool) = &outbound.tool_output {
            let title = truncate_chars(tool.title.trim(), MAX_HEADER_TEXT_CHARS);
            let body = tool.body.trim();
            let fits_blocks = self.config.embeds_for_tool_output
                && !title.is_empty()
                && !body.is_empty()
                && body.chars().count() <= SLACK_MAX_BLOCK_TEXT_CHARS;
            if fits_blocks {
                blocks = Some(json!([
                    {
                        "type": "header",
                        "text": { "type": "plain_text", "text": title },
                    },
                    {
                        "type": "section",
                        "text": { "type": "mrkdwn", "text": body },
                    }
                ]));
            }
            text.push_str("\n\n");
            if !title.is_empty() {
                text.push_str(&title);
                text.push('\n');
            }
            if blocks.is_some() {
                text.push_str(body);
            } else {
                text.push_str("```\n");
                text.push_str(&sanitize_fence(body));
                text.push_str("\n```");
            }
        }
        if text.trim().is_empty() {
            return Err(DeliveryError::InvalidMessage(
                "outbound message has no text or tool output".into(),
            ));
        }
        Ok((text, blocks))
    }

    fn send_chunk(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
        blocks: Option<&Value>,
    ) -> Result<String, DeliveryError> {
        let mut payload = Map::new();
        payload.insert("channel".into(), json!(channel));
        payload.insert("text".into(), json!(text));
        if let Some(thread_ts) = thread_ts {
            payload.insert("thread_ts".into(), json!(thread_ts));
        }
        if let Some(blocks) = blocks {
            payload.insert("blocks".into(), blocks.clone());
        }
        let body = serde_json::to_vec(&payload)
            .map_err(|error| DeliveryError::InvalidMessage(format!("encode payload: {error}")))?;

        let max_attempts = self.config.max_attempts.clamp(1, MAX_REPLY_ATTEMPTS);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            match self.post_json("chat.postMessage", &body) {
                Ok(reply) => {
                    let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
                    let ok = parsed
                        .as_ref()
                        .and_then(|value| value.get("ok"))
                        .and_then(Value::as_bool);
                    if (200..300).contains(&reply.status) && ok == Some(true) {
                        let ts = parsed
                            .as_ref()
                            .and_then(|value| value.get("ts"))
                            .and_then(id_value)
                            .unwrap_or_default();
                        return Ok(ts);
                    }
                    if reply.status == 429 {
                        if attempt >= max_attempts {
                            return Err(DeliveryError::RateLimited {
                                attempts: attempt,
                                body: self.summarize_error(&reply),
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
                                body: self.summarize(&reply.body),
                            });
                        }
                        std::thread::sleep(self.backoff(attempt));
                        continue;
                    }
                    return Err(DeliveryError::Permanent {
                        status: reply.status,
                        body: self.summarize_error(&reply),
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
        let seconds = reply
            .header("retry-after")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .or_else(|| {
                serde_json::from_slice::<Value>(&reply.body)
                    .ok()
                    .and_then(|value| {
                        value
                            .get("retry_after")
                            .and_then(json_seconds)
                            .or_else(|| value.pointer("/error/retry_after").and_then(json_seconds))
                    })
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

    fn summarize_error(&self, reply: &HttpReply) -> String {
        let parsed = serde_json::from_slice::<Value>(&reply.body).ok();
        if let Some(error) = parsed
            .as_ref()
            .and_then(|value| value.get("error"))
            .and_then(Value::as_str)
        {
            return truncate_chars(self.redact(error).trim(), MAX_ERROR_BODY_CHARS);
        }
        self.summarize(&reply.body)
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
        let mut redacted = text.to_string();
        let token = self.config.bot_token.expose();
        if !token.is_empty() {
            redacted = redacted.replace(token, "[REDACTED]");
        }
        let secret = self.signing_secret.expose();
        if !secret.is_empty() {
            redacted = redacted.replace(secret, "[REDACTED]");
        }
        redacted
    }

    fn post_json(&self, method: &str, body: &[u8]) -> Result<HttpReply, DeliveryError> {
        let endpoint = Endpoint::parse(&self.config.api_base)?;
        let path = format!("{}/{method}", endpoint.path_prefix);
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
            "POST {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {}\r\nContent-Type: application/json; charset=utf-8\r\nAccept: application/json\r\nContent-Length: {}\r\nUser-Agent: hermes-agent-rs/{}\r\nConnection: close\r\n\r\n",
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

impl PlatformAdapter for SlackAdapter {
    fn platform(&self) -> &'static str {
        "slack"
    }

    /// Shape an already-verified Events API payload. Webhook transport must
    /// call [`SlackAdapter::handle_webhook`] so the signature is checked.
    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let parsed = parse_event(message, &self.config.bot_user_id)?;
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
        Some(turn_from_inbound(parsed, text, command))
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        if !is_slack_channel_id(&outbound.channel_id) {
            return Err(DeliveryError::InvalidMessage(
                "channel id is not a Slack conversation id".into(),
            ));
        }
        if let Some(reply_to) = outbound.reply_to.as_deref() {
            if !is_slack_ts(reply_to) {
                return Err(DeliveryError::InvalidMessage(
                    "reply reference is not a Slack timestamp".into(),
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
        let (text, blocks) = self.compose(outbound)?;
        let chunks = chunk_message(&text, SLACK_MAX_MESSAGE_CHARS);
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
            let blocks = if index == 0 { blocks.as_ref() } else { None };
            let ts = self.send_chunk(
                &outbound.channel_id,
                &chunks[index],
                outbound.reply_to.as_deref(),
                blocks,
            )?;
            if let Some(root) = outbound.reply_to.as_deref() {
                // Replying into a thread marks it as one the bot participates
                // in, so a later unmentioned follow-up is a continuation.
                self.bot_threads
                    .insert(&thread_key(&outbound.channel_id, root));
            } else if !ts.is_empty() {
                self.bot_threads
                    .insert(&thread_key(&outbound.channel_id, &ts));
            }
            progress.message_ids.push(ts);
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
// Signature verification
// ---------------------------------------------------------------------------

/// The `X-Slack-Signature` value for `body`: `v0=<hex HMAC-SHA256>`.
pub fn slack_signature(signing_secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut base = Vec::with_capacity(timestamp.len() + body.len() + 4);
    base.extend_from_slice(b"v0:");
    base.extend_from_slice(timestamp.trim().as_bytes());
    base.push(b':');
    base.extend_from_slice(body);
    format!(
        "v0={}",
        to_hex(&hmac_sha256(signing_secret.as_bytes(), &base))
    )
}

/// Verify a Slack signature against an explicit `now` (Unix seconds), so the
/// stale-timestamp rule is testable without sleeping. Every failure is a 401
/// at the HTTP boundary.
pub fn verify_slack_signature(
    signing_secret: &str,
    timestamp: &str,
    signature: &str,
    body: &[u8],
    now: i64,
) -> Result<(), SlackSignatureError> {
    if signing_secret.is_empty() {
        return Err(SlackSignatureError::MissingSecret);
    }
    let timestamp = timestamp.trim();
    let sent_at = timestamp
        .parse::<i64>()
        .map_err(|_| SlackSignatureError::MalformedTimestamp)?;
    let skew = (now as i128 - sent_at as i128).abs();
    if skew > SLACK_MAX_SIGNATURE_SKEW_SECS as i128 {
        let skew_seconds = skew.min(i64::MAX as i128) as i64;
        return Err(SlackSignatureError::StaleTimestamp { skew_seconds });
    }
    let provided = signature
        .trim()
        .strip_prefix("v0=")
        .and_then(decode_hex)
        .filter(|bytes| bytes.len() == 32)
        .ok_or(SlackSignatureError::MalformedSignature)?;
    let mut base = Vec::with_capacity(timestamp.len() + body.len() + 4);
    base.extend_from_slice(b"v0:");
    base.extend_from_slice(timestamp.as_bytes());
    base.push(b':');
    base.extend_from_slice(body);
    let expected = hmac_sha256(signing_secret.as_bytes(), &base);
    if constant_time_eq(&expected, &provided) {
        Ok(())
    } else {
        Err(SlackSignatureError::Mismatch)
    }
}

/// RFC 2104 HMAC-SHA256 over `sha2::Sha256` (the crate has no HMAC type).
fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    const BLOCK: usize = 64;
    let mut key_block = [0u8; BLOCK];
    if key.len() > BLOCK {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut inner_pad = [0x36u8; BLOCK];
    let mut outer_pad = [0x5cu8; BLOCK];
    for ((inner, outer), key) in inner_pad
        .iter_mut()
        .zip(outer_pad.iter_mut())
        .zip(key_block.iter())
    {
        *inner ^= key;
        *outer ^= key;
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(message);
    let inner = inner.finalize();
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner);
    let digest = outer.finalize();
    let mut output = [0u8; 32];
    output.copy_from_slice(&digest);
    output
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in left.iter().zip(right.iter()) {
        difference |= left ^ right;
    }
    difference == 0
}

fn to_hex(bytes: &[u8]) -> String {
    let mut output = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        output.push(char::from_digit((byte >> 4) as u32, 16).unwrap_or('0'));
        output.push(char::from_digit((byte & 0x0f) as u32, 16).unwrap_or('0'));
    }
    output
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    if text.is_empty() || text.len() % 2 != 0 {
        return None;
    }
    let bytes = text.as_bytes();
    let mut output = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let high = (pair[0] as char).to_digit(16)?;
        let low = (pair[1] as char).to_digit(16)?;
        output.push((high * 16 + low) as u8);
    }
    Some(output)
}

fn unix_now() -> Option<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_secs()).ok())
}

// ---------------------------------------------------------------------------
// Inbound shaping
// ---------------------------------------------------------------------------

struct ParsedEvent {
    inbound: InboundMessage,
    dedupe_key: String,
    author_is_bot: bool,
    mentioned_bot: bool,
    thread_root: Option<String>,
}

fn parse_event(raw: &Value, bot_user_id: &str) -> Option<ParsedEvent> {
    let envelope = raw.as_object()?;
    if envelope.get("type").and_then(Value::as_str) != Some("event_callback") {
        return None;
    }
    let event = envelope.get("event")?.as_object()?;
    let event_type = event.get("type").and_then(Value::as_str)?;
    if event_type != "message" && event_type != "app_mention" {
        return None;
    }
    if let Some(subtype) = event.get("subtype").and_then(Value::as_str) {
        if subtype != "file_share" && subtype != "thread_broadcast" {
            return None;
        }
    }
    let channel_id = text_field(event, "channel")?;
    if !is_slack_channel_id(&channel_id) {
        return None;
    }
    let ts = text_field(event, "ts")?;
    if !is_slack_ts(&ts) {
        return None;
    }
    let user = text_field(event, "user");
    let bot_id = text_field(event, "bot_id");
    let author_id = user.clone().or_else(|| bot_id.clone())?;
    let author_is_bot = bot_id.is_some();
    let team_id = text_field(envelope, "team_id").or_else(|| text_field(event, "team"));
    let thread_ts = text_field(event, "thread_ts").filter(|value| is_slack_ts(value));
    let thread_root = thread_ts.filter(|value| value != &ts);
    let raw_text = text_field(event, "text").unwrap_or_default();
    let mentioned_bot =
        event_type == "app_mention" || contains_slack_mention(&raw_text, bot_user_id);
    let text = resolve_mentions(&raw_text, bot_user_id);
    let author_name = text_field(event, "username")
        .or_else(|| {
            event
                .get("user_profile")
                .and_then(Value::as_object)
                .and_then(|profile| {
                    text_field(profile, "display_name").or_else(|| text_field(profile, "real_name"))
                })
        })
        .unwrap_or_else(|| author_id.clone());
    let is_direct = channel_id.starts_with('D');
    let inbound = InboundMessage {
        platform: "slack".into(),
        guild_id: team_id,
        channel_id,
        parent_channel_id: None,
        author_id,
        author_name,
        text,
        attachments: parse_files(event),
        reply_to: thread_root.clone(),
        raw_id: ts.clone(),
        is_direct,
    };
    Some(ParsedEvent {
        dedupe_key: format!("{}:{}", inbound.channel_id, ts),
        inbound,
        author_is_bot,
        mentioned_bot,
        thread_root,
    })
}

fn parse_files(event: &Map<String, Value>) -> Vec<InboundAttachment> {
    let Some(items) = event.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut attachments = Vec::new();
    for item in items.iter().take(MAX_INBOUND_ATTACHMENTS) {
        let Some(file) = item.as_object() else {
            continue;
        };
        let url = text_field(file, "url_private")
            .or_else(|| text_field(file, "url_private_download"))
            .or_else(|| text_field(file, "permalink"))
            .unwrap_or_default();
        if url.is_empty() {
            continue;
        }
        let filename = text_field(file, "name")
            .or_else(|| text_field(file, "title"))
            .unwrap_or_else(|| "file".into());
        let id = text_field(file, "id")
            .or_else(|| text_field(file, "file_id"))
            .unwrap_or_else(|| url.clone());
        attachments.push(InboundAttachment {
            id,
            filename,
            mime: text_field(file, "mimetype"),
            url,
            size: file.get("size").and_then(Value::as_u64).unwrap_or(0),
        });
    }
    attachments
}

fn contains_slack_mention(text: &str, bot_user_id: &str) -> bool {
    if bot_user_id.is_empty() {
        return false;
    }
    text.contains(&format!("<@{bot_user_id}>")) || text.contains(&format!("<@{bot_user_id}|"))
}

/// Rewrite Slack's angle-bracket tokens into readable names. User mentions
/// keep an id when Slack supplies no label; channel mentions keep the name
/// when it is present, else `#channel:<id>`. Unknown angle-bracket content is
/// left verbatim.
pub fn resolve_mentions(text: &str, bot_user_id: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(position) = rest.find('<') {
        output.push_str(&rest[..position]);
        let tail = &rest[position..];
        if let Some((consumed, rendered)) = slack_angle_token(tail, bot_user_id) {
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

fn slack_angle_token(tail: &str, bot_user_id: &str) -> Option<(usize, String)> {
    let inner_start = tail.strip_prefix('<')?;
    let close = inner_start.find('>')?;
    let inner = &inner_start[..close];
    let consumed = close + 2;
    if let Some(rest) = inner.strip_prefix('@') {
        let (id, label) = rest.split_once('|').unwrap_or((rest, ""));
        if id.is_empty() {
            return None;
        }
        if !label.is_empty() {
            return Some((consumed, format!("@{label}")));
        }
        if !bot_user_id.is_empty() && id == bot_user_id {
            return Some((consumed, "@bot".into()));
        }
        return Some((consumed, format!("@user:{id}")));
    }
    if let Some(rest) = inner.strip_prefix('#') {
        let (id, label) = rest.split_once('|').unwrap_or((rest, ""));
        if id.is_empty() {
            return None;
        }
        if !label.is_empty() {
            return Some((consumed, format!("#{label}")));
        }
        return Some((consumed, format!("#channel:{id}")));
    }
    if let Some(rest) = inner.strip_prefix("!subteam^") {
        let (id, label) = rest.split_once('|').unwrap_or((rest, ""));
        if !label.is_empty() {
            return Some((consumed, label.to_string()));
        }
        if !id.is_empty() {
            return Some((consumed, format!("@subteam:{id}")));
        }
        return None;
    }
    match inner {
        "!channel" => Some((consumed, "@channel".into())),
        "!here" => Some((consumed, "@here".into())),
        "!everyone" => Some((consumed, "@everyone".into())),
        _ => None,
    }
}

fn turn_from_inbound(parsed: ParsedEvent, text: String, command: Option<String>) -> TurnRequest {
    let scope = parsed.inbound.guild_id.as_deref().unwrap_or("workspace");
    let mut session_key = format!("slack:{scope}:{}", parsed.inbound.channel_id);
    if let Some(root) = parsed.thread_root.as_deref() {
        session_key.push(':');
        session_key.push_str(root);
    }
    TurnRequest {
        platform: parsed.inbound.platform,
        source: "slack".into(),
        session_key,
        guild_id: parsed.inbound.guild_id,
        channel_id: parsed.inbound.channel_id,
        parent_channel_id: parsed.inbound.parent_channel_id,
        author_id: parsed.inbound.author_id,
        author_name: parsed.inbound.author_name,
        text,
        attachments: parsed.inbound.attachments,
        reply_to: parsed.inbound.reply_to,
        raw_id: parsed.inbound.raw_id,
        command,
    }
}

fn thread_key(channel: &str, root: &str) -> String {
    format!("{channel}:{root}")
}

// ---------------------------------------------------------------------------
// Values
// ---------------------------------------------------------------------------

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

fn json_seconds(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn is_slack_channel_id(value: &str) -> bool {
    let mut characters = value.chars();
    matches!(characters.next(), Some('C' | 'G' | 'D'))
        && (9..=MAX_SLACK_ID_CHARS).contains(&value.len())
        && characters.all(|character| character.is_ascii_uppercase() || character.is_ascii_digit())
}

fn is_slack_ts(value: &str) -> bool {
    if value.len() > 32 {
        return false;
    }
    let Some((seconds, fraction)) = value.split_once('.') else {
        return false;
    };
    !seconds.is_empty()
        && seconds.chars().all(|character| character.is_ascii_digit())
        && !fraction.is_empty()
        && fraction.chars().all(|character| character.is_ascii_digit())
}

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn sanitize_fence(text: &str) -> String {
    text.replace("```", "``\u{200b}`")
}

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

    fn contains(&self, id: &str) -> bool {
        self.members.contains(id)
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
