//! Table witnesses for the session rules (PORT-CHECKLIST L5-09).
//!
//! Every test enters through the public pure functions and through the single
//! `evaluate(rule, context)` dispatcher. Cases are tables: the rule's input and the exact code /
//! value it must answer. No test starts a process, reads a clock, or touches the network.

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use chrono::{TimeZone, Utc};
use hermes_agent_rs::session_rules::{
    admission_media_references, agent_surface, archive_refs_in_text, check_freshness,
    check_profile_scope, compact_result, compacted_api_payload, created_surface, data_url_bytes,
    evaluate, format_session_id, hosted_document_references, is_known_session_id,
    is_session_id_shape, latest_family_matches, live_user_content, mint_session_id,
    mint_session_id_at, pending_admission, read_result, reanchor_current_turn_user_idx,
    retirement_candidates_in_text, spillover_names_in_text, stored_as_local,
    surface_resumes_source, terminal_winner, validate_import_payload, ClaimKind, ExecutionState,
    Freshness, PendingContext, PendingMode, ProfileScope, ResultRead, Rule, TerminalClaim, Verdict,
    ADMISSION_QUEUE_MAX, IMPORT_MAX_MESSAGES_PER_SESSION,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::Path;

fn allowed(verdict: Verdict) -> Value {
    match verdict {
        Verdict::Allow(value) => value,
        Verdict::Refuse(refusal) => panic!("expected allow, got refusal {refusal}"),
    }
}

fn code(verdict: Verdict) -> &'static str {
    verdict.code()
}

fn timestamp() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 14, 3, 4, 5)
        .single()
        .expect("fixed test instant is valid")
}

fn hex_sha256(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut hex = String::new();
    for byte in digest {
        hex.push_str(&format!("{byte:02x}"));
    }
    hex
}

// ── Session ids ───────────────────────────────────────────────────────────────────────────

#[test]
fn session_id_recognition_table() {
    let cases: &[(&str, bool, bool)] = &[
        ("20261214_030405_ab12cd", true, true),
        ("20261214_030405_", true, true),
        ("20261214_030405_ZZ", true, true),
        ("2026121_030405_ab12cd", false, false),
        ("20261214-030405_ab12cd", false, false),
        ("cron_job-1_20261214_030405", false, true),
        ("cron_9f3a2b_20261214_030405", false, true),
        ("cron__20261214_030405", false, false),
        ("cron_job_1_20261214_03040", false, false),
        ("bg_030405_ab12cd", false, true),
        ("bg_ab12cd", false, true),
        ("bg_AB12CD", false, false),
        ("room_0123456789abcdef0123456789abcdef", false, true),
        ("room_0123456789ABCDEF0123456789abcdef", false, false),
        ("api_1700000000_abcdef12", false, true),
        ("api_17000000_abcdef12", false, false),
        ("api-0123456789abcdef", false, true),
        ("api-0123456789abcdeF", false, false),
        ("run_0123456789abcdef0123456789abcdef", false, true),
        ("123e4567-e89b-42d3-a456-426614174000", false, true),
        ("123e4567-e89b-12d3-a456-426614174000", false, false),
        ("123E4567-e89b-42d3-a456-426614174000", false, false),
        ("not-a-session", false, false),
        ("", false, false),
    ];
    for (value, shape, known) in cases {
        assert_eq!(is_session_id_shape(value), *shape, "shape of {value:?}");
        assert_eq!(
            is_known_session_id(value),
            *known,
            "recognizer of {value:?}"
        );
        let verdict = allowed(evaluate(Rule::SessionId, &json!({"value": value})));
        assert_eq!(
            verdict,
            json!({"shape": shape, "known": known}),
            "dispatcher shape/known for {value:?}"
        );
    }
}

