//! Platform adapter contracts. See PORT-CHECKLIST.md L9-06/L9-07.
//!
//! A platform adapter turns one native event into a normalized [`TurnRequest`]
//! for the gateway, and turns one [`OutboundMessage`] into native deliveries.
//! The contract is deliberately transport-free: the gateway never learns a
//! Discord payload shape and the adapter never reaches into gateway state.
//!
//! Honest host boundary: [`discord::DiscordAdapter::deliver`] sends `https://`
//! through the crate's rustls client so the bot token never crosses a
//! plaintext link, and speaks plain HTTP only to loopback for scripted local
//! servers. The adapter is still not a Gateway websocket client.

pub mod discord;
pub mod matrix;
pub mod signal;
pub mod slack;
pub mod telegram;
pub mod webhook;
pub mod whatsapp;

use crate::config::SecretValue;
use serde_json::Value;
use std::fmt::{Display, Formatter};
use std::time::Duration;

/// Trigger policy shared by platform adapters: when does a channel message
/// wake the agent?
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerPolicy {
    /// A channel message must mention the bot unless a prefix command or the
    /// direct-message path applies. Defaults on: an unmentioned channel message
    /// is ambient conversation, not a turn.
    pub require_mention: bool,
    /// Optional literal command prefix (`!hermes`). A message starting with it
    /// is admitted without a mention and has the prefix stripped.
    pub command_prefix: Option<String>,
    /// Direct messages have no guild to allowlist and no channel id an operator
    /// can know in advance, so they need an explicit opt-in. Default off.
    pub allow_direct_messages: bool,
}

impl Default for TriggerPolicy {
    fn default() -> Self {
        Self {
            require_mention: true,
            command_prefix: None,
            allow_direct_messages: false,
        }
    }
}

/// Adapter configuration. The bot token is a [`SecretValue`]: `Debug` prints
/// `[REDACTED]`, and the only plaintext access is `expose()` at the HTTP
/// header boundary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AdapterConfig {
    pub bot_token: SecretValue,
    /// The adapter's own user id, used to recognize mentions and its own
    /// echo. Empty means mentions cannot be recognized (fail closed).
    pub bot_user_id: String,
    /// API base including the version segment, e.g.
    /// `https://discord.com/api/v10`. Plain HTTP is restricted to loopback.
    pub api_base: String,
    /// Guild allowlist. Empty denies every guild message; `*` is an explicit
    /// wildcard. An empty list is never interpreted as "allow all".
    pub allowed_guilds: Vec<String>,
    /// Channel allowlist (thread ids are channel ids). Empty denies every
    /// message; `*` is an explicit wildcard.
    pub allowed_channels: Vec<String>,
    pub trigger: TriggerPolicy,
    /// Slash commands the adapter accepts. Empty refuses every slash command;
    /// it never means "accept anything".
    pub known_commands: Vec<String>,
    /// Render tool output as a Discord embed. Off by default: tool output
    /// stays readable text unless the operator opts in.
    pub embeds_for_tool_output: bool,
    /// Bound on the inbound-id and delivery dedupe LRUs.
    pub dedupe_capacity: usize,
    /// Attempts per outbound chunk, including the first.
    pub max_attempts: usize,
    /// Base delay for `5xx`/transport backoff.
    pub retry_base: Duration,
    /// Cap on one exponential backoff delay.
    pub retry_max: Duration,
    /// Cap on a server-requested `429 retry_after`, so a hostile or broken
    /// server cannot park a delivery thread.
    pub retry_after_ceiling: Duration,
    pub http_timeout: Duration,
    /// Discord Gateway intents this adapter needs. Defaults to
    /// [`discord::REQUIRED_INTENTS`].
    pub intents: u64,
}

impl AdapterConfig {
    pub fn new(bot_token: impl Into<String>) -> Self {
        Self {
            bot_token: SecretValue::new(bot_token),
            bot_user_id: String::new(),
            api_base: "https://discord.com/api/v10".into(),
            allowed_guilds: Vec::new(),
            allowed_channels: Vec::new(),
            trigger: TriggerPolicy::default(),
            known_commands: Vec::new(),
            embeds_for_tool_output: false,
            dedupe_capacity: 1024,
            max_attempts: 5,
            retry_base: Duration::from_millis(250),
            retry_max: Duration::from_secs(8),
            retry_after_ceiling: Duration::from_secs(30),
            http_timeout: Duration::from_secs(10),
            intents: discord::REQUIRED_INTENTS,
        }
    }

    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    pub fn with_bot_user(mut self, bot_user_id: impl Into<String>) -> Self {
        self.bot_user_id = bot_user_id.into();
        self
    }

    pub fn with_allowlists(mut self, guilds: &[&str], channels: &[&str]) -> Self {
        self.allowed_guilds = guilds.iter().map(|value| (*value).to_string()).collect();
        self.allowed_channels = channels.iter().map(|value| (*value).to_string()).collect();
        self
    }

    pub fn with_trigger(mut self, trigger: TriggerPolicy) -> Self {
        self.trigger = trigger;
        self
    }

