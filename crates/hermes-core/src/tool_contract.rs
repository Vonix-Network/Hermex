//! Typed contracts for the tool side of an explicit Hermes agent loop.
//!
//! The contracts deliberately keep the wire shape small: tool definitions describe
//! JSON input, calls keep the provider-issued identifier, and results carry one
//! bounded text payload plus structured error/result metadata. Unknown fields are
//! rejected; callers that need extensions should put them in `metadata` or
//! `extensions` explicitly.

use serde::{de::Error as DeError, Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use thiserror::Error;

/// Maximum number of Unicode scalar values in a model/tool text field.
pub const MAX_TEXT_CHARS: usize = 100_000;
/// Maximum number of Unicode scalar values in an identifier or short label.
pub const MAX_IDENTIFIER_CHARS: usize = 512;
/// Maximum number of structured extension entries in result metadata.
pub const MAX_METADATA_ENTRIES: usize = 64;
/// Maximum nesting depth for arbitrary JSON contract values.
pub const MAX_JSON_DEPTH: usize = 32;
/// Maximum number of JSON nodes in one arbitrary contract value.
pub const MAX_JSON_NODES: usize = 4096;
/// Conservative maximum encoded size for one arbitrary contract value.
pub const MAX_JSON_BYTES: usize = 1_000_000;

fn is_false(value: &bool) -> bool {
    !*value
}

fn validate_non_empty(field: &'static str, value: &str) -> Result<(), ContractError> {
    if value.trim().is_empty() {
        return Err(ContractError::EmptyField { field });
    }
    Ok(())
}

fn validate_bounded(
    field: &'static str,
    value: &str,
    max_chars: usize,
) -> Result<(), ContractError> {
    if value.chars().count() > max_chars {
        return Err(ContractError::TextTooLong {
            field,
            max_chars,
            actual_chars: value.chars().count(),
        });
    }
    Ok(())
}

fn validate_json_value(field: &'static str, value: &Value) -> Result<(), ContractError> {
    let mut stack = vec![(value, 0usize)];
    let mut nodes = 0usize;
    let mut estimated_bytes = 0usize;

    while let Some((current, depth)) = stack.pop() {
        if depth > MAX_JSON_DEPTH {
            return Err(ContractError::JsonTooDeep {
                field,
                max_depth: MAX_JSON_DEPTH,
            });
        }
        nodes = nodes.saturating_add(1);
        if nodes > MAX_JSON_NODES {
            return Err(ContractError::JsonTooManyNodes {
                field,
                maximum: MAX_JSON_NODES,
            });
        }

        let local_bytes = match current {
            Value::Null => 4,
            Value::Bool(_) => 5,
            Value::Number(number) => number.to_string().len(),
            Value::String(text) => text.len().saturating_mul(6).saturating_add(2),
            Value::Array(items) => {
                for item in items {
                    stack.push((item, depth.saturating_add(1)));
                }
                items.len().saturating_add(2)
            }
            Value::Object(entries) => {
                for (key, item) in entries {
                    estimated_bytes = estimated_bytes
                        .saturating_add(key.len().saturating_mul(6).saturating_add(4));
                    stack.push((item, depth.saturating_add(1)));
                }
                entries.len().saturating_add(2)
            }
        };
        estimated_bytes = estimated_bytes.saturating_add(local_bytes);
        if estimated_bytes > MAX_JSON_BYTES {
            return Err(ContractError::JsonTooLarge {
                field,
                max_bytes: MAX_JSON_BYTES,
            });
        }
    }
    Ok(())
}

pub(crate) fn deserialize_bounded_json<'de, D>(deserializer: D) -> Result<Value, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    validate_json_value("json value", &value).map_err(D::Error::custom)?;
    Ok(value)
}

pub(crate) fn deserialize_bounded_metadata<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, Value>, D::Error>
where
    D: Deserializer<'de>,
{
    let metadata = BTreeMap::<String, Value>::deserialize(deserializer)?;
    validate_metadata(&metadata).map_err(D::Error::custom)?;
    Ok(metadata)
}

pub(crate) fn deserialize_bounded_text<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    validate_bounded("text", &value, MAX_TEXT_CHARS).map_err(D::Error::custom)?;
    Ok(value)
}

pub(crate) fn deserialize_bounded_option_text<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            validate_bounded("text", &value, MAX_TEXT_CHARS).map_err(D::Error::custom)?;
            Ok(value)
        })
        .transpose()
}

pub(crate) fn deserialize_bounded_identifier<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: Deserializer<'de>,
{
    let value = String::deserialize(deserializer)?;
    validate_non_empty("identifier", &value).map_err(D::Error::custom)?;
    validate_bounded("identifier", &value, MAX_IDENTIFIER_CHARS).map_err(D::Error::custom)?;
    Ok(value)
}

