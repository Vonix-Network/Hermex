use crate::config;
use crate::error::AppError;
use serde_json::json;
use serde_yaml::Value;
use std::fmt::{Display, Formatter};
use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRoute {
    pub provider: String,
    pub model: String,
    pub base_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CompletionRequest<'a> {
    pub user_message: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResponse {
    pub content: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompletionMode {
    NonStreaming,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderRequest<'a> {
    pub model: &'a str,
    pub user_message: &'a str,
    pub mode: CompletionMode,
}

impl<'a> ProviderRequest<'a> {
    pub fn non_streaming(model: &'a str, user_message: &'a str) -> Self {
        Self {
            model,
            user_message,
            mode: CompletionMode::NonStreaming,
        }
    }

    pub fn streaming(model: &'a str, user_message: &'a str) -> Self {
        Self {
            model,
            user_message,
            mode: CompletionMode::Streaming,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderResponse {
    pub content: String,
    pub mode: CompletionMode,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderErrorKind {
    InvalidRequest,
    UnsupportedCapability,
    Connection,
    Timeout,
    HttpStatus,
    MalformedResponse,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub kind: ProviderErrorKind,
    pub status: Option<u16>,
    pub message: String,
}

impl ProviderError {
    fn new(kind: ProviderErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            status: None,
            message: message.into(),
        }
    }

    fn invalid_request(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::InvalidRequest, message)
    }

    fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::UnsupportedCapability, message)
    }

    fn connection(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::Connection, message)
    }

    fn malformed_response(message: impl Into<String>) -> Self {
        Self::new(ProviderErrorKind::MalformedResponse, message)
    }

    fn http_status(status: u16) -> Self {
        let mut error = Self::new(
            ProviderErrorKind::HttpStatus,
            format!("local provider returned HTTP status {status}"),
        );
        error.status = Some(status);
        error
    }

    fn from_io(context: &str, error: std::io::Error) -> Self {
        let kind = match error.kind() {
            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                ProviderErrorKind::Timeout
            }
            _ => ProviderErrorKind::Connection,
        };
        Self::new(kind, format!("local provider {context} failed: {error}"))
    }
}

impl Display for ProviderError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

impl From<ProviderError> for AppError {
    fn from(error: ProviderError) -> Self {
        Self::Provider(error.to_string())
    }
}

impl From<AppError> for ProviderError {
    fn from(error: AppError) -> Self {
        let kind = match &error {
            AppError::InvalidInput(_) => ProviderErrorKind::InvalidRequest,
            AppError::Io(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                ProviderErrorKind::Timeout
            }
            AppError::Io(_) => ProviderErrorKind::Connection,
            _ => ProviderErrorKind::Internal,
        };
        Self::new(kind, error.to_string())
    }
}

pub trait Provider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError>;

    fn execute(&self, request: &ProviderRequest<'_>) -> Result<ProviderResponse, ProviderError> {
        if request.mode == CompletionMode::Streaming {
            return Err(ProviderError::unsupported(
                "streaming completion is unsupported by this provider",
            ));
        }
        if request.model.trim().is_empty() {
            return Err(ProviderError::invalid_request(
                "provider request model must not be empty",
            ));
        }
        let response = self
            .complete(&CompletionRequest {
                user_message: request.user_message,
            })
            .map_err(ProviderError::from)?;
        Ok(ProviderResponse {
            content: response.content,
            mode: request.mode,
            finish_reason: None,
        })
    }
}

pub struct MockProvider;

impl Provider for MockProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        let content = std::env::var("HERMES_MOCK_RESPONSE")
            .ok()
            .filter(|value| !value.is_empty())
            .unwrap_or_else(|| format!("mock: {}", request.user_message));
        Ok(CompletionResponse { content })
    }
}

pub struct LocalOpenAiProvider {
    base_url: String,
    model: String,
    timeout: Duration,
}

