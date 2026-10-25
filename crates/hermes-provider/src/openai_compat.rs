//! OpenAI-compatible chat completions over HTTP.
//!
//! The API key is read from the environment on each call and is never stored
//! on the provider. Error text is redacted and HTTP error bodies are capped
//! so a credential or an error page cannot land in a transcript.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use hermes_transport::provider_wire::{
    validate_message_transcript, ApiMode, Extensions, JsonValue, MessageRole, ProviderError,
    ProviderMessage, ProviderRequest, ProviderResponse, ProviderToolCall, ProviderUsage,
    ToolDefinition, WireError,
};
use serde_json::{Map, Value};

use crate::{ChatProvider, ProviderCallError, ProviderConfig};

const FUNCTION_TYPE: &str = "function";
const MAX_ERROR_BODY_BYTES: usize = 4096;
const MAX_RETRIES: u32 = 2;
const BACKOFF_BASE_MS: u64 = 50;
const BACKOFF_CAP_MS: u64 = 200;
const REDACTED: &str = "[REDACTED]";

/// HTTP client for an OpenAI-compatible `POST /chat/completions` endpoint.
pub struct OpenAiCompatProvider {
    config: ProviderConfig,
    client: reqwest::Client,
}

impl OpenAiCompatProvider {
    /// Build a client that speaks `{base_url}/chat/completions`.
    ///
    /// The API key is not read here. It is resolved from `api_key_env` on
    /// each [`ChatProvider::complete`] call.
    pub fn new(config: ProviderConfig) -> Result<Self, ProviderCallError> {
        if config.base_url.trim().is_empty() {
            return Err(ProviderCallError::Configuration(
                "base_url must not be empty".to_string(),
            ));
        }
        if config.model.trim().is_empty() {
            return Err(ProviderCallError::Configuration(
                "model must not be empty".to_string(),
            ));
        }
        if config.api_key_env.trim().is_empty() {
            return Err(ProviderCallError::Configuration(
                "api_key_env must not be empty".to_string(),
            ));
        }
        // Validate the URL now so a bad base fails before the first call.
        endpoint_url(&config.base_url)?;

        // reqwest's default policy retries HTTP/2 protocol nacks. Disable it
        // so the cap below is the only retry this client performs. Direct
        // connections keep the bearer token off any ambient proxy.
        let client = reqwest::Client::builder()
            .timeout(config.timeout)
            .connect_timeout(config.timeout)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .pool_max_idle_per_host(0)
            .pool_idle_timeout(None::<Duration>)
            .http1_only()
            .build()
            .map_err(|error| {
                ProviderCallError::Configuration(format!("http client could not be built: {error}"))
            })?;

        Ok(Self { config, client })
    }
}

impl fmt::Debug for OpenAiCompatProvider {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatProvider")
            .field("base_url", &self.config.base_url)
            .field("api_key_env", &self.config.api_key_env)
            .field("model", &self.config.model)
            .field("timeout", &self.config.timeout)
            .finish()
    }
}

#[async_trait]
impl ChatProvider for OpenAiCompatProvider {
    fn route_name(&self) -> String {
        format!("openai-compat:{}", self.config.model)
    }

    async fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderCallError> {
        let api_key = read_api_key(&self.config.api_key_env)?;
        let url = endpoint_url(&self.config.base_url)?;
        let payload = project_request(&self.config, &request)?;
        let mut retries_used = 0u32;

        loop {
            match self
                .send_once(&url, &api_key, &payload, &request.api_mode)
                .await
            {
                Ok(response) => return Ok(response),
                Err(attempt) if attempt.retryable && retries_used < MAX_RETRIES => {
                    retries_used += 1;
                    tokio::time::sleep(backoff(retries_used)).await;
                }
                Err(attempt) => return Err(attempt.error),
            }
        }
    }
}

struct Attempt {
    error: ProviderCallError,
    retryable: bool,
}