    pub fn with_known_commands(mut self, commands: &[&str]) -> Self {
        self.known_commands = commands.iter().map(|value| (*value).to_string()).collect();
        self
    }

    pub fn with_tool_embeds(mut self, enabled: bool) -> Self {
        self.embeds_for_tool_output = enabled;
        self
    }

    pub fn with_dedupe_capacity(mut self, capacity: usize) -> Self {
        self.dedupe_capacity = capacity;
        self
    }

    pub fn with_retry(
        mut self,
        max_attempts: usize,
        base: Duration,
        max: Duration,
        retry_after_ceiling: Duration,
    ) -> Self {
        self.max_attempts = max_attempts;
        self.retry_base = base;
        self.retry_max = max;
        self.retry_after_ceiling = retry_after_ceiling;
        self
    }
}

/// One inbound attachment, normalized from the platform payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundAttachment {
    pub id: String,
    pub filename: String,
    pub mime: Option<String>,
    pub url: String,
    pub size: u64,
}

/// A native message shaped into the fields the runtime needs. Mentions are
/// resolved to readable `@name` / `@role:<id>` / `#channel:<id>` tokens.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundMessage {
    pub platform: String,
    pub guild_id: Option<String>,
    pub channel_id: String,
    /// Parent channel for a thread message, when the payload carries it. The
    /// channel allowlist accepts either id.
    pub parent_channel_id: Option<String>,
    pub author_id: String,
    pub author_name: String,
    pub text: String,
    pub attachments: Vec<InboundAttachment>,
    pub reply_to: Option<String>,
    pub raw_id: String,
    pub is_direct: bool,
}

/// The gateway turn a platform asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TurnRequest {
    pub platform: String,
    /// Gateway `SessionCreateParams.source` value.
    pub source: String,
    /// Stable conversation key: one session per guild channel or DM channel.
    pub session_key: String,
    pub guild_id: Option<String>,
    pub channel_id: String,
    pub parent_channel_id: Option<String>,
    pub author_id: String,
    pub author_name: String,
    pub text: String,
    pub attachments: Vec<InboundAttachment>,
    pub reply_to: Option<String>,
    pub raw_id: String,
    /// Command name when the message was addressed as `prefix command` or a
    /// slash interaction; `text` carries the command text.
    pub command: Option<String>,
}

impl TurnRequest {
    pub fn from_inbound(inbound: InboundMessage, text: String, command: Option<String>) -> Self {
        let scope = inbound.guild_id.as_deref().unwrap_or("dm");
        let session_key = format!("discord:{scope}:{}", inbound.channel_id);
        Self {
            platform: inbound.platform,
            source: "discord".into(),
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
}

/// Structured tool output carried beside a reply. Whether it becomes an embed
/// or readable text is the adapter's configuration decision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolOutput {
    pub title: String,
    pub body: String,
}

/// One thing to deliver. `delivery_id` opts into exactly-once bookkeeping: a
/// repeated call with the same id returns the earlier ack without a second
/// HTTP send, and a chunked delivery resumes after the last chunk that landed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundMessage {
    pub channel_id: String,
    pub text: String,
    pub reply_to: Option<String>,
    pub tool_output: Option<ToolOutput>,
    pub delivery_id: Option<String>,
}

impl OutboundMessage {
    pub fn new(channel_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            channel_id: channel_id.into(),
            text: text.into(),
            reply_to: None,
            tool_output: None,
            delivery_id: None,
        }
    }

    pub fn with_reply_to(mut self, reply_to: impl Into<String>) -> Self {
        self.reply_to = Some(reply_to.into());
        self
    }

    pub fn with_tool_output(mut self, title: impl Into<String>, body: impl Into<String>) -> Self {
        self.tool_output = Some(ToolOutput {
            title: title.into(),
            body: body.into(),
        });
        self
    }

    pub fn with_delivery_id(mut self, delivery_id: impl Into<String>) -> Self {
        self.delivery_id = Some(delivery_id.into());
        self
    }
}

/// Proof of delivery: one native message id per delivered chunk.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveryAck {
    pub message_ids: Vec<String>,
    pub chunks: usize,
}

/// A delivery refusal. Bodies are already summarized and token-redacted, so
/// `Display` is safe to log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeliveryError {
    InvalidMessage(String),
    UnsupportedTransport(String),
    /// 401/403 and every other permanent 4xx (429 handled separately).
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

impl Display for DeliveryError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidMessage(message) => write!(formatter, "invalid message: {message}"),
            Self::UnsupportedTransport(message) => {
                write!(formatter, "unsupported transport: {message}")
            }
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

impl std::error::Error for DeliveryError {}

/// The contract both sides of a platform lane implement.
pub trait PlatformAdapter {
    fn platform(&self) -> &'static str;

    /// Shape, authorize, and dedupe one native message. `None` covers every
    /// refusal — unauthorized guild/channel, unmentioned ambient message, bot
    /// author, duplicate id, or malformed payload.
    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest>;

    /// Deliver one reply, applying chunking, retries, and delivery dedupe.
    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError>;
}
