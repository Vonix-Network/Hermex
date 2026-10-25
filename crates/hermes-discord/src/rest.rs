//! Discord REST calls used by the gateway transport.
//!
//! The bot token is read from the environment at each request and placed only
//! on that request's `Authorization` header. It is not a field of [`RestClient`].

use std::collections::HashMap;
use std::fmt;
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::{Method, StatusCode};
use serde_json::Value;

use crate::token::{read_token, redact};
use crate::DiscordError;

const API_PREFIX: &str = "/api/v10";
const MAX_ATTEMPTS: u32 = 4;
const USER_AGENT: &str = "HermesDiscord/0.1";

/// Identity returned by `GET /users/@me`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurrentUser {
    pub id: u64,
    pub username: String,
    pub bot: bool,
}

#[derive(Clone)]
struct Bucket {
    remaining: u32,
    reset_at: Instant,
}

/// HTTP client for Discord's v10 REST API.
///
/// `token_env` is the variable name, never the token.
pub struct RestClient {
    http: reqwest::Client,
    api_base: String,
    token_env: String,
    limits: std::sync::Mutex<HashMap<String, Bucket>>,
}

impl fmt::Debug for RestClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RestClient")
            .field("api_base", &self.api_base)
            .field("token_env", &self.token_env)
            .field("token", &"<redacted>")
            .finish()
    }
}

impl RestClient {
    /// Client aimed at `https://discord.com`.
    pub fn new(token_env: impl Into<String>) -> Result<Self, DiscordError> {
        Self::with_base("https://discord.com", token_env)
    }

    /// Client aimed at `api_base` (no trailing `/api` segment).
    ///
    /// Tests point this at a local HTTP server. Production uses [`RestClient::new`].
    pub fn with_base(
        api_base: impl Into<String>,
        token_env: impl Into<String>,
    ) -> Result<Self, DiscordError> {
        let token_env = token_env.into();
        if token_env.trim().is_empty() {
            return Err(DiscordError::Configuration(
                "token_env must name an environment variable".into(),
            ));
        }
        let api_base = api_base.into().trim_end_matches('/').to_string();
        if api_base.is_empty() {
            return Err(DiscordError::Configuration("api base url is empty".into()));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| DiscordError::Http(error.to_string()))?;
        Ok(Self {
            http,
            api_base,
            token_env,
            limits: std::sync::Mutex::new(HashMap::new()),
        })
    }

    /// `GET /api/v10/users/@me`.
    pub async fn current_user(&self) -> Result<CurrentUser, DiscordError> {
        let payload = self
            .execute(Method::GET, &format!("{API_PREFIX}/users/@me"), None)
            .await?;
        let id = crate::events::snowflake(payload.get("id"), "user id")?;
        let username = payload
            .get("username")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let bot = payload.get("bot").and_then(Value::as_bool).unwrap_or(false);
        Ok(CurrentUser { id, username, bot })
    }

