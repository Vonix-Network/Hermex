use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{now_seconds, MessageInput, SessionMessage, SessionStore, UsageRecord};
use crate::provider::{
    catalog, default_provider_registry, CompletionMode, Provider, ProviderConversationRequest,
    ProviderMessage, ProviderRegistry, ProviderRoute, ProviderToolCall, ProviderToolCallingRequest,
    Usage, MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES, MAX_PROVIDER_TOOL_CALLS,
    MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES, MAX_PROVIDER_TOOL_CALL_ID_BYTES,
    MAX_PROVIDER_TOOL_NAME_BYTES, MAX_TOOL_CONVERSATION_MESSAGES,
};
use crate::tools::{
    CancelToken, DispatchRequest, DispatchStatus, Scope, ToolErrorCode, ToolRuntime,
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Default maximum number of provider tool-call rounds in one user turn.
pub const DEFAULT_MAX_TOOL_ROUNDS: u32 = 3;
/// Absolute ceiling accepted for [`AgentToolOptions::max_rounds`].
pub const MAX_TOOL_ROUNDS_LIMIT: u32 = 16;
/// Default maximum number of tool calls in one user turn.
pub const DEFAULT_MAX_TOOL_CALLS: u32 = 8;
/// Absolute ceiling accepted for [`AgentToolOptions::max_calls`].
pub const MAX_TOOL_CALLS_LIMIT: u32 = 64;
/// Default maximum number of tool calls in one provider response.
pub const DEFAULT_MAX_TOOL_CALLS_PER_ROUND: u32 = 4;
/// Absolute ceiling accepted for [`AgentToolOptions::max_calls_per_round`].
pub const MAX_TOOL_CALLS_PER_ROUND_LIMIT: u32 = 8;

/// Atomic commit boundary for one tool-call round.
///
/// The ordinary agent path appends the assistant tool-call row and its tool results directly
/// to its own store. A gateway also owns a session/admission terminal claim, so it supplies a
/// fence that must check that claim and append the rows under the same lock that guards the
/// claim. Returning an error aborts the turn before the rows are written. A fence that observes
/// a cancelled admission must return the `tool loop cancelled` invalid-input error so the
/// gateway reports one cancelled terminal outcome.
pub trait ToolRoundCommitFence: Send + Sync + std::fmt::Debug {
    fn commit_tool_round(
        &self,
        store: &SessionStore,
        session_id: &str,
        batch: &[MessageInput],
        usage: &UsageRecord,
    ) -> Result<(), AppError>;
}

/// Bounds and identity for one bounded tool-calling turn.
#[derive(Clone, Debug)]
pub struct AgentToolOptions {
    /// Scope checked by [`ToolRuntime::dispatch`] before any handler runs.
    pub scope: Scope,
    /// Optional cooperative cancellation token shared with every dispatch.
    pub cancel: Option<CancelToken>,
    /// Maximum provider tool-call rounds. A final text response may follow the
    /// last round; another tool-call round is refused.
    pub max_rounds: u32,
    /// Maximum total tool calls across all rounds in this turn.
    pub max_calls: u32,
    /// Maximum calls accepted in one provider response.
    pub max_calls_per_round: u32,
    /// Optional per-dispatch timeout. The runtime still clamps it to its own cap.
    pub timeout: Option<Duration>,
    /// Optional absolute deadline for the whole turn. When set, no provider request or
    /// dispatch starts after it, and each dispatch timeout is clamped to the remaining time.
    pub deadline: Option<Instant>,
    /// When set, a successful final assistant text is returned to the caller instead of
    /// being appended to the durable transcript. The caller owns that final commit and
    /// can check its own quotas or lifecycle state first. Earlier tool-round rows are
    /// still persisted normally. Defaults to `false`.
    pub defer_final_assistant_commit: bool,
    /// Optional atomic fence for tool-round rows. `None` keeps the ordinary direct append.
    /// The gateway-owned provider turn supplies a fence bound to its session/admission
    /// terminal claim so a round that completes after cancellation writes nothing.
    pub tool_round_fence: Option<Arc<dyn ToolRoundCommitFence>>,
}

impl Default for AgentToolOptions {
    fn default() -> Self {
        Self {
            scope: Scope::Local,
            cancel: None,
            max_rounds: DEFAULT_MAX_TOOL_ROUNDS,
            max_calls: DEFAULT_MAX_TOOL_CALLS,
            max_calls_per_round: DEFAULT_MAX_TOOL_CALLS_PER_ROUND,
            timeout: None,
            deadline: None,
            defer_final_assistant_commit: false,
            tool_round_fence: None,
        }
    }
}

impl AgentToolOptions {
    pub fn validate(&self) -> Result<(), AppError> {
        if self.max_rounds > MAX_TOOL_ROUNDS_LIMIT {
            return Err(AppError::InvalidInput(format!(
                "max tool rounds must be at most {MAX_TOOL_ROUNDS_LIMIT}"
            )));
        }
        if self.max_calls == 0 || self.max_calls > MAX_TOOL_CALLS_LIMIT {
            return Err(AppError::InvalidInput(format!(
                "max tool calls must be between 1 and {MAX_TOOL_CALLS_LIMIT}"
            )));
        }
        if self.max_calls_per_round == 0
            || self.max_calls_per_round > MAX_TOOL_CALLS_PER_ROUND_LIMIT
        {
            return Err(AppError::InvalidInput(format!(
                "max tool calls per round must be between 1 and {MAX_TOOL_CALLS_PER_ROUND_LIMIT}"
            )));
        }
        if matches!(self.timeout, Some(timeout) if timeout.is_zero()) {
            return Err(AppError::InvalidInput(
                "tool timeout must be positive".into(),
            ));
        }
        Ok(())
    }
}

pub struct Agent {
    home: ProfileHome,
    route: ProviderRoute,
    registry: ProviderRegistry,
    tools: ToolRuntime,
    store: SessionStore,
}

impl Agent {
    pub fn open(home: ProfileHome, route: ProviderRoute) -> Result<Self, AppError> {
        Self::open_with_registry(home, route, default_provider_registry())
    }

    pub fn open_with_registry(
        home: ProfileHome,
        route: ProviderRoute,
        registry: ProviderRegistry,
    ) -> Result<Self, AppError> {
        Self::open_with_registry_and_tools(
            home.clone(),
            route,
            registry,
            ToolRuntime::production_for_home(home),
        )
    }

    pub fn open_with_registry_and_tools(
        home: ProfileHome,
        route: ProviderRoute,
        registry: ProviderRegistry,
        tools: ToolRuntime,
    ) -> Result<Self, AppError> {
        let store = SessionStore::open(&home)?;
        Ok(Self {
            home,
            route,
            registry,
            tools,
            store,
        })
    }

    pub fn chat(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_mode(message, session_id, title, CompletionMode::NonStreaming)
    }

    pub fn chat_with_mode(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        mode: CompletionMode,
    ) -> Result<(String, String), AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        let session = self.resolve_session(session_id, title)?;
        self.store.append_message(&session, "user", message)?;
        let transcript = provider_messages(&self.store.read_messages(&session)?)?;
        let provider = self.registry.resolve(&self.route)?;
        let response = provider
            .execute_conversation(&ProviderConversationRequest {
                model: &self.route.model,
                messages: &transcript,
                mode,
            })
            .map_err(AppError::from)?;
        if !response.tool_calls.is_empty() {
            return Err(AppError::InvalidInput(
                "provider returned tool calls on the text chat path; use chat with tools".into(),
            ));
        }
        let usage = usage_record(&self.route, &response.usage);
        self.store.append_messages_with_usage(
            &session,
            &[MessageInput::new(
                "assistant",
                &response.content,
                now_seconds(),
            )],
            Some(&usage),
        )?;
        Ok((session, response.content))
    }
    fn resolve_session(
        &self,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<String, AppError> {
        match session_id {
            Some(value) if !value.trim().is_empty() => {
                let summary = self
                    .store
                    .get(value)?
                    .ok_or_else(|| AppError::InvalidInput(format!("session not found: {value}")))?;
                if summary.profile != self.home.name {
                    return Err(AppError::InvalidInput(
                        "durable session belongs to another profile".into(),
                    ));
                }
                Ok(value.to_owned())
            }
            _ => self
                .store
                .create_session(&self.home.name, &self.route.model, title),
        }
    }

    /// Run one user turn through the explicitly bounded tool-calling loop with
    /// default limits and local scope.
    pub fn chat_with_tools(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_tools_options(message, session_id, title, &AgentToolOptions::default())
    }

    /// Production tool-call loop over the runtime's registered tools.
    ///
    /// Invariants:
    /// - malformed, duplicate, oversized, unknown, catalog-only, and
    ///   unauthorized calls never reach a handler;
    /// - every executed or refused call is paired with exactly one tool result
    ///   row, persisted atomically with its assistant tool-call row;
    /// - no follow-up provider request is made after cancellation;
    /// - an over-limit provider round is refused before any row is written.
    pub fn chat_with_tools_options(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        options: &AgentToolOptions,
    ) -> Result<(String, String), AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        options.validate()?;
        let session = self.resolve_session(session_id, title)?;
        self.store.append_message(&session, "user", message)?;
        let provider = self.registry.resolve(&self.route)?;
        let messages = provider_messages(&self.store.read_messages(&session)?)?;
        let (content, _) = self.run_tool_turn(&session, messages, &*provider, options)?;
        Ok((session, content))
    }

    /// Run one tool-calling turn on an already-created durable session with an explicit
    /// provider. The session must exist and belong to this agent's profile. The caller owns
    /// the provider route and its bounds; this method never resolves or overrides it.
    /// Durable history is replayed into the provider request.
    pub fn chat_existing_with_tools_options_and_provider(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<String, AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.store.append_message(session_id, "user", message)?;
        let messages = provider_messages(&self.store.read_messages(session_id)?)?;
        self.run_tool_turn(session_id, messages, provider, options)
            .map(|(content, _)| content)
    }

    /// Run a gateway-owned turn using only the newly admitted user prompt.
    ///
    /// The durable transcript remains authoritative for resume and audit, but the gateway
    /// protocol's established provider wire contract sends one current prompt per admission.
    /// Keeping this boundary explicit also prevents bounded gateway requests from replaying
    /// large prior assistant rows into the tool-calling message cap.
    pub fn chat_existing_with_tools_options_and_provider_current_turn(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<String, AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.store.append_message(session_id, "user", message)?;
        self.run_tool_turn(
            session_id,
            vec![ProviderMessage::user(message)],
            provider,
            options,
        )
        .map(|(content, _)| content)
    }

    /// Gateway-owned turn variant that also returns the final provider call's usage. Tool-round
    /// usage is already committed by the round fence; the caller commits the final assistant row
    /// and this final usage in one transaction.
    pub fn chat_existing_with_tools_options_and_provider_current_turn_with_usage(
        &self,
        session_id: &str,
        message: &str,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<(String, UsageRecord), AppError> {
        self.validate_existing_tool_turn(session_id, message, options)?;
        self.store.append_message(session_id, "user", message)?;
        self.run_tool_turn(
            session_id,
            vec![ProviderMessage::user(message)],
            provider,
            options,
        )
    }

    fn validate_existing_tool_turn(
        &self,
        session_id: &str,
        message: &str,
        options: &AgentToolOptions,
    ) -> Result<(), AppError> {
        if session_id.trim().is_empty() {
            return Err(AppError::InvalidInput(
                "session_id must not be empty".into(),
            ));
        }
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        options.validate()?;
        let summary = self
            .store
            .get(session_id)?
            .ok_or_else(|| AppError::InvalidInput(format!("session not found: {session_id}")))?;
        if summary.profile != self.home.name {
            return Err(AppError::InvalidInput(
                "durable session belongs to another profile".into(),
            ));
        }
        Ok(())
    }

    fn run_tool_turn(
        &self,
        session: &str,
        mut messages: Vec<ProviderMessage>,
        provider: &dyn Provider,
        options: &AgentToolOptions,
    ) -> Result<(String, UsageRecord), AppError> {
        let definitions = self.tools.definitions();
        let mut seen_call_ids = BTreeSet::new();
        let mut total_calls = 0u32;
        let mut rounds = 0u32;

        loop {
            check_turn_stop(options)?;
            let response = provider
                .execute_tool_calling(&ProviderToolCallingRequest {
                    model: &self.route.model,
                    messages: &messages,
                    tools: &definitions,
                })
                .map_err(AppError::from)?;
            // A provider call that straddled the turn deadline must not commit its text.
            check_turn_deadline(options)?;
            let call_usage = usage_record(&self.route, &response.usage);

            if response.tool_calls.is_empty() {
                if response.finish_reason.as_deref() == Some("tool_calls") {
                    return Err(AppError::Provider(
                        "provider declared a tool-call finish reason without tool calls".into(),
                    ));
                }
                if !options.defer_final_assistant_commit {
                    self.store.append_messages_with_usage(
                        session,
                        &[MessageInput::new(
                            "assistant",
                            &response.content,
                            now_seconds(),
                        )],
                        Some(&call_usage),
                    )?;
                }
                return Ok((response.content, call_usage));
            }

            if rounds >= options.max_rounds {
                return Err(AppError::InvalidInput(format!(
                    "tool loop refused a tool-call round after the maximum of {} round(s); no calls were persisted or executed",
                    options.max_rounds
                )));
            }
            validate_tool_batch(
                &response.tool_calls,
                options,
                total_calls,
                &mut seen_call_ids,
            )?;
            total_calls = total_calls.saturating_add(response.tool_calls.len() as u32);

            let mut results = Vec::with_capacity(response.tool_calls.len());
            let mut cancelled = options
                .cancel
                .as_ref()
                .is_some_and(CancelToken::is_cancelled);
            let mut deadline_hit = options
                .deadline
                .is_some_and(|deadline| Instant::now() >= deadline);
            for call in &response.tool_calls {
                if cancelled {
                    results.push(ToolResultInput {
                        call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: skipped_tool_result(),
                    });
                    continue;
                }
                if deadline_hit {
                    results.push(ToolResultInput {
                        call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        content: deadline_tool_result(),
                    });
                    continue;
                }
                let mut request =
                    DispatchRequest::new(&call.name, &call.arguments).scope(options.scope);
                if let Some(remaining) = remaining_turn_time(options) {
                    if remaining.is_zero() {
                        deadline_hit = true;
                        results.push(ToolResultInput {
                            call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            content: deadline_tool_result(),
                        });
                        continue;
                    }
                    let timeout = options
                        .timeout
                        .map_or(remaining, |configured| configured.min(remaining));
                    request = request.timeout(timeout);
                } else if let Some(timeout) = options.timeout {
                    request = request.timeout(timeout);
                }
                if let Some(token) = &options.cancel {
                    request = request.cancel(token.clone());
                }
                let outcome = if self.tools.is_interactive_tool(&call.name) {
                    // Interactive tools park an explicit turn worker; they never run on the
                    // synchronous dispatch deadline.
                    self.tools.dispatch_interactive(request)
                } else {
                    self.tools.dispatch(request)
                };
                if outcome.status == DispatchStatus::Cancelled {
                    cancelled = true;
                } else if outcome.status == DispatchStatus::Timeout && options.deadline.is_some() {
                    deadline_hit = true;
                }
                results.push(ToolResultInput {
                    call_id: call.id.clone(),
                    tool_name: outcome.tool,
                    content: outcome.content,
                });
            }

            let created_at = now_seconds();
            let tool_calls = Value::Array(
                response
                    .tool_calls
                    .iter()
                    .map(ProviderToolCall::wire_value)
                    .collect(),
            );
            let mut batch = Vec::with_capacity(1 + results.len());
            batch.push(MessageInput::assistant_tool_calls(
                &response.content,
                tool_calls,
                created_at,
            ));
            for result in &results {
                batch.push(MessageInput::tool_result(
                    &result.call_id,
                    &result.tool_name,
                    &result.content,
                    created_at,
                ));
            }
            match &options.tool_round_fence {
                Some(fence) => {
                    fence.commit_tool_round(&self.store, session, &batch, &call_usage)?
                }
                None => {
                    self.store
                        .append_messages_with_usage(session, &batch, Some(&call_usage))?;
                }
            }

            messages.push(ProviderMessage::assistant_tool_calls(
                &response.content,
                response.tool_calls.clone(),
            ));
            for result in results {
                messages.push(ProviderMessage::tool(
                    result.call_id,
                    result.tool_name,
                    result.content,
                ));
            }
            rounds = rounds.saturating_add(1);
            if cancelled {
                return Err(tool_loop_cancelled());
            }
            if deadline_hit {
                return Err(turn_deadline_expired());
            }
        }
    }

    pub fn sessions(
        &self,
        limit: u32,
    ) -> Result<Vec<crate::persistence::SessionSummary>, AppError> {
        self.store.list(limit)
    }

    pub fn resume(&self, session_id: &str) -> Result<crate::persistence::SessionResume, AppError> {
        self.store.resume(session_id)
    }
}

struct ToolResultInput {
    call_id: String,
    tool_name: String,
    content: String,
}

/// Convert one provider call's decoded usage into the durable ledger row. A provider-reported
/// cost wins; otherwise the catalog prices the call only when its exact model has a rate card.
fn usage_record(route: &ProviderRoute, usage: &Usage) -> UsageRecord {
    UsageRecord {
        prompt_tokens: usage.prompt_tokens.unwrap_or(0),
        completion_tokens: usage.completion_tokens.unwrap_or(0),
        cached_tokens: usage.cached_tokens.unwrap_or(0),
        cache_creation_tokens: usage.cache_creation_tokens.unwrap_or(0),
        reasoning_tokens: usage.reasoning_tokens.unwrap_or(0),
        cost_usd: usage
            .cost_usd
            .or_else(|| catalog::usage_cost_usd(&route.provider, &route.model, usage)),
    }
}
fn provider_messages(messages: &[SessionMessage]) -> Result<Vec<ProviderMessage>, AppError> {
    let mut converted = Vec::with_capacity(messages.len());
    for message in messages {
        match message.role.as_str() {
            "user" => {
                if message.tool_name.is_some()
                    || message.tool_call_id.is_some()
                    || message.tool_calls.is_some()
                {
                    return Err(AppError::InvalidInput(
                        "durable user message carries tool fields".into(),
                    ));
                }
                converted.push(ProviderMessage::user(&message.content));
            }
            "assistant" => {
                if message.tool_name.is_some() || message.tool_call_id.is_some() {
                    return Err(AppError::InvalidInput(
                        "durable assistant message carries tool-result fields".into(),
                    ));
                }
                let calls = message
                    .tool_calls
                    .as_ref()
                    .map(parse_provider_tool_calls)
                    .transpose()?
                    .unwrap_or_default();
                converted.push(ProviderMessage::assistant_tool_calls(
                    &message.content,
                    calls,
                ));
            }
            "tool" => {
                let tool_call_id = message.tool_call_id.as_deref().ok_or_else(|| {
                    AppError::InvalidInput("durable tool message is missing tool_call_id".into())
                })?;
                let tool_name = message.tool_name.as_deref().ok_or_else(|| {
                    AppError::InvalidInput("durable tool message is missing tool_name".into())
                })?;
                converted.push(ProviderMessage::tool(
                    tool_call_id,
                    tool_name,
                    &message.content,
                ));
            }
            role => {
                return Err(AppError::InvalidInput(format!(
                    "unsupported durable message role: {role:?}"
                )));
            }
        }
    }
    if converted.is_empty() {
        return Err(AppError::InvalidInput(
            "durable session has no messages to send".into(),
        ));
    }
    if converted.len() > MAX_TOOL_CONVERSATION_MESSAGES {
        return Err(AppError::InvalidInput(
            "durable session exceeds the bounded conversation length".into(),
        ));
    }
    Ok(converted)
}

fn parse_provider_tool_calls(value: &Value) -> Result<Vec<ProviderToolCall>, AppError> {
    let entries = value.as_array().ok_or_else(|| {
        AppError::InvalidInput("durable assistant tool_calls must be an array".into())
    })?;
    if entries.is_empty() || entries.len() > MAX_PROVIDER_TOOL_CALLS {
        return Err(AppError::InvalidInput(
            "durable assistant tool_calls exceed the bounded call count".into(),
        ));
    }
    let mut ids = BTreeSet::new();
    let mut total_arguments = 0usize;
    let mut calls = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let object = entry.as_object().ok_or_else(|| {
            AppError::InvalidInput(format!("durable tool call {index} is not an object"))
        })?;
        let id = object.get("id").and_then(Value::as_str).ok_or_else(|| {
            AppError::InvalidInput(format!("durable tool call {index} has no string id"))
        })?;
        if !valid_tool_call_identity(id, MAX_PROVIDER_TOOL_CALL_ID_BYTES)
            || !ids.insert(id.to_owned())
        {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an invalid or duplicate id"
            )));
        }
        if object.get("type").and_then(Value::as_str) != Some("function") {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an unsupported type"
            )));
        }
        let function = object
            .get("function")
            .and_then(Value::as_object)
            .ok_or_else(|| {
                AppError::InvalidInput(format!("durable tool call {index} has no function object"))
            })?;
        let name = function
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "durable tool call {index} has no string function name"
                ))
            })?;
        if !valid_tool_name(name) {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} has an invalid function name"
            )));
        }
        let arguments = function
            .get("arguments")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                AppError::InvalidInput(format!(
                    "durable tool call {index} has no string function arguments"
                ))
            })?;
        if arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
            return Err(AppError::InvalidInput(format!(
                "durable tool call {index} arguments exceed the bounded size"
            )));
        }
        total_arguments = total_arguments.saturating_add(arguments.len());
        if total_arguments > MAX_PROVIDER_TOOL_ARGUMENTS_TOTAL_BYTES {
            return Err(AppError::InvalidInput(
                "durable tool-call arguments exceed the bounded total".into(),
            ));
        }
        calls.push(ProviderToolCall::new(id, name, arguments));
    }
    Ok(calls)
}

