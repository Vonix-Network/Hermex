use hermes_agent_rs::prompt_cache_miss::*;
use serde_json::json;

fn facts(tools: &[serde_json::Value], system: &str, history: &str) -> RequestFacts {
    facts_for_request(
        "session-1",
        "custom",
        "m1",
        "http://127.0.0.1:9/v1",
        "main",
        tools,
        Some(system),
        &[json!({"role": "user", "content": history})],
        None,
        None,
    )
}

#[test]
fn hit_first_miss_and_unexplained_cause() {
    let mut ledger = MissLedger::new("main");
    ledger.begin_request(facts(&[], "sys", "one"));
    // First answered request: nothing to compare with yet.
    let report = ledger.observe_response(100, Some(100), 200, true, true, None);
    assert!(report.is_none());
    assert_eq!(ledger.payload().unwrap()["observed"], "first");

    // A cold read below half the cached prefix is a miss; nothing changed -> unexplained.
    ledger.begin_request(facts(&[], "sys", "one"));
    let report = ledger
        .observe_response(10, None, 200, true, true, None)
        .expect("miss report");
    assert_eq!(report.kind, "surprise");
    assert_eq!(report.cause, "unexplained");
    assert_eq!(report.confidence, "unknown");
    assert_eq!(report.read_tokens, 10);
    assert_eq!(report.write_tokens, None);
    let payload = ledger.payload().unwrap();
    assert_eq!(payload["observed"], "miss");
    assert_eq!(payload["surprises"], 1);
    assert_eq!(payload["writes_unknown"], 1);
    assert_eq!(payload["recached_tokens"], 190);
    let line = render_miss_line(Some(&payload)).unwrap();
    assert!(line.contains("Last cache miss at "), "{line}");
    assert!(line.contains("no change found locally"), "{line}");
    assert!(line.contains("writes not reported"), "{line}");

    // A warm read clears the miss observation.
    ledger.begin_request(facts(&[], "sys", "one"));
    ledger.observe_response(150, Some(10), 200, true, true, None);
    assert_eq!(ledger.payload().unwrap()["observed"], "hit");
}

#[test]
fn tool_system_route_changes_are_classified() {
    let mut ledger = MissLedger::new("main");
    ledger.begin_request(facts(&[], "sys", "one"));
    ledger.observe_response(100, Some(100), 200, true, true, None);

    ledger.begin_request(facts(&[json!({"name": "read_file"})], "sys", "one"));
    let report = ledger
        .observe_response(10, Some(5), 200, true, true, None)
        .unwrap();
    assert_eq!(report.kind, "surprise");
    assert_eq!(report.cause, "tools_changed");
    assert_eq!(report.diverged_at, "tools");
    assert_eq!(report.confidence, "likely");

    // System change after a hit baseline.
    ledger.begin_request(facts(&[json!({"name": "read_file"})], "sys2", "one"));
    assert!(ledger
        .observe_response(100, Some(100), 200, true, true, None)
        .is_none());
    ledger.begin_request(facts(&[json!({"name": "read_file"})], "sys3", "one"));
    let report = ledger
        .observe_response(10, Some(5), 200, true, true, None)
        .unwrap();
    assert_eq!(report.cause, "system_changed");

    // A route digest change is expected (Hermes caused it).
    let mut expected = MissLedger::new("main");
    expected.begin_request(facts(&[], "sys", "one"));
    expected.observe_response(100, Some(100), 200, true, true, None);
    let mut changed = facts(&[], "sys", "one");
    changed.route = "different-route".into();
    expected.begin_request(changed);
    let report = expected
        .observe_response(10, Some(5), 200, true, true, None)
        .unwrap();
    assert_eq!(report.kind, "expected");
    assert_eq!(report.cause, "route_change");
    assert_eq!(report.confidence, "expected");
}

#[test]
fn unreported_cache_is_not_counted_as_miss() {
    let mut ledger = MissLedger::new("main");
    ledger.begin_request(facts(&[], "sys", "one"));
    assert!(ledger
        .observe_response(0, None, 120, false, true, None)
        .is_none());
    let payload = ledger.payload().unwrap();
    assert_eq!(payload["observed"], "unreported");
    assert_eq!(payload["surprises"], 0);
    let line = render_miss_line(Some(&payload)).unwrap();
    assert_eq!(
        line,
        "Cache misses: unknown (this provider does not report cache reads)."
    );
    assert!(render_miss_line(None).is_none());
}
