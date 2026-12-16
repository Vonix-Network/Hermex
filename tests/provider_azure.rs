use hermes_agent_rs::provider::api_mode::{
    ApiMode, ApiModeProvider, AZURE_FOUNDRY_API_KEY_REFUSAL, AZURE_FOUNDRY_API_VERSION,
};
use hermes_agent_rs::provider::{
    api_mode, azure_foundry, catalog, register_azure_foundry_provider, CompletionMode, DeltaSink,
    Provider, ProviderDelta, ProviderErrorKind, ProviderMessage, ProviderRegistry, ProviderRequest,
    ProviderRoute, ProviderToolCall, ProviderToolCallingRequest,
};
use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};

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

const DEPLOYMENT: &str = "gpt-4o-deploy";
const EXPECTED_PATH: &str =
    "/openai/deployments/gpt-4o-deploy/chat/completions?api-version=2025-04-01-preview";

#[test]
fn azure_foundry_alias_path_and_slug_match_the_deployment_route() {
    for alias in [
        "azure_foundry",
        "azure-foundry",
        "azure_foundry_chat",
        "azure",
        "azure-ai",
        "azure-ai-foundry",
    ] {
        assert_eq!(
            ApiMode::from_str(alias).expect("azure alias"),
            ApiMode::AzureFoundry,
            "alias {alias}"
        );
    }
    assert_eq!(ApiMode::AzureFoundry.as_str(), "azure_foundry");
    assert_eq!(ApiMode::AzureFoundry.provider_slug(), "azure-foundry");
    assert_eq!(AZURE_FOUNDRY_API_VERSION, "2025-04-01-preview");
    assert_eq!(
        ApiMode::AzureFoundry
            .request_path(DEPLOYMENT, false)
            .expect("azure path"),
        EXPECTED_PATH
    );
    assert_eq!(
        ApiMode::AzureFoundry
            .request_path(DEPLOYMENT, true)
            .expect("azure streaming path"),
        EXPECTED_PATH
    );
    assert_eq!(
        azure_foundry::request_path(DEPLOYMENT, false).expect("module path"),
        EXPECTED_PATH
    );
    assert!(ApiMode::AzureFoundry
        .request_path("bad/deployment", false)
        .is_err());
}

#[test]
fn azure_foundry_non_streaming_uses_api_key_header_and_openai_encoders() {
    let response_body = json!({
        "id": "chatcmpl-azure",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": "sunny",
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "get_weather",
                        "arguments": "{\"city\":\"Paris\"}",
                    },
                }],
            },
            "finish_reason": "tool_calls",
        }],
        "usage": {"prompt_tokens": 12, "completion_tokens": 4, "total_tokens": 16},
    })
    .to_string();
    let server = fixture_server(vec![json_response(&response_body)]);
    // A configured /openai base path is not duplicated against the deployment
    // route's own /openai segment.
    let provider = ApiModeProvider::new(
        ApiMode::AzureFoundry,
        format!("{}/openai", server.base_url),
        DEPLOYMENT,
    )
    .with_api_key("az-secret-key")
    .with_max_tokens(128);
    let messages = vec![
        ProviderMessage::user("weather?"),
        ProviderMessage::assistant_tool_calls(
            "",
            vec![ProviderToolCall::new(
                "call_0",
                "get_weather",
                r#"{"city":"Paris"}"#,
            )],
        ),
        ProviderMessage::tool("call_0", "get_weather", r#"{"temp":21}"#),
    ];

    let response = provider
        .execute_tool_calling(&ProviderToolCallingRequest {
            model: DEPLOYMENT,
            messages: &messages,
            tools: &weather_tools(),
            system: Some("Be terse."),
        })
        .expect("azure foundry response");
    assert_eq!(response.content, "sunny");
    assert_eq!(response.finish_reason.as_deref(), Some("tool_calls"));
    assert_eq!(
        response.tool_calls,
        vec![ProviderToolCall::new(
            "call_1",
            "get_weather",
            r#"{"city":"Paris"}"#,
        )]
    );
    assert_eq!(response.usage.prompt_tokens, Some(12));
    assert_eq!(response.usage.completion_tokens, Some(4));

    let request = server.finish().remove(0);
    assert_eq!(
        request_line(&request),
        format!("POST {EXPECTED_PATH} HTTP/1.1")
    );
    assert_eq!(
        header(&request, "api-key").as_deref(),
        Some("az-secret-key")
    );
    assert_eq!(
        header(&request, "authorization"),
        None,
        "Azure Foundry API-key mode must not also send a Bearer token"
    );
    let body = request_body(&request);
    assert_eq!(body["model"], DEPLOYMENT);
    assert_eq!(body["stream"], false);
    assert_eq!(body["max_tokens"], 128);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "Be terse.");
    assert_eq!(
        body["messages"][1],
        json!({"role": "user", "content": "weather?"})
    );
    assert_eq!(body["tools"], Value::Array(weather_tools()));
}

