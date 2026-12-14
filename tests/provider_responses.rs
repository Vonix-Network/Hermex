use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::openai_responses::{self, Usage};
use hermes_agent_rs::provider::{
    default_provider_registry, CompletionMode, DeltaSink, Provider, ProviderDelta,
    ProviderErrorKind, ProviderMessage, ProviderRequest, ProviderRoute, ProviderToolCall,
    ProviderToolCallingRequest,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

const FIXTURE_KEY: &str = "fixture-responses-key";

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
            .expect("loopback responses request was not received");
        self.join.join().expect("loopback responses fixture failed");
        request
    }
}

fn fixture_server(response: String) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback responses fixture");
    let port = listener
        .local_addr()
        .expect("loopback responses fixture address")
        .port();
    let (sender, request) = mpsc::channel();
    let join = thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept responses request");
        let mut request_body = Vec::new();
        stream
            .read_to_end(&mut request_body)
            .expect("read responses request");
        sender
            .send(request_body)
            .expect("send captured responses request");
        let _ = stream.write_all(response.as_bytes());
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        request,
        join,
    }
}

fn http_response(status: u16, content_type: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn request_body(request: &[u8]) -> Value {
    let header_end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("captured responses request headers");
    serde_json::from_slice(&request[header_end + 4..]).expect("captured responses request JSON")
}

#[derive(Default)]
struct CollectedDeltas(Vec<ProviderDelta>);

impl DeltaSink for CollectedDeltas {
    fn on_delta(&mut self, delta: ProviderDelta) {
        self.0.push(delta);
    }
}

fn provider(base_url: &str) -> ApiModeProvider {
    ApiModeProvider::new(ApiMode::OpenAiResponses, base_url, "gpt-6.2-sol")
        .with_api_key(FIXTURE_KEY)
        .with_system_prompt("be brief")
}

fn tools() -> Vec<Value> {
    vec![json!({
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Weather lookup",
            "parameters": {"type": "object", "properties": {"city": {"type": "string"}}},
        }
    })]
}

#[test]
fn encodes_input_items_function_tools_and_instructions() {
    let messages = vec![
        ProviderMessage::user("weather in Paris?"),
        ProviderMessage::assistant_tool_calls(
            "",
            vec![ProviderToolCall::new(
                "call_prev",
                "get_weather",
                r#"{"city":"Paris"}"#,
            )],
        ),
        ProviderMessage::tool("call_prev", "get_weather", r#"{"temp_c":20}"#),
    ];
    let body = openai_responses::encode_request(
        "gpt-6.2-sol",
        &messages,
        &tools(),
        Some("be brief"),
        false,
    )
    .expect("encode responses request");
    assert_eq!(body["model"], "gpt-6.2-sol");
    assert_eq!(body["stream"], false);
    assert_eq!(body["instructions"], "be brief");
    assert_eq!(body["input"][0]["type"], "message");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"], "weather in Paris?");
    assert_eq!(body["input"][1]["type"], "function_call");
    assert_eq!(body["input"][1]["call_id"], "call_prev");
    assert_eq!(body["input"][1]["name"], "get_weather");
    assert_eq!(body["input"][2]["type"], "function_call_output");
    assert_eq!(body["input"][2]["call_id"], "call_prev");
    assert_eq!(body["input"][2]["output"], r#"{"temp_c":20}"#);
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["name"], "get_weather");
    assert_eq!(body["tools"][0]["strict"], false);
    assert!(body["tools"][0].get("function").is_none());
    assert!(body.get("messages").is_none());
}

#[test]
fn loopback_request_carries_bearer_auth_and_parses_output_items_and_usage() {
    let response_body = r#"{
        "id": "resp_1",
        "status": "completed",
        "output": [
            {"type": "reasoning", "summary": []},
            {"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": "hel"},
                {"type": "output_text", "text": "lo"}
            ]},
            {"type": "function_call", "call_id": "call_1", "name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}
        ],
        "usage": {
            "input_tokens": 12,
            "output_tokens": 5,
            "total_tokens": 17,
            "input_tokens_details": {"cached_tokens": 3},
            "output_tokens_details": {"reasoning_tokens": 2}
        }
    }"#;
    let server = fixture_server(http_response(200, "application/json", response_body));
    let provider = provider(&server.base_url);
    let messages = vec![ProviderMessage::user("weather in Paris?")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "gpt-6.2-sol",
            messages: &messages,
            tools: &tools(),
            system: None,
        })
        .expect("responses tool-calling request");
    assert_eq!(response.content, "hello");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );

    let request = server.finish();
    let request_text = String::from_utf8_lossy(&request);
    assert!(request_text.contains("POST /v1/responses HTTP/1.1"));
    assert!(request_text.contains(&format!("Authorization: Bearer {FIXTURE_KEY}")));
    let body = request_body(&request);
    assert_eq!(body["model"], "gpt-6.2-sol");
    assert_eq!(body["stream"], false);
    assert_eq!(body["instructions"], "be brief");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["tools"][0]["name"], "get_weather");

    let parsed = openai_responses::decode_response(response_body.as_bytes())
        .expect("decode responses payload");
    assert_eq!(
        parsed.usage,
        Some(Usage {
            input_tokens: 12,
            output_tokens: 5,
            total_tokens: 17,
            cached_input_tokens: Some(3),
            reasoning_tokens: Some(2),
        })
    );
}

