use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::{
    anthropic, bedrock, ollama, vertex, CompletionMode, DeltaSink, Provider, ProviderDelta,
    ProviderErrorKind, ProviderMessage, ProviderRequest, ProviderToolCall,
    ProviderToolCallingRequest,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct FixtureServer {
    base_url: String,
    requests: Receiver<Vec<u8>>,
    expected: usize,
    join: JoinHandle<()>,
}

impl FixtureServer {
    fn finish(self) -> Vec<Vec<u8>> {
        let mut requests = Vec::with_capacity(self.expected);
        for _ in 0..self.expected {
            requests.push(
                self.requests
                    .recv()
                    .expect("loopback fixture request was not received"),
            );
        }
        self.join.join().expect("loopback fixture server failed");
        requests
    }
}

fn fixture_server(responses: Vec<Vec<u8>>) -> FixtureServer {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback fixture");
    let port = listener
        .local_addr()
        .expect("loopback fixture address")
        .port();
    let (sender, requests) = mpsc::channel();
    let expected = responses.len();
    let join = thread::spawn(move || {
        for response in responses {
            let (mut stream, _) = listener.accept().expect("accept fixture request");
            let mut request = Vec::new();
            stream
                .read_to_end(&mut request)
                .expect("read fixture request");
            sender.send(request).expect("send captured request");
            stream.write_all(&response).expect("write fixture response");
        }
    });
    FixtureServer {
        base_url: format!("http://127.0.0.1:{port}"),
        requests,
        expected,
        join,
    }
}

fn http_response(status: u16, content_type: &str, body: &[u8]) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Status",
    };
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    response.extend_from_slice(body);
    response
}

fn json_response(body: &str) -> Vec<u8> {
    http_response(200, "application/json", body.as_bytes())
}

fn request_text(request: &[u8]) -> String {
    String::from_utf8_lossy(request).into_owned()
}

fn request_head(request: &[u8]) -> String {
    request_text(request)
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
    let text = request_text(request);
    let (_, body) = text
        .split_once("\r\n\r\n")
        .expect("captured request headers");
    serde_json::from_str(body).expect("captured request JSON")
}

#[derive(Default)]
struct CollectedDeltas(Vec<ProviderDelta>);

impl DeltaSink for CollectedDeltas {
    fn on_delta(&mut self, delta: ProviderDelta) {
        self.0.push(delta);
    }
}

const BEDROCK_MODEL: &str = "anthropic.claude-sonnet-4-6";
const BEDROCK_RESPONSE: &str = r#"{
    "output": {"message": {"role": "assistant", "content": [
        {"text": "sunny"},
        {"toolUse": {"toolUseId": "toolu_1", "name": "get_weather", "input": {"city": "Paris"}}}
    ]}},
    "stopReason": "tool_use",
    "usage": {"inputTokens": 10, "outputTokens": 5, "cacheReadInputTokens": 2, "cacheWriteInputTokens": 1}
}"#;

fn weather_tools() -> Vec<Value> {
    vec![json!({
        "type": "function",
        "function": {
            "name": "get_weather",
            "description": "Read the weather",
            "parameters": {
                "type": "object",
                "properties": {"city": {"type": "string"}},
            },
        },
    })]
}

fn tool_history() -> Vec<ProviderMessage> {
    vec![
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
    ]
}

// ── Bedrock Converse ────────────────────────────────────────────────────────

