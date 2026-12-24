//! Ownership leases, missed-run recovery, retry policy, delivery payloads and
//! the worker bootstrap seam.
//!
//! Fixtures live in temp profile homes and use fixed clocks wherever the
//! behaviour is time-dependent. Nothing here spawns a scheduler daemon or
//! touches the network; the sole subprocess is a short-lived native shell
//! command, used to obtain a pid that is provably gone.

use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, TimeZone, Utc};
use hermes_agent_rs::cron::delivery::{
    delivery_verification_updates, is_reconnect_only, live_rejection_is_queueable,
    plan_live_reconnect_queue, queue_live_reconnect, LiveReconnectAttempt,
};
use hermes_agent_rs::cron::{
    build_delivery_payload, current_boot_id, policy_for_job, turn_verdict, DeliveryError,
    DeliveryTarget, DeterministicWorker, Job, JobWorker, MediaKind, OwnershipClaim, RetryAttempt,
    RetryDecision, RetryPolicy, RunRecord, RunStatus, RunTrigger, Scheduler, TurnVerdict,
    WorkerEnv, INCIDENT_MISSED_RUN, OWNER_LEASE_SECONDS,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::CancelToken;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-cron-delivery-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    set_mode(&root, 0o700);
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) {}

fn write_private_json(path: &Path, value: &Value) {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent).unwrap();
    set_mode(parent, 0o700);
    fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    set_mode(path, 0o600);
}

fn write_jobs(home: &ProfileHome, jobs: Value) {
    write_private_json(&home.home.join("cron/jobs.json"), &json!({"jobs": jobs}));
}

fn read_jobs(home: &ProfileHome) -> Value {
    serde_json::from_str(&fs::read_to_string(home.home.join("cron/jobs.json")).unwrap()).unwrap()
}

#[derive(Deserialize)]
struct Ledger {
    executions: Vec<RunRecord>,
}

fn write_executions(home: &ProfileHome, records: &[RunRecord]) {
    write_private_json(
        &home.home.join("cron/executions.json"),
        &json!({"executions": records}),
    );
}

fn read_executions(home: &ProfileHome) -> Vec<RunRecord> {
    let Ok(text) = fs::read_to_string(home.home.join("cron/executions.json")) else {
        return Vec::new();
    };
    serde_json::from_str::<Ledger>(&text).unwrap().executions
}

fn iso(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, false)
}

fn dead_pid() -> u32 {
    #[cfg(unix)]
    {
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }
    #[cfg(windows)]
    {
        // 0 is never a live process in `process_alive` and cannot be reused by a parallel
        // nextest process, unlike a freshly exited `cmd /C exit` PID on Windows.
        0
    }
}

fn write_owner(home: &ProfileHome, pid: u32, boot_id: &str, heartbeat_at: DateTime<Utc>) {
    write_private_json(
        &home.home.join("cron/owner.json"),
        &json!({
            "owner": {
                "instance_id": "previous-owner",
                "boot_id": boot_id,
                "pid": pid,
                "heartbeat_at": iso(heartbeat_at),
            }
        }),
    );
}

fn running_record(job_id: &str, execution_id: &str, pid: Option<u32>) -> RunRecord {
    let mut record = RunRecord::new(
        job_id,
        "orphan job",
        execution_id,
        RunTrigger::Schedule,
        "2026-01-01T00:00:00.000000+00:00",
    );
    record.status = RunStatus::Running;
    record.pid = pid;
    record
}

// ── Ownership and adoption ─────────────────────────────────────────────────

#[test]
fn two_concurrent_claims_yield_exactly_one_owner() {
    let home = temp_home("owner-race");
    let scheduler = Scheduler::new(home.clone());
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let scheduler = scheduler.clone();
            thread::spawn(move || scheduler.claim_ownership().expect("claim"))
        })
        .collect();
    let claims: Vec<OwnershipClaim> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    assert_eq!(
        claims.iter().filter(|claim| claim.claimed).count(),
        1,
        "exactly one claim must win: {claims:?}"
    );
    let winner = claims.iter().find(|claim| claim.claimed).unwrap();
    let recorded = scheduler.owner().unwrap().expect("owner recorded");
    assert_eq!(recorded, winner.owner);
    assert_eq!(recorded.pid, std::process::id());
    assert_eq!(recorded.boot_id, current_boot_id());
    assert!(!recorded.instance_id.is_empty());
}

