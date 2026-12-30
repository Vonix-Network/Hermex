//! MiniMax OAuth user-code flow regression tests (own-client-ID policy + PKCE/CSRF).

use hermes_agent_rs::provider::auth::{HttpResponse, MapEnvironment, OAuthError, OAuthHttp, Pkce};
use hermes_agent_rs::provider::minimax::{
    poll_token, refresh_tokens, request_user_code, MiniMaxOAuthConfig,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

fn now_epoch() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_secs() as i64
}

struct FakeMiniMax {
    forms: Mutex<Vec<(String, BTreeMap<String, String>)>>,
    state: String,
}

impl FakeMiniMax {
    fn new(state: &str) -> Self {
        Self {
            forms: Mutex::new(Vec::new()),
            state: state.to_owned(),
        }
    }

    fn form(&self, path: &str) -> BTreeMap<String, String> {
        self.forms
            .lock()
            .expect("forms")
            .iter()
            .find(|(seen, _)| seen == path)
            .map(|(_, form)| form.clone())
            .unwrap_or_default()
    }
}

impl OAuthHttp for FakeMiniMax {
    fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        let path = url
            .strip_prefix("http://127.0.0.1:31999")
            .unwrap_or(url)
            .to_owned();
        let values: BTreeMap<String, String> = form
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect();
        self.forms
            .lock()
            .expect("forms")
            .push((path.clone(), values.clone()));
        let body = match path.as_str() {
            "/oauth/code" => json!({
                "user_code": "MINIMAX-CODE",
                "verification_uri": "https://platform.minimax.io/device",
                "expired_in": 600,
                "interval": 2000,
                "state": self.state,
            }),
            "/oauth/token"
                if values.get("grant_type").map(String::as_str) == Some("refresh_token") =>
            {
                json!({
                    "status": "success",
                    "access_token": "minimax-refreshed-access",
                    "refresh_token": "minimax-refreshed-refresh",
                    "expired_in": 3600,
                    "token_type": "Bearer",
                })
            }
            "/oauth/token" => json!({
                "status": "success",
                "access_token": "minimax-access",
                "refresh_token": "minimax-refresh",
                "expired_in": 3600,
                "token_type": "Bearer",
            }),
            _ => json!({"error": "not_found"}),
        };
        Ok(HttpResponse {
            status: if path.starts_with("/oauth/") {
                200
            } else {
                404
            },
            headers: BTreeMap::new(),
            body: body.to_string().into_bytes(),
        })
    }
}

fn config() -> MiniMaxOAuthConfig {
    MiniMaxOAuthConfig {
        portal_base_url: "http://127.0.0.1:31999".to_owned(),
        inference_base_url: "http://127.0.0.1:31999/anthropic".to_owned(),
        client_id: "own-minimax-client".to_owned(),
        scope: "group_id profile model.completion".to_owned(),
        request_timeout: Duration::from_secs(5),
    }
}

#[test]
fn minimax_requires_own_client_id_and_uses_it_for_code_and_token_requests() {
    let missing = MiniMaxOAuthConfig::from_env(None, &MapEnvironment::new())
        .expect_err("missing MiniMax client ID must fail closed");
    assert!(missing.message().contains("HERMEX_MINIMAX_OAUTH_CLIENT_ID"));

    let env = MapEnvironment::new()
        .with("HERMEX_MINIMAX_OAUTH_CLIENT_ID", "env-minimax-client")
        .with("HERMEX_MINIMAX_OAUTH_PORTAL_URL", "http://127.0.0.1:31999/")
        .with(
            "HERMEX_MINIMAX_OAUTH_INFERENCE_URL",
            "http://127.0.0.1:31999/anthropic/",
        );
    let config = MiniMaxOAuthConfig::from_env(None, &env).expect("env client ID");
    assert_eq!(config.client_id, "env-minimax-client");
    assert_eq!(config.portal_base_url, "http://127.0.0.1:31999");
    assert_eq!(
        config.inference_base_url,
        "http://127.0.0.1:31999/anthropic"
    );

    let http = FakeMiniMax::new("state-fixture");
    let pkce = Pkce::generate();
    let authorization =
        request_user_code(&http, &config, &pkce, "state-fixture").expect("authorization response");
    assert_eq!(authorization.user_code, "MINIMAX-CODE");
    assert_eq!(
        authorization.verification_uri,
        "https://platform.minimax.io/device"
    );
    assert_eq!(authorization.interval_ms, 2000);

    let code_form = http.form("/oauth/code");
    assert_eq!(
        code_form.get("client_id").map(String::as_str),
        Some("env-minimax-client")
    );
    assert_eq!(
        code_form.get("code_challenge").map(String::as_str),
        Some(pkce.challenge().as_str())
    );
    assert_eq!(
        code_form.get("code_challenge_method").map(String::as_str),
        Some("S256")
    );
    assert_eq!(
        code_form.get("state").map(String::as_str),
        Some("state-fixture")
    );
    assert_eq!(
        code_form.get("scope").map(String::as_str),
        Some("group_id profile model.completion")
    );

    let tokens = poll_token(
        &http,
        &config,
        &authorization.user_code,
        pkce.verifier(),
        authorization.expired_in,
        authorization.interval_ms,
    )
    .expect("approved token");
    assert_eq!(tokens.access_token().expose(), "minimax-access");
    assert_eq!(
        tokens.refresh_token().map(|token| token.expose()),
        Some("minimax-refresh")
    );
    assert!(tokens
        .expires_at_epoch()
        .is_some_and(|expiry| expiry > now_epoch()));
    assert_eq!(tokens.scope(), Some("group_id profile model.completion"));
    let token_form = http.form("/oauth/token");
    assert_eq!(
        token_form.get("grant_type").map(String::as_str),
        Some("urn:ietf:params:oauth:grant-type:user_code")
    );
    assert_eq!(
        token_form.get("user_code").map(String::as_str),
        Some("MINIMAX-CODE")
    );
    assert_eq!(
        token_form.get("code_verifier").map(String::as_str),
        Some(pkce.verifier())
    );
    assert_eq!(
        token_form.get("client_id").map(String::as_str),
        Some("env-minimax-client")
    );

    let refreshed = refresh_tokens(&http, &config, "minimax-refresh").expect("refresh token");
    assert_eq!(
        refreshed.access_token().expose(),
        "minimax-refreshed-access"
    );
    assert_eq!(
        refreshed.refresh_token().map(|token| token.expose()),
        Some("minimax-refreshed-refresh")
    );
    assert!(!format!("{tokens:?}").contains("minimax-access"));
    assert!(!format!("{tokens:?}").contains("minimax-refresh"));
}

#[test]
fn minimax_rejects_csrf_state_mismatch() {
    let http = FakeMiniMax::new("expected-state");
    let pkce = Pkce::generate();
    let error = request_user_code(&http, &config(), &pkce, "different-state")
        .expect_err("state mismatch must be refused");
    assert_eq!(error.code(), Some("state_mismatch"));
}