pub(crate) fn deserialize_bounded_option_identifier<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .map(|value| {
            validate_non_empty("identifier", &value).map_err(D::Error::custom)?;
            validate_bounded("identifier", &value, MAX_IDENTIFIER_CHARS)
                .map_err(D::Error::custom)?;
            Ok(value)
        })
        .transpose()
}

/// Errors raised while constructing or projecting a core contract.
#[derive(Debug, Error)]
pub enum ContractError {
    #[error("{field} must not be empty")]
    EmptyField { field: &'static str },
    #[error("{field} exceeds {max_chars} characters (got {actual_chars})")]
    TextTooLong {
        field: &'static str,
        max_chars: usize,
        actual_chars: usize,
    },
    #[error("malformed tool arguments for call {call_id:?}: {message}")]
    MalformedArguments { call_id: String, message: String },
    #[error("metadata has too many entries: {actual} (maximum {maximum})")]
    TooManyMetadataEntries { actual: usize, maximum: usize },
    #[error("{field} exceeds JSON depth limit of {max_depth}")]
    JsonTooDeep {
        field: &'static str,
        max_depth: usize,
    },
    #[error("{field} exceeds JSON node limit of {maximum}")]
    JsonTooManyNodes { field: &'static str, maximum: usize },
    #[error("{field} exceeds JSON size limit of {max_bytes} bytes")]
    JsonTooLarge {
        field: &'static str,
        max_bytes: usize,
    },
    #[error("serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// A stable tool definition independent of any one provider's envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolDefinition {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub name: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    pub description: String,
    #[serde(deserialize_with = "deserialize_bounded_json")]
    pub parameters: Value,
    #[serde(
        default,
        deserialize_with = "deserialize_bounded_metadata",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub metadata: BTreeMap<String, Value>,
}

impl ToolDefinition {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        parameters: Value,
    ) -> Result<Self, ContractError> {
        let definition = Self {
            name: name.into(),
            description: description.into(),
            parameters,
            metadata: BTreeMap::new(),
        };
        definition.validate()?;
        Ok(definition)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        validate_non_empty("name", &self.name)?;
        validate_bounded("name", &self.name, MAX_IDENTIFIER_CHARS)?;
        validate_bounded("description", &self.description, MAX_TEXT_CHARS)?;
        validate_json_value("parameters", &self.parameters)?;
        validate_metadata(&self.metadata)?;
        Ok(())
    }
}

/// A normalized tool invocation. `arguments` is parsed JSON, not an opaque
/// provider string, so the loop can validate it before dispatch.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolCall {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub id: String,
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub name: String,
    #[serde(deserialize_with = "deserialize_bounded_json")]
    pub arguments: Value,
    #[serde(
        default,
        deserialize_with = "deserialize_bounded_metadata",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub metadata: BTreeMap<String, Value>,
}

impl ToolCall {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        arguments: Value,
    ) -> Result<Self, ContractError> {
        let call = Self {
            id: id.into(),
            name: name.into(),
            arguments,
            metadata: BTreeMap::new(),
        };
        call.validate()?;
        Ok(call)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        validate_non_empty("id", &self.id)?;
        validate_bounded("id", &self.id, MAX_IDENTIFIER_CHARS)?;
        validate_non_empty("name", &self.name)?;
        validate_bounded("name", &self.name, MAX_IDENTIFIER_CHARS)?;
        validate_json_value("arguments", &self.arguments)?;
        validate_metadata(&self.metadata)?;
        Ok(())
    }
}

/// Structured, provider-neutral tool failure information.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ToolError {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub code: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    pub message: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub retryable: bool,
    #[serde(
        default,
        deserialize_with = "deserialize_bounded_metadata",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub metadata: BTreeMap<String, Value>,
}

impl ToolError {
    pub fn new(
        code: impl Into<String>,
        message: impl Into<String>,
        retryable: bool,
    ) -> Result<Self, ContractError> {
        let error = Self {
            code: code.into(),
            message: message.into(),
            retryable,
            metadata: BTreeMap::new(),
        };
        error.validate()?;
        Ok(error)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        validate_non_empty("code", &self.code)?;
        validate_bounded("code", &self.code, MAX_IDENTIFIER_CHARS)?;
        validate_bounded("message", &self.message, MAX_TEXT_CHARS)?;
        validate_metadata(&self.metadata)?;
        Ok(())
    }
}

/// Bounded facts about a tool result. Extension data is explicit so adding a
/// provider-specific field never changes the policy for unknown top-level keys.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ResultMetadata {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_bounded_option_identifier"
    )]
    pub content_type: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(
        default,
        deserialize_with = "deserialize_bounded_metadata",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub extensions: BTreeMap<String, Value>,
}

