use hermes_agent_rs::provider::catalog;
use hermes_agent_rs::provider::default_provider_registry;
use std::collections::BTreeSet;

#[test]
fn catalog_loads_every_builtin_provider_with_a_source() {
    let catalog = catalog::catalog();
    assert_eq!(catalog.version, "hermes-agent 1.1.1");
    assert!(catalog.providers.len() >= 35);
    assert!(catalog
        .generated_from
        .iter()
        .any(|file| file.contains("auth.py")));
    let mut slugs = BTreeSet::new();
    for entry in catalog::entries() {
        assert!(
            slugs.insert(entry.slug.as_str()),
            "duplicate slug {}",
            entry.slug
        );
        assert!(!entry.label.is_empty(), "{} has no label", entry.slug);
        assert!(
            entry.source.ends_with(".py") || entry.source.contains(".py#"),
            "{} does not cite an oracle file: {}",
            entry.slug,
            entry.source
        );
        assert!(
            !entry.metadata_sources.is_empty(),
            "{} has no metadata sources",
            entry.slug
        );
    }
    for slug in [
        "anthropic",
        "openai-api",
        "openai-responses",
        "gemini",
        "ollama",
        "deepseek",
        "xai",
        "zai",
        "vertex",
        "bedrock",
    ] {
        assert!(catalog::find(slug).is_some(), "missing catalog row {slug}");
    }
}

#[test]
fn defaults_resolve_from_the_oracle_tables_and_the_registry() {
    assert_eq!(
        catalog::default_model("anthropic"),
        Some("claude-fable-5-2")
    );
    assert_eq!(catalog::default_model("openai-api"), Some("gpt-6.2-sol"));
    assert_eq!(
        catalog::default_model("openai-responses"),
        Some("gpt-6.2-sol")
    );
    assert_eq!(catalog::default_model("deepseek"), Some("deepseek-flash"));
    assert_eq!(catalog::default_model("xai"), Some("grok-4.6"));
    assert_eq!(catalog::default_model("zai"), Some("glm-5.3"));
    assert_eq!(catalog::default_model("gemini"), Some("gemini-3.8-flash"));
    assert_eq!(catalog::default_model("ollama"), None);

    let registry = default_provider_registry();
    assert_eq!(
        registry
            .default_model("anthropic")
            .expect("registry default"),
        catalog::default_model("anthropic").expect("catalog default")
    );
    assert_eq!(
        registry
            .default_model("openai-responses")
            .expect("registry default"),
        "gpt-6.2-sol"
    );
    assert_eq!(
        registry.default_model("ollama").expect("ollama fallback"),
        "qwen3.5:4b"
    );
}

#[test]
fn unknown_providers_are_refused() {
    let error = catalog::require("not-a-provider").expect_err("unknown provider must be refused");
    assert!(error.to_string().contains("unsupported provider"));
    assert!(error.to_string().contains("not-a-provider"));
    let default_error =
        catalog::require_default_model("not-a-provider").expect_err("unknown default refused");
    assert!(default_error.to_string().contains("unsupported provider"));
    assert!(catalog::find("not-a-provider").is_none());
}

#[test]
fn anthropic_row_exposes_capabilities_context_and_pricing() {
    let entry = catalog::require("anthropic").expect("anthropic catalog row");
    assert_eq!(entry.api_mode, "anthropic_messages");
    assert_eq!(entry.base_url, "https://api.anthropic.com");
    assert!(entry
        .api_key_env_vars
        .iter()
        .any(|name| name == "ANTHROPIC_API_KEY"));
    assert!(entry.capabilities.tools);
    assert!(entry.capabilities.streaming);
    assert_eq!(entry.capabilities.vision, Some(true));
    assert_eq!(entry.capabilities.reasoning, Some(true));
    assert_eq!(entry.context_window, Some(1_000_000));
    let pricing = entry.pricing.expect("anthropic pricing snapshot");
    assert_eq!(pricing.input_per_million, 8.0);
    assert_eq!(pricing.output_per_million, 40.0);
    assert_eq!(pricing.cache_read_per_million, Some(0.2));
    assert_eq!(pricing.cache_write_per_million, Some(10.0));
}

#[test]
fn google_alias_resolves_to_the_gemini_row() {
    let gemini = catalog::require("gemini").expect("gemini row");
    let alias = catalog::require("google").expect("google alias");
    assert_eq!(gemini.slug, alias.slug);
}

#[test]
fn small_vendor_picker_lists_match_v108_static_catalog() {
    // The smallest remaining oracle `_PROVIDER_MODELS` rows: moa's preset, plus the three-model
    // StepFun, Arcee and Tencent catalog floors. Order is the picker order.
    let picker = |slug: &str| {
        catalog::picker_models(slug)
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    };
    assert_eq!(picker("moa"), vec!["default"]);
    assert_eq!(
        picker("stepfun"),
        vec!["step-3.7-flash", "step-3.5-flash", "step-3.5-flash-2603"]
    );
    assert_eq!(
        picker("arcee"),
        vec![
            "trinity-large-thinking",
            "trinity-large-preview",
            "trinity-mini"
        ]
    );
    for provider in ["tencent-tokenhub", "tencent-tokenplan"] {
        assert_eq!(
            picker(provider),
            vec!["hy4-preview", "hy3", "hy3-preview"],
            "{provider} picker floor"
        );
        assert!(catalog::offers_picker_model(provider, "HY4-PREVIEW"));
        assert!(catalog::owns_picker_model(provider, "hy4-preview"));
        assert!(catalog::relisted_models(provider).is_empty());
    }
    assert!(catalog::offers_picker_model("moa", "default"));
    assert!(catalog::owns_picker_model("moa", "default"));
    assert!(catalog::offers_picker_model(
        "stepfun",
        "Step-3.5-Flash-2603"
    ));
    assert!(catalog::owns_picker_model("arcee", "trinity-large-preview"));
    assert!(catalog::relisted_models("arcee").is_empty());
}
