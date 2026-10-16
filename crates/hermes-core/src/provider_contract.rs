//! Provider-facing projections for the future explicit Hermes agent loop.
//!
//! These types keep provider wire details at the boundary while preserving the
//! normalized tool-call identity used by the loop. The default projection is
//! OpenAI-compatible (`type=function`, `function.name`, stringified JSON
//! `function.arguments`), but the normalized [`ToolCall`] remains provider
//! neutral.

use crate::tool_contract::{
    canonical_json, deserialize_bounded_identifier, deserialize_bounded_option_identifier,
    deserialize_bounded_option_text, deserialize_bounded_text, validate_metadata, ContractError,
    ResultMetadata, ToolCall, ToolDefinition, ToolError, ToolResult, MAX_IDENTIFIER_CHARS,
    MAX_TEXT_CHARS,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_default_metadata(metadata: &ResultMetadata) -> bool {
    *metadata == ResultMetadata::default()
}

fn default_function_type() -> String {
    "function".into()
}

/// The message roles accepted at the provider boundary.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ProviderRole {
    System,
    User,
    Assistant,
    Tool,
}

/// Short alias useful to agent-loop call sites.
pub type Role = ProviderRole;

/// Provider function-call payload. Arguments stay as a bounded wire string
/// until the boundary converts them into a normalized [`ToolCall`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderFunctionCall {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub name: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    pub arguments: String,
}

/// A provider tool-call item with the original provider-issued ID intact.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderToolCallProjection {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub id: String,
    #[serde(rename = "type", default = "default_function_type")]
    pub kind: String,
    pub function: ProviderFunctionCall,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl ProviderToolCallProjection {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<Self, ContractError> {
        let call = ToolCall::new(id, name, arguments)?;
        Self::from_tool_call(&call)
    }

    pub fn from_tool_call(call: &ToolCall) -> Result<Self, ContractError> {
        call.validate()?;
        let projection = Self {
            id: call.id.clone(),
            kind: default_function_type(),
            function: ProviderFunctionCall {
                name: call.name.clone(),
                arguments: canonical_json(&call.arguments)?,
            },
            metadata: call.metadata.clone(),
        };
        projection.validate()?;
        Ok(projection)
    }

    pub fn into_tool_call(self) -> Result<ToolCall, ContractError> {
        self.validate()?;
        let arguments =
            serde_json::from_str::<Value>(&self.function.arguments).map_err(|error| {
                ContractError::MalformedArguments {
                    call_id: self.id.clone(),
                    message: error.to_string(),
                }
            })?;
        let call = ToolCall {
            id: self.id,
            name: self.function.name,
            arguments,
            metadata: self.metadata,
        };
        call.validate()?;
        Ok(call)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if self.kind != "function" {
            return Err(ContractError::EmptyField {
                field: "provider tool call type must be function",
            });
        }
        let call = ToolCall {
            id: self.id.clone(),
            name: self.function.name.clone(),
            arguments: Value::Null,
            metadata: self.metadata.clone(),
        };
        call.validate()?;
        if self.function.arguments.chars().count() > MAX_TEXT_CHARS {
            return Err(ContractError::TextTooLong {
                field: "arguments",
                max_chars: MAX_TEXT_CHARS,
                actual_chars: self.function.arguments.chars().count(),
            });
        }
        Ok(())
    }
}

/// OpenAI-compatible provider tool-definition envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderToolDefinition {
    #[serde(rename = "type", default = "default_function_type")]
    pub kind: String,
    pub function: ToolDefinition,
}

impl From<ToolDefinition> for ProviderToolDefinition {
    fn from(function: ToolDefinition) -> Self {
        Self {
            kind: default_function_type(),
            function,
        }
    }
}

impl ProviderToolDefinition {
    pub fn new(function: ToolDefinition) -> Self {
        function.into()
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if self.kind != "function" {
            return Err(ContractError::EmptyField {
                field: "provider tool definition type must be function",
            });
        }
        self.function.validate()
    }
}

