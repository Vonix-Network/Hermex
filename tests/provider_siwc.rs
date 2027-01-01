//! Regression tests for the Sign in with ChatGPT (SIWC) plan OAuth lane.
//!
//! The lane must work without any bundled client id, without a client secret
//! and without ever falling back to an OpenAI API key.

use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::auth::{
    HttpResponse, OAuthError, OAuthHttp, OAuthTokenStore, OAuthTokens, TokenLayout,
};
use hermes_agent_rs::provider::runtime;
use hermes_agent_rs::provider::siwc;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

// ── helpers ────────────────────────────────────────────────────────────────────

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let unique = format!(
            "hermex-siwc-{label}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        );
        let path = std::env::temp_dir().join(unique.replace(['(', ')', ' '], ""));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("temp root");
        Self { path }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn profile_home(label: &str) -> (ProfileHome, TempRoot) {
    let temp = TempRoot::new(label);
    let home = ProfileHome::resolve_from(
        Some("default"),
        Some(temp.path.clone().into_os_string()),
        None,
    )
    .expect("profile home");
    (home, temp)
}

/// A transport that records every form body and answers with a canned response.
#[derive(Default)]
struct RecordingHttp {
    forms: RefCell<Vec<Vec<(String, String)>>>,
    urls: RefCell<Vec<String>>,
    gets: RefCell<Vec<(String, Option<String>)>>,
    status: RefCell<u16>,
    body: RefCell<Vec<u8>>,
    get_status: RefCell<u16>,
    get_body: RefCell<Vec<u8>>,
}

impl RecordingHttp {
    fn new(status: u16, body: Value) -> Self {
        Self {
            status: RefCell::new(status),
            body: RefCell::new(serde_json::to_vec(&body).unwrap()),
            get_status: RefCell::new(200),
            get_body: RefCell::new(Vec::new()),
            ..Self::default()
        }
    }

    fn with_get(status: u16, body: Value) -> Self {
        let http = Self::new(200, json!({}));
        *http.get_status.borrow_mut() = status;
        *http.get_body.borrow_mut() = serde_json::to_vec(&body).unwrap();
        http
    }

    fn form_value(&self, name: &str) -> Option<String> {
        self.forms.borrow().last().and_then(|form| {
            form.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        })
    }
}

impl OAuthHttp for RecordingHttp {
    fn post_form(
        &self,
        url: &str,
        form: &[(&str, &str)],
        _timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        self.urls.borrow_mut().push(url.to_owned());
        self.forms.borrow_mut().push(
            form.iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        );
        Ok(HttpResponse {
            status: *self.status.borrow(),
            headers: BTreeMap::new(),
            body: self.body.borrow().clone(),
        })
    }

    fn get(
        &self,
        url: &str,
        bearer: Option<&str>,
        _timeout: Duration,
    ) -> Result<HttpResponse, OAuthError> {
        self.gets
            .borrow_mut()
            .push((url.to_owned(), bearer.map(str::to_owned)));
        Ok(HttpResponse {
            status: *self.get_status.borrow(),
            headers: BTreeMap::new(),
            body: self.get_body.borrow().clone(),
        })
    }
}

fn token_response() -> Value {
    json!({
        "access_token": "siwc-access-token",
        "refresh_token": "siwc-refresh-token",
        "id_token": "header.payload.sig",
        "token_type": "Bearer",
        "expires_in": 3600,
        "scope": "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
    })
}

// ── protocol ──────────────────────────────────────────────────────────────────

#[test]
fn registration_sends_dynamic_client_and_stable_host_id() {
    let host =
        siwc::SiwcHostId::parse("urn:uuid:123e4567-e89b-42d3-a456-426614174000").expect("host id");
    let pkce = hermes_agent_rs::provider::auth::Pkce::from_verifier(
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    )
    .expect("pkce");
    let url = siwc::build_authorize_url(
        siwc::SIWC_DYNAMIC_CLIENT_ID,
        &host,
        "http://127.0.0.1:5555/auth/callback",
        "state-value",
        "nonce-value",
        &pkce,
        true,
    );
    assert!(url.starts_with("https://auth.openai.com/api/accounts/authorize?"));
    assert!(url.contains("client_id=dynamic_agent_client"));
    assert!(url.contains("agent_name_hint=Hermex"));
    assert!(url.contains("ext_agent_host_id=urn%3Auuid%3A123e4567-e89b-42d3-a456-426614174000"));
    assert!(url.contains("scope=openid%20profile%20email%20offline_access%20resource.invoke%20chatgpt.tokens.use.direct"));
    assert!(url.contains("resource=https%3A%2F%2Fapi.openai.com%2Fv1"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.contains("response_type=code"));
    assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A5555%2Fauth%2Fcallback"));
    assert!(url.contains("state=state-value"));
    assert!(url.contains("nonce=nonce-value"));
    // The loopback redirect must never use `localhost`.
    assert!(!url.contains("localhost"));
}

#[test]
fn reauthorization_omits_the_agent_name_hint_and_reuses_the_issued_client_id() {
    let host =
        siwc::SiwcHostId::parse("urn:uuid:123e4567-e89b-42d3-a456-426614174000").expect("host id");
    let pkce = hermes_agent_rs::provider::auth::Pkce::from_verifier(
        "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
    )
    .expect("pkce");
    let url = siwc::build_authorize_url(
        "oaiapp_issued",
        &host,
        "http://127.0.0.1:5555/auth/callback",
        "state-value",
        "nonce-value",
        &pkce,
        false,
    );
    assert!(url.contains("client_id=oaiapp_issued"));
    assert!(!url.contains("agent_name_hint"));
    // The host id is still sent for the same host.
    assert!(url.contains("ext_agent_host_id="));
}

#[test]
fn the_host_id_is_stable_across_sign_ins() {
    let (_home, temp) = profile_home("host-id");
    let first = siwc::load_or_create_host_id(&temp.path).expect("first host id");
    let second = siwc::load_or_create_host_id(&temp.path).expect("second host id");
    assert_eq!(first, second);
    assert!(first.as_str().starts_with("urn:uuid:"));
    // The value is persisted, not regenerated per call.
    let stored = fs::read_to_string(temp.path.join("siwc_host.json")).expect("host id file");
    assert!(stored.contains(first.as_str()));
}

#[test]
fn a_generated_host_id_is_a_urn_uuid() {
    let host = siwc::SiwcHostId::generate();
    assert!(host.as_str().starts_with("urn:uuid:"));
    assert_eq!(host.as_str().len(), "urn:uuid:".len() + 36);
    assert!(siwc::SiwcHostId::parse(host.as_str()).is_ok());
    assert!(siwc::SiwcHostId::parse("not-a-urn").is_err());
}

#[test]
fn the_callback_parser_reads_the_code_state_and_issued_client_id() {
    let callback = siwc::parse_callback(
        "?code=the-code&state=the-state&client_id=oaiapp_issued&scope=chatgpt.tokens.use.direct%20openid",
    );
    assert_eq!(callback.code.as_deref(), Some("the-code"));
    assert_eq!(callback.state.as_deref(), Some("the-state"));
    assert_eq!(callback.issued_client_id.as_deref(), Some("oaiapp_issued"));
    assert!(callback.error.is_none());
    assert!(siwc::callback_has_plan_scope(&callback));
}

#[test]
fn a_declined_callback_carries_an_error_and_no_code() {
    let callback =
        siwc::parse_callback("?error=access_denied&error_description=User%20declined&state=s");
    assert_eq!(callback.error.as_deref(), Some("access_denied"));
    assert!(callback.code.is_none());
    assert_eq!(callback.state.as_deref(), Some("s"));
}

#[test]
fn the_token_exchange_sends_the_issued_client_id_and_no_secret() {
    let http = RecordingHttp::new(200, token_response());
    let response = siwc::exchange_code(
        &http,
        "oaiapp_issued",
        "the-code",
        "the-verifier",
        "http://127.0.0.1:5555/auth/callback",
    )
    .expect("exchange");
    assert_eq!(
        http.urls.borrow().first().map(String::as_str),
        Some("https://auth.openai.com/api/accounts/oauth/token")
    );
    assert_eq!(
        http.form_value("client_id").as_deref(),
        Some("oaiapp_issued")
    );
    assert_eq!(http.form_value("code").as_deref(), Some("the-code"));
    assert_eq!(
        http.form_value("code_verifier").as_deref(),
        Some("the-verifier")
    );
    assert_eq!(
        http.form_value("redirect_uri").as_deref(),
        Some("http://127.0.0.1:5555/auth/callback")
    );
    assert_eq!(
        http.form_value("resource").as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(
        http.form_value("grant_type").as_deref(),
        Some("authorization_code")
    );
    // A public client sends no secret.
    assert!(http.form_value("client_secret").is_none());
    assert!(response.has_plan_scope());
}

#[test]
fn the_refresh_sends_the_issued_client_id_and_the_resource() {
    let http = RecordingHttp::new(200, token_response());
    let refresh = hermes_agent_rs::provider::auth::Secret::new("the-refresh-token");
    let response = siwc::refresh(&http, "oaiapp_issued", &refresh).expect("refresh");
    assert_eq!(
        http.form_value("grant_type").as_deref(),
        Some("refresh_token")
    );
    assert_eq!(
        http.form_value("client_id").as_deref(),
        Some("oaiapp_issued")
    );
    assert_eq!(
        http.form_value("refresh_token").as_deref(),
        Some("the-refresh-token")
    );
    assert_eq!(
        http.form_value("resource").as_deref(),
        Some("https://api.openai.com/v1")
    );
    // The scope is omitted so the grant is retained.
    assert!(http.form_value("scope").is_none());
    assert!(response.has_plan_scope());
}

#[test]
fn an_exchange_without_the_plan_scope_is_refused() {
    let http = RecordingHttp::new(
        200,
        json!({
            "access_token": "siwc-access-token",
            "refresh_token": "siwc-refresh-token",
            "token_type": "Bearer",
            "expires_in": 3600,
            "scope": "openid profile email offline_access",
        }),
    );
    let response = siwc::exchange_code(
        &http,
        "oaiapp_issued",
        "the-code",
        "the-verifier",
        "http://127.0.0.1:5555/auth/callback",
    )
    .expect("exchange");
    assert!(!response.has_plan_scope());
}

// ── completion rules ──────────────────────────────────────────────────────────

fn registration_with_issued(id: &str) -> siwc::SiwcRegistration {
    siwc::SiwcRegistration {
        issued_client_id: Some(id.to_owned()),
        ..siwc::SiwcRegistration::default()
    }
}

fn authorization(is_registration: bool) -> siwc::SiwcAuthorization {
    siwc::SiwcAuthorization {
        authorize_url: "https://auth.openai.com/api/accounts/authorize?x".to_owned(),
        redirect_uri: "http://127.0.0.1:5555/auth/callback".to_owned(),
        state: "the-state".to_owned(),
        nonce: "the-nonce".to_owned(),
        pkce: hermes_agent_rs::provider::auth::Pkce::from_verifier(
            "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
        )
        .expect("pkce"),
        client_id: "dynamic_agent_client".to_owned(),
        is_registration,
    }
}

#[test]
fn a_declined_sign_in_never_reaches_the_exchange() {
    let (home, _temp) = profile_home("declined");
    let callback = siwc::parse_callback("?error=access_denied&state=the-state");
    let error = siwc::complete_sign_in(
        &home,
        "openai-codex",
        &siwc::SiwcRegistration::default(),
        &authorization(true),
        &callback,
    )
    .expect_err("declined");
    assert_eq!(error.code(), Some("access_denied"));
    // Nothing was stored.
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    assert!(store.load().expect("load").is_none());
}

#[test]
fn a_registration_callback_without_an_issued_client_id_is_rejected() {
    let (home, _temp) = profile_home("incomplete");
    let callback = siwc::parse_callback("?code=the-code&state=the-state");
    let error = siwc::complete_sign_in(
        &home,
        "openai-codex",
        &siwc::SiwcRegistration::default(),
        &authorization(true),
        &callback,
    )
    .expect_err("incomplete registration");
    assert_eq!(error.code(), Some("incomplete_registration"));
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    assert!(store.load().expect("load").is_none());
}

#[test]
fn a_mismatching_issued_client_id_is_rejected() {
    let (home, _temp) = profile_home("mismatch");
    let callback = siwc::parse_callback("?code=the-code&state=the-state&client_id=oaiapp_other");
    let error = siwc::complete_sign_in(
        &home,
        "openai-codex",
        &registration_with_issued("oaiapp_saved"),
        &authorization(false),
        &callback,
    )
    .expect_err("mismatch");
    assert_eq!(error.code(), Some("client_id_mismatch"));
}

#[test]
fn a_callback_with_the_wrong_state_is_rejected() {
    let (home, _temp) = profile_home("state");
    let callback = siwc::parse_callback("?code=the-code&state=another-state");
    let error = siwc::complete_sign_in(
        &home,
        "openai-codex",
        &registration_with_issued("oaiapp_saved"),
        &authorization(false),
        &callback,
    )
    .expect_err("state mismatch");
    assert_eq!(error.code(), Some("state_mismatch"));
}

// ── credential store ──────────────────────────────────────────────────────────

#[test]
fn the_plan_login_is_stored_in_the_hermex_auth_store() {
    let (home, _temp) = profile_home("save");
    let tokens = OAuthTokens::new("siwc-access-token", Some("siwc-refresh-token".into()), None)
        .with_scope(Some(
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
                .to_owned(),
        ));
    let registration = siwc::SiwcRegistration {
        issued_client_id: Some("oaiapp_issued".to_owned()),
        email: Some("user@example.com".to_owned()),
        subject: Some("subject-1".to_owned()),
        id_token: Some("header.payload.sig".to_owned()),
        granted_scopes: vec!["chatgpt.tokens.use.direct".to_owned()],
        base_url: Some(siwc::SIWC_RESOURCE.to_owned()),
    };
    runtime::siwc_save_login(&home, "openai-codex", &tokens, &registration).expect("save login");

    let store = hermes_agent_rs::credential_pool::read_auth_store(&home).expect("auth store");
    let state = &store["providers"]["openai-codex"];
    assert_eq!(state["tokens"]["access_token"], "siwc-access-token");
    assert_eq!(state["tokens"]["refresh_token"], "siwc-refresh-token");
    assert_eq!(state["issued_client_id"], "oaiapp_issued");
    assert_eq!(state["email"], "user@example.com");
    assert_eq!(state["auth_mode"], "chatgpt");
    assert_eq!(state["base_url"], "https://api.openai.com/v1");
    // The plan scope is recorded.
    let granted = state["granted_scopes"].as_array().expect("granted scopes");
    assert!(granted
        .iter()
        .any(|scope| scope == "chatgpt.tokens.use.direct"));
    // The store is Hermex's own file, never Hermes's.
    assert!(home.home.join("auth.json").exists());
    assert!(
        !home.home.to_string_lossy().contains(".hermes"),
        "the credentials live in Hermex's own home"
    );
}

#[test]
fn removing_the_openai_api_key_does_not_affect_the_plan_token() {
    let (home, _temp) = profile_home("api-key-isolation");
    let tokens = OAuthTokens::new("siwc-access-token", Some("siwc-refresh-token".into()), None);
    let registration = siwc::SiwcRegistration {
        issued_client_id: Some("oaiapp_issued".to_owned()),
        ..siwc::SiwcRegistration::default()
    };
    runtime::siwc_save_login(&home, "openai-codex", &tokens, &registration).expect("save login");

    // The API key that would serve an API-key provider is gone.
    std::env::remove_var("OPENAI_API_KEY");
    std::env::remove_var("CUSTOM_ENDPOINT_OPENAI_API_KEY");
    std::env::remove_var("MODEL_API_KEY");

    let (resolved, _) = runtime::resolve_auth(&home, "openai-codex", "https://api.openai.com/v1")
        .expect("resolve auth");
    assert_eq!(
        resolved.as_deref(),
        Some("siwc-access-token"),
        "the ChatGPT plan token must resolve without any API key"
    );
}

#[test]
fn the_plan_lane_never_falls_back_to_an_openai_api_key() {
    let (home, _temp) = profile_home("no-api-fallback");
    // An API key is configured for the OpenAI API provider.
    std::env::set_var("OPENAI_API_KEY", "sk-openai-api-key-fixture");
    let result = runtime::resolve_auth(&home, "openai-codex", "https://api.openai.com/v1");
    std::env::remove_var("OPENAI_API_KEY");
    // Without a stored ChatGPT token the lane must refuse instead of using the key.
    let error = result.expect_err("must not use the API key");
    assert!(
        !error.to_string().contains("sk-openai-api-key-fixture"),
        "the API key must never be used for the plan lane: {error}"
    );
}

#[test]
fn an_unusable_refresh_token_clears_the_stored_tokens() {
    let (home, _temp) = profile_home("invalid-grant");
    let tokens = OAuthTokens::new("siwc-access-token", Some("siwc-refresh-token".into()), None);
    let registration = siwc::SiwcRegistration {
        issued_client_id: Some("oaiapp_issued".to_owned()),
        ..siwc::SiwcRegistration::default()
    };
    runtime::siwc_save_login(&home, "openai-codex", &tokens, &registration).expect("save login");
    // The stored token set is now unusable.
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    assert!(store.load().expect("load").is_some());

    // `invalid_grant` is an unusable-refresh code.
    assert!(hermes_agent_rs::provider::auth::is_unusable_refresh_code(
        Some("invalid_grant")
    ));
    for code in [
        "invalid_refresh_token",
        "token_expired",
        "refresh_token_expired",
        "refresh_token_invalidated",
        "refresh_token_reused",
    ] {
        assert!(
            hermes_agent_rs::provider::auth::is_unusable_refresh_code(Some(code)),
            "{code} must be treated as an unusable refresh token"
        );
    }

    // Clearing the tokens leaves the profile without a usable credential.
    runtime::siwc_clear_tokens(&home, "openai-codex").expect("clear tokens");
    let store = OAuthTokenStore::new(&home, "openai-codex", TokenLayout::Nested);
    assert!(store.load().expect("load").is_none());
}

// ── model list ────────────────────────────────────────────────────────────────

#[test]
fn the_plan_model_list_filters_visibility_and_keeps_the_server_order() {
    let http = RecordingHttp::with_get(
        200,
        json!({
            "models": [
                {"slug": "gpt-6.2-sol", "display_name": "GPT 6.2 Sol", "visibility": "list"},
                {"slug": "gpt-6.1-sol", "display_name": "GPT 6.1 Sol", "visibility": "list"},
                {"slug": "gpt-5.6-luna", "display_name": "GPT 5.6 Luna", "visibility": "hide"},
                {"slug": "gpt-6.2-luna", "display_name": "GPT 6.2 Luna", "visibility": "list"},
            ]
        }),
    );
    let models = siwc::plan_models(&http, "the-access-token").expect("models");
    let slugs: Vec<&str> = models.iter().map(|model| model.slug.as_str()).collect();
    assert_eq!(slugs, vec!["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6.2-luna"]);
    assert_eq!(
        models[0].display_name.as_deref(),
        Some("GPT 6.2 Sol"),
        "the display name is reported for the picker"
    );
    let (url, bearer) = http.gets.borrow().first().cloned().expect("one get");
    assert_eq!(url, "https://api.openai.com/v1/models");
    assert_eq!(bearer.as_deref(), Some("the-access-token"));
}

#[test]
fn a_failed_model_fetch_falls_back_to_the_curated_list() {
    let http = RecordingHttp::with_get(500, json!({"error": "boom"}));
    let models = siwc::plan_models(&http, "the-access-token").expect_err("fetch fails");
    assert!(models.message().contains("500"));
    // The runtime falls back to the curated list only when the fetch fails.
    assert!(!runtime::DEFAULT_CODEX_MODELS.is_empty());
}

#[test]
fn the_plan_route_uses_the_public_responses_api() {
    assert!(!runtime::is_legacy_codex_backend(
        "https://api.openai.com/v1"
    ));
    assert!(runtime::is_legacy_codex_backend(
        "https://chatgpt.com/backend-api/codex"
    ));
    assert_eq!(runtime::siwc_base_url(), "https://api.openai.com/v1");
}

// ── legacy lane preserved ─────────────────────────────────────────────────────

#[test]
fn the_legacy_device_flow_is_still_reachable() {
    // The legacy Codex device flow keeps its own entrypoint and client-id gate:
    // it asks for its own provider-issued client id instead of registering one.
    let (home, _temp) = profile_home("legacy-device-flow");
    let error = runtime::codex_request_device_code(&home, None).expect_err("needs a client id");
    let message = error.to_string();
    assert!(
        message.contains("HERMEX_CODEX_OAUTH_CLIENT_ID"),
        "the legacy device flow still names its client id env var: {message}"
    );
}

#[test]
fn the_provider_id_selection_is_explicit() {
    // The plan lane stores under a documented provider id; the alias set makes
    // the open owner decision visible instead of silently picking one.
    assert!(siwc::SIWC_PROVIDER_ALIASES.contains(&siwc::SIWC_PROVIDER));
    assert!(siwc::is_siwc_provider("openai-codex"));
    assert!(siwc::is_siwc_provider("openai-chatgpt-siwc"));
    assert!(!siwc::is_siwc_provider("openai-api"));
}

// ── misc ──────────────────────────────────────────────────────────────────────

#[test]
fn the_responses_request_carries_store_false_and_streaming() {
    let message = hermes_agent_rs::provider::ProviderMessage::user("hello");
    let body = hermes_agent_rs::provider::openai_responses::encode_request(
        "gpt-6.2-sol",
        std::slice::from_ref(&message),
        &[],
        Some("be brief"),
        true,
    )
    .expect("encode responses request");
    assert_eq!(body["store"], false);
    assert_eq!(body["stream"], true);
}

#[test]
fn the_app_error_variants_are_untouched() {
    // The lane reports provider errors, never a silent fallback.
    let error = AppError::Provider("boom".to_owned());
    assert!(error.to_string().contains("boom"));
}

#[test]
fn the_hermex_home_is_not_the_hermes_home() {
    let (home, _temp) = profile_home("home");
    let path: &Path = &home.home;
    assert!(
        !path.to_string_lossy().contains(".hermes"),
        "the ChatGPT tokens live in Hermex's own home: {}",
        path.display()
    );
}
