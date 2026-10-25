//! Read the bot token at the call site. Never store it on a struct.

use crate::DiscordError;

/// Value of the environment variable named by `token_env`.
///
/// The returned string is the secret. Callers must drop it after building a
/// header or gateway frame, and must not place it in a struct field, log, or
/// error.
pub(crate) fn read_token(token_env: &str) -> Result<String, DiscordError> {
    if token_env.trim().is_empty() {
        return Err(DiscordError::Configuration(
            "token_env must name an environment variable".into(),
        ));
    }
    match std::env::var(token_env) {
        Ok(value) if value.trim().is_empty() => {
            Err(DiscordError::EmptyToken(token_env.to_string()))
        }
        Ok(value) => Ok(value),
        Err(_) => Err(DiscordError::MissingToken(token_env.to_string())),
    }
}

/// Remove a secret from a message that a dependency might have echoed back.
pub(crate) fn redact(message: &str, secret: &str) -> String {
    if secret.is_empty() {
        return message.to_string();
    }
    message.replace(secret, "<redacted>")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_replaces_the_secret() {
        let message = redact("failed for super-secret-token", "super-secret-token");
        assert_eq!(message, "failed for <redacted>");
        assert!(!message.contains("super-secret-token"));
    }

    #[test]
    fn missing_token_error_names_the_variable_only() {
        let error = read_token("HERMES_DISCORD_TOKEN_DOES_NOT_EXIST_W1").unwrap_err();
        let message = error.to_string();
        assert!(message.contains("HERMES_DISCORD_TOKEN_DOES_NOT_EXIST_W1"));
        assert!(!message.contains("super-secret"));
    }
}
