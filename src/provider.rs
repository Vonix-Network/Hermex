use crate::config;
use crate::error::AppError;
use serde_json::json;
use serde_yaml::Value;
use std::io::{Read, Write};
use std::net::TcpStream;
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

pub trait Provider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError>;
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
}

impl Provider for LocalOpenAiProvider {
    fn complete(&self, request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        let endpoint = LoopbackEndpoint::parse(&self.base_url)?;
        let body = serde_json::to_vec(&json!({
            "model": self.model,
            "messages": [{"role": "user", "content": request.user_message}],
            "stream": false
        }))
        .map_err(|error| AppError::Provider(format!("cannot encode local request: {error}")))?;
        let mut stream = TcpStream::connect(endpoint.socket_address()).map_err(|error| {
            AppError::Provider(format!("local provider connection failed: {error}"))
        })?;
        let timeout = Some(Duration::from_secs(5));
        stream.set_read_timeout(timeout)?;
        stream.set_write_timeout(timeout)?;
        let request = format!(
            "POST {} HTTP/1.1\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            endpoint.request_path(), endpoint.host_header(), body.len()
        );
        stream.write_all(request.as_bytes())?;
        stream.write_all(&body)?;
        stream.shutdown(std::net::Shutdown::Write)?;
        let mut response = Vec::new();
        stream.read_to_end(&mut response)?;
        parse_local_response(&response)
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
        "custom" => Ok(Box::new(LocalOpenAiProvider {
            base_url: route.base_url.clone().ok_or_else(|| {
                AppError::Provider("custom provider requires a loopback base URL".into())
            })?,
            model: route.model.clone(),
        })),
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
    fn parse(raw: &str) -> Result<Self, AppError> {
        let rest = raw.strip_prefix("http://").ok_or_else(|| {
            AppError::Provider("local custom provider requires an http:// loopback URL".into())
        })?;
        if rest.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err(AppError::Provider(
                "local provider URL contains unsupported components".into(),
            ));
        }
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, port) = authority.rsplit_once(':').ok_or_else(|| {
            AppError::Provider("local provider URL must include an explicit port".into())
        })?;
        if !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return Err(AppError::Provider(
                "custom provider is restricted to localhost/loopback".into(),
            ));
        }
        let port = port
            .parse::<u16>()
            .map_err(|_| AppError::Provider("local provider URL has an invalid port".into()))?;
        if port == 0 {
            return Err(AppError::Provider(
                "local provider URL cannot use port 0".into(),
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

fn parse_local_response(response: &[u8]) -> Result<CompletionResponse, AppError> {
    let header_end = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| {
            AppError::Provider("local provider returned an incomplete HTTP response".into())
        })?;
    let headers = std::str::from_utf8(&response[..header_end])
        .map_err(|_| AppError::Provider("local provider returned invalid HTTP headers".into()))?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            AppError::Provider("local provider returned an invalid HTTP status".into())
        })?;
    let body = &response[header_end + 4..];
    if !(200..300).contains(&status) {
        return Err(AppError::Provider(format!(
            "local provider returned HTTP status {status}"
        )));
    }
    let value: serde_json::Value = serde_json::from_slice(body).map_err(|error| {
        AppError::Provider(format!("local provider returned invalid JSON: {error}"))
    })?;
    let content = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|message| message.get("content"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| {
            AppError::Provider("local provider response has no choices[0].message.content".into())
        })?;
    Ok(CompletionResponse {
        content: content.into(),
    })
}

#[cfg(test)]
mod tests {
    use super::{parse_local_response, LoopbackEndpoint};

    #[test]
    fn loopback_endpoint_adds_chat_completion_path() {
        let endpoint = LoopbackEndpoint::parse("http://127.0.0.1:8080/v1").unwrap();
        assert_eq!(endpoint.socket_address(), "127.0.0.1:8080");
        assert_eq!(endpoint.request_path(), "/v1/chat/completions");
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
