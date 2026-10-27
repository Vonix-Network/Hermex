//! Local HTTP server for one agent turn per request.
//!
//! Streaming is intentionally absent. Responses are a single JSON document.
//!
//! Module layout, in dependency order:
//!
//! * [`config`] — process-local settings read from the environment.
//! * [`guards`] — auth, rate limit, CORS. Deny by default.
//! * [`graph`] — the startup-rooted, read-only workspace index.
//! * [`harness_state`] — the read-only Harness² improvement library view.
//! * [`redact`] — the boundary that keeps credentials out of logs and payloads.
//! * [`sessions`] — transcripts, session metadata, tags, turn telemetry.
//! * [`approvals`] — the approval queue and its append-only audit log.
//! * [`diagnostics`] — build identity, feature flags, counters, event ring.
//! * [`console`] — typed DTOs for every panel.
//! * [`service`] — transport: routing, body limits, the turn lifecycle.

mod approvals;
mod auth;
mod config;
mod console;
mod diagnostics;
mod graph;
mod guards;
mod harness_state;
mod redact;
mod service;
mod sessions;

#[cfg(test)]
mod console_tests;
#[cfg(test)]
mod http_tests;

use std::fmt;

pub use config::ServerRuntimeConfig;
pub use guards::{AuthMode, CorsPolicy, GuardError, RateLimiter};
pub use service::{
    build_runner_from_env, doctor_report, health_response, run, run_chat, runtime_from_env, App,
    DoctorReport,
};

use thiserror::Error;
use zion_core::ZionError;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    Zion(#[from] ZionError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Startup(String),
}

/// One finished turn. Field names are the `/v1/chat` JSON contract.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ChatRun {
    pub reply: String,
    pub session_id: String,
    pub iterations: usize,
    pub tool_calls: usize,
    pub stop_reason: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
}

/// Chat failure whose display names the credential env var and not its value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatFailure {
    pub credential_env: String,
    pub message: String,
}

impl ChatFailure {
    pub(crate) fn new(credential_env: &str, message: impl fmt::Display) -> Self {
        Self {
            credential_env: credential_env.to_string(),
            message: message.to_string(),
        }
    }
}

impl fmt::Display for ChatFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "provider failed; credential env var is {} ({})",
            self.credential_env, self.message
        )
    }
}

impl std::error::Error for ChatFailure {}

#[cfg(test)]
mod failure_tests {
    use super::ChatFailure;

    #[test]
    fn chat_failure_names_the_env_var_and_not_a_value() {
        let failure =
            ChatFailure::new("ZION_API_KEY", "environment variable ZION_API_KEY is unset");
        let text = failure.to_string();
        assert!(text.contains("ZION_API_KEY"));
        assert!(!text.contains("secret-value"));
        assert!(!text.contains('='));
    }
}
