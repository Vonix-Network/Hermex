//! Offline OpenAI-compatible transport tests.
//!
//! Every case talks to a loopback listener started in-process. Nothing here
//! dials an external network.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use hermes_provider::{ChatProvider, OpenAiCompatProvider, ProviderCallError, ProviderConfig};
use hermes_transport::provider_wire::{
    ApiMode, JsonValue, MessageRole, ProviderMessage, ProviderRequest, ProviderToolCall,
    ProviderToolResult, ToolDefinition,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const ATTEMPTS_WITH_RETRY_CAP: usize = 3;
const AUTH_ENV: &str = "HERMES_PROVIDER_TEST_AUTH_7F3A";
const AUTH_KEY: &str = "synthetic-provider-key-7f3a";
const UNSET_ENV: &str = "HERMES_PROVIDER_TEST_UNSET_9F3C2A";
const RETRY_ENV: &str = "HERMES_PROVIDER_TEST_RETRY_1C4E";
const RETRY_KEY: &str = "synthetic-provider-key-retry";
const DECODE_ENV: &str = "HERMES_PROVIDER_TEST_DECODE_88AB";
const DECODE_KEY: &str = "synthetic-provider-key-decode";

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn request_body_projects_model_messages_and_string_tool_arguments() {
    let _env = ENV_LOCK.lock().await;
    set_env(AUTH_ENV, AUTH_KEY);

    let mock = MockServer::spawn(Script::Reply {
        status: 200,
        body: success_body("ok"),
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&mock.base_url(), AUTH_ENV, "configured-model");
    assert_eq!(provider.route_name(), "openai-compat:configured-model");

    let response = provider
        .complete(tool_round_request())
        .await
        .expect("completion");
    assert!(response.error.is_none());

    assert_eq!(mock.connections(), 1, "a success must not be retried");
    let recorded = mock.requests();
    assert_eq!(recorded.len(), 1);
    let request = &recorded[0];
    assert!(
        request.start_line.starts_with("POST ") && request.start_line.contains("/chat/completions"),
        "unexpected request line: {}",
        request.start_line
    );
    let content_type = header(&request.headers, "content-type").unwrap_or("");
    assert!(
        content_type.starts_with("application/json"),
        "unexpected content type: {content_type}"
    );

    let body: serde_json::Value = serde_json::from_str(&request.body).expect("request JSON");
    assert_eq!(body["model"], "configured-model");
    assert_eq!(body["stream"], false);
    let mut keys: Vec<_> = body.as_object().expect("object").keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, vec!["messages", "model", "stream", "tools"]);

    let messages = body["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"], "you are a test");
    assert_eq!(messages[1]["role"], "user");
    assert_eq!(messages[1]["content"], "hi");
    assert_eq!(messages[2]["role"], "assistant");
    assert!(messages[2]["content"].is_null());
    assert_eq!(messages[3]["role"], "tool");
    assert_eq!(messages[3]["content"], "ok");
    assert_eq!(messages[3]["tool_call_id"], "call_1");
    assert_eq!(messages[3]["name"], "terminal");

    let arguments = &messages[2]["tool_calls"][0]["function"]["arguments"];
    assert!(
        arguments.is_string(),
        "function.arguments must be a JSON string, not an object"
    );
    let arguments_text = arguments.as_str().expect("string");
    let parsed: serde_json::Value = serde_json::from_str(arguments_text).expect("arguments JSON");
    assert_eq!(parsed["command"], "pwd");
    assert_eq!(messages[2]["tool_calls"][0]["id"], "call_1");
    assert_eq!(messages[2]["tool_calls"][0]["type"], "function");
    assert_eq!(messages[2]["tool_calls"][0]["function"]["name"], "terminal");

    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "terminal");
    assert_eq!(body["tools"][0]["function"]["description"], "run a command");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");
    assert!(body["tools"][0]["function"]["parameters"].is_object());
}

