//! Cron job model parity and monitor change-gating.
//!
//! The schedule table's expectations were produced with the pinned oracle's
//! `cron.jobs.parse_schedule` / `croniter` implementation; the next-run rows
//! mirror `cron.jobs.compute_next_run` exactly (wall clock in the pinned zone,
//! strictly next occurrence, DST folds resolved to the earliest instant after
//! the base).

use chrono::Timelike;
use hermes_agent_rs::cron::monitor::{self, notepad};
use hermes_agent_rs::cron::{
    effective_job_state, inject_context_from, next_cron_run, normalize_context_from,
    normalize_grace_minutes, normalize_jitter_seconds, normalize_repeat_value, normalize_timezone,
    parse_cron_expr, parse_schedule, pause_refusal, resume_past_oneshot_refusal, spread_holds,
    spread_offset_seconds, validate_pause_request, validate_schedule_knobs, RunStatus,
    ScheduleKind, Scheduler, Zone, INVALID_SCHEDULE_MESSAGE, MAX_JITTER_SECONDS,
    ONESHOT_GRACE_SECONDS, PAUSED_REASON_DEFAULT,
};
use hermes_agent_rs::home::ProfileHome;
use serde_json::{json, Value};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-cron-model-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn utc() -> Zone {
    Zone::Named("UTC".parse().unwrap())
}

fn named(name: &str) -> Zone {
    Zone::Named(name.parse().unwrap())
}

fn install_script(home: &ProfileHome, name: &str, body: &str) -> PathBuf {
    let dir = home.home.join("scripts");
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    path
}

fn monitor_script_name(base: &str) -> String {
    if cfg!(windows) {
        format!("{base}.cmd")
    } else {
        format!("{base}.sh")
    }
}

fn monitor_output_body(output: &str) -> String {
    if cfg!(windows) {
        format!("@echo off\r\necho {output}\r\n")
    } else {
        format!("#!/usr/bin/env bash\necho {output}\n")
    }
}

fn monitor_failure_body() -> &'static str {
    if cfg!(windows) {
        "@echo off\r\necho boom 1>&2\r\nexit /b 3\r\n"
    } else {
        "#!/usr/bin/env bash\necho boom >&2\nexit 3\n"
    }
}

fn monitor_timeout_body() -> &'static str {
    if cfg!(windows) {
        "@echo off\r\nping -n 6 127.0.0.1 >nul\r\n"
    } else {
        "#!/usr/bin/env bash\nsleep 5\n"
    }
}

