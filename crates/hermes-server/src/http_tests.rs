//! Offline HTTP tests. The provider is scripted in-process. No socket leaves
//! 127.0.0.1, and nothing reads a credential value.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use hermes_config::HermesConfig;
use hermes_provider::{ChatProvider, ProviderCallError};
use hermes_transport::provider_wire::{
    ApiMode, JsonValue, MessageRole, ProviderMessage, ProviderRequest, ProviderResponse,
    ProviderUsage,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::guards::{AuthMode, CorsPolicy, RateLimiter};
use crate::{App, ChatRun, ServerRuntimeConfig};

struct ScriptedProvider {
    route: &'static str,
    calls: AtomicUsize,
    steps: Mutex<VecDeque<Step>>,
    seen: Mutex<Vec<Vec<ProviderMessage>>>,
}

enum Step {
    Text {
        text: String,
        input_tokens: u64,
        output_tokens: u64,
    },
    Fail,
}

impl ScriptedProvider {
    fn new(route: &'static str, steps: Vec<Step>) -> Arc<Self> {
        Arc::new(Self {
            route,
            calls: AtomicUsize::new(0),
            steps: Mutex::new(VecDeque::from(steps)),
            seen: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn seen(&self) -> Vec<Vec<ProviderMessage>> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

#[async_trait]
impl ChatProvider for ScriptedProvider {
    fn route_name(&self) -> String {
        self.route.to_string()
    }

    async fn complete(
        &self,
        request: ProviderRequest,
    ) -> Result<ProviderResponse, ProviderCallError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request.messages.clone());
        let step = self
            .steps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop_front();
        match step {
            Some(Step::Text {
                text,
                input_tokens,
                output_tokens,
            }) => {
                let mut response = ProviderResponse::success(
                    ApiMode::ChatCompletions,
                    request.model,
                    vec![ProviderMessage::assistant(text)],
                );
                response.usage = Some(ProviderUsage::new(input_tokens, output_tokens));
                Ok(response)
            }
            Some(Step::Fail) => Err(ProviderCallError::Transport(
                "synthetic transport failure".to_string(),
            )),
            None => Err(ProviderCallError::Transport(
                "scripted provider has no response left".to_string(),
            )),
        }
    }
}

fn text(text: &str, input_tokens: u64, output_tokens: u64) -> Step {
    Step::Text {
        text: text.to_string(),
        input_tokens,
        output_tokens,
    }
}

struct ServerGuard {
    handle: tokio::task::JoinHandle<()>,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_server(provider: Arc<dyn ChatProvider>) -> (SocketAddr, ServerGuard) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let address = listener.local_addr().expect("local address");
    let runtime = ServerRuntimeConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: "HERMES_D2_HTTP_TEST_KEY".into(),
        model: "test-model".into(),
        workspace: std::env::temp_dir(),
    };
    let app = App::new(HermesConfig::default(), runtime, provider).expect("app");
    let handle = tokio::spawn(async move {
        let _ = app.serve(listener).await;
    });
    tokio::task::yield_now().await;
    (address, ServerGuard { handle })
}

/// Spawn a server with explicit production guards.
async fn spawn_guarded_server(
    provider: Arc<dyn ChatProvider>,
    auth: AuthMode,
    limit: usize,
    cors: CorsPolicy,
) -> (SocketAddr, ServerGuard) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral port");
    let address = listener.local_addr().expect("local address");
    let runtime = ServerRuntimeConfig {
        base_url: "http://127.0.0.1:9/v1".into(),
        api_key_env: "HERMES_D2_HTTP_TEST_KEY".into(),
        model: "test-model".into(),
        workspace: std::env::temp_dir(),
    };
    let app = App::with_guards(
        HermesConfig::default(),
        runtime,
        provider,
        auth,
        RateLimiter::new(limit, std::time::Duration::from_secs(60)),
        cors,
    )
    .expect("app");
    let handle = tokio::spawn(async move {
        let _ = app.serve(listener).await;
    });
    tokio::task::yield_now().await;
    (address, ServerGuard { handle })
}

struct HttpReply {
    status: u16,
    content_type: String,
    body: String,
}

async fn exchange(address: SocketAddr, method: &str, path: &str, body: Option<&str>) -> HttpReply {
    exchange_with_headers(address, method, path, body, &[]).await
}

async fn exchange_with_headers(
    address: SocketAddr,
    method: &str,
    path: &str,
    body: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> HttpReply {
    let mut stream = TcpStream::connect(address).await.expect("connect");
    let body = body.unwrap_or("");
    let mut headers = String::new();
    for (name, value) in extra_headers {
        headers.push_str(&format!("{name}: {value}\r\n"));
    }
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
        body.len()
    );
    stream
        .write_all(request.as_bytes())
        .await
        .expect("write request");
    stream.flush().await.expect("flush request");

    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        if let Some(reply) = parse_http(&buffer) {
            return reply;
        }
        let read = stream.read(&mut chunk).await.expect("read response");
        assert!(
            read > 0,
            "connection closed before a complete response: {}",
            String::from_utf8_lossy(&buffer)
        );
        buffer.extend_from_slice(&chunk[..read]);
        assert!(buffer.len() < 2_000_000, "response grew without a body");
    }
}

