use hermes_agent_rs::provider::anthropic;
use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::{
    default_provider_registry, CompletionMode, DeltaSink, Provider, ProviderConversationRequest,
    ProviderDelta, ProviderErrorKind, ProviderMessage, ProviderRequest, ProviderToolCall,
    ProviderToolCallingRequest,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

struct FixtureServer {
    base_url: String,
    request: Receiver<Vec<u8>>,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<u8> {
        let request = self
            .request
            .recv()
            .expect("loopback provider request was not received");
        self.join.join().expect("loopback fixture server failed");
        request
    }
}

fn fixture_server(response: String) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, request) = mpsc::channel();
    let join = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept provider request");
        let mut request = Vec::new();
        stream
            .read_to_end(&mut request)
            .expect("read provider request");
        sender.send(request).expect("send captured request");
        stream
            .write_all(response.as_bytes())
            .expect("write provider response");
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        request,
        join,
    }
}

fn http_response(content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn request_head(request: &[u8]) -> String {
    std::str::from_utf8(request)
        .expect("UTF-8 request")
        .split("\r\n\r\n")
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn request_line(request: &[u8]) -> String {
    request_head(request)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

fn header(request: &[u8], name: &str) -> Option<String> {
    request_head(request).lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

fn request_body(request: &[u8]) -> Value {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured request JSON")
}

#[derive(Default)]
struct CollectedDeltas(Vec<ProviderDelta>);

impl DeltaSink for CollectedDeltas {
    fn on_delta(&mut self, delta: ProviderDelta) {
        self.0.push(delta);
    }
}

#[test]
fn default_registry_exposes_the_new_api_modes_and_defaults() {
    let registry = default_provider_registry();
    assert_eq!(
        registry.names(),
        vec![
            "anthropic".to_owned(),
            "custom".to_owned(),
            "gemini".to_owned(),
            "mock".to_owned(),
            "ollama".to_owned(),
            "openai-responses".to_owned(),
        ]
    );
    assert_eq!(
        registry
            .default_model("anthropic")
            .expect("anthropic default"),
        "claude-fable-5-2"
    );
    assert_eq!(
        registry.default_model("gemini").expect("gemini default"),
        "gemini-3.8-flash"
    );
    assert_eq!(
        registry.default_model("ollama").expect("ollama default"),
        "qwen3.5:4b"
    );
    assert_eq!(
        ApiMode::from_str("anthropic_messages").expect("canonical mode"),
        ApiMode::AnthropicMessages
    );
    assert_eq!(
        ApiMode::from_str("anthropic").expect("alias mode"),
        ApiMode::AnthropicMessages
    );
    assert_eq!(
        ApiMode::from_str("not_a_mode")
            .expect_err("unknown mode")
            .kind,
        ProviderErrorKind::UnsupportedCapability
    );
}

#[test]
fn anthropic_request_shape_is_asserted_server_side_and_response_parsed() {
    let response_body = json!({
        "type": "message",
        "role": "assistant",
        "content": [{"type": "text", "text": "sunny"}],
        "stop_reason": "end_turn",
        "usage": {"input_tokens": 10, "output_tokens": 3},
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test")
    .with_max_tokens(128);

    let response = provider
        .execute(&ProviderRequest::non_streaming(
            "claude-sonnet-4-6",
            "weather?",
        ))
        .expect("anthropic non-streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("end_turn"));
    assert!(response.tool_calls.is_empty());

    let request = server.finish();
    assert_eq!(request_line(&request), "POST /v1/messages HTTP/1.1");
    assert_eq!(
        header(&request, "x-api-key").as_deref(),
        Some("sk-ant-test")
    );
    assert_eq!(
        header(&request, "anthropic-version").as_deref(),
        Some("2023-06-01")
    );
    let body = request_body(&request);
    assert_eq!(body["model"], "claude-sonnet-4-6");
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "weather?"}])
    );
    assert_eq!(body["stream"], false);

    let parsed = anthropic::decode_response(
        br#"{"type":"message","content":[{"type":"thinking","thinking":"plan"},{"type":"text","text":"answer"}],"stop_reason":"end_turn","usage":{"input_tokens":3,"output_tokens":4}}"#,
    )
    .expect("anthropic thinking/usage parse");
    assert_eq!(parsed.thinking, vec!["plan".to_owned()]);
    assert_eq!(parsed.usage.input_tokens, Some(3));
    assert_eq!(parsed.usage.output_tokens, Some(4));
}

#[test]
fn anthropic_tool_use_response_and_request_encoding_round_trip() {
    let response_body = json!({
        "type": "message",
        "content": [
            {"type": "tool_use", "id": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}
        ],
        "stop_reason": "tool_use",
        "usage": {"input_tokens": 20, "output_tokens": 8},
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test");

    let messages = vec![
        ProviderMessage::user("weather?"),
        ProviderMessage::assistant_tool_calls(
            "",
            vec![ProviderToolCall::new(
                "call_1",
                "get_weather",
                r#"{"city":"Paris"}"#,
            )],
        ),
        ProviderMessage::tool("call_1", "get_weather", r#"{"temp":21}"#),
    ];
    let tools = vec![json!({
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Read the weather",
            "parameters": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
            },
        },
    })];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "claude-sonnet-4-6",
            messages: &messages,
            tools: &tools,
            system: None,
        })
        .expect("anthropic tool-calling response");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "toolu_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );

    let request = server.finish();
    let body = request_body(&request);
    assert_eq!(
        body["messages"][0],
        json!({"role": "user", "content": "weather?"})
    );
    assert_eq!(body["messages"][1]["role"], "assistant");
    assert_eq!(
        body["messages"][1]["content"],
        json!([{
            "type": "tool_use",
            "id": "call_1",
            "name": "get_weather",
            "input": {"city": "Paris"},
        }])
    );
    assert_eq!(
        body["messages"][2],
        json!({
            "role": "user",
            "content": [{
                "type": "tool_result",
                "tool_use_id": "call_1",
                "content": "{\"temp\":21}",
            }],
        })
    );
    assert_eq!(body["tools"][0]["name"], "get_weather");
    assert_eq!(body["tools"][0]["description"], "Read the weather");
    assert_eq!(
        body["tools"][0]["input_schema"],
        json!({"type": "object", "properties": {"city": {"type": "string"}}})
    );
    assert_eq!(body["stream"], false);
}

#[test]
fn anthropic_streaming_assembles_text_and_tool_use() {
    let response_body = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":7,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"sun\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ny\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"get_weather\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"city\\\":\\\"Paris\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let server = fixture_server(http_response("text/event-stream", response_body));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test");

    let response = provider
        .execute(&ProviderRequest::streaming("claude-sonnet-4-6", "weather?"))
        .expect("anthropic streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_use"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "toolu_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );

    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);

    let mut sink = CollectedDeltas::default();
    let streamed = anthropic::decode_stream_with_sink(response_body.as_bytes(), &mut sink)
        .expect("anthropic stream deltas");
    assert_eq!(streamed.response.content, "sunny");
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("sun".into()),
            ProviderDelta::Text("ny".into()),
            ProviderDelta::ToolCallStart {
                id: "toolu_1".into(),
                name: "get_weather".into(),
            },
            ProviderDelta::ToolCallArgs(r#"{"city":"Paris"}"#.into()),
            ProviderDelta::ToolCallEnd {
                id: "toolu_1".into(),
            },
        ]
    );
}