impl OpenAiCompatProvider {
    async fn send_once(
        &self,
        url: &reqwest::Url,
        api_key: &str,
        payload: &Value,
        api_mode: &ApiMode,
    ) -> Result<ProviderResponse, Attempt> {
        let response = match self
            .client
            .post(url.clone())
            .bearer_auth(api_key)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(reqwest::header::ACCEPT, "application/json")
            .header(reqwest::header::CONNECTION, "close")
            .json(payload)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return Err(Attempt {
                    retryable: is_connection_failure(&error),
                    error: ProviderCallError::Transport(sanitize(&error.to_string(), api_key)),
                });
            }
        };

        let status = response.status();
        if !status.is_success() {
            let body = match response.bytes().await {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) => error.to_string(),
            };
            let status_code = status.as_u16();
            return Err(Attempt {
                retryable: is_retryable_status(status_code),
                error: ProviderCallError::Http {
                    status: status_code,
                    body: sanitize(&body, api_key),
                },
            });
        }

        let body = match response.bytes().await {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(error) => {
                return Err(Attempt {
                    // A dropped body after HTTP 200 is not retried: the
                    // completion may already have been accepted upstream.
                    retryable: false,
                    error: ProviderCallError::Transport(sanitize(&error.to_string(), api_key)),
                });
            }
        };

        match decode_completion(&body, &self.config, api_mode, api_key) {
            Ok(response) => Ok(response),
            Err(error) => Err(Attempt {
                retryable: false,
                error: redact_call_error(error, api_key),
            }),
        }
    }
}

fn read_api_key(name: &str) -> Result<String, ProviderCallError> {
    if name.trim().is_empty() {
        return Err(ProviderCallError::Configuration(
            "api_key_env must not be empty".to_string(),
        ));
    }

    let value = match std::env::var(name) {
        Ok(value) => value,
        Err(std::env::VarError::NotPresent) => {
            return Err(missing_credential(name));
        }
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err(ProviderCallError::Configuration(format!(
                "environment variable {name} is not valid text"
            )));
        }
    };

    if value.trim().is_empty() {
        return Err(missing_credential(name));
    }
    if !value
        .bytes()
        .all(|byte| matches!(byte, b'\t' | b' ' | 33..=126))
    {
        return Err(ProviderCallError::Configuration(format!(
            "environment variable {name} contains invalid characters"
        )));
    }
    Ok(value)
}

fn missing_credential(name: &str) -> ProviderCallError {
    ProviderCallError::Configuration(format!("environment variable {name} is unset"))
}

fn endpoint_url(base_url: &str) -> Result<reqwest::Url, ProviderCallError> {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ProviderCallError::Configuration(
            "base_url must not be empty".to_string(),
        ));
    }
    reqwest::Url::parse(&format!("{trimmed}/chat/completions"))
        .map_err(|_| ProviderCallError::Configuration("base_url is not a valid URL".to_string()))
}

fn project_request(
    config: &ProviderConfig,
    request: &ProviderRequest,
) -> Result<Value, ProviderCallError> {
    validate_message_transcript(&request.messages)?;
    let messages = request
        .messages
        .iter()
        .map(project_message)
        .collect::<Result<Vec<_>, _>>()?;

    let mut body = Map::new();
    body.insert("model".to_string(), Value::String(config.model.clone()));
    body.insert("messages".to_string(), Value::Array(messages));
    body.insert("stream".to_string(), Value::Bool(false));
    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(project_tool)
            .collect::<Result<Vec<_>, _>>()?;
        body.insert("tools".to_string(), Value::Array(tools));
    }
    Ok(Value::Object(body))
}

fn project_message(message: &ProviderMessage) -> Result<Value, ProviderCallError> {
    let mut object = Map::new();
    object.insert(
        "role".to_string(),
        Value::String(message.role.as_str().to_string()),
    );
    object.insert("content".to_string(), wire_to_json(&message.content)?);
    if let Some(name) = &message.name {
        if !name.is_empty() {
            object.insert("name".to_string(), Value::String(name.clone()));
        }
    }
    if message.role == MessageRole::Tool {
        if let Some(tool_call_id) = &message.tool_call_id {
            object.insert(
                "tool_call_id".to_string(),
                Value::String(tool_call_id.clone()),
            );
        }
    }
    if !message.tool_calls.is_empty() {
        let calls = message
            .tool_calls
            .iter()
            .map(project_tool_call)
            .collect::<Result<Vec<_>, _>>()?;
        object.insert("tool_calls".to_string(), Value::Array(calls));
    }
    Ok(Value::Object(object))
}