fn parse_http(buffer: &[u8]) -> Option<HttpReply> {
    let header_end = buffer.windows(4).position(|window| window == b"\r\n\r\n")?;
    let header_text = std::str::from_utf8(&buffer[..header_end]).expect("response headers");
    let mut lines = header_text.lines();
    let status_line = lines.next().expect("status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .expect("status code")
        .parse()
        .expect("numeric status");
    let mut content_type = String::new();
    let mut content_length = None;
    for line in lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("content-type") {
            content_type = value.trim().to_string();
        } else if name.eq_ignore_ascii_case("content-length") {
            content_length = value.trim().parse().ok();
        }
    }
    // A 204 has no body and therefore no Content-Length; treat it as complete
    // once the headers have arrived.
    let length = match content_length {
        Some(length) => length,
        None if status == 204 => 0,
        None => return None,
    };
    let body_start = header_end + 4;
    let body_end = body_start.checked_add(length)?;
    if buffer.len() < body_end {
        return None;
    }
    let body = std::str::from_utf8(&buffer[body_start..body_end])
        .expect("utf-8 json body")
        .to_string();
    Some(HttpReply {
        status,
        content_type,
        body,
    })
}

fn assert_json_content_type(reply: &HttpReply) {
    assert!(
        reply
            .content_type
            .to_ascii_lowercase()
            .starts_with("application/json"),
        "content-type was {}",
        reply.content_type
    );
}

fn user_texts(messages: &[ProviderMessage]) -> Vec<String> {
    messages
        .iter()
        .filter(|message| message.role == MessageRole::User)
        .filter_map(|message| match &message.content {
            JsonValue::String(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn scripted_provider_answers_a_real_http_chat() {
    let provider = ScriptedProvider::new("scripted", vec![text("reply-one", 4, 6)]);
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let reply = exchange(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"hello from the client"}"#),
    )
    .await;
    assert_eq!(reply.status, 200);
    assert_json_content_type(&reply);
    let chat: ChatRun = serde_json::from_str(&reply.body).expect("chat json");
    assert_eq!(chat.reply, "reply-one");
    assert!(!chat.session_id.is_empty());
    assert_eq!(chat.iterations, 1);
    assert_eq!(chat.tool_calls, 0);
    assert_eq!(chat.stop_reason, "completed");
    assert_eq!(chat.input_tokens, 4);
    assert_eq!(chat.output_tokens, 6);
    assert_eq!(provider.calls(), 1);
    let seen = provider.seen();
    assert_eq!(
        user_texts(&seen[0]),
        vec!["hello from the client".to_string()]
    );
}

#[tokio::test]
async fn health_is_liveness_and_does_not_call_the_provider() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/health", None).await;
    assert_eq!(reply.status, 200);
    assert_json_content_type(&reply);
    let body: serde_json::Value = serde_json::from_str(&reply.body).expect("health json");
    assert_eq!(body, serde_json::json!({"status": "ok"}));
    assert_eq!(provider.calls(), 0);
}

#[tokio::test]
async fn status_reports_route_model_and_tool_count_without_calling_provider() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "GET", "/status", None).await;
    assert_eq!(reply.status, 200);
    assert_json_content_type(&reply);
    assert!(!reply.body.to_ascii_lowercase().contains("healthy"));
    let body: serde_json::Value = serde_json::from_str(&reply.body).expect("status json");
    assert_eq!(body["service"], "hermes-server");
    assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(body["gateway_enabled"], false);
    assert_eq!(body["cron_enabled"], false);
    assert_eq!(body["provider_route"], "scripted");
    assert_eq!(body["tools"], 4);
    assert_eq!(body["model"], "test-model");
    assert_eq!(provider.calls(), 0);
}