#[tokio::test]
async fn authorization_header_uses_env_key_and_errors_omit_it() {
    let _env = ENV_LOCK.lock().await;
    set_env(AUTH_ENV, AUTH_KEY);

    let mock = MockServer::spawn(Script::Reply {
        status: 401,
        body: "unauthorized token=".to_string(),
        echo_bearer: true,
    })
    .await;
    let provider = test_provider(&mock.base_url(), AUTH_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("401 must fail");

    let recorded = mock.requests();
    assert_eq!(recorded.len(), 1, "401 must not be retried");
    assert_bearer(&recorded[0].headers, AUTH_KEY);
    assert_no_secret(&error.to_string(), AUTH_KEY, "Display");
    assert_no_secret(&format!("{error:?}"), AUTH_KEY, "Debug");
    assert_no_secret(&format!("{provider:?}"), AUTH_KEY, "provider Debug");
    match error {
        ProviderCallError::Http { status: 401, body } => {
            assert_no_secret(&body, AUTH_KEY, "HTTP body");
            assert!(body.contains("[REDACTED]"));
        }
        other => panic!("expected HTTP 401, got {other}"),
    }
}

#[tokio::test]
async fn unset_credential_is_configuration_error_naming_the_variable() {
    let _env = ENV_LOCK.lock().await;
    if std::env::var_os(UNSET_ENV).is_some() {
        panic!("test environment already defines the unset-key variable");
    }

    let provider = test_provider("http://127.0.0.1:9/v1", UNSET_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("missing credential");
    match error {
        ProviderCallError::Configuration(message) => {
            assert_eq!(
                message,
                format!("environment variable {UNSET_ENV} is unset")
            );
            assert!(message.contains(UNSET_ENV));
            assert!(!message.contains(AUTH_KEY));
            assert!(!message.contains(RETRY_KEY));
            assert!(!message.contains(DECODE_KEY));
        }
        other => panic!("expected Configuration, got {other}"),
    }
}

#[tokio::test]
async fn server_errors_and_connection_refused_honor_retry_cap() {
    let _env = ENV_LOCK.lock().await;
    set_env(RETRY_ENV, RETRY_KEY);

    let huge = "x".repeat(8192);
    let server_error = MockServer::spawn(Script::Reply {
        status: 500,
        body: huge.clone(),
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&server_error.base_url(), RETRY_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("500 must fail");
    match error {
        ProviderCallError::Http { status: 500, body } => {
            assert!(
                body.len() <= 4096,
                "error body was not capped: {}",
                body.len()
            );
            assert!(body.len() < huge.len());
            assert!(body.ends_with("[truncated]"));
            assert_no_secret(&body, RETRY_KEY, "500 body");
        }
        other => panic!("expected HTTP 500, got {other}"),
    }
    assert_eq!(
        server_error.connections(),
        ATTEMPTS_WITH_RETRY_CAP,
        "500 must be tried once plus two retries"
    );

    let rate_limited = MockServer::spawn(Script::Reply {
        status: 429,
        body: "slow down".to_string(),
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&rate_limited.base_url(), RETRY_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("429 must fail");
    assert!(matches!(error, ProviderCallError::Http { status: 429, .. }));
    assert_eq!(rate_limited.connections(), ATTEMPTS_WITH_RETRY_CAP);

    let rejected = MockServer::spawn(Script::Reply {
        status: 400,
        body: "bad request".to_string(),
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&rejected.base_url(), RETRY_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("400 must fail");
    assert!(matches!(error, ProviderCallError::Http { status: 400, .. }));
    assert_eq!(rejected.connections(), 1, "400 must not be retried");

    let closed = closed_port().await;
    let provider = test_provider(
        &format!("http://{closed}/v1"),
        RETRY_ENV,
        "configured-model",
    );
    let started = Instant::now();
    let error = provider
        .complete(user_request())
        .await
        .expect_err("connection refused");
    let elapsed = started.elapsed();
    assert!(
        matches!(error, ProviderCallError::Transport(_)),
        "connection refused must be a transport error, got {error}"
    );
    assert_no_secret(&error.to_string(), RETRY_KEY, "transport Display");
    assert_no_secret(&format!("{error:?}"), RETRY_KEY, "transport Debug");
    assert!(
        elapsed >= Duration::from_millis(40),
        "connection failure returned without retry backoff ({elapsed:?})"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "connection failure exceeded the retry cap ({elapsed:?})"
    );

    let reset = MockServer::spawn(Script::CloseOnAccept).await;
    let provider = test_provider(&reset.base_url(), RETRY_ENV, "configured-model");
    let error = provider
        .complete(user_request())
        .await
        .expect_err("dropped connection");
    assert!(
        matches!(error, ProviderCallError::Transport(_)),
        "dropped connection must be a transport error, got {error}"
    );
    assert_eq!(
        reset.connections(),
        ATTEMPTS_WITH_RETRY_CAP,
        "connection failure must stop at the retry cap"
    );
}

#[tokio::test]
async fn success_body_decodes_assistant_content_and_tool_call() {
    let _env = ENV_LOCK.lock().await;
    set_env(DECODE_ENV, DECODE_KEY);

    let mock = MockServer::spawn(Script::Reply {
        status: 200,
        body: success_body("hello from model"),
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&mock.base_url(), DECODE_ENV, "configured-model");
    let response = provider
        .complete(user_request())
        .await
        .expect("success body");

    assert_eq!(response.api_mode, ApiMode::ChatCompletions);
    assert_eq!(response.model.as_deref(), Some("vendor-model"));
    assert!(response.error.is_none());
    assert_eq!(response.messages.len(), 1);
    let message = &response.messages[0];
    assert_eq!(message.role, MessageRole::Assistant);
    assert_eq!(
        message.content,
        JsonValue::String("hello from model".to_string())
    );
    assert_eq!(message.tool_calls.len(), 1);
    assert_eq!(message.tool_calls[0].id, "call_1");
    assert_eq!(message.tool_calls[0].name, "terminal");
    assert_eq!(
        message.tool_calls[0].arguments,
        JsonValue::object([("command".to_string(), JsonValue::from("pwd"))])
    );
    let usage = response.usage.expect("usage");
    assert_eq!(usage.input_tokens, Some(3));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(usage.total_tokens, Some(8));
}

#[tokio::test]
async fn malformed_body_is_decode_error() {
    let _env = ENV_LOCK.lock().await;
    set_env(DECODE_ENV, DECODE_KEY);

    for body in ["", "not-json", "[]", "{\"choices\":", "{\"choices\":null}"] {
        let mock = MockServer::spawn(Script::Reply {
            status: 200,
            body: body.to_string(),
            echo_bearer: false,
        })
        .await;
        let provider = test_provider(&mock.base_url(), DECODE_ENV, "configured-model");
        let error = provider
            .complete(user_request())
            .await
            .expect_err("malformed body");
        assert!(
            matches!(error, ProviderCallError::Decode(_)),
            "body {body:?} should be Decode, got {error}"
        );
        assert_eq!(mock.connections(), 1, "decode failure must not be retried");
    }
}

#[tokio::test]
async fn provider_error_body_is_a_failure_response() {
    let _env = ENV_LOCK.lock().await;
    set_env(DECODE_ENV, DECODE_KEY);

    let body = serde_json::json!({
        "error": {
            "message": format!("model overloaded {DECODE_KEY}"),
            "type": "server_error",
            "code": "overloaded"
        }
    })
    .to_string();
    let mock = MockServer::spawn(Script::Reply {
        status: 200,
        body,
        echo_bearer: false,
    })
    .await;
    let provider = test_provider(&mock.base_url(), DECODE_ENV, "configured-model");
    let response = provider
        .complete(user_request())
        .await
        .expect("error envelope is a response");
    assert!(response.messages.is_empty());
    assert_no_secret(&format!("{response:?}"), DECODE_KEY, "response Debug");
    let error = response.error.expect("provider error");
    assert_eq!(error.kind.as_deref(), Some("server_error"));
    assert_eq!(error.code.as_deref(), Some("overloaded"));
    assert_no_secret(&error.message, DECODE_KEY, "provider error message");
    assert!(error.message.contains("[REDACTED]"));
}

fn test_provider(base_url: &str, api_key_env: &str, model: &str) -> OpenAiCompatProvider {
    OpenAiCompatProvider::new(ProviderConfig {
        base_url: base_url.to_string(),
        api_key_env: api_key_env.to_string(),
        model: model.to_string(),
        timeout: Duration::from_secs(3),
    })
    .expect("provider")
}

fn user_request() -> ProviderRequest {
    ProviderRequest::new(
        ApiMode::ChatCompletions,
        "request-model",
        vec![ProviderMessage::user("hi")],
    )
}

fn tool_round_request() -> ProviderRequest {
    let call = ProviderToolCall::new(
        "call_1",
        "terminal",
        JsonValue::object([("command".to_string(), JsonValue::from("pwd"))]),
    );
    ProviderRequest::new(
        ApiMode::ChatCompletions,
        "request-model-should-not-be-sent",
        vec![
            ProviderMessage::system("you are a test"),
            ProviderMessage::user("hi"),
            ProviderMessage::assistant_with_tool_calls(vec![call]),
            ProviderToolResult::new("call_1", JsonValue::from("ok"))
                .with_tool_name("terminal")
                .to_message(),
        ],
    )
    .with_tools(vec![ToolDefinition::new(
        "terminal",
        JsonValue::object([
            ("type".to_string(), JsonValue::from("object")),
            (
                "properties".to_string(),
                JsonValue::object([(
                    "command".to_string(),
                    JsonValue::object([("type".to_string(), JsonValue::from("string"))]),
                )]),
            ),
        ]),
    )
    .with_description("run a command")])
}

fn success_body(content: &str) -> String {
    serde_json::json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "model": "vendor-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": content,
                "tool_calls": [{
                    "id": "call_1",
                    "type": "function",
                    "function": {
                        "name": "terminal",
                        "arguments": "{\"command\":\"pwd\"}"
                    }
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {
            "prompt_tokens": 3,
            "completion_tokens": 5,
            "total_tokens": 8
        }
    })
    .to_string()
}

fn set_env(key: &str, value: &str) {
    // SAFETY: integration tests hold ENV_LOCK across set_var and the provider's
    // env::var read, and each test uses a distinct variable name.
    unsafe {
        std::env::set_var(key, value);
    }
}

fn assert_no_secret(text: &str, secret: &str, label: &str) {
    assert!(
        !secret.is_empty() && !text.contains(secret),
        "{label} leaked the credential"
    );
}

fn assert_bearer(headers: &str, key: &str) {
    let value = header(headers, "authorization").unwrap_or("");
    let expected = format!("Bearer {key}");
    assert!(
        value == expected,
        "Authorization header was missing the env-sourced bearer token"
    );
}

fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
    headers.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

#[derive(Clone)]
enum Script {
    Reply {
        status: u16,
        body: String,
        echo_bearer: bool,
    },
    CloseOnAccept,
}

struct RecordedRequest {
    start_line: String,
    headers: String,
    body: String,
}

struct MockServer {
    addr: std::net::SocketAddr,
    connections: Arc<AtomicUsize>,
    requests: Arc<std::sync::Mutex<Vec<RecordedRequest>>>,
    task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn spawn(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let task_connections = Arc::clone(&connections);
        let task_requests = Arc::clone(&requests);
        let task = tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    break;
                };
                task_connections.fetch_add(1, Ordering::SeqCst);
                if matches!(script, Script::CloseOnAccept) {
                    drop(socket);
                    continue;
                }
                // Record the request before the response is written so the
                // client cannot observe completion before the capture lands.
                let _ = serve_one(socket, &script, &task_requests).await;
            }
        });
        Self {
            addr,
            connections,
            requests,
            task,
        }
    }

    fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .drain(..)
            .collect()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_one(
    mut socket: TcpStream,
    script: &Script,
    requests: &std::sync::Mutex<Vec<RecordedRequest>>,
) -> std::io::Result<()> {
    let Script::Reply {
        status,
        body,
        echo_bearer,
    } = script
    else {
        return Ok(());
    };

    let mut buf = Vec::new();
    let mut tmp = [0u8; 2048];
    let total = loop {
        let read = socket.read(&mut tmp).await?;
        if read == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "client closed before the request finished",
            ));
        }
        buf.extend_from_slice(&tmp[..read]);
        if buf.len() > 2 * 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "request too large",
            ));
        }
        match full_request_len(&buf) {
            Ok(Some(len)) => break len,
            Ok(None) => continue,
            Err(message) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    message,
                ));
            }
        }
    };

    let header_end = find_subsequence(&buf, b"\r\n\r\n").expect("header delimiter");
    let header_text = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let raw_body = &buf[header_end + 4..total];
    let request_body = decode_body(&header_text, raw_body);
    let (start_line, headers) = split_headers(&header_text);
    let mut response_body = body.clone();
    if *echo_bearer {
        if let Some(token) =
            header(&headers, "authorization").and_then(|value| value.strip_prefix("Bearer "))
        {
            response_body.push_str(token);
        }
    }
    if let Ok(mut guard) = requests.lock() {
        guard.push(RecordedRequest {
            start_line,
            headers,
            body: request_body,
        });
    }
    let payload = http_response(*status, &response_body);
    socket.write_all(&payload).await?;
    let _ = socket.shutdown().await;
    Ok(())
}

