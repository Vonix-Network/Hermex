//! API-mode abstraction: the wire protocol is selected by `api_mode`, not by
//! provider name.
//!
//! Each mode owns its request path, auth header set, body encoder and response
//! decoder. [`ApiModeProvider`] serves any mode over the candidate build's
//! loopback-only transport; TLS termination belongs to the caller (a local
//! proxy), because the crate has no TLS client dependency.

use super::anthropic::{self, AnthropicRequest};
use super::auth;
use super::bedrock::{self, BedrockCredentials};
use super::gemini::{self, GeminiRequest};
use super::ollama::{self, OllamaRequest};
use super::openai_responses;
use super::vertex::{self, VertexRequest};
use super::{
    decode_chunked_body, find_http_header_end, parse_json_completion, parse_streaming_sse,
    response_framing, validate_tool_call, CompletionMode, DeltaSink, Provider, ProviderContentPart,
    ProviderConversationRequest, ProviderError, ProviderErrorKind, ProviderMessage,
    ProviderRequest, ProviderResponse, ProviderRoute, ProviderToolCall, ProviderToolCallingRequest,
    ResponseFraming, MAX_ASSISTANT_CONTENT_BYTES, MAX_HTTP_RESPONSE_BYTES, MAX_PROVIDER_TOOL_CALLS,
    MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES, MAX_REQUEST_BODY_BYTES, MAX_TOOL_CONVERSATION_MESSAGES,
};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::tls::HttpStream;
use serde_json::{json, Map, Value};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::io::{BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

/// Minimal bidirectional stream abstraction so one request path serves both the
/// loopback plain-TCP fixture transport and verified-TLS remote providers.
trait HttpIo: Read + Write {
    fn shutdown_write(&mut self) -> std::io::Result<()>;
}
impl HttpIo for TcpStream {
    fn shutdown_write(&mut self) -> std::io::Result<()> {
        self.shutdown(std::net::Shutdown::Write)
    }
}
impl HttpIo for HttpStream {
    fn shutdown_write(&mut self) -> std::io::Result<()> {
        self.flush()
    }
}

pub use azure_foundry::{
    AZURE_FOUNDRY_API_KEY_REFUSAL, AZURE_FOUNDRY_API_VERSION, AZURE_FOUNDRY_BASE_URL_REFUSAL,
};

/// Default output budget for modes that require an explicit token limit.
pub const DEFAULT_MAX_TOKENS: u32 = 4096;

const MAX_MODEL_BYTES: usize = 512;
const MAX_TOOL_DEFINITIONS: usize = 128;
const MAX_HTTP_HEADER_BYTES: usize = 64 * 1024;

/// Wire protocol used by a route. Names match the upstream `api_mode` values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiMode {
    OpenAiChat,
    AnthropicMessages,
    GoogleGenerate,
    Ollama,
    /// OpenAI Responses API (upstream `codex_responses`).
    OpenAiResponses,
    /// AWS Bedrock Converse API (upstream `bedrock_converse`).
    BedrockConverse,
    /// Google Vertex AI's OpenAI-compatible endpoint.
    Vertex,
    /// Azure AI Foundry / Azure OpenAI API-key deployment route.
    AzureFoundry,
}

impl ApiMode {
    /// Parse a configured `api_mode`. Aliases accepted here mirror the upstream
    /// canonical spellings (`chat_completions`, `anthropic`, `gemini`).
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(raw: &str) -> Result<Self, ProviderError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai_chat" | "chat_completions" | "openai" | "openai-chat" | "chat-completions"
            | "chatcompletions" => Ok(Self::OpenAiChat),
            "anthropic_messages" | "anthropic" | "anthropic-messages" | "messages" => {
                Ok(Self::AnthropicMessages)
            }
            "google_generate" | "gemini" | "generate_content" | "google" => {
                Ok(Self::GoogleGenerate)
            }
            "ollama" => Ok(Self::Ollama),
            "codex_responses" | "openai_responses" | "openai-responses" | "responses" => {
                Ok(Self::OpenAiResponses)
            }
            "bedrock_converse" | "bedrock" | "bedrock-converse" | "converse" => {
                Ok(Self::BedrockConverse)
            }
            "vertex" | "google-vertex" | "google_vertex" | "vertex-ai" | "gcp-vertex"
            | "vertexai" => Ok(Self::Vertex),
            "azure_foundry" | "azure-foundry" | "azure_foundry_chat" | "azure" | "azure-ai"
            | "azure_ai" | "azure-ai-foundry" | "azure_ai_foundry" => Ok(Self::AzureFoundry),
            _ => Err(ProviderError::unsupported(format!(
                "unsupported provider api mode {:?}",
                raw.trim()
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai_chat",
            Self::AnthropicMessages => "anthropic_messages",
            Self::GoogleGenerate => "google_generate",
            Self::Ollama => "ollama",
            Self::OpenAiResponses => "codex_responses",
            Self::BedrockConverse => "bedrock_converse",
            Self::Vertex => "vertex",
            Self::AzureFoundry => "azure_foundry",
        }
    }

    /// Catalog provider slug this wire mode belongs to. Used only to attach the catalog's rate
    /// card to decoded usage; a mode without a priced catalog row stays unpriced.
    pub fn provider_slug(self) -> &'static str {
        match self {
            Self::OpenAiChat => "openai-api",
            Self::AnthropicMessages => "anthropic",
            Self::GoogleGenerate => "gemini",
            Self::Ollama => "ollama",
            Self::OpenAiResponses => "openai-responses",
            Self::BedrockConverse => "bedrock",
            Self::Vertex => "vertex",
            Self::AzureFoundry => "azure-foundry",
        }
    }

    /// Absolute request target for this mode. `model` is only part of the path
    /// for Gemini; the other modes carry it in the JSON body.
    pub fn request_path(self, model: &str, streaming: bool) -> Result<String, ProviderError> {
        validate_model(model)?;
        match self {
            Self::OpenAiChat => Ok("/v1/chat/completions".into()),
            Self::AnthropicMessages => Ok(anthropic::MESSAGES_PATH.into()),
            Self::GoogleGenerate => {
                let model = validate_gemini_model_segment(model)?;
                if streaming {
                    Ok(format!(
                        "/v1beta/models/{model}:streamGenerateContent?alt=sse"
                    ))
                } else {
                    Ok(format!("/v1beta/models/{model}:generateContent"))
                }
            }
            Self::Ollama => Ok(ollama::CHAT_PATH.into()),
            Self::OpenAiResponses => Ok(openai_responses::RESPONSES_PATH.into()),
            Self::BedrockConverse => bedrock::request_path(model, streaming),
            Self::Vertex => Ok(vertex::CHAT_PATH.into()),
            Self::AzureFoundry => azure_foundry::request_path(model, streaming),
        }
    }

