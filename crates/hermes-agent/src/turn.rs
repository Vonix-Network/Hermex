//! Multi-iteration agent turn loop.
//!
//! [`hermes_provider::ChatProvider`] accepts
//! [`hermes_transport::provider_wire`] requests, and
//! [`validate_message_transcript`] checks that same message type. Tool dispatch
//! goes through [`hermes_tools::ToolRegistry`], which executes normalized
//! [`hermes_core::tool_contract::ToolCall`] values. This module projects
//! between those two landed contracts. It does not speak HTTP.

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_core::tool_contract::{ResultMetadata, ToolCall, ToolError, ToolResult, MAX_TEXT_CHARS};
use hermes_provider::{ChatProvider, ProviderCallError};
use hermes_tools::{ToolContext, ToolDispatchError, ToolRegistry};
use hermes_transport::provider_wire::{
    self, validate_message_transcript, JsonValue, MessageRole, ProviderError, ProviderRequest,
    ProviderResponse, ProviderToolCall, ProviderToolResult, ProviderUsage,
};
pub use hermes_transport::provider_wire::{ApiMode, ProviderMessage};

/// Limits and provider identity for one [`TurnRunner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub system_prompt: String,
    /// Hard ceiling on provider calls per turn. Checked before every call.
    pub max_iterations: usize,
    /// Hard ceiling on tool dispatches per turn. Checked before every dispatch.
    pub max_tool_calls: usize,
    /// Wall-clock budget for the turn.
    pub max_turn_duration: Duration,
    pub model: String,
    pub api_mode: ApiMode,
}

/// Why [`TurnRunner::run_turn`] stopped returning model output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnStopReason {
    Completed,
    MaxIterations,
    MaxToolCalls,
    Deadline,
}

/// Messages and counters produced by one turn.
///
/// `messages` contains only the messages this turn added to the transcript,
/// in transcript order. A system prompt inserted at the front is included.
/// History that was already present is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnOutcome {
    pub messages: Vec<ProviderMessage>,
    pub final_text: String,
    pub iterations: usize,
    pub tool_calls: usize,
    pub stop_reason: TurnStopReason,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration: Duration,
}

/// Recoverable turn failure. Library paths return this instead of panicking.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AgentError {
    #[error("provider error: {0}")]
    Provider(String),
    #[error("provider reported: {0}")]
    ProviderReported(String),
    #[error("tool error: {0}")]
    Tool(String),
    #[error("budget exhausted")]
    BudgetExhausted,
    #[error("turn timed out")]
    Timeout,
    #[error("configuration error: {0}")]
    Configuration(String),
}

/// Runs one user turn: provider call, tool dispatch, repeat until an answer or a ceiling.
pub struct TurnRunner {
    provider: Arc<dyn ChatProvider>,
    tools: Arc<ToolRegistry>,
    ctx: ToolContext,
    config: AgentConfig,
}

impl fmt::Debug for TurnRunner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TurnRunner")
            .field("route", &self.provider.route_name())
            .field("model", &self.config.model)
            .field("max_iterations", &self.config.max_iterations)
            .field("max_tool_calls", &self.config.max_tool_calls)
            .field("max_turn_duration", &self.config.max_turn_duration)
            .finish_non_exhaustive()
    }
}

impl TurnRunner {
    pub fn new(
        provider: Arc<dyn ChatProvider>,
        tools: Arc<ToolRegistry>,
        ctx: ToolContext,
        config: AgentConfig,
    ) -> Self {
        Self {
            provider,
            tools,
            ctx,
            config,
        }
    }

    /// Append `prompt` and run the provider/tool loop against the full transcript.
    ///
    /// On `Err`, the user prompt (and a leading system message, when this turn
    /// inserted one) stays on `transcript`. Assistant output is appended only
    /// after it passes [`validate_message_transcript`].
    pub async fn run_turn(
        &self,
        transcript: &mut Vec<ProviderMessage>,
        prompt: impl Into<String>,
    ) -> Result<TurnOutcome, AgentError> {
        validate_config(&self.config)?;
        let started = Instant::now();
        let mut added = Vec::new();

        if let Some(system) = prepend_system_prompt(transcript, &self.config.system_prompt) {
            added.push(system);
        }
        let user = ProviderMessage::user(prompt.into());
        transcript.push(user.clone());
        added.push(user);

        let mut tally = Tally::default();

        loop {
            if deadline_exceeded(started, &self.config) {
                return Ok(stopped(
                    added,
                    String::new(),
                    TurnStopReason::Deadline,
                    tally,
                    started,
                ));
            }
            if tally.iterations >= self.config.max_iterations {
                return Ok(stopped(
                    added,
                    String::new(),
                    TurnStopReason::MaxIterations,
                    tally,
                    started,
                ));
            }

            let response = self.provider_complete(transcript).await?;
            if let Some(error) = response.error.as_ref() {
                return Err(AgentError::ProviderReported(reported_message(error)));
            }
            accumulate_usage(
                &mut tally.input_tokens,
                &mut tally.output_tokens,
                response.usage.as_ref(),
            );
            tally.iterations = tally.iterations.saturating_add(1);

            let assistant_messages = assistant_messages(&response.messages);
            append_messages(
                transcript,
                &assistant_messages,
                &mut added,
                FailureKind::Provider,
            )?;
            let calls = collect_tool_calls(&assistant_messages);
            let text = assistant_text(&assistant_messages);

            // The budget is checked before a call starts. A call that itself
            // overruns the budget still counts, but its tool calls are not
            // dispatched and the turn stops as [`TurnStopReason::Deadline`].
            if deadline_exceeded(started, &self.config) {
                return Ok(stopped(
                    added,
                    text,
                    TurnStopReason::Deadline,
                    tally,
                    started,
                ));
            }
            if calls.is_empty() {
                return Ok(stopped(
                    added,
                    text,
                    TurnStopReason::Completed,
                    tally,
                    started,
                ));
            }

            for call in &calls {
                if tally.tool_calls >= self.config.max_tool_calls {
                    return Ok(stopped(
                        added,
                        String::new(),
                        TurnStopReason::MaxToolCalls,
                        tally,
                        started,
                    ));
                }
                let message = self.dispatch_tool_call(call).await;
                append_messages(transcript, &[message], &mut added, FailureKind::Tool)?;
                tally.tool_calls = tally.tool_calls.saturating_add(1);
            }
        }
    }

