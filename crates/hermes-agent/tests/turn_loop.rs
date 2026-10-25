//! Offline turn-loop tests. The provider is scripted in-process. Nothing here
//! opens a socket.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use hermes_agent::{AgentConfig, AgentError, TurnRunner, TurnStopReason};
use hermes_core::tool_contract::{ResultMetadata, ToolCall, ToolDefinition, ToolResult};
use hermes_provider::{ChatProvider, ProviderCallError};
use hermes_tools::{Tool, ToolContext, ToolDispatchError, ToolRegistry};
use hermes_transport::provider_wire::{
    validate_message_transcript, ApiMode, JsonValue, MessageRole, ProviderError, ProviderMessage,
    ProviderRequest, ProviderResponse, ProviderToolCall, ProviderUsage,
};

struct FakeProvider {
    responses: Mutex<VecDeque<ProviderResponse>>,
    repeat_tool: Option<String>,
    calls: AtomicUsize,
    delay: Duration,
    seen: Mutex<Vec<ProviderRequest>>,
    transport_error: bool,
}

impl FakeProvider {
    fn script(responses: Vec<ProviderResponse>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(VecDeque::from(responses)),
            repeat_tool: None,
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            seen: Mutex::new(Vec::new()),
            transport_error: false,
        })
    }

    fn always_tool(name: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(VecDeque::new()),
            repeat_tool: Some(name.into()),
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            seen: Mutex::new(Vec::new()),
            transport_error: false,
        })
    }

    fn with_delay(self: Arc<Self>, delay: Duration) -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(lock(&self.responses).clone()),
            repeat_tool: self.repeat_tool.clone(),
            calls: AtomicUsize::new(0),
            delay,
            seen: Mutex::new(Vec::new()),
            transport_error: self.transport_error,
        })
    }

    fn failing() -> Arc<Self> {
        Arc::new(Self {
            responses: Mutex::new(VecDeque::new()),
            repeat_tool: None,
            calls: AtomicUsize::new(0),
            delay: Duration::ZERO,
            seen: Mutex::new(Vec::new()),
            transport_error: true,
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<ProviderRequest> {
        lock(&self.seen).clone()
    }
}

#[async_trait]
impl ChatProvider for FakeProvider {
    fn route_name(&self) -> String {
        "fake".to_string()
    }

    async fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderCallError> {
        let call_index = self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        lock(&self.seen).push(request);
        if self.transport_error {
            return Err(ProviderCallError::Transport(
                "synthetic transport failure".to_string(),
            ));
        }
        if let Some(name) = &self.repeat_tool {
            return Ok(tool_response(format!("call-{call_index}"), name));
        }
        lock(&self.responses).pop_front().ok_or_else(|| {
            ProviderCallError::Transport("scripted provider has no response left".to_string())
        })
    }
}

struct CounterTool {
    hits: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for CounterTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "counter",
            "Increment the in-process counter.",
            serde_json::json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {}
            }),
        )
        .expect("counter definition")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        self.hits.fetch_add(1, Ordering::SeqCst);
        ToolResult::success(call.id.clone(), "executed", ResultMetadata::default()).map_err(
            |error| ToolDispatchError::Execution {
                tool: "counter".to_string(),
                message: error.to_string(),
            },
        )
    }
}

struct BoomTool;

#[async_trait]
impl Tool for BoomTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            "boom",
            "Always fail.",
            serde_json::json!({"type": "object", "properties": {}}),
        )
        .expect("boom definition")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let _ = call;
        Err(ToolDispatchError::Execution {
            tool: "boom".to_string(),
            message: "nope".to_string(),
        })
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn config() -> AgentConfig {
    AgentConfig {
        system_prompt: "you are a test".to_string(),
        max_iterations: 4,
        max_tool_calls: 8,
        max_turn_duration: Duration::from_secs(30),
        model: "synthetic-model".to_string(),
        api_mode: ApiMode::ChatCompletions,
    }
}

fn context() -> ToolContext {
    ToolContext {
        workspace: std::env::temp_dir(),
        timeout: Duration::from_secs(5),
        write_allowed: false,
    }
}

fn registry_with(tool: Box<dyn Tool>) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    registry.register(tool);
    Arc::new(registry)
}

fn counter_registry(hits: Arc<AtomicUsize>) -> Arc<ToolRegistry> {
    registry_with(Box::new(CounterTool { hits }))
}

fn empty_registry() -> Arc<ToolRegistry> {
    Arc::new(ToolRegistry::new())
}

fn text_response(text: &str) -> ProviderResponse {
    ProviderResponse::success(
        ApiMode::ChatCompletions,
        "synthetic-model",
        vec![ProviderMessage::assistant(text)],
    )
}