    /// Auth headers for this mode. Missing keys fail closed for the two hosted
    /// modes; Ollama is local and tolerates (ignores) any configured key.
    pub fn auth_headers(
        self,
        api_key: Option<&str>,
    ) -> Result<Vec<(String, String)>, ProviderError> {
        match self {
            Self::OpenAiChat => match api_key {
                Some(key) => Ok(vec![(
                    "Authorization".into(),
                    format!("Bearer {}", validate_api_key(key, self)?),
                )]),
                None => Ok(Vec::new()),
            },
            Self::AnthropicMessages => Ok(vec![
                (
                    "x-api-key".into(),
                    validate_api_key(required_api_key(api_key, self)?, self)?.into(),
                ),
                (
                    "anthropic-version".into(),
                    anthropic::ANTHROPIC_VERSION.into(),
                ),
            ]),
            Self::GoogleGenerate => Ok(vec![(
                "x-goog-api-key".into(),
                validate_api_key(required_api_key(api_key, self)?, self)?.into(),
            )]),
            Self::Ollama => Ok(Vec::new()),
            Self::OpenAiResponses => Ok(vec![(
                "Authorization".into(),
                format!(
                    "Bearer {}",
                    validate_api_key(required_api_key(api_key, self)?, self)?
                ),
            )]),
            // Bedrock is signed per request by `sign_request`; this method has
            // no body/path timestamp inputs, so it fails closed instead of
            // emitting an unsigned request.
            Self::BedrockConverse => Err(ProviderError::unsupported(
                "bedrock_converse requests are signed with AWS Signature Version 4 by the transport",
            )),
            Self::Vertex => Ok(vec![(
                "Authorization".into(),
                format!(
                    "Bearer {}",
                    validate_api_key(required_api_key(api_key, self)?, self)?
                ),
            )]),
            Self::AzureFoundry => {
                let key = azure_foundry::require_api_key(api_key)?;
                Ok(vec![(
                    "api-key".into(),
                    validate_api_key(key, self)?.into(),
                )])
            }
        }
    }

    pub fn encode_request(self, request: &ModeRequest<'_>) -> Result<Value, ProviderError> {
        validate_model(request.model)?;
        validate_tool_definitions(request.tools)?;
        match self {
            Self::OpenAiChat => encode_openai_chat(request),
            Self::AnthropicMessages => anthropic::encode_request(&AnthropicRequest {
                model: request.model,
                messages: request.messages,
                tools: request.tools,
                system: request.system,
                max_tokens: request.max_tokens,
                stream: request.mode == CompletionMode::Streaming,
                prompt_cache: request.prompt_cache,
            }),
            Self::GoogleGenerate => gemini::encode_request(&GeminiRequest {
                model: request.model,
                messages: request.messages,
                tools: request.tools,
                system: request.system,
                max_tokens: request.max_tokens,
            }),
            Self::OpenAiResponses => openai_responses::encode_request(
                request.model,
                request.messages,
                request.tools,
                request.system,
                request.mode == CompletionMode::Streaming,
            ),
            Self::Ollama => ollama::encode_request(&OllamaRequest {
                model: request.model,
                messages: request.messages,
                tools: request.tools,
                system: request.system,
                stream: request.mode == CompletionMode::Streaming,
                num_ctx: request.num_ctx,
            }),
            Self::BedrockConverse => bedrock::encode_request(&bedrock::BedrockRequest {
                model: request.model,
                messages: request.messages,
                tools: request.tools,
                system: request.system,
                max_tokens: request.max_tokens,
            }),
            Self::Vertex => vertex::encode_request(&VertexRequest {
                model: request.model,
                messages: request.messages,
                tools: request.tools,
                system: request.system,
                max_tokens: request.max_tokens,
                stream: request.mode == CompletionMode::Streaming,
            }),
            Self::AzureFoundry => {
                azure_foundry::encode_request(&azure_foundry::AzureFoundryRequest {
                    model: request.model,
                    messages: request.messages,
                    tools: request.tools,
                    system: request.system,
                    max_tokens: request.max_tokens,
                    stream: request.mode == CompletionMode::Streaming,
                })
            }
        }
    }

    pub fn decode_response(
        self,
        body: &[u8],
        mode: CompletionMode,
    ) -> Result<ProviderResponse, ProviderError> {
        match mode {
            CompletionMode::NonStreaming => match self {
                Self::OpenAiChat => parse_json_completion(body, mode),
                Self::AnthropicMessages => {
                    anthropic::decode_response(body).map(|parsed| parsed.response)
                }
                Self::GoogleGenerate => gemini::decode_response(body).map(|parsed| parsed.response),
                Self::Ollama => ollama::decode_response(body).map(|parsed| parsed.response),
                Self::OpenAiResponses => {
                    openai_responses::decode_response(body).map(|parsed| parsed.response)
                }
                Self::BedrockConverse => {
                    bedrock::decode_response(body).map(|parsed| parsed.response)
                }
                Self::Vertex => vertex::decode_response(body),
                Self::AzureFoundry => azure_foundry::decode_response(body),
            },
            CompletionMode::Streaming => match self {
                Self::OpenAiChat => parse_streaming_sse(body),
                Self::AnthropicMessages => {
                    anthropic::decode_stream(body).map(|parsed| parsed.response)
                }
                Self::GoogleGenerate => gemini::decode_stream(body).map(|parsed| parsed.response),
                Self::Ollama => ollama::decode_stream(body).map(|parsed| parsed.response),
                Self::OpenAiResponses => {
                    openai_responses::decode_stream(body).map(|parsed| parsed.response)
                }
                Self::BedrockConverse => bedrock::decode_stream(body).map(|parsed| parsed.response),
                Self::Vertex => vertex::decode_stream(body),
                Self::AzureFoundry => azure_foundry::decode_stream(body),
            },
        }
    }

    /// Decode a native stream, feeding each delta to `sink`.
    pub fn decode_stream_with_sink(
        self,
        body: &[u8],
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        match self {
            Self::OpenAiChat => super::parse_streaming_sse_with_sink(body, Some(sink)),
            Self::AnthropicMessages => {
                anthropic::decode_stream_with_sink(body, sink).map(|parsed| parsed.response)
            }
            Self::GoogleGenerate => {
                gemini::decode_stream_with_sink(body, sink).map(|parsed| parsed.response)
            }
            Self::Ollama => {
                ollama::decode_stream_with_sink(body, sink).map(|parsed| parsed.response)
            }
            Self::OpenAiResponses => {
                openai_responses::decode_stream_with_sink(body, sink).map(|parsed| parsed.response)
            }
            Self::BedrockConverse => {
                bedrock::decode_stream_with_sink(body, sink).map(|parsed| parsed.response)
            }
            Self::Vertex => vertex::decode_stream_with_sink(body, sink),
            Self::AzureFoundry => azure_foundry::decode_stream_with_sink(body, sink),
        }
    }

    /// Decode a native stream from a body reader, feeding each delta to `sink`
    /// before the response completes.
    pub fn decode_stream_reader(
        self,
        reader: &mut dyn Read,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        match self {
            Self::OpenAiChat => super::parse_streaming_sse_reader(reader, sink),
            Self::AnthropicMessages => {
                anthropic::decode_stream_reader(reader, sink).map(|parsed| parsed.response)
            }
            Self::GoogleGenerate => {
                gemini::decode_stream_reader(reader, sink).map(|parsed| parsed.response)
            }
            Self::Ollama => {
                ollama::decode_stream_reader(reader, sink).map(|parsed| parsed.response)
            }
            Self::OpenAiResponses => {
                openai_responses::decode_stream_reader(reader, sink).map(|parsed| parsed.response)
            }
            Self::BedrockConverse => {
                bedrock::decode_stream_reader(reader, sink).map(|parsed| parsed.response)
            }
            Self::Vertex => vertex::decode_stream_reader(reader, sink),
            Self::AzureFoundry => azure_foundry::decode_stream_reader(reader, sink),
        }
    }
}

/// One bounded request in API-mode form. `system` is the optional top-level
/// system prompt; each encoder places it in that mode's native slot.
#[derive(Debug, Clone, Copy)]
pub struct ModeRequest<'a> {
    pub model: &'a str,
    pub messages: &'a [ProviderMessage],
    pub tools: &'a [Value],
    pub system: Option<&'a str>,
    pub max_tokens: u32,
    pub mode: CompletionMode,
    /// Native Anthropic cache-control breakpoints (ignored by other modes).
    pub prompt_cache: bool,
    /// Ollama runtime context window (ignored by other modes).
    pub num_ctx: Option<u64>,
}