fn project_tool_call(call: &ProviderToolCall) -> Result<Value, ProviderCallError> {
    // OpenAI requires `function.arguments` to be a JSON string, not an object.
    let arguments = serde_json::to_string(&call.arguments)
        .map_err(|error| ProviderCallError::Wire(WireError::Serialization(error.to_string())))?;
    let mut function = Map::new();
    function.insert("name".to_string(), Value::String(call.name.clone()));
    function.insert("arguments".to_string(), Value::String(arguments));

    let mut object = Map::new();
    object.insert("id".to_string(), Value::String(call.id.clone()));
    object.insert("type".to_string(), Value::String(FUNCTION_TYPE.to_string()));
    object.insert("function".to_string(), Value::Object(function));
    Ok(Value::Object(object))
}

fn project_tool(tool: &ToolDefinition) -> Result<Value, ProviderCallError> {
    if tool.name.trim().is_empty() {
        return Err(ProviderCallError::Wire(WireError::Invalid(
            "tool definition name must not be empty".to_string(),
        )));
    }
    let mut function = Map::new();
    function.insert("name".to_string(), Value::String(tool.name.clone()));
    if let Some(description) = &tool.description {
        function.insert(
            "description".to_string(),
            Value::String(description.clone()),
        );
    }
    function.insert("parameters".to_string(), wire_to_json(&tool.parameters)?);

    let mut object = Map::new();
    object.insert("type".to_string(), Value::String(FUNCTION_TYPE.to_string()));
    object.insert("function".to_string(), Value::Object(function));
    Ok(Value::Object(object))
}

fn wire_to_json(value: &JsonValue) -> Result<Value, ProviderCallError> {
    serde_json::to_value(value)
        .map_err(|error| ProviderCallError::Wire(WireError::Serialization(error.to_string())))
}

fn decode_completion(
    body: &str,
    config: &ProviderConfig,
    api_mode: &ApiMode,
    api_key: &str,
) -> Result<ProviderResponse, ProviderCallError> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        ProviderCallError::Decode(format!(
            "chat completion JSON is malformed: {error}; body {}",
            preview(body)
        ))
    })?;
    let Some(object) = value.as_object() else {
        return Err(ProviderCallError::Decode(format!(
            "chat completion must be a JSON object; body {}",
            preview(body)
        )));
    };

    if let Some(error) = provider_reported_error(object) {
        let mut response =
            ProviderResponse::failure(api_mode.clone(), redact_provider_error(error, api_key));
        if let Some(model) = object.get("model").and_then(Value::as_str) {
            if !model.trim().is_empty() {
                response.model = Some(sanitize(model, api_key));
            }
        }
        return Ok(response);
    }

    let choices = match object.get("choices") {
        Some(Value::Array(choices)) if !choices.is_empty() => choices,
        Some(Value::Array(_)) => {
            return Err(ProviderCallError::Decode(
                "chat completion contained no choices".to_string(),
            ));
        }
        Some(_) => {
            return Err(ProviderCallError::Decode(
                "chat completion choices must be an array".to_string(),
            ));
        }
        None => {
            return Err(ProviderCallError::Decode(
                "chat completion is missing choices".to_string(),
            ));
        }
    };

    let choice = choices[0]
        .as_object()
        .ok_or_else(|| ProviderCallError::Decode("choice must be a JSON object".to_string()))?;
    let message = choice
        .get("message")
        .ok_or_else(|| ProviderCallError::Decode("choice is missing message".to_string()))?;
    let assistant = decode_assistant_message(message)?;
    let model = sanitize(
        object
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .unwrap_or(config.model.as_str()),
        api_key,
    );

    let mut response = ProviderResponse::success(api_mode.clone(), model, vec![assistant]);
    response.usage = decode_usage(object.get("usage"));
    Ok(response)
}

fn provider_reported_error(object: &Map<String, Value>) -> Option<ProviderError> {
    match object.get("error") {
        Some(Value::Null) | None => None,
        Some(value) => Some(provider_error_from_value(value)),
    }
}