#[test]
fn a_live_owner_blocks_a_second_claim() {
    let home = temp_home("owner-live");
    let scheduler = Scheduler::new(home.clone());
    let now = Utc::now();
    let first = scheduler.claim_ownership_at(now).unwrap();
    assert!(first.claimed, "{first:?}");
    let second = scheduler
        .claim_ownership_at(now + ChronoDuration::seconds(5))
        .unwrap();
    assert!(!second.claimed, "{second:?}");
    assert_eq!(second.owner.instance_id, first.owner.instance_id);
    assert!(second.adopted.is_empty());
}

#[test]
fn a_stale_heartbeat_lets_the_next_scheduler_claim() {
    let home = temp_home("owner-stale");
    let now = Utc::now();
    write_owner(
        &home,
        std::process::id(),
        &current_boot_id(),
        now - ChronoDuration::seconds(OWNER_LEASE_SECONDS + 60),
    );
    let claim = Scheduler::new(home).claim_ownership_at(now).unwrap();
    assert!(claim.claimed, "{claim:?}");
    assert_ne!(claim.owner.instance_id, "previous-owner");
    assert_eq!(
        claim.previous.as_ref().unwrap().instance_id,
        "previous-owner"
    );
}

#[test]
fn a_gone_pid_lets_the_next_scheduler_claim() {
    let home = temp_home("owner-dead-pid");
    let now = Utc::now();
    write_owner(&home, dead_pid(), &current_boot_id(), now);
    let claim = Scheduler::new(home).claim_ownership_at(now).unwrap();
    assert!(claim.claimed, "{claim:?}");
    assert_eq!(claim.owner.pid, std::process::id());
}

#[test]
fn a_reboot_invalidates_the_recorded_owner() {
    let home = temp_home("owner-reboot");
    let now = Utc::now();
    write_owner(&home, std::process::id(), "boot-from-a-previous-boot", now);
    let claim = Scheduler::new(home).claim_ownership_at(now).unwrap();
    assert!(claim.claimed, "{claim:?}");
    assert_eq!(claim.owner.boot_id, current_boot_id());
    assert_ne!(claim.owner.boot_id, "boot-from-a-previous-boot");
}

#[test]
fn adoption_marks_the_orphaned_run_interrupted() {
    let home = temp_home("owner-adopt");
    let now = Utc::now();
    write_executions(
        &home,
        &[running_record(
            "job-orphan",
            "exec-orphan",
            Some(dead_pid()),
        )],
    );
    write_owner(&home, dead_pid(), &current_boot_id(), now);

    let claim = Scheduler::new(home.clone())
        .claim_ownership_at(now)
        .unwrap();
    assert!(claim.claimed, "{claim:?}");
    assert_eq!(claim.adopted, vec!["exec-orphan".to_owned()]);

    let ledger = read_executions(&home);
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].status, RunStatus::Interrupted, "{:?}", ledger[0]);
    assert!(ledger[0].ended_at.is_some());
    assert!(ledger[0].delivery_payload.is_none());
    assert_eq!(ledger[0].delivery_kind, "none");
}

#[test]
fn renewing_ownership_only_works_for_the_recorded_owner() {
    let home = temp_home("owner-renew");
    let scheduler = Scheduler::new(home);
    let now = Utc::now();
    assert!(scheduler.renew_ownership_at(now).unwrap().is_none());
    let first = scheduler.claim_ownership_at(now).unwrap();
    let renewed = scheduler
        .renew_ownership_at(now + ChronoDuration::seconds(10))
        .unwrap()
        .expect("renewed");
    assert_eq!(renewed.instance_id, first.owner.instance_id);
    assert_ne!(renewed.heartbeat_at, first.owner.heartbeat_at);
}

