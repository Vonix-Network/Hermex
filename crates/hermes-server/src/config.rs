//! Process-local server settings.
//!
//! These values are not part of [`hermes_config::HermesConfig`]. That type is
//! owned by another crate. Nothing in this module reads the credential value
//! named by `api_key_env`.

use std::path::PathBuf;

pub const DEFAULT_BASE_URL: &str = "http://127.0.0.1:11434/v1";
pub const DEFAULT_API_KEY_ENV: &str = "HERMES_API_KEY";
/// Same fallback as [`hermes_provider::ProviderConfig::default`].
pub const DEFAULT_MODEL: &str = "local";

/// Provider route and workspace for one process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRuntimeConfig {
    pub base_url: String,
    /// Environment variable that holds the credential. Never the value.
    pub api_key_env: String,
    pub model: String,
    pub workspace: PathBuf,
}

impl ServerRuntimeConfig {
    /// Read `HERMES_BASE_URL`, `HERMES_API_KEY_ENV`, `HERMES_MODEL`, and
    /// `HERMES_WORKSPACE`. Empty values fall back to the defaults above.
    /// `HERMES_WORKSPACE` falls back to the current directory.
    pub fn from_env() -> Self {
        Self::from_values(
            std::env::var("HERMES_BASE_URL").ok(),
            std::env::var("HERMES_API_KEY_ENV").ok(),
            std::env::var("HERMES_MODEL").ok(),
            std::env::var("HERMES_WORKSPACE").ok(),
            std::env::current_dir().ok(),
        )
    }

    pub(crate) fn from_values(
        base_url: Option<String>,
        api_key_env: Option<String>,
        model: Option<String>,
        workspace: Option<String>,
        current_dir: Option<PathBuf>,
    ) -> Self {
        let workspace = match non_empty(workspace) {
            Some(value) => PathBuf::from(value),
            None => current_dir.unwrap_or_else(|| PathBuf::from(".")),
        };
        Self {
            base_url: non_empty(base_url).unwrap_or_else(|| DEFAULT_BASE_URL.to_string()),
            api_key_env: non_empty(api_key_env).unwrap_or_else(|| DEFAULT_API_KEY_ENV.to_string()),
            model: non_empty(model).unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            workspace,
        }
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_local_provider_contract() {
        let config = ServerRuntimeConfig::from_values(None, None, None, None, None);
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.api_key_env, DEFAULT_API_KEY_ENV);
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.workspace, PathBuf::from("."));
    }

    #[test]
    fn blank_values_fall_back_and_workspace_can_be_set() {
        let config = ServerRuntimeConfig::from_values(
            Some("  ".into()),
            Some("  MY_KEY  ".into()),
            Some(String::new()),
            Some("  C:/workspace  ".into()),
            Some(PathBuf::from("ignored")),
        );
        assert_eq!(config.base_url, DEFAULT_BASE_URL);
        assert_eq!(config.api_key_env, "MY_KEY");
        assert_eq!(config.model, DEFAULT_MODEL);
        assert_eq!(config.workspace, PathBuf::from("C:/workspace"));
    }
}
