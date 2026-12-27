//! Hosted-provider runtime resolution (catalog routes, Codex login/import, Responses contract).

use base64::Engine as _;
use hermes_agent_rs::credential_pool;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::{self, runtime};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-hosted-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve profile home");
    home.ensure().expect("ensure profile home");
    (root, home)
}

fn jwt_with_exp(exp: i64) -> String {
    let header =
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(br#"{"alg":"none","typ":"JWT"}"#);
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({
            "exp": exp,
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-test"}
        }))
        .unwrap(),
    );
    format!("{header}.{claims}.sig")
}

#[test]
fn catalog_providers_resolve_through_the_runtime_route() {
    let config: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: openrouter\n  default: ''\n").unwrap();
    let route = provider::route(&config, None, None).expect("openrouter route");
    assert_eq!(route.provider, "openrouter");
    assert_eq!(route.model, "z-ai/glm-5.3");

    let codex: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: openai-codex\n  default: gpt-6-luna\n").unwrap();
    let route = provider::route(&codex, None, None).expect("codex route");
    assert_eq!(route.provider, "openai-codex");
    assert_eq!(
        runtime::default_base_url("openai-codex").as_deref(),
        Some("https://chatgpt.com/backend-api/codex")
    );

    let deepseek = provider::route_with_base_url(&config, Some("deepseek"), None, None)
        .expect("deepseek override");
    assert_eq!(deepseek.provider, "deepseek");
    assert_eq!(deepseek.model, "deepseek-flash");
    assert_eq!(
        runtime::default_base_url("deepseek").as_deref(),
        Some("https://api.deepseek.com/v1")
    );

    let unknown = provider::route_with_base_url(&config, Some("nope-nope"), None, None);
    assert!(unknown
        .unwrap_err()
        .to_string()
        .contains("unsupported provider"));
}

#[test]
fn runtime_route_validation_requires_https_for_remote_hosts() {
    let remote_http = provider::ProviderRoute {
        provider: "deepseek".into(),
        model: "deepseek-flash".into(),
        base_url: Some("http://api.deepseek.com/v1".into()),
    };
    assert!(runtime::validate_route(&remote_http).is_err());
    let remote_https = provider::ProviderRoute {
        provider: "deepseek".into(),
        model: "deepseek-flash".into(),
        base_url: Some("https://api.deepseek.com/v1".into()),
    };
    assert!(runtime::validate_route(&remote_https).is_ok());
}

#[test]
fn responses_requests_carry_store_false_for_codex_backend() {
    let message = provider::ProviderMessage::user("hello");
    let body = provider::openai_responses::encode_request(
        "gpt-6-luna",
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
fn codex_cli_token_import_requires_a_non_expired_access_token() {
    let (root, _home) = temp_home("codex-import");
    let codex_home = root.join("codex-home");
    fs::create_dir_all(&codex_home).unwrap();
    let auth_path = codex_home.join("auth.json");
    let now = chrono::Utc::now().timestamp();
    fs::write(
        &auth_path,
        serde_json::to_string(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": jwt_with_exp(now + 3600),
                "refresh_token": "refresh-ok"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    let previous = std::env::var_os("CODEX_HOME");
    std::env::set_var("CODEX_HOME", &codex_home);
    let imported = runtime::codex_import_cli_tokens();
    assert_eq!(
        imported.map(|(_, refresh)| refresh).as_deref(),
        Some("refresh-ok")
    );
    fs::write(
        &auth_path,
        serde_json::to_string(&json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "access_token": jwt_with_exp(now - 60),
                "refresh_token": "refresh-expired"
            }
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(runtime::codex_import_cli_tokens().is_none());
    match previous {
        Some(value) => std::env::set_var("CODEX_HOME", value),
        None => std::env::remove_var("CODEX_HOME"),
    }
    let _ = fs::remove_dir_all(root);
}

#[test]
fn codex_save_login_writes_nested_tokens_activates_provider_and_seeds_pool() {
    let (root, home) = temp_home("codex-save");
    let access = jwt_with_exp(chrono::Utc::now().timestamp() + 3600);
    runtime::codex_save_login(&home, &access, "refresh-token").expect("save codex login");
    let store = credential_pool::read_auth_store(&home).expect("read auth store");
    assert_eq!(store["active_provider"], "openai-codex");
    assert_eq!(store["providers"]["openai-codex"]["auth_mode"], "chatgpt");
    assert_eq!(
        store["providers"]["openai-codex"]["tokens"]["access_token"],
        access
    );
    assert_eq!(
        store["providers"]["openai-codex"]["tokens"]["refresh_token"],
        "refresh-token"
    );
    let config = hermes_agent_rs::config::load(&home, false).expect("load config");
    assert_eq!(
        hermes_agent_rs::config::get(&config, "model.provider").and_then(serde_yaml::Value::as_str),
        Some("openai-codex")
    );
    let pool = credential_pool::load_pool(&home, "openai-codex").expect("load pool");
    assert_eq!(pool.entries().len(), 1);
    assert_eq!(pool.entries()[0].auth_type, "oauth");
    let _ = fs::remove_dir_all(root);
}