#[test]
fn anthropic_tool_calling_request_places_the_system_prompt_at_top_level() {
    let response_body =
        r#"{"type":"message","content":[{"type":"text","text":"ok"}],"stop_reason":"end_turn"}"#;
    let server = fixture_server(http_response("application/json", response_body));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test");
    let messages = vec![ProviderMessage::user("hello")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "claude-sonnet-4-6",
            messages: &messages,
            tools: &[],
            system: Some("Be terse."),
        })
        .expect("anthropic tool-calling response");
    assert_eq!(response.content, "ok");

    let body = request_body(&server.finish());
    assert_eq!(body["system"], "Be terse.");
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "hello"}])
    );
}

#[test]
fn anthropic_streaming_transport_delivers_deltas_from_the_socket() {
    let response_body = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    );
    let server = fixture_server(http_response("text/event-stream", response_body));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test");
    let messages = vec![ProviderMessage::user("hello")];
    let request = ProviderConversationRequest {
        model: "claude-sonnet-4-6",
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };
    let mut sink = CollectedDeltas::default();
    let response = provider
        .execute_conversation_with_sink(&request, &mut sink)
        .expect("anthropic streaming transport");
    assert_eq!(response.content, "hi");
    assert_eq!(sink.0, vec![ProviderDelta::Text("hi".into())]);

    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);
}

#[test]
fn anthropic_malformed_response_fails_closed() {
    let server = fixture_server(http_response(
        "application/json",
        r#"{"type":"message","content":"not-an-array"}"#,
    ));
    let provider = ApiModeProvider::new(
        ApiMode::AnthropicMessages,
        &server.base_url,
        "claude-sonnet-4-6",
    )
    .with_api_key("sk-ant-test");

    let error = provider
        .execute(&ProviderRequest::non_streaming(
            "claude-sonnet-4-6",
            "weather?",
        ))
        .expect_err("malformed anthropic response must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
    let _request = server.finish();
}
