//! Vertex AI request/response encoders.
//!
//! Vertex serves Gemini through its OpenAI-compatible
//! `…/endpoints/openapi` base URL (oracle: `agent/vertex_adapter.py`
//! `build_vertex_base_url` + `hermes_cli/runtime_provider.py`
//! `_resolve_vertex_runtime`). The wire is therefore OpenAI chat completions
//! with a bearer OAuth access token, `max_tokens` set explicitly, and the normal
//! SSE streaming shape.
//!
//! Minting the OAuth token requires `google-auth`, which this crate does not
//! link. The provider accepts an externally minted access token and refuses
//! with the oracle's exact credential error when none is supplied — never a
//! silent fallback to a different provider.

use super::api_mode::{encode_openai_chat, ModeRequest};
use super::{
    parse_json_completion, parse_streaming_sse, parse_streaming_sse_reader,
    parse_streaming_sse_with_sink, CompletionMode, DeltaSink, ProviderError, ProviderMessage,
    ProviderResponse,
};
use serde_json::Value;

/// OpenAI-compatible chat path appended to the configured Vertex base URL.
pub const CHAT_PATH: &str = "/chat/completions";

/// Oracle refusal (`hermes_cli/runtime_provider.py#_resolve_vertex_runtime`) when
/// Vertex credentials cannot be resolved.
pub const CREDENTIALS_REFUSAL: &str = "Vertex AI credentials could not be resolved. Vertex uses OAuth2 (not a static API key): provide a service-account JSON via GOOGLE_APPLICATION_CREDENTIALS (or VERTEX_CREDENTIALS_PATH) in ~/.hermes/.env, or run 'gcloud auth application-default login' for ADC. Set the GCP project/region under vertex: in config.yaml if they aren't embedded in the credentials. Run `hermes setup` to install Vertex support.";

/// Refuse a missing Vertex access token with the exact oracle message.
pub fn require_access_token(token: Option<&str>) -> Result<&str, ProviderError> {
    token
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| ProviderError::invalid_request(CREDENTIALS_REFUSAL))
}

#[derive(Debug, Clone, Copy)]
pub struct VertexRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub max_tokens: u32,
    pub stream: bool,
}

/// Vertex uses the OpenAI chat body. `max_tokens` is always explicit because
/// the OpenAI SDK call behind the oracle passes it; an explicit zero stays
/// omitted, matching the shared encoder.
pub fn encode_request(request: &VertexRequest<'_>) -> Result<Value, ProviderError> {
    let mut body = encode_openai_chat(&ModeRequest {
        model: request.model,
        messages: request.messages,
        tools: request.tools,
        system: request.system,
        max_tokens: request.max_tokens,
        mode: if request.stream {
            CompletionMode::Streaming
        } else {
            CompletionMode::NonStreaming
        },
        prompt_cache: false,
        num_ctx: None,
    })?;
    if request.max_tokens > 0 {
        if let Value::Object(object) = &mut body {
            object.insert("max_tokens".into(), Value::from(request.max_tokens));
        }
    }
    Ok(body)
}

pub fn decode_response(body: &[u8]) -> Result<ProviderResponse, ProviderError> {
    parse_json_completion(body, CompletionMode::NonStreaming)
}

pub fn decode_stream(body: &[u8]) -> Result<ProviderResponse, ProviderError> {
    parse_streaming_sse(body)
}

pub fn decode_stream_with_sink(
    body: &[u8],
    sink: &mut dyn DeltaSink,
) -> Result<ProviderResponse, ProviderError> {
    parse_streaming_sse_with_sink(body, Some(sink))
}

pub fn decode_stream_reader(
    reader: &mut dyn std::io::Read,
    sink: &mut dyn DeltaSink,
) -> Result<ProviderResponse, ProviderError> {
    parse_streaming_sse_reader(reader, sink)
}
