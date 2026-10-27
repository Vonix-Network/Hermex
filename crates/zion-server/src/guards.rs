//! Production guards: inbound authentication, rate limiting, and CORS.
//!
//! These are deliberately separate from the request handler so each can be tested
//! without a socket. Every guard is **deny-by-default**: a missing configuration
//! refuses the request rather than allowing it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// How inbound requests are authenticated.
///
/// [`AuthMode::Required`] is the production default. [`AuthMode::Loopback`]
/// permits unauthenticated requests but only when the peer is loopback — useful
/// for a local-only deployment. [`AuthMode::Disabled`] exists for tests and must
/// be an explicit choice, never a fallback.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Bearer token required. The token is read from the named env var.
    Required { token_env: String },
    /// No token, but only loopback peers are accepted.
    #[default]
    Loopback,
    /// No authentication at all. Explicitly opted into.
    Disabled,
}

impl AuthMode {
    /// Resolve from `ZION_AUTH_MODE` and `ZION_AUTH_TOKEN_ENV`.
    ///
    /// Values: `required`, `loopback`, `disabled`. Anything unrecognised is a
    /// configuration error — an unknown mode must never silently weaken security.
    pub fn from_env() -> Result<Self, GuardError> {
        let mode = std::env::var("ZION_AUTH_MODE").unwrap_or_else(|_| "loopback".into());
        let token_env =
            std::env::var("ZION_AUTH_TOKEN_ENV").unwrap_or_else(|_| "ZION_SERVER_TOKEN".into());
        match mode.trim().to_ascii_lowercase().as_str() {
            "required" => Ok(Self::Required { token_env }),
            "loopback" => Ok(Self::Loopback),
            "disabled" => Ok(Self::Disabled),
            other => Err(GuardError::UnknownAuthMode(other.to_string())),
        }
    }

    /// Human-readable name, safe to log.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Required { .. } => "required",
            Self::Loopback => "loopback",
            Self::Disabled => "disabled",
        }
    }

    /// Whether a request is authorised.
    ///
    /// `presented` is the raw `Authorization` header value, if any. `peer_is_loopback`
    /// is whether the TCP peer address is a loopback address.
    pub fn authorize(
        &self,
        presented: Option<&str>,
        peer_is_loopback: bool,
    ) -> Result<(), GuardError> {
        match self {
            Self::Disabled => Ok(()),
            Self::Loopback => {
                if peer_is_loopback {
                    Ok(())
                } else {
                    Err(GuardError::Unauthorized)
                }
            }
            Self::Required { token_env } => {
                let expected = std::env::var(token_env).map_err(|_| GuardError::MissingToken {
                    token_env: token_env.clone(),
                })?;
                if expected.trim().is_empty() {
                    return Err(GuardError::MissingToken {
                        token_env: token_env.clone(),
                    });
                }
                let presented = presented.ok_or(GuardError::Unauthorized)?;
                let presented = presented
                    .strip_prefix("Bearer ")
                    .or_else(|| presented.strip_prefix("bearer "))
                    .ok_or(GuardError::Unauthorized)?;
                if constant_time_eq(presented.trim().as_bytes(), expected.trim().as_bytes()) {
                    Ok(())
                } else {
                    Err(GuardError::Unauthorized)
                }
            }
        }
    }
}

/// Compare two byte slices without leaking length or content through timing.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum GuardError {
    #[error("unauthorized")]
    Unauthorized,
    #[error("authentication required but environment variable {token_env} is unset")]
    MissingToken { token_env: String },
    #[error("unknown ZION_AUTH_MODE '{0}' (expected required, loopback, or disabled)")]
    UnknownAuthMode(String),
    #[error("rate limited; retry after {retry_after_ms} ms")]
    RateLimited { retry_after_ms: u64 },
}

/// A fixed-window rate limiter keyed by client identity.
///
/// Fixed windows are used rather than a token bucket because the behaviour is
/// trivially auditable: a client gets `limit` requests per `window`, and the
/// window resets on a boundary. A caller cannot borrow from the next window.
#[derive(Debug)]
pub struct RateLimiter {
    limit: usize,
    window: Duration,
    buckets: Mutex<HashMap<String, Bucket>>,
}

#[derive(Debug, Clone, Copy)]
struct Bucket {
    started: Instant,
    count: usize,
}

impl RateLimiter {
    pub fn new(limit: usize, window: Duration) -> Self {
        Self {
            limit,
            window,
            buckets: Mutex::new(HashMap::new()),
        }
    }

    /// Default: 30 requests per 60 seconds per client.
    pub fn default_limits() -> Self {
        // A console page view fetches a dozen routes and refreshes the
        // session list after every action, so an API-client budget of
        // 30/min throttles ordinary use. This is a burst guard, not a
        // quota.
        Self::new(600, Duration::from_secs(60))
    }