fn write_jobs(home: &ProfileHome, jobs: Value) {
    let dir = home.home.join("cron");
    fs::create_dir_all(&dir).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = dir.join("jobs.json");
    fs::write(
        &path,
        serde_json::to_string_pretty(&json!({"jobs": jobs})).unwrap(),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn read_jobs(home: &ProfileHome) -> Value {
    serde_json::from_str(&fs::read_to_string(home.home.join("cron/jobs.json")).unwrap()).unwrap()
}

fn find_job(home: &ProfileHome, job_id: &str) -> Value {
    read_jobs(home)["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|job| job["id"] == job_id)
        .cloned()
        .unwrap()
}

fn job(id: &str, schedule: Value) -> Value {
    json!({
        "id": id,
        "name": id,
        "prompt": "do the thing",
        "schedule": schedule,
        "schedule_display": "test",
        "repeat": {"times": null, "completed": 0},
        "enabled": true,
        "state": "scheduled",
        "next_run_at": null,
        "last_run_at": null,
        "last_status": null,
        "last_error": null,
        "failure_streak": 0,
        "deliver": "local",
    })
}

fn parse(text: &str) -> hermes_agent_rs::cron::ParsedSchedule {
    parse_schedule(text, None, &utc()).unwrap()
}

// ── Schedule parser golden table ───────────────────────────────────────────

#[test]
fn schedule_forms_match_oracle_golden_table() {
    struct Row {
        input: &'static str,
        kind: ScheduleKind,
        expr: Option<&'static str>,
        minutes: Option<i64>,
        display: &'static str,
    }
    let rows = [
        Row {
            input: "30m",
            kind: ScheduleKind::Interval,
            expr: None,
            minutes: Some(30),
            display: "every 30m",
        },
        Row {
            input: "every 2h",
            kind: ScheduleKind::Interval,
            expr: None,
            minutes: Some(120),
            display: "every 120m",
        },
        Row {
            input: "every hour",
            kind: ScheduleKind::Interval,
            expr: None,
            minutes: Some(60),
            display: "every 60m",
        },
        Row {
            input: "every monday 9am",
            kind: ScheduleKind::Cron,
            expr: Some("0 9 * * 1"),
            minutes: None,
            display: "every monday 9am",
        },
        Row {
            input: "every monday, wednesday at 9:30pm",
            kind: ScheduleKind::Cron,
            expr: Some("30 21 * * 1,3"),
            minutes: None,
            display: "every monday, wednesday at 9:30pm",
        },
        Row {
            input: "weekdays at 9am",
            kind: ScheduleKind::Cron,
            expr: Some("0 9 * * 1-5"),
            minutes: None,
            display: "weekdays at 9am",
        },
        Row {
            input: "every day at 9am",
            kind: ScheduleKind::Cron,
            expr: Some("0 9 * * *"),
            minutes: None,
            display: "every day at 9am",
        },
        Row {
            input: "every weekend at noon",
            kind: ScheduleKind::Cron,
            expr: Some("0 12 * * 0,6"),
            minutes: None,
            display: "every weekend at noon",
        },
        Row {
            input: "everyday at midnight",
            kind: ScheduleKind::Cron,
            expr: Some("0 0 * * *"),
            minutes: None,
            display: "everyday at midnight",
        },
        Row {
            input: "every tues at 7",
            kind: ScheduleKind::Cron,
            expr: Some("0 7 * * 2"),
            minutes: None,
            display: "every tues at 7",
        },
        Row {
            input: "0 9 * * *",
            kind: ScheduleKind::Cron,
            expr: Some("0 9 * * *"),
            minutes: None,
            display: "0 9 * * *",
        },
        Row {
            input: "*/15 * * * *",
            kind: ScheduleKind::Cron,
            expr: Some("*/15 * * * *"),
            minutes: None,
            display: "*/15 * * * *",
        },
        Row {
            input: "0 9 * * MON-FRI",
            kind: ScheduleKind::Cron,
            expr: Some("0 9 * * MON-FRI"),
            minutes: None,
            display: "0 9 * * MON-FRI",
        },
        Row {
            input: "5/10 * * * *",
            kind: ScheduleKind::Cron,
            expr: Some("5/10 * * * *"),
            minutes: None,
            display: "5/10 * * * *",
        },
    ];
    for row in rows {
        let parsed = parse(row.input);
        assert_eq!(parsed.kind, row.kind, "kind for {:?}", row.input);
        assert_eq!(parsed.expr.as_deref(), row.expr, "expr for {:?}", row.input);
        assert_eq!(parsed.minutes, row.minutes, "minutes for {:?}", row.input);
        assert_eq!(parsed.display, row.display, "display for {:?}", row.input);
        let stored = parsed.to_value();
        assert_eq!(stored["kind"], json!(row.kind.as_str()));
        assert_eq!(stored["display"], json!(row.display));
        if let Some(expr) = row.expr {
            assert_eq!(stored["expr"], json!(expr));
        }
        if let Some(minutes) = row.minutes {
            assert_eq!(stored["minutes"], json!(minutes));
        }
    }

    let once = parse("2026-06-01T09:00:00");
    assert_eq!(once.kind, ScheduleKind::Once);
    assert_eq!(once.display, "once at 2026-06-01 09:00");
    let stored = once.to_value();
    assert_eq!(stored["kind"], json!("once"));
    assert_eq!(stored["display"], json!("once at 2026-06-01 09:00"));
    assert!(stored["run_at"]
        .as_str()
        .unwrap()
        .starts_with("2026-06-01T09:00:00"));

    let offset = parse("2026-06-01T09:00:00+02:00");
    assert_eq!(
        offset.run_at.as_ref().unwrap().instant,
        "2026-06-01T07:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );

    let delay = parse("in 30m");
    assert_eq!(delay.kind, ScheduleKind::Once);
    assert_eq!(delay.display, "once in 30m");
    let remaining = delay.run_at.as_ref().unwrap().instant - chrono::Utc::now();
    assert!(
        remaining > chrono::Duration::minutes(29) && remaining < chrono::Duration::minutes(31),
        "{remaining}"
    );
}

#[test]
fn schedule_refusals_match_pinned_text() {
    let error = parse_schedule("banana", None, &utc()).unwrap_err();
    assert_eq!(
        error,
        format!("Invalid schedule 'banana'. Use:{INVALID_SCHEDULE_MESSAGE}")
    );
    let expected = "Invalid duration: 'banana'. Use format like '30m', '2h', '1d', \
                    or a bare unit like 'hour' (defaults to 1).";
    assert_eq!(
        parse_schedule("every banana", None, &utc()).unwrap_err(),
        expected
    );
    assert_eq!(
        parse_schedule("every monday", None, &utc()).unwrap_err(),
        "Invalid duration: 'monday'. Use format like '30m', '2h', '1d', \
         or a bare unit like 'hour' (defaults to 1)."
    );
    assert_eq!(
        parse_schedule("in banana", None, &utc()).unwrap_err(),
        "Invalid duration 'banana' after 'in '. Use e.g. 'in 30m', 'in 2h'."
    );
    let timestamp = parse_schedule("2026-13-40T99:00:00", None, &utc()).unwrap_err();
    assert!(
        timestamp.starts_with("Invalid timestamp '2026-13-40T99:00:00': "),
        "{timestamp}"
    );
    let cron = parse_schedule("61 9 * * *", None, &utc()).unwrap_err();
    assert!(
        cron.starts_with("Invalid cron expression '61 9 * * *': "),
        "{cron}"
    );
    assert!(cron.contains("out of range"), "{cron}");
    let step = parse_schedule("*/0 * * * *", None, &utc()).unwrap_err();
    assert!(
        step.starts_with("Invalid cron expression '*/0 * * * *': "),
        "{step}"
    );
}

#[test]
fn timezone_pinning_matches_oracle() {
    assert_eq!(
        normalize_timezone(Some("Asia/Hong_Kong"))
            .unwrap()
            .as_deref(),
        Some("Asia/Hong_Kong")
    );
    assert_eq!(normalize_timezone(None).unwrap(), None);
    assert_eq!(normalize_timezone(Some("  ")).unwrap(), None);
    assert_eq!(
        normalize_timezone(Some("Mars/Olympus")).unwrap_err(),
        "Unknown timezone 'Mars/Olympus'. Use an IANA key from \
         `zoneinfo.available_timezones()`, e.g. 'Asia/Hong_Kong'."
    );

    let hong_kong = named("Asia/Hong_Kong");
    let pinned = parse_schedule("2026-06-01T09:00:00", Some("Asia/Hong_Kong"), &utc()).unwrap();
    let run_at = pinned.run_at.as_ref().unwrap();
    assert_eq!(
        run_at.instant,
        "2026-06-01T01:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap(),
        "offset-less timestamps are the pinned zone's wall clock"
    );
    assert!(run_at.formatted.ends_with("+08:00"), "{}", run_at.formatted);

    let inherited = parse_schedule("2026-06-01T09:00:00", None, &hong_kong).unwrap();
    assert_eq!(
        inherited.run_at.as_ref().unwrap().instant,
        "2026-06-01T01:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );

    // A recurring cron job is scheduled on the PINNED zone's wall clock.
    let cron = parse_schedule("0 9 * * 1", Some("Asia/Hong_Kong"), &utc()).unwrap();
    let next = cron
        .next_run_after(
            "2026-12-14T01:00:00Z".parse().unwrap(),
            Some("Asia/Hong_Kong"),
            &utc(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(next, "2026-12-21T09:00:00+08:00");
}

#[test]
fn cron_next_run_matches_oracle_golden_table() {
    let cases: &[(&str, &str, &str, &str)] = &[
        (
            "0 9 * * *",
            "2026-12-14T12:00:00Z",
            "America/New_York",
            "2026-12-14T09:00:00-05:00",
        ),
        (
            "0 9 * * *",
            "2026-12-14T14:00:00Z",
            "America/New_York",
            "2026-12-15T09:00:00-05:00",
        ),
        (
            "*/15 * * * *",
            "2026-12-14T12:07:30Z",
            "UTC",
            "2026-12-14T12:15:00+00:00",
        ),
        (
            "0 9 * * MON-FRI",
            "2026-12-19T12:00:00Z",
            "UTC",
            "2026-12-21T09:00:00+00:00",
        ),
        (
            "30 4 1 * *",
            "2026-12-14T12:00:00Z",
            "UTC",
            "2027-01-01T04:30:00+00:00",
        ),
        (
            "0 0 29 2 *",
            "2026-03-01T00:00:00Z",
            "UTC",
            "2028-02-29T00:00:00+00:00",
        ),
        (
            "0 9 * * 1",
            "2026-12-14T01:00:00Z",
            "Asia/Hong_Kong",
            "2026-12-21T09:00:00+08:00",
        ),
        (
            "15 14 1 * *",
            "2026-12-14T12:00:00Z",
            "Asia/Tokyo",
            "2027-01-01T14:15:00+09:00",
        ),
        (
            "0 9 * * *",
            "2026-03-08T06:00:00Z",
            "America/New_York",
            "2026-03-08T09:00:00-04:00",
        ),
        (
            "0 9 * * *",
            "2026-11-01T13:00:00Z",
            "America/New_York",
            "2026-11-01T09:00:00-05:00",
        ),
        (
            "0 0 1 1 *",
            "2026-12-31T23:59:00Z",
            "UTC",
            "2027-01-01T00:00:00+00:00",
        ),
        (
            "5/10 * * * *",
            "2026-12-14T12:07:00Z",
            "UTC",
            "2026-12-14T12:15:00+00:00",
        ),
    ];
    for (expr, after, zone, expected) in cases {
        let parsed = parse_schedule(expr, Some(zone), &utc()).unwrap();
        let next = parsed
            .next_run_after(after.parse().unwrap(), Some(zone), &utc())
            .unwrap()
            .unwrap();
        assert_eq!(next, *expected, "{expr} after {after} in {zone}");
        let instant = next_cron_run(expr, after.parse().unwrap(), &named(zone))
            .unwrap()
            .unwrap();
        assert_eq!(
            instant,
            expected
                .parse::<chrono::DateTime<chrono::FixedOffset>>()
                .unwrap()
        );
    }

    // croniter's default six-field form puts SECONDS last.
    let six = parse("*/5 * * * * 15");
    assert_eq!(six.expr.as_deref(), Some("*/5 * * * * 15"));
    let next = six
        .next_run_after("2026-12-14T12:00:00Z".parse().unwrap(), None, &utc())
        .unwrap()
        .unwrap();
    assert_eq!(next, "2026-12-14T12:00:15+00:00");

    // Day-of-month and day-of-week are OR-ed when both are restricted.
    let either = parse_cron_expr("0 0 13 * 5").unwrap();
    let next = either
        .next_after("2026-12-04T00:00:00Z".parse().unwrap(), &utc())
        .unwrap();
    assert_eq!(
        next,
        "2026-12-11T00:00:00Z"
            .parse::<chrono::DateTime<chrono::Utc>>()
            .unwrap()
    );
}

#[test]
fn repeat_normalization_matches_oracle() {
    let cases = [
        (None, None),
        (Some(json!(0)), None),
        (Some(json!(-3)), None),
        (Some(json!(1)), Some(1)),
        (Some(json!(3)), Some(3)),
        (Some(json!("forever")), None),
        (Some(json!("infinite")), None),
        (Some(json!("inf")), None),
        (Some(json!("none")), None),
        (Some(json!("")), None),
        (Some(json!("once")), Some(1)),
        (Some(json!("one")), Some(1)),
        (Some(json!("1x")), Some(1)),
        (Some(json!("3")), Some(3)),
    ];
    for (input, expected) in cases {
        assert_eq!(
            normalize_repeat_value(input.as_ref()).unwrap(),
            expected,
            "{input:?}"
        );
    }
    assert_eq!(
        normalize_repeat_value(Some(&json!("x"))).unwrap_err(),
        "Invalid repeat value 'x': use an integer, 'forever', or 'once'."
    );
}

#[test]
fn pause_state_and_reasons_match_oracle() {
    let mut job = job(
        "abcdef012345",
        json!({"kind": "interval", "minutes": 30, "display": "every 30m"}),
    );
    assert_eq!(effective_job_state(job.as_object().unwrap()), "scheduled");

    job["enabled"] = json!(false);
    job["state"] = json!("paused");
    job["paused_at"] = json!("2026-12-14T12:00:00+00:00");
    assert_eq!(effective_job_state(job.as_object().unwrap()), "paused");

    job["paused_reason"] = json!("waiting on approval");
    assert_eq!(effective_job_state(job.as_object().unwrap()), "paused");

    // enabled=true is authoritative: never claim paused.
    job["enabled"] = json!(true);
    assert_eq!(effective_job_state(job.as_object().unwrap()), "scheduled");

    job["state"] = json!("completed");
    assert_eq!(effective_job_state(job.as_object().unwrap()), "completed");

    assert_eq!(
        validate_pause_request(true, None).unwrap().as_deref(),
        Some(PAUSED_REASON_DEFAULT)
    );
    assert_eq!(
        validate_pause_request(true, Some(&json!("  maintenance  ")))
            .unwrap()
            .as_deref(),
        Some("maintenance")
    );
    assert_eq!(validate_pause_request(false, None).unwrap(), None);
    assert_eq!(
        validate_pause_request(false, Some(&json!("why"))).unwrap_err(),
        "paused_reason requires paused=True."
    );
    assert_eq!(
        validate_pause_request(true, Some(&json!(3))).unwrap_err(),
        "paused_reason must be a string."
    );

    assert_eq!(
        pause_refusal("Nightly"),
        "Cannot pause 'Nightly': it has finished and has no scheduled runs left."
    );
    assert_eq!(
        resume_past_oneshot_refusal("2026-01-01T00:00:00", false),
        format!(
            "Cannot resume: one-shot time 2026-01-01T00:00:00 is in the past \
             (grace window: {ONESHOT_GRACE_SECONDS}s) and will never fire."
        )
    );
}

#[test]
fn schedule_knob_validation_matches_oracle() {
    assert_eq!(normalize_grace_minutes(None).unwrap(), None);
    assert_eq!(normalize_grace_minutes(Some(&json!(0))).unwrap(), Some(0));
    assert_eq!(
        normalize_grace_minutes(Some(&json!(1440))).unwrap(),
        Some(1440)
    );
    assert_eq!(
        normalize_grace_minutes(Some(&json!(true))).unwrap_err(),
        "grace_minutes must be a whole number of minutes (0 = never catch up), \
         not a boolean."
    );
    assert_eq!(
        normalize_grace_minutes(Some(&json!("abc"))).unwrap_err(),
        "grace_minutes must be a whole number of minutes, not 'abc'."
    );
    assert_eq!(
        normalize_grace_minutes(Some(&json!(1.5))).unwrap_err(),
        "grace_minutes must be a whole number of minutes, not 1.5."
    );
    assert_eq!(
        normalize_grace_minutes(Some(&json!(1441))).unwrap_err(),
        "grace_minutes must be between 0 and 1440 (0 = never catch up), got 1441."
    );
    assert_eq!(
        validate_schedule_knobs("interval", None, Some(&json!(5))).unwrap_err(),
        "grace_minutes only applies to cron schedules (a fixed wall clock that can be \
         missed); this job's schedule kind is 'interval'."
    );
    validate_schedule_knobs("cron", None, Some(&json!(5))).unwrap();
}

#[test]
fn jitter_seconds_normalization_matches_oracle() {
    assert_eq!(MAX_JITTER_SECONDS, 3600);
    for empty in [
        None,
        Some(json!("")),
        Some(json!("  ")),
        Some(json!(0)),
        Some(json!("0")),
    ] {
        assert_eq!(normalize_jitter_seconds(empty.as_ref()).unwrap(), None);
    }
    for (value, expected) in [
        (json!(1), 1),
        (json!(3600), 3600),
        (json!("120"), 120),
        (json!(45.0), 45),
    ] {
        assert_eq!(
            normalize_jitter_seconds(Some(&value)).unwrap(),
            Some(expected)
        );
    }
    assert_eq!(
        normalize_jitter_seconds(Some(&json!(true))).unwrap_err(),
        "jitter_seconds must be a whole number of seconds, not a boolean."
    );
    assert_eq!(
        normalize_jitter_seconds(Some(&json!("5m"))).unwrap_err(),
        "jitter_seconds must be a whole number of seconds, not '5m'."
    );
    assert_eq!(
        normalize_jitter_seconds(Some(&json!(1.5))).unwrap_err(),
        "jitter_seconds must be a whole number of seconds, not 1.5."
    );
    assert_eq!(
        normalize_jitter_seconds(Some(&json!(3601))).unwrap_err(),
        "jitter_seconds must be between 0 and 3600 (0 = no jitter), got 3601."
    );
    assert_eq!(
        normalize_jitter_seconds(Some(&json!(-1))).unwrap_err(),
        "jitter_seconds must be between 0 and 3600 (0 = no jitter), got -1."
    );
}

fn jitter_job(id: &str, expr: &str, instant: &str, jitter: i64) -> Value {
    let mut value = job(id, json!({"kind": "cron", "expr": expr, "display": expr}));
    value["timezone"] = json!("UTC");
    value["next_run_at"] = json!(instant);
    value["jitter_seconds"] = json!(jitter);
    value
}

#[test]
fn spread_offset_is_deterministic_bounded_and_late_only() {
    let home = temp_home("spread");
    let slot = "2026-12-17T09:00:00+00:00";
    let mut offsets = Vec::new();
    for index in 0..8 {
        let value = jitter_job(&format!("spread-{index}"), "0 9 * * *", slot, 300);
        let map = value.as_object().unwrap();
        let offset = spread_offset_seconds(&home, map, slot);
        assert!((0..=300).contains(&offset), "{offset}");
        assert_eq!(offset, spread_offset_seconds(&home, map, slot));
        offsets.push(offset);
    }
    assert!(offsets.iter().any(|offset| *offset > 0));
    assert_eq!(
        offsets
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            > 1,
        true
    );
    // The salt is persisted with owner-only permissions and reused across calls.
    let salt = home.home.join("cron/spread_salt");
    assert_eq!(fs::read_to_string(&salt).unwrap().trim().len(), 32);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&salt).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // Offset is keyed on the canonical UTC instant, not the input offset spelling.
    let value = jitter_job("canonical", "0 9 * * *", "2026-12-17T04:00:00-05:00", 300);
    let map = value.as_object().unwrap();
    assert_eq!(
        spread_offset_seconds(&home, map, "2026-12-17T04:00:00-05:00"),
        spread_offset_seconds(&home, map, slot)
    );

    // Short cadence clamps the offset to grace - 60s (1m cadence => 60s bound).
    let every_minute = jitter_job("minute", "* * * * *", slot, 3600);
    assert!(spread_offset_seconds(&home, every_minute.as_object().unwrap(), slot) <= 60);
    // Irregular cadence gets half the anchored gap: 0,5 * * * * at 09:00 => 5m gap => 90s cap.
    let irregular = jitter_job("irregular", "0,5 * * * *", slot, 3600);
    assert!(spread_offset_seconds(&home, irregular.as_object().unwrap(), slot) <= 90);

    // Opt-out, one-shots, intervals and manual fires never spread.
    for mut value in [
        jitter_job("zero", "0 9 * * *", slot, 0),
        jitter_job("once", "0 9 * * *", slot, 300),
        jitter_job("interval", "0 9 * * *", slot, 300),
        jitter_job("manual", "0 9 * * *", slot, 300),
    ] {
        match value["id"].as_str().unwrap() {
            "zero" => {}
            "once" => {
                value["schedule"] = json!({"kind": "once", "run_at": slot, "display": "once"})
            }
            "interval" => {
                value["schedule"] =
                    json!({"kind": "interval", "minutes": 60, "display": "every 60m"})
            }
            "manual" => value["manual_run_at"] = json!(slot),
            _ => unreachable!(),
        }
        assert_eq!(
            spread_offset_seconds(&home, value.as_object().unwrap(), slot),
            0,
            "{value}"
        );
    }

    // spread_holds uses elapsed UTC time: across the 2026-11-01 NY DST rollback,
    // 01:59 EDT -> 01:00:30 EST is +90 real seconds.
    let dst = jitter_job("dst-job", "0 2 * * *", "2026-11-01T01:59:00-04:00", 60);
    let dst_map = dst.as_object().unwrap();
    let due = chrono::DateTime::parse_from_rfc3339("2026-11-01T01:59:00-04:00")
        .unwrap()
        .with_timezone(&chrono::Utc);
    let now = chrono::DateTime::parse_from_rfc3339("2026-11-01T01:00:30-05:00")
        .unwrap()
        .with_timezone(&chrono::Utc);
    assert_eq!(now.signed_duration_since(due).num_seconds(), 90);
    assert!(!spread_holds(&home, dst_map, due, now));
}

#[test]
fn scheduler_holds_jittered_cron_until_offset_and_keeps_once_exact() {
    let home = temp_home("jitter-tick");
    install_script(&home, "ok.sh", "#!/usr/bin/env bash\necho jittered\n");
    let slot = (chrono::Utc::now() + chrono::Duration::minutes(5))
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let slot_text = slot.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let mut chosen = None;
    for index in 0..64 {
        let mut value = jitter_job(&format!("tick-{index}"), "* * * * *", &slot_text, 300);
        value["script"] = json!("ok.sh");
        value["no_agent"] = json!(true);
        let map = value.as_object().unwrap();
        let offset = spread_offset_seconds(&home, map, &slot_text);
        if offset > 0 {
            chosen = Some((value, offset));
            break;
        }
    }
    let (cron_job, offset) = chosen.expect("one of 64 ids has a nonzero spread offset");
    write_jobs(&home, json!([cron_job]));

    let scheduler = Scheduler::new(home.clone());
    let held = scheduler
        .tick(slot + chrono::Duration::seconds(offset - 1))
        .unwrap();
    assert_eq!(
        held.fired, 0,
        "job fired before its spread offset: {held:?}"
    );
    let fired = scheduler
        .tick(slot + chrono::Duration::seconds(offset))
        .unwrap();
    assert_eq!(fired.fired, 1, "{fired:?}");
    assert_eq!(fired.runs[0].status, RunStatus::Ok);

    // One-shot reminders stay exact even with jitter_seconds set.
    let once_home = temp_home("jitter-once");
    install_script(&once_home, "ok.sh", "#!/usr/bin/env bash\necho once\n");
    let once_slot = (chrono::Utc::now() + chrono::Duration::minutes(5))
        .with_second(0)
        .unwrap()
        .with_nanosecond(0)
        .unwrap();
    let once_text = once_slot.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
    let mut once = job(
        "once-jitter",
        json!({"kind": "once", "run_at": once_text, "display": "once"}),
    );
    once["script"] = json!("ok.sh");
    once["no_agent"] = json!(true);
    once["timezone"] = json!("UTC");
    once["next_run_at"] = json!(once_text);
    once["jitter_seconds"] = json!(300);
    write_jobs(&once_home, json!([once]));
    let once_scheduler = Scheduler::new(once_home);
    assert_eq!(once_scheduler.tick(once_slot).unwrap().fired, 1);
}

#[test]
fn context_from_normalization_and_continuity_injection() {
    assert_eq!(normalize_context_from(None), None);
    assert_eq!(
        normalize_context_from(Some(&json!("abc"))),
        Some(vec!["abc".to_owned()])
    );
    assert_eq!(
        normalize_context_from(Some(&json!([" a ", "", "b"]))),
        Some(vec!["a".to_owned(), "b".to_owned()])
    );
    assert_eq!(normalize_context_from(Some(&json!(3))), None);

    let home = temp_home("context");
    let mut job = job(
        "abcdef012345",
        json!({"kind": "interval", "minutes": 30, "display": "every 30m"}),
    );
    job["context_from"] = json!(["self"]);
    let archive = home
        .home
        .join("cron/output/abcdef012345/20261214T120000.md");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    fs::write(
        &archive,
        "# Cron Job: nightly\n\n**Status:** ok\n\n---\n\n## Response\n\nPrevious body.\n",
    )
    .unwrap();
    let (prompt, injected) =
        inject_context_from(&home, job.as_object().unwrap(), "Write today's digest.");
    assert!(injected);
    assert!(
        prompt.starts_with("## Your previous run's output"),
        "{prompt}"
    );
    assert!(prompt.contains("for continuity"), "{prompt}");
    assert!(prompt.contains("Previous body."), "{prompt}");
    assert!(prompt.ends_with("Write today's digest."), "{prompt}");

    // Upstream job heading.
    let upstream = home
        .home
        .join("cron/output/012345abcdef/20261214T120000.md");
    fs::create_dir_all(upstream.parent().unwrap()).unwrap();
    fs::write(&upstream, "# Cron Job: upstream\n\n---\n\nUpstream body.\n").unwrap();
    job["context_from"] = json!(["012345abcdef"]);
    let (prompt, injected) = inject_context_from(&home, job.as_object().unwrap(), "Analyze.");
    assert!(injected);
    assert!(
        prompt.starts_with("## Output from job '012345abcdef'"),
        "{prompt}"
    );
    assert!(prompt.contains("Upstream body."), "{prompt}");

    // Silent archives are skipped, not injected as prompt noise.
    fs::write(
        &upstream,
        "# Cron Job: upstream\n\n**Status:** no_change (agent run suppressed)\n",
    )
    .unwrap();
    let (prompt, injected) = inject_context_from(&home, job.as_object().unwrap(), "Analyze.");
    assert!(!injected);
    assert_eq!(prompt, "Analyze.");

    // `[SILENT]` responses are skipped.
    fs::write(
        &upstream,
        "# Cron Job: upstream\n\n---\n\n## Response\n\n[SILENT]\n",
    )
    .unwrap();
    let (_, injected) = inject_context_from(&home, job.as_object().unwrap(), "Analyze.");
    assert!(!injected);

    // Oversized context is clipped head+tail.
    let long = "x".repeat(10_000);
    fs::write(
        &upstream,
        format!("# Cron Job: upstream\n\n---\n\n## Response\n\n{long}\n"),
    )
    .unwrap();
    let (prompt, injected) = inject_context_from(&home, job.as_object().unwrap(), "Analyze.");
    assert!(injected);
    assert!(
        prompt.contains("[... 2000 chars omitted ...]"),
        "{}",
        &prompt[..200]
    );
}

// ── Scheduler: cron firing and once retirement ─────────────────────────────

#[test]
fn cron_job_fires_once_and_advances_to_next_occurrence() {
    let home = temp_home("cron-tick");
    install_script(&home, "ok.sh", "#!/usr/bin/env bash\necho scheduled\n");
    // Bookkeeping finalizes against the real clock, so anchor the simulated
    // tick to "just now" rather than a fixed calendar instant.
    let now = chrono::Utc::now();
    let mut cron_job = job(
        "aaaaaaaaaaaa",
        json!({"kind": "cron", "expr": "*/5 * * * *", "display": "*/5 * * * *"}),
    );
    cron_job["script"] = json!("ok.sh");
    cron_job["no_agent"] = json!(true);
    cron_job["timezone"] = json!("UTC");
    cron_job["next_run_at"] =
        json!((now - chrono::Duration::minutes(6))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    write_jobs(&home, json!([cron_job]));

    let scheduler = Scheduler::new(home.clone());
    let report = scheduler.tick(now).unwrap();
    assert_eq!(report.fired, 1, "{report:?}");
    assert_eq!(report.runs[0].status, RunStatus::Ok);
    assert_eq!(
        report.runs[0].delivery_payload.as_deref(),
        Some("scheduled")
    );

    let stored = find_job(&home, "aaaaaaaaaaaa");
    assert_eq!(stored["last_status"], json!("ok"));
    assert_eq!(stored["repeat"]["completed"], json!(1));
    let next: chrono::DateTime<chrono::Utc> =
        stored["next_run_at"].as_str().unwrap().parse().unwrap();
    assert!(next > now, "next_run_at did not advance: {next} <= {now}");
    assert_eq!(next.second(), 0, "cron occurrence is whole-minute");
    assert_eq!(
        next.minute() % 5,
        0,
        "cron occurrence is on the */5 lattice"
    );

    // Same instant again: the claim already advanced past this slot.
    let second = scheduler.tick(now).unwrap();
    assert_eq!(second.fired, 0);
}

#[test]
fn one_shot_retires_after_one_fire_even_with_repeat_budget() {
    let home = temp_home("once-retire");
    install_script(&home, "ok.sh", "#!/usr/bin/env bash\necho once\n");
    let mut once = job(
        "bbbbbbbbbbbb",
        json!({
            "kind": "once",
            "run_at": "2026-12-14T12:00:00+00:00",
            "display": "once at 2026-12-14 12:00"
        }),
    );
    once["script"] = json!("ok.sh");
    once["no_agent"] = json!(true);
    once["timezone"] = json!("UTC");
    once["repeat"] = json!({"times": 3, "completed": 0});
    once["next_run_at"] = json!("2026-12-14T12:00:00+00:00");
    write_jobs(&home, json!([once]));

    let scheduler = Scheduler::new(home.clone());
    let now: chrono::DateTime<chrono::Utc> = "2026-12-14T12:00:30Z".parse().unwrap();
    assert_eq!(scheduler.tick(now).unwrap().fired, 1);
    let stored = find_job(&home, "bbbbbbbbbbbb");
    assert_eq!(stored["state"], json!("completed"));
    assert_eq!(stored["enabled"], json!(false));
    assert!(stored["next_run_at"].is_null());
}

// ── Monitor change-gating ──────────────────────────────────────────────────

fn monitor_job(id: &str, extra: Value) -> Value {
    let mut value = job(
        id,
        json!({"kind": "interval", "minutes": 60, "display": "every 60m"}),
    );
    if let Some(object) = value.as_object_mut() {
        for (key, item) in extra.as_object().unwrap() {
            object.insert(key.clone(), item.clone());
        }
    }
    value
}

#[test]
fn monitor_script_gates_on_change_and_persists_state() {
    let home = temp_home("monitor-script");
    let script_name = monitor_script_name("probe");
    let script = install_script(&home, &script_name, &monitor_output_body("alpha"));
    let monitor = monitor_job("cccccccccccc", json!({"monitor_script": script_name}));
    write_jobs(&home, json!([monitor]));

    let first = monitor::check_monitor(&home, monitor.as_object().unwrap());
    assert!(first.ok, "{first:?}");
    assert!(first.changed);
    assert!(first.first_run);
    let block = first.context_block.as_deref().unwrap();
    assert!(
        block.starts_with("## Monitor Baseline (first run)"),
        "{block}"
    );
    assert!(block.contains("### Current output"), "{block}");
    assert!(block.contains("alpha"), "{block}");

    let snapshot = home
        .home
        .join("cron/output/cccccccccccc/monitor_last_output.txt");
    assert_eq!(fs::read_to_string(&snapshot).unwrap(), "alpha");
    let stored = find_job(&home, "cccccccccccc");
    assert_eq!(
        stored["monitor_state"]["last_output_hash"],
        json!(monitor::hash_monitor_output("alpha"))
    );
    assert!(stored["monitor_state"]["last_changed_at"].is_string());

    // Unchanged output: silent no_change, no context block, state untouched.
    let job_now = find_job(&home, "cccccccccccc");
    let second = monitor::check_monitor(&home, job_now.as_object().unwrap());
    assert!(second.ok && !second.changed, "{second:?}");
    assert!(second.context_block.is_none());

    // Changed output: a diff plus the new output.
    fs::write(&script, monitor_output_body("beta")).unwrap();
    let job_now = find_job(&home, "cccccccccccc");
    let third = monitor::check_monitor(&home, job_now.as_object().unwrap());
    assert!(third.ok && third.changed, "{third:?}");
    let block = third.context_block.as_deref().unwrap();
    assert!(block.starts_with("## MONITOR CHANGE DETECTED"), "{block}");
    assert!(block.contains("### Diff (previous → current)"), "{block}");
    assert!(block.contains("-alpha"), "{block}");
    assert!(block.contains("+beta"), "{block}");
    assert_eq!(
        fs::read_to_string(&snapshot).unwrap(),
        "beta",
        "detection time is the state boundary"
    );

    // Source failure is an error, never a change; the stored hash survives.
    fs::write(&script, monitor_failure_body()).unwrap();
    let job_now = find_job(&home, "cccccccccccc");
    let failed = monitor::check_monitor(&home, job_now.as_object().unwrap());
    assert!(!failed.ok, "{failed:?}");
    assert!(!failed.changed);
    let error = failed.error.as_deref().unwrap();
    assert!(error.contains("Script exited with code 3"), "{error}");
    assert!(error.contains("boom"), "{error}");
    assert_eq!(
        find_job(&home, "cccccccccccc")["monitor_state"]["last_output_hash"],
        json!(monitor::hash_monitor_output("beta"))
    );
    assert_eq!(fs::read_to_string(&snapshot).unwrap(), "beta");
}

#[test]
fn monitor_script_timeout_produces_an_alert() {
    let home = temp_home("monitor-timeout");
    let script_name = monitor_script_name("slow");
    install_script(&home, &script_name, monitor_timeout_body());
    let monitor = monitor_job(
        "dddddddddddd",
        json!({"monitor_script": script_name, "timeout_seconds": 1}),
    );
    write_jobs(&home, json!([monitor]));

    let started = Instant::now();
    let outcome = monitor::check_monitor(&home, monitor.as_object().unwrap());
    assert!(started.elapsed() < Duration::from_secs(4));
    assert!(!outcome.ok, "{outcome:?}");
    let error = outcome.error.as_deref().unwrap();
    assert!(error.starts_with("Script timed out after 1s:"), "{error}");

    let alert = monitor::failure_alert("watchdog", error, &utc());
    assert!(
        alert.starts_with("⚠ Cron monitor 'watchdog' source failed"),
        "{alert}"
    );
    assert!(alert.contains(error), "{alert}");
    assert!(alert.contains("Time: "), "{alert}");
}

#[test]
fn monitor_url_gates_on_body_changes() {
    let home = temp_home("monitor-url");
    fs::write(
        home.config_path(),
        "security:\n  allow_private_urls: true\n",
    )
    .unwrap();
    let body = Arc::new(Mutex::new("v1\n".to_owned()));
    let stop = Arc::new(AtomicBool::new(false));
    let (port, server) = spawn_http_server(body.clone(), stop.clone());

    let monitor = monitor_job(
        "eeeeeeeeeeee",
        json!({"monitor_url": format!("http://127.0.0.1:{port}/feed")}),
    );
    write_jobs(&home, json!([monitor]));

    let first = monitor::check_monitor(&home, monitor.as_object().unwrap());
    assert!(first.ok && first.changed && first.first_run, "{first:?}");
    assert!(first.context_block.as_deref().unwrap().contains("v1"));

    let job_now = find_job(&home, "eeeeeeeeeeee");
    let second = monitor::check_monitor(&home, job_now.as_object().unwrap());
    assert!(second.ok && !second.changed, "{second:?}");

    *body.lock().unwrap() = "v2\n".to_owned();
    let job_now = find_job(&home, "eeeeeeeeeeee");
    let third = monitor::check_monitor(&home, job_now.as_object().unwrap());
    assert!(third.ok && third.changed, "{third:?}");
    let block = third.context_block.as_deref().unwrap();
    assert!(block.contains("-v1"), "{block}");
    assert!(block.contains("+v2"), "{block}");

    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn monitor_url_rejects_private_destinations_by_default() {
    let home = temp_home("monitor-url-blocked");
    let stop = Arc::new(AtomicBool::new(false));
    let (port, server) = spawn_http_server(Arc::new(Mutex::new(String::new())), stop.clone());
    let monitor = monitor_job(
        "ffffffffffff",
        json!({"monitor_url": format!("http://127.0.0.1:{port}/")}),
    );
    write_jobs(&home, json!([monitor]));
    let outcome = monitor::check_monitor(&home, monitor.as_object().unwrap());
    assert!(!outcome.ok);
    assert_eq!(
        outcome.error.as_deref().unwrap(),
        "monitor_url blocked: private/internal or unsafe destination \
         (intranet monitors need security.allow_private_urls: true)"
    );
    stop.store(true, Ordering::Relaxed);
    let _ = server.join();
}

#[test]
fn monitor_unchanged_suppresses_the_agent_run_in_the_scheduler() {
    let home = temp_home("monitor-scheduler");
    let script_name = monitor_script_name("probe");
    install_script(&home, &script_name, &monitor_output_body("steady"));
    let now = chrono::Utc::now();
    let mut monitor = monitor_job("999999999999", json!({"monitor_script": script_name}));
    monitor["next_run_at"] =
        json!((now - chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    monitor["timezone"] = json!("UTC");
    monitor["prompt"] = json!("Summarize the change.");
    write_jobs(&home, json!([monitor]));

    let scheduler = Scheduler::new(home.clone());
    let first = scheduler.tick(now).unwrap();
    assert_eq!(first.fired, 1);
    assert_eq!(first.runs[0].status, RunStatus::Error);
    assert!(
        first.runs[0]
            .error
            .as_deref()
            .unwrap()
            .contains("No provider route is configured"),
        "{:?}",
        first.runs[0].error
    );

    // The next interval tick sees the same source output: a silent success,
    // with no provider call and no delivery payload.
    let later = now + chrono::Duration::minutes(61);
    let second = scheduler.tick(later).unwrap();
    assert_eq!(second.fired, 1);
    assert_eq!(second.runs[0].status, RunStatus::Ok);
    assert!(second.runs[0].silent);
    assert!(second.runs[0].delivery_payload.is_none());
    assert!(second.runs[0].error.is_none());
}

// ── Notepad ────────────────────────────────────────────────────────────────

#[test]
fn notepad_round_trips_and_enforces_caps() {
    let home = temp_home("notepad");
    assert_eq!(notepad::render_section(&home, "job1"), "");
    assert_eq!(notepad::clear_notepad(&home, "job1"), 0);

    let note = notepad::set_note(&home, "job1", "cursor", "123").unwrap();
    assert_eq!(note.key, "cursor");
    assert_eq!(
        notepad::get_note(&home, "job1", "cursor").as_deref(),
        Some("123")
    );
    notepad::set_note(&home, "job1", "alpha", "first").unwrap();
    let keys: Vec<String> = notepad::list_notes(&home, "job1")
        .into_iter()
        .map(|note| note.key)
        .collect();
    assert_eq!(keys, vec!["alpha".to_owned(), "cursor".to_owned()]);

    let rendered = notepad::render_section(&home, "job1");
    assert!(
        rendered.starts_with("## Job notepad (persistent across runs)"),
        "{rendered}"
    );
    assert!(rendered.contains("- cursor: 123"), "{rendered}");
    assert!(rendered.ends_with("\n\n"), "{rendered:?}");

    assert_eq!(
        notepad::set_note(&home, "job1", &"k".repeat(129), "v").unwrap_err(),
        "key too long (max 128 characters)"
    );
    assert_eq!(
        notepad::set_note(&home, "job1", "big", &"v".repeat(16 * 1024 + 1)).unwrap_err(),
        "value too large (max 16384 bytes per key)"
    );
    let fill = "v".repeat(15_000);
    for index in 0..4 {
        notepad::set_note(&home, "job1", &format!("filler{index}"), &fill).unwrap();
    }
    let error = notepad::set_note(&home, "job1", "overflow", &fill).unwrap_err();
    assert!(
        error.starts_with("notepad full: job 'job1' would exceed 65536 bytes"),
        "{error}"
    );

    assert!(notepad::delete_note(&home, "job1", "cursor"));
    assert!(!notepad::delete_note(&home, "job1", "cursor"));
    assert_eq!(notepad::clear_notepad(&home, "job1"), 5);
    assert!(notepad::list_notes(&home, "job1").is_empty());
}

// ── Local HTTP fixture ─────────────────────────────────────────────────────

fn spawn_http_server(
    body: Arc<Mutex<String>>,
    stop: Arc<AtomicBool>,
) -> (u16, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let handle = thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut request = [0u8; 4096];
                    let _ = stream.read(&mut request);
                    let body = body.lock().unwrap().clone();
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
    });
    (port, handle)
}