#[test]
fn bedrock_converse_encodes_messages_tools_and_usage_and_signs_the_request() {
    let server = fixture_server(vec![json_response(BEDROCK_RESPONSE)]);
    let provider = ApiModeProvider::new(ApiMode::BedrockConverse, &server.base_url, BEDROCK_MODEL)
        .with_bedrock_credentials(
            bedrock::BedrockCredentials::new("AKIDEXAMPLE", "secret", "us-east-1")
                .with_session_token("SESSION"),
        )
        .with_bedrock_signing_timestamp("20260101T000000Z")
        .with_max_tokens(256);

    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: BEDROCK_MODEL,
            messages: &tool_history(),
            tools: &weather_tools(),
            system: Some("Be terse."),
        })
        .expect("bedrock converse response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "toolu_1",
            "get_weather",
            "{\"city\":\"Paris\"}",
        )]
    );
    // Converse inputTokens excludes both cache buckets; the canonical prompt
    // total adds them back.
    assert_eq!(response.usage.prompt_tokens, Some(13));
    assert_eq!(response.usage.completion_tokens, Some(5));
    assert_eq!(response.usage.cached_tokens, Some(2));
    assert_eq!(response.usage.cache_creation_tokens, Some(1));

    let request = server.finish().remove(0);
    assert_eq!(
        request_line(&request),
        format!("POST /model/{BEDROCK_MODEL}/converse HTTP/1.1")
    );
    assert_eq!(
        header(&request, "x-amz-date").as_deref(),
        Some("20260101T000000Z")
    );
    assert_eq!(
        header(&request, "x-amz-security-token").as_deref(),
        Some("SESSION")
    );
    let authorization = header(&request, "authorization").expect("SigV4 authorization header");
    assert!(authorization.starts_with(
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/us-east-1/bedrock/aws4_request, \
         SignedHeaders=host;x-amz-date;x-amz-security-token, Signature="
    ));
    assert_eq!(
        authorization.rsplit("Signature=").next().map(str::len),
        Some(64)
    );

    let body = request_body(&request);
    assert!(
        body.get("model").is_none(),
        "Converse puts the model in the path"
    );
    assert!(
        body.get("stream").is_none(),
        "Converse streaming is a path variant"
    );
    assert_eq!(body["system"], json!([{"text": "Be terse."}]));
    assert_eq!(
        body["messages"][0],
        json!({"role": "user", "content": [{"text": "weather?"}]})
    );
    assert_eq!(
        body["messages"][1],
        json!({
            "role": "assistant",
            "content": [{"toolUse": {
                "toolUseId": "call_1",
                "name": "get_weather",
                "input": {"city": "Paris"},
            }}],
        })
    );
    assert_eq!(
        body["messages"][2],
        json!({
            "role": "user",
            "content": [{"toolResult": {
                "toolUseId": "call_1",
                "content": [{"text": "{\"temp\":21}"}],
            }}],
        })
    );
    assert_eq!(
        body["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"],
        json!({"type": "object", "properties": {"city": {"type": "string"}}})
    );
    assert_eq!(body["inferenceConfig"]["maxTokens"], 256);
}

#[test]
fn bedrock_sigv4_signature_matches_the_fixed_reference_vector() {
    let credentials = bedrock::BedrockCredentials::new(
        "AKIDEXAMPLE",
        "wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY",
        "us-east-1",
    )
    .with_session_token("SESSION");
    let headers = bedrock::sign_request(
        &credentials,
        "POST",
        "/model/anthropic.claude-sonnet-4-6/converse",
        "127.0.0.1:45123",
        br#"{"messages":[]}"#,
        "20260101T000000Z",
    )
    .expect("SigV4 headers");
    let authorization = headers
        .iter()
        .find(|(name, _)| name == "Authorization")
        .map(|(_, value)| value.as_str())
        .expect("Authorization header");
    assert_eq!(
        authorization,
        "AWS4-HMAC-SHA256 Credential=AKIDEXAMPLE/20260101/us-east-1/bedrock/aws4_request, \
         SignedHeaders=host;x-amz-date;x-amz-security-token, \
         Signature=0b6fe5643342dc519d66c4f88a7090403722c033924ddd3e63bae0b58095542e"
    );
}

