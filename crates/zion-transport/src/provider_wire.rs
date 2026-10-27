use std::collections::BTreeMap;
use std::fmt;

use serde::de::{self, Visitor};
use serde::ser::{
    self, Error as SerError, Impossible, SerializeMap, SerializeSeq, SerializeStruct,
    SerializeStructVariant, SerializeTuple, SerializeTupleStruct, SerializeTupleVariant,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Provider-neutral JSON values used for provider-owned fields and tool payloads.
///
/// A local value type keeps this lane usable without adding a manifest dependency;
/// parent integration can map it to the workspace JSON value type if desired.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum JsonValue {
    #[default]
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<JsonValue>),
    Object(BTreeMap<String, JsonValue>),
}

pub type Extensions = BTreeMap<String, JsonValue>;

impl JsonValue {
    pub fn number(value: impl Into<String>) -> Self {
        Self::Number(value.into())
    }

    pub fn object(entries: impl IntoIterator<Item = (String, JsonValue)>) -> Self {
        Self::Object(entries.into_iter().collect())
    }

    pub fn is_null(&self) -> bool {
        matches!(self, Self::Null)
    }
}

impl From<&str> for JsonValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_string())
    }
}

impl From<String> for JsonValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}

impl From<bool> for JsonValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i64> for JsonValue {
    fn from(value: i64) -> Self {
        Self::Number(value.to_string())
    }
}

impl From<u64> for JsonValue {
    fn from(value: u64) -> Self {
        Self::Number(value.to_string())
    }
}

fn is_json_number_literal(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    if bytes.get(index) == Some(&b'-') {
        index += 1;
    }
    match bytes.get(index) {
        Some(b'0') => {
            index += 1;
            if bytes.get(index).is_some_and(u8::is_ascii_digit) {
                return false;
            }
        }
        Some(first @ b'1'..=b'9') => {
            let _ = first;
            index += 1;
            while bytes.get(index).is_some_and(u8::is_ascii_digit) {
                index += 1;
            }
        }
        _ => return false,
    }
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    if matches!(bytes.get(index), Some(b'e' | b'E')) {
        index += 1;
        if matches!(bytes.get(index), Some(b'+' | b'-')) {
            index += 1;
        }
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return false;
        }
    }
    index == bytes.len()
}

impl Serialize for JsonValue {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Null => serializer.serialize_unit(),
            Self::Bool(value) => serializer.serialize_bool(*value),
            Self::Number(raw) => {
                if !is_json_number_literal(raw) {
                    return Err(S::Error::custom("invalid JSON number"));
                }
                let number = serde_json::Number::from_string_unchecked(raw.clone());
                number.serialize(serializer)
            }
            Self::String(value) => serializer.serialize_str(value),
            Self::Array(values) => {
                let mut sequence = serializer.serialize_seq(Some(values.len()))?;
                for value in values {
                    sequence.serialize_element(value)?;
                }
                sequence.end()
            }
            Self::Object(values) => {
                let mut map = serializer.serialize_map(Some(values.len()))?;
                for (key, value) in values {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
        }
    }
}

struct JsonTextParser<'a> {
    input: &'a [u8],
    offset: usize,
}