impl LocalOpenAiProvider {
    pub fn new(base_url: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            model: model.into(),
            timeout: Duration::from_secs(5),
        }
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl Provider for LocalOpenAiProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        let request = ProviderRequest::non_streaming(&self.model, request.user_message);
        self.execute(&request)
            .map(|response| CompletionResponse {
                content: response.content,
            })
            .map_err(AppError::from)
    }

    fn execute(&self, request: &ProviderRequest<'_>) -> Result<ProviderResponse, ProviderError> {
        if request.mode == CompletionMode::Streaming {
            return Err(ProviderError::unsupported(
                "streaming completion is unsupported by the localhost provider",
            ));
        }
        if request.model.trim().is_empty() {
            return Err(ProviderError::invalid_request(
                "provider request model must not be empty",
            ));
        }
        let endpoint = LoopbackEndpoint::parse(&self.base_url)?;
        let body = serde_json::to_vec(&json!({
            "model": request.model,
            "messages": [{"role": "user", "content": request.user_message}],
            "stream": false
        }))
        .map_err(|error| {
            ProviderError::new(
                ProviderErrorKind::Internal,
                format!("cannot encode local request: {error}"),
            )
        })?;
        let socket_address = endpoint.socket_address();
        let addresses = socket_address.to_socket_addrs().map_err(|error| {
            ProviderError::connection(format!("local provider address failed: {error}"))
        })?;
        let mut stream = None;
        let mut last_error = None;
        for address in addresses {
            match TcpStream::connect_timeout(&address, self.timeout) {
                Ok(value) => {
                    stream = Some(value);
                    break;
                }
                Err(error) => last_error = Some(error),
            }
        }
        let mut stream = stream.ok_or_else(|| {
            ProviderError::from_io(
                "connection",
                last_error.unwrap_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::AddrNotAvailable,
                        "no loopback address resolved",
                    )
                }),
            )
        })?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(|error| ProviderError::from_io("read timeout setup", error))?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(|error| ProviderError::from_io("write timeout setup", error))?;
        let request_head = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.request_path(),
            endpoint.host_header(),
            body.len()
        );
        stream
            .write_all(request_head.as_bytes())
            .map_err(|error| ProviderError::from_io("request write", error))?;
        stream
            .write_all(&body)
            .map_err(|error| ProviderError::from_io("request body write", error))?;
        stream
            .shutdown(std::net::Shutdown::Write)
            .map_err(|error| ProviderError::from_io("request shutdown", error))?;
        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .map_err(|error| ProviderError::from_io("response read", error))?;
        parse_provider_response(&response, request.mode)
    }
}

pub fn route(
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    route_with_base_url(config_value, provider_override, model_override, None)
}

pub fn route_with_base_url(
    config_value: &Value,
    provider_override: Option<&str>,
    model_override: Option<&str>,
    base_url_override: Option<&str>,
) -> Result<ProviderRoute, AppError> {
    let model_value = config::get(config_value, "model");
    let (configured_model, configured_provider, configured_base_url) = match model_value {
        Some(Value::String(model)) => (model.clone(), String::new(), String::new()),
        Some(Value::Mapping(map)) => (
            map.get(Value::String("default".into()))
                .or_else(|| map.get(Value::String("model".into())))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            map.get(Value::String("provider".into()))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
            map.get(Value::String("base_url".into()))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .into(),
        ),
        _ => (String::new(), String::new(), String::new()),
    };
    let provider = provider_override
        .unwrap_or(&configured_provider)
        .trim()
        .to_lowercase();
    let model = model_override
        .unwrap_or(&configured_model)
        .trim()
        .to_owned();
    if provider.is_empty() {
        return Err(AppError::Provider(
            "no provider is configured; pass --provider mock for a local deterministic run".into(),
        ));
    }
    let base_url = base_url_override
        .unwrap_or(&configured_base_url)
        .trim()
        .to_owned();
    if provider != "mock" && provider != "custom" {
        return Err(AppError::Provider(format!("unsupported provider {provider:?}; this candidate enables only mock or localhost-only custom routing")));
    }
    if provider == "custom" {
        LoopbackEndpoint::parse(&base_url)?;
    }
    let default_model = if provider == "custom" {
        "local"
    } else {
        "mock"
    };
    Ok(ProviderRoute {
        provider,
        model: if model.is_empty() {
            default_model.into()
        } else {
            model
        },
        base_url: (!base_url.is_empty()).then_some(base_url),
    })
}