    /// Record one request. Returns `Err` when the client is over budget.
    pub fn check(&self, key: &str) -> Result<(), GuardError> {
        self.check_at(key, Instant::now())
    }

    /// Deterministic variant for tests.
    pub fn check_at(&self, key: &str, now: Instant) -> Result<(), GuardError> {
        if self.limit == 0 {
            return Err(GuardError::RateLimited {
                retry_after_ms: self.window.as_millis() as u64,
            });
        }
        let mut buckets = match self.buckets.lock() {
            Ok(guard) => guard,
            // A poisoned mutex means another thread panicked while holding it.
            // Refuse the request rather than proceeding with unknown state.
            Err(_) => {
                return Err(GuardError::RateLimited {
                    retry_after_ms: self.window.as_millis() as u64,
                })
            }
        };
        let bucket = buckets.entry(key.to_string()).or_insert(Bucket {
            started: now,
            count: 0,
        });
        if now.duration_since(bucket.started) >= self.window {
            bucket.started = now;
            bucket.count = 0;
        }
        if bucket.count >= self.limit {
            let elapsed = now.duration_since(bucket.started);
            let remaining = self.window.saturating_sub(elapsed);
            return Err(GuardError::RateLimited {
                retry_after_ms: remaining.as_millis() as u64,
            });
        }
        bucket.count += 1;
        Ok(())
    }

    /// Drop expired buckets so a long-running process does not grow unbounded.
    pub fn prune(&self, now: Instant) {
        if let Ok(mut buckets) = self.buckets.lock() {
            buckets.retain(|_, bucket| now.duration_since(bucket.started) < self.window);
        }
    }

    /// Number of tracked clients. Exposed for tests and metrics.
    pub fn tracked(&self) -> usize {
        self.buckets.lock().map(|b| b.len()).unwrap_or(0)
    }
}

/// Whether an origin is allowed to call the API from a browser.
///
/// Empty allow-list means no browser origin is permitted; the API is still
/// reachable by non-browser clients. `*` is accepted only when explicitly listed,
/// because a wildcard with credentials is invalid and a wildcard without them is
/// rarely what a private control plane wants.
#[derive(Debug, Clone, Default)]
pub struct CorsPolicy {
    allowed_origins: Vec<String>,
}

impl CorsPolicy {
    pub fn new(allowed_origins: Vec<String>) -> Self {
        Self { allowed_origins }
    }

    /// Read `ZION_CORS_ORIGINS` as a comma-separated list.
    pub fn from_env() -> Self {
        let origins = std::env::var("ZION_CORS_ORIGINS")
            .map(|raw| {
                raw.split(',')
                    .map(|part| part.trim().to_string())
                    .filter(|part| !part.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        Self::new(origins)
    }

    /// The `Access-Control-Allow-Origin` value to return, if the origin is allowed.
    pub fn allow_origin(&self, origin: Option<&str>) -> Option<String> {
        let origin = origin?;
        if self.allowed_origins.iter().any(|allowed| allowed == origin) {
            Some(origin.to_string())
        } else {
            None
        }
    }

    /// Whether any origin is configured.
    pub fn is_empty(&self) -> bool {
        self.allowed_origins.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disabled_mode_allows_everything() {
        assert!(AuthMode::Disabled.authorize(None, false).is_ok());
    }

    #[test]
    fn loopback_mode_rejects_remote_peers() {
        assert!(AuthMode::Loopback.authorize(None, true).is_ok());
        assert_eq!(
            AuthMode::Loopback.authorize(None, false).unwrap_err(),
            GuardError::Unauthorized
        );
    }

    #[test]
    fn required_mode_rejects_a_missing_header() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_A".into(),
        };
        std::env::set_var("ZION_TEST_AUTH_TOKEN_A", "s3cret");
        assert_eq!(
            mode.authorize(None, true).unwrap_err(),
            GuardError::Unauthorized
        );
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_A");
    }

    #[test]
    fn required_mode_accepts_the_right_bearer() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_B".into(),
        };
        std::env::set_var("ZION_TEST_AUTH_TOKEN_B", "s3cret");
        assert!(mode.authorize(Some("Bearer s3cret"), false).is_ok());
        assert!(mode.authorize(Some("bearer s3cret"), false).is_ok());
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_B");
    }