#[test]
fn azure_foundry_streaming_delivers_openai_sse_deltas() {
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
    let provider = ApiModeProvider::new(ApiMode::AzureFoundry, &server.base_url, DEPLOYMENT)
        .with_api_key("az-secret-key");
    let messages = vec![ProviderMessage::user("weather?")];
    let request = hermes_agent_rs::provider::ProviderConversationRequest {
        model: DEPLOYMENT,
        messages: &messages,
        mode: CompletionMode::Streaming,
        system: None,
    };
    let mut sink = CollectedDeltas::default();
    let response = provider
        .execute_conversation_with_sink(&request, &mut sink)
        .expect("azure foundry streaming response");
    assert_eq!(response.content, "sunny");
    assert_eq!(
        sink.0,
        vec![
            ProviderDelta::Text("sun".into()),
            ProviderDelta::Text("ny".into()),
        ]
    );

    let request = server.finish().remove(0);
    assert_eq!(
        request_line(&request),
        format!("POST {EXPECTED_PATH} HTTP/1.1")
    );
    assert_eq!(
        header(&request, "api-key").as_deref(),
        Some("az-secret-key")
    );
    assert_eq!(header(&request, "authorization"), None);
    let body = request_body(&request);
    assert_eq!(body["stream"], true);
    assert_eq!(body["model"], DEPLOYMENT);
    assert_eq!(
        body["messages"],
        json!([{"role": "user", "content": "weather?"}])
    );
}

#[test]
fn azure_foundry_missing_api_key_refuses_with_the_exact_oracle_text() {
    const EXPECTED: &str = "Azure Foundry requires an API key. Set AZURE_FOUNDRY_API_KEY in ~/.hermes/.env or run 'hermes model' to configure. To use keyless Microsoft Entra ID auth instead, set model.auth_mode: entra_id in config.yaml (or pick 'Microsoft Entra ID' in 'hermes model').";
    assert_eq!(AZURE_FOUNDRY_API_KEY_REFUSAL, EXPECTED);

    let provider = ApiModeProvider::new(ApiMode::AzureFoundry, "http://127.0.0.1:9", DEPLOYMENT);
    let error = provider
        .execute(&ProviderRequest::non_streaming(DEPLOYMENT, "weather?"))
        .expect_err("missing Azure key must fail closed");
    assert_eq!(error.kind, ProviderErrorKind::InvalidRequest);
    assert_eq!(error.message, EXPECTED);

    let error = ApiMode::AzureFoundry
        .auth_headers(None)
        .expect_err("missing Azure key must refuse");
    assert_eq!(error.message, EXPECTED);

    let error = azure_foundry::require_api_key(None).expect_err("missing Azure key must refuse");
    assert_eq!(error.message, EXPECTED);
    assert_eq!(
        azure_foundry::require_api_key(Some("az-key")).expect("azure key"),
        "az-key"
    );
    let headers = ApiMode::AzureFoundry
        .auth_headers(Some("az-key"))
        .expect("azure auth headers");
    assert_eq!(headers, vec![("api-key".to_owned(), "az-key".to_owned())]);
}

