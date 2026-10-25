//! Real provider transport for the Rust port.
//!
//! This crate owns the only place in the port that speaks HTTP to a model
//! provider. The rest of the workspace depends on the [`ChatProvider`] trait,
//! so the agent loop stays testable without network access.
//! [`OpenAiCompatProvider`] is the HTTP implementation of that trait.

mod openai_compat;

use async_trait::async_trait;
use hermes_transport::provider_wire::{ProviderRequest, ProviderResponse, WireError};
use std::time::Duration;
use thiserror::Error;

pub use openai_compat::OpenAiCompatProvider;

/// Failure modes for a provider call. Distinct from a tool error.
#[derive(Debug, Error)]
pub enum ProviderCallError {
    #[error("provider transport error: {0}")]
    Transport(String),
    #[error("provider returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("provider payload could not be decoded: {0}")]
    Decode(String),
    #[error("provider wire contract violated: {0}")]
    Wire(#[from] WireError),
    #[error("provider configuration error: {0}")]
    Configuration(String),
}

/// Frozen provider interface. Every model route in the port goes through this.
#[async_trait]
pub trait ChatProvider: Send + Sync {
    /// Human-readable route identity, recorded in evidence and status output.
    fn route_name(&self) -> String;

    /// Execute one non-streaming completion.
    async fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderCallError>;
}

/// Static configuration for an OpenAI-compatible endpoint.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    /// Base URL including the API version segment, e.g. `https://host/v1`.
    pub base_url: String,
    /// Environment variable holding the credential. Never the value itself.
    pub api_key_env: String,
    /// Model identifier sent on every request.
    pub model: String,
    /// Per-request timeout.
    pub timeout: Duration,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:11434/v1".into(),
            api_key_env: "HERMES_API_KEY".into(),
            model: "local".into(),
            timeout: Duration::from_secs(120),
        }
    }
}
