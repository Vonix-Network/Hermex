//! Production-dispatch tests for the external media and mobile-device lane.
//!
//! Every call goes through `ToolRuntime::dispatch` on a profile-bound runtime.
//! Fixtures live in temp profile homes; no real profile, phone, or provider is
//! touched. Schema assertions read the served OpenAI-format definition, so a
//! dropped property or required name fails here rather than at call time.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    oracle_tool, CatalogueClass, DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime,
    EXTERNAL_CONTRACT_TOOLS,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-media-mobile-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn bridge_path(home: &ProfileHome) -> PathBuf {
    home.home
        .join("plugin-data")
        .join("hermes-mobile-device-access")
        .join("bridge.db")
}

fn seed_store(home: &ProfileHome) {
    let path = bridge_path(home);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE devices (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, grants TEXT NOT NULL, token TEXT NOT NULL,
                seen REAL NOT NULL, scope TEXT NOT NULL, features TEXT NOT NULL);
             CREATE TABLE requests (
                id TEXT PRIMARY KEY, device TEXT NOT NULL,
                operation TEXT NOT NULL, arguments TEXT NOT NULL, idem TEXT UNIQUE,
                status TEXT NOT NULL, created REAL NOT NULL, expires REAL NOT NULL,
                lease TEXT, lease_until REAL, result TEXT);",
        )
        .unwrap();
}

fn add_device(home: &ProfileHome, id: &str, grants: &[&str]) {
    let connection = Connection::open(bridge_path(home)).unwrap();
    connection
        .execute(
            "INSERT INTO devices(id, name, grants, token, seen, scope, features) \
             VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            rusqlite::params![
                id,
                "Phone",
                serde_json::to_string(grants).unwrap(),
                "a".repeat(64),
                1_700_000_000.0_f64,
                serde_json::to_string(&json!({
                    "calendar_ids": ["work"],
                    "health_metrics": ["steps"],
                    "health_write_metrics": ["water"],
                    "contact_fields": ["phone"],
                    "calendars": [],
                }))
                .unwrap(),
                "[]",
            ],
        )
        .unwrap();
}

fn add_request(home: &ProfileHome, id: &str, status: &str, expires: f64, result: Option<&Value>) {
    let connection = Connection::open(bridge_path(home)).unwrap();
    connection
        .execute(
            "INSERT INTO requests(id, device, operation, arguments, idem, status, created, expires, result) \
             VALUES(?1, 'phone', 'alarms.list', '{}', NULL, ?2, ?3, ?4, ?5)",
            rusqlite::params![
                id,
                status,
                expires - 100.0,
                expires,
                result.map(|value| value.to_string()),
            ],
        )
        .unwrap();
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs_f64()
}