#[test]
fn minted_ids_carry_the_stamp_and_requested_hex_width() {
    let now = timestamp();
    assert_eq!(
        format_session_id(now, "deadbeef"),
        "20261214_030405_deadbeef"
    );
    for hex_len in [6usize, 8, 12, 32] {
        let id = mint_session_id_at(now, hex_len);
        let prefix = "20261214_030405_".to_string();
        assert!(id.starts_with(&prefix), "{id}");
        let tail = &id[prefix.len()..];
        assert_eq!(tail.len(), hex_len, "{id}");
        assert!(tail
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        assert!(is_known_session_id(&id));
    }
    assert_ne!(mint_session_id(now), mint_session_id(now));
    assert_eq!(mint_session_id(now).len(), "20261214_030405_".len() + 6);

    let dispatched = allowed(evaluate(
        Rule::MintSessionId,
        &json!({"now_unix": now.timestamp(), "hex_len": 12}),
    ));
    let id = dispatched["session_id"]
        .as_str()
        .expect("minted id is a string");
    assert!(id.starts_with("20261214_030405_"));
    assert_eq!(id.len(), "20261214_030405_".len() + 12);
}

// ── Creation surfaces ────────────────────────────────────────────────────────────────────

#[test]
fn created_surface_provenance_table() {
    let cases: &[(Option<&str>, Option<&str>)] = &[
        (None, None),
        (Some(""), None),
        (Some("local"), None),
        (Some("unknown"), None),
        (Some("cli"), Some("cli")),
        (Some("tui"), Some("tui")),
        (Some("gui"), Some("desktop")),
        (Some("acp"), Some("acp")),
        (Some("tool"), Some("tool")),
        (Some("oneshot"), Some("oneshot")),
        (Some("bot_room"), Some("bot_room")),
    ];
    for (label, surface) in cases {
        assert_eq!(created_surface(*label), *surface, "surface of {label:?}");
        let verdict = allowed(evaluate(Rule::CreatedSurface, &json!({"label": label})));
        assert_eq!(verdict, json!({"surface": surface}));
    }
    for label in ["cli", "tui", "gui", "acp"] {
        assert!(stored_as_local(label), "{label} is stored as local");
    }
    for label in ["tool", "oneshot", "desktop", "bot_room"] {
        assert!(!stored_as_local(label), "{label} keeps its label");
    }
}

#[test]
fn creation_source_admits_only_the_six_surfaces() {
    for label in ["cli", "tui", "gui", "acp", "tool", "oneshot"] {
        assert_eq!(
            allowed(evaluate(Rule::CreateSource, &json!({"value": label}))),
            json!({"source": label})
        );
    }
    for label in ["local", "unknown", "desktop", "", "cron"] {
        assert_eq!(
            code(evaluate(Rule::CreateSource, &json!({"value": label}))),
            "invalid_params",
            "source {label:?} is not a creation surface"
        );
    }
}

// ── Resume surfaces ───────────────────────────────────────────────────────────────────────

#[test]
fn latest_family_and_resume_surface_table() {
    let families: &[(&str, &str, bool)] = &[
        ("cli", "cli", true),
        ("cli", "oneshot", true),
        ("cli", "tool", false),
        ("cli", "tui", false),
        ("tui", "tui", true),
        ("tui", "cli", false),
        ("desktop", "gui", false),
    ];
    for (family, source, matches) in families {
        assert_eq!(latest_family_matches(family, source), *matches);
        let verdict = evaluate(
            Rule::ResumeSurface,
            &json!({"family": family, "source": source}),
        );
        if *matches {
            assert!(verdict.allows(), "{family}/{source} must resolve");
        } else {
            assert_eq!(verdict.code(), "not_found", "{family}/{source}");
        }
    }

    let surfaces: &[(&str, &str, Option<&str>, bool)] = &[
        ("cli", "local", Some("cli"), true),
        ("gui", "local", Some("desktop"), true),
        ("desktop", "local", Some("desktop"), true),
        ("gui", "local", Some("gui"), true),
        ("tui", "local", Some("tui"), true),
        ("acp", "local", Some("acp"), true),
        ("tool", "local", Some("tool"), true),
        ("oneshot", "local", Some("oneshot"), true),
        ("cli", "local", Some("tool"), false),
        ("cli", "local", Some("tui"), false),
        ("tui", "local", Some("desktop"), false),
        ("cli", "cli", None, true),
        ("cli", "oneshot", None, false),
        ("desktop", "gui", None, true),
        ("cli", "cron", None, false),
        ("cli", "api_server", None, false),
    ];
    for (surface, source, created, matches) in surfaces {
        assert_eq!(
            surface_resumes_source(surface, source, *created),
            *matches,
            "{surface} vs {source}/{created:?}"
        );
        let verdict = evaluate(
            Rule::ResumeSurface,
            &json!({"surface": surface, "source": source, "created_source": created}),
        );
        if *matches {
            assert!(verdict.allows(), "{surface} must resume {source}");
        } else {
            assert_eq!(verdict.code(), "not_found", "{surface} vs {source}");
        }
    }
    assert_eq!(agent_surface("gui"), Some("desktop"));
    assert_eq!(agent_surface("desktop"), Some("desktop"));
    assert_eq!(agent_surface("local"), None);
}

// ── Profile and owner scope ───────────────────────────────────────────────────────────────

fn scope<'a>(
    configured: &'a str,
    grant: Option<&'a str>,
    requested: Option<&'a str>,
    session: Option<&'a str>,
    owner: Option<&'a str>,
) -> ProfileScope<'a> {
    ProfileScope {
        configured,
        grant_profile: grant,
        requested,
        session_profile: session,
        subject: "subject-1",
        owner_subject: owner,
    }
}

#[test]
fn profile_scope_table() {
    let cases: &[(Option<&str>, Option<&str>, Option<&str>, Option<&str>, &str)] = &[
        (None, None, None, None, "ok"),
        (Some("default"), None, None, None, "ok"),
        (None, Some("default"), None, None, "ok"),
        (Some("other"), None, None, None, "profile_mismatch"),
        (None, Some("other"), None, None, "profile_mismatch"),
        (None, None, Some("other"), None, "profile_mismatch"),
        (None, None, None, Some("subject-1"), "ok"),
        (None, None, None, Some("subject-2"), "permission_denied"),
        (
            Some("default"),
            Some("default"),
            Some("default"),
            Some("subject-1"),
            "ok",
        ),
    ];
    for (grant, requested, session, owner, expected) in cases {
        let checked = check_profile_scope(&scope("default", *grant, *requested, *session, *owner));
        match checked {
            Ok(()) => assert_eq!(*expected, "ok"),
            Err(refusal) => assert_eq!(refusal.code, *expected),
        }
        let verdict = evaluate(
            Rule::ProfileScope,
            &json!({
                "configured": "default",
                "grant_profile": grant,
                "requested": requested,
                "session_profile": session,
                "subject": "subject-1",
                "owner_subject": owner,
            }),
        );
        assert_eq!(verdict.code(), *expected);
        if *expected == "ok" {
            assert_eq!(allowed(verdict), json!({"profile": "default"}));
        }
    }
    assert_eq!(
        check_profile_scope(&scope("", None, None, None, None))
            .err()
            .map(|refusal| refusal.code),
        Some("invalid_params")
    );
}

// ── Freshness ────────────────────────────────────────────────────────────────────────────

fn freshness(
    state: ExecutionState,
    authority: Option<u64>,
    admission: Option<u64>,
    runtime: Option<u64>,
    generation: Option<u64>,
) -> Freshness {
    Freshness {
        authority_epoch: authority,
        admission_epoch: admission,
        runtime_generation: runtime,
        admission_generation: generation,
        state,
    }
}