#[test]
fn bedrock_converse_stream_decodes_the_aws_event_stream() {
    let response_body = bedrock_event_stream(&[
        ("messageStart", br#"{"role":"assistant"}"#.as_slice()),
        (
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"sun"}}"#.as_slice(),
        ),
        (
            "contentBlockDelta",
            br#"{"contentBlockIndex":0,"delta":{"text":"ny"}}"#.as_slice(),
        ),
        (
            "contentBlockStop",
            br#"{"contentBlockIndex":0}"#.as_slice(),
        ),
        (
            "contentBlockStart",
            br#"{"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"toolu_1","name":"get_weather"}}}"#.as_slice(),
        ),
        (
            "contentBlockDelta",
            br#"{"contentBlockIndex":1,"delta":{"toolUse":{"input":"{\"city\":"}}}"#.as_slice(),
        ),
        (
            "contentBlockDelta",
            br#"{"contentBlockIndex":1,"delta":{"toolUse":{"input":"\"Paris\"}"}}}"#.as_slice(),
        ),
        (
            "contentBlockStop",
            br#"{"contentBlockIndex":1}"#.as_slice(),
        ),
        (
            "messageStop",
            br#"{"stopReason":"tool_use"}"#.as_slice(),
        ),
        (
            "metadata",
            br#"{"usage":{"inputTokens":10,"outputTokens":5,"cacheReadInputTokens":2,"cacheWriteInputTokens":1}}"#.as_slice(),
        ),
    ]);
    let server = fixture_server(vec![http_response(
        200,
        "application/vnd.amazon.eventstream",
        &response_body,
    )]);
    let provider = ApiModeProvider::new(ApiMode::BedrockConverse, &server.base_url, BEDROCK_MODEL)
        .with_bedrock_credentials(bedrock::BedrockCredentials::new(
            "AK",
            "secret",
            "us-east-1",
        ))
        .with_bedrock_signing_timestamp("20260101T000000Z");
    let messages = vec![ProviderMessage::user("weather?")];
    let request = hermes_agent_rs::provider::ProviderConversationRequest {
        model: BEDROCK_MODEL,
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };
    let mut sink = CollectedDeltas::default();
    let response = provider
        .execute_conversation_with_sink(&request, &mut sink)
        .expect("bedrock streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(response.usage.prompt_tokens, Some(13));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "toolu_1",
            "get_weather",
            "{\"city\":\"Paris\"}",
        )]
    );
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("sun".into()),
            ProviderDelta::Text("ny".into()),
            ProviderDelta::ToolCallStart {
                id: "toolu_1".into(),
                name: "get_weather".into(),
            },
            ProviderDelta::ToolCallArgs("{\"city\":".into()),
            ProviderDelta::ToolCallArgs("\"Paris\"}".into()),
            ProviderDelta::ToolCallEnd {
                id: "toolu_1".into(),
            },
        ]
    );

    let request = server.finish().remove(0);
    assert_eq!(
        request_line(&request),
        format!("POST /model/{BEDROCK_MODEL}/converse-stream HTTP/1.1")
    );
}

