//! Local Nous Portal support is removed; Hermex Router is a "Coming soon" placeholder and
//! legacy `provider: nous` configs degrade cleanly to remote-Hermes guidance.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::{catalog, runtime};
use hermes_agent_rs::web_server::{WebServer, WebServerConfig};
use serde_json::Value;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_home(label: &str) -> (ProfileHome, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!(
        "hermes-nous-removed-{}-{}-{}",
        std::process::id(),
        label,
        TEMP_COUNTER.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("temp home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("private temp home");
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    home.ensure().expect("profile home");
    (home, root)
}

async fn api_for(home: &ProfileHome) -> hermes_agent_rs::web_server::DesktopApi {
    let mut config = WebServerConfig::new(home.clone());
    config.read_timeout = Duration::from_secs(5);
    config.turn_timeout = Duration::from_secs(20);
    let runtime = WebServer::new(config).bind().await.unwrap();
    runtime.desktop_api()
}

#[test]
fn local_provider_catalog_and_runtime_have_no_nous() {
    assert!(catalog::find("nous").is_none());
    assert!(catalog::find("nous-portal").is_none());
    assert!(catalog::entries().iter().all(|entry| entry.slug != "nous"));
    assert!(!runtime::supports("nous"));
    assert!(!runtime::supports("nous-portal"));
    assert!(runtime::default_base_url("nous").is_none());
    let message = runtime::removed_provider_message("nous").expect("legacy message");
    assert!(message.contains("remote Hermes instance"), "{message}");
    assert!(message.contains("Hermex Router"), "{message}");
    let router = runtime::removed_provider_message("hermex-router").expect("router message");
    assert!(router.contains("coming soon"), "{router}");
}

#[test]
fn defaults_have_no_local_nous_provider_and_no_official_catalog_url() {
    let defaults = hermes_agent_rs::config::default_config();
    let value = serde_json::to_value(&defaults).unwrap();
    assert!(
        value.get("nous").is_none(),
        "defaults must not define a local nous provider block"
    );
    assert_eq!(value["model_catalog"]["url"], "");
    let yaml = fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/src/config_defaults.yaml"
    ))
    .unwrap();
    assert!(
        !yaml.contains("\nnous:\n"),
        "config_defaults.yaml still declares nous"
    );
    assert!(!yaml.contains("inference-api.nousresearch.com"));
}

#[tokio::test]
async fn web_provider_cards_show_hermex_router_coming_soon_without_local_nous() {
    let (home, _root) = temp_home("cards");
    let api = api_for(&home).await;
    let cards = api
        .request("GET", "/api/providers/oauth", None)
        .await
        .unwrap();
    let providers = cards["value"]["providers"]
        .as_array()
        .expect("providers array");
    assert!(providers.iter().all(|row| row["id"] != "nous"), "{cards}");
    let router = providers
        .iter()
        .find(|row| row["id"] == "hermex-router")
        .expect("Hermex Router placeholder card");
    assert_eq!(router["name"], "Hermex Router");
    assert_eq!(router["flow"], "coming_soon");
    assert_eq!(router["coming_soon"], true);
    assert_eq!(router["available"], false);
    assert!(router["subtitle"]
        .as_str()
        .unwrap_or("")
        .contains("Coming soon"));

    let portal = api.request("GET", "/api/portal", None).await.unwrap();
    assert_eq!(portal["value"]["coming_soon"], true);
    assert_eq!(portal["value"]["provider"], "hermex-router");
    assert!(!portal.to_string().contains("portal.nousresearch.com"));

    let handoff = api
        .request("GET", "/api/providers/oauth/nous/handoff", None)
        .await;
    let handoff_text = match handoff {
        Ok(value) => value.to_string(),
        Err(error) => error.to_string(),
    };
    assert!(
        handoff_text.contains("Nous Portal") || handoff_text.contains("Hermex Router"),
        "{handoff_text}"
    );

    let start = api
        .request(
            "POST",
            "/api/providers/oauth/nous/start",
            Some(&serde_json::json!({})),
        )
        .await;
    let start_text = match start {
        Ok(value) => value.to_string(),
        Err(error) => error.to_string(),
    };
    assert!(
        start_text.contains("remote Hermes instance"),
        "{start_text}"
    );
}

#[tokio::test]
async fn env_api_hides_and_rejects_local_nous_keys() {
    let (home, _root) = temp_home("env");
    fs::write(
        home.home.join(".env"),
        "NOUS_API_KEY=legacy-secret\nOPENAI_API_KEY=ok\n",
    )
    .unwrap();
    let api = api_for(&home).await;
    let env = api.request("GET", "/api/env", None).await.unwrap();
    assert!(env["value"].get("NOUS_API_KEY").is_none(), "{env}");
    assert!(env["value"].get("OPENAI_API_KEY").is_some(), "{env}");

    let put = api
        .request(
            "PUT",
            "/api/env",
            Some(&serde_json::json!({"key": "NOUS_API_KEY", "value": "x"})),
        )
        .await;
    let put_text = format!("{put:?}");
    assert!(put_text.contains("remote Hermes instance"), "{put_text}");
}

#[tokio::test]
async fn legacy_nous_config_degrades_with_clear_message_and_other_providers_remain() {
    let (home, _root) = temp_home("legacy");
    fs::write(
        home.home.join("config.yaml"),
        "model:\n  provider: nous\n  default: z-ai/glm-5.3\n",
    )
    .unwrap();
    fs::write(home.home.join(".env"), "OPENROUTER_API_KEY=sk-or-test\n").unwrap();

    let config = hermes_agent_rs::config::load(&home, false).unwrap();
    let route_error = hermes_agent_rs::provider::route(&config, None, None)
        .expect_err("legacy Nous route must not resolve locally");
    let text = route_error.to_string();
    assert!(text.contains("remote Hermes instance"), "{text}");
    assert!(text.contains("Hermex Router"), "{text}");

    let auth_error = runtime::resolve_auth(&home, "nous", "").expect_err("no local Nous auth");
    assert!(auth_error.to_string().contains("remote Hermes instance"));

    let api = api_for(&home).await;
    let info = api.request("GET", "/api/model/info", None).await.unwrap();
    assert!(
        info["value"]["error"]
            .as_str()
            .unwrap_or("")
            .contains("remote Hermes instance"),
        "{info}"
    );
    assert!(info["value"]["model"].is_null());

    let options = api
        .request("GET", "/api/model/options?explicit_only=1", None)
        .await
        .unwrap();
    let error = options["value"]["models_error"].as_str().unwrap_or("");
    assert!(error.contains("remote Hermes instance"), "{options}");
    let providers = options["value"]["providers"].as_array().unwrap();
    assert!(
        providers.iter().all(|row| row["slug"] != "nous"),
        "{options}"
    );
    assert!(
        providers.iter().any(|row| row["slug"] == "openrouter"),
        "{options}"
    );
}