#[test]
fn turn_freshness_table() {
    use ExecutionState::{Queued, Started, Terminal, Unknown};
    let cases: &[(Freshness, &str)] = &[
        (freshness(Queued, Some(2), None, Some(4), None), "ok"),
        (freshness(Queued, Some(2), Some(1), Some(4), None), "ok"),
        (freshness(Queued, Some(2), Some(1), Some(4), Some(5)), "ok"),
        (freshness(Started, Some(2), Some(2), Some(5), Some(5)), "ok"),
        (
            freshness(Started, Some(2), Some(1), Some(5), Some(5)),
            "stale_epoch",
        ),
        (
            freshness(Started, Some(2), None, Some(5), Some(5)),
            "stale_epoch",
        ),
        (
            freshness(Started, Some(2), Some(2), Some(6), Some(5)),
            "stale_generation",
        ),
        (
            freshness(Started, Some(2), Some(2), None, Some(5)),
            "stale_generation",
        ),
        (
            freshness(Unknown, Some(2), Some(2), Some(5), Some(5)),
            "unknown_execution",
        ),
        (
            freshness(Terminal, Some(2), Some(1), Some(6), Some(5)),
            "ok",
        ),
    ];
    for (case, expected) in cases {
        match check_freshness(case) {
            Ok(()) => assert_eq!(*expected, "ok"),
            Err(refusal) => assert_eq!(refusal.code, *expected),
        }
        let verdict = evaluate(
            Rule::TurnFreshness,
            &json!({
                "state": case.state.as_str(),
                "authority_epoch": case.authority_epoch,
                "admission_epoch": case.admission_epoch,
                "runtime_generation": case.runtime_generation,
                "admission_generation": case.admission_generation,
            }),
        );
        assert_eq!(verdict.code(), *expected);
        if *expected == "ok" {
            assert_eq!(
                allowed(verdict),
                json!({"fresh": true, "state": case.state.as_str()})
            );
        }
    }
}

// ── One terminal winner ──────────────────────────────────────────────────────────────────

fn claim<'a>(
    kind: ClaimKind,
    status: ExecutionState,
    outcome: Option<&'a str>,
    authority: Option<u64>,
    owner: Option<u64>,
    runtime: Option<u64>,
    generation: Option<u64>,
) -> TerminalClaim<'a> {
    TerminalClaim {
        kind,
        status,
        outcome,
        authority_epoch: authority,
        owner_epoch: owner,
        runtime_generation: runtime,
        admission_generation: generation,
    }
}

#[test]
fn terminal_winner_table() {
    use ClaimKind::{Cancel, MarkUnknown, Settle};
    use ExecutionState::{Queued, Started, Terminal, Unknown};
    let cases: Vec<(TerminalClaim<'_>, Value)> = vec![
        (
            claim(Cancel, Queued, None, Some(2), Some(1), Some(5), None),
            json!({"winner": "cancel", "status": "terminal", "outcome": "cancelled", "replayed": false}),
        ),
        (
            claim(
                Settle,
                Queued,
                Some("completed"),
                Some(2),
                Some(1),
                Some(5),
                None,
            ),
            json!({"code": "stale_generation"}),
        ),
        (
            claim(MarkUnknown, Queued, None, Some(2), Some(1), Some(5), None),
            json!({"code": "stale_generation"}),
        ),
        (
            claim(Cancel, Started, None, Some(2), Some(2), Some(5), Some(5)),
            json!({"winner": "cancel", "status": "terminal", "outcome": "cancelled", "replayed": false}),
        ),
        (
            claim(
                Settle,
                Started,
                Some("completed"),
                Some(2),
                Some(2),
                Some(5),
                Some(5),
            ),
            json!({"winner": "settle", "status": "terminal", "outcome": "completed", "replayed": false}),
        ),
        (
            claim(
                Settle,
                Started,
                Some("interrupted"),
                Some(2),
                Some(2),
                Some(5),
                Some(5),
            ),
            json!({"winner": "settle", "status": "terminal", "outcome": "interrupted", "replayed": false}),
        ),
        (
            claim(Settle, Started, None, Some(2), Some(2), Some(5), Some(5)),
            json!({"code": "invalid_params"}),
        ),
        (
            claim(
                Settle,
                Started,
                Some("bogus"),
                Some(2),
                Some(2),
                Some(5),
                Some(5),
            ),
            json!({"code": "invalid_params"}),
        ),
        (
            claim(
                Settle,
                Started,
                Some("completed"),
                Some(2),
                Some(2),
                Some(6),
                Some(5),
            ),
            json!({"code": "stale_generation"}),
        ),
        (
            claim(
                Settle,
                Started,
                Some("completed"),
                Some(2),
                Some(1),
                Some(5),
                Some(5),
            ),
            json!({"code": "stale_epoch"}),
        ),
        (
            claim(
                MarkUnknown,
                Started,
                None,
                Some(2),
                Some(2),
                Some(5),
                Some(5),
            ),
            json!({"winner": "mark_unknown", "status": "unknown", "outcome": null, "replayed": false}),
        ),
        (
            claim(
                Cancel,
                Terminal,
                Some("cancelled"),
                Some(2),
                Some(1),
                Some(5),
                None,
            ),
            json!({"winner": "replay", "status": "terminal", "outcome": "cancelled", "replayed": true}),
        ),
        (
            claim(
                Settle,
                Terminal,
                Some("completed"),
                Some(2),
                Some(1),
                Some(5),
                None,
            ),
            json!({"code": "stale_generation"}),
        ),
        (
            claim(
                MarkUnknown,
                Terminal,
                Some("failed"),
                Some(2),
                Some(1),
                Some(5),
                None,
            ),
            json!({"winner": "replay", "status": "terminal", "outcome": "failed", "replayed": true}),
        ),
        (
            claim(Cancel, Unknown, None, Some(2), Some(1), Some(5), None),
            json!({"code": "unknown_execution"}),
        ),
        (
            claim(MarkUnknown, Unknown, None, Some(2), Some(1), Some(5), None),
            json!({"winner": "replay", "status": "unknown", "outcome": null, "replayed": true}),
        ),
    ];
    for (case, expected) in cases {
        let direct = match terminal_winner(&case) {
            Ok(decision) => json!({
                "winner": decision.winner,
                "status": decision.status,
                "outcome": decision.outcome,
                "replayed": decision.replayed,
            }),
            Err(refusal) => json!({"code": refusal.code}),
        };
        assert_eq!(direct, expected, "direct terminal_winner");
        let dispatched = evaluate(
            Rule::TerminalWinner,
            &json!({
                "claim": (match case.kind {
                    Cancel => "cancel",
                    Settle => "settle",
                    MarkUnknown => "mark_unknown",
                }),
                "status": case.status.as_str(),
                "outcome": case.outcome,
                "authority_epoch": case.authority_epoch,
                "owner_epoch": case.owner_epoch,
                "runtime_generation": case.runtime_generation,
                "admission_generation": case.admission_generation,
            }),
        );
        match &dispatched {
            Verdict::Allow(value) => assert_eq!(value, &expected, "dispatched terminal_winner"),
            Verdict::Refuse(refusal) => {
                assert_eq!(
                    json!({"code": refusal.code}),
                    expected,
                    "dispatched refusal"
                )
            }
        }
    }
}

