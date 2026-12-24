use hermes_agent_rs::provider::api_mode::{ApiMode, ApiModeProvider};
use hermes_agent_rs::provider::catalog;
use hermes_agent_rs::provider::gemini;
use hermes_agent_rs::provider::{
    CompletionMode, DeltaSink, Provider, ProviderDelta, ProviderErrorKind, ProviderMessage,
    ProviderRequest, ProviderToolCall, ProviderToolCallingRequest,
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
fn gemini_request_shape_is_asserted_server_side_and_response_parsed() {
    let response_body = json!({
        "candidates": [{
            "content": {"role": "model", "parts": [{"text": "sunny"}]},
            "finishReason": "STOP",
        }],
        "usageMetadata": {
            "promptTokenCount": 11,
            "candidatesTokenCount": 2,
            "totalTokenCount": 13,
        },
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key")
    .with_max_tokens(256)
    .with_system_prompt("Be terse.");

    let response = provider
        .execute(&ProviderRequest::non_streaming(
            "gemini-3.8-flash",
            "weather?",
        ))
        .expect("gemini non-streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("STOP"));

    let request = server.finish();
    assert_eq!(
        request_line(&request),
        "POST /v1beta/models/gemini-3.8-flash:generateContent HTTP/1.1"
    );
    assert_eq!(
        header(&request, "x-goog-api-key").as_deref(),
        Some("gemini-test-key")
    );
    let body = request_body(&request);
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [{"text": "weather?"}]}])
    );
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "Be terse."}]})
    );
    assert_eq!(body["generationConfig"], json!({"maxOutputTokens": 256}));
    assert!(body.get("stream").is_none());

    let parsed = gemini::decode_response(
        br#"{"candidates":[{"content":{"parts":[{"text":"sunny"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":2,"totalTokenCount":13}}"#,
    )
    .expect("gemini usage parse");
    assert_eq!(parsed.usage.prompt_tokens, Some(11));
    assert_eq!(parsed.usage.candidates_tokens, Some(2));
    assert_eq!(parsed.usage.total_tokens, Some(13));
}

#[test]
fn gemini_function_call_response_and_request_encoding_round_trip() {
    let response_body = json!({
        "candidates": [{
            "content": {
                "role": "model",
                "parts": [{"functionCall": {"name": "get_weather", "args": {"city": "Paris"}}}],
            },
            "finishReason": "STOP",
        }],
    })
    .to_string();
    let server = fixture_server(http_response("application/json", &response_body));
    let provider = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key");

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
            model: "gemini-3.8-flash",
            messages: &messages,
            tools: &tools,
            system: None,
        })
        .expect("gemini tool-calling response");
    assert_eq!(response.finish_reason.as_deref(), Some("STOP"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_0",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );

    let request = server.finish();
    assert_eq!(
        request_line(&request),
        "POST /v1beta/models/gemini-3.8-flash:generateContent HTTP/1.1"
    );
    let body = request_body(&request);
    assert_eq!(
        body["contents"][0],
        json!({"role": "user", "parts": [{"text": "weather?"}]})
    );
    assert_eq!(
        body["contents"][1],
        json!({
            "role": "model",
            "parts": [{
                "functionCall": {
                    "id": "call_1",
                    "name": "get_weather",
                    "args": {"city": "Paris"},
                }
            }],
        })
    );
    assert_eq!(
        body["contents"][2],
        json!({
            "role": "user",
            "parts": [{
                "functionResponse": {
                    "id": "call_1",
                    "name": "get_weather",
                    "response": {"content": "{\"temp\":21}"},
                }
            }],
        })
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["name"],
        "get_weather"
    );
    assert_eq!(
        body["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"],
        json!({"type": "object", "properties": {"city": {"type": "string"}}})
    );
}

#[test]
fn gemini_streaming_assembles_text_and_reports_usage() {
    let response_body = concat!(
        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"sun\"}]}}]}\n\n",
        "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"ny\"}]},\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":5,\"candidatesTokenCount\":2,\"totalTokenCount\":7}}\n\n",
    );
    let server = fixture_server(http_response("text/event-stream", response_body));
    let provider = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key");

    let response = provider
        .execute(&ProviderRequest::streaming("gemini-3.8-flash", "weather?"))
        .expect("gemini streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("STOP"));
    assert_eq!(response.mode, CompletionMode::Streaming);

    let request = server.finish();
    assert_eq!(
        request_line(&request),
        "POST /v1beta/models/gemini-3.8-flash:streamGenerateContent?alt=sse HTTP/1.1"
    );

    let parsed = gemini::decode_stream(response_body.as_bytes()).expect("gemini stream usage");
    assert_eq!(parsed.usage.total_tokens, Some(7));

    let mut sink = CollectedDeltas::default();
    let streamed = gemini::decode_stream_with_sink(response_body.as_bytes(), &mut sink)
        .expect("gemini stream deltas");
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
fn gemini_tool_calling_request_places_the_system_prompt_in_system_instruction() {
    let response_body =
        r#"{"candidates":[{"content":{"parts":[{"text":"ok"}]},"finishReason":"STOP"}]}"#;
    let server = fixture_server(http_response("application/json", response_body));
    let provider = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key");
    let messages = vec![ProviderMessage::user("hello")];
    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: "gemini-3.8-flash",
            messages: &messages,
            tools: &[],
            system: Some("Be terse."),
        })
        .expect("gemini tool-calling response");
    assert_eq!(response.content, "ok");

    let body = request_body(&server.finish());
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "Be terse."}]})
    );
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [{"text": "hello"}]}])
    );
}