#[tokio::test]
async fn reused_session_id_sends_the_prior_transcript() {
    let provider = ScriptedProvider::new(
        "scripted",
        vec![text("reply-one", 1, 1), text("reply-two", 2, 2)],
    );
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let first = exchange(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"first-turn"}"#),
    )
    .await;
    assert_eq!(first.status, 200);
    let first_chat: ChatRun = serde_json::from_str(&first.body).expect("first chat");
    assert_eq!(first_chat.reply, "reply-one");

    let second_body = format!(
        r#"{{"message":"second-turn","session_id":"{}"}}"#,
        first_chat.session_id
    );
    let second = exchange(address, "POST", "/v1/chat", Some(&second_body)).await;
    assert_eq!(second.status, 200);
    let second_chat: ChatRun = serde_json::from_str(&second.body).expect("second chat");
    assert_eq!(second_chat.reply, "reply-two");
    assert_eq!(second_chat.session_id, first_chat.session_id);

    let seen = provider.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(user_texts(&seen[0]), vec!["first-turn".to_string()]);
    assert_eq!(
        user_texts(&seen[1]),
        vec!["first-turn".to_string(), "second-turn".to_string()]
    );
    assert!(seen[1].iter().any(|message| {
        message.role == MessageRole::Assistant
            && message.content == JsonValue::String("reply-one".into())
    }));
}

#[tokio::test]
async fn malformed_chat_body_is_400_json_and_the_server_stays_up() {
    let provider = ScriptedProvider::new("scripted", Vec::new());
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "POST", "/v1/chat", Some("<<<")).await;
    assert_eq!(reply.status, 400);
    assert_json_content_type(&reply);
    let body: serde_json::Value = serde_json::from_str(&reply.body).expect("error json");
    assert!(body["error"].as_str().is_some());
    assert!(body.get("reply").is_none());
    assert_eq!(provider.calls(), 0);

    let health = exchange(address, "GET", "/health", None).await;
    assert_eq!(health.status, 200);
}

#[tokio::test]
async fn provider_failure_is_5xx_json_and_not_an_empty_200() {
    let provider = ScriptedProvider::new("scripted", vec![Step::Fail]);
    let (address, _guard) = spawn_server(Arc::clone(&provider) as Arc<dyn ChatProvider>).await;
    let reply = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"hello"}"#)).await;
    assert_ne!(reply.status, 200);
    assert!(
        (500..600).contains(&reply.status),
        "status {}",
        reply.status
    );
    assert_json_content_type(&reply);
    let body: serde_json::Value = serde_json::from_str(&reply.body).expect("error json");
    let message = body["error"].as_str().expect("error string");
    assert!(message.contains("synthetic transport failure"));
    assert!(body.get("reply").is_none());
    assert_eq!(provider.calls(), 1);
}

#[tokio::test]
async fn auth_required_rejects_a_request_with_no_bearer() {
    std::env::set_var("HERMES_TEST_SRV_TOKEN_1", "tok-value");
    let provider = ScriptedProvider::new("scripted", vec![text("hi", 1, 1)]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Required {
            token_env: "HERMES_TEST_SRV_TOKEN_1".into(),
        },
        100,
        CorsPolicy::default(),
    )
    .await;
    let reply = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"hello"}"#)).await;
    assert_eq!(reply.status, 401);
    assert_eq!(
        provider.calls(),
        0,
        "unauthorised request must not reach the provider"
    );
    std::env::remove_var("HERMES_TEST_SRV_TOKEN_1");
}