// ── Pending admission ────────────────────────────────────────────────────────────────────

fn pending<'a>(
    mode: PendingMode,
    pending: u64,
    running: bool,
    unknown: bool,
    head: Option<&'a str>,
    request: Option<&'a str>,
    digest: Option<&'a str>,
    existing: Option<&'a str>,
) -> PendingContext<'a> {
    PendingContext {
        mode,
        pending,
        running,
        unknown,
        cap: None,
        head,
        request_id: request,
        digest,
        existing_digest: existing,
        existing_admission_id: Some("admission-7"),
    }
}

#[test]
fn pending_admission_table() {
    use PendingMode::{Admit, Claim};
    let cases: Vec<(PendingContext<'_>, Value)> = vec![
        (
            pending(
                Admit,
                0,
                false,
                false,
                None,
                Some("req-1"),
                Some("d1"),
                None,
            ),
            json!({"created": true, "replayed": false, "position": 1, "queued": false}),
        ),
        (
            pending(Admit, 3, true, false, None, Some("req-2"), Some("d2"), None),
            json!({"created": true, "replayed": false, "position": 4, "queued": true}),
        ),
        (
            pending(
                Admit,
                ADMISSION_QUEUE_MAX,
                false,
                false,
                None,
                Some("req-3"),
                Some("d3"),
                None,
            ),
            json!({"code": "queue_full"}),
        ),
        (
            pending(
                Admit,
                2,
                false,
                false,
                None,
                Some("req-4"),
                Some("other"),
                Some("d4"),
            ),
            json!({"code": "admission_conflict"}),
        ),
        (
            pending(
                Admit,
                2,
                false,
                false,
                None,
                Some("req-5"),
                Some("d5"),
                Some("d5"),
            ),
            json!({"created": false, "replayed": true, "admission_id": "admission-7", "position": 2}),
        ),
        (
            pending(Admit, 0, false, false, None, Some("req-6"), None, None),
            json!({"code": "invalid_params"}),
        ),
        (
            pending(Claim, 0, false, false, None, None, None, None),
            json!({"claim": null, "busy": false}),
        ),
        (
            pending(Claim, 2, true, false, Some("a-1"), None, None, None),
            json!({"claim": null, "busy": true}),
        ),
        (
            pending(Claim, 2, false, true, Some("a-1"), None, None, None),
            json!({"code": "unknown_execution"}),
        ),
        (
            pending(Claim, 2, false, false, Some("a-1"), None, None, None),
            json!({"claim": "a-1", "busy": false}),
        ),
        (
            pending(Claim, 2, false, false, Some("a-1"), Some("a-2"), None, None),
            json!({"claim": null, "not_head": true}),
        ),
        (
            pending(Claim, 2, false, false, None, None, None, None),
            json!({"code": "invalid_params"}),
        ),
    ];
    for (case, expected) in cases {
        let direct = match pending_admission(&case) {
            Ok(value) => value,
            Err(refusal) => json!({"code": refusal.code}),
        };
        assert_eq!(direct, expected, "direct pending_admission");
        let dispatched = evaluate(
            Rule::PendingAdmission,
            &json!({
                "mode": (match case.mode { Admit => "admit", Claim => "claim" }),
                "pending": case.pending,
                "running": case.running,
                "unknown": case.unknown,
                "head": case.head,
                "request_id": case.request_id,
                "digest": case.digest,
                "existing_digest": case.existing_digest,
                "existing_admission_id": case.existing_admission_id,
            }),
        );
        match dispatched {
            Verdict::Allow(value) => assert_eq!(value, expected, "dispatched pending_admission"),
            Verdict::Refuse(refusal) => {
                assert_eq!(
                    json!({"code": refusal.code}),
                    expected,
                    "dispatched refusal"
                )
            }
        }
    }
}

// ── Media and attachments ────────────────────────────────────────────────────────────────

#[test]
fn admission_media_references_read_both_sections_in_order() {
    let payload = json!({
        "attachments_v1": {"media": [{"path": "a.png", "sha256": "a"}]},
        "native_text_v1": {"media": ["b.pdf"]},
    });
    assert_eq!(
        admission_media_references(&payload),
        vec![json!({"path": "a.png", "sha256": "a"}), json!("b.pdf")]
    );
    assert_eq!(
        allowed(evaluate(Rule::AdmissionMedia, &json!({"payload": payload}))),
        json!({"references": [{"path": "a.png", "sha256": "a"}, "b.pdf"]})
    );
    assert!(admission_media_references(&json!({})).is_empty());
}