impl ResultMetadata {
    pub fn validate(&self) -> Result<(), ContractError> {
        if let Some(content_type) = &self.content_type {
            validate_bounded("content_type", content_type, MAX_IDENTIFIER_CHARS)?;
        }
        if self.extensions.len() > MAX_METADATA_ENTRIES {
            return Err(ContractError::TooManyMetadataEntries {
                actual: self.extensions.len(),
                maximum: MAX_METADATA_ENTRIES,
            });
        }
        for value in self.extensions.values() {
            validate_json_value("metadata value", value)?;
        }
        Ok(())
    }
}

/// The result of executing one tool call. The `tool_call_id` is mandatory so
/// the loop can append the result to the exact assistant call that requested it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields, try_from = "ToolResultWire")]
pub struct ToolResult {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    pub tool_call_id: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    pub content: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    #[serde(default, skip_serializing_if = "is_default_metadata")]
    pub metadata: ResultMetadata,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolResultWire {
    #[serde(deserialize_with = "deserialize_bounded_identifier")]
    tool_call_id: String,
    #[serde(deserialize_with = "deserialize_bounded_text")]
    content: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    error: Option<ToolError>,
    #[serde(default)]
    metadata: ResultMetadata,
}

impl TryFrom<ToolResultWire> for ToolResult {
    type Error = ContractError;

    fn try_from(wire: ToolResultWire) -> Result<Self, Self::Error> {
        let result = Self {
            tool_call_id: wire.tool_call_id,
            content: wire.content,
            is_error: wire.is_error,
            error: wire.error,
            metadata: wire.metadata,
        };
        result.validate()?;
        Ok(result)
    }
}

fn is_default_metadata(metadata: &ResultMetadata) -> bool {
    *metadata == ResultMetadata::default()
}

impl ToolResult {
    pub fn success(
        tool_call_id: impl Into<String>,
        content: impl Into<String>,
        metadata: ResultMetadata,
    ) -> Result<Self, ContractError> {
        let result = Self {
            tool_call_id: tool_call_id.into(),
            content: content.into(),
            is_error: false,
            error: None,
            metadata,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn failure(
        tool_call_id: impl Into<String>,
        error: ToolError,
        metadata: ResultMetadata,
    ) -> Result<Self, ContractError> {
        let content = error.message.clone();
        let result = Self {
            tool_call_id: tool_call_id.into(),
            content,
            is_error: true,
            error: Some(error),
            metadata,
        };
        result.validate()?;
        Ok(result)
    }

    pub fn validate(&self) -> Result<(), ContractError> {
        validate_non_empty("tool_call_id", &self.tool_call_id)?;
        validate_bounded("tool_call_id", &self.tool_call_id, MAX_IDENTIFIER_CHARS)?;
        validate_bounded("content", &self.content, MAX_TEXT_CHARS)?;
        self.metadata.validate()?;
        if let Some(error) = &self.error {
            error.validate()?;
        }
        if self.is_error != self.error.is_some() {
            return Err(ContractError::EmptyField {
                field: "is_error/error consistency",
            });
        }
        Ok(())
    }
}

pub(crate) fn validate_metadata(metadata: &BTreeMap<String, Value>) -> Result<(), ContractError> {
    if metadata.len() > MAX_METADATA_ENTRIES {
        return Err(ContractError::TooManyMetadataEntries {
            actual: metadata.len(),
            maximum: MAX_METADATA_ENTRIES,
        });
    }
    for key in metadata.keys() {
        validate_non_empty("metadata key", key)?;
        validate_bounded("metadata key", key, MAX_IDENTIFIER_CHARS)?;
    }
    for value in metadata.values() {
        validate_json_value("metadata value", value)?;
    }
    Ok(())
}

/// Convert any serializable contract to canonical JSON with recursively sorted
/// object keys. Arrays retain their semantic order.
pub fn canonical_json<T: Serialize>(value: &T) -> Result<String, ContractError> {
    let value = serde_json::to_value(value)?;
    Ok(serde_json::to_string(&canonical_json_value(&value))?)
}

/// Return a recursively key-sorted JSON value suitable for stable hashing or
/// snapshot comparisons.
pub fn canonical_json_value(value: &Value) -> Value {
    match value {
        Value::Object(object) => {
            let mut keys: Vec<_> = object.keys().collect();
            keys.sort();
            let mut sorted = Map::new();
            for key in keys {
                sorted.insert(key.clone(), canonical_json_value(&object[key]));
            }
            Value::Object(sorted)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonical_json_value).collect()),
        primitive => primitive.clone(),
    }
}

/// Canonical UTF-8 JSON bytes, useful for request fingerprints.
pub fn canonical_json_bytes<T: Serialize>(value: &T) -> Result<Vec<u8>, ContractError> {
    Ok(canonical_json(value)?.into_bytes())
}