#[test]
fn bedrock_without_credentials_refuses_with_the_oracle_error() {
    let provider = ApiModeProvider::new(
        ApiMode::BedrockConverse,
        "http://127.0.0.1:9",
        BEDROCK_MODEL,
    );
    let error = provider
        .execute(&ProviderRequest::non_streaming(BEDROCK_MODEL, "weather?"))
        .expect_err("unsigned bedrock requests must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(error.message, bedrock::CREDENTIALS_REFUSAL);
}

// ── Vertex ──────────────────────────────────────────────────────────────────

#[test]
fn vertex_uses_the_openai_compatible_wire_with_a_bearer_token() {
    let response_body = json!({
        "choices": [{
            "message": {"role": "assistant", "content": "sunny"},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 3},
    })
    .to_string();
    let server = fixture_server(vec![json_response(&response_body)]);
    let provider = ApiModeProvider::new(
        ApiMode::Vertex,
        format!(
            "{}/v1beta1/projects/p/locations/global/endpoints/openapi",
            server.base_url
        ),
        "gemini-3.8-flash",
    )
    .with_api_key("ya29.test-token")
    .with_system_prompt("Be terse.")
    .with_max_tokens(128);

    let response = provider
        .execute(&ProviderRequest::non_streaming(
            "gemini-3.8-flash",
            "weather?",
        ))
        .expect("vertex response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.usage.prompt_tokens, Some(10));
    assert_eq!(response.usage.completion_tokens, Some(3));

    let request = server.finish().remove(0);
    assert_eq!(
        request_line(&request),
        "POST /v1beta1/projects/p/locations/global/endpoints/openapi/chat/completions HTTP/1.1"
    );
    assert_eq!(
        header(&request, "authorization").as_deref(),
        Some("Bearer ya29.test-token")
    );
    let body = request_body(&request);
    assert_eq!(body["model"], "gemini-3.8-flash");
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(body["stream"], false);
    assert_eq!(
        body["messages"],
        json!([
            {"role": "system", "content": "Be terse."},
            {"role": "user", "content": "weather?"},
        ])
    );
}

#[test]
fn vertex_stream_delivers_openai_sse_deltas() {
    let response_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\",\"content\":\"sun\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"ny\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let server = fixture_server(vec![http_response(
        200,
        "text/event-stream",
        response_body.as_bytes(),
    )]);
    let provider = ApiModeProvider::new(ApiMode::Vertex, &server.base_url, "gemini-3.8-flash")
        .with_api_key("ya29.test-token");
    let messages = vec![ProviderMessage::user("weather?")];
    let request = hermes_agent_rs::provider::ProviderConversationRequest {
        model: "gemini-3.8-flash",
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };
    let mut sink = CollectedDeltas::default();
    let response = provider
        .execute_conversation_with_sink(&request, &mut sink)
        .expect("vertex streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("sun".into()),
            ProviderDelta::Text("ny".into()),
        ]
    );
    let request = server.finish().remove(0);
    assert_eq!(request_line(&request), "POST /chat/completions HTTP/1.1");
}

#[test]
fn vertex_without_a_token_refuses_with_the_oracle_error() {
    let provider = ApiModeProvider::new(ApiMode::Vertex, "http://127.0.0.1:9", "gemini-3.8-flash");
    let error = provider
        .execute(&ProviderRequest::non_streaming(
            "gemini-3.8-flash",
            "weather?",
        ))
        .expect_err("vertex without a token must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(error.message, vertex::CREDENTIALS_REFUSAL);
}

// ── Anthropic prompt cache ──────────────────────────────────────────────────

#[test]
fn anthropic_message_blocks_carry_cache_control_and_one_shot_requests_skip_it() {
    let messages = vec![
        ProviderMessage::user("one"),
        ProviderMessage::assistant_tool_calls(
            "first",
            vec![ProviderToolCall::new("call_a", "get_weather", "{}")],
        ),
        ProviderMessage::tool("call_a", "get_weather", "{\"temp\":21}"),
        ProviderMessage::user("two"),
        ProviderMessage::assistant_tool_calls(
            "second",
            vec![ProviderToolCall::new("call_b", "get_weather", "{}")],
        ),
        ProviderMessage::tool("call_b", "get_weather", "{\"temp\":22}"),
    ];
    let body = anthropic::encode_request(&anthropic::AnthropicRequest {
        model: "claude-sonnet-4-6",
        messages: &messages,
        tools: &weather_tools(),
        system: Some("Be terse."),
        max_tokens: 256,
        stream: false,
        prompt_cache: true,
    })
    .expect("anthropic prompt-cache request");
    assert_eq!(
        body["system"],
        json!([{"type": "text", "text": "Be terse.", "cache_control": {"type": "ephemeral"}}])
    );
    let encoded = body["messages"].as_array().expect("messages array");
    // System consumes one of the four breakpoints; the last three turns carry
    // the remainder.
    assert!(encoded[0].get("cache_control").is_none());
    assert!(encoded[0]["content"].is_string());
    assert!(encoded[1]["content"][0].get("cache_control").is_none());
    assert_eq!(
        encoded[3]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        encoded[4]["content"][1]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(
        encoded[5]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    let marker_count = body.to_string().matches("cache_control").count();
    assert_eq!(marker_count, 4, "system_and_3 is the oracle budget");

    let one_shot = anthropic::encode_request(&anthropic::AnthropicRequest {
        model: "claude-sonnet-4-6",
        messages: &[ProviderMessage::user("weather?")],
        tools: &[],
        system: None,
        max_tokens: 256,
        stream: false,
        prompt_cache: true,
    })
    .expect("one-shot anthropic request");
    assert!(one_shot.to_string().find("cache_control").is_none());
    assert_eq!(
        one_shot["messages"],
        json!([{"role": "user", "content": "weather?"}])
    );
}

// ── Local servers ───────────────────────────────────────────────────────────

#[test]
fn ollama_tags_listing_is_parsed_and_deduplicated() {
    let body = json!({
        "models": [
            {"name": "qwen3.5:4b", "model": "qwen3.5:4b"},
            {"model": "llama3.2:3b"},
            {"model": "qwen3.5:4b"},
        ]
    })
    .to_string();
    let server = fixture_server(vec![json_response(&body)]);
    let models = ollama::list_models(&server.base_url, Duration::from_secs(2))
        .expect("ollama model listing");
    assert_eq!(models, vec!["qwen3.5:4b", "llama3.2:3b"]);
    let request = server.finish().remove(0);
    assert_eq!(request_line(&request), "GET /api/tags HTTP/1.1");

    assert_eq!(
        ollama::parse_tags_models(br#"{"models":[]}"#).expect("empty ollama catalog"),
        Vec::<String>::new()
    );
    assert_eq!(
        ollama::parse_tags_models(br#"{"not_models":[]}"#)
            .expect_err("non-Ollama payload")
            .kind,
        ProviderErrorKind::MalformedResponse
    );
}

#[test]
fn ollama_context_limit_prefers_num_ctx_over_the_gguf_maximum() {
    let body = json!({
        "parameters": "temperature 0.7\nnum_ctx 8192",
        "model_info": {"llama.context_length": 32768},
    })
    .to_string();
    let server = fixture_server(vec![json_response(&body)]);
    let context = ollama::context_limit(&server.base_url, "qwen3.5:4b", Duration::from_secs(2))
        .expect("ollama context probe");
    assert_eq!(context, Some(8192));
    let request = server.finish().remove(0);
    assert_eq!(request_line(&request), "POST /api/show HTTP/1.1");
    assert_eq!(
        header(&request, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(request_body(&request), json!({"name": "qwen3.5:4b"}));

    let gguf = json!({
        "parameters": "",
        "model_info": {"llama.context_length": 16384},
    })
    .to_string();
    assert_eq!(
        ollama::parse_show_context(gguf.as_bytes()).expect("gguf context"),
        Some(16384)
    );
}

#[test]
fn local_model_listing_falls_back_to_openai_models_and_reads_their_context() {
    let models = json!({
        "data": [
            {"id": "llama.cpp/model", "meta": {"n_ctx": 4096}},
            {"id": "lm-studio/model", "loaded_instances": [
                {"config": {"context_length": 8192}},
            ]},
        ]
    })
    .to_string();
    let server = fixture_server(vec![
        http_response(404, "text/plain", b"no tags here"),
        json_response(&models),
    ]);
    let listed = ollama::list_models(&server.base_url, Duration::from_secs(2))
        .expect("openai-compatible model listing");
    assert_eq!(listed, vec!["llama.cpp/model", "lm-studio/model"]);
    let requests = server.finish();
    assert_eq!(request_line(&requests[0]), "GET /api/tags HTTP/1.1");
    assert_eq!(request_line(&requests[1]), "GET /v1/models HTTP/1.1");

    let parsed = ollama::parse_openai_models(models.as_bytes()).expect("openai models");
    assert_eq!(parsed[0].context_length, Some(4096));
    assert_eq!(parsed[1].context_length, Some(8192));
}

#[test]
fn llama_cpp_props_supply_the_runtime_context_window() {
    let props = json!({"default_generation_settings": {"n_ctx": 4096}}).to_string();
    let server = fixture_server(vec![
        http_response(404, "text/plain", b"no show"),
        http_response(404, "text/plain", b"no models"),
        json_response(&props),
    ]);
    let context = ollama::context_limit(&server.base_url, "local-model", Duration::from_secs(2))
        .expect("llama.cpp props probe");
    assert_eq!(context, Some(4096));
    let requests = server.finish();
    assert_eq!(request_line(&requests[0]), "POST /api/show HTTP/1.1");
    assert_eq!(request_line(&requests[1]), "GET /v1/models HTTP/1.1");
    assert_eq!(
        request_line(&requests[2]),
        "GET /props?model=local-model&autoload=false HTTP/1.1"
    );
}

#[test]
fn ollama_chat_carries_an_explicit_num_ctx() {
    let response_body = json!({
        "message": {"role": "assistant", "content": "sunny"},
        "done": true,
        "done_reason": "stop",
    })
    .to_string();
    let server = fixture_server(vec![json_response(&response_body)]);
    let provider =
        ApiModeProvider::new(ApiMode::Ollama, &server.base_url, "qwen3.5:4b").with_num_ctx(8192);
    provider
        .execute(&ProviderRequest::non_streaming("qwen3.5:4b", "weather?"))
        .expect("ollama chat with num_ctx");
    let body = request_body(&server.finish().remove(0));
    assert_eq!(body["options"], json!({"num_ctx": 8192}));
}

// ── mode selection ──────────────────────────────────────────────────────────

#[test]
fn api_mode_aliases_cover_bedrock_and_vertex() {
    assert_eq!(
        ApiMode::from_str("bedrock").expect("bedrock alias"),
        ApiMode::BedrockConverse
    );
    assert_eq!(
        ApiMode::from_str("bedrock_converse").expect("canonical bedrock mode"),
        ApiMode::BedrockConverse
    );
    assert_eq!(
        ApiMode::from_str("google-vertex").expect("vertex alias"),
        ApiMode::Vertex
    );
    assert_eq!(ApiMode::BedrockConverse.as_str(), "bedrock_converse");
    assert_eq!(ApiMode::Vertex.as_str(), "vertex");
    assert_eq!(
        ApiMode::BedrockConverse
            .request_path("us.anthropic.claude-sonnet-4-6", false)
            .expect("bedrock path"),
        "/model/us.anthropic.claude-sonnet-4-6/converse"
    );
    assert_eq!(
        ApiMode::Vertex
            .request_path("gemini-3.8-flash", false)
            .expect("vertex path"),
        "/chat/completions"
    );
}

// ── AWS event-stream fixture ────────────────────────────────────────────────

fn bedrock_event_stream(events: &[(&str, &[u8])]) -> Vec<u8> {
    let mut stream = Vec::new();
    for (event_type, payload) in events {
        stream.extend(bedrock_event(event_type, payload));
    }
    stream
}

fn bedrock_event(event_type: &str, payload: &[u8]) -> Vec<u8> {
    let mut headers = Vec::new();
    push_event_header(&mut headers, ":event-type", event_type);
    push_event_header(&mut headers, ":content-type", "application/json");
    push_event_header(&mut headers, ":message-type", "event");
    let total = (12 + headers.len() + payload.len() + 4) as u32;
    let headers_len = headers.len() as u32;
    let mut message = Vec::new();
    message.extend_from_slice(&total.to_be_bytes());
    message.extend_from_slice(&headers_len.to_be_bytes());
    let prelude_crc = crc32(&message[..8]);
    message.extend_from_slice(&prelude_crc.to_be_bytes());
    message.extend_from_slice(&headers);
    message.extend_from_slice(payload);
    let message_crc = crc32(&message);
    message.extend_from_slice(&message_crc.to_be_bytes());
    message
}

fn push_event_header(headers: &mut Vec<u8>, name: &str, value: &str) {
    headers.push(name.len() as u8);
    headers.extend_from_slice(name.as_bytes());
    headers.push(7);
    headers.extend_from_slice(&(value.len() as u16).to_be_bytes());
    headers.extend_from_slice(value.as_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for byte in bytes {
        crc ^= u32::from(*byte);
        for _ in 0..8 {
            let mask = 0u32.wrapping_sub(crc & 1);
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}