#[test]
fn archive_pointer_table() {
    let cases: &[(&[&str], &[&str], &[&str], &[&str])] = &[
        (
            &["see cache/spillover/tool-1.txt end"],
            &["cache/spillover/tool-1.txt"],
            &["tool-1.txt"],
            &["tool-1.txt"],
        ),
        (
            &[r"windows C:\state\spillover\result.json"],
            &["cache/spillover/result.json"],
            &["result.json"],
            &["result.json"],
        ),
        (
            &["pruned cache/pruned/orig.json"],
            &["cache/pruned/orig.json"],
            &["cache/pruned/orig.json"],
            &[],
        ),
        (
            &["cache/spillover/a.txt and cache/pruned/b.json and cache/spillover/a.txt"],
            &["cache/pruned/b.json", "cache/spillover/a.txt"],
            &["a.txt", "cache/pruned/b.json"],
            &["a.txt"],
        ),
        (&["nothing here"], &[], &[], &[]),
        (&["cache/spillover/"], &[], &[], &[]),
        (&["cache/pruned/"], &[], &[], &[]),
    ];
    for (texts, expected_refs, expected_retirement, expected_spillover) in cases {
        let refs: Vec<String> = archive_refs_in_text(texts.iter().copied())
            .into_iter()
            .collect();
        let retirement: Vec<String> = retirement_candidates_in_text(texts.iter().copied())
            .into_iter()
            .collect();
        let spillover: Vec<String> = spillover_names_in_text(texts.iter().copied())
            .into_iter()
            .collect();
        assert_eq!(refs, expected_refs.to_vec());
        assert_eq!(retirement, expected_retirement.to_vec());
        assert_eq!(spillover, expected_spillover.to_vec());
    }

    let dispatched = allowed(evaluate(
        Rule::ArchiveReferences,
        &json!({"texts": ["cache/spillover/a.txt", "cache/pruned/b.json"]}),
    ));
    assert_eq!(
        dispatched,
        json!({
            "refs": ["cache/pruned/b.json", "cache/spillover/a.txt"],
            "retirement": ["a.txt", "cache/pruned/b.json"],
            "spillover": ["a.txt"],
        })
    );
}

#[test]
fn hosted_document_references_table() {
    #[cfg(windows)]
    let root_text = r"C:\srv\media\native-inputs";
    #[cfg(not(windows))]
    let root_text = "/srv/media/native-inputs";
    let root = Path::new(root_text);
    let sha = "a".repeat(64);
    let document = root.join(&sha).join("report.pdf");
    let document = document.to_string_lossy().into_owned();
    let text = format!("prompt\n[Shared attachment] file: {document}\nend");
    let references = hosted_document_references("hosted:room:1", &json!({"text": text}), root);
    assert_eq!(references, vec![json!({"path": document, "sha256": sha})]);

    let api_image = root
        .join(&sha)
        .join(format!("api_{}.png", "b".repeat(32)))
        .to_string_lossy()
        .into_owned();
    let text = format!("prompt\n[Shared attachment] file: {api_image}\nend");
    assert!(hosted_document_references("hosted:room:1", &json!({"text": text}), root).is_empty());

    let relative = format!("native-inputs/{sha}/report.pdf");
    let text = format!("prompt\n[Shared attachment] file: {relative}\nend");
    assert!(hosted_document_references("hosted:room:1", &json!({"text": text}), root).is_empty());

    let other_root = root
        .parent()
        .unwrap()
        .join("other")
        .join(&sha)
        .join("report.pdf")
        .to_string_lossy()
        .into_owned();
    let text = format!("prompt\n[Shared attachment] file: {other_root}\nend");
    assert!(hosted_document_references("hosted:room:1", &json!({"text": text}), root).is_empty());

    let short_sha = root
        .join("a".repeat(63))
        .join("report.pdf")
        .to_string_lossy()
        .into_owned();
    let text = format!("prompt\n[Shared attachment] file: {short_sha}\nend");
    assert!(hosted_document_references("hosted:room:1", &json!({"text": text}), root).is_empty());

    let text = format!("prompt\n[Shared attachment] file: {document}\nend");
    assert!(hosted_document_references("api:room:1", &json!({"text": text}), root).is_empty());
    assert!(
        hosted_document_references("hosted:room:1", &json!({"text": text}), Path::new("/x"))
            .is_empty()
    );

    let second = root
        .join(&sha)
        .join("notes.txt")
        .to_string_lossy()
        .into_owned();
    let text = format!(
        "a\n[Shared attachment] file: {document}\nb\n[Shared attachment] file: {second}\nc"
    );
    assert_eq!(
        hosted_document_references("hosted:room:1", &json!({"text": text}), root).len(),
        2
    );

    let dispatched = allowed(evaluate(
        Rule::HostedDocuments,
        &json!({
            "request_id": "hosted:room:1",
            "payload": {"text": format!("x\n[Shared attachment] file: {document}\n")},
            "media_root": root_text,
        }),
    ));
    assert_eq!(dispatched["references"].as_array().map(Vec::len), Some(1));
}