fn tool_response(id: impl Into<String>, name: &str) -> ProviderResponse {
    ProviderResponse::success(
        ApiMode::ChatCompletions,
        "synthetic-model",
        vec![ProviderMessage::assistant_with_tool_calls(vec![
            ProviderToolCall::new(id, name, JsonValue::Object(Default::default())),
        ])],
    )
}

fn with_usage(mut response: ProviderResponse, input: u64, output: u64) -> ProviderResponse {
    response.usage = Some(ProviderUsage::new(input, output));
    response
}

fn runner(
    provider: Arc<FakeProvider>,
    tools: Arc<ToolRegistry>,
    config: AgentConfig,
) -> TurnRunner {
    TurnRunner::new(provider, tools, context(), config)
}

#[tokio::test]
async fn single_turn_completion_returns_assistant_text() {
    let provider = FakeProvider::script(vec![text_response("hello from the model")]);
    let mut transcript = Vec::new();
    let outcome = runner(Arc::clone(&provider), empty_registry(), config())
        .run_turn(&mut transcript, "hello")
        .await
        .expect("completion");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(outcome.final_text, "hello from the model");
    assert_eq!(outcome.iterations, 1);
    assert_eq!(outcome.tool_calls, 0);
    assert_eq!(outcome.input_tokens, 0);
    assert_eq!(outcome.output_tokens, 0);
    assert_eq!(provider.calls(), 1);
    assert_eq!(transcript.len(), 3);
    assert_eq!(transcript[0].role, MessageRole::System);
    assert_eq!(
        transcript[0].content,
        JsonValue::String("you are a test".to_string())
    );
    assert_eq!(transcript[1].role, MessageRole::User);
    assert_eq!(
        transcript[1].content,
        JsonValue::String("hello".to_string())
    );
    assert_eq!(transcript[2].role, MessageRole::Assistant);
    assert_eq!(outcome.messages, transcript);

    let seen = provider.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].model, "synthetic-model");
    assert_eq!(seen[0].api_mode, ApiMode::ChatCompletions);
    assert!(seen[0].tools.is_empty());
    assert_eq!(seen[0].messages.len(), 2);
}

#[tokio::test]
async fn one_tool_round_executes_and_feeds_the_result_back() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::script(vec![
        tool_response("call-1", "counter"),
        text_response("the counter ran"),
    ]);
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        counter_registry(Arc::clone(&hits)),
        config(),
    )
    .run_turn(&mut transcript, "count")
    .await
    .expect("tool round");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(outcome.final_text, "the counter ran");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 1);
    assert_eq!(provider.calls(), 2);
    validate_message_transcript(&transcript).expect("valid transcript");

    let tool_message = transcript
        .iter()
        .find(|message| message.role == MessageRole::Tool)
        .expect("tool result");
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call-1"));
    assert!(!tool_message.is_error);
    assert_eq!(
        tool_message.content,
        JsonValue::String("executed".to_string())
    );

    let seen = provider.seen();
    assert_eq!(seen[0].tools.len(), 1);
    assert_eq!(seen[0].tools[0].name, "counter");
    assert!(seen[0].tools[0]
        .description
        .as_deref()
        .is_some_and(|text| text.contains("counter")));
    assert_eq!(seen[1].messages.len(), 4);
    assert!(seen[1]
        .messages
        .iter()
        .any(|message| message.role == MessageRole::Tool));
}

#[tokio::test]
async fn iteration_ceiling_stops_before_another_provider_call() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::always_tool("counter");
    let mut settings = config();
    settings.max_iterations = 3;
    settings.max_tool_calls = 10;
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        counter_registry(Arc::clone(&hits)),
        settings,
    )
    .run_turn(&mut transcript, "keep going")
    .await
    .expect("ceiling");

    assert_eq!(outcome.stop_reason, TurnStopReason::MaxIterations);
    assert_eq!(outcome.iterations, 3);
    assert_eq!(provider.calls(), 3);
    assert_eq!(outcome.tool_calls, 3);
    assert_eq!(hits.load(Ordering::SeqCst), 3);
    validate_message_transcript(&transcript).expect("ceiling transcript");
}

#[tokio::test]
async fn zero_iteration_ceiling_does_not_call_the_provider() {
    let provider = FakeProvider::always_tool("counter");
    let mut settings = config();
    settings.max_iterations = 0;
    let mut transcript = Vec::new();
    let outcome = runner(Arc::clone(&provider), empty_registry(), settings)
        .run_turn(&mut transcript, "hello")
        .await
        .expect("zero ceiling");

    assert_eq!(outcome.stop_reason, TurnStopReason::MaxIterations);
    assert_eq!(outcome.iterations, 0);
    assert_eq!(provider.calls(), 0);
    assert_eq!(transcript.len(), 2);
}