    async fn provider_complete(
        &self,
        transcript: &[ProviderMessage],
    ) -> Result<ProviderResponse, AgentError> {
        let tools = project_tool_definitions(&self.tools)?;
        let request = ProviderRequest::new(
            self.config.api_mode.clone(),
            self.config.model.clone(),
            transcript.to_vec(),
        )
        .with_tools(tools);
        request
            .validate()
            .map_err(|error| AgentError::Provider(error.to_string()))?;
        self.provider
            .complete(request)
            .await
            .map_err(provider_call_error)
    }

    async fn dispatch_tool_call(&self, call: &ProviderToolCall) -> ProviderMessage {
        let tool_call = match project_tool_call(call) {
            Ok(tool_call) => tool_call,
            Err(message) => {
                return failure_message(&call.id, &call.name, "malformed_arguments", &message);
            }
        };
        match self.tools.execute(&tool_call, &self.ctx).await {
            Ok(result) => tool_result_message(&call.name, &result),
            Err(error) => {
                let (code, detail) = dispatch_failure(&error);
                failure_message(&call.id, &call.name, code, &detail)
            }
        }
    }
}

#[derive(Clone, Copy)]
enum FailureKind {
    Provider,
    Tool,
}

fn validate_config(config: &AgentConfig) -> Result<(), AgentError> {
    if config.model.trim().is_empty() {
        return Err(AgentError::Configuration(
            "model must not be empty".to_string(),
        ));
    }
    if config.api_mode.as_str().trim().is_empty() {
        return Err(AgentError::Configuration(
            "api_mode must not be empty".to_string(),
        ));
    }
    Ok(())
}

fn prepend_system_prompt(
    transcript: &mut Vec<ProviderMessage>,
    system_prompt: &str,
) -> Option<ProviderMessage> {
    let starts_with_system = transcript
        .first()
        .is_some_and(|message| message.role == MessageRole::System);
    if starts_with_system {
        return None;
    }
    let message = ProviderMessage::system(system_prompt);
    transcript.insert(0, message.clone());
    Some(message)
}

fn deadline_exceeded(started: Instant, config: &AgentConfig) -> bool {
    started.elapsed() >= config.max_turn_duration
}

/// Running counters for one turn, kept together so the stop helper stays small.
#[derive(Debug, Default, Clone, Copy)]
struct Tally {
    iterations: usize,
    tool_calls: usize,
    input_tokens: u64,
    output_tokens: u64,
}

fn stopped(
    messages: Vec<ProviderMessage>,
    final_text: String,
    stop_reason: TurnStopReason,
    tally: Tally,
    started: Instant,
) -> TurnOutcome {
    TurnOutcome {
        messages,
        final_text,
        iterations: tally.iterations,
        tool_calls: tally.tool_calls,
        stop_reason,
        input_tokens: tally.input_tokens,
        output_tokens: tally.output_tokens,
        duration: started.elapsed(),
    }
}

fn provider_call_error(error: ProviderCallError) -> AgentError {
    AgentError::Provider(error.to_string())
}

fn reported_message(error: &ProviderError) -> String {
    let message = if error.message.trim().is_empty() {
        "provider reported an error".to_string()
    } else {
        error.message.clone()
    };
    match error.code.as_deref().filter(|code| !code.trim().is_empty()) {
        Some(code) => format!("{code}: {message}"),
        None => message,
    }
}

fn accumulate_usage(
    input_tokens: &mut u64,
    output_tokens: &mut u64,
    usage: Option<&ProviderUsage>,
) {
    let Some(usage) = usage else {
        return;
    };
    *input_tokens = input_tokens.saturating_add(usage.input_tokens.unwrap_or(0));
    *output_tokens = output_tokens.saturating_add(usage.output_tokens.unwrap_or(0));
}