#[test]
fn gemini_url_helpers_and_header_merge_match_oracle() {
    use hermes_agent_rs::provider::merge_headers_ci;

    assert_eq!(
        gemini::DEFAULT_GEMINI_BASE_URL,
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        gemini::VERTEX_EXPRESS_BASE_URL,
        "https://aiplatform.googleapis.com/v1beta1/publishers/google"
    );
    assert!(gemini::is_gemini_studio_base_url(
        "HTTPS://user:pass@Generativelanguage.GoogleAPIs.com.:443/path"
    ));
    assert!(gemini::is_gemini_studio_base_url(
        "generativelanguage.googleapis.com"
    ));
    assert!(!gemini::is_gemini_studio_base_url(
        "https://generativelanguage.googleapis.com.evil.example"
    ));
    assert!(!gemini::is_gemini_studio_base_url(""));
    assert!(gemini::is_vertex_express_base_url(
        "https://aiplatform.googleapis.com/v1beta1"
    ));
    assert!(gemini::is_vertex_express_base_url(
        "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/p/locations/us-central1"
    ));
    assert!(!gemini::is_vertex_express_base_url(
        "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/p/locations/us/endpoints/openapi"
    ));
    assert!(!gemini::is_vertex_express_base_url(
        "https://aiplatform.googleapis.com.evil.example/v1beta1"
    ));

    assert_eq!(
        gemini::normalize_gemini_base_url(None::<&str>),
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://generativelanguage.googleapis.com/"),
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://generativelanguage.googleapis.com/OpenAI/"),
        "https://generativelanguage.googleapis.com/v1beta"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("http://localhost:4000/gemini"),
        "http://localhost:4000/gemini/v1beta"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://proxy.example/v1alpha"),
        "https://proxy.example/v1alpha"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://proxy.example/v1beta/extra"),
        "https://proxy.example/v1beta/extra/v1beta"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://aiplatform.googleapis.com"),
        "https://aiplatform.googleapis.com/v1beta1/publishers/google"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url("https://aiplatform.googleapis.com/v1beta1/"),
        "https://aiplatform.googleapis.com/v1beta1/publishers/google"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url(
            "https://aiplatform.googleapis.com/v1beta1/projects/p/locations/global"
        ),
        "https://aiplatform.googleapis.com/v1beta1/projects/p/locations/global/publishers/google"
    );
    assert_eq!(
        gemini::normalize_gemini_base_url(
            "https://aiplatform.googleapis.com/v1beta1/publishers/google"
        ),
        "https://aiplatform.googleapis.com/v1beta1/publishers/google"
    );

    assert!(gemini::is_native_gemini_base_url(
        "https://generativelanguage.googleapis.com/v1beta"
    ));
    assert!(!gemini::is_native_gemini_base_url(
        "https://generativelanguage.googleapis.com/v1beta/openai/"
    ));
    assert!(gemini::is_native_gemini_base_url(
        "https://aiplatform.googleapis.com/v1beta1"
    ));
    assert!(!gemini::is_native_gemini_base_url(
        "https://aiplatform.googleapis.com/v1beta1/projects/p/locations/us/endpoints/openapi"
    ));
    assert!(gemini::is_gemini_openai_compat_base_url(
        "https://generativelanguage.googleapis.com/v1beta/openai/"
    ));
    assert!(!gemini::is_gemini_openai_compat_base_url(
        "https://generativelanguage.googleapis.com/v1beta"
    ));
    assert!(!gemini::is_gemini_openai_compat_base_url(
        "https://proxy.example/openai"
    ));
    assert!(gemini::gemini_accepts_parameters_json_schema(
        "https://generativelanguage.googleapis.com/v1beta/"
    ));
    assert!(!gemini::gemini_accepts_parameters_json_schema(
        "https://generativelanguage.googleapis.com/v1beta1"
    ));
    assert!(!gemini::gemini_accepts_parameters_json_schema(
        "https://generativelanguage.googleapis.com/v1"
    ));

    let base = vec![
        ("x-test".to_string(), "1".to_string()),
        ("authorization".to_string(), "Bearer old".to_string()),
    ];
    let auth = vec![
        ("X-Test".to_string(), "2".to_string()),
        ("AUTHORIZATION".to_string(), "Bearer new".to_string()),
    ];
    assert_eq!(
        merge_headers_ci(&[&base, &auth]),
        vec![
            ("X-Test".to_string(), "2".to_string()),
            ("Authorization".to_string(), "Bearer new".to_string()),
        ]
    );
}