#[tokio::test]
async fn tool_call_ceiling_stops_dispatch() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::always_tool("counter");
    let mut settings = config();
    settings.max_iterations = 6;
    settings.max_tool_calls = 2;
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        counter_registry(Arc::clone(&hits)),
        settings,
    )
    .run_turn(&mut transcript, "keep going")
    .await
    .expect("tool ceiling");

    assert_eq!(outcome.stop_reason, TurnStopReason::MaxToolCalls);
    assert_eq!(outcome.tool_calls, 2);
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(provider.calls(), 3);
    assert_eq!(outcome.iterations, 3);
    validate_message_transcript(&transcript).expect("tool ceiling transcript");
}

#[tokio::test]
async fn provider_failure_response_is_provider_reported() {
    let provider = FakeProvider::script(vec![ProviderResponse::failure(
        ApiMode::ChatCompletions,
        ProviderError::new("overloaded"),
    )]);
    let mut transcript = Vec::new();
    let error = runner(Arc::clone(&provider), empty_registry(), config())
        .run_turn(&mut transcript, "hello")
        .await
        .expect_err("provider failure");

    assert!(
        matches!(error, AgentError::ProviderReported(ref message) if message.contains("overloaded")),
        "got {error:?}"
    );
    assert!(transcript
        .iter()
        .all(|message| message.role != MessageRole::Assistant));
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn provider_transport_error_is_provider() {
    let provider = FakeProvider::failing();
    let mut transcript = Vec::new();
    let error = runner(Arc::clone(&provider), empty_registry(), config())
        .run_turn(&mut transcript, "hello")
        .await
        .expect_err("transport");

    assert!(
        matches!(error, AgentError::Provider(ref message) if message.contains("synthetic transport failure")),
        "got {error:?}"
    );
}

#[tokio::test]
async fn unknown_tool_appends_a_failure_and_continues() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::script(vec![
        tool_response("call-missing", "not_registered"),
        text_response("recovered"),
    ]);
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        counter_registry(Arc::clone(&hits)),
        config(),
    )
    .run_turn(&mut transcript, "call something")
    .await
    .expect("unknown tool continues");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(outcome.final_text, "recovered");
    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.tool_calls, 1);
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    validate_message_transcript(&transcript).expect("unknown tool transcript");

    let tool_message = transcript
        .iter()
        .find(|message| message.role == MessageRole::Tool)
        .expect("failure result");
    assert!(tool_message.is_error);
    assert_eq!(tool_message.tool_call_id.as_deref(), Some("call-missing"));
    match &tool_message.content {
        JsonValue::String(text) => {
            assert!(text.contains("not_registered"), "{text}");
            assert!(text.contains("unknown_tool"), "{text}");
        }
        other => panic!("expected string failure content, got {other:?}"),
    }
}

#[tokio::test]
async fn tool_execution_error_is_data_and_the_loop_continues() {
    let provider = FakeProvider::script(vec![
        tool_response("call-boom", "boom"),
        text_response("kept going"),
    ]);
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        registry_with(Box::new(BoomTool)),
        config(),
    )
    .run_turn(&mut transcript, "explode")
    .await
    .expect("tool error continues");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(outcome.final_text, "kept going");
    assert_eq!(outcome.iterations, 2);
    let tool_message = transcript
        .iter()
        .find(|message| message.role == MessageRole::Tool)
        .expect("failure result");
    assert!(tool_message.is_error);
    match &tool_message.content {
        JsonValue::String(text) => assert!(text.contains("nope"), "{text}"),
        other => panic!("expected string failure content, got {other:?}"),
    }
    validate_message_transcript(&transcript).expect("boom transcript");
}

#[tokio::test]
async fn malformed_tool_arguments_become_a_failure_result() {
    let hits = Arc::new(AtomicUsize::new(0));
    let bad = ProviderResponse::success(
        ApiMode::ChatCompletions,
        "synthetic-model",
        vec![ProviderMessage::assistant_with_tool_calls(vec![
            ProviderToolCall::new(
                "call-bad",
                "counter",
                JsonValue::Number("not-json".to_string()),
            ),
        ])],
    );
    let provider = FakeProvider::script(vec![bad, text_response("continued")]);
    let mut transcript = Vec::new();
    let outcome = runner(
        Arc::clone(&provider),
        counter_registry(Arc::clone(&hits)),
        config(),
    )
    .run_turn(&mut transcript, "bad args")
    .await
    .expect("malformed arguments continue");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(outcome.final_text, "continued");
    assert_eq!(hits.load(Ordering::SeqCst), 0);
    let tool_message = transcript
        .iter()
        .find(|message| message.role == MessageRole::Tool)
        .expect("failure result");
    assert!(tool_message.is_error);
    validate_message_transcript(&transcript).expect("malformed transcript");
}