#[test]
fn data_url_and_settled_payload_compaction_table() {
    assert_eq!(
        data_url_bytes("data:image/png;base64,aGVsbG8="),
        Some(("image/png".to_owned(), b"hello".to_vec()))
    );
    assert_eq!(data_url_bytes("data:text/plain;base64,aGVsbG8="), None);
    assert_eq!(data_url_bytes("data:image/png,aGVsbG8="), None);
    assert_eq!(data_url_bytes("data:image/png;base64,%%%"), None);

    let digest = hex_sha256(b"hello");
    let encoded = BASE64_STANDARD.encode(b"hello");
    let image = json!({
        "type": "image_url",
        "image_url": {"url": format!("data:image/png;base64,{encoded}")},
    });
    let payload = json!({
        "text": [{"type": "text", "text": "hi"}, image],
        "api_turn_v1": {
            "media": [{"sha256": digest}],
            "history": [{"role": "user"}],
        },
    });
    let compacted = compacted_api_payload(&payload, "api:1").expect("committed image compacts");
    assert_eq!(
        compacted["text"][1]["image_url"]["url"],
        json!(format!("hermes-retained:{digest}"))
    );
    assert_eq!(compacted["api_turn_v1"]["history"], Value::Null);
    assert_eq!(
        compacted["api_turn_v1"]["media"][0]["sha256"],
        json!(digest)
    );

    let responses = compacted_api_payload(&payload, "responses:1").expect("images compact");
    assert_eq!(
        responses["api_turn_v1"]["history"],
        json!([{"role": "user"}])
    );

    let mut mismatched = payload.clone();
    mismatched["api_turn_v1"]["media"][0]["sha256"] = json!("b".repeat(64));
    let compacted = compacted_api_payload(&mismatched, "api:1").expect("history still drops");
    assert_eq!(compacted["text"], payload["text"]);
    assert_eq!(compacted["api_turn_v1"]["history"], Value::Null);

    let no_changes = json!({
        "text": [{"type": "text", "text": "hi"}],
        "api_turn_v1": {"media": [], "history": null},
    });
    assert!(compacted_api_payload(&no_changes, "api:1").is_none());

    let dispatched = allowed(evaluate(
        Rule::CompactedApiPayload,
        &json!({"payload": payload, "request_id": "api:1"}),
    ));
    assert_eq!(dispatched["payload"]["api_turn_v1"]["history"], Value::Null);
}

// ── Imports ──────────────────────────────────────────────────────────────────────────────

#[test]
fn import_accepts_and_normalizes_a_valid_session() {
    let raw = json!({
        "id": " 20261214_030405_abcdef ",
        "source": "cli",
        "title": "T",
        "model": "m",
        "started_at": 1_700_000_000,
        "model_config": {"a": 1},
        "message_count": 2,
        "messages": [
            {"role": "user", "content": "hi", "timestamp": 1_700_000_001, "token_count": "12"},
            {"role": "assistant", "content": [{"type": "text", "text": "yo"}], "tool_calls": []}
        ]
    });
    let (normalized, errors) = validate_import_payload(&[raw]);
    assert!(errors.is_empty(), "{errors:?}");
    assert_eq!(normalized.len(), 1);
    let item = &normalized[0];
    assert_eq!(item["index"], json!(0));
    assert_eq!(item["session"]["id"], json!("20261214_030405_abcdef"));
    assert_eq!(item["session"]["source"], json!("cli"));
    assert_eq!(item["session"]["model_config"], json!(r#"{"a":1}"#));
    assert_eq!(item["messages"][0]["token_count"], json!(12));
    assert_eq!(item["messages"][0]["tool_name"], Value::Null);
    assert_eq!(item["messages"][1]["content"][0]["text"], json!("yo"));
    assert_eq!(item["session"]["parent_session_id"], Value::Null);
}

#[test]
fn import_rejections_table() {
    let valid_id = "20261214_030405_abcdef";
    let cases: Vec<(Value, &str)> = vec![
        (json!({"messages": []}), "session id is required"),
        (
            json!({"id": "bad\nid", "messages": []}),
            "session id contains control characters",
        ),
        (
            json!({"id": valid_id, "messages": "nope"}),
            "messages must be a list",
        ),
        (
            json!({"id": valid_id, "messages": ["nope"]}),
            "messages must contain only objects",
        ),
        (
            json!({"id": valid_id, "messages": [{"content": "hi"}]}),
            "messages[0].role must be a non-empty string",
        ),
        (
            json!({"id": valid_id, "title": 5, "messages": []}),
            "title must be a string",
        ),
        (
            json!({"id": valid_id, "messages": [{"role": "user", "token_count": u64::MAX}]}),
            "token_count is outside SQLite's integer range",
        ),
        (
            json!({"id": valid_id, "messages": [{"role": "user", "timestamp": 5_000_000_000i64}]}),
            "messages[0].timestamp must be a supported Unix timestamp",
        ),
        (
            json!({"id": valid_id, "model_config": [1], "messages": []}),
            "model_config must be a JSON object",
        ),
        (
            json!({"id": valid_id, "model_config": "nope", "messages": []}),
            "model_config must be valid JSON",
        ),
        (
            json!({"id": valid_id, "started_at": "soon", "messages": []}),
            "session.started_at must be a supported Unix timestamp",
        ),
        (
            json!({"id": valid_id, "input_tokens": u64::MAX, "messages": []}),
            "input_tokens is outside SQLite's integer range",
        ),
        (json!("not an object"), "session must be an object"),
    ];
    for (raw, expected) in cases {
        let (normalized, errors) = validate_import_payload(&[raw]);
        assert!(normalized.is_empty(), "{errors:?}");
        assert_eq!(errors.len(), 1, "{errors:?}");
        let error = errors[0]["error"].as_str().expect("error is a string");
        assert!(
            error.contains(expected),
            "expected {expected:?} in {error:?}"
        );
    }
}

#[test]
fn import_reports_duplicates_and_keeps_accepting_other_entries() {
    let duplicated = json!({"id": "same", "messages": []});
    let good = json!({"id": "good", "messages": []});
    let (normalized, errors) = validate_import_payload(&[duplicated.clone(), duplicated, good]);
    assert_eq!(normalized.len(), 2, "{normalized:?}");
    assert_eq!(normalized[0]["session"]["id"], json!("same"));
    assert_eq!(normalized[1]["session"]["id"], json!("good"));
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["index"], json!(1));
    assert_eq!(errors[0]["session_id"], json!("same"));
    assert!(errors[0]["error"]
        .as_str()
        .is_some_and(|error| error.contains("duplicate session id")));

    let too_many: Vec<Value> = (0..=IMPORT_MAX_MESSAGES_PER_SESSION)
        .map(|_| json!({"role": "user", "content": "m"}))
        .collect();
    let (normalized, errors) =
        validate_import_payload(&[json!({"id": "big", "messages": too_many})]);
    assert!(normalized.is_empty());
    assert_eq!(
        errors[0]["error"],
        json!("messages exceeds the per-session import limit")
    );
}

#[test]
fn import_enforces_byte_and_total_message_limits() {
    let oversized = json!({
        "id": "huge",
        "messages": [],
        "system_prompt": "x".repeat(5 * 1024 * 1024 + 64),
    });
    let (normalized, errors) = validate_import_payload(&[oversized]);
    assert!(normalized.is_empty());
    assert_eq!(
        errors[0]["error"],
        json!("session exceeds the import size limit")
    );

    let messages: Vec<Value> = (0..8_334)
        .map(|_| json!({"role": "user", "content": "m"}))
        .collect();
    let sessions: Vec<Value> = (0..6)
        .map(|index| json!({"id": format!("s{index}"), "messages": messages}))
        .collect();
    let (normalized, errors) = validate_import_payload(&sessions);
    assert_eq!(normalized.len(), 5, "{errors:?}");
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert_eq!(errors[0]["index"], json!(5));
    assert_eq!(
        errors[0]["error"],
        json!("messages exceeds the total import limit")
    );
}

#[test]
fn import_rule_caps_the_session_count_and_returns_partial_results() {
    let too_many: Vec<Value> = (0..=500)
        .map(|index| json!({"id": format!("s{index}")}))
        .collect();
    assert_eq!(
        code(evaluate(
            Rule::ImportPayload,
            &json!({"sessions": too_many})
        )),
        "invalid_params"
    );

    let dispatched = allowed(evaluate(
        Rule::ImportPayload,
        &json!({
            "sessions": [
                {"id": "good", "messages": []},
                {"id": "", "messages": []},
            ],
        }),
    ));
    assert_eq!(dispatched["sessions"].as_array().map(Vec::len), Some(1));
    assert_eq!(dispatched["errors"].as_array().map(Vec::len), Some(1));
    assert_eq!(dispatched["errors"][0]["index"], json!(1));
}

// ── Results ──────────────────────────────────────────────────────────────────────────────

#[test]
fn compaction_projects_the_turn_suffix_and_keeps_the_anchor_row() {
    let result = json!({
        "usage": {"calls": 1},
        "result": {
            "tools": [{"name": "terminal"}],
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "hello", "api_content": "hello-api"},
                {"role": "assistant", "content": "hi"},
            ],
            "current_turn_user_idx": 1,
        },
    });
    let compacted = compact_result(&result, Some(&json!("hello")));
    assert_eq!(
        compacted["result"]["messages"],
        json!([{"role": "assistant", "content": "hi"}])
    );
    assert!(compacted["result"].get("tools").is_none());
    assert!(compacted["result"].get("current_turn_user_idx").is_none());
    assert_eq!(
        compacted["result"]["_messages_are_turn_suffix"],
        json!(true)
    );
    assert_eq!(
        compacted["result"]["_turn_user_row"],
        json!({"role": "user", "content": "hello", "api_content": "hello-api"})
    );
    assert_eq!(compacted["usage"], json!({"calls": 1}));

    let dispatched = allowed(evaluate(
        Rule::CompactResult,
        &json!({"result": result, "user_message": "hello"}),
    ));
    assert_eq!(dispatched["result"], compacted);
}