#[tokio::test]
async fn auth_required_accepts_the_right_bearer() {
    std::env::set_var("HERMES_TEST_SRV_TOKEN_2", "tok-value");
    let provider = ScriptedProvider::new("scripted", vec![text("authorised", 1, 1)]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Required {
            token_env: "HERMES_TEST_SRV_TOKEN_2".into(),
        },
        100,
        CorsPolicy::default(),
    )
    .await;
    let reply = exchange_with_headers(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"hello"}"#),
        &[("Authorization", "Bearer tok-value")],
    )
    .await;
    assert_eq!(reply.status, 200, "body: {}", reply.body);
    std::env::remove_var("HERMES_TEST_SRV_TOKEN_2");
}

#[tokio::test]
async fn auth_required_rejects_a_wrong_bearer() {
    std::env::set_var("HERMES_TEST_SRV_TOKEN_3", "tok-value");
    let provider = ScriptedProvider::new("scripted", vec![text("hi", 1, 1)]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Required {
            token_env: "HERMES_TEST_SRV_TOKEN_3".into(),
        },
        100,
        CorsPolicy::default(),
    )
    .await;
    let reply = exchange_with_headers(
        address,
        "POST",
        "/v1/chat",
        Some(r#"{"message":"hello"}"#),
        &[("Authorization", "Bearer wrong")],
    )
    .await;
    assert_eq!(reply.status, 401);
    std::env::remove_var("HERMES_TEST_SRV_TOKEN_3");
}

#[tokio::test]
async fn health_stays_open_without_a_token() {
    std::env::set_var("HERMES_TEST_SRV_TOKEN_4", "tok-value");
    let provider = ScriptedProvider::new("scripted", vec![]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Required {
            token_env: "HERMES_TEST_SRV_TOKEN_4".into(),
        },
        100,
        CorsPolicy::default(),
    )
    .await;
    let reply = exchange(address, "GET", "/health", None).await;
    assert_eq!(
        reply.status, 200,
        "a supervisor must probe liveness without a token"
    );
    std::env::remove_var("HERMES_TEST_SRV_TOKEN_4");
}

#[tokio::test]
async fn rate_limit_returns_429_after_the_budget() {
    let provider = ScriptedProvider::new("scripted", vec![text("a", 1, 1), text("b", 1, 1)]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Disabled,
        1,
        CorsPolicy::default(),
    )
    .await;
    let first = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"one"}"#)).await;
    assert_eq!(first.status, 200, "body: {}", first.body);
    let second = exchange(address, "POST", "/v1/chat", Some(r#"{"message":"two"}"#)).await;
    assert_eq!(second.status, 429);
    assert_eq!(
        provider.calls(),
        1,
        "the limited request must not reach the provider"
    );
}

#[tokio::test]
async fn cors_preflight_is_answered_without_a_token() {
    std::env::set_var("HERMES_TEST_SRV_TOKEN_5", "tok-value");
    let provider = ScriptedProvider::new("scripted", vec![]);
    let (address, _guard) = spawn_guarded_server(
        provider.clone(),
        AuthMode::Required {
            token_env: "HERMES_TEST_SRV_TOKEN_5".into(),
        },
        100,
        CorsPolicy::new(vec!["https://app.example".into()]),
    )
    .await;
    let reply = exchange_with_headers(
        address,
        "OPTIONS",
        "/v1/chat",
        None,
        &[
            ("Origin", "https://app.example"),
            ("Access-Control-Request-Method", "POST"),
        ],
    )
    .await;
    assert_eq!(
        reply.status, 204,
        "a browser cannot send Authorization on a preflight"
    );
    std::env::remove_var("HERMES_TEST_SRV_TOKEN_5");
}