pub(crate) fn encode_openai_chat(request: &ModeRequest<'_>) -> Result<Value, ProviderError> {
    validate_request_messages(request.model, request.messages)?;
    let mut messages =
        Vec::with_capacity(request.messages.len() + usize::from(request.system.is_some()));
    if let Some(system) = request.system {
        validate_system(system)?;
        messages.push(json!({"role": "system", "content": system}));
    }
    for message in request.messages {
        messages.push(message.to_wire()?);
    }
    let mut body = Map::new();
    body.insert("model".into(), json!(request.model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert(
        "stream".into(),
        json!(request.mode == CompletionMode::Streaming),
    );
    if !request.tools.is_empty() {
        body.insert("tools".into(), Value::Array(request.tools.to_vec()));
    }
    Ok(Value::Object(body))
}

/// Provider that serves one [`ApiMode`]. By default it is restricted to a loopback
/// `http://` endpoint (deterministic fixtures); [`ApiModeProvider::with_remote`]
/// enables verified rustls `https://` endpoints for real hosted providers.
pub struct ApiModeProvider {
    mode: ApiMode,
    base_url: String,
    model: String,
    api_key: Option<String>,
    timeout: Duration,
    max_tokens: u32,
    system: Option<String>,
    prompt_cache: bool,
    num_ctx: Option<u64>,
    bedrock_credentials: Option<BedrockCredentials>,
    bedrock_signing_timestamp: Option<String>,
    virtual_host: Option<String>,
    api_version: Option<String>,
    remote: bool,
    extra_headers: Vec<(String, String)>,
    path_override: Option<String>,
    force_streaming: bool,
}

impl ApiModeProvider {
    pub fn new(mode: ApiMode, base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            mode,
            base_url: base_url.into(),
            model: model.into(),
            api_key: None,
            timeout: Duration::from_secs(5),
            max_tokens: DEFAULT_MAX_TOKENS,
            system: None,
            prompt_cache: false,
            num_ctx: None,
            bedrock_credentials: None,
            bedrock_signing_timestamp: None,
            virtual_host: None,
            api_version: None,
            remote: false,
            extra_headers: Vec::new(),
            path_override: None,
            force_streaming: false,
        }
    }

    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Allow verified-TLS `https://` base URLs on any host (plain `http://` stays
    /// loopback-only so API keys never cross the wire in clear text).
    pub fn with_remote(mut self, remote: bool) -> Self {
        self.remote = remote;
        self
    }

    /// Extra request headers (e.g. Codex `originator` / account headers). Auth
    /// headers from the mode still win on a case-insensitive collision.
    pub fn with_extra_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.extra_headers = headers;
        self
    }

    /// Override the mode's default request path (Codex uses `/responses` under
    /// `https://chatgpt.com/backend-api/codex`).
    pub fn with_path_override(mut self, path: impl Into<String>) -> Self {
        self.path_override = Some(path.into());
        self
    }

    /// Always send `stream: true` and decode the SSE response even for a
    /// non-streaming caller (the ChatGPT Codex backend rejects non-streaming).
    pub fn with_force_streaming(mut self, force: bool) -> Self {
        self.force_streaming = force;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    pub fn with_system_prompt(mut self, system: impl Into<String>) -> Self {
        self.system = Some(system.into());
        self
    }

    /// Enable native Anthropic message-block `cache_control` breakpoints.
    pub fn with_prompt_cache(mut self, prompt_cache: bool) -> Self {
        self.prompt_cache = prompt_cache;
        self
    }

    /// Send an explicit Ollama runtime context window (`options.num_ctx`).
    pub fn with_num_ctx(mut self, num_ctx: u64) -> Self {
        self.num_ctx = Some(num_ctx);
        self
    }

    /// Supply AWS SigV4 credentials for the Bedrock Converse mode.
    pub fn with_bedrock_credentials(mut self, credentials: BedrockCredentials) -> Self {
        self.bedrock_credentials = Some(credentials);
        self
    }

    /// Pin the SigV4 timestamp (`YYYYMMDDTHHMMSSZ`) instead of using the clock.
    pub fn with_bedrock_signing_timestamp(mut self, timestamp: impl Into<String>) -> Self {
        self.bedrock_signing_timestamp = Some(timestamp.into());
        self
    }

    /// `Host` header (and SigV4 canonical host) to use when a local
    /// TLS-terminating proxy fronts the real provider host. The socket still
    /// connects to `base_url`'s loopback address.
    pub fn with_virtual_host(mut self, host: impl Into<String>) -> Self {
        self.virtual_host = Some(host.into());
        self
    }

    /// Pin the Azure Foundry `api-version` query value instead of using the
    /// default or the value embedded in the base URL.
    pub fn with_api_version(mut self, api_version: impl Into<String>) -> Self {
        self.api_version = Some(api_version.into());
        self
    }

    pub fn mode(&self) -> ApiMode {
        self.mode
    }

    fn send(
        &self,
        model: &str,
        messages: &[ProviderMessage],
        tools: &[Value],
        system: Option<&str>,
        mode: CompletionMode,
        sink: Option<&mut dyn DeltaSink>,
    ) -> Result<ProviderResponse, ProviderError> {
        let wire_mode = if self.force_streaming {
            CompletionMode::Streaming
        } else {
            mode
        };
        let (endpoint_base_url, base_url_api_version) = if self.mode == ApiMode::AzureFoundry {
            parse_azure_foundry_base_url(&self.base_url)?
        } else {
            (self.base_url.clone(), None)
        };
        let path = if let Some(overridden) = self.path_override.as_ref() {
            validate_model(model)?;
            overridden.clone()
        } else if self.mode == ApiMode::AzureFoundry {
            let api_version = self
                .api_version
                .as_deref()
                .or(base_url_api_version.as_deref())
                .unwrap_or(azure_foundry::API_VERSION);
            azure_foundry::request_path_with_api_version(model, api_version)?
        } else {
            self.mode
                .request_path(model, wire_mode == CompletionMode::Streaming)?
        };
        let request = ModeRequest {
            model,
            messages,
            tools,
            system: system.or(self.system.as_deref()),
            max_tokens: self.max_tokens,
            mode: wire_mode,
            prompt_cache: self.prompt_cache,
            num_ctx: self.num_ctx,
        };
        let body = serde_json::to_vec(&self.mode.encode_request(&request)?).map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Internal,
                format!("cannot encode provider request: {error}"),
            )
        })?;
        if body.len() > MAX_REQUEST_BODY_BYTES {
            return Err(ProviderError::invalid_request(
                "provider request exceeds the bounded request size",
            ));
        }
        let endpoint = if self.remote {
            ModeEndpoint::parse_with_remote(&endpoint_base_url, true)?
        } else {
            ModeEndpoint::parse(&endpoint_base_url)?
        };
        let target = endpoint.request_target(&path);
        if let Some(host) = &self.virtual_host {
            if host.is_empty() || !host.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err(ProviderError::invalid_request(
                    "provider virtual host is malformed",
                ));
            }
        }
        let host_header = self
            .virtual_host
            .clone()
            .unwrap_or_else(|| endpoint.host_header());
        let auth_headers = if self.mode == ApiMode::BedrockConverse {
            let credentials = self
                .bedrock_credentials
                .as_ref()
                .ok_or_else(|| ProviderError::invalid_request(bedrock::CREDENTIALS_REFUSAL))?;
            let amz_date = self
                .bedrock_signing_timestamp
                .clone()
                .unwrap_or_else(bedrock::current_amz_date);
            bedrock::sign_request(credentials, "POST", &target, &host_header, &body, &amz_date)?
        } else {
            self.mode.auth_headers(self.api_key.as_deref())?
        };
        let base_headers = vec![
            ("Host".to_string(), host_header),
            ("Content-Type".to_string(), "application/json".to_string()),
            ("Content-Length".to_string(), body.len().to_string()),
        ];
        let mut headers =
            super::merge_headers_ci(&[&base_headers, &self.extra_headers, &auth_headers]);
        if !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("connection"))
        {
            headers.push(("Connection".to_string(), "close".to_string()));
        }
        let addresses = endpoint
            .socket_address()
            .to_socket_addrs()
            .map_err(|error| {
                ProviderError::connection(format!("provider address failed: {error}"))
            })?
            .collect::<Vec<_>>();
        if addresses.is_empty() {
            return Err(ProviderError::connection(
                "provider resolved no loopback address",
            ));
        }
        let loopback_only = !self.remote || !endpoint.secure;
        if loopback_only && addresses.iter().any(|address| !address.ip().is_loopback()) {
            return Err(ProviderError::invalid_request(
                "provider URL resolved outside loopback",
            ));
        }
        let mut tcp = None;
        let mut last_error = None;
        for address in &addresses {
            match TcpStream::connect_timeout(address, self.timeout) {
                Ok(value) => {
                    tcp = Some(value);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let tcp = tcp.ok_or_else(|| {
            ProviderError::from_io(
                "connection",
                last_error.unwrap_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AddrNotAvailable,
                        "no loopback address resolved",
                    )
                }),
            )
        })?;
        let mut stream: Box<dyn HttpIo> = if self.remote && endpoint.secure {
            let host = endpoint.tls_host();
            Box::new(
                HttpStream::establish(true, tcp, &host, self.timeout, None).map_err(|error| {
                    let kind = match &error {
                        crate::tls::TlsError::Handshake(message)
                            if message.contains("timed out") =>
                        {
                            ProviderErrorKind::Timeout
                        }
                        _ => ProviderErrorKind::Connection,
                    };
                    ProviderError::new(kind, error.to_string())
                })?,
            )
        } else {
            tcp.set_read_timeout(Some(self.timeout))
                .map_err(|error| ProviderError::from_io("read timeout setup", error))?;
            tcp.set_write_timeout(Some(self.timeout))
                .map_err(|error| ProviderError::from_io("write timeout setup", error))?;
            Box::new(tcp)
        };
        let mut request_head = format!("POST {} HTTP/1.1\r\n", target);
        for (name, value) in headers {
            request_head.push_str(&name);
            request_head.push_str(": ");
            request_head.push_str(&value);
            request_head.push_str("\r\n");
        }
        request_head.push_str("\r\n");
        stream
            .write_all(request_head.as_bytes())
            .map_err(|error| ProviderError::from_io("request write", error))?;
        stream
            .write_all(&body)
            .map_err(|error| ProviderError::from_io("request body write", error))?;
        stream
            .shutdown_write()
            .map_err(|error| ProviderError::from_io("request shutdown", error))?;
        if wire_mode == CompletionMode::Streaming {
            if let Some(sink) = sink {
                let mut reader = BufReader::new(stream);
                let head = super::read_http_stream_head(&mut reader)?;
                if !(200..300).contains(&head.status) {
                    return Err(ProviderError::http_status_with_retry_after(
                        head.status,
                        head.retry_after,
                    ));
                }
                let mut body = super::HttpBodyReader::new(&mut reader, head.framing);
                let mut response = self.mode.decode_stream_reader(&mut body, sink)?;
                if response.usage.cost_usd.is_none() {
                    response.usage.cost_usd = super::catalog::usage_cost_usd(
                        self.mode.provider_slug(),
                        model,
                        &response.usage,
                    );
                }
                return Ok(response);
            }
            if self.force_streaming {
                struct NullSink;
                impl DeltaSink for NullSink {
                    fn on_delta(&mut self, _delta: crate::provider::ProviderDelta) {}
                }
                let mut reader = BufReader::new(stream);
                let head = super::read_http_stream_head(&mut reader)?;
                if !(200..300).contains(&head.status) {
                    return Err(ProviderError::http_status_with_retry_after(
                        head.status,
                        head.retry_after,
                    ));
                }
                let mut body = super::HttpBodyReader::new(&mut reader, head.framing);
                let mut sink = NullSink;
                let mut response = self.mode.decode_stream_reader(&mut body, &mut sink)?;
                response.mode = mode;
                if response.usage.cost_usd.is_none() {
                    response.usage.cost_usd = super::catalog::usage_cost_usd(
                        self.mode.provider_slug(),
                        model,
                        &response.usage,
                    );
                }
                return Ok(response);
            }
        }
        let mut response = Vec::new();
        Read::take(&mut *stream, (MAX_HTTP_RESPONSE_BYTES + 1) as u64)
            .read_to_end(&mut response)
            .map_err(|error| ProviderError::from_io("response read", error))?;
        if response.len() > MAX_HTTP_RESPONSE_BYTES {
            return Err(ProviderError::malformed_response(
                "provider response exceeds the bounded response size",
            ));
        }
        let (status, body, retry_after) = parse_http_envelope(&response)?;
        if !(200..300).contains(&status) {
            return Err(ProviderError::http_status_with_retry_after(
                status,
                retry_after,
            ));
        }
        let mut response = self.mode.decode_response(&body, mode)?;
        if response.usage.cost_usd.is_none() {
            response.usage.cost_usd =
                super::catalog::usage_cost_usd(self.mode.provider_slug(), model, &response.usage);
        }
        Ok(response)
    }
}

