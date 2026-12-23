use std::collections::BTreeMap;

use hermes_agent_rs::shared_metrics::*;
use serde_json::json;

fn resource() -> serde_json::Value {
    json!({"hermes_version":"1.0.5","os_family":"linux","architecture":"x86_64","install_method":"unknown"})
}

#[test]
fn buckets_route_and_identifier_normalization_follow_the_contract() {
    assert_eq!(duration_bucket(0), "lt_1s");
    assert_eq!(duration_bucket(5_000), "5s_to_30s");
    assert_eq!(count_bucket(11), "gte_11");
    assert_eq!(long_size_bucket(3), "3_to_5");
    assert_eq!(tool_latency_bucket(None, Some(100)), "100ms_to_250ms");
    assert_eq!(tool_latency_bucket(Some(-1), Some(10)), "unknown");
    assert_eq!(route_host("https://api.openai.com/v1"), "api.openai.com");
    assert_eq!(route_host("http://127.0.0.1:8000/v1"), "127.0.0.1");
    assert_eq!(route_class("https://api.openai.com/v1"), "other");
    assert_eq!(
        provider_kind(Some("openai"), "https://api.openai.com/v1", "openai"),
        "shipped"
    );
    assert_eq!(
        provider_kind(Some("openai"), "http://127.0.0.1:8000/v1", "openai"),
        "local"
    );
    assert_eq!(model_metric_name(Some("gpt-4o"), "openai", 256), "gpt-4o");
    assert_eq!(
        model_metric_name(Some("my fine tune!"), "custom", 256),
        "other"
    );
    assert_eq!(provider_metric_name(Some("nous-portal")), "nous");
    assert_eq!(provider_metric_name(Some("Nous Research")), "other");
    assert!(metric_identifier_is_valid("gpt-4o", 256));
    assert!(!metric_identifier_is_valid("Bad", 256));
    assert!(client_resource_is_valid(&resource()));
    assert!(!client_resource_is_valid(&json!({"hermes_version":"x"})));
    assert_eq!(
        delivery_dimensions("deferred").unwrap(),
        json!({"event":"deferred"})
    );
    assert!(delivery_dimensions("bogus").is_err());
    assert!(counter_dimensions_are_valid(
        CLIENT_ACTIVE_METRIC,
        &json!({})
    ));
    assert!(counter_dimensions_are_valid(
        DELIVERY_METRIC,
        &json!({"event":"sent"})
    ));
    assert!(!counter_dimensions_are_valid(
        DELIVERY_METRIC,
        &json!({"event":"sent","x":"y"})
    ));
}

#[test]
fn deferred_writes_fold_by_key_then_drop_oldest() {
    let pending = vec![
        DeferredWrite::Counter(CounterWrite::new(Some("a".into()), 2)),
        DeferredWrite::Stateful("first".into()),
        DeferredWrite::Counter(CounterWrite::new(Some("a".into()), 3)),
        DeferredWrite::Counter(CounterWrite::new(Some("b".into()), 1)),
    ];
    let (kept, lost) = bound_deferred_writes(pending, 3);
    assert_eq!(lost, 0);
    assert_eq!(kept.len(), 3);
    match &kept[0] {
        DeferredWrite::Counter(c) => {
            assert_eq!(c.amount, 5);
            assert_eq!(c.operations, 2);
        }
        _ => panic!(),
    }
    let pending = vec![
        DeferredWrite::Counter(CounterWrite::new(None, 1)),
        DeferredWrite::Stateful("s".into()),
        DeferredWrite::Counter(CounterWrite::new(None, 1)),
    ];
    let (kept, lost) = bound_deferred_writes(pending, 2);
    assert_eq!(kept.len(), 2);
    assert_eq!(lost, 1);
}