fn provider_error_from_value(value: &Value) -> ProviderError {
    match value {
        Value::String(message) => ProviderError::new(nonempty_message(message)),
        Value::Object(object) => {
            let message = object
                .get("message")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|message| !message.is_empty())
                .unwrap_or("provider reported an error");
            let mut error = ProviderError::new(nonempty_message(message));
            error.code = scalar_code(object.get("code"));
            error.kind = object
                .get("type")
                .and_then(Value::as_str)
                .filter(|kind| !kind.trim().is_empty())
                .map(|kind| bound_text(kind.trim()));
            error
        }
        other => ProviderError::new(nonempty_message(&format!(
            "provider reported an error: {other}"
        ))),
    }
}

fn nonempty_message(message: &str) -> String {
    let bounded = bound_text(message.trim());
    if bounded.is_empty() {
        "provider reported an error".to_string()
    } else {
        bounded
    }
}

fn scalar_code(value: Option<&Value>) -> Option<String> {
    match value {
        Some(Value::String(code)) if !code.trim().is_empty() => Some(bound_text(code.trim())),
        Some(Value::Number(code)) => Some(code.to_string()),
        _ => None,
    }
}

fn decode_assistant_message(value: &Value) -> Result<ProviderMessage, ProviderCallError> {
    let object = value.as_object().ok_or_else(|| {
        ProviderCallError::Decode("assistant message must be a JSON object".to_string())
    })?;
    let content = match object.get("content") {
        Some(content) if !content.is_null() => json_to_wire(content),
        _ => JsonValue::Null,
    };
    let tool_calls = match object.get("tool_calls") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(calls)) => calls
            .iter()
            .map(decode_tool_call)
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(ProviderCallError::Decode(
                "tool_calls must be an array".to_string(),
            ));
        }
    };

    Ok(ProviderMessage {
        role: parse_role(object.get("role").and_then(Value::as_str)),
        content,
        name: None,
        tool_calls,
        tool_call_id: None,
        is_error: false,
        extensions: Extensions::new(),
    })
}

fn decode_tool_call(value: &Value) -> Result<ProviderToolCall, ProviderCallError> {
    let object = value
        .as_object()
        .ok_or_else(|| ProviderCallError::Decode("tool call must be a JSON object".to_string()))?;
    let id = required_string(object, "id")?;
    if let Some(kind) = object.get("type").and_then(Value::as_str) {
        if kind != FUNCTION_TYPE {
            return Err(ProviderCallError::Decode(format!(
                "unsupported tool call type: {kind}"
            )));
        }
    }
    let function = object
        .get("function")
        .and_then(Value::as_object)
        .ok_or_else(|| ProviderCallError::Decode("tool call is missing function".to_string()))?;
    let name = required_string(function, "name")?;
    let arguments_value = function
        .get("arguments")
        .ok_or_else(|| ProviderCallError::Decode("tool call is missing arguments".to_string()))?;
    if id.trim().is_empty() || name.trim().is_empty() {
        return Err(ProviderCallError::Decode(
            "tool call id and name must not be empty".to_string(),
        ));
    }
    Ok(ProviderToolCall::new(
        id,
        name,
        decode_arguments(arguments_value),
    ))
}

fn required_string(object: &Map<String, Value>, field: &str) -> Result<String, ProviderCallError> {
    match object.get(field) {
        Some(Value::String(value)) => Ok(value.clone()),
        Some(_) => Err(ProviderCallError::Decode(format!(
            "field {field} must be a string"
        ))),
        None => Err(ProviderCallError::Decode(format!("missing field {field}"))),
    }
}

fn decode_arguments(value: &Value) -> JsonValue {
    match value {
        Value::String(raw) => serde_json::from_str::<JsonValue>(raw)
            .unwrap_or_else(|_| JsonValue::String(raw.clone())),
        other => json_to_wire(other),
    }
}

fn json_to_wire(value: &Value) -> JsonValue {
    match value {
        Value::Null => JsonValue::Null,
        Value::Bool(item) => JsonValue::Bool(*item),
        Value::Number(number) => JsonValue::Number(number.to_string()),
        Value::String(item) => JsonValue::String(item.clone()),
        Value::Array(items) => JsonValue::Array(items.iter().map(json_to_wire).collect()),
        Value::Object(map) => {
            let mut object = std::collections::BTreeMap::new();
            for (key, item) in map {
                object.insert(key.clone(), json_to_wire(item));
            }
            JsonValue::Object(object)
        }
    }
}