pub fn provider_for(route: &ProviderRoute) -> Result<Box<dyn Provider>, AppError> {
    match route.provider.as_str() {
        "mock" => Ok(Box::new(MockProvider)),
        "custom" => Ok(Box::new(LocalOpenAiProvider::new(
            route.base_url.clone().ok_or_else(|| {
                AppError::Provider("custom provider requires a loopback base URL".into())
            })?,
            route.model.clone(),
        ))),
        other => Err(AppError::Provider(format!(
            "unsupported provider {other:?}"
        ))),
    }
}

struct LoopbackEndpoint {
    host: String,
    port: u16,
    path: String,
}

impl LoopbackEndpoint {
    fn parse(raw: &str) -> Result<Self, ProviderError> {
        let rest = raw.strip_prefix("http://").ok_or_else(|| {
            ProviderError::invalid_request("local custom provider requires an http:// loopback URL")
        })?;
        if rest.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err(ProviderError::invalid_request(
                "local provider URL contains unsupported components",
            ));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = authority.rsplit_once(':').ok_or_else(|| {
            ProviderError::invalid_request("local provider URL must include an explicit port")
        })?;
        if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return Err(ProviderError::invalid_request(
                "custom provider is restricted to localhost/loopback",
            ));
        }
        let port = port.parse::<u16>().map_err(|_| {
            ProviderError::invalid_request("local provider URL has an invalid port")
        })?;
        if port == 0 {
            return Err(ProviderError::invalid_request(
                "local provider URL cannot use port 0",
            ));
        }
        let path = if path.is_empty() {
            "/v1/chat/completions".into()
        } else if path.ends_with("/chat/completions") {
            format!("/{path}")
        } else {
            format!("/{}/chat/completions", path.trim_end_matches('/'))
        };
        Ok(Self {
            host: host.into(),
            port,
            path,
        })
    }

    fn socket_address(&self) -> String {
        if self.host == "[::1]" {
            format!("[::1]:{}", self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    fn host_header(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn request_path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
fn parse_local_response(response: &[u8]) -> Result<CompletionResponse, AppError> {
    parse_provider_response(response, CompletionMode::NonStreaming)
        .map(|response| CompletionResponse {
            content: response.content,
        })
        .map_err(AppError::from)
}

fn parse_provider_response(
    response: &[u8],
    mode: CompletionMode,
) -> Result<ProviderResponse, ProviderError> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            ProviderError::malformed_response("local provider returned an incomplete HTTP response")
        })?;
    let headers = std::str::from_utf8(&response[..header_end]).map_err(|_| {
        ProviderError::malformed_response("local provider returned invalid HTTP headers")
    })?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            ProviderError::malformed_response("local provider returned an invalid HTTP status")
        })?;
    if !(200..300).contains(&status) {
        return Err(ProviderError::http_status(status));
    }
    let body = &response[header_end + 4..];
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|error| {
        ProviderError::malformed_response(format!("local provider returned invalid JSON: {error}"))
    })?;
    let choice = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .ok_or_else(|| {
            ProviderError::malformed_response("local provider response has no choices[0] entry")
        })?;
    let message = choice.get("message").ok_or_else(|| {
        ProviderError::malformed_response(
            "local provider response has no choices[0].message object",
        )
    })?;
    let content = message
        .get("content")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            ProviderError::malformed_response(
                "local provider response has no choices[0].message.content",
            )
        })?;
    let finish_reason = choice
        .get("finish_reason")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    Ok(ProviderResponse {
        content: content.into(),
        mode,
        finish_reason,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        parse_local_response, CompletionMode, LocalOpenAiProvider, LoopbackEndpoint, MockProvider,
        Provider, ProviderErrorKind, ProviderRequest,
    };
    use serde_json::Value;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{self, Receiver};
    use std::thread::{self, JoinHandle};
    use std::time::Duration;

    struct MockHttpServer {
        base_url: String,
        request: Receiver<Vec<u8>>,
        join: JoinHandle<()>,
    }

    impl MockHttpServer {
        fn take_request(self) -> Vec<u8> {
            let request = self
                .request
                .recv_timeout(Duration::from_secs(1))
                .expect("mock provider request");
            self.join.join().expect("mock provider server");
            request
        }
    }

    fn mock_http_server(response: String, delay: Duration) -> MockHttpServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (sender, request) = mpsc::channel();
        let join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request_body = Vec::new();
            stream.read_to_end(&mut request_body).unwrap();
            sender.send(request_body).unwrap();
            if delay.as_nanos() != 0 {
                thread::sleep(delay);
            }
            let _ = stream.write_all(response.as_bytes());
        });
        MockHttpServer {
            base_url: format!("http://127.0.0.1:{port}"),
            request,
            join,
        }
    }

    fn http_response(status: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    fn request_body(request: &[u8]) -> Value {
        let header_end = request
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .expect("request headers");
        serde_json::from_slice(&request[header_end + 4..]).expect("request JSON")
    }

    #[test]
    fn loopback_endpoint_adds_chat_completion_path() {
        let endpoint = LoopbackEndpoint::parse("http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(endpoint.socket_address(), "127.0.0.1:8080");
        assert_eq!(endpoint.request_path(), "/v1/chat/completions");
    }

    #[test]
    fn local_http_provider_sends_request_and_parses_response() {
        let response_body =
            r#"{"choices":[{"message":{"content":"fixture response"},"finish_reason":"stop"}]}"#;
        let server = mock_http_server(http_response(200, response_body), Duration::ZERO);
        let provider = LocalOpenAiProvider::new(&server.base_url, "configured-model");
        let request = ProviderRequest::non_streaming("request-model", "hello");

        let response = provider.execute(&request).unwrap();

        assert_eq!(response.content, "fixture response");
        assert_eq!(response.mode, CompletionMode::NonStreaming);
        assert_eq!(response.finish_reason.as_deref(), Some("stop"));
        let raw_request = server.take_request();
        let request_text = String::from_utf8(raw_request.clone()).unwrap();
        assert!(request_text.starts_with("POST /v1/chat/completions HTTP/1.1\r\n"));
        let body = request_body(&raw_request);
        assert_eq!(body["model"], "request-model");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "hello");
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn local_http_provider_reports_http_status() {
        let server = mock_http_server(
            http_response(503, r#"{"error":{"message":"fixture unavailable"}}"#),
            Duration::ZERO,
        );
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model");

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::HttpStatus);
        assert_eq!(error.status, Some(503));
        assert!(error.message.contains("503"));
        let _ = server.take_request();
    }

    #[test]
    fn local_http_provider_rejects_malformed_response() {
        let server = mock_http_server(http_response(200, "not-json"), Duration::ZERO);
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model");

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::MalformedResponse);
        assert!(error.message.contains("invalid JSON"));
        let _ = server.take_request();
    }

    #[test]
    fn local_http_provider_reports_read_timeout() {
        let server = mock_http_server(
            http_response(200, r#"{"choices":[{"message":{"content":"late"}}]}"#),
            Duration::from_millis(100),
        );
        let provider = LocalOpenAiProvider::new(&server.base_url, "fixture-model")
            .with_timeout(Duration::from_millis(20));

        let error = provider
            .execute(&ProviderRequest::non_streaming("fixture-model", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::Timeout);
        assert!(error.message.contains("response read"));
        let _ = server.take_request();
    }

    #[test]
    fn streaming_requests_are_refused_without_fabricated_output() {
        let error = MockProvider
            .execute(&ProviderRequest::streaming("mock", "hello"))
            .unwrap_err();

        assert_eq!(error.kind, ProviderErrorKind::UnsupportedCapability);
        assert!(error.message.contains("streaming"));
    }

    #[test]
    fn local_response_extracts_message_content() {
        let body = r#"{"choices":[{"message":{"content":"fixture response"}}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        assert_eq!(
            parse_local_response(response.as_bytes()).unwrap().content,
            "fixture response"
        );
    }
}