fn assistant_messages(messages: &[ProviderMessage]) -> Vec<ProviderMessage> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::Assistant)
        .cloned()
        .collect()
}

fn collect_tool_calls(messages: &[ProviderMessage]) -> Vec<ProviderToolCall> {
    messages
        .iter()
        .flat_map(|message| message.tool_calls.iter().cloned())
        .collect()
}

fn assistant_text(messages: &[ProviderMessage]) -> String {
    let mut parts = Vec::new();
    for message in messages {
        if message.role != MessageRole::Assistant {
            continue;
        }
        if let Some(text) = content_text(&message.content) {
            if !text.is_empty() {
                parts.push(text);
            }
        }
    }
    parts.join("\n")
}

fn content_text(content: &JsonValue) -> Option<String> {
    match content {
        JsonValue::Null => None,
        JsonValue::String(text) => Some(text.clone()),
        other => serde_json::to_string(other).ok(),
    }
}

fn append_messages(
    transcript: &mut Vec<ProviderMessage>,
    messages: &[ProviderMessage],
    added: &mut Vec<ProviderMessage>,
    kind: FailureKind,
) -> Result<(), AgentError> {
    if messages.is_empty() {
        return Ok(());
    }
    let mut preview = transcript.clone();
    preview.extend(messages.iter().cloned());
    validate_message_transcript(&preview).map_err(|error| match kind {
        FailureKind::Provider => AgentError::Provider(error.to_string()),
        FailureKind::Tool => AgentError::Tool(error.to_string()),
    })?;
    transcript.extend(messages.iter().cloned());
    added.extend(messages.iter().cloned());
    Ok(())
}

fn project_tool_definitions(
    registry: &ToolRegistry,
) -> Result<Vec<provider_wire::ToolDefinition>, AgentError> {
    let mut projected = Vec::with_capacity(registry.len());
    for definition in registry.definitions() {
        let parameters = value_to_json(&definition.parameters).map_err(|error| {
            AgentError::Configuration(format!(
                "tool '{}' parameters could not be projected: {error}",
                definition.name
            ))
        })?;
        let mut tool = provider_wire::ToolDefinition::new(definition.name, parameters);
        if !definition.description.is_empty() {
            tool = tool.with_description(definition.description);
        }
        projected.push(tool);
    }
    Ok(projected)
}

fn project_tool_call(call: &ProviderToolCall) -> Result<ToolCall, String> {
    let arguments = tool_arguments(&call.arguments)?;
    ToolCall::new(call.id.clone(), call.name.clone(), arguments).map_err(|error| error.to_string())
}

fn tool_arguments(arguments: &JsonValue) -> Result<serde_json::Value, String> {
    let value = json_to_value(arguments)?;
    if let serde_json::Value::String(raw) = &value {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(raw) {
            return Ok(parsed);
        }
    }
    Ok(value)
}

fn value_to_json(value: &serde_json::Value) -> Result<JsonValue, String> {
    let raw = serde_json::to_string(value).map_err(|error| error.to_string())?;
    serde_json::from_str(&raw).map_err(|error| error.to_string())
}

fn json_to_value(value: &JsonValue) -> Result<serde_json::Value, String> {
    let raw = serde_json::to_string(value).map_err(|error| error.to_string())?;
    serde_json::from_str(&raw).map_err(|error| error.to_string())
}

fn dispatch_failure(error: &ToolDispatchError) -> (&'static str, String) {
    let code = match error {
        ToolDispatchError::UnknownTool(_) => "unknown_tool",
        ToolDispatchError::InvalidArguments { .. } => "invalid_arguments",
        ToolDispatchError::Execution { .. } => "execution",
    };
    (code, error.to_string())
}

fn failure_message(call_id: &str, tool_name: &str, code: &str, detail: &str) -> ProviderMessage {
    let detail = clamp_text(detail);
    let message = if detail.is_empty() {
        code.to_string()
    } else {
        format!("{code}: {detail}")
    };
    let message = clamp_text(&message);
    if let Ok(error) = ToolError::new(code, message.clone(), false) {
        if let Ok(result) = ToolResult::failure(call_id, error, ResultMetadata::default()) {
            return tool_result_message(tool_name, &result);
        }
    }
    ProviderToolResult::new(call_id, JsonValue::String(message))
        .with_tool_name(tool_name.to_string())
        .with_error(true)
        .to_message()
}

fn tool_result_message(tool_name: &str, result: &ToolResult) -> ProviderMessage {
    ProviderToolResult::new(
        result.tool_call_id.clone(),
        JsonValue::String(result.content.clone()),
    )
    .with_tool_name(tool_name.to_string())
    .with_error(result.is_error)
    .to_message()
}

fn clamp_text(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT_CHARS {
        return text.to_string();
    }
    text.chars().take(MAX_TEXT_CHARS).collect()
}