impl Provider for ApiModeProvider {
    fn complete(
        &self,
        request: &super::CompletionRequest<'_>,
    ) -> Result<super::CompletionResponse, AppError> {
        let response = self
            .execute(&ProviderRequest::non_streaming(
                &self.model,
                request.user_message,
            ))
            .map_err(AppError::from)?;
        if !response.tool_calls.is_empty() {
            return Err(AppError::Provider(
                "provider returned tool calls on the text-only completion path".into(),
            ));
        }
        Ok(super::CompletionResponse {
            content: response.content,
        })
    }

    fn execute(&self, request: &ProviderRequest<'_>) -> Result<ProviderResponse, ProviderError> {
        let message = ProviderMessage::user(request.user_message);
        self.execute_conversation(&ProviderConversationRequest {
            model: request.model,
            messages: std::slice::from_ref(&message),
            mode: request.mode,
            system: None,
        })
    }

    fn execute_conversation(
        &self,
        request: &ProviderConversationRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_request_messages(request.model, request.messages)?;
        self.send(
            request.model,
            request.messages,
            &[],
            request.system,
            request.mode,
            None,
        )
    }

    fn execute_conversation_with_sink(
        &self,
        request: &ProviderConversationRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_request_messages(request.model, request.messages)?;
        self.send(
            request.model,
            request.messages,
            &[],
            request.system,
            CompletionMode::Streaming,
            Some(sink),
        )
    }

    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_request_messages(request.model, request.messages)?;
        validate_tool_definitions(request.tools)?;
        self.send(
            request.model,
            request.messages,
            request.tools,
            request.system,
            CompletionMode::NonStreaming,
            None,
        )
    }

    fn execute_tool_calling_with_sink(
        &self,
        request: &ProviderToolCallingRequest<'_>,
        sink: &mut dyn DeltaSink,
    ) -> Result<ProviderResponse, ProviderError> {
        validate_request_messages(request.model, request.messages)?;
        validate_tool_definitions(request.tools)?;
        self.send(
            request.model,
            request.messages,
            request.tools,
            request.system,
            CompletionMode::Streaming,
            Some(sink),
        )
    }
}

pub(crate) struct ModeEndpoint {
    host: String,
    port: u16,
    base_path: String,
    secure: bool,
}

impl ModeEndpoint {
    pub(crate) fn parse(raw: &str) -> Result<Self, ProviderError> {
        Self::parse_with_remote(raw, false)
    }