fn decode_usage(value: Option<&Value>) -> Option<ProviderUsage> {
    let object = value?.as_object()?;
    let input_tokens = lookup_u64(object, "prompt_tokens");
    let output_tokens = lookup_u64(object, "completion_tokens");
    let total_tokens =
        lookup_u64(object, "total_tokens").or_else(|| match (input_tokens, output_tokens) {
            (Some(input), Some(output)) => Some(input.saturating_add(output)),
            _ => None,
        });
    if input_tokens.is_none() && output_tokens.is_none() && total_tokens.is_none() {
        return None;
    }
    Some(ProviderUsage {
        input_tokens,
        output_tokens,
        total_tokens,
        extensions: Extensions::new(),
    })
}

fn lookup_u64(object: &Map<String, Value>, key: &str) -> Option<u64> {
    match object.get(key)? {
        Value::Number(number) => number.as_u64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn parse_role(value: Option<&str>) -> MessageRole {
    match value {
        Some("system") => MessageRole::System,
        Some("user") => MessageRole::User,
        Some("assistant") | None => MessageRole::Assistant,
        Some("tool") => MessageRole::Tool,
        Some("developer") => MessageRole::Developer,
        Some(other) => MessageRole::Custom(other.to_string()),
    }
}

fn is_retryable_status(status: u16) -> bool {
    status == 429 || (500..600).contains(&status)
}

fn is_connection_failure(error: &reqwest::Error) -> bool {
    !error.is_timeout() && (error.is_connect() || error.is_request())
}

fn backoff(retry_number: u32) -> Duration {
    let shift = retry_number.saturating_sub(1).min(4);
    let millis = BACKOFF_BASE_MS
        .saturating_mul(1_u64 << shift)
        .min(BACKOFF_CAP_MS);
    Duration::from_millis(millis)
}

fn redact(text: &str, secret: &str) -> String {
    if secret.is_empty() {
        text.to_string()
    } else {
        text.replace(secret, REDACTED)
    }
}

fn sanitize(text: &str, secret: &str) -> String {
    bound_text(&redact(text, secret))
}

fn redact_call_error(error: ProviderCallError, secret: &str) -> ProviderCallError {
    match error {
        ProviderCallError::Transport(message) => {
            ProviderCallError::Transport(sanitize(&message, secret))
        }
        ProviderCallError::Http { status, body } => ProviderCallError::Http {
            status,
            body: sanitize(&body, secret),
        },
        ProviderCallError::Decode(message) => ProviderCallError::Decode(sanitize(&message, secret)),
        ProviderCallError::Wire(WireError::Invalid(message)) => {
            ProviderCallError::Wire(WireError::Invalid(sanitize(&message, secret)))
        }
        ProviderCallError::Wire(WireError::Serialization(message)) => {
            ProviderCallError::Wire(WireError::Serialization(sanitize(&message, secret)))
        }
        ProviderCallError::Configuration(message) => {
            ProviderCallError::Configuration(sanitize(&message, secret))
        }
    }
}

fn redact_provider_error(mut error: ProviderError, secret: &str) -> ProviderError {
    error.message = nonempty_message(&redact(&error.message, secret));
    error.code = error.code.map(|code| sanitize(&code, secret));
    error.kind = error.kind.map(|kind| sanitize(&kind, secret));
    error
}

fn bound_text(text: &str) -> String {
    if text.len() <= MAX_ERROR_BODY_BYTES {
        return text.to_string();
    }
    const SUFFIX: &str = "[truncated]";
    let mut end = MAX_ERROR_BODY_BYTES.saturating_sub(SUFFIX.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut bounded = String::with_capacity(end + SUFFIX.len());
    bounded.push_str(&text[..end]);
    bounded.push_str(SUFFIX);
    bounded
}

fn preview(body: &str) -> String {
    const PREVIEW_BYTES: usize = 180;
    if body.len() <= PREVIEW_BYTES {
        return format!("{body:?}");
    }
    let mut end = PREVIEW_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!("{:?}…", &body[..end])
}