fn call(
    runtime: &ToolRuntime,
    tool: &str,
    arguments: Value,
) -> (DispatchStatus, Option<ToolErrorCode>, Value) {
    let outcome = runtime.dispatch(DispatchRequest::new(tool, &arguments.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, outcome.code, parsed)
}

#[test]
fn every_external_tool_is_registered_with_the_catalogue_required_surface() {
    let home = temp_home("registration");
    let runtime = ToolRuntime::production_for_home(home);
    assert_eq!(EXTERNAL_CONTRACT_TOOLS.len(), 24);
    for name in EXTERNAL_CONTRACT_TOOLS {
        let entry = oracle_tool(name).expect("catalogued external tool");
        assert_eq!(
            entry.class,
            CatalogueClass::ContractCompleteExternalUnavailable,
            "{name}"
        );
        let registered = runtime.registry().get(name).expect("registered handler");
        let definition = registered.definition();
        let mut required = definition["function"]["parameters"]["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|value| value.as_str().expect("required name"))
            .collect::<Vec<_>>();
        required.sort_unstable();
        let mut expected = entry.required.to_vec();
        expected.sort_unstable();
        assert_eq!(
            required, expected,
            "{name}: runtime schema required set must match the catalogued oracle set"
        );
    }

    let image = runtime
        .registry()
        .get("image_generate")
        .unwrap()
        .definition();
    assert_eq!(
        image["function"]["parameters"]["properties"]["aspect_ratio"]["enum"],
        json!(["landscape", "square", "portrait"])
    );
    assert_eq!(
        image["function"]["parameters"]["properties"]["reference_image_urls"]["maxItems"],
        9
    );

    let health_log = runtime
        .registry()
        .get("mobile_health_log")
        .unwrap()
        .definition();
    let entries = &health_log["function"]["parameters"]["properties"]["entries"];
    assert_eq!(entries["minItems"], 1);
    assert_eq!(entries["maxItems"], 20);
    assert_eq!(
        entries["items"]["properties"]["metric"]["enum"],
        health_write_metrics()
    );
    assert_eq!(
        entries["items"]["properties"]["value"]["exclusiveMinimum"],
        0.0
    );

    let update = runtime
        .registry()
        .get("mobile_reminder_update")
        .unwrap()
        .definition();
    assert_eq!(
        update["function"]["parameters"]["properties"]["clear_due"]["enum"],
        json!([true])
    );

    let timer = runtime
        .registry()
        .get("mobile_timer_start")
        .unwrap()
        .definition();
    assert_eq!(
        timer["function"]["parameters"]["properties"]["duration_seconds"]["minimum"],
        1.0
    );
    assert_eq!(
        timer["function"]["parameters"]["properties"]["duration_seconds"]["maximum"],
        86_400.0
    );

    let x_search = runtime.registry().get("x_search").unwrap().definition();
    assert_eq!(
        x_search["function"]["parameters"]["properties"]["allowed_x_handles"]["maxItems"],
        10
    );

    let extend = runtime
        .registry()
        .get("xai_video_extend")
        .unwrap()
        .definition();
    assert!(extend["function"]["parameters"]["properties"]["duration"].is_object());

    let speech = runtime
        .registry()
        .get("text_to_speech")
        .unwrap()
        .definition();
    assert_eq!(
        speech["function"]["parameters"]["properties"]["speed"]["minimum"],
        0.25
    );
    assert_eq!(
        speech["function"]["parameters"]["properties"]["speed"]["maximum"],
        4.0
    );
}

fn health_write_metrics() -> Value {
    json!([
        "body_fat",
        "caffeine",
        "carbohydrates",
        "dietary_energy",
        "fat",
        "fiber",
        "mindful_minutes",
        "protein",
        "sodium",
        "sugar",
        "water",
        "weight"
    ])
}

#[test]
fn mobile_devices_reads_the_real_store_without_creating_it() {
    let home = temp_home("devices");
    let path = bridge_path(&home);
    assert!(!path.exists(), "fixture must start without a bridge store");

    let runtime = ToolRuntime::production_for_home(home.clone());
    let (status, code, body) = call(&runtime, "mobile_devices", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{body}");
    assert_eq!(code, None);
    assert_eq!(body["profile"], "default");
    assert_eq!(body["devices"], json!([]));
    assert_eq!(body["setup_required"], true);
    assert!(body["message"]
        .as_str()
        .unwrap()
        .contains("Settings → Device Access"));
    assert!(
        !path.exists(),
        "reading devices must not create the plugin bridge database"
    );

    seed_store(&home);
    add_device(&home, "phone", &["alarms.manage"]);
    let (status, _, body) = call(&runtime, "mobile_devices", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{body}");
    assert_eq!(body["devices"][0]["id"], "phone");
    assert_eq!(body["devices"][0]["name"], "Phone");
    assert_eq!(body["devices"][0]["grants"], json!(["alarms.manage"]));
    assert_eq!(body["devices"][0]["scope"]["calendar_ids"], json!(["work"]));
    assert!(body.get("setup_required").is_none());

    let (status, code, body) = call(&runtime, "mobile_alarms_list", json!({}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::UnsupportedHost));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no paired-device request bridge"),
        "{body}"
    );

    let (_, code, body) = call(
        &runtime,
        "mobile_calendar_events",
        json!({"start": "2026-12-01T00:00:00Z", "end": "2026-12-02T00:00:00Z"}),
    );
    assert_eq!(code, Some(ToolErrorCode::UnsupportedHost));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("no paired device has shared this data"),
        "{body}"
    );

    add_device(&home, "second-phone", &["alarms.manage"]);
    let (status, code, body) = call(&runtime, "mobile_alarms_list", json!({}));
    assert_eq!(status, DispatchStatus::Rejected);
    assert_eq!(code, Some(ToolErrorCode::InvalidArguments));
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("More than one device is available"),
        "{body}"
    );
}

#[test]
fn mobile_request_result_reads_real_requests_and_current_access() {
    let home = temp_home("request-result");
    seed_store(&home);
    add_device(&home, "phone", &["alarms.manage"]);
    let runtime = ToolRuntime::production_for_home(home.clone());

    add_request(&home, "pending-1", "pending", now() + 3600.0, None);
    let (status, _, body) = call(
        &runtime,
        "mobile_request_result",
        json!({"request_id": "pending-1"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{body}");
    assert_eq!(body["status"], "pending");
    assert_eq!(body["device_id"], "phone");
    assert_eq!(body["operation"], "alarms.list");
    assert_eq!(body["current_access"]["profile"], "default");
    assert_eq!(body["current_access"]["devices"][0]["id"], "phone");
    assert!(body["access_note"]
        .as_str()
        .unwrap()
        .contains("current_access"));

    add_request(
        &home,
        "done-1",
        "succeeded",
        now() + 3600.0,
        Some(&json!({"alarms": []})),
    );
    let (_, _, body) = call(
        &runtime,
        "mobile_request_result",
        json!({"request_id": "done-1"}),
    );
    assert_eq!(body["status"], "succeeded");
    assert_eq!(body["result"], json!({"alarms": []}));

    add_request(&home, "old-1", "pending", now() - 10.0, None);
    let (_, _, body) = call(
        &runtime,
        "mobile_request_result",
        json!({"request_id": "old-1"}),
    );
    assert_eq!(body["status"], "expired");

    let (_, _, body) = call(
        &runtime,
        "mobile_request_result",
        json!({"request_id": "missing"}),
    );
    assert_eq!(body["status"], "failed");
    assert_eq!(body["error"], "Request not found in this profile");
    assert_eq!(body["current_access"]["devices"][0]["id"], "phone");
}

#[test]
fn mobile_validation_matches_the_bridge_argument_rules() {
    let home = temp_home("validation");
    let runtime = ToolRuntime::production_for_home(home);

    let cases = [
        (
            "alarm at and time",
            "mobile_alarm_create",
            json!({"at": "2026-12-12T07:00:00Z", "time": "07:00", "idempotency_key": "a"}),
            ToolErrorCode::InvalidArguments,
            "not both",
        ),
        (
            "alarm short clock",
            "mobile_alarm_create",
            json!({"time": "7:30", "idempotency_key": "b"}),
            ToolErrorCode::InvalidArguments,
            "24-hour HH:MM",
        ),
        (
            "alarm weekdays without time",
            "mobile_alarm_create",
            json!({"at": "2026-12-12T07:00:00Z", "weekdays": ["monday"], "idempotency_key": "c"}),
            ToolErrorCode::InvalidArguments,
            "weekdays repeats",
        ),
        (
            "reminder update needs a change",
            "mobile_reminder_update",
            json!({"id": "r1", "idempotency_key": "d"}),
            ToolErrorCode::InvalidArguments,
            "at least one field",
        ),
        (
            "reminder clear_due false",
            "mobile_reminder_update",
            json!({"id": "r1", "clear_due": false, "idempotency_key": "e"}),
            ToolErrorCode::ArgumentRange,
            "not an allowed value",
        ),
        (
            "reminder limit range",
            "mobile_reminders_list",
            json!({"limit": 101}),
            ToolErrorCode::ArgumentRange,
            "integer range",
        ),
        (
            "reminder status enum",
            "mobile_reminders_list",
            json!({"status": "open"}),
            ToolErrorCode::ArgumentRange,
            "not an allowed value",
        ),
        (
            "health log empty entries",
            "mobile_health_log",
            json!({"entries": [], "idempotency_key": "f"}),
            ToolErrorCode::ArgumentRange,
            "too few items",
        ),
        (
            "health log read-only metric",
            "mobile_health_log",
            json!({"entries": [{"metric": "steps", "value": 1}], "idempotency_key": "g"}),
            ToolErrorCode::ArgumentRange,
            "not an allowed",
        ),
        (
            "health log non-positive value",
            "mobile_health_log",
            json!({"entries": [{"metric": "water", "value": 0}], "idempotency_key": "h"}),
            ToolErrorCode::ArgumentRange,
            "greater than",
        ),
        (
            "contacts blank query",
            "mobile_contacts_search",
            json!({"query": " "}),
            ToolErrorCode::InvalidArguments,
            "non-empty",
        ),
        (
            "calendar missing end",
            "mobile_calendar_events",
            json!({"start": "2026-12-01T00:00:00Z"}),
            ToolErrorCode::MissingArgument,
            "missing required",
        ),
        (
            "timer zero duration",
            "mobile_timer_start",
            json!({"duration_seconds": 0, "idempotency_key": "i"}),
            ToolErrorCode::ArgumentRange,
            "number range",
        ),
        (
            "write needs idempotency key",
            "mobile_alarm_cancel",
            json!({"id": "alarm-1"}),
            ToolErrorCode::MissingArgument,
            "idempotency_key",
        ),
    ];
    for (label, tool, arguments, expected_code, expected_text) in cases {
        let (status, code, body) = call(&runtime, tool, arguments);
        assert_eq!(status, DispatchStatus::Rejected, "{label}: {body}");
        assert_eq!(code, Some(expected_code), "{label}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_text),
            "{label}: {body}"
        );
    }
}

#[test]
fn media_tools_validate_then_fail_closed_without_touching_a_provider() {
    let home = temp_home("media");
    let runtime = ToolRuntime::production_for_home(home);

    let cases = [
        (
            "image prompt",
            "image_generate",
            json!({"prompt": "a lighthouse"}),
            ToolErrorCode::ProviderUnavailable,
            "image_generate",
        ),
        (
            "video provider",
            "video_generate",
            json!({"prompt": "a wave breaking"}),
            ToolErrorCode::ProviderUnavailable,
            "No video generation backend is configured",
        ),
        (
            "video edit needs a configured provider",
            "video_generate",
            json!({"prompt": "extend", "video_url": "https://example.com/a.mp4"}),
            ToolErrorCode::ProviderUnavailable,
            "No video generation backend is configured",
        ),
        (
            "vision provider",
            "vision_analyze",
            json!({"image_url": "https://example.com/a.png", "question": "what is this?",
                   "region": [0, 0, 10, 10]}),
            ToolErrorCode::ProviderUnavailable,
            "vision_analyze",
        ),
        (
            "video analyze provider",
            "video_analyze",
            json!({"video_url": "https://example.com/a.mp4", "question": "what happens?"}),
            ToolErrorCode::ProviderUnavailable,
            "video_analyze",
        ),
        (
            "speech provider",
            "text_to_speech",
            json!({"text": "hello"}),
            ToolErrorCode::ProviderUnavailable,
            "tts.provider",
        ),
        (
            "x search credentials",
            "x_search",
            json!({"query": "rust lang"}),
            ToolErrorCode::ProviderUnavailable,
            "No xAI credentials",
        ),
        (
            "xai edit provider",
            "xai_video_edit",
            json!({"prompt": "make it gold", "video_url": "https://cdn.example.com/a.mp4"}),
            ToolErrorCode::ProviderUnavailable,
            "video_gen.provider",
        ),
    ];
    for (label, tool, arguments, expected_code, expected_text) in cases {
        let (status, code, body) = call(&runtime, tool, arguments);
        assert_eq!(status, DispatchStatus::Rejected, "{label}: {body}");
        assert_eq!(code, Some(expected_code), "{label}: {body}");
        assert!(
            body["error"]
                .as_str()
                .unwrap_or_default()
                .contains(expected_text),
            "{label}: {body}"
        );
    }

    let invalid_cases = [
        (
            "empty image prompt",
            "image_generate",
            json!({"prompt": " "}),
        ),
        (
            "image aspect enum",
            "image_generate",
            json!({"prompt": "x", "aspect_ratio": "wide"}),
        ),
        (
            "vision short region",
            "vision_analyze",
            json!({"image_url": "https://example.com/a.png", "question": "?", "region": [1, 2, 3]}),
        ),
        (
            "vision zero crop",
            "vision_analyze",
            json!({"image_url": "https://example.com/a.png", "question": "?", "region": [5, 5, 1, 1]}),
        ),
        (
            "speech speed range",
            "text_to_speech",
            json!({"text": "hello", "speed": 5}),
        ),
        (
            "x search both handle lists",
            "x_search",
            json!({"query": "rust", "allowed_x_handles": ["a"], "excluded_x_handles": ["b"]}),
        ),
        (
            "x search malformed date",
            "x_search",
            json!({"query": "rust", "from_date": "12/01/2026"}),
        ),
        (
            "x search future date",
            "x_search",
            json!({"query": "rust", "from_date": "2999-01-01"}),
        ),
        (
            "xai edit local path",
            "xai_video_edit",
            json!({"prompt": "gold", "video_url": "/tmp/a.mp4"}),
        ),
        (
            "xai extend zero duration",
            "xai_video_extend",
            json!({"prompt": "more", "video_url": "https://cdn.example.com/a.mp4", "duration": 0}),
        ),
    ];
    for (label, tool, arguments) in invalid_cases {
        let (status, code, body) = call(&runtime, tool, arguments);
        assert_eq!(status, DispatchStatus::Rejected, "{label}: {body}");
        assert!(
            matches!(
                code,
                Some(ToolErrorCode::InvalidArguments | ToolErrorCode::ArgumentRange)
            ),
            "{label}: {body}"
        );
    }
}