    /// `url` field from `GET /api/v10/gateway/bot`.
    pub async fn gateway_url(&self) -> Result<String, DiscordError> {
        let payload = self
            .execute(Method::GET, &format!("{API_PREFIX}/gateway/bot"), None)
            .await?;
        payload
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_string)
            .ok_or_else(|| DiscordError::Http("gateway response missing url".to_string()))
    }

    /// `POST /api/v10/channels/{channel_id}/messages` with `{"content": ...}`.
    pub async fn create_message(&self, channel_id: u64, content: &str) -> Result<(), DiscordError> {
        let path = format!("{API_PREFIX}/channels/{channel_id}/messages");
        let body = serde_json::json!({ "content": content });
        self.execute(Method::POST, &path, Some(body)).await?;
        Ok(())
    }

    async fn execute(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value, DiscordError> {
        let route = format!("{} {path}", method.as_str());
        let url = format!("{}{path}", self.api_base);
        let mut last_status = StatusCode::TOO_MANY_REQUESTS;
        for _ in 0..MAX_ATTEMPTS {
            self.wait_for_route(&route).await;
            // Read the token at the call site. It lives only for this attempt.
            let token = read_token(&self.token_env)?;
            let auth = format!("Bot {}", token.trim());
            let mut request = self
                .http
                .request(method.clone(), &url)
                .header("Authorization", &auth)
                .header("User-Agent", USER_AGENT);
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) => {
                    return Err(DiscordError::Http(redact(&error.to_string(), token.trim())));
                }
            };
            let status = response.status();
            let headers = response.headers().clone();
            let text = match response.text().await {
                Ok(text) => text,
                Err(error) => {
                    return Err(DiscordError::Http(redact(&error.to_string(), token.trim())));
                }
            };
            let secret = token.trim().to_string();
            drop(token);
            drop(auth);

            if status == StatusCode::TOO_MANY_REQUESTS {
                last_status = status;
                let retry = retry_after_duration(&headers, &text);
                self.mark_limited(&route, retry);
                tokio::time::sleep(retry).await;
                continue;
            }
            self.note_headers(&route, &headers);
            if !status.is_success() {
                return Err(DiscordError::Http(format!(
                    "discord returned HTTP {}: {}",
                    status.as_u16(),
                    truncate(&redact(&text, &secret))
                )));
            }
            if text.trim().is_empty() {
                return Ok(Value::Null);
            }
            return serde_json::from_str(&text).map_err(|error| {
                DiscordError::Http(format!("discord response was not json: {error}"))
            });
        }
        Err(DiscordError::Http(format!(
            "discord rate limit persisted after {MAX_ATTEMPTS} attempts (HTTP {})",
            last_status.as_u16()
        )))
    }

    async fn wait_for_route(&self, route: &str) {
        let delay = {
            let guard = lock_limits(&self.limits);
            guard.get(route).and_then(|bucket| {
                if bucket.remaining == 0 {
                    bucket.reset_at.checked_duration_since(Instant::now())
                } else {
                    None
                }
            })
        };
        if let Some(delay) = delay {
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
        }
    }

    fn note_headers(&self, route: &str, headers: &HeaderMap) {
        let Some(remaining) = header_u32(headers, "x-ratelimit-remaining") else {
            return;
        };
        let reset_after = header_f64(headers, "x-ratelimit-reset-after").unwrap_or(0.0);
        let reset_at = Instant::now() + seconds(reset_after);
        lock_limits(&self.limits).insert(
            route.to_string(),
            Bucket {
                remaining,
                reset_at,
            },
        );
    }

    fn mark_limited(&self, route: &str, retry: Duration) {
        lock_limits(&self.limits).insert(
            route.to_string(),
            Bucket {
                remaining: 0,
                reset_at: Instant::now() + retry,
            },
        );
    }
}

fn lock_limits(
    limits: &std::sync::Mutex<HashMap<String, Bucket>>,
) -> std::sync::MutexGuard<'_, HashMap<String, Bucket>> {
    limits.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn header_u32(headers: &HeaderMap, name: &str) -> Option<u32> {
    header_value(headers, name).and_then(|value| value.trim().parse().ok())
}

fn header_f64(headers: &HeaderMap, name: &str) -> Option<f64> {
    header_value(headers, name).and_then(|value| value.trim().parse().ok())
}

fn retry_after_duration(headers: &HeaderMap, body: &str) -> Duration {
    if let Ok(value) = serde_json::from_str::<Value>(body) {
        if let Some(secs) = value.get("retry_after").and_then(json_f64) {
            return seconds(secs);
        }
    }
    if let Some(secs) = header_f64(headers, "retry-after") {
        return seconds(secs);
    }
    Duration::from_secs(1)
}

fn json_f64(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.parse().ok(),
        _ => None,
    }
}

fn seconds(secs: f64) -> Duration {
    if !secs.is_finite() || secs < 0.0 {
        return Duration::from_millis(0);
    }
    Duration::try_from_secs_f64(secs.min(60.0)).unwrap_or_else(|_| Duration::from_secs(1))
}