    pub(crate) fn parse_with_remote(raw: &str, remote: bool) -> Result<Self, ProviderError> {
        let (secure, rest) = if let Some(rest) = raw.strip_prefix("https://") {
            if !remote {
                return Err(ProviderError::invalid_request(
                    "provider requires an http:// loopback base URL",
                ));
            }
            (true, rest)
        } else if let Some(rest) = raw.strip_prefix("http://") {
            (false, rest)
        } else {
            return Err(ProviderError::invalid_request(
                "provider requires an http:// loopback base URL",
            ));
        };
        if rest.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err(ProviderError::invalid_request(
                "provider URL contains unsupported components",
            ));
        }
        if rest
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(ProviderError::invalid_request(
                "provider URL contains whitespace or control characters",
            ));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = match authority.rsplit_once(':') {
            Some((host, port)) if !host.ends_with(']') || host.starts_with('[') => {
                (host, Some(port))
            }
            _ if secure => (authority, None),
            _ => {
                return Err(ProviderError::invalid_request(
                    "provider URL must include an explicit port",
                ))
            }
        };
        if host.is_empty() {
            return Err(ProviderError::invalid_request(
                "provider URL has an invalid host",
            ));
        }
        let loopback_host = matches!(host, "localhost" | "127.0.0.1" | "[::1]");
        if (!remote || !secure) && !loopback_host {
            return Err(ProviderError::invalid_request(
                "provider is restricted to localhost/loopback",
            ));
        }
        if !remote && port.is_none() {
            return Err(ProviderError::invalid_request(
                "provider URL must include an explicit port",
            ));
        }
        let port = match port {
            Some(port) => port
                .parse::<u16>()
                .map_err(|_| ProviderError::invalid_request("provider URL has an invalid port"))?,
            None if secure => 443,
            None => {
                return Err(ProviderError::invalid_request(
                    "provider URL must include an explicit port",
                ))
            }
        };
        if port == 0 {
            return Err(ProviderError::invalid_request(
                "provider URL cannot use port 0",
            ));
        }
        let base_path = if path.is_empty() {
            String::new()
        } else {
            let trimmed = path.trim_end_matches('/');
            if trimmed.is_empty() {
                String::new()
            } else {
                format!("/{trimmed}")
            }
        };
        Ok(Self {
            host: host.into(),
            port,
            base_path,
            secure,
        })
    }

    pub(crate) fn socket_address(&self) -> String {
        if self.host.contains(':') && !self.host.starts_with('[') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(crate) fn tls_host(&self) -> String {
        self.host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_owned()
    }

    pub(crate) fn host_header(&self) -> String {
        if (self.secure && self.port == 443) || (!self.secure && self.port == 80) {
            self.host.clone()
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub(crate) fn base_path(&self) -> &str {
        &self.base_path
    }

    /// Join the mode's absolute path with the configured base path without
    /// duplicating a shared version segment (`/v1` + `/v1/messages`).
    pub(crate) fn request_target(&self, mode_path: &str) -> String {
        if self.base_path.is_empty() {
            return mode_path.into();
        }
        let first_segment = mode_path
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or_default();
        let base_last = self.base_path.rsplit('/').next().unwrap_or_default();
        if !first_segment.is_empty() && base_last == first_segment {
            let rest = &mode_path[1 + first_segment.len()..];
            format!("{}{}", self.base_path, rest)
        } else {
            format!("{}{}", self.base_path, mode_path)
        }
    }
}

pub(crate) type HttpEnvelope<'a> = (u16, Cow<'a, [u8]>, Option<Duration>);

pub(crate) fn parse_http_envelope(response: &[u8]) -> Result<HttpEnvelope<'_>, ProviderError> {
    if response.len() > MAX_HTTP_RESPONSE_BYTES {
        return Err(ProviderError::malformed_response(
            "provider response exceeds the bounded response size",
        ));
    }
    let (header_end, delimiter_len) = find_http_header_end(response).ok_or_else(|| {
        ProviderError::malformed_response("provider returned an incomplete HTTP response")
    })?;
    if header_end > MAX_HTTP_HEADER_BYTES {
        return Err(ProviderError::malformed_response(
            "provider HTTP headers exceed the bounded size",
        ));
    }
    let headers = std::str::from_utf8(&response[..header_end])
        .map_err(|_| ProviderError::malformed_response("provider returned invalid HTTP headers"))?;
    let status_line = headers.lines().next().ok_or_else(|| {
        ProviderError::malformed_response("provider returned an empty HTTP status line")
    })?;
    let mut status_parts = status_line.split_whitespace();
    let version = status_parts.next().unwrap_or_default();
    let status = status_parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .filter(|code| (100..=999).contains(code))
        .ok_or_else(|| {
            ProviderError::malformed_response("provider returned an invalid HTTP status")
        })?;
    if !version.starts_with("HTTP/") {
        return Err(ProviderError::malformed_response(
            "provider returned an invalid HTTP protocol",
        ));
    }
    let framing = response_framing(headers)?;
    let raw_body = &response[header_end + delimiter_len..];
    let body = match framing {
        ResponseFraming::ContentLength(length) => {
            if raw_body.len() != length {
                return Err(ProviderError::malformed_response(
                    "provider returned a truncated or oversized HTTP body",
                ));
            }
            Cow::Borrowed(raw_body)
        }
        ResponseFraming::Chunked => Cow::Owned(decode_chunked_body(raw_body)?),
        ResponseFraming::UntilClose => Cow::Borrowed(raw_body),
    };
    Ok((status, body, super::parse_retry_after(headers)))
}

fn validate_model(model: &str) -> Result<(), ProviderError> {
    if model.trim().is_empty() {
        return Err(ProviderError::invalid_request(
            "provider request model must not be empty",
        ));
    }
    if model.len() > MAX_MODEL_BYTES {
        return Err(ProviderError::invalid_request(
            "provider request model exceeds the bounded model size",
        ));
    }
    Ok(())
}

fn validate_gemini_model_segment(model: &str) -> Result<&str, ProviderError> {
    if !model
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
    {
        return Err(ProviderError::invalid_request(
            "gemini model id contains characters that cannot appear in a request path",
        ));
    }
    Ok(model)
}

fn required_api_key(api_key: Option<&str>, mode: ApiMode) -> Result<&str, ProviderError> {
    match mode {
        ApiMode::Vertex => {
            api_key.ok_or_else(|| ProviderError::invalid_request(vertex::CREDENTIALS_REFUSAL))
        }
        ApiMode::AzureFoundry => api_key
            .filter(|key| !key.trim().is_empty())
            .ok_or_else(|| ProviderError::invalid_request(azure_foundry::API_KEY_REFUSAL)),
        _ => api_key.ok_or_else(|| {
            ProviderError::invalid_request(format!(
                "{} requires a configured API key",
                mode.as_str()
            ))
        }),
    }
}

fn validate_api_key(api_key: &str, mode: ApiMode) -> Result<&str, ProviderError> {
    if api_key.is_empty()
        || api_key.len() > 4096
        || !api_key.bytes().all(|byte| byte.is_ascii_graphic())
    {
        return Err(ProviderError::invalid_request(format!(
            "{} API key is malformed",
            mode.as_str()
        )));
    }
    Ok(api_key)
}