pub(crate) fn tool_loop_cancelled() -> AppError {
    AppError::InvalidInput("tool loop cancelled; no follow-up provider request was made".to_owned())
}

fn turn_deadline_expired() -> AppError {
    AppError::Deadline(
        "tool turn deadline expired; no follow-up provider request was made".to_owned(),
    )
}

fn check_turn_deadline(options: &AgentToolOptions) -> Result<(), AppError> {
    if options
        .deadline
        .is_some_and(|deadline| Instant::now() >= deadline)
    {
        return Err(turn_deadline_expired());
    }
    Ok(())
}

fn check_turn_stop(options: &AgentToolOptions) -> Result<(), AppError> {
    if options
        .cancel
        .as_ref()
        .is_some_and(CancelToken::is_cancelled)
    {
        return Err(tool_loop_cancelled());
    }
    check_turn_deadline(options)
}

fn remaining_turn_time(options: &AgentToolOptions) -> Option<Duration> {
    options
        .deadline
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

fn deadline_tool_result() -> String {
    json!({
        "error": "tool not executed: turn deadline expired before dispatch",
        "code": ToolErrorCode::Timeout.as_str(),
    })
    .to_string()
}

fn skipped_tool_result() -> String {
    json!({
        "error": "tool not executed: turn cancelled before dispatch",
        "code": ToolErrorCode::Cancelled.as_str(),
    })
    .to_string()
}

fn valid_tool_call_identity(value: &str, max: usize) -> bool {
    !value.is_empty() && value.len() <= max && value.bytes().all(|byte| byte.is_ascii_graphic())
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_PROVIDER_TOOL_NAME_BYTES
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
}

fn validate_tool_batch(
    calls: &[ProviderToolCall],
    options: &AgentToolOptions,
    total_calls: u32,
    seen_call_ids: &mut BTreeSet<String>,
) -> Result<(), AppError> {
    if calls.len() > options.max_calls_per_round as usize {
        return Err(AppError::InvalidInput(format!(
            "provider response exceeds the {}-call per-round limit; no calls were persisted or executed",
            options.max_calls_per_round
        )));
    }
    if total_calls.saturating_add(calls.len() as u32) > options.max_calls {
        return Err(AppError::InvalidInput(format!(
            "tool turn would exceed the {} total call limit; no calls were persisted or executed",
            options.max_calls
        )));
    }
    let mut batch_ids = BTreeSet::new();
    for (index, call) in calls.iter().enumerate() {
        if !valid_tool_call_identity(&call.id, MAX_PROVIDER_TOOL_CALL_ID_BYTES) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} has an invalid id; no calls were persisted or executed"
            )));
        }
        if seen_call_ids.contains(&call.id) || !batch_ids.insert(call.id.clone()) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} repeats a tool-call id; no calls were persisted or executed"
            )));
        }
        if !valid_tool_name(&call.name) {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} has an invalid name; no calls were persisted or executed"
            )));
        }
        if call.arguments.len() > MAX_PROVIDER_TOOL_CALL_ARGUMENT_BYTES {
            return Err(AppError::InvalidInput(format!(
                "provider tool call {index} arguments exceed the bounded argument size; no calls were persisted or executed"
            )));
        }
    }
    for call in calls {
        seen_call_ids.insert(call.id.clone());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Agent;
    use crate::home::ProfileHome;
    use crate::provider::{CompletionMode, ProviderRoute};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn unsupported_streaming_does_not_append_assistant_output() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hermes-agent-provider-test-{}-{suffix}",
            std::process::id()
        ));
        let home =
            ProfileHome::resolve_from(Some("runtime"), Some(root.clone().into_os_string()), None)
                .unwrap();
        let agent = Agent::open(
            home,
            ProviderRoute {
                provider: "mock".into(),
                model: "mock".into(),
                base_url: None,
            },
        )
        .unwrap();

        let error = agent
            .chat_with_mode("hello", None, None, CompletionMode::Streaming)
            .unwrap_err();

        assert!(error.to_string().contains("streaming"));
        assert_eq!(agent.sessions(10).unwrap()[0].message_count, 1);
        fs::remove_dir_all(root).unwrap();
    }
}