#[tokio::test]
async fn usage_accumulates_across_provider_calls() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::script(vec![
        with_usage(tool_response("call-1", "counter"), 11, 4),
        with_usage(text_response("done"), 7, 6),
    ]);
    let mut transcript = Vec::new();
    let outcome = runner(Arc::clone(&provider), counter_registry(hits), config())
        .run_turn(&mut transcript, "count tokens")
        .await
        .expect("usage");

    assert_eq!(outcome.iterations, 2);
    assert_eq!(outcome.input_tokens, 18);
    assert_eq!(outcome.output_tokens, 10);
    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
}

#[tokio::test]
async fn slow_provider_stops_on_deadline() {
    let provider = FakeProvider::script(vec![text_response("late answer")])
        .with_delay(Duration::from_millis(450));
    let mut settings = config();
    settings.max_turn_duration = Duration::from_millis(100);
    settings.max_iterations = 4;
    let mut transcript = Vec::new();
    let outcome = runner(Arc::clone(&provider), empty_registry(), settings)
        .run_turn(&mut transcript, "be slow")
        .await
        .expect("deadline");

    assert_eq!(outcome.stop_reason, TurnStopReason::Deadline);
    assert_eq!(provider.calls(), 1);
    assert_eq!(outcome.iterations, 1);
    assert_eq!(outcome.final_text, "late answer");
    assert!(outcome.duration >= Duration::from_millis(100));
    assert!(transcript
        .iter()
        .any(|message| message.role == MessageRole::Assistant));
}

#[tokio::test]
async fn zero_deadline_does_not_call_the_provider() {
    let provider = FakeProvider::script(vec![text_response("should not run")]);
    let mut settings = config();
    settings.max_turn_duration = Duration::ZERO;
    let mut transcript = Vec::new();
    let outcome = runner(Arc::clone(&provider), empty_registry(), settings)
        .run_turn(&mut transcript, "hello")
        .await
        .expect("zero deadline");

    assert_eq!(outcome.stop_reason, TurnStopReason::Deadline);
    assert_eq!(outcome.iterations, 0);
    assert_eq!(provider.calls(), 0);
    assert!(outcome.final_text.is_empty());
}

#[tokio::test]
async fn transcript_validates_after_a_tool_round() {
    let hits = Arc::new(AtomicUsize::new(0));
    let provider = FakeProvider::script(vec![
        tool_response("call-42", "counter"),
        text_response("ok"),
    ]);
    let mut transcript = Vec::new();
    runner(Arc::clone(&provider), counter_registry(hits), config())
        .run_turn(&mut transcript, "check transcript")
        .await
        .expect("turn");

    validate_message_transcript(&transcript).expect("transcript integrity");
    let assistant = transcript
        .iter()
        .find(|message| !message.tool_calls.is_empty())
        .expect("assistant call");
    assert_eq!(assistant.role, MessageRole::Assistant);
    let call_id = assistant.tool_calls[0].id.as_str();
    let tool_messages: Vec<_> = transcript
        .iter()
        .filter(|message| message.role == MessageRole::Tool)
        .collect();
    assert_eq!(tool_messages.len(), 1);
    assert_eq!(tool_messages[0].tool_call_id.as_deref(), Some(call_id));
    assert_eq!(call_id, "call-42");
}

#[tokio::test]
async fn system_prompt_is_prepended_once_and_history_is_kept() {
    let provider = FakeProvider::script(vec![text_response("second")]);
    let mut transcript = vec![
        ProviderMessage::system("existing system"),
        ProviderMessage::user("earlier"),
        ProviderMessage::assistant("earlier reply"),
    ];
    let outcome = runner(Arc::clone(&provider), empty_registry(), config())
        .run_turn(&mut transcript, "next")
        .await
        .expect("second turn");

    assert_eq!(outcome.stop_reason, TurnStopReason::Completed);
    assert_eq!(
        transcript
            .iter()
            .filter(|message| message.role == MessageRole::System)
            .count(),
        1
    );
    assert_eq!(
        transcript[0].content,
        JsonValue::String("existing system".to_string())
    );
    assert_eq!(outcome.messages.len(), 2);
    assert_eq!(outcome.messages[0].role, MessageRole::User);
    assert_eq!(outcome.messages[1].role, MessageRole::Assistant);
    assert_eq!(transcript.len(), 5);
}

#[tokio::test]
async fn empty_model_is_a_configuration_error() {
    let provider = FakeProvider::script(vec![text_response("unused")]);
    let mut settings = config();
    settings.model = "  ".to_string();
    let mut transcript = Vec::new();
    let error = runner(provider, empty_registry(), settings)
        .run_turn(&mut transcript, "hello")
        .await
        .expect_err("empty model");

    assert!(
        matches!(error, AgentError::Configuration(_)),
        "got {error:?}"
    );
    assert!(transcript.is_empty());
}