#[test]
fn compaction_reanchor_table() {
    let messages = json!([
        {"role": "system", "content": "sys"},
        {"role": "user", "content": "hello"},
        {"role": "assistant", "content": "hi"},
    ]);
    let array = messages.as_array().expect("array");
    assert_eq!(reanchor_current_turn_user_idx(array, &json!("hello")), 1);
    assert_eq!(reanchor_current_turn_user_idx(array, &json!("missing")), 1);
    assert_eq!(reanchor_current_turn_user_idx(&[], &json!("missing")), -1);

    let last_match = json!([
        {"role": "user", "content": "same"},
        {"role": "assistant", "content": "a"},
        {"role": "user", "content": "same"},
    ]);
    assert_eq!(
        reanchor_current_turn_user_idx(last_match.as_array().expect("array"), &json!("same")),
        2
    );

    let steer = json!([
        {"role": "user", "content": "turn", "display_kind": "steer"},
        {"role": "assistant", "content": "a"},
    ]);
    assert_eq!(
        reanchor_current_turn_user_idx(steer.as_array().expect("array"), &json!("turn")),
        -1
    );

    let handoff = json!([
        {"role": "user", "content": "[CONTEXT COMPACTION — REFERENCE ONLY] summary"},
        {"role": "assistant", "content": "a"},
    ]);
    assert_eq!(
        reanchor_current_turn_user_idx(handoff.as_array().expect("array"), &json!("q")),
        -1
    );

    let merged = json!([
        {
            "role": "user",
            "content": "prior text[END OF PRIOR CONTEXT — COMPACTION SUMMARY BELOW][CONTEXT COMPACTION — REFERENCE ONLY] summary"
        },
        {"role": "assistant", "content": "a"},
    ]);
    assert_eq!(live_user_content(&merged[0]), Some(json!("prior text")));
    assert_eq!(
        reanchor_current_turn_user_idx(merged.as_array().expect("array"), &json!("prior text")),
        0
    );

    let synthetic = json!([
        {"role": "user", "content": "[Your active task list was preserved across context compression]\n- task"},
        {"role": "assistant", "content": "a"},
    ]);
    assert_eq!(
        reanchor_current_turn_user_idx(synthetic.as_array().expect("array"), &json!("task")),
        -1
    );
}