#[test]
fn store_validates_records_once_per_day_and_task_claims() {
    let root = std::env::temp_dir().join(format!("hermes-shared-metrics-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let store = SharedMetricsStore::open(&root).unwrap();
    store.set_telemetry_state("schema", "v4").unwrap();
    assert_eq!(
        store.telemetry_state("schema").unwrap().as_deref(),
        Some("v4")
    );
    let id = store.install_id().unwrap();
    assert!(id.starts_with("sm-") && id.len() == 3 + 32);
    assert_eq!(store.install_id().unwrap(), id);

    store
        .validate_counter(DELIVERY_METRIC, &json!({"event":"deferred"}), &resource())
        .unwrap();
    assert!(store
        .validate_counter(DELIVERY_METRIC, &json!({"event":"nope"}), &resource())
        .is_err());
    assert!(store
        .record_counter(DELIVERY_METRIC, &json!({"event":"nope"}), &resource(), 1)
        .is_err());
    store
        .record_counter_on_day(
            DELIVERY_METRIC,
            &json!({"event":"deferred"}),
            &resource(),
            "2026-01-02",
            4,
        )
        .unwrap();
    assert!(store
        .record_counter_on_day(
            DELIVERY_METRIC,
            &json!({"event":"deferred"}),
            &resource(),
            "2026-01-02",
            -1
        )
        .is_err());
    store
        .record_counter_on_day(
            MODEL_TOKENS_METRIC,
            &json!({"direction":"input"}),
            &resource(),
            "2026-01-02",
            100,
        )
        .unwrap();
    assert!(store
        .record_counter_on_day(
            MODEL_TOKENS_METRIC,
            &json!({"direction":"output"}),
            &resource(),
            "2026-01-02",
            1
        )
        .is_ok());
    assert!(store
        .record_counter_on_day(
            MODEL_TOKENS_METRIC,
            &json!({"model":"x"}),
            &resource(),
            "2026-01-02",
            100
        )
        .is_err());
    assert!(store
        .record_counter_on_day(
            MODEL_TOKENS_METRIC,
            &json!({"direction":"sideways"}),
            &resource(),
            "2026-01-02",
            100
        )
        .is_err());
    assert!(store
        .record_counter_once_per_day(CLIENT_ACTIVE_METRIC, &json!({}), &resource())
        .unwrap());
    assert!(!store
        .record_counter_once_per_day(CLIENT_ACTIVE_METRIC, &json!({}), &resource())
        .unwrap());

    let dims = BTreeMap::from([
        ("entrypoint".to_owned(), "interactive".to_owned()),
        ("event".to_owned(), "interrupted".to_owned()),
        ("execution_surface".to_owned(), "cli".to_owned()),
    ]);
    assert!(store
        .apply_task_ledger(&resource(), "identity-1", &[(dims.clone(), 2)])
        .unwrap());
    assert!(!store
        .apply_task_ledger(&resource(), "identity-1", &[(dims.clone(), 2)])
        .unwrap());
    let snapshot = store.counter_snapshot().unwrap();
    assert!(snapshot.iter().any(|row| row.metric_name == DELIVERY_METRIC
        && row.value >= 4
        && row.period_start == "2026-01-02"));
    let recon: i64 = snapshot
        .iter()
        .filter(|r| r.metric_name == TASK_RECONCILIATION_METRIC)
        .map(|r| r.value)
        .sum();
    assert_eq!(recon, 2);
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dead_ledgers_are_counted_once_and_removed() {
    let home = std::env::temp_dir().join(format!("hermes-shared-ledgers-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let dir = ledger_dir(&home);
    std::fs::create_dir_all(&dir).unwrap();
    let dead = json!({"pid": 999999, "start_time": 123, "state": "running", "open": {"cli|interactive": 2, "bad|bogus": 1}});
    let path = dir.join("999999.json");
    std::fs::write(&path, serde_json::to_vec(&dead).unwrap()).unwrap();
    let counts = interrupted_counts(&dead);
    assert_eq!(counts.len(), 2);
    assert!(counts
        .iter()
        .any(|(d, n)| d["execution_surface"] == "unknown"
            && d["entrypoint"] == "unknown"
            && *n == 1));
    let settled = report_dead_task_ledgers_with_resource(&home, &resource()).unwrap();
    assert_eq!(settled, 1);
    assert!(!path.exists());
    let store = SharedMetricsStore::open(&home.join("telemetry").join("shared_metrics")).unwrap();
    let snap = store.counter_snapshot().unwrap();
    assert_eq!(snap.iter().map(|r| r.value).sum::<i64>(), 3);
    let _ = std::fs::remove_dir_all(&home);
}

#[test]
fn live_ledger_owner_is_retained() {
    let home = std::env::temp_dir().join(format!("hermes-shared-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let dir = ledger_dir(&home);
    std::fs::create_dir_all(&dir).unwrap();
    let fields = BTreeMap::from([
        ("execution_surface".to_owned(), "cli".to_owned()),
        ("entrypoint".to_owned(), "interactive".to_owned()),
    ]);
    let mut ledger = TaskLedger::new(&home);
    assert_eq!(ledger.opened(&fields), 1);
    let live_path = dir.join("live-owner.json");
    std::fs::copy(ledger.path(), &live_path).unwrap();
    let settled = report_dead_task_ledgers_with_resource(&home, &resource()).unwrap();
    assert_eq!(settled, 0);
    assert!(live_path.exists(), "live owner ledger was removed");
    ledger.discard();
    let _ = std::fs::remove_dir_all(&home);
}

#[cfg(any(target_os = "linux", windows))]
#[test]
fn recycled_pid_with_stale_start_time_is_settled() {
    let home = std::env::temp_dir().join(format!("hermes-shared-recycled-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let dir = ledger_dir(&home);
    std::fs::create_dir_all(&dir).unwrap();
    // Alive pid, impossible recorded start time: pid was recycled.
    let recycled = json!({
        "pid": std::process::id(),
        "start_time": u64::MAX,
        "state": "running",
        "open": {"cli|interactive": 1}
    });
    let path = dir.join("recycled.json");
    std::fs::write(&path, serde_json::to_vec(&recycled).unwrap()).unwrap();
    let settled = report_dead_task_ledgers_with_resource(&home, &resource()).unwrap();
    assert_eq!(settled, 1);
    assert!(!path.exists());
    let store = SharedMetricsStore::open(&home.join("telemetry").join("shared_metrics")).unwrap();
    let snap = store.counter_snapshot().unwrap();
    assert_eq!(snap.iter().map(|r| r.value).sum::<i64>(), 1);
    let _ = std::fs::remove_dir_all(&home);
}