#[test]
fn azure_foundry_base_url_api_version_and_explicit_override_are_honored() {
    let response_body = json!({
        "choices": [{
            "message": {"role": "assistant", "content": "ok"},
            "finish_reason": "stop",
        }],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1},
    })
    .to_string();
    let server = fixture_server(vec![
        json_response(&response_body),
        json_response(&response_body),
    ]);
    let legacy = ApiModeProvider::new(
        ApiMode::AzureFoundry,
        format!("{}/openai?api-version=2024-10-21", server.base_url),
        DEPLOYMENT,
    )
    .with_api_key("az-key");
    legacy
        .execute(&ProviderRequest::non_streaming(DEPLOYMENT, "hi"))
        .expect("legacy base URL response");

    let overridden = ApiModeProvider::new(
        ApiMode::AzureFoundry,
        format!("{}/openai/v1", server.base_url),
        DEPLOYMENT,
    )
    .with_api_key("az-key")
    .with_api_version("2025-01-01-preview");
    overridden
        .execute(&ProviderRequest::non_streaming(DEPLOYMENT, "hi"))
        .expect("overridden API version response");

    let requests = server.finish();
    assert_eq!(
        request_line(&requests[0]),
        format!("POST /openai/deployments/{DEPLOYMENT}/chat/completions?api-version=2024-10-21 HTTP/1.1")
    );
    assert_eq!(
        request_line(&requests[1]),
        format!("POST /openai/deployments/{DEPLOYMENT}/chat/completions?api-version=2025-01-01-preview HTTP/1.1")
    );
}

#[test]
fn azure_foundry_catalog_aliases_model_modes_and_registry_registration() {
    let entry = catalog::require("azure-foundry").expect("azure catalog row");
    assert_eq!(entry.slug, "azure-foundry");
    assert_eq!(
        entry.api_key_env_vars,
        vec!["AZURE_FOUNDRY_API_KEY".to_owned()]
    );
    for alias in ["azure", "azure-ai", "azure-ai-foundry", "azure_foundry"] {
        assert_eq!(
            catalog::find(alias).map(|row| row.slug.as_str()),
            Some("azure-foundry"),
            "catalog alias {alias}"
        );
    }
    assert_eq!(
        catalog::azure_foundry_model_api_mode("gpt-5.3-codex"),
        Some("codex_responses")
    );
    assert_eq!(
        catalog::azure_foundry_model_api_mode("openai/gpt-5-mini"),
        Some("codex_responses")
    );
    assert_eq!(
        catalog::azure_foundry_model_api_mode("o3-mini"),
        Some("codex_responses")
    );
    assert_eq!(catalog::azure_foundry_model_api_mode("gpt-4o"), None);
    assert_eq!(catalog::azure_foundry_model_api_mode("gpt-4.1"), None);

    let route = ProviderRoute {
        provider: "azure-foundry".into(),
        model: DEPLOYMENT.into(),
        base_url: Some("http://127.0.0.1:9/openai".into()),
    };
    api_mode::validate_azure_foundry_route(&route).expect("loopback azure route");
    let mut registry = ProviderRegistry::new();
    register_azure_foundry_provider(&mut registry).expect("register azure provider");
    assert_eq!(registry.names(), vec!["azure-foundry".to_owned()]);
    registry
        .validate_route(&route)
        .expect("registry azure route");

    let missing = ProviderRoute {
        provider: "azure-foundry".into(),
        model: DEPLOYMENT.into(),
        base_url: None,
    };
    let error =
        api_mode::validate_azure_foundry_route(&missing).expect_err("missing base URL must refuse");
    assert_eq!(
        error.to_string(),
        format!(
            "error: provider: {}",
            "Azure Foundry requires a base URL. Set it via 'hermes model' or the AZURE_FOUNDRY_BASE_URL environment variable."
        )
    );
    let remote = ProviderRoute {
        provider: "azure-foundry".into(),
        model: DEPLOYMENT.into(),
        base_url: Some("https://example.openai.azure.com/openai".into()),
    };
    assert!(api_mode::validate_azure_foundry_route(&remote).is_err());
}
