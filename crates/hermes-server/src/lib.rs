use bytes::Bytes;
use hermes_agent::{Agent, EchoProvider};
use hermes_config::HermesConfig;
use hermes_core::{ChatRequest, HermesError};
use hermes_transport::{HealthResponse, StatusResponse};
use http_body_util::{BodyExt, Full};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{body::Incoming, header::CONTENT_TYPE, http::StatusCode, Request, Response};
use hyper_util::rt::TokioIo;
use std::convert::Infallible;
use std::sync::Arc;
use thiserror::Error;
use tokio::net::TcpListener;

const VERSION: &str = env!("CARGO_PKG_VERSION");
type HttpBody = Full<Bytes>;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error(transparent)]
    Hermes(#[from] HermesError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

#[derive(Clone)]
struct AppState {
    config: HermesConfig,
    agent: Arc<Agent<EchoProvider>>,
}

pub fn health_response() -> HealthResponse {
    HealthResponse {
        status: "ok".into(),
    }
}

pub fn status_response(config: &HermesConfig) -> StatusResponse {
    StatusResponse {
        service: "hermes-server".into(),
        version: VERSION.into(),
        gateway_enabled: config.gateway_enabled,
        cron_enabled: config.cron_enabled,
    }
}

fn json_response<T: serde::Serialize>(status: StatusCode, value: &T) -> Response<HttpBody> {
    match serde_json::to_vec(value) {
        Ok(body) => Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))
            .expect("static response builder cannot fail"),
        Err(error) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Full::new(Bytes::from(format!(
                "serialization error: {error}"
            ))))
            .expect("static response builder cannot fail"),
    }
}

async fn handle(
    request: Request<Incoming>,
    state: AppState,
) -> Result<Response<HttpBody>, Infallible> {
    let response = match (request.method(), request.uri().path()) {
        (&hyper::Method::GET, "/health") => json_response(StatusCode::OK, &health_response()),
        (&hyper::Method::GET, "/status") => {
            json_response(StatusCode::OK, &status_response(&state.config))
        }
        (&hyper::Method::POST, "/v1/chat") => {
            let body = match request.into_body().collect().await {
                Ok(collected) => collected.to_bytes(),
                Err(error) => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        &serde_json::json!({"error": error.to_string()}),
                    ))
                }
            };
            let chat: ChatRequest = match serde_json::from_slice(&body) {
                Ok(value) => value,
                Err(error) => {
                    return Ok(json_response(
                        StatusCode::BAD_REQUEST,
                        &serde_json::json!({"error": error.to_string()}),
                    ))
                }
            };
            match state
                .agent
                .run_turn(
                    chat.messages
                        .last()
                        .map(|message| message.content.clone())
                        .unwrap_or_default(),
                )
                .await
            {
                Ok(result) => json_response(StatusCode::OK, &result),
                Err(error) => json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({"error": error.to_string()}),
                ),
            }
        }
        _ => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({"error": "not found"}),
        ),
    };
    Ok(response)
}

pub async fn run(config: HermesConfig) -> Result<(), ServerError> {
    let address = config.bind_addr()?;
    let listener = TcpListener::bind(address).await?;
    let state = AppState {
        config,
        agent: Arc::new(Agent::new(EchoProvider)),
    };
    loop {
        let (stream, _) = listener.accept().await?;
        let io = TokioIo::new(stream);
        let state = state.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(request, state.clone()));
            if let Err(error) = http1::Builder::new().serve_connection(io, service).await {
                eprintln!("connection error: {error}");
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_reports_disabled_optional_services_by_default() {
        let response = status_response(&HermesConfig::default());
        assert_eq!(response.service, "hermes-server");
        assert!(!response.gateway_enabled);
        assert!(!response.cron_enabled);
    }
}