#[test]
fn streaming_parses_text_and_function_call_argument_deltas() {
    let stream = concat!(
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"get_weather\",\"arguments\":\"\"}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hel\"}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"lo\"}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"{\\\"city\\\":\"}\n\n",
        "event: response.function_call_arguments.delta\n",
        "data: {\"type\":\"response.function_call_arguments.delta\",\"item_id\":\"fc_1\",\"output_index\":0,\"delta\":\"\\\"Paris\\\"}\"}\n\n",
        "event: response.completed\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[],\"usage\":{\"input_tokens\":4,\"output_tokens\":2,\"total_tokens\":6}}}\n\n"
    );
    let server = fixture_server(http_response(200, "text/event-stream", stream));
    let provider = provider(&server.base_url);
    let response = provider
        .execute(&ProviderRequest::streaming("gpt-6.2-sol", "weather?"))
        .expect("responses streaming request");
    assert_eq!(response.content, "Hello");
    assert_eq!(response.mode, CompletionMode::Streaming);
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );
    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);

    let parsed =
        openai_responses::decode_stream(stream.as_bytes()).expect("decode responses stream");
    assert_eq!(
        parsed.usage,
        Some(Usage {
            input_tokens: 4,
            output_tokens: 2,
            total_tokens: 6,
            cached_input_tokens: None,
            reasoning_tokens: None,
        })
    );

    let mut sink = CollectedDeltas::default();
    let streamed = openai_responses::decode_stream_with_sink(stream.as_bytes(), &mut sink)
        .expect("decode responses deltas");
    assert_eq!(streamed.response.content, "Hello");
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::ToolCallStart {
                id: "call_1".into(),
                name: "get_weather".into(),
            },
            ProviderDelta::Text("Hel".into()),
            ProviderDelta::Text("lo".into()),
            ProviderDelta::ToolCallArgs(r#"{"city":"#.into()),
            ProviderDelta::ToolCallArgs(r#""Paris"}"#.into()),
            ProviderDelta::ToolCallEnd {
                id: "call_1".into(),
            },
        ]
    );
}

#[test]
fn responses_tool_calling_request_places_the_system_prompt_in_instructions() {
    let response_body = r#"{"status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"ok"}]}]}"#;
    let server = fixture_server(http_response(200, "application/json", response_body));
    let provider = ApiModeProvider::new(ApiMode::OpenAiResponses, &server.base_url, "gpt-6.2-sol")
        .with_api_key(FIXTURE_KEY);
    let messages = vec![ProviderMessage::user("hello")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "gpt-6.2-sol",
            messages: &messages,
            tools: &[],
            system: Some("Be terse."),
        })
        .expect("responses tool-calling response");
    assert_eq!(response.content, "ok");

    let body = request_body(&server.finish());
    assert_eq!(body["instructions"], "Be terse.");
    assert_eq!(body["input"][0]["role"], "user");
    assert_eq!(body["input"][0]["content"], "hello");
}

#[test]
fn malformed_and_failed_payloads_fail_closed() {
    let missing_output =
        openai_responses::decode_response(b"{}").expect_err("missing output must be refused");
    assert_eq!(missing_output.kind, ProviderErrorKind::MalformedResponse);
    assert_eq!(
        missing_output.message,
        "responses API response has no output array"
    );

    let invalid_json =
        openai_responses::decode_response(b"not-json").expect_err("invalid JSON must be refused");
    assert_eq!(invalid_json.kind, ProviderErrorKind::MalformedResponse);

    let failed = openai_responses::decode_response(
        br#"{"status":"failed","error":{"code":"server_error","message":"boom"}}"#,
    )
    .expect_err("failed response must be refused");
    assert_eq!(failed.kind, ProviderErrorKind::MalformedResponse);
    assert!(failed.message.contains("server_error"));

    let missing_call_id = openai_responses::decode_response(
        br#"{"output":[{"type":"function_call","name":"get_weather"}]}"#,
    )
    .expect_err("function_call without call_id must be refused");
    assert_eq!(missing_call_id.kind, ProviderErrorKind::MalformedResponse);

    let stream_error = openai_responses::decode_stream(
        b"event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"bad\",\"message\":\"nope\"}}\n\n",
    )
    .expect_err("stream error must be refused");
    assert_eq!(stream_error.kind, ProviderErrorKind::MalformedResponse);
    assert!(stream_error.message.contains("bad"));
}

#[test]
fn http_status_errors_do_not_echo_the_provider_body() {
    let body = r#"{"error":{"message":"fixture-sensitive-status-body"}}"#;
    let server = fixture_server(http_response(500, "application/json", body));
    let provider = provider(&server.base_url);
    let error = provider
        .execute(&ProviderRequest::non_streaming("gpt-6.2-sol", "hello"))
        .expect_err("HTTP status error must fail");
    assert_eq!(error.kind, ProviderErrorKind::HttpStatus);
    assert_eq!(error.status, Some(500));
    assert!(!error.message.contains("fixture-sensitive-status-body"));
    let _request = server.finish();
}

#[test]
fn registry_default_and_loopback_validation_for_openai_responses() {
    assert_eq!(
        ApiMode::from_str("openai_responses").expect("responses api mode alias"),
        ApiMode::OpenAiResponses
    );
    assert_eq!(
        ApiMode::from_str("codex_responses").expect("canonical responses api mode"),
        ApiMode::OpenAiResponses
    );
    let registry = default_provider_registry();
    assert_eq!(
        registry
            .default_model("openai-responses")
            .expect("responses default"),
        "gpt-6.2-sol"
    );
    let non_loopback = ProviderRoute {
        provider: "openai-responses".into(),
        model: "gpt-6.2-sol".into(),
        base_url: Some("https://api.openai.com/v1".into()),
    };
    assert!(registry.validate_route(&non_loopback).is_err());
    let loopback = ProviderRoute {
        provider: "openai-responses".into(),
        model: "gpt-6.2-sol".into(),
        base_url: Some("http://127.0.0.1:9".into()),
    };
    assert!(registry.validate_route(&loopback).is_ok());
}