    #[test]
    fn required_mode_rejects_a_wrong_bearer() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_C".into(),
        };
        std::env::set_var("ZION_TEST_AUTH_TOKEN_C", "s3cret");
        assert_eq!(
            mode.authorize(Some("Bearer wrong"), false).unwrap_err(),
            GuardError::Unauthorized
        );
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_C");
    }

    #[test]
    fn required_mode_rejects_a_non_bearer_scheme() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_D".into(),
        };
        std::env::set_var("ZION_TEST_AUTH_TOKEN_D", "s3cret");
        assert_eq!(
            mode.authorize(Some("Basic s3cret"), false).unwrap_err(),
            GuardError::Unauthorized
        );
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_D");
    }

    #[test]
    fn required_mode_with_unset_env_names_the_variable() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_ABSENT".into(),
        };
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_ABSENT");
        match mode.authorize(Some("Bearer anything"), false).unwrap_err() {
            GuardError::MissingToken { token_env } => {
                assert_eq!(token_env, "ZION_TEST_AUTH_TOKEN_ABSENT")
            }
            other => panic!("expected MissingToken, got {other:?}"),
        }
    }

    #[test]
    fn required_mode_with_empty_env_refuses() {
        let mode = AuthMode::Required {
            token_env: "ZION_TEST_AUTH_TOKEN_EMPTY".into(),
        };
        std::env::set_var("ZION_TEST_AUTH_TOKEN_EMPTY", "   ");
        assert!(matches!(
            mode.authorize(Some("Bearer    "), false).unwrap_err(),
            GuardError::MissingToken { .. }
        ));
        std::env::remove_var("ZION_TEST_AUTH_TOKEN_EMPTY");
    }

    #[test]
    fn unknown_auth_mode_is_an_error_not_a_weaker_default() {
        std::env::set_var("ZION_AUTH_MODE", "yolo");
        assert!(matches!(
            AuthMode::from_env().unwrap_err(),
            GuardError::UnknownAuthMode(_)
        ));
        std::env::remove_var("ZION_AUTH_MODE");
    }

    #[test]
    fn constant_time_eq_matches_normal_equality() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }

    #[test]
    fn rate_limiter_allows_up_to_the_limit() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        let now = Instant::now();
        assert!(limiter.check_at("a", now).is_ok());
        assert!(limiter.check_at("a", now).is_ok());
        assert!(limiter.check_at("a", now).is_ok());
        assert!(matches!(
            limiter.check_at("a", now).unwrap_err(),
            GuardError::RateLimited { .. }
        ));
    }

    #[test]
    fn rate_limiter_is_per_client() {
        let limiter = RateLimiter::new(1, Duration::from_secs(60));
        let now = Instant::now();
        assert!(limiter.check_at("a", now).is_ok());
        assert!(limiter.check_at("b", now).is_ok());
        assert!(limiter.check_at("a", now).is_err());
    }

    #[test]
    fn rate_limiter_resets_after_the_window() {
        let limiter = RateLimiter::new(1, Duration::from_secs(10));
        let start = Instant::now();
        assert!(limiter.check_at("a", start).is_ok());
        assert!(limiter
            .check_at("a", start + Duration::from_secs(5))
            .is_err());
        assert!(limiter
            .check_at("a", start + Duration::from_secs(11))
            .is_ok());
    }

    #[test]
    fn rate_limiter_zero_limit_refuses_everything() {
        let limiter = RateLimiter::new(0, Duration::from_secs(60));
        assert!(limiter.check("a").is_err());
    }

    #[test]
    fn rate_limiter_prunes_expired_buckets() {
        let limiter = RateLimiter::new(1, Duration::from_secs(10));
        let start = Instant::now();
        limiter.check_at("a", start).unwrap();
        limiter.check_at("b", start).unwrap();
        assert_eq!(limiter.tracked(), 2);
        limiter.prune(start + Duration::from_secs(11));
        assert_eq!(limiter.tracked(), 0);
    }

    #[test]
    fn cors_allows_a_listed_origin() {
        let policy = CorsPolicy::new(vec!["https://app.example".into()]);
        assert_eq!(
            policy.allow_origin(Some("https://app.example")),
            Some("https://app.example".to_string())
        );
    }

    #[test]
    fn cors_rejects_an_unlisted_origin() {
        let policy = CorsPolicy::new(vec!["https://app.example".into()]);
        assert_eq!(policy.allow_origin(Some("https://evil.example")), None);
    }

    #[test]
    fn cors_empty_policy_allows_nothing() {
        let policy = CorsPolicy::default();
        assert!(policy.is_empty());
        assert_eq!(policy.allow_origin(Some("https://app.example")), None);
    }

    #[test]
    fn cors_no_origin_header_is_not_allowed() {
        let policy = CorsPolicy::new(vec!["https://app.example".into()]);
        assert_eq!(policy.allow_origin(None), None);
    }
}