pub(crate) fn validate_request_messages(
    model: &str,
    messages: &[ProviderMessage],
) -> Result<(), ProviderError> {
    validate_model(model)?;
    if messages.is_empty() {
        return Err(ProviderError::invalid_request(
            "provider request must contain at least one message",
        ));
    }
    if messages.len() > MAX_TOOL_CONVERSATION_MESSAGES {
        return Err(ProviderError::invalid_request(
            "provider request exceeds the bounded conversation length",
        ));
    }
    for (index, message) in messages.iter().enumerate() {
        if message.content.len() > super::MAX_TOOL_CONVERSATION_CONTENT_BYTES {
            return Err(ProviderError::invalid_request(format!(
                "provider message {index} content exceeds the bounded message size"
            )));
        }
        for part in &message.parts {
            if let ProviderContentPart::Text(text) = part {
                if text.len() > super::MAX_TOOL_CONVERSATION_CONTENT_BYTES {
                    return Err(ProviderError::invalid_request(format!(
                        "provider message {index} text part exceeds the bounded message size"
                    )));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_system(system: &str) -> Result<(), ProviderError> {
    if system.trim().is_empty() {
        return Err(ProviderError::invalid_request(
            "system prompt must not be empty",
        ));
    }
    if system.len() > super::MAX_TOOL_CONVERSATION_CONTENT_BYTES {
        return Err(ProviderError::invalid_request(
            "system prompt exceeds the bounded message size",
        ));
    }
    Ok(())
}

pub(crate) fn validate_tool_definitions(tools: &[Value]) -> Result<(), ProviderError> {
    if tools.len() > MAX_TOOL_DEFINITIONS {
        return Err(ProviderError::invalid_request(
            "tool definition count exceeds the bounded limit",
        ));
    }
    Ok(())
}

/// Parse a response body as a JSON object, with a mode-specific context string.
pub(crate) fn parse_json_object(
    body: &[u8],
    context: &str,
) -> Result<Map<String, Value>, ProviderError> {
    let value: Value = serde_json::from_slice(body).map_err(|error| {
        ProviderError::malformed_response(format!("{context} returned invalid JSON: {error}"))
    })?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(ProviderError::malformed_response(format!(
            "{context} is not a JSON object"
        ))),
    }
}

/// Iterate SSE events, enforcing the same byte/event caps as the OpenAI path.
/// `event` is the last `event:` name, if any; `data` is the joined data lines.
pub(crate) fn for_each_sse_event(
    body: &[u8],
    mut on_event: impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let mut data = Vec::new();
    let mut event_name = None;
    let mut events = 0usize;
    for raw_line in body.split(|byte| *byte == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if line.is_empty() {
            if data.is_empty() {
                continue;
            }
            events = events.saturating_add(1);
            if events > super::MAX_SSE_EVENTS {
                return Err(ProviderError::malformed_response(
                    "provider SSE stream exceeds the bounded event count",
                ));
            }
            on_event(event_name.as_deref(), &data)?;
            data.clear();
            event_name = None;
            continue;
        }
        if line.starts_with(b":") {
            continue;
        }
        if line == b"data" || line.starts_with(b"data:") {
            let mut value = if line == b"data" {
                &line[4..]
            } else {
                &line[5..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let required = data
                .len()
                .saturating_add(value.len())
                .saturating_add(usize::from(!data.is_empty()));
            if required > super::MAX_SSE_EVENT_BYTES {
                return Err(ProviderError::malformed_response(
                    "provider SSE event exceeds the bounded event size",
                ));
            }
            if !data.is_empty() {
                data.push(b'\n');
            }
            data.extend_from_slice(value);
        } else if line == b"event" || line.starts_with(b"event:") {
            let mut value = if line == b"event" {
                &line[5..]
            } else {
                &line[6..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let value = std::str::from_utf8(value).map_err(|_| {
                ProviderError::malformed_response("provider SSE event name is not UTF-8")
            })?;
            event_name = Some(value.to_owned());
        }
    }
    if !data.is_empty() {
        events = events.saturating_add(1);
        if events > super::MAX_SSE_EVENTS {
            return Err(ProviderError::malformed_response(
                "provider SSE stream exceeds the bounded event count",
            ));
        }
        on_event(event_name.as_deref(), &data)?;
    }
    Ok(())
}

pub(crate) fn stream_read_error(error: std::io::Error) -> ProviderError {
    match error.kind() {
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::UnexpectedEof => {
            ProviderError::malformed_response(format!("provider stream failed: {error}"))
        }
        _ => ProviderError::from_io("response read", error),
    }
}

/// Incrementally iterate SSE events from a body reader, enforcing the same
/// byte/event caps as the buffered path. Deltas are delivered as soon as an
/// event's blank-line terminator arrives.
pub(crate) fn for_each_sse_event_reader(
    reader: &mut dyn Read,
    mut on_event: impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
) -> Result<(), ProviderError> {
    let mut parser = SseEventParser::default();
    let mut buffer = [0u8; 8192];
    loop {
        let read = reader.read(&mut buffer).map_err(stream_read_error)?;
        if read == 0 {
            break;
        }
        parser.push(&buffer[..read], &mut on_event)?;
    }
    parser.finish(&mut on_event)
}

#[derive(Default)]
struct SseEventParser {
    line: Vec<u8>,
    data: Vec<u8>,
    event_name: Option<String>,
    events: usize,
}

impl SseEventParser {
    fn push(
        &mut self,
        mut bytes: &[u8],
        on_event: &mut impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        while let Some(position) = bytes.iter().position(|byte| *byte == b'\n') {
            self.line.extend_from_slice(&bytes[..position]);
            bytes = &bytes[position + 1..];
            self.handle_line(on_event)?;
        }
        self.line.extend_from_slice(bytes);
        Ok(())
    }

    fn finish(
        &mut self,
        on_event: &mut impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        if !self.line.is_empty() {
            self.handle_line(on_event)?;
        }
        if !self.data.is_empty() {
            self.emit(on_event)?;
        }
        Ok(())
    }

    fn handle_line(
        &mut self,
        on_event: &mut impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        let mut line = std::mem::take(&mut self.line);
        if line.ends_with(b"\r") {
            line.pop();
        }
        if line.is_empty() {
            if !self.data.is_empty() {
                self.emit(on_event)?;
            }
            return Ok(());
        }
        if line.starts_with(b":") {
            return Ok(());
        }
        if line == b"data" || line.starts_with(b"data:") {
            let mut value = if line == b"data" {
                &line[4..]
            } else {
                &line[5..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let required = self
                .data
                .len()
                .saturating_add(value.len())
                .saturating_add(usize::from(!self.data.is_empty()));
            if required > super::MAX_SSE_EVENT_BYTES {
                return Err(ProviderError::malformed_response(
                    "provider SSE event exceeds the bounded event size",
                ));
            }
            if !self.data.is_empty() {
                self.data.push(b'\n');
            }
            self.data.extend_from_slice(value);
        } else if line == b"event" || line.starts_with(b"event:") {
            let mut value = if line == b"event" {
                &line[5..]
            } else {
                &line[6..]
            };
            if value.starts_with(b" ") {
                value = &value[1..];
            }
            let value = std::str::from_utf8(value).map_err(|_| {
                ProviderError::malformed_response("provider SSE event name is not UTF-8")
            })?;
            self.event_name = Some(value.to_owned());
        }
        Ok(())
    }

    fn emit(
        &mut self,
        on_event: &mut impl FnMut(Option<&str>, &[u8]) -> Result<(), ProviderError>,
    ) -> Result<(), ProviderError> {
        self.events = self.events.saturating_add(1);
        if self.events > super::MAX_SSE_EVENTS {
            return Err(ProviderError::malformed_response(
                "provider SSE stream exceeds the bounded event count",
            ));
        }
        let data = std::mem::take(&mut self.data);
        let event_name = self.event_name.take();
        on_event(event_name.as_deref(), &data)
    }
}

pub(crate) fn append_content(content: &mut String, text: &str) -> Result<(), ProviderError> {
    if content.len().saturating_add(text.len()) > MAX_ASSISTANT_CONTENT_BYTES {
        return Err(ProviderError::malformed_response(
            "provider response content exceeds the bounded response size",
        ));
    }
    content.push_str(text);
    Ok(())
}

/// Parse a request-side tool-call argument string into a JSON object. An empty
/// string means "no arguments" and maps to `{}`; anything else must be an
/// object because every target API requires object input.
pub(crate) fn parse_arguments(
    arguments: &str,
    context: &str,
) -> Result<Map<String, Value>, ProviderError> {
    if arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
        return Err(ProviderError::invalid_request(format!(
            "{context} arguments exceed the bounded argument size"
        )));
    }
    if arguments.trim().is_empty() {
        return Ok(Map::new());
    }
    let value: Value = serde_json::from_str(arguments).map_err(|error| {
        ProviderError::invalid_request(format!("{context} arguments are not valid JSON: {error}"))
    })?;
    match value {
        Value::Object(object) => Ok(object),
        _ => Err(ProviderError::invalid_request(format!(
            "{context} arguments must be a JSON object"
        ))),
    }
}

/// Serialize a response-side JSON value as compact tool arguments. The value
/// must be an object; callers map the returned `InvalidRequest` to malformed.
pub(crate) fn serialize_object(value: &Value, context: &str) -> Result<String, ProviderError> {
    if !value.is_object() {
        return Err(ProviderError::invalid_request(format!(
            "{context} must be a JSON object"
        )));
    }
    let encoded = serde_json::to_string(value).map_err(|error| {
        ProviderError::new(
            ProviderErrorKind::Internal,
            format!("cannot encode {context}: {error}"),
        )
    })?;
    if encoded.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
        return Err(ProviderError::invalid_request(format!(
            "{context} exceeds the bounded argument size"
        )));
    }
    Ok(encoded)
}

pub(crate) fn as_malformed(error: ProviderError) -> ProviderError {
    ProviderError::malformed_response(error.message)
}

pub(crate) fn push_tool_call(
    calls: &mut Vec<ProviderToolCall>,
    total_argument_bytes: &mut usize,
    seen_ids: &mut BTreeSet<String>,
    call: ProviderToolCall,
) -> Result<(), ProviderError> {
    if calls.len() >= MAX_PROVIDER_TOOL_CALLS {
        return Err(ProviderError::malformed_response(
            "provider response exceeds the bounded tool-call count",
        ));
    }
    validate_tool_call(&call, calls.len(), total_argument_bytes, seen_ids)
        .map_err(|error| ProviderError::malformed_response(error.message))?;
    calls.push(call);
    Ok(())
}

/// Lenient numeric read for usage blocks: a missing, null, or wrongly typed counter is `None`.
/// Usage is ancillary metadata, so this never produces a provider error.
pub(crate) fn usage_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64)
}

// ── registry integration ────────────────────────────────────────────────────

pub fn validate_anthropic_route(route: &ProviderRoute) -> Result<(), AppError> {
    require_loopback_base_url(route, "anthropic")
}

pub fn validate_gemini_route(route: &ProviderRoute) -> Result<(), AppError> {
    require_loopback_base_url(route, "gemini")
}

pub fn validate_ollama_route(route: &ProviderRoute) -> Result<(), AppError> {
    match route.base_url.as_deref() {
        Some(base_url) => ModeEndpoint::parse(base_url)
            .map(|_| ())
            .map_err(AppError::from),
        None => Ok(()),
    }
}

fn require_loopback_base_url(route: &ProviderRoute, provider: &str) -> Result<(), AppError> {
    let base_url = route.base_url.as_deref().ok_or_else(|| {
        AppError::Provider(format!(
            "{provider} provider requires a loopback base URL in this build"
        ))
    })?;
    ModeEndpoint::parse(base_url)
        .map(|_| ())
        .map_err(AppError::from)
}

pub fn validate_openai_responses_route(route: &ProviderRoute) -> Result<(), AppError> {
    require_loopback_base_url(route, "openai-responses")
}

pub fn validate_bedrock_route(route: &ProviderRoute) -> Result<(), AppError> {
    require_loopback_base_url(route, "bedrock")
}

pub fn validate_vertex_route(route: &ProviderRoute) -> Result<(), AppError> {
    require_loopback_base_url(route, "vertex")
}

pub fn validate_azure_foundry_route(route: &ProviderRoute) -> Result<(), AppError> {
    let base_url = resolve_azure_foundry_base_url(route)?;
    parse_azure_foundry_base_url(&base_url)
        .map(|_| ())
        .map_err(AppError::from)
}

/// Azure Foundry is an opt-in registry entry: the six-name deterministic
/// default registry contract is asserted by existing callers, matching Bedrock
/// and Vertex which also expose validators/builders without joining the
/// default set. Use this helper to register `azure-foundry` on a custom
/// registry.
pub fn build_azure_foundry_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    validate_azure_foundry_route(route)?;
    let base_url = resolve_azure_foundry_base_url(route)?;
    let credential = resolve_mode_credential(route, &["AZURE_FOUNDRY_API_KEY"])?;
    let api_key = credential
        .map(|credential| credential.key.expose().to_owned())
        .ok_or_else(|| AppError::Provider(azure_foundry::API_KEY_REFUSAL.to_owned()))?;
    Ok(Box::new(
        ApiModeProvider::new(ApiMode::AzureFoundry, base_url, route.model.clone())
            .with_api_key(api_key),
    ))
}

fn resolve_azure_foundry_base_url(route: &ProviderRoute) -> Result<String, AppError> {
    route
        .base_url
        .clone()
        .or_else(|| std::env::var("AZURE_FOUNDRY_BASE_URL").ok())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| AppError::Provider(azure_foundry::BASE_URL_REFUSAL.to_owned()))
}

/// Parse an Azure Foundry base URL, accepting the documented legacy
/// `?api-version=` form and stripping a v1 suffix before the deployment path is
/// joined.
fn parse_azure_foundry_base_url(raw: &str) -> Result<(String, Option<String>), ProviderError> {
    let raw = raw.trim();
    if raw.contains('#') {
        return Err(ProviderError::invalid_request(
            "azure foundry base URL contains unsupported components",
        ));
    }
    let (base, query) = match raw.split_once('?') {
        Some((base, query)) => (base, Some(query)),
        None => (raw, None),
    };
    let mut api_version = None;
    if let Some(query) = query {
        if query.is_empty() || query.contains('?') {
            return Err(ProviderError::invalid_request(
                "azure foundry base URL contains unsupported query parameters",
            ));
        }
        for pair in query.split('&') {
            let Some((key, value)) = pair.split_once('=') else {
                return Err(ProviderError::invalid_request(
                    "azure foundry base URL contains unsupported query parameters",
                ));
            };
            if key != "api-version" || api_version.is_some() {
                return Err(ProviderError::invalid_request(
                    "azure foundry base URL contains unsupported query parameters",
                ));
            }
            azure_foundry::validate_api_version(value)?;
            api_version = Some(value.to_owned());
        }
    }
    let base = base.trim_end_matches('/');
    let base = base.strip_suffix("/v1").unwrap_or(base);
    ModeEndpoint::parse(base)?;
    Ok((base.to_owned(), api_version))
}

pub fn build_anthropic_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    build_mode_provider(
        route,
        ApiMode::AnthropicMessages,
        None,
        &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ],
        true,
        true,
    )
}

pub fn build_gemini_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    build_mode_provider(
        route,
        ApiMode::GoogleGenerate,
        None,
        &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        true,
        false,
    )
}

pub fn build_ollama_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    build_mode_provider(
        route,
        ApiMode::Ollama,
        Some("http://127.0.0.1:11434"),
        &[],
        false,
        false,
    )
}

