//! Regression: a custom provider with an explicit model must resolve even though the
//! `custom` registry entry has no default model.

use hermes_agent_rs::provider::{default_provider_registry, resolve_route_with_base_url};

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