impl<'a> JsonTextParser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            input: input.as_bytes(),
            offset: 0,
        }
    }

    fn error<T>(&self, message: &str) -> Result<T, String> {
        Err(format!("{message} at byte {}", self.offset))
    }

    fn skip_whitespace(&mut self) {
        while self
            .input
            .get(self.offset)
            .is_some_and(u8::is_ascii_whitespace)
        {
            self.offset += 1;
        }
    }

    fn parse(mut self) -> Result<JsonValue, String> {
        let value = self.parse_value()?;
        self.skip_whitespace();
        if self.offset != self.input.len() {
            return self.error("trailing JSON data");
        }
        Ok(value)
    }

    fn parse_value(&mut self) -> Result<JsonValue, String> {
        self.skip_whitespace();
        match self.input.get(self.offset).copied() {
            Some(b'n') => self.parse_literal(b"null", JsonValue::Null),
            Some(b't') => self.parse_literal(b"true", JsonValue::Bool(true)),
            Some(b'f') => self.parse_literal(b"false", JsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsonValue::String),
            Some(b'[') => self.parse_array(),
            Some(b'{') => self.parse_object(),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            Some(_) => self.error("invalid JSON value"),
            None => self.error("unexpected end of JSON input"),
        }
    }

    fn parse_literal(&mut self, literal: &[u8], value: JsonValue) -> Result<JsonValue, String> {
        let end = self.offset.saturating_add(literal.len());
        if self.input.get(self.offset..end) == Some(literal) {
            self.offset = end;
            Ok(value)
        } else {
            self.error("invalid JSON literal")
        }
    }

    fn parse_string(&mut self) -> Result<String, String> {
        let start = self.offset;
        if self.input.get(self.offset) != Some(&b'"') {
            return self.error("expected JSON string");
        }
        self.offset += 1;
        let mut escaped = false;
        while let Some(byte) = self.input.get(self.offset).copied() {
            self.offset += 1;
            if escaped {
                escaped = false;
                continue;
            }
            match byte {
                b'\\' => escaped = true,
                b'"' => {
                    let raw = &self.input[start..self.offset];
                    return serde_json::from_slice(raw)
                        .map_err(|error| format!("invalid JSON string: {error}"));
                }
                _ => {}
            }
        }
        self.error("unterminated JSON string")
    }

    fn parse_number(&mut self) -> Result<JsonValue, String> {
        let start = self.offset;
        while let Some(byte) = self.input.get(self.offset).copied() {
            if byte.is_ascii_whitespace() || matches!(byte, b',' | b']' | b'}') {
                break;
            }
            self.offset += 1;
        }
        let raw = std::str::from_utf8(&self.input[start..self.offset])
            .map_err(|error| format!("invalid UTF-8 in JSON number: {error}"))?;
        if is_json_number_literal(raw) {
            Ok(JsonValue::Number(raw.to_string()))
        } else {
            self.error("invalid JSON number")
        }
    }

    fn parse_array(&mut self) -> Result<JsonValue, String> {
        self.offset += 1;
        let mut values = Vec::new();
        self.skip_whitespace();
        if self.input.get(self.offset) == Some(&b']') {
            self.offset += 1;
            return Ok(JsonValue::Array(values));
        }
        loop {
            values.push(self.parse_value()?);
            self.skip_whitespace();
            match self.input.get(self.offset).copied() {
                Some(b',') => self.offset += 1,
                Some(b']') => {
                    self.offset += 1;
                    return Ok(JsonValue::Array(values));
                }
                _ => return self.error("expected ',' or ']' in JSON array"),
            }
        }
    }

    fn parse_object(&mut self) -> Result<JsonValue, String> {
        self.offset += 1;
        let mut values = BTreeMap::new();
        self.skip_whitespace();
        if self.input.get(self.offset) == Some(&b'}') {
            self.offset += 1;
            return Ok(JsonValue::Object(values));
        }
        loop {
            self.skip_whitespace();
            let key = self.parse_string()?;
            self.skip_whitespace();
            if self.input.get(self.offset) != Some(&b':') {
                return self.error("expected ':' after JSON object key");
            }
            self.offset += 1;
            let value = self.parse_value()?;
            if values.insert(key, value).is_some() {
                return self.error("duplicate JSON object key");
            }
            self.skip_whitespace();
            match self.input.get(self.offset).copied() {
                Some(b',') => self.offset += 1,
                Some(b'}') => {
                    self.offset += 1;
                    return Ok(JsonValue::Object(values));
                }
                _ => return self.error("expected ',' or '}' in JSON object"),
            }
        }
    }
}

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = <Box<serde_json::value::RawValue>>::deserialize(deserializer)?;
        JsonTextParser::new(raw.get())
            .parse()
            .map_err(de::Error::custom)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApiMode {
    ChatCompletions,
    Responses,
    Messages,
    Custom(String),
}

impl ApiMode {
    pub fn as_str(&self) -> &str {
        match self {
            Self::ChatCompletions => "chat_completions",
            Self::Responses => "responses",
            Self::Messages => "messages",
            Self::Custom(value) => value,
        }
    }
}

impl Serialize for ApiMode {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ApiMode {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct ApiModeVisitor;