fn truncate(body: &str) -> String {
    let mut text: String = body.chars().take(200).collect();
    if body.chars().count() > 200 {
        text.push_str("...");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::{http_header, read_http_request, set_token, write_http_response};
    use std::time::Duration;
    use tokio::net::TcpListener;

    #[test]
    fn debug_redacts_the_token() {
        set_token("HERMES_DISCORD_REST_DEBUG_TOKEN", "super-secret-token");
        let client =
            RestClient::with_base("http://127.0.0.1:9", "HERMES_DISCORD_REST_DEBUG_TOKEN").unwrap();
        let rendered = format!("{client:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("HERMES_DISCORD_REST_DEBUG_TOKEN"));
    }

    #[tokio::test]
    async fn reads_identity_and_gateway_url() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_REST_IDENTITY_TOKEN", "identity-token");
        let client = RestClient::with_base(
            format!("http://{addr}"),
            "HERMES_DISCORD_REST_IDENTITY_TOKEN",
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await.unwrap();
                let target = request.target().to_string();
                let auth = http_header(&request.head, "authorization")
                    .unwrap_or("")
                    .to_string();
                seen.push((target, auth));
                if request.target().contains("/users/@me")
                    || request.target().contains("/users/%40me")
                {
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        r#"{"id":"42","username":"hermes","bot":true}"#,
                    )
                    .await;
                } else if request.target().contains("/gateway/bot") {
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        r#"{"url":"ws://127.0.0.1:9","shards":1}"#,
                    )
                    .await;
                } else {
                    write_http_response(&mut socket, 404, &[], "nope").await;
                }
            }
            seen
        });

        let me = client.current_user().await.unwrap();
        let url = client.gateway_url().await.unwrap();
        assert_eq!(me.id, 42);
        assert_eq!(me.username, "hermes");
        assert!(me.bot);
        assert_eq!(url, "ws://127.0.0.1:9");
        let seen = server.await.unwrap();
        assert!(seen.iter().all(|(_, auth)| auth == "Bot identity-token"));
        assert!(seen
            .iter()
            .any(|(path, _)| path.contains("/users/@me") || path.contains("/users/%40me")));
        assert!(seen.iter().any(|(path, _)| path.contains("/gateway/bot")));
    }

    #[tokio::test]
    async fn posts_message_and_backs_off_on_429() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_REST_429_TOKEN", "rate-token");
        let client =
            RestClient::with_base(format!("http://{addr}"), "HERMES_DISCORD_REST_429_TOKEN")
                .unwrap();

        let server = tokio::spawn(async move {
            let mut seen = Vec::new();
            for status in [429u16, 200] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await.unwrap();
                seen.push((
                    http_header(&request.head, "authorization")
                        .unwrap_or("")
                        .to_string(),
                    request.body.clone(),
                    Instant::now(),
                    request.target().to_string(),
                ));
                if status == 429 {
                    write_http_response(
                        &mut socket,
                        429,
                        &[
                            ("content-type", "application/json"),
                            ("x-ratelimit-remaining", "0"),
                            ("x-ratelimit-reset-after", "0.2"),
                        ],
                        r#"{"message":"slow down","retry_after":0.2,"global":false}"#,
                    )
                    .await;
                } else {
                    write_http_response(
                        &mut socket,
                        200,
                        &[("content-type", "application/json")],
                        r#"{"id":"77"}"#,
                    )
                    .await;
                }
            }
            seen
        });

        client.create_message(555, "hello").await.unwrap();
        let seen = server.await.unwrap();
        assert_eq!(seen.len(), 2);
        for (auth, body, _, target) in &seen {
            assert_eq!(auth, "Bot rate-token");
            assert!(target.contains("/channels/555/messages"));
            let payload: Value = serde_json::from_str(body).unwrap();
            assert_eq!(payload["content"], "hello");
        }
        let gap = seen[1].2.saturating_duration_since(seen[0].2);
        assert!(
            gap >= Duration::from_millis(150),
            "expected backoff, gap was {gap:?}"
        );
    }

    #[tokio::test]
    async fn waits_when_rate_limit_remaining_is_zero() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        set_token("HERMES_DISCORD_REST_REMAINING_TOKEN", "remaining-token");
        let client = RestClient::with_base(
            format!("http://{addr}"),
            "HERMES_DISCORD_REST_REMAINING_TOKEN",
        )
        .unwrap();

        let server = tokio::spawn(async move {
            let mut times = Vec::new();
            for (status_headers, body) in [
                (
                    vec![
                        ("content-type", "application/json"),
                        ("x-ratelimit-remaining", "0"),
                        ("x-ratelimit-reset-after", "0.2"),
                    ],
                    r#"{"id":"1"}"#,
                ),
                (vec![("content-type", "application/json")], r#"{"id":"2"}"#),
            ] {
                let (mut socket, _) = listener.accept().await.unwrap();
                let request = read_http_request(&mut socket).await.unwrap();
                assert_eq!(
                    http_header(&request.head, "authorization"),
                    Some("Bot remaining-token")
                );
                times.push(Instant::now());
                write_http_response(&mut socket, 200, &status_headers, body).await;
            }
            times
        });

        let poster = tokio::spawn(async move {
            client.create_message(7, "one").await.unwrap();
            client.create_message(7, "two").await.unwrap();
        });
        let times = server.await.unwrap();
        poster.await.unwrap();
        let gap = times[1].saturating_duration_since(times[0]);
        assert!(
            gap >= Duration::from_millis(150),
            "expected remaining=0 wait, gap was {gap:?}"
        );
    }
}
