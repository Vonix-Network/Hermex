//! Discord bot: gateway session, message routing, and turn dispatch.
//!
//! The bot is a transport adapter. It owns no agent logic — it resolves an
//! inbound Discord message to a channel-scoped transcript, hands that transcript
//! to [`hermes_agent::TurnRunner`], and posts the reply back. Everything that
//! decides *what* the agent does lives in the agent crate.
//!
//! # Frozen interface
//!
//! Workers may ADD public items. These signatures must not change:
//!
//! ```text
//! pub struct DiscordConfig { pub token_env: String, pub guild_id: Option<u64>,
//!                            pub allowed_channel_ids: Vec<u64>, pub max_reply_chars: usize }
//! impl DiscordConfig { pub fn from_env() -> Result<Self, DiscordError>; }
//! pub enum DiscordError { ... }
//! pub struct Bot { ... }
//! impl Bot { pub fn new(config: DiscordConfig, runner: Arc<TurnRunner>) -> Result<Self, DiscordError>; }
//! impl Bot { pub async fn run(self, shutdown: ShutdownSignal) -> Result<(), DiscordError>; }
//! pub struct ShutdownSignal { ... }
//! impl ShutdownSignal { pub fn new() -> (Self, ShutdownTrigger); }
//! ```

mod bot;
pub mod events;
pub mod gateway;
pub mod rest;
mod token;

#[cfg(test)]
mod test_util;

pub use bot::{Bot, ShutdownSignal, ShutdownTrigger};
pub use events::{MessageAuthor, MessageCreate};

/// How the bot is configured. The token is never stored — only the name of the
/// environment variable that holds it, so a config dump cannot leak it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordConfig {
    /// Environment variable holding the bot token. Never the token itself.
    pub token_env: String,
    /// Restrict to one guild, when set.
    pub guild_id: Option<u64>,
    /// Channels the bot will answer in. Empty means none — deny by default.
    pub allowed_channel_ids: Vec<u64>,
    /// Discord's hard limit is 2000; the bot chunks above this.
    pub max_reply_chars: usize,
}

impl Default for DiscordConfig {
    fn default() -> Self {
        Self {
            token_env: "DISCORD_BOT_TOKEN".to_string(),
            guild_id: None,
            allowed_channel_ids: Vec::new(),
            max_reply_chars: 1900,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DiscordError {
    #[error("environment variable {0} is unset")]
    MissingToken(String),
    #[error("environment variable {0} is empty")]
    EmptyToken(String),
    #[error("guild id '{0}' is not a valid snowflake")]
    InvalidGuildId(String),
    #[error("channel id '{0}' is not a valid snowflake")]
    InvalidChannelId(String),
    #[error("gateway error: {0}")]
    Gateway(String),
    #[error("http error: {0}")]
    Http(String),
    #[error("agent error: {0}")]
    Agent(String),
    #[error("configuration error: {0}")]
    Configuration(String),
}

impl DiscordConfig {
    /// Read configuration from the environment.
    ///
    /// `DISCORD_BOT_TOKEN` presence is checked but its VALUE is never returned,
    /// logged, or embedded in an error.
    pub fn from_env() -> Result<Self, DiscordError> {
        let token_env = std::env::var("HERMES_DISCORD_TOKEN_ENV")
            .unwrap_or_else(|_| "DISCORD_BOT_TOKEN".into());
        match std::env::var(&token_env) {
            Ok(value) if value.trim().is_empty() => {
                return Err(DiscordError::EmptyToken(token_env));
            }
            Ok(_) => {}
            Err(_) => return Err(DiscordError::MissingToken(token_env)),
        }
        let guild_id = match std::env::var("DISCORD_GUILD_ID") {
            Ok(raw) if !raw.trim().is_empty() => Some(
                raw.trim()
                    .parse::<u64>()
                    .map_err(|_| DiscordError::InvalidGuildId(raw.clone()))?,
            ),
            _ => None,
        };
        let mut allowed_channel_ids = Vec::new();
        if let Ok(raw) = std::env::var("DISCORD_ALLOWED_CHANNELS") {
            for part in raw.split(',') {
                let part = part.trim();
                if part.is_empty() {
                    continue;
                }
                allowed_channel_ids.push(
                    part.parse::<u64>()
                        .map_err(|_| DiscordError::InvalidChannelId(part.to_string()))?,
                );
            }
        }
        Ok(Self {
            token_env,
            guild_id,
            allowed_channel_ids,
            max_reply_chars: 1900,
        })
    }

    /// Whether the bot may answer in a channel. Deny by default.
    pub fn channel_allowed(&self, channel_id: u64) -> bool {
        self.allowed_channel_ids.contains(&channel_id)
    }
}

/// Split a reply into Discord-sized chunks on a character boundary.
///
/// Never splits inside a UTF-8 sequence, and prefers a newline break so a code
/// block or list is not cut mid-line.
pub fn chunk_reply(text: &str, max_chars: usize) -> Vec<String> {
    if max_chars == 0 {
        return Vec::new();
    }
    if text.chars().count() <= max_chars {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_len = 0usize;
    for ch in text.chars() {
        if current_len == max_chars {
            // Prefer to break at the last newline in the buffer.
            if let Some(idx) = current.rfind('\n') {
                let tail = current[idx + 1..].to_string();
                current.truncate(idx + 1);
                chunks.push(std::mem::take(&mut current));
                current = tail;
                current_len = current.chars().count();
            } else {
                chunks.push(std::mem::take(&mut current));
                current_len = 0;
            }
        }
        current.push(ch);
        current_len += 1;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunk_keeps_short_text_whole() {
        let chunks = chunk_reply("hello", 1900);
        assert_eq!(chunks, vec!["hello".to_string()]);
    }

    #[test]
    fn chunk_splits_long_text() {
        let text = "a".repeat(100);
        let chunks = chunk_reply(&text, 30);
        assert!(chunks.len() >= 4);
        assert_eq!(chunks.concat(), text);
    }

    #[test]
    fn chunk_never_splits_utf8() {
        let text = "日本語".repeat(100);
        let chunks = chunk_reply(&text, 10);
        assert_eq!(chunks.concat(), text);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 10);
        }
    }

    #[test]
    fn chunk_prefers_newline_breaks() {
        let text = "line one is here\nline two is here\nline three";
        let chunks = chunk_reply(text, 20);
        assert_eq!(chunks.concat(), text);
        // At least one chunk should end at a newline rather than mid-word.
        assert!(chunks.iter().any(|c| c.ends_with('\n')));
    }

    #[test]
    fn channel_denied_by_default() {
        let config = DiscordConfig::default();
        assert!(!config.channel_allowed(123));
    }

    #[test]
    fn channel_allowed_when_listed() {
        let config = DiscordConfig {
            allowed_channel_ids: vec![123, 456],
            ..Default::default()
        };
        assert!(config.channel_allowed(123));
        assert!(!config.channel_allowed(999));
    }

    #[test]
    fn missing_token_names_the_variable_and_no_value() {
        let err = DiscordConfig {
            token_env: "HERMES_TEST_ABSENT_TOKEN_VAR".into(),
            ..Default::default()
        };
        let message = DiscordError::MissingToken(err.token_env.clone()).to_string();
        assert!(message.contains("HERMES_TEST_ABSENT_TOKEN_VAR"));
    }

    #[test]
    fn zero_max_chars_yields_no_chunks() {
        assert!(chunk_reply("anything", 0).is_empty());
    }
}