#[test]
fn live_user_content_table() {
    let cases: &[(Value, Option<Value>)] = &[
        (json!({"role": "assistant", "content": "hi"}), None),
        (json!({"role": "user", "content": "   "}), None),
        (
            json!({"role": "user", "content": "typed"}),
            Some(json!("typed")),
        ),
        (
            json!({"role": "user", "content": "steer text", "display_kind": "steer"}),
            Some(json!("steer text")),
        ),
        (
            json!({"role": "user", "content": "hidden text", "display_kind": "hidden"}),
            None,
        ),
        (
            json!({"role": "user", "content": "...", "_compressed_summary": true}),
            None,
        ),
        (
            json!({
                "role": "user",
                "content": "[CONTEXT COMPACTION — REFERENCE ONLY] summary\n--- END OF CONTEXT SUMMARY — respond to the message below, not the summary above ---live",
            }),
            Some(json!("live")),
        ),
    ];
    for (message, expected) in cases {
        assert_eq!(
            live_user_content(message),
            *expected,
            "live view of {message}"
        );
    }
}

#[test]
fn compaction_leaves_compressed_and_already_projected_messages_alone() {
    let compressed = json!({
        "result": {
            "messages": [{"role": "user", "content": "summary"}],
            "_compressed": true,
            "current_turn_user_idx": 0,
        },
    });
    let compacted = compact_result(&compressed, Some(&json!("q")));
    assert_eq!(compacted, compressed);

    let projected = json!({
        "result": {
            "messages": [{"role": "user", "content": "q"}],
            "_messages_are_turn_suffix": true,
        },
    });
    let compacted = compact_result(&projected, Some(&json!("q")));
    assert_eq!(compacted, projected);

    let not_an_object = json!("raw");
    assert_eq!(compact_result(&not_an_object, None), not_an_object);
    let no_result = json!({"status": "ok"});
    assert_eq!(compact_result(&no_result, None), no_result);
}

#[test]
fn result_read_fence_table() {
    let cases: Vec<(ResultRead, &str, Value)> = vec![
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: true,
                authority_epoch: None,
                owner_epoch: None,
                generation: None,
                current_generation: None,
            },
            "ok",
            json!({"readable": true}),
        ),
        (
            ResultRead {
                status: ExecutionState::Started,
                has_result: true,
                authority_epoch: None,
                owner_epoch: None,
                generation: None,
                current_generation: None,
            },
            "ok",
            json!({"readable": false}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: false,
                authority_epoch: None,
                owner_epoch: None,
                generation: None,
                current_generation: None,
            },
            "ok",
            json!({"readable": false}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: true,
                authority_epoch: Some(4),
                owner_epoch: Some(4),
                generation: Some(9),
                current_generation: Some(9),
            },
            "ok",
            json!({"readable": true, "pending": false}),
        ),
        (
            ResultRead {
                status: ExecutionState::Started,
                has_result: false,
                authority_epoch: Some(4),
                owner_epoch: Some(4),
                generation: Some(9),
                current_generation: Some(9),
            },
            "ok",
            json!({"readable": false, "pending": true}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: false,
                authority_epoch: Some(4),
                owner_epoch: Some(4),
                generation: Some(9),
                current_generation: Some(9),
            },
            "storage_unavailable",
            json!({"code": "storage_unavailable"}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: true,
                authority_epoch: Some(4),
                owner_epoch: Some(3),
                generation: Some(9),
                current_generation: Some(9),
            },
            "stale_generation",
            json!({"code": "stale_generation"}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: true,
                authority_epoch: Some(4),
                owner_epoch: Some(4),
                generation: Some(9),
                current_generation: Some(10),
            },
            "stale_generation",
            json!({"code": "stale_generation"}),
        ),
        (
            ResultRead {
                status: ExecutionState::Terminal,
                has_result: true,
                authority_epoch: Some(4),
                owner_epoch: None,
                generation: None,
                current_generation: None,
            },
            "invalid_params",
            json!({"code": "invalid_params"}),
        ),
    ];
    for (read, expected_code, expected_value) in cases {
        let direct = match read_result(&read) {
            Ok(value) => value,
            Err(refusal) => json!({"code": refusal.code}),
        };
        assert_eq!(direct, expected_value, "{read:?}");
        assert_eq!(
            direct.get("code").and_then(Value::as_str).unwrap_or("ok"),
            expected_code
        );
        let dispatched = evaluate(
            Rule::ReadResult,
            &json!({
                "status": read.status.as_str(),
                "has_result": read.has_result,
                "authority_epoch": read.authority_epoch,
                "owner_epoch": read.owner_epoch,
                "generation": read.generation,
                "current_generation": read.current_generation,
            }),
        );
        match dispatched {
            Verdict::Allow(value) => assert_eq!(value, expected_value),
            Verdict::Refuse(refusal) => {
                assert_eq!(json!({"code": refusal.code}), expected_value)
            }
        }
    }
}

#[test]
fn malformed_contexts_refuse_without_panicking() {
    assert_eq!(
        code(evaluate(Rule::TurnFreshness, &json!({}))),
        "invalid_params"
    );
    assert_eq!(
        code(evaluate(Rule::SessionId, &json!({"value": 5}))),
        "invalid_params"
    );
    assert_eq!(
        code(evaluate(Rule::ResumeSurface, &json!({"source": "cli"}))),
        "invalid_params"
    );
    assert_eq!(
        code(evaluate(Rule::TerminalWinner, &json!({"claim": "bogus"}))),
        "invalid_params"
    );
    assert_eq!(
        code(evaluate(Rule::ImportPayload, &json!({"sessions": "nope"}))),
        "invalid_params"
    );
    assert_eq!(
        code(evaluate(Rule::MintSessionId, &json!({"now_unix": "soon"}))),
        "invalid_params"
    );
}