// ── Missed runs and incidents ──────────────────────────────────────────────

#[test]
fn missed_interval_occurrences_are_booked_never_fired() {
    let home = temp_home("missed-interval");
    let now = Utc::now();
    write_jobs(
        &home,
        json!([{
            "id": "job-missed",
            "name": "nightly",
            "enabled": true,
            "schedule": {"kind": "interval", "minutes": 10},
            "next_run_at": iso(now - ChronoDuration::minutes(25)),
        }]),
    );
    let scheduler = Scheduler::new(home.clone());
    let report = scheduler.recover_missed(now).unwrap();
    assert_eq!(report.missed.len(), 3, "{report:?}");
    assert!(report
        .missed
        .iter()
        .all(|record| { record.status == RunStatus::Missed && record.job_id == "job-missed" }));
    assert_eq!(report.incidents.len(), 3);
    assert!(report
        .incidents
        .iter()
        .all(|incident| incident.kind == INCIDENT_MISSED_RUN && incident.job_id == "job-missed"));
    assert_eq!(report.reanchored_jobs, 1);

    assert_eq!(read_executions(&home).len(), 3);
    assert_eq!(scheduler.incidents().unwrap().len(), 3);

    let jobs = read_jobs(&home);
    let next = DateTime::parse_from_rfc3339(jobs["jobs"][0]["next_run_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert!(next > now, "next run must be re-anchored: {next} <= {now}");

    let tick = scheduler.tick(now).unwrap();
    assert_eq!(tick.fired, 0, "a backlog must never fire: {tick:?}");
    assert_eq!(read_executions(&home).len(), 3);
}

#[test]
fn startup_claims_ownership_then_books_missed_runs() {
    let home = temp_home("startup");
    let now = Utc::now();
    write_jobs(
        &home,
        json!([{
            "id": "job-startup",
            "name": "startup",
            "enabled": true,
            "schedule": {"kind": "interval", "minutes": 60},
            "next_run_at": iso(now - ChronoDuration::minutes(30)),
        }]),
    );
    let scheduler = Scheduler::new(home.clone());
    let startup = scheduler.start(now).unwrap();
    assert!(startup.claim.claimed, "{:?}", startup.claim);
    let missed = startup.missed.expect("recovery ran for the new owner");
    assert_eq!(missed.missed.len(), 1, "{missed:?}");
    assert_eq!(missed.incidents.len(), 1);
    assert_eq!(scheduler.incidents().unwrap().len(), 1);
    assert_eq!(scheduler.tick(now).unwrap().fired, 0);
}

#[test]
fn occurrences_beyond_the_grace_window_are_skipped_but_reanchored() {
    let home = temp_home("missed-grace");
    let now = Utc::now();
    write_jobs(
        &home,
        json!([{
            "id": "job-old",
            "name": "daily",
            "enabled": true,
            "schedule": {"kind": "interval", "minutes": 1440},
            "next_run_at": iso(now - ChronoDuration::hours(3)),
        }]),
    );
    let scheduler = Scheduler::new(home.clone());
    let report = scheduler.recover_missed(now).unwrap();
    assert!(
        report.missed.is_empty(),
        "one occurrence older than the grace window: {report:?}"
    );
    assert!(report.incidents.is_empty());
    assert_eq!(report.skipped_before_grace, 1);
    assert_eq!(report.reanchored_jobs, 1);
    assert!(read_executions(&home).is_empty());

    let jobs = read_jobs(&home);
    let next = DateTime::parse_from_rfc3339(jobs["jobs"][0]["next_run_at"].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc);
    assert!(next > now, "{next} <= {now}");
    assert_eq!(scheduler.tick(now).unwrap().fired, 0);
}

#[test]
fn a_missed_one_shot_is_booked_and_retired() {
    let home = temp_home("missed-once");
    let now = Utc::now();
    let run_at = now - ChronoDuration::minutes(10);
    write_jobs(
        &home,
        json!([{
            "id": "job-once",
            "name": "reminder",
            "enabled": true,
            "schedule": {"kind": "once", "run_at": iso(run_at)},
            "next_run_at": iso(run_at),
        }]),
    );
    let scheduler = Scheduler::new(home.clone());
    let report = scheduler.recover_missed(now).unwrap();
    assert_eq!(report.missed.len(), 1, "{report:?}");
    assert_eq!(report.missed[0].status, RunStatus::Missed);
    assert_eq!(report.incidents.len(), 1);

    let jobs = read_jobs(&home);
    assert_eq!(jobs["jobs"][0]["enabled"], json!(false));
    assert_eq!(jobs["jobs"][0]["state"], json!("completed"));
    assert!(jobs["jobs"][0]["next_run_at"].is_null());
    assert_eq!(scheduler.tick(now).unwrap().fired, 0);
}

#[test]
fn recovery_is_idempotent() {
    let home = temp_home("missed-idempotent");
    let now = Utc::now();
    write_jobs(
        &home,
        json!([{
            "id": "job-idem",
            "name": "idem",
            "enabled": true,
            "schedule": {"kind": "interval", "minutes": 30},
            "next_run_at": iso(now - ChronoDuration::minutes(20)),
        }]),
    );
    let scheduler = Scheduler::new(home);
    let first = scheduler.recover_missed(now).unwrap();
    assert_eq!(first.missed.len(), 1);
    let second = scheduler
        .recover_missed(now + ChronoDuration::seconds(5))
        .unwrap();
    assert!(second.missed.is_empty(), "{second:?}");
    assert!(second.incidents.is_empty());
    assert_eq!(scheduler.incidents().unwrap().len(), 1);
}

// ── Unreachable retry policy ───────────────────────────────────────────────

fn attempt(error: &str) -> RetryAttempt {
    RetryAttempt {
        at: "2026-01-01T00:00:00Z".to_owned(),
        error: error.to_owned(),
    }
}

fn retry_parts(decision: RetryDecision) -> (u32, u64, String) {
    match decision {
        RetryDecision::Retry {
            attempt,
            at,
            delay_seconds,
        } => (attempt, delay_seconds, at),
        RetryDecision::Failed { attempts, detail } => {
            panic!("expected a retry, got failure with {attempts:?}: {detail}")
        }
    }
}

#[test]
fn unreachable_retry_ladder_backs_off_then_fails_with_history() {
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let policy = RetryPolicy::default();

    let (number, delay, at) = retry_parts(policy.decide(now, &[]));
    assert_eq!((number, delay), (1, 300));
    assert_eq!(
        at,
        (now + ChronoDuration::seconds(300)).to_rfc3339_opts(SecondsFormat::Secs, true)
    );

    let history = vec![attempt("model unreachable")];
    let (number, delay, _) = retry_parts(policy.decide(now, &history));
    assert_eq!((number, delay), (2, 900));

    let history = vec![attempt("model unreachable"), attempt("still unreachable")];
    let (number, delay, _) = retry_parts(policy.decide(now, &history));
    assert_eq!((number, delay), (3, 1800));

    let history = vec![
        attempt("model unreachable"),
        attempt("still unreachable"),
        attempt("gave up"),
    ];
    match policy.decide(now, &history) {
        RetryDecision::Failed { attempts, detail } => {
            assert_eq!(attempts, history, "the full attempt history is kept");
            assert!(detail.contains("3"), "{detail}");
        }
        other => panic!("expected failure, got {other:?}"),
    }
}

#[test]
fn retry_policy_can_be_overridden_per_job() {
    let policy = RetryPolicy {
        max_attempts: 2,
        backoff_seconds: vec![10],
    };
    let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
    let (number, delay, _) = retry_parts(policy.decide(now, &[attempt("down")]));
    assert_eq!((number, delay), (2, 10));
    assert_eq!(
        policy.decide(now, &[attempt("down"), attempt("down")]),
        RetryDecision::Failed {
            attempts: vec![attempt("down"), attempt("down")],
            detail: "model unreachable after 2 attempt(s); no retries left".to_owned(),
        }
    );

    let job = json!({"unreachable_retry": {"max_attempts": 2, "backoff_seconds": [10]}});
    assert_eq!(policy_for_job(job.as_object().unwrap()), policy);
    assert_eq!(
        policy_for_job(&serde_json::Map::new()),
        RetryPolicy::default()
    );
}

// ── Delivery payloads ──────────────────────────────────────────────────────

fn run_record(status: RunStatus) -> RunRecord {
    let mut record = RunRecord::new(
        "job-delivery",
        "deliver me",
        "exec-delivery",
        RunTrigger::Schedule,
        "2026-01-01T00:00:00.000000+00:00",
    );
    record.status = status;
    record
}

#[test]
fn non_empty_stdout_becomes_a_payload_with_media_refs() {
    let home = temp_home("delivery-media");
    let dir = home.home.join("cron/output/exec-delivery");
    fs::create_dir_all(dir.join("nested")).unwrap();
    for name in [
        "chart.png",
        "clip.mp4",
        "report.pdf",
        "voice.ogg",
        "notes.txt",
    ] {
        fs::write(dir.join(name), b"x").unwrap();
    }
    let mut record = run_record(RunStatus::Ok);
    record.delivery_payload = Some("Nightly report: all green".to_owned());

    let payload = build_delivery_payload(
        &record,
        Some(DeliveryTarget::Room {
            id: "room-42".to_owned(),
        }),
        Some(&dir),
    )
    .unwrap()
    .expect("payload");
    assert_eq!(
        payload.target,
        DeliveryTarget::Room {
            id: "room-42".to_owned()
        }
    );
    assert_eq!(payload.text, "Nightly report: all green");
    assert!(payload.status_note.is_empty());
    let kinds: Vec<MediaKind> = payload.media.iter().map(|media| media.kind).collect();
    assert_eq!(
        kinds,
        vec![
            MediaKind::Image,    // chart.png
            MediaKind::Video,    // clip.mp4
            MediaKind::Document, // notes.txt
            MediaKind::Document, // report.pdf
            MediaKind::Audio,    // voice.ogg
        ]
    );

    let rendered = serde_json::to_value(&payload).unwrap();
    assert_eq!(rendered["target"]["kind"], "room");
    assert_eq!(rendered["target"]["id"], "room-42");
}

#[test]
fn empty_stdout_produces_no_payload() {
    let record = run_record(RunStatus::Ok);
    assert!(
        build_delivery_payload(&record, None, None)
            .unwrap()
            .is_none(),
        "an empty success stays silent, even without a transport"
    );
}

#[test]
fn an_error_payload_carries_failure_copy_and_the_exit_code() {
    let mut record = run_record(RunStatus::Error);
    record.exit_code = Some(2);
    record.error = Some("script exploded".to_owned());
    let payload = build_delivery_payload(&record, Some(DeliveryTarget::Origin), None)
        .unwrap()
        .expect("payload");
    assert_eq!(payload.target, DeliveryTarget::Origin);
    assert!(payload.text.contains("script exploded"), "{}", payload.text);
    assert!(payload.text.contains("Exit code: 2"), "{}", payload.text);
    assert!(payload.status_note.contains("2"), "{}", payload.status_note);
}

#[test]
fn a_timeout_payload_carries_failure_copy_and_the_exit_code() {
    let mut record = run_record(RunStatus::Timeout);
    record.exit_code = Some(124);
    record.error = Some("script timed out after 5s".to_owned());
    let payload = build_delivery_payload(&record, Some(DeliveryTarget::Standalone), None)
        .unwrap()
        .expect("payload");
    assert!(payload.text.contains("timed out"), "{}", payload.text);
    assert!(payload.text.contains("124"), "{}", payload.text);
    assert!(
        payload.status_note.contains("124"),
        "{}",
        payload.status_note
    );
}

#[test]
fn a_cancelled_or_missed_run_delivers_nothing() {
    for status in [
        RunStatus::Cancelled,
        RunStatus::Missed,
        RunStatus::Interrupted,
    ] {
        let record = run_record(status);
        assert!(build_delivery_payload(&record, None, None)
            .unwrap()
            .is_none());
    }
}

#[test]
fn a_missing_transport_is_unavailable_not_a_silent_drop() {
    let mut record = run_record(RunStatus::Ok);
    record.delivery_payload = Some("important output".to_owned());
    let error = build_delivery_payload(&record, None, None).unwrap_err();
    match error {
        DeliveryError::Unavailable(detail) => {
            assert!(detail.contains("job-delivery"), "{detail}");
            assert!(detail.contains("no delivery transport"), "{detail}");
        }
    }
}

#[test]
fn delivery_verification_scopes_reached_none_to_its_execution() {
    let mut job = json!({
        "execution_id": "run-1",
        "_delivery_reached_none": true,
        "_bot_chat_delivery_receipts": {
            "bot-chat:(own)": {"status": "queued"},
            "bot-chat:other": {"status": "claimed"},
            "bot-chat:done": {"status": "delivered"},
            "bot-chat:ambiguous": {"status": "ambiguous"},
            "bot-chat:malformed": {},
        },
    })
    .as_object()
    .unwrap()
    .clone();

    let mut changes = delivery_verification_updates(&mut job, &["telegram:-100".to_owned()]);
    assert_eq!(
        changes.remove("last_delivery_reached_none"),
        Some(Value::Bool(true))
    );
    assert_eq!(
        changes.remove("last_delivery_reached_none_execution_id"),
        Some(Value::String("run-1".to_owned()))
    );
    assert_eq!(
        changes.remove("last_delivery_unverified"),
        Some(json!(["telegram:-100"]))
    );
    assert_eq!(
        changes.remove("last_delivery_queued"),
        Some(json!({
            "bot-chat:(own)": {"status": "queued"},
            "bot-chat:other": {"status": "claimed"},
        }))
    );
    assert!(changes.is_empty(), "{changes:?}");
    assert!(!job.contains_key("_delivery_reached_none"));

    // The next manual run starts clean: it must not inherit the previous run's
    // reached-none verdict or execution id.
    job.insert("execution_id".to_owned(), json!("run-2"));
    job.insert("_delivery_reached_none".to_owned(), json!(false));
    job.remove("_bot_chat_delivery_receipts");
    let mut changes = delivery_verification_updates(&mut job, &[]);
    assert_eq!(
        changes.remove("last_delivery_reached_none"),
        Some(Value::Null)
    );
    assert_eq!(
        changes.remove("last_delivery_reached_none_execution_id"),
        Some(Value::Null)
    );
    assert_eq!(
        changes.remove("last_delivery_unverified"),
        Some(Value::Null)
    );
    assert_eq!(changes.remove("last_delivery_queued"), Some(Value::Null));
    assert!(changes.is_empty(), "{changes:?}");
    assert_eq!(job["last_delivery_reached_none_execution_id"], Value::Null);

    let again = delivery_verification_updates(&mut job, &[]);
    assert!(again.is_empty(), "{again:?}");
}

#[test]
fn live_reconnect_queue_plan_matches_reconnect_only_and_pre_send_rules() {
    assert!(is_reconnect_only(Some("send_path_degraded")));
    assert!(is_reconnect_only(Some("  Send_Path_Degraded ")));
    assert!(is_reconnect_only(Some(
        "relay routing metadata unavailable"
    )));
    assert!(!is_reconnect_only(Some("chat not found")));
    assert!(!is_reconnect_only(None));

    assert!(live_rejection_is_queueable(
        Some("send_path_degraded"),
        false
    ));
    assert!(live_rejection_is_queueable(
        Some("relay routing metadata unavailable"),
        false
    ));
    assert!(live_rejection_is_queueable(Some("Not connected"), true));
    assert!(!live_rejection_is_queueable(Some("Not connected"), false));
    assert!(!live_rejection_is_queueable(Some("not connected"), true));
    assert!(!live_rejection_is_queueable(Some("chat not found"), true));
    assert!(!live_rejection_is_queueable(None, true));

    let plan = plan_live_reconnect_queue(LiveReconnectAttempt {
        platform: "telegram",
        chat_id: "-100",
        thread_id: Some("42"),
        job_id: Some("j1"),
        content: "the report",
        media_count: 2,
        live_error: Some("send_path_degraded"),
        live_retryable: false,
        ledger_enabled: true,
        active_profile: "job-owner",
        adapter_profile: Some("owner"),
    })
    .expect("queue plan");
    assert_eq!(plan.session_key, "cron:telegram:-100:42");
    assert_eq!(plan.obligation_id, "23cea417a4cf71a9fedcd3d4");
    assert_eq!(plan.platform, "telegram");
    assert_eq!(plan.chat_id, "-100");
    assert_eq!(plan.thread_id.as_deref(), Some("42"));
    assert_eq!(plan.content, "the report");
    assert_eq!(plan.routing_profile, "job-owner");
    assert_eq!(plan.adapter_profile.as_deref(), Some("owner"));
    assert_eq!(
        plan.note,
        "queued text for telegram:-100:42 for redelivery once the live adapter reconnects (2 attachment(s) not queued)"
    );

    let plan = plan_live_reconnect_queue(LiveReconnectAttempt {
        platform: "slack",
        chat_id: "C1",
        thread_id: None,
        job_id: None,
        content: "hello",
        media_count: 0,
        live_error: Some("Not connected"),
        live_retryable: true,
        ledger_enabled: true,
        active_profile: "job-owner",
        adapter_profile: None,
    })
    .expect("pre-send retryable plan");
    assert_eq!(plan.session_key, "cron:slack:C1");
    assert_eq!(plan.obligation_id, "c00f5933a1e495763d2cbb7b");
    assert_eq!(plan.thread_id, None);
    assert_eq!(
        plan.note,
        "queued text for slack:C1 for redelivery once the live adapter reconnects"
    );

    let base = || LiveReconnectAttempt {
        platform: "slack",
        chat_id: "C1",
        thread_id: None,
        job_id: None,
        content: "hello",
        media_count: 0,
        live_error: Some("send_path_degraded"),
        live_retryable: false,
        ledger_enabled: true,
        active_profile: "job-owner",
        adapter_profile: None,
    };
    assert!(plan_live_reconnect_queue(base()).is_some());
    assert!(plan_live_reconnect_queue(LiveReconnectAttempt {
        ledger_enabled: false,
        ..base()
    })
    .is_none());
    assert!(plan_live_reconnect_queue(LiveReconnectAttempt {
        live_error: Some("chat not found"),
        live_retryable: true,
        ..base()
    })
    .is_none());
}

#[test]
fn a_recorded_reconnect_obligation_stays_queued_when_retry_stamping_fails() {
    let plan = plan_live_reconnect_queue(LiveReconnectAttempt {
        platform: "telegram",
        chat_id: "-100",
        thread_id: Some("42"),
        job_id: Some("j1"),
        content: "the report",
        media_count: 0,
        live_error: Some("send_path_degraded"),
        live_retryable: false,
        ledger_enabled: true,
        active_profile: "job-owner",
        adapter_profile: None,
    })
    .expect("queue plan");

    let mut recorded = None;
    let mut stamp_called = false;
    let outcome = queue_live_reconnect(
        &plan,
        |value| {
            recorded = Some(value.obligation_id.clone());
            true
        },
        |_| {
            stamp_called = true;
            false
        },
    );
    assert!(
        outcome.queued,
        "a recorded pending row is recoverable even if the retry stamp fails"
    );
    assert!(!outcome.stamped);
    assert_eq!(recorded.as_deref(), Some("23cea417a4cf71a9fedcd3d4"));
    assert!(stamp_called);

    let mut stamp_called = false;
    let outcome = queue_live_reconnect(
        &plan,
        |_| false,
        |_| {
            stamp_called = true;
            true
        },
    );
    assert!(!outcome.queued);
    assert!(!outcome.stamped);
    assert!(
        !stamp_called,
        "a failed obligation record must not stamp a retry"
    );
}

// ── Worker bootstrap seam ──────────────────────────────────────────────────

fn demo_job() -> Job {
    Job::from_value(
        json!({
            "id": "job-worker",
            "name": "worker demo",
            "no_agent": true,
            "script": "run.sh",
        })
        .as_object()
        .unwrap(),
    )
}

#[test]
fn turn_verdict_maps_the_four_terminal_outcomes() {
    let pairs = [
        (RunStatus::Ok, TurnVerdict::Ok),
        (RunStatus::Error, TurnVerdict::Error),
        (RunStatus::Cancelled, TurnVerdict::Cancelled),
        (RunStatus::Timeout, TurnVerdict::Timeout),
    ];
    for (status, verdict) in pairs {
        assert_eq!(TurnVerdict::from_status(status), verdict);
        assert_eq!(verdict.status(), status);
        let mut record = run_record(status);
        record.status = status;
        assert_eq!(turn_verdict(&record), verdict);
    }
    assert_eq!(TurnVerdict::Ok.as_str(), "ok");
    assert_eq!(TurnVerdict::Error.as_str(), "error");
    assert_eq!(TurnVerdict::Cancelled.as_str(), "cancelled");
    assert_eq!(TurnVerdict::Timeout.as_str(), "timeout");
}

#[test]
fn the_deterministic_worker_publishes_the_configured_outcome() {
    let job = demo_job();
    assert_eq!(job.id, "job-worker");
    let outcome = DeterministicWorker::ok("hello").run(&job, &CancelToken::new());
    assert!(outcome.executed);
    let record = outcome.record.expect("record");
    assert_eq!(record.job_id, "job-worker");
    assert_eq!(record.status, RunStatus::Ok);
    assert_eq!(record.delivery_payload.as_deref(), Some("hello"));
    assert_eq!(record.delivery_kind, "stdout");

    let failed = DeterministicWorker::error(3, "no route")
        .run(&job, &CancelToken::new())
        .record
        .expect("record");
    assert_eq!(failed.status, RunStatus::Error);
    assert_eq!(failed.exit_code, Some(3));
    assert_eq!(failed.error.as_deref(), Some("no route"));

    let token = CancelToken::new();
    token.cancel();
    let cancelled = DeterministicWorker::ok("late")
        .run(&job, &token)
        .record
        .expect("record");
    assert_eq!(cancelled.status, RunStatus::Cancelled);
    assert!(cancelled.delivery_payload.is_none());
}

#[test]
fn the_worker_env_snapshot_names_the_profile_session_and_job() {
    let home = temp_home("worker-env");
    let env = WorkerEnv::new(&home, "session-9", "job-9");
    let pairs = env.snapshot();
    assert!(pairs.contains(&("HERMES_HOME", home.home.to_string_lossy().into_owned())));
    assert!(pairs.contains(&("HERMES_PROFILE", home.name.clone())));
    assert!(pairs.contains(&("HERMES_SESSION_ID", "session-9".to_owned())));
    assert!(pairs.contains(&("HERMES_CRON_JOB_ID", "job-9".to_owned())));

    let mut command = std::process::Command::new("true");
    env.apply(&mut command);
    let installed: Vec<_> = command
        .get_envs()
        .map(|(key, value)| {
            (
                key.to_string_lossy().into_owned(),
                value.unwrap().to_string_lossy().into_owned(),
            )
        })
        .collect();
    for (key, value) in pairs {
        assert!(
            installed.contains(&(key.to_owned(), value)),
            "missing {key} in {installed:?}"
        );
    }
}