        impl<'de> Visitor<'de> for ApiModeVisitor {
            type Value = ApiMode;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a provider API mode string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(match value {
                    "chat_completions" => ApiMode::ChatCompletions,
                    "responses" => ApiMode::Responses,
                    "messages" => ApiMode::Messages,
                    other => ApiMode::Custom(other.to_string()),
                })
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_string(ApiModeVisitor)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MessageRole {
    System,
    User,
    Assistant,
    Tool,
    Developer,
    Custom(String),
}

impl MessageRole {
    pub fn as_str(&self) -> &str {
        match self {
            Self::System => "system",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::Developer => "developer",
            Self::Custom(value) => value,
        }
    }
}

impl Serialize for MessageRole {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MessageRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct MessageRoleVisitor;

        impl<'de> Visitor<'de> for MessageRoleVisitor {
            type Value = MessageRole;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a provider message role string")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                Ok(match value {
                    "system" => MessageRole::System,
                    "user" => MessageRole::User,
                    "assistant" => MessageRole::Assistant,
                    "tool" => MessageRole::Tool,
                    "developer" => MessageRole::Developer,
                    other => MessageRole::Custom(other.to_string()),
                })
            }

            fn visit_string<E>(self, value: String) -> Result<Self::Value, E>
            where
                E: de::Error,
            {
                self.visit_str(&value)
            }
        }

        deserializer.deserialize_string(MessageRoleVisitor)
    }
}

fn extensions_empty(value: &Extensions) -> bool {
    value.is_empty()
}

fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub parameters: JsonValue,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ToolDefinition {
    pub fn new(name: impl Into<String>, parameters: JsonValue) -> Self {
        Self {
            name: name.into(),
            description: None,
            parameters,
            extensions: Extensions::new(),
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    pub fn with_extension(mut self, key: impl Into<String>, value: JsonValue) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderToolCall {
    pub id: String,
    pub name: String,
    pub arguments: JsonValue,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderToolCall {
    pub fn new(id: impl Into<String>, name: impl Into<String>, arguments: JsonValue) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            arguments,
            extensions: Extensions::new(),
        }
    }

    pub fn with_extension(mut self, key: impl Into<String>, value: JsonValue) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderToolResult {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    pub content: JsonValue,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderToolResult {
    pub fn new(tool_call_id: impl Into<String>, content: JsonValue) -> Self {
        Self {
            tool_call_id: tool_call_id.into(),
            tool_name: None,
            content,
            is_error: false,
            extensions: Extensions::new(),
        }
    }

    pub fn with_tool_name(mut self, tool_name: impl Into<String>) -> Self {
        self.tool_name = Some(tool_name.into());
        self
    }

    pub fn with_error(mut self, is_error: bool) -> Self {
        self.is_error = is_error;
        self
    }

    pub fn with_extension_map(mut self, extensions: Extensions) -> Self {
        self.extensions.extend(extensions);
        self
    }

    pub fn to_message(&self) -> ProviderMessage {
        ProviderMessage {
            role: MessageRole::Tool,
            content: self.content.clone(),
            name: self.tool_name.clone(),
            tool_calls: Vec::new(),
            tool_call_id: Some(self.tool_call_id.clone()),
            is_error: self.is_error,
            extensions: self.extensions.clone(),
        }
    }

    pub fn from_message(message: &ProviderMessage) -> Result<Self, WireError> {
        if message.role != MessageRole::Tool {
            return Err(WireError::Invalid(
                "tool result must be represented by a tool-role message".to_string(),
            ));
        }
        let tool_call_id = message
            .tool_call_id
            .clone()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| WireError::Invalid("tool result is missing tool_call_id".to_string()))?;
        Ok(Self {
            tool_call_id,
            tool_name: message.name.clone(),
            content: message.content.clone(),
            is_error: message.is_error,
            extensions: message.extensions.clone(),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderMessage {
    pub role: MessageRole,
    #[serde(default)]
    pub content: JsonValue,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ProviderToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderMessage {
    pub fn system(content: impl Into<String>) -> Self {
        Self::text(MessageRole::System, content)
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self::text(MessageRole::User, content)
    }

    pub fn assistant(content: impl Into<String>) -> Self {
        Self::text(MessageRole::Assistant, content)
    }

    pub fn assistant_with_tool_calls(tool_calls: Vec<ProviderToolCall>) -> Self {
        Self {
            role: MessageRole::Assistant,
            content: JsonValue::Null,
            name: None,
            tool_calls,
            tool_call_id: None,
            is_error: false,
            extensions: Extensions::new(),
        }
    }

    fn text(role: MessageRole, content: impl Into<String>) -> Self {
        Self {
            role,
            content: JsonValue::String(content.into()),
            name: None,
            tool_calls: Vec::new(),
            tool_call_id: None,
            is_error: false,
            extensions: Extensions::new(),
        }
    }

    pub fn with_extension(mut self, key: impl Into<String>, value: JsonValue) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }

    pub fn with_extension_map(mut self, extensions: Extensions) -> Self {
        self.extensions.extend(extensions);
        self
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProviderRequest {
    pub api_mode: ApiMode,
    pub model: String,
    pub messages: Vec<ProviderMessage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

fn take_required_string(
    object: &mut BTreeMap<String, JsonValue>,
    field: &str,
) -> Result<String, String> {
    match object.remove(field) {
        Some(JsonValue::String(value)) => Ok(value),
        Some(_) => Err(format!("field '{field}' must be a JSON string")),
        None => Err(format!("missing required field '{field}'")),
    }
}

fn parse_nested_json<T>(value: JsonValue, field: &str) -> Result<T, String>
where
    T: for<'de> Deserialize<'de>,
{
    let raw = serde_json::to_string(&value)
        .map_err(|error| format!("failed to encode field '{field}': {error}"))?;
    serde_json::from_str(&raw).map_err(|error| format!("failed to decode field '{field}': {error}"))
}

impl<'de> Deserialize<'de> for ProviderRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = <Box<serde_json::value::RawValue>>::deserialize(deserializer)?;
        let root = JsonTextParser::new(raw.get())
            .parse()
            .map_err(de::Error::custom)?;
        let mut object = match root {
            JsonValue::Object(object) => object,
            _ => return Err(de::Error::custom("provider request must be a JSON object")),
        };

        let api_mode = parse_nested_json(
            JsonValue::String(
                take_required_string(&mut object, "api_mode").map_err(de::Error::custom)?,
            ),
            "api_mode",
        )
        .map_err(de::Error::custom)?;
        let model = take_required_string(&mut object, "model").map_err(de::Error::custom)?;
        let messages_value = object
            .remove("messages")
            .ok_or_else(|| de::Error::custom("missing required field 'messages'"))?;
        let messages = parse_nested_json(messages_value, "messages").map_err(de::Error::custom)?;
        let tools = match object.remove("tools") {
            Some(value) => parse_nested_json(value, "tools").map_err(de::Error::custom)?,
            None => Vec::new(),
        };

        Ok(Self {
            api_mode,
            model,
            messages,
            tools,
            extensions: object,
        })
    }
}

impl ProviderRequest {
    pub fn new(
        api_mode: ApiMode,
        model: impl Into<String>,
        messages: Vec<ProviderMessage>,
    ) -> Self {
        Self {
            api_mode,
            model: model.into(),
            messages,
            tools: Vec::new(),
            extensions: Extensions::new(),
        }
    }

    pub fn with_tools(mut self, tools: Vec<ToolDefinition>) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_extension(mut self, key: impl Into<String>, value: JsonValue) -> Self {
        self.extensions.insert(key.into(), value);
        self
    }

    pub fn with_extension_map(mut self, extensions: Extensions) -> Self {
        self.extensions.extend(extensions);
        self
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if self.api_mode.as_str().trim().is_empty() {
            return Err(WireError::Invalid("api_mode must not be empty".to_string()));
        }
        if self.model.trim().is_empty() {
            return Err(WireError::Invalid("model must not be empty".to_string()));
        }
        for tool in &self.tools {
            if tool.name.trim().is_empty() {
                return Err(WireError::Invalid(
                    "tool definition name must not be empty".to_string(),
                ));
            }
        }
        validate_message_transcript(&self.messages)
    }

    pub fn project_messages(&self) -> Result<Vec<ProviderMessage>, WireError> {
        self.validate()?;
        Ok(self.messages.clone())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_tokens: Option<u64>,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderUsage {
    pub fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens: Some(input_tokens),
            output_tokens: Some(output_tokens),
            total_tokens: Some(input_tokens.saturating_add(output_tokens)),
            extensions: Extensions::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
            kind: None,
            retryable: None,
            extensions: Extensions::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderResponse {
    pub api_mode: ApiMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub messages: Vec<ProviderMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<ProviderUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ProviderError>,
    #[serde(default, flatten, skip_serializing_if = "extensions_empty")]
    pub extensions: Extensions,
}

impl ProviderResponse {
    pub fn success(
        api_mode: ApiMode,
        model: impl Into<String>,
        messages: Vec<ProviderMessage>,
    ) -> Self {
        Self {
            api_mode,
            model: Some(model.into()),
            messages,
            usage: None,
            error: None,
            extensions: Extensions::new(),
        }
    }

    pub fn failure(api_mode: ApiMode, error: ProviderError) -> Self {
        Self {
            api_mode,
            model: None,
            messages: Vec::new(),
            usage: None,
            error: Some(error),
            extensions: Extensions::new(),
        }
    }

    pub fn validate(&self) -> Result<(), WireError> {
        if self.api_mode.as_str().trim().is_empty() {
            return Err(WireError::Invalid("api_mode must not be empty".to_string()));
        }
        if let Some(model) = &self.model {
            if model.trim().is_empty() {
                return Err(WireError::Invalid(
                    "response model must not be empty".to_string(),
                ));
            }
        }
        if let Some(error) = &self.error {
            if error.message.trim().is_empty() {
                return Err(WireError::Invalid(
                    "provider error message must not be empty".to_string(),
                ));
            }
        }
        validate_message_transcript(&self.messages)
    }

    pub fn project_messages(&self) -> Result<Vec<ProviderMessage>, WireError> {
        self.validate()?;
        Ok(self.messages.clone())
    }
}

pub fn project_tool_round(
    call: &ProviderToolCall,
    result: &ProviderToolResult,
) -> Result<Vec<ProviderMessage>, WireError> {
    if call.id.trim().is_empty() {
        return Err(WireError::Invalid(
            "tool call id must not be empty".to_string(),
        ));
    }
    if call.name.trim().is_empty() {
        return Err(WireError::Invalid(
            "tool call name must not be empty".to_string(),
        ));
    }
    if call.id != result.tool_call_id {
        return Err(WireError::Invalid(format!(
            "tool result {} does not match call {}",
            result.tool_call_id, call.id
        )));
    }
    Ok(vec![
        ProviderMessage::assistant_with_tool_calls(vec![call.clone()]),
        result.to_message(),
    ])
}

pub fn validate_message_transcript(messages: &[ProviderMessage]) -> Result<(), WireError> {
    let mut calls = BTreeMap::<String, bool>::new();
    for message in messages {
        if message.role == MessageRole::Tool {
            let id = message
                .tool_call_id
                .as_deref()
                .filter(|value| !value.trim().is_empty())
                .ok_or_else(|| {
                    WireError::Invalid("tool message is missing tool_call_id".to_string())
                })?;
            let seen = calls.get_mut(id).ok_or_else(|| {
                WireError::Invalid(format!("tool result {id} has no preceding call"))
            })?;
            if *seen {
                return Err(WireError::Invalid(format!(
                    "tool result {id} is duplicated"
                )));
            }
            *seen = true;
        }

        if !message.tool_calls.is_empty() && message.role != MessageRole::Assistant {
            return Err(WireError::Invalid(
                "tool calls must be attached to an assistant message".to_string(),
            ));
        }
        for call in &message.tool_calls {
            if call.id.trim().is_empty() || call.name.trim().is_empty() {
                return Err(WireError::Invalid(
                    "tool call id and name must not be empty".to_string(),
                ));
            }
            if calls.insert(call.id.clone(), false).is_some() {
                return Err(WireError::Invalid(format!(
                    "duplicate tool call id {}",
                    call.id
                )));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    Invalid(String),
    Serialization(String),
}

impl fmt::Display for WireError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(formatter, "invalid provider wire payload: {message}"),
            Self::Serialization(message) => {
                write!(formatter, "provider wire serialization failed: {message}")
            }
        }
    }
}

impl std::error::Error for WireError {}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CanonicalValue {
    Null,
    Bool(bool),
    Number(String),
    String(String),
    Array(Vec<CanonicalValue>),
    Object(BTreeMap<String, CanonicalValue>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CanonicalError(String);

impl fmt::Display for CanonicalError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for CanonicalError {}

impl ser::Error for CanonicalError {
    fn custom<T>(message: T) -> Self
    where
        T: fmt::Display,
    {
        Self(message.to_string())
    }
}

struct RawStringSerializer;

impl Serializer for &mut RawStringSerializer {
    type Ok = String;
    type Error = CanonicalError;
    type SerializeSeq = Impossible<String, CanonicalError>;
    type SerializeTuple = Impossible<String, CanonicalError>;
    type SerializeTupleStruct = Impossible<String, CanonicalError>;
    type SerializeTupleVariant = Impossible<String, CanonicalError>;
    type SerializeMap = Impossible<String, CanonicalError>;
    type SerializeStruct = Impossible<String, CanonicalError>;
    type SerializeStructVariant = Impossible<String, CanonicalError>;

    fn serialize_bool(self, _value: bool) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_i8(self, _value: i8) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_i16(self, _value: i16) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_i32(self, _value: i32) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_i64(self, _value: i64) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_i128(self, _value: i128) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_u8(self, _value: u8) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_u16(self, _value: u16) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_u32(self, _value: u32) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_u64(self, _value: u64) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_u128(self, _value: u128) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_f32(self, _value: f32) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_f64(self, _value: f64) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_char(self, _value: char) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_str(self, value: &str) -> Result<Self::Ok, Self::Error> {
        Ok(value.to_string())
    }
    fn serialize_bytes(self, _value: &[u8]) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_some<T>(self, value: &T) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }
    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_newtype_struct<T>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        value.serialize(self)
    }
    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Err(CanonicalError("expected a raw JSON number".to_string()))
    }
}

struct CanonicalSerializer;

enum CompoundKind {
    Sequence(Vec<CanonicalValue>),
    Map(BTreeMap<String, CanonicalValue>),
    Number(Option<String>),
}

struct CanonicalCompound {
    kind: CompoundKind,
    variant: Option<String>,
    next_key: Option<String>,
}

impl CanonicalCompound {
    fn sequence() -> Self {
        Self {
            kind: CompoundKind::Sequence(Vec::new()),
            variant: None,
            next_key: None,
        }
    }

    fn map(variant: Option<String>) -> Self {
        Self {
            kind: CompoundKind::Map(BTreeMap::new()),
            variant,
            next_key: None,
        }
    }

    fn number() -> Self {
        Self {
            kind: CompoundKind::Number(None),
            variant: None,
            next_key: None,
        }
    }

    fn finish(self) -> Result<CanonicalValue, CanonicalError> {
        let value = match self.kind {
            CompoundKind::Sequence(values) => CanonicalValue::Array(values),
            CompoundKind::Map(values) => CanonicalValue::Object(values),
            CompoundKind::Number(Some(raw)) if is_json_number_literal(&raw) => {
                CanonicalValue::Number(raw)
            }
            CompoundKind::Number(Some(_)) => {
                return Err(CanonicalError("invalid JSON number".to_string()))
            }
            CompoundKind::Number(None) => {
                return Err(CanonicalError("JSON number missing value".to_string()))
            }
        };
        if let Some(variant) = self.variant {
            let mut wrapper = BTreeMap::new();
            wrapper.insert(variant, value);
            Ok(CanonicalValue::Object(wrapper))
        } else {
            Ok(value)
        }
    }
}

fn to_canonical_value<T: ?Sized + Serialize>(value: &T) -> Result<CanonicalValue, CanonicalError> {
    value.serialize(&mut CanonicalSerializer)
}

impl Serializer for &mut CanonicalSerializer {
    type Ok = CanonicalValue;
    type Error = CanonicalError;
    type SerializeSeq = CanonicalCompound;
    type SerializeTuple = CanonicalCompound;
    type SerializeTupleStruct = CanonicalCompound;
    type SerializeTupleVariant = CanonicalCompound;
    type SerializeMap = CanonicalCompound;
    type SerializeStruct = CanonicalCompound;
    type SerializeStructVariant = CanonicalCompound;

    fn serialize_bool(self, value: bool) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Bool(value))
    }

    fn serialize_i8(self, value: i8) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_i16(self, value: i16) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_i32(self, value: i32) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_i64(self, value: i64) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_i128(self, value: i128) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_u8(self, value: u8) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_u16(self, value: u16) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_u32(self, value: u32) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_u64(self, value: u64) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_u128(self, value: u128) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Number(value.to_string()))
    }

    fn serialize_f32(self, value: f32) -> Result<Self::Ok, Self::Error> {
        if value.is_finite() {
            Ok(CanonicalValue::Number(value.to_string()))
        } else {
            Err(CanonicalError("non-finite JSON number".to_string()))
        }
    }

    fn serialize_f64(self, value: f64) -> Result<Self::Ok, Self::Error> {
        if value.is_finite() {
            Ok(CanonicalValue::Number(value.to_string()))
        } else {
            Err(CanonicalError("non-finite JSON number".to_string()))
        }
    }

    fn serialize_char(self, value: char) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::String(value.to_string()))
    }

    fn serialize_str(self, value: &str) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::String(value.to_string()))
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Array(
            value
                .iter()
                .map(|byte| CanonicalValue::Number(byte.to_string()))
                .collect(),
        ))
    }

    fn serialize_none(self) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Null)
    }

    fn serialize_some<T>(self, value: &T) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        to_canonical_value(value)
    }

    fn serialize_unit(self) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Null)
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::Null)
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<Self::Ok, Self::Error> {
        Ok(CanonicalValue::String(variant.to_string()))
    }

    fn serialize_newtype_struct<T>(
        self,
        name: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        if name == "$serde_json::private::RawValue" {
            let mut capture = RawStringSerializer;
            let raw = value.serialize(&mut capture)?;
            if !is_json_number_literal(&raw) {
                return Err(CanonicalError("invalid raw JSON number".to_string()));
            }
            return Ok(CanonicalValue::Number(raw));
        }
        to_canonical_value(value)
    }

    fn serialize_newtype_variant<T>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<Self::Ok, Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let mut map = BTreeMap::new();
        map.insert(variant.to_string(), to_canonical_value(value)?);
        Ok(CanonicalValue::Object(map))
    }

    fn serialize_seq(self, _len: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> {
        Ok(CanonicalCompound::sequence())
    }

    fn serialize_tuple(self, _len: usize) -> Result<Self::SerializeTuple, Self::Error> {
        Ok(CanonicalCompound::sequence())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleStruct, Self::Error> {
        Ok(CanonicalCompound::sequence())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeTupleVariant, Self::Error> {
        Ok(CanonicalCompound {
            variant: Some(variant.to_string()),
            ..CanonicalCompound::sequence()
        })
    }

    fn serialize_map(self, _len: Option<usize>) -> Result<Self::SerializeMap, Self::Error> {
        Ok(CanonicalCompound::map(None))
    }

    fn serialize_struct(
        self,
        name: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStruct, Self::Error> {
        if name == "$serde_json::private::Number" {
            Ok(CanonicalCompound::number())
        } else {
            Ok(CanonicalCompound::map(None))
        }
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        _len: usize,
    ) -> Result<Self::SerializeStructVariant, Self::Error> {
        Ok(CanonicalCompound::map(Some(variant.to_string())))
    }
}

impl SerializeSeq for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        match &mut self.kind {
            CompoundKind::Sequence(values) => values.push(to_canonical_value(value)?),
            CompoundKind::Map(_) => return Err(CanonicalError("sequence used as map".to_string())),
            CompoundKind::Number(_) => {
                return Err(CanonicalError("number used as sequence".to_string()))
            }
        }
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

impl SerializeTuple for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_element<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

impl SerializeTupleStruct for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

impl SerializeTupleVariant for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_field<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeSeq::serialize_element(self, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

impl SerializeMap for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_key<T>(&mut self, key: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let key = to_canonical_value(key)?;
        match key {
            CanonicalValue::String(key) => {
                self.next_key = Some(key);
                Ok(())
            }
            _ => Err(CanonicalError(
                "JSON object key must be a string".to_string(),
            )),
        }
    }

    fn serialize_value<T>(&mut self, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        let key = self
            .next_key
            .take()
            .ok_or_else(|| CanonicalError("map value without key".to_string()))?;
        let values = match &mut self.kind {
            CompoundKind::Map(values) => values,
            CompoundKind::Sequence(_) => {
                return Err(CanonicalError("map used as sequence".to_string()))
            }
            CompoundKind::Number(_) => {
                return Err(CanonicalError("number used as map".to_string()))
            }
        };
        if values.insert(key, to_canonical_value(value)?).is_some() {
            return Err(CanonicalError("duplicate JSON object key".to_string()));
        }
        Ok(())
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        if self.next_key.is_some() {
            return Err(CanonicalError(
                "map ended with a key without a value".to_string(),
            ));
        }
        self.finish()
    }
}

impl SerializeStruct for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        match &mut self.kind {
            CompoundKind::Number(raw) => {
                if key != "$serde_json::private::Number" || raw.is_some() {
                    return Err(CanonicalError("invalid JSON number object".to_string()));
                }
                let value = to_canonical_value(value)?;
                let CanonicalValue::String(value) = value else {
                    return Err(CanonicalError("JSON number must be a string".to_string()));
                };
                *raw = Some(value);
                Ok(())
            }
            CompoundKind::Map(values) => {
                if values
                    .insert(key.to_string(), to_canonical_value(value)?)
                    .is_some()
                {
                    return Err(CanonicalError("duplicate JSON object key".to_string()));
                }
                Ok(())
            }
            CompoundKind::Sequence(_) => Err(CanonicalError("struct used as sequence".to_string())),
        }
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

impl SerializeStructVariant for CanonicalCompound {
    type Ok = CanonicalValue;
    type Error = CanonicalError;

    fn serialize_field<T>(&mut self, key: &'static str, value: &T) -> Result<(), Self::Error>
    where
        T: ?Sized + Serialize,
    {
        SerializeStruct::serialize_field(self, key, value)
    }

    fn end(self) -> Result<Self::Ok, Self::Error> {
        self.finish()
    }
}

fn sensitive_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    [
        "api_key",
        "apikey",
        "access_token",
        "refresh_token",
        "authorization",
        "password",
        "secret",
        "credential",
        "private_key",
    ]
    .iter()
    .any(|needle| key == *needle || key.contains(needle))
}

fn escape_json_string(value: &str, output: &mut String) {
    output.push('"');
    for character in value.chars() {
        match character {
            '"' => output.push_str("\\\""),
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' => output.push_str("\\t"),
            '\u{08}' => output.push_str("\\b"),
            '\u{0c}' => output.push_str("\\f"),
            character if character <= '\u{1f}' => {
                output.push_str(&format!("\\u{:04x}", character as u32));
            }
            character => output.push(character),
        }
    }
    output.push('"');
}

impl CanonicalValue {
    fn render(&self, redact: bool) -> String {
        let mut output = String::new();
        self.render_into(&mut output, redact, None);
        output
    }

    fn render_into(&self, output: &mut String, redact: bool, key: Option<&str>) {
        if redact && key.is_some_and(sensitive_key) {
            escape_json_string("[REDACTED]", output);
            return;
        }
        match self {
            Self::Null => output.push_str("null"),
            Self::Bool(value) => output.push_str(if *value { "true" } else { "false" }),
            Self::Number(value) => output.push_str(value),
            Self::String(value) => escape_json_string(value, output),
            Self::Array(values) => {
                output.push('[');
                for (index, value) in values.iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    value.render_into(output, redact, None);
                }
                output.push(']');
            }
            Self::Object(values) => {
                output.push('{');
                for (index, (key, value)) in values.iter().enumerate() {
                    if index != 0 {
                        output.push(',');
                    }
                    escape_json_string(key, output);
                    output.push(':');
                    value.render_into(output, redact, Some(key));
                }
                output.push('}');
            }
        }
    }
}

pub fn canonical_json<T: Serialize>(value: &T) -> Result<String, WireError> {
    let canonical =
        to_canonical_value(value).map_err(|error| WireError::Serialization(error.to_string()))?;
    Ok(canonical.render(false))
}

pub fn redacted_canonical_json<T: Serialize>(value: &T) -> Result<String, WireError> {
    let canonical =
        to_canonical_value(value).map_err(|error| WireError::Serialization(error.to_string()))?;
    Ok(canonical.render(true))
}

pub fn redact_secret(_value: &str) -> &'static str {
    "[REDACTED]"
}