/// A provider conversation message. Tool calls are projected on assistant
/// messages; tool results retain their call ID and structured result metadata.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderMessage {
    pub role: ProviderRole,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_text"
    )]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ProviderToolCallProjection>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_identifier"
    )]
    pub tool_call_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_identifier"
    )]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_metadata")]
    pub result_metadata: ResultMetadata,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_error: Option<ToolError>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl ProviderMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::plain(ProviderRole::System, content.into())
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::plain(ProviderRole::User, content.into())
    }

    pub fn assistant(content: Option<String>, tool_calls: Vec<ProviderToolCallProjection>) -> Self {
        Self {
            role: ProviderRole::Assistant,
            content,
            tool_calls,
            tool_call_id: None,
            name: None,
            result_metadata: ResultMetadata::default(),
            result_error: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn tool(result: ToolResult) -> Result<Self, ContractError> {
        result.validate()?;
        Ok(Self {
            role: ProviderRole::Tool,
            content: Some(result.content),
            tool_calls: Vec::new(),
            tool_call_id: Some(result.tool_call_id),
            name: None,
            result_metadata: result.metadata,
            result_error: result.error,
            metadata: BTreeMap::new(),
        })
    }

    pub fn into_tool_result(&self) -> Result<Option<ToolResult>, ContractError> {
        if self.role != ProviderRole::Tool {
            return Ok(None);
        }
        let Some(tool_call_id) = &self.tool_call_id else {
            return Err(ContractError::EmptyField {
                field: "tool_call_id",
            });
        };
        let result = ToolResult {
            tool_call_id: tool_call_id.clone(),
            content: self.content.clone().unwrap_or_default(),
            is_error: self.result_error.is_some(),
            error: self.result_error.clone(),
            metadata: self.result_metadata.clone(),
        };
        result.validate()?;
        Ok(Some(result))
    }

    fn plain(role: ProviderRole, content: String) -> Self {
        Self {
            role,
            content: Some(content),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            result_metadata: ResultMetadata::default(),
            result_error: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if let Some(content) = &self.content {
            if content.chars().count() > MAX_TEXT_CHARS {
                return Err(ContractError::TextTooLong {
                    field: "content",
                    max_chars: MAX_TEXT_CHARS,
                    actual_chars: content.chars().count(),
                });
            }
        }
        if let Some(tool_call_id) = &self.tool_call_id {
            if tool_call_id.trim().is_empty() {
                return Err(ContractError::EmptyField {
                    field: "tool_call_id",
                });
            }
            if tool_call_id.chars().count() > MAX_IDENTIFIER_CHARS {
                return Err(ContractError::TextTooLong {
                    field: "tool_call_id",
                    max_chars: MAX_IDENTIFIER_CHARS,
                    actual_chars: tool_call_id.chars().count(),
                });
            }
        }
        self.result_metadata.validate()?;
        if let Some(error) = &self.result_error {
            error.validate()?;
        }
        validate_metadata(&self.metadata)?;
        for call in &self.tool_calls {
            call.validate()?;
        }
        Ok(())
    }
}

/// Bounded provider usage counters. Additional vendor counters belong in
/// `metadata`, rather than becoming silently accepted top-level fields.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProviderUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Provider-side error, kept separate from a tool execution error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderError {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub code: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl ProviderError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Result<Self, ContractError> {
        let error = Self {
            code: code.into(),
            message: message.into(),
            retryable,
            status: None,
            metadata: BTreeMap::new(),
        };
        error.validate()?;
        Ok(error)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if self.code.trim().is_empty() {
            return Err(ContractError::EmptyField { field: "code" });
        }
        if self.code.chars().count() > MAX_IDENTIFIER_CHARS {
            return Err(ContractError::TextTooLong {
                field: "code",
                max_chars: MAX_IDENTIFIER_CHARS,
                actual_chars: self.code.chars().count(),
            });
        }
        if self.message.chars().count() > MAX_TEXT_CHARS {
            return Err(ContractError::TextTooLong {
                field: "message",
                max_chars: MAX_TEXT_CHARS,
                actual_chars: self.message.chars().count(),
            });
        }
        validate_metadata(&self.metadata)
    }
}

/// Request envelope passed to a provider adapter.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderRequest {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_identifier"
    )]
    pub request_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_text"
    )]
    pub model: Option<String>,
    pub messages: Vec<ProviderMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ProviderToolDefinition>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl ProviderRequest {
    pub fn new(
        request_id: Option<String>,
        model: Option<String>,
        messages: Vec<ProviderMessage>,
        tools: Vec<ProviderToolDefinition>,
    ) -> Self {
        Self {
            request_id,
            model,
            messages,
            tools,
            max_tokens: None,
            temperature: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if let Some(request_id) = &self.request_id {
            if request_id.trim().is_empty() {
                return Err(ContractError::EmptyField {
                    field: "request_id",
                });
            }
            if request_id.chars().count() > MAX_IDENTIFIER_CHARS {
                return Err(ContractError::TextTooLong {
                    field: "request_id",
                    max_chars: MAX_IDENTIFIER_CHARS,
                    actual_chars: request_id.chars().count(),
                });
            }
        }
        for message in &self.messages {
            message.validate()?;
        }
        for tool in &self.tools {
            tool.validate()?;
        }
        validate_metadata(&self.metadata)?;
        Ok(())
    }
}

/// Response envelope returned by a provider adapter. A response may contain a
/// message, an error, or both diagnostic data and a message; callers should
/// inspect `error` before entering the tool loop.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ProviderResponse {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_identifier"
    )]
    pub response_id: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_text"
    )]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<ProviderMessage>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_text"
    )]
    pub finish_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderError>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

impl ProviderResponse {
    pub fn from_message(
        response_id: Option<String>,
        model: Option<String>,
        message: ProviderMessage,
        finish_reason: Option<String>,
    ) -> Self {
        Self {
            response_id,
            model,
            message: Some(message),
            finish_reason,
            usage: None,
            error: None,
            metadata: BTreeMap::new(),
        }
    }

    pub fn error(
        response_id: Option<String>,
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Result<Self, ContractError> {
        Ok(Self {
            response_id,
            model: None,
            message: None,
            finish_reason: None,
            usage: None,
            error: Some(ProviderError::new(code, message, retryable)?),
            metadata: BTreeMap::new(),
        })
    }

    pub fn tool_calls(&self) -> Result<Vec<ToolCall>, ContractError> {
        let Some(message) = &self.message else {
            return Ok(Vec::new());
        };
        message
            .tool_calls
            .iter()
            .cloned()
            .map(ProviderToolCallProjection::into_tool_call)
            .collect()
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        if let Some(message) = &self.message {
            message.validate()?;
        }
        if let Some(response_id) = &self.response_id {
            if response_id.chars().count() > MAX_IDENTIFIER_CHARS {
                return Err(ContractError::TextTooLong {
                    field: "response_id",
                    max_chars: MAX_IDENTIFIER_CHARS,
                    actual_chars: response_id.chars().count(),
                });
            }
        }
        if let Some(error) = &self.error {
            error.validate()?;
        }
        validate_metadata(&self.metadata)?;
        Ok(())
    }
}
