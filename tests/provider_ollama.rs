use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::ollama;
use hermes_agent_rs::provider::{
    CompletionMode, DeltaSink, Provider, ProviderConversationRequest, ProviderDelta,
    ProviderErrorKind, ProviderMessage, ProviderRequest, ProviderToolCall,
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
fn ollama_request_shape_is_asserted_server_side_and_response_parsed() {
    let response_body = json!({
        "model": "qwen3.5:4b",
        "message": {"role": "assistant", "content": "sunny"},
        "done": true,
        "done_reason": "stop",
        "eval_count": 12,
        "prompt_eval_count": 5,
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b")
        .with_system_prompt("Be terse.");

    let response = provider
        .execute(&ProviderRequest::non_streaming("qwen3.5:4b", "weather?"))
        .expect("ollama non-streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("stop"));

    let request = server.finish();
    assert_eq!(request_line(&request), "POST /api/chat HTTP/1.1");
    assert!(header(&request, "authorization").is_none());
    assert!(header(&request, "x-api-key").is_none());
    let body = request_body(&request);
    assert_eq!(body["model"], "qwen3.5:4b");
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "weather?"},
        ])
    );
    assert_eq!(body["stream"], false);

    let parsed = ollama::decode_response(
        br#"{"message":{"role":"assistant","content":"sunny"},"done":true,"done_reason":"stop","eval_count":12,"prompt_eval_count":5}"#,
    )
    .expect("ollama usage parse");
    assert_eq!(parsed.usage.eval_count, Some(12));
    assert_eq!(parsed.usage.prompt_eval_count, Some(5));
}

#[test]
fn ollama_tool_calls_are_surfaced_and_tool_history_encoded() {
    let response_body = json!({
        "model": "qwen3.5:4b",
        "message": {
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "function": {"name": "get_weather", "arguments": {"city": "Paris"}}
            }],
        },
        "done": true,
        "done_reason": "stop",
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b");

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
            model: "qwen3.5:4b",
            messages: &messages,
            tools: &tools,
            system: None,
        })
        .expect("ollama tool-calling response");
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_0",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );

    let request = server.finish();
    let body = request_body(&request);
    assert_eq!(
        body["messages"][1],
        json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "function": {"name": "get_weather", "arguments": {"city": "Paris"}}
            }],
        })
    );
    assert_eq!(
        body["messages"][2],
        json!({
            "role": "tool",
            "content": "{\"temp\":21}",
            "tool_name": "get_weather",
        })
    );
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "get_weather");
    assert_eq!(
        body["tools"][0]["function"]["parameters"],
        json!({"type": "object", "properties": {"city": {"type": "string"}}})
    );
}

#[test]
fn ollama_streaming_ndjson_assembles_content_and_reports_eval_count() {
    let response_body = concat!(
        "{\"message\":{\"role\":\"assistant\",\"content\":\"sun\"},\"done\":false}\n",
        "{\"message\":{\"role\":\"assistant\",\"content\":\"ny\"},\"done\":false}\n",
        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\",\"eval_count\":9,\"prompt_eval_count\":4}\n",
    );
    let server = fixture_server(http_response("application/x-ndjson", response_body));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b");

    let response = provider
        .execute(&ProviderRequest::streaming("qwen3.5:4b", "weather?"))
        .expect("ollama streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("stop"));
    assert_eq!(response.mode, CompletionMode::Streaming);

    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);

    let parsed = ollama::decode_stream(response_body.as_bytes()).expect("ollama stream usage");
    assert_eq!(parsed.usage.eval_count, Some(9));
    assert_eq!(parsed.usage.prompt_eval_count, Some(4));

    let mut sink = CollectedDeltas::default();
    let streamed = ollama::decode_stream_with_sink(response_body.as_bytes(), &mut sink)
        .expect("ollama stream deltas");
    assert_eq!(streamed.response.content, "sunny");
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("sun".into()),
            ProviderDelta::Text("ny".into()),
        ]
    );
}

#[test]
fn ollama_tool_calling_request_places_the_system_prompt_in_a_leading_message() {
    let response_body =
        r#"{"message":{"role":"assistant","content":"ok"},"done":true,"done_reason":"stop"}"#;
    let server = fixture_server(http_response("application/json", response_body));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b");
    let messages = vec![ProviderMessage::user("hello")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "qwen3.5:4b",
            messages: &messages,
            tools: &[],
            system: Some("Be terse."),
        })
        .expect("ollama tool-calling response");
    assert_eq!(response.content, "ok");

    let body = request_body(&server.finish());
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "hello"},
        ])
    );
}

#[test]
fn ollama_streaming_transport_delivers_ndjson_deltas_from_the_socket() {
    let response_body = concat!(
        "{\"message\":{\"role\":\"assistant\",\"content\":\"hi\"},\"done\":false}\n",
        "{\"message\":{\"role\":\"assistant\",\"content\":\"\"},\"done\":true,\"done_reason\":\"stop\",\"eval_count\":1,\"prompt_eval_count\":1}\n",
    );
    let server = fixture_server(http_response("application/x-ndjson", response_body));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b");
    let messages = vec![ProviderMessage::user("hello")];
    let request = ProviderConversationRequest {
        model: "qwen3.5:4b",
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };
    let mut sink = CollectedDeltas::default();
    let response = provider
        .execute_conversation_with_sink(&request, &mut sink)
        .expect("ollama streaming transport");
    assert_eq!(response.content, "hi");
    assert_eq!(sink.0, vec![ProviderDelta::Text("hi".into())]);

    let request = server.finish();
    assert_eq!(request_body(&request)["stream"], true);
}

#[test]
fn ollama_malformed_response_and_unterminated_stream_fail_closed() {
    let server = fixture_server(http_response(
        "application/json",
        r#"{"message":{"role":"assistant","content":1},"done":true}"#,
    ));
    let provider = ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b");
    let error = provider
        .execute(&ProviderRequest::non_streaming("qwen3.5:4b", "weather?"))
        .expect_err("non-string content must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
    let _request = server.finish();

    let stream_error = ollama::decode_stream(
        b"{\"message\":{\"role\":\"assistant\",\"content\":\"partial\"},\"done\":false}\n",
    )
    .expect_err("stream without done must fail closed");
    assert_eq!(stream_error.kind, ProviderErrorKind::MalformedResponse);
}