fn split_headers(header_text: &str) -> (String, String) {
    let mut lines = header_text.split("\r\n");
    let start_line = lines.next().unwrap_or("").to_string();
    let headers = lines.collect::<Vec<_>>().join("\r\n");
    (start_line, headers)
}

fn http_response(status: u16, body: &str) -> Vec<u8> {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Error",
    };
    let header = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let mut bytes = header.into_bytes();
    bytes.extend_from_slice(body.as_bytes());
    bytes
}

fn full_request_len(buf: &[u8]) -> Result<Option<usize>, String> {
    let Some(header_end) = find_subsequence(buf, b"\r\n\r\n") else {
        return Ok(None);
    };
    let header_text = std::str::from_utf8(&buf[..header_end]).map_err(|error| error.to_string())?;
    let body_start = header_end + 4;
    if let Some(length) = header(header_text, "content-length") {
        let length: usize = length
            .parse()
            .map_err(|_| "bad content-length".to_string())?;
        let total = body_start + length;
        if buf.len() >= total {
            return Ok(Some(total));
        }
        return Ok(None);
    }
    if header(header_text, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return chunked_total_len(buf, body_start);
    }
    Ok(Some(body_start))
}

fn chunked_total_len(buf: &[u8], mut index: usize) -> Result<Option<usize>, String> {
    loop {
        let Some(line_rel) = find_subsequence(&buf[index..], b"\r\n") else {
            return Ok(None);
        };
        let line = std::str::from_utf8(&buf[index..index + line_rel])
            .map_err(|error| error.to_string())?;
        let size_text = line.split(';').next().unwrap_or("").trim();
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| "bad chunk size".to_string())?;
        index += line_rel + 2;
        if size == 0 {
            let Some(trailer_rel) = find_subsequence(&buf[index..], b"\r\n\r\n") else {
                return Ok(None);
            };
            return Ok(Some(index + trailer_rel + 4));
        }
        if buf.len() < index + size + 2 {
            return Ok(None);
        }
        if &buf[index + size..index + size + 2] != b"\r\n" {
            return Err("chunk missing CRLF".to_string());
        }
        index += size + 2;
    }
}

fn decode_body(header_text: &str, raw_body: &[u8]) -> String {
    if header(header_text, "transfer-encoding")
        .is_some_and(|value| value.to_ascii_lowercase().contains("chunked"))
    {
        return String::from_utf8_lossy(&decode_chunked(raw_body)).into_owned();
    }
    String::from_utf8_lossy(raw_body).into_owned()
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_rel) = find_subsequence(input, b"\r\n") {
        let line = std::str::from_utf8(&input[..line_rel]).unwrap_or("");
        let size =
            usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).unwrap_or(0);
        input = &input[line_rel + 2..];
        if size == 0 || input.len() < size {
            break;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size..];
        if input.starts_with(b"\r\n") {
            input = &input[2..];
        }
    }
    out
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

async fn closed_port() -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind closed-port probe");
    let addr = listener.local_addr().expect("closed-port addr");
    drop(listener);
    addr
}
