//! Typed Discord gateway events this transport understands.

use serde_json::Value;

use crate::DiscordError;

/// Author of a gateway message. `bot` is false when Discord omits the field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageAuthor {
    pub id: u64,
    pub username: String,
    /// True for bot accounts, including this process.
    pub bot: bool,
}

/// `MESSAGE_CREATE` dispatch payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MessageCreate {
    pub id: u64,
    pub channel_id: u64,
    pub guild_id: Option<u64>,
    pub author: MessageAuthor,
    pub content: String,
    pub timestamp: String,
}

pub(crate) fn parse_message_create(data: &Value) -> Result<MessageCreate, DiscordError> {
    let author = data
        .get("author")
        .ok_or_else(|| DiscordError::Gateway("MESSAGE_CREATE missing author".to_string()))?;
    let content = match data.get("content") {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => String::new(),
        _ => {
            return Err(DiscordError::Gateway(
                "MESSAGE_CREATE content is not a string".to_string(),
            ))
        }
    };
    let timestamp = data
        .get("timestamp")
        .and_then(Value::as_str)
        .ok_or_else(|| DiscordError::Gateway("MESSAGE_CREATE missing timestamp".to_string()))?
        .to_string();
    Ok(MessageCreate {
        id: snowflake(data.get("id"), "message id")?,
        channel_id: snowflake(data.get("channel_id"), "channel_id")?,
        guild_id: optional_snowflake(data.get("guild_id"), "guild_id")?,
        author: MessageAuthor {
            id: snowflake(author.get("id"), "author.id")?,
            username: author
                .get("username")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            bot: author.get("bot").and_then(Value::as_bool).unwrap_or(false),
        },
        content,
        timestamp,
    })
}

pub(crate) fn snowflake(value: Option<&Value>, field: &str) -> Result<u64, DiscordError> {
    let Some(value) = value else {
        return Err(DiscordError::Gateway(format!("missing {field}")));
    };
    match value {
        Value::String(raw) => raw
            .parse::<u64>()
            .map_err(|_| DiscordError::Gateway(format!("invalid {field}"))),
        Value::Number(number) => number
            .as_u64()
            .ok_or_else(|| DiscordError::Gateway(format!("invalid {field}"))),
        _ => Err(DiscordError::Gateway(format!("invalid {field}"))),
    }
}

fn optional_snowflake(value: Option<&Value>, field: &str) -> Result<Option<u64>, DiscordError> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(_) => snowflake(value, field).map(Some),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_message_create_snowflakes_and_defaults_bot_to_false() {
        let payload = json!({
            "id": "101",
            "channel_id": "202",
            "guild_id": "303",
            "author": {"id": "5", "username": "ada"},
            "content": "hello",
            "timestamp": "2026-01-01T00:00:00+00:00"
        });
        let message = parse_message_create(&payload).unwrap();
        assert_eq!(message.id, 101);
        assert_eq!(message.channel_id, 202);
        assert_eq!(message.guild_id, Some(303));
        assert!(!message.author.bot);
        assert_eq!(message.author.username, "ada");
        assert_eq!(message.content, "hello");
    }

    #[test]
    fn parses_bot_flag_and_missing_guild() {
        let payload = json!({
            "id": 9,
            "channel_id": "8",
            "author": {"id": "7", "username": "bot", "bot": true},
            "content": "",
            "timestamp": "t"
        });
        let message = parse_message_create(&payload).unwrap();
        assert!(message.author.bot);
        assert_eq!(message.guild_id, None);
        assert!(message.content.is_empty());
    }
}