pub fn build_openai_responses_provider(
    route: &ProviderRoute,
) -> Result<Box<dyn Provider>, AppError> {
    build_mode_provider(
        route,
        ApiMode::OpenAiResponses,
        None,
        &["OPENAI_API_KEY"],
        true,
        false,
    )
}

/// Bedrock uses the AWS credential chain, not a provider API key. Only the
/// environment pair is supported by this build; every other oracle source
/// (profile/SSO/instance role) refuses with the oracle's exact text.
pub fn build_bedrock_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    let base_url = bedrock_base_url(route)?;
    let credentials = BedrockCredentials::from_env()
        .ok_or_else(|| AppError::Provider(bedrock::CREDENTIALS_REFUSAL.to_owned()))?;
    Ok(Box::new(
        ApiModeProvider::new(ApiMode::BedrockConverse, base_url, route.model.clone())
            .with_bedrock_credentials(credentials),
    ))
}

/// Vertex requires an externally minted OAuth access token. Missing
/// credentials refuse with the oracle's exact text instead of falling back.
pub fn build_vertex_provider(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    validate_vertex_route(route)?;
    let base_url = require_base_url(route, ApiMode::Vertex)?;
    let credential = resolve_mode_credential(route, &["VERTEX_ACCESS_TOKEN"])?;
    let token =
        credential.ok_or_else(|| AppError::Provider(vertex::CREDENTIALS_REFUSAL.to_owned()))?;
    Ok(Box::new(
        ApiModeProvider::new(ApiMode::Vertex, base_url, route.model.clone())
            .with_api_key(token.key.expose().to_owned()),
    ))
}

