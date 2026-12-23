//! Live `/v1/models` metadata (L4-12): per-model pricing, context window and capabilities.

use hermes_agent_rs::provider::catalog;
use hermes_agent_rs::provider::Usage;
use serde_json::json;
use std::sync::Mutex;

static LIVE_CATALOG_TEST_LOCK: Mutex<()> = Mutex::new(());

#[test]
fn live_catalog_pricing_context_and_capabilities_override_static_fallback() {
    let _guard = LIVE_CATALOG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    catalog::clear_live_catalog();
    let payload = json!({
        "data": [{
            "id": "vendor/model-a",
            "context_length": 128000,
            "pricing": {
                "prompt": "0.000001",
                "completion": "0.000002",
                "input_cache_read": "0.0000005",
                "input_cache_write": "0.000003"
            },
            "supported_parameters": ["reasoning", "tools"],
            "reasoning": {"supported_efforts": ["low", "high", "high"], "mandatory": true},
            "architecture": {"input_modalities": ["text", "image", "audio"]}
        }]
    });
    let count = catalog::register_live_catalog("openrouter", &payload).expect("register live");
    assert_eq!(count, 1);

    assert_eq!(
        catalog::model_context_length("openrouter", "vendor/model-a"),
        Some(128000)
    );
    let caps = catalog::model_capabilities("openrouter", "vendor/model-a").expect("capabilities");
    assert_eq!(caps.supports_reasoning, Some(true));
    assert_eq!(caps.supports_tools, Some(true));
    assert_eq!(caps.supports_vision, Some(true));
    assert_eq!(caps.supports_audio, Some(true));
    assert!(caps.mandatory);
    assert_eq!(
        caps.supported_efforts,
        Some(vec!["low".to_owned(), "high".to_owned()])
    );

    let usage = Usage {
        prompt_tokens: Some(1_000),
        completion_tokens: Some(500),
        cached_tokens: Some(200),
        cache_creation_tokens: Some(100),
        reasoning_tokens: None,
        cost_usd: None,
    };
    let cost = catalog::usage_cost_usd("openrouter", "vendor/model-a", &usage)
        .expect("live per-model price");
    // 700 uncached input * 1e-6 + 200 cached * 0.5e-6 + 100 creation * 3e-6 + 500 output * 2e-6
    let expected = (700.0 * 1e-6) + (200.0 * 0.5e-6) + (100.0 * 3e-6) + (500.0 * 2e-6);
    assert!((cost - expected).abs() < 1e-12, "{cost} != {expected}");

    let empty = catalog::register_live_catalog("openrouter", &json!({"data": []}));
    assert!(empty.is_err());
    catalog::clear_live_catalog();
}

#[test]
fn picker_model_ids_merges_live_and_curated_like_v108_picker() {
    let _guard = LIVE_CATALOG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    catalog::clear_live_catalog();

    // Single-vendor providers stay curated-first; live-only ids append afterwards and dedup is
    // case-insensitive while keeping the curated row's casing.
    let deepseek_live = json!({
        "data": [
            {"id": "DeepSeek-V4-Pro"},
            {"id": "deepseek-v5-preview"}
        ]
    });
    catalog::register_live_catalog("deepseek", &deepseek_live).expect("register deepseek live");
    assert_eq!(
        catalog::picker_model_ids("deepseek"),
        vec![
            "deepseek-flash".to_owned(),
            "deepseek-v4-pro".to_owned(),
            "deepseek-v5-preview".to_owned()
        ]
    );

    // OpenCode Zen is live-first: live entries lead, curated-only ids append, and delisted free
    // slugs are dropped from both the live listing and the curated floor.
    let zen_live = json!({
        "data": [
            {"id": "kimi-k3"},
            {"id": "x-preview-f-free"},
            {"id": "ox-alpha-free"},
            {"id": "claude-live-preview"}
        ]
    });
    catalog::register_live_catalog("opencode-zen", &zen_live).expect("register zen live");
    let zen = catalog::picker_model_ids("opencode-zen");
    assert_eq!(zen.first().map(String::as_str), Some("claude-live-preview"));
    assert!(zen.iter().any(|id| id == "kimi-k3"));
    assert!(zen.iter().any(|id| id == "kimi-k2.5"));
    assert!(
        zen.iter().position(|id| id == "claude-live-preview")
            < zen.iter().position(|id| id == "kimi-k2.5"),
        "live-only id must lead curated-only rows: {zen:?}"
    );
    assert_eq!(zen.iter().filter(|id| *id == "kimi-k3").count(), 1);
    assert!(!zen.iter().any(|id| id == "x-preview-f-free"));
    assert!(!zen.iter().any(|id| id == "ox-alpha-free"));

    // OpenCode Go is live-first too, and a stale live listing of a delisted free slug cannot
    // survive the merge.
    let go_live = json!({
        "data": [
            {"id": "deepseek-v4-flash"},
            {"id": "kimi-k3"},
            {"id": "omen-alpha"},
            {"id": "ox-alpha-free"}
        ]
    });
    catalog::register_live_catalog("opencode-go", &go_live).expect("register go live");
    let go = catalog::picker_model_ids("opencode-go");
    for expected in [
        "deepseek-v4-flash",
        "kimi-k3",
        "omen-alpha",
        "kimi-k2.7-code",
    ] {
        assert!(
            go.iter().any(|id| id == expected),
            "missing {expected}: {go:?}"
        );
    }
    assert!(!go.iter().any(|id| id == "ox-alpha-free"));
    assert_eq!(go.iter().filter(|id| *id == "kimi-k3").count(), 1);
    assert!(
        go.iter().position(|id| id == "omen-alpha")
            < go.iter().position(|id| id == "kimi-k2.7-code"),
        "live-only id must lead curated-only rows: {go:?}"
    );

    // Offline (no live rows), the Zen curated floor still drops the retired slug.
    catalog::clear_live_catalog();
    let zen_offline = catalog::picker_model_ids("opencode-zen");
    assert_eq!(zen_offline.first().map(String::as_str), Some("kimi-k3"));
    assert!(!zen_offline.iter().any(|id| id == "x-preview-f-free"));
    assert!(catalog::picker_model_ids("not-a-provider").is_empty());
    catalog::clear_live_catalog();
}

#[test]
fn fetch_failure_backoff_suppresses_until_window_elapses() {
    let _guard = LIVE_CATALOG_TEST_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    catalog::clear_live_catalog();
    assert!(!catalog::live_fetch_suppressed("openrouter"));
    catalog::cache_live_fetch_failure("openrouter", std::time::Duration::from_secs(60));
    assert!(catalog::live_fetch_suppressed("openrouter"));
    catalog::clear_live_catalog();
    assert!(!catalog::live_fetch_suppressed("openrouter"));
}
