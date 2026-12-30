//! Regression: a custom provider with an explicit model must resolve even though the
//! `custom` registry entry has no default model.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::runtime;
use hermes_agent_rs::provider::{default_provider_registry, resolve_route_with_base_url};
use std::fs;

#[test]
fn custom_provider_explicit_model_resolves_without_registry_default() {
    let registry = default_provider_registry();
    let config: serde_yaml::Value = serde_yaml::from_str(
        "model:\n  provider: custom\n  default: deepseek-ai/deepseek-v4.1-flash-1214\n  base_url: http://127.0.0.1:9/v1\n",
    )
    .expect("config");
    let route = resolve_route_with_base_url(&registry, &config, None, None, None)
        .expect("custom provider with explicit model resolves");
    assert_eq!(route.provider, "custom");
    assert_eq!(route.model, "deepseek-ai/deepseek-v4.1-flash-1214");
    assert_eq!(route.base_url.as_deref(), Some("http://127.0.0.1:9/v1"));
}

#[test]
fn named_custom_provider_route_and_credentials_resolve_from_config() {
    let root = std::env::temp_dir().join(format!(
        "hermes-named-custom-provider-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.yaml"),
        "model:\n  provider: deploy\n  default: deepseek-ai/deepseek-v4.1-flash-1214\nproviders:\n  deploy:\n    name: Deploy\n    base_url: https://api.deploy.test/v1\n    model: deepseek-ai/deepseek-v4.1-flash-1214\n    models:\n      deepseek-ai/deepseek-v4.1-flash-1214: {}\n    api_mode: chat_completions\n    key_env: CUSTOM_ENDPOINT_DEPLOY_API_KEY\n",
    )
    .unwrap();
    fs::write(
        root.join(".env"),
        "CUSTOM_ENDPOINT_DEPLOY_API_KEY=sk-deploy-test\n",
    )
    .unwrap();
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    let config = hermes_agent_rs::config::load(&home, false).expect("config loads");
    let route = hermes_agent_rs::provider::route(&config, None, None)
        .expect("named custom provider route resolves");
    assert_eq!(route.provider, "deploy");
    assert_eq!(route.model, "deepseek-ai/deepseek-v4.1-flash-1214");
    assert_eq!(
        route.base_url.as_deref(),
        Some("https://api.deploy.test/v1")
    );
    let (key, headers) = runtime::resolve_auth(&home, "deploy", "https://api.deploy.test/v1")
        .expect("auth resolves");
    assert_eq!(key.as_deref(), Some("sk-deploy-test"));
    assert!(headers.is_empty());
    // The desktop gateway validates the configured provider route at bind time.
    let gateway_provider = hermes_agent_rs::gateway::GatewayProviderConfig::new(
        "https://api.deploy.test/v1",
        "deepseek-ai/deepseek-v4.1-flash-1214",
    )
    .with_provider("deploy")
    .with_profile_home(home);
    gateway_provider
        .validate()
        .expect("named custom gateway provider validates");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn legacy_custom_providers_entry_resolves_and_validates_the_model_route() {
    let root = std::env::temp_dir().join(format!(
        "hermes-legacy-custom-providers-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&root).unwrap();
    fs::write(
        root.join("config.yaml"),
        "model:\n  provider: legacy-lab\n  default: legacy-model\ncustom_providers:\n  - name: Legacy Lab\n    provider_key: legacy-lab\n    base_url: https://legacy.example/v1\n    model: legacy-model\n    key_env: LEGACY_LAB_KEY\n",
    )
    .unwrap();
    fs::write(root.join(".env"), "LEGACY_LAB_KEY=sk-legacy\n").unwrap();
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".to_owned(),
    };
    let config = hermes_agent_rs::config::load(&home, false).expect("config loads");
    assert!(
        hermes_agent_rs::config::validate_model_route(&config).is_ok(),
        "configured legacy custom_providers entry is a known route"
    );
    let route = hermes_agent_rs::provider::route(&config, None, None)
        .expect("legacy custom_providers route resolves");
    assert_eq!(route.provider, "legacy-lab");
    assert_eq!(route.model, "legacy-model");
    assert_eq!(route.base_url.as_deref(), Some("https://legacy.example/v1"));
    let (key, headers) = runtime::resolve_auth(&home, "legacy-lab", "https://legacy.example/v1")
        .expect("legacy custom provider auth resolves");
    assert_eq!(key.as_deref(), Some("sk-legacy"));
    assert!(headers.is_empty());
    let _ = fs::remove_dir_all(root);
}