fn bedrock_base_url(route: &ProviderRoute) -> Result<String, AppError> {
    validate_bedrock_route(route)?;
    require_base_url(route, ApiMode::BedrockConverse)
}

fn require_base_url(route: &ProviderRoute, mode: ApiMode) -> Result<String, AppError> {
    route.base_url.clone().ok_or_else(|| {
        AppError::Provider(format!(
            "{} provider requires a base URL in this build",
            mode.as_str()
        ))
    })
}

fn build_mode_provider(
    route: &ProviderRoute,
    mode: ApiMode,
    default_base_url: Option<&str>,
    env_keys: &[&str],
    key_required: bool,
    prompt_cache: bool,
) -> Result<Box<dyn Provider>, AppError> {
    let base_url = route
        .base_url
        .clone()
        .or_else(|| default_base_url.map(str::to_owned))
        .ok_or_else(|| {
            AppError::Provider(format!(
                "{} provider requires a base URL in this build",
                mode.as_str()
            ))
        })?;
    let credential = resolve_mode_credential(route, env_keys)?;
    let provider =
        ApiModeProvider::new(mode, base_url, route.model.clone()).with_prompt_cache(prompt_cache);
    match credential {
        Some(credential) => Ok(Box::new(
            provider.with_api_key(credential.key.expose().to_owned()),
        )),
        None if key_required => Err(AppError::from(auth::AuthError::missing_credential(
            &route.provider,
            env_keys,
        ))),
        None => Ok(Box::new(provider)),
    }
}

fn resolve_mode_credential(
    route: &ProviderRoute,
    env_keys: &[&str],
) -> Result<Option<auth::ResolvedCredential>, AppError> {
    let home = ProfileHome::resolve(None).ok();
    let config_value = match home.as_ref() {
        Some(home) => Some(config::load(home, false)?),
        None => None,
    };
    let store = home.as_ref().map(|home| auth::AuthFileStore { home });
    let env = auth::ProcessEnv;
    auth::resolve_credential(&auth::CredentialRequest {
        provider: &route.provider,
        explicit_api_key: None,
        config: config_value.as_ref(),
        env_names: env_keys,
        env: &env,
        store: store
            .as_ref()
            .map(|store| store as &dyn auth::StoredCredentialSource),
    })
    .map_err(AppError::from)
}

/// Azure AI Foundry / Azure OpenAI deployment route encoders.
///
/// API-key mode authenticates with the `api-key` header (not Bearer), targets
/// `/openai/deployments/<model>/chat/completions?api-version=<version>`, and
/// speaks the OpenAI chat completions JSON/SSE wire format.
pub mod azure_foundry {
    use super::{
        encode_openai_chat, parse_json_completion, parse_streaming_sse, validate_model,
        CompletionMode, DeltaSink, ModeRequest, ProviderError, ProviderMessage, ProviderResponse,
    };
    use crate::provider::{parse_streaming_sse_reader, parse_streaming_sse_with_sink};
    use serde_json::Value;

    /// Default Azure OpenAI data-plane API version.
    pub const API_VERSION: &str = "2025-04-01-preview";
    pub const AZURE_FOUNDRY_API_VERSION: &str = API_VERSION;

    /// Oracle refusal (`hermes_cli/runtime_provider_backends.py#_azure_foundry_api_key`).
    pub const API_KEY_REFUSAL: &str = "Azure Foundry requires an API key. Set AZURE_FOUNDRY_API_KEY in ~/.hermes/.env or run 'hermes model' to configure. To use keyless Microsoft Entra ID auth instead, set model.auth_mode: entra_id in config.yaml (or pick 'Microsoft Entra ID' in 'hermes model').";
    pub const AZURE_FOUNDRY_API_KEY_REFUSAL: &str = API_KEY_REFUSAL;

    /// Oracle refusal (`hermes_cli/runtime_provider_backends.py#_resolve_azure_foundry_runtime`).
    pub const BASE_URL_REFUSAL: &str = "Azure Foundry requires a base URL. Set it via 'hermes model' or the AZURE_FOUNDRY_BASE_URL environment variable.";
    pub const AZURE_FOUNDRY_BASE_URL_REFUSAL: &str = BASE_URL_REFUSAL;

    /// Refuse a missing or blank Azure Foundry API key with the exact oracle text.
    pub fn require_api_key(api_key: Option<&str>) -> Result<&str, ProviderError> {
        api_key
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .ok_or_else(|| ProviderError::invalid_request(API_KEY_REFUSAL))
    }

    /// Validate an Azure deployment path segment and API version.
    pub fn validate_deployment_segment(model: &str) -> Result<&str, ProviderError> {
        if !model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
        {
            return Err(ProviderError::invalid_request(
                "azure foundry model id contains characters that cannot appear in a request path",
            ));
        }
        Ok(model)
    }

    pub fn validate_api_version(value: &str) -> Result<&str, ProviderError> {
        if value.is_empty()
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_'))
        {
            return Err(ProviderError::invalid_request(
                "azure foundry api-version contains invalid characters",
            ));
        }
        Ok(value)
    }

    /// Absolute deployment path using the default API version.
    pub fn request_path(model: &str, _streaming: bool) -> Result<String, ProviderError> {
        validate_model(model)?;
        request_path_with_api_version(model, API_VERSION)
    }

    /// Absolute deployment path with an explicit `api-version` query value.
    pub fn request_path_with_api_version(
        model: &str,
        api_version: &str,
    ) -> Result<String, ProviderError> {
        validate_model(model)?;
        let deployment = validate_deployment_segment(model)?;
        let api_version = validate_api_version(api_version)?;
        Ok(format!(
            "/openai/deployments/{deployment}/chat/completions?api-version={api_version}"
        ))
    }

    #[derive(Debug, Clone, Copy)]
    pub struct AzureFoundryRequest<'a> {
        pub model: &'a str,
        pub messages: &'a [ProviderMessage],
        pub tools: &'a [Value],
        pub system: Option<&'a str>,
        pub max_tokens: u32,
        pub stream: bool,
    }

    /// Azure Foundry speaks the OpenAI chat body; `max_tokens` is explicit when
    /// the configured budget is non-zero, matching the Vertex encoder.
    pub fn encode_request(request: &AzureFoundryRequest<'_>) -> Result<Value, ProviderError> {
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
}