#[test]
fn gemini_malformed_and_safety_blocked_responses_fail_closed() {
    let malformed_server =
        fixture_server(http_response("application/json", r#"{"candidates":[]}"#));
    let malformed = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &malformed_server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key");
    let error = malformed
        .execute(&ProviderRequest::non_streaming(
            "gemini-3.8-flash",
            "weather?",
        ))
        .expect_err("empty candidates must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
    let _request = malformed_server.finish();

    let blocked_server = fixture_server(http_response(
        "application/json",
        r#"{"promptFeedback":{"blockReason":"SAFETY"},"candidates":[]}"#,
    ));
    let blocked = ApiModeProvider::new(
        ApiMode::GoogleGenerate,
        &blocked_server.base_url,
        "gemini-3.8-flash",
    )
    .with_api_key("gemini-test-key");
    let error = blocked
        .execute(&ProviderRequest::non_streaming(
            "gemini-3.8-flash",
            "weather?",
        ))
        .expect_err("safety block must surface a typed refusal");
    assert_eq!(error.kind, ProviderErrorKind::UnsupportedCapability);
    assert!(error.message.contains("SAFETY"));
    let _request = blocked_server.finish();
}

#[test]
fn provider_catalog_static_picker_models_and_relisted_ownership_match_v108() {
    // OpenRouter and Vertex expose google/gemini-helium in their static picker lists.
    assert!(catalog::offers_picker_model(
        "openrouter",
        "google/gemini-helium"
    ));
    assert!(catalog::owns_picker_model(
        "openrouter",
        "google/gemini-helium"
    ));
    assert!(catalog::offers_picker_model(
        "vertex",
        "google/gemini-helium"
    ));
    assert!(catalog::owns_picker_model("vertex", "google/gemini-helium"));

    // MiniMax lists DeepSeek-Flash, but ownership metadata marks it as a relisting while its own
    // MiniMax ids remain owned. The native DeepSeek catalog is the owning home.
    for provider in ["minimax", "minimax-cn", "minimax-oauth"] {
        assert!(
            catalog::offers_picker_model(provider, "DeepSeek-Flash"),
            "{provider} must offer DeepSeek-Flash"
        );
        assert!(
            !catalog::owns_picker_model(provider, "DeepSeek-Flash"),
            "{provider} must not own relisted DeepSeek-Flash"
        );
        assert!(
            catalog::owns_picker_model(provider, "MiniMax-M4"),
            "{provider} must own MiniMax-M4"
        );
        assert!(
            catalog::relisted_models(provider)
                .iter()
                .any(|id| id == "deepseek-flash"),
            "{provider} relisted metadata must name deepseek-flash"
        );
    }
    assert!(catalog::offers_picker_model("deepseek", "DeepSeek-Flash"));
    assert!(catalog::owns_picker_model("deepseek", "DeepSeek-Flash"));

    // Existing provider resolution and unknown-provider behavior stays intact.
    assert_eq!(
        catalog::default_model("vertex"),
        Some("google/gemini-3.8-flash")
    );
    assert_eq!(catalog::default_model("minimax"), Some("MiniMax-M4"));
    assert!(catalog::picker_models("not-a-provider").is_empty());
    assert!(!catalog::offers_picker_model(
        "not-a-provider",
        "google/gemini-helium"
    ));
}
