pub mod profile_scope;
pub mod session_store;

use hermes_core::HermesError;
use serde::{Deserialize, Serialize};
use std::{
    env, fs,
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HermesConfig {
    #[serde(default = "default_home")]
    pub home: PathBuf,
    #[serde(default = "default_profile")]
    pub profile: String,
    #[serde(default = "default_bind")]
    pub bind: String,
    #[serde(default)]
    pub gateway_enabled: bool,
    #[serde(default)]
    pub cron_enabled: bool,
    #[serde(default)]
    pub model: Option<String>,
}

fn default_home() -> PathBuf {
    env::var_os("HERMES_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("~/.hermes"))
}

fn default_profile() -> String {
    "default".into()
}
fn default_bind() -> String {
    "127.0.0.1:8787".into()
}

impl Default for HermesConfig {
    fn default() -> Self {
        Self {
            home: default_home(),
            profile: default_profile(),
            bind: default_bind(),
            gateway_enabled: false,
            cron_enabled: false,
            model: None,
        }
    }
}

impl HermesConfig {
    pub fn load(path: Option<&Path>) -> Result<Self, HermesError> {
        let mut config = if let Some(path) = path.filter(|p| p.exists()) {
            let raw = fs::read_to_string(path)
                .map_err(|e| HermesError::Configuration(format!("{}: {e}", path.display())))?;
            serde_yaml::from_str(&raw)
                .map_err(|e| HermesError::Configuration(format!("{}: {e}", path.display())))?
        } else {
            Self::default()
        };

        if let Some(value) = env::var_os("HERMES_HOME") {
            config.home = PathBuf::from(value);
        }
        if let Ok(value) = env::var("HERMES_PROFILE") {
            if !value.trim().is_empty() {
                config.profile = value;
            }
        }
        if let Ok(value) = env::var("HERMES_BIND") {
            if !value.trim().is_empty() {
                config.bind = value;
            }
        }
        if let Ok(value) = env::var("HERMES_MODEL") {
            if !value.trim().is_empty() {
                config.model = Some(value);
            }
        }
        config.validate()?;
        Ok(config)
    }

    pub fn bind_addr(&self) -> Result<SocketAddr, HermesError> {
        self.bind.parse().map_err(|e| {
            HermesError::Configuration(format!("invalid bind address '{}': {e}", self.bind))
        })
    }

    pub fn validate(&self) -> Result<(), HermesError> {
        self.bind_addr()?;
        if self.profile.trim().is_empty() {
            return Err(HermesError::Configuration(
                "profile must not be empty".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_local_only() {
        let cfg = HermesConfig::default();
        assert_eq!(cfg.bind, "127.0.0.1:8787");
        assert!(!cfg.gateway_enabled);
        assert!(!cfg.cron_enabled);
    }

    #[test]
    fn rejects_invalid_bind() {
        let cfg = HermesConfig {
            bind: "not-an-address".into(),
            ..Default::default()
        };
        assert!(cfg.validate().is_err());
    }
}
