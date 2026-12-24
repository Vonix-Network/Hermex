//! Skills hub parity: source parsing, search-result shaping, install planning, provenance and
//! the lock file.
//!
//! Everything runs offline: catalog payloads are `&str` fixtures below, never fetched.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_agent_rs::skills_hub::{
    check_hub_updates, entries_from_clawhub, entries_from_github, parse_source, plan_install,
    sha256_hex, verify_install, verify_install_with_policy, HubEntry, HubError, InstallPlan,
    Provenance, SkillLock, Source, TrustLevel, UpdateStatus, VerificationPolicy,
    ACCEPTED_SOURCE_FORMS, PROVENANCE_FILE, SKILL_FILE,
};

// Fixtures shaped like the upstream REST/catalog responses (strings only, no network).
const GITHUB_SEARCH: &str = r#"{
  "total_count": 2,
  "items": [
    {
      "name": "skill-creator",
      "full_name": "openai/skills",
      "description": "Create and package agent skills",
      "version": "1.4.0",
      "default_branch": "main"
    },
    {
      "name": "spreadsheets",
      "owner": {"login": "anthropics"},
      "description": "Work with spreadsheets",
      "default_branch": "main"
    }
  ]
}"#;

const GITHUB_EMPTY: &str = r#"{"total_count": 0, "items": []}"#;

const CLAWHUB_FLAT: &str = r#"{
  "items": [
    {
      "slug": "blender-bpy",
      "displayName": "Blender Bpy Enhanced",
      "summary": "Drive Blender from Python",
      "latestVersion": "0.9.2",
      "tags": ["3d"]
    },
    {
      "slug": "no-version",
      "name": "No Version",
      "description": "No version field at all"
    }
  ]
}"#;

const CLAWHUB_NESTED: &str = r#"{
  "skills": [
    {
      "skill": {
        "slug": "owner-style",
        "name": "Owner Style",
        "summary": "Wrapped listing shape"
      },
      "latestVersion": {"version": "2.0.0", "createdAt": "2026-01-01"}
    }
  ]
}"#;

fn tmp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after epoch")
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "hermes-skills-hub-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn github_entry() -> HubEntry {
    HubEntry::new(
        "skill-creator",
        Source::Github {
            repo: "openai/skills".to_string(),
            git_ref: Some("v1".to_string()),
        },
        "Create and package agent skills",
    )
    .with_version("1.4.0")
}

fn clawhub_entry() -> HubEntry {
    HubEntry::new(
        "blender-bpy",
        Source::ClawHub {
            slug: "blender-bpy".to_string(),
        },
        "Drive Blender from Python",
    )
    .with_version("0.9.2")
}

fn lock_with(plan: &InstallPlan) -> SkillLock {
    let mut lock = SkillLock::new();
    lock.insert(plan.entry.name.clone(), plan.provenance.clone());
    lock
}

#[test]
fn parses_every_accepted_source_form() {
    assert_eq!(
        parse_source("official").expect("official"),
        Source::Official
    );
    assert_eq!(
        parse_source("  Official ").expect("official is case-insensitive"),
        Source::Official
    );
    assert_eq!(
        parse_source("github:openai/skills").expect("github"),
        Source::Github {
            repo: "openai/skills".to_string(),
            git_ref: None
        }
    );
    assert_eq!(
        parse_source("github:openai/skills@v1.2.0").expect("github ref"),
        Source::Github {
            repo: "openai/skills".to_string(),
            git_ref: Some("v1.2.0".to_string())
        }
    );
    assert_eq!(
        parse_source("clawhub:blender-bpy").expect("clawhub"),
        Source::ClawHub {
            slug: "blender-bpy".to_string()
        }
    );
    assert_eq!(
        parse_source("skillssh:acme/tools/read-pdf").expect("skillssh"),
        Source::SkillsSh {
            slug: "acme/tools/read-pdf".to_string()
        }
    );
    assert_eq!(
        parse_source("https://example.com/skills/SKILL.md").expect("url"),
        Source::Custom {
            url: "https://example.com/skills/SKILL.md".to_string()
        }
    );
}

#[test]
fn parsed_sources_round_trip_through_their_identity() {
    for raw in [
        "official",
        "github:openai/skills",
        "github:openai/skills@release/2026",
        "clawhub:blender-bpy",
        "skillssh:acme/tools/read-pdf",
        "https://example.com/skills/SKILL.md",
    ] {
        let parsed = parse_source(raw).expect(raw);
        assert_eq!(parsed.identity(), raw);
        assert_eq!(parse_source(&parsed.identity()).expect(raw), parsed);
    }
}

#[test]
fn bare_word_is_refused_with_the_accepted_forms() {
    let error = parse_source("blender-bpy").expect_err("bare word is not a source");
    assert!(matches!(error, HubError::UnknownSource { .. }));
    let message = error.to_string();
    assert_eq!(
        ACCEPTED_SOURCE_FORMS,
        "official, github:owner/repo, github:owner/repo@ref, clawhub:<slug>, skillssh:<slug>, https://<url>"
    );
    for form in [
        "official",
        "github:owner/repo@ref",
        "clawhub:<slug>",
        "https://",
    ] {
        assert!(
            message.contains(form),
            "message must list {form}: {message}"
        );
    }
}

#[test]
fn unusable_recognised_sources_are_typed_errors() {
    for raw in [
        "github:",
        "github:openai",
        "github:openai/skills@",
        "github:../evil",
        "clawhub:",
        "clawhub:../evil",
        "skillssh:",
    ] {
        let error = parse_source(raw).expect_err(raw);
        assert!(
            matches!(error, HubError::InvalidSource { .. }),
            "{raw} produced {error:?}"
        );
    }
    let http = parse_source("http://example.com/SKILL.md").expect_err("http is refused");
    assert!(matches!(http, HubError::InvalidSource { .. }));
    assert!(http.to_string().contains("https"));
}

#[test]
fn plan_lays_out_the_profile_skills_directory() {
    let root = tmp_dir("plan-layout");
    let entry = github_entry();
    let plan = plan_install(&entry, &root).expect("plan");
    assert_eq!(plan.base_dir, root);
    assert_eq!(plan.target, root.join("skill-creator"));
    assert_eq!(plan.files, vec![SKILL_FILE.to_string()]);
    assert_eq!(plan.provenance.source, entry.source);
    assert_eq!(plan.provenance.resolved_ref, "v1");
    assert_eq!(
        plan.provenance.upstream.as_deref(),
        Some("https://github.com/openai/skills")
    );
    assert_eq!(plan.provenance.sha256.len(), 64);
    assert!(plan.provenance.installed_at > 0);
    assert_eq!(plan.sidecar_path(), plan.target.join(PROVENANCE_FILE));
    assert_eq!(plan.policy, VerificationPolicy::RequireVerified);
    fs::remove_dir_all(&root).ok();
}

#[test]
fn plan_refuses_unsafe_skill_names() {
    let root = tmp_dir("plan-unsafe");
    for name in ["../evil", "a/b", "", "Readme", "index", "skill", "9lives"] {
        let entry = HubEntry::new(name, Source::Official, "nope");
        let error = plan_install(&entry, &root).expect_err(name);
        assert!(
            matches!(error, HubError::InvalidSkillName { .. }),
            "{name:?} produced {error:?}"
        );
    }
    fs::remove_dir_all(&root).ok();
}

#[test]
fn destination_with_another_provenance_is_refused() {
    let root = tmp_dir("plan-conflict");
    let clawhub = plan_install(&clawhub_entry(), &root).expect("clawhub plan");
    fs::create_dir_all(&clawhub.target).expect("target dir");
    fs::write(
        clawhub.sidecar_path(),
        serde_json::to_vec(&clawhub.provenance).expect("encode provenance"),
    )
    .expect("write sidecar");

    let error = plan_install(
        &HubEntry::new(
            "blender-bpy",
            Source::Github {
                repo: "openai/skills".to_string(),
                git_ref: Some("v1".to_string()),
            },
            "a different skill with the same name",
        ),
        &root,
    )
    .expect_err("different source is refused");
    match &error {
        HubError::DestinationConflict {
            existing, incoming, ..
        } => {
            assert_eq!(existing, "clawhub:blender-bpy");
            assert_eq!(incoming, "github:openai/skills@v1");
        }
        other => panic!("expected destination conflict, got {other:?}"),
    }
    assert!(error.to_string().contains("refusing to overwrite"));

    // Same source again is an update, not a takeover.
    let same = plan_install(&clawhub_entry(), &root).expect("same source may update");
    assert_eq!(same.target, clawhub.target);

    // A hand-written directory has no provenance: still refused rather than clobbered.
    let other = root.join("skill-creator");
    fs::create_dir_all(&other).expect("other dir");
    let error = plan_install(&github_entry(), &root).expect_err("unknown provenance is refused");
    match error {
        HubError::DestinationConflict { existing, .. } => {
            assert_eq!(existing, "<no provenance>");
        }
        other => panic!("expected destination conflict, got {other:?}"),
    }
    fs::remove_dir_all(&root).ok();
}

#[test]
fn verify_accepts_a_matching_lock_record() {
    let root = tmp_dir("verify-ok");
    let plan = plan_install(&github_entry(), &root).expect("plan");
    let lock = lock_with(&plan);
    verify_install(&plan, &lock).expect("matching provenance verifies");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn verify_refuses_a_missing_or_mismatched_record() {
    let root = tmp_dir("verify-mismatch");
    let plan = plan_install(&github_entry(), &root).expect("plan");

    let missing = verify_install(&plan, &SkillLock::new()).expect_err("no record");
    assert!(matches!(missing, HubError::NotInstalled { .. }));

    let mut lock = lock_with(&plan);
    let mut provenance = lock.get("skill-creator").expect("record").clone();
    provenance.sha256 = sha256_hex(b"some other bundle");
    lock.insert("skill-creator", provenance);
    let error = verify_install(&plan, &lock).expect_err("hash mismatch");
    match &error {
        HubError::HashMismatch {
            name,
            expected,
            found,
        } => {
            assert_eq!(name, "skill-creator");
            assert_eq!(found, &plan.provenance.sha256);
            assert_ne!(expected, found);
        }
        other => panic!("expected hash mismatch, got {other:?}"),
    }

    let mut lock = lock_with(&plan);
    let mut provenance = lock.get("skill-creator").expect("record").clone();
    provenance.source = Source::Official;
    lock.insert("skill-creator", provenance);
    let error = verify_install(&plan, &lock).expect_err("source mismatch");
    assert!(matches!(error, HubError::SourceMismatch { .. }));
    fs::remove_dir_all(&root).ok();
}

#[test]
fn verify_refuses_unknown_trust_unless_policy_allows_it() {
    let root = tmp_dir("verify-trust");
    let plan = plan_install(&clawhub_entry(), &root).expect("plan");
    assert_eq!(plan.entry.trust, TrustLevel::Unknown);
    let lock = lock_with(&plan);

    let error = verify_install(&plan, &lock).expect_err("verification required");
    match &error {
        HubError::UnverifiedSource { name, trust } => {
            assert_eq!(name, "blender-bpy");
            assert_eq!(*trust, TrustLevel::Unknown);
        }
        other => panic!("expected unverified source, got {other:?}"),
    }

    verify_install_with_policy(&plan, &lock, VerificationPolicy::AllowUnverified)
        .expect("explicit policy allows community content");

    let official = plan_install(
        &HubEntry::new("core-skill", Source::Official, "curated"),
        &root,
    )
    .expect("official plan");
    assert_eq!(official.entry.trust, TrustLevel::Official);
    verify_install(&official, &lock_with(&official)).expect("official passes the default policy");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn edited_plan_is_detected() {
    let root = tmp_dir("verify-tamper");
    let mut plan = plan_install(&github_entry(), &root).expect("plan");
    let lock = lock_with(&plan);
    plan.files.push("scripts/run.sh".to_string());
    let error = verify_install(&plan, &lock).expect_err("plan edited after planning");
    assert!(matches!(error, HubError::PlanTampered { .. }));
    fs::remove_dir_all(&root).ok();
}

#[test]
fn lock_round_trips_every_source_shape() {
    let mut lock = SkillLock::new();
    for entry in [
        github_entry(),
        clawhub_entry(),
        HubEntry::new(
            "read-pdf",
            Source::SkillsSh {
                slug: "acme/tools/read-pdf".to_string(),
            },
            "read PDFs",
        ),
        HubEntry::new("core-skill", Source::Official, "curated"),
        HubEntry::new(
            "direct",
            Source::Custom {
                url: "https://example.com/direct/SKILL.md".to_string(),
            },
            "direct url",
        ),
    ] {
        let root = tmp_dir("lock-sources");
        let plan = plan_install(&entry, &root).expect("plan");
        lock.insert(plan.entry.name.clone(), plan.provenance);
        fs::remove_dir_all(&root).ok();
    }
    assert_eq!(lock.len(), 5);
    assert_eq!(lock.version, 1);

    let encoded = lock.to_json().expect("encode lock");
    let decoded = SkillLock::from_json(&encoded).expect("decode lock");
    assert_eq!(decoded, lock);
    assert_eq!(decoded.get("skill-creator"), lock.get("skill-creator"));
}

#[test]
fn lock_saves_and_loads_from_disk() {
    let root = tmp_dir("lock-file");
    let path = root.join("skills/.hub/lock.json");
    let plan = plan_install(&github_entry(), &root).expect("plan");
    let lock = lock_with(&plan);
    lock.save(&path).expect("save lock");
    assert_eq!(SkillLock::load(&path).expect("load lock"), lock);

    let absent = root.join("skills/.hub/missing.json");
    assert!(SkillLock::load(&absent)
        .expect("absent lock is empty")
        .is_empty());

    fs::write(&path, "not a lock").expect("write junk");
    let error = SkillLock::load(&path).expect_err("junk lock is refused");
    assert!(matches!(error, HubError::LockFormat(_)));
    fs::remove_dir_all(&root).ok();
}

#[test]
fn lock_refuses_an_unknown_schema_version() {
    let error =
        SkillLock::from_json(r#"{"version": 2, "installed": {}}"#).expect_err("unknown version");
    assert!(matches!(error, HubError::LockFormat(_)));
}

#[test]
fn github_payload_shapes_entries() {
    let entries = entries_from_github(GITHUB_SEARCH).expect("github payload");
    assert_eq!(entries.len(), 2);

    assert_eq!(entries[0].name, "skill-creator");
    assert_eq!(
        entries[0].source,
        Source::Github {
            repo: "openai/skills".to_string(),
            git_ref: None
        }
    );
    assert_eq!(entries[0].description, "Create and package agent skills");
    assert_eq!(entries[0].version.as_deref(), Some("1.4.0"));
    assert_eq!(entries[0].trust, TrustLevel::Verified);

    assert_eq!(entries[1].name, "spreadsheets");
    assert_eq!(
        entries[1].source,
        Source::Github {
            repo: "anthropics/spreadsheets".to_string(),
            git_ref: None
        }
    );
    assert_eq!(entries[1].version, None);

    assert!(entries_from_github(GITHUB_EMPTY)
        .expect("empty result set is valid")
        .is_empty());
}

#[test]
fn clawhub_payload_shapes_flat_and_nested_entries() {
    let flat = entries_from_clawhub(CLAWHUB_FLAT).expect("flat payload");
    assert_eq!(flat.len(), 2);
    assert_eq!(flat[0].name, "Blender Bpy Enhanced");
    assert_eq!(
        flat[0].source,
        Source::ClawHub {
            slug: "blender-bpy".to_string()
        }
    );
    assert_eq!(flat[0].description, "Drive Blender from Python");
    assert_eq!(flat[0].version.as_deref(), Some("0.9.2"));
    assert_eq!(flat[0].trust, TrustLevel::Unknown);
    assert_eq!(flat[1].version, None);

    let nested = entries_from_clawhub(CLAWHUB_NESTED).expect("nested payload");
    assert_eq!(nested.len(), 1);
    assert_eq!(nested[0].name, "Owner Style");
    assert_eq!(nested[0].version.as_deref(), Some("2.0.0"));
    assert_eq!(
        nested[0].source,
        Source::ClawHub {
            slug: "owner-style".to_string()
        }
    );
}

#[test]
fn malformed_payloads_are_typed_errors() {
    for (kind, payload) in [
        ("github", "{not json"),
        ("github", "[]"),
        ("github", r#"{"total_count": 0}"#),
        ("github", r#"{"items": "nope"}"#),
        ("github", r#"{"items": [{"description": "no identity"}]}"#),
        (
            "github",
            r#"{"items": [{"full_name": "only-one-segment"}]}"#,
        ),
        ("clawhub", ""),
        ("clawhub", r#"{"skills": null}"#),
        ("clawhub", r#"{"items": [{"displayName": "no slug"}]}"#),
        (
            "clawhub",
            r#"{"items": [{"slug": "x", "latestVersion": 42}]}"#,
        ),
    ] {
        let error = match kind {
            "github" => entries_from_github(payload),
            _ => entries_from_clawhub(payload),
        }
        .expect_err(payload);
        match error {
            HubError::MalformedPayload { kind: got, detail } => {
                assert_eq!(got, kind);
                assert!(!detail.is_empty());
            }
            other => panic!("{kind} {payload:?} produced {other:?}"),
        }
    }
}

#[test]
fn provenance_serde_keeps_the_source_tag() {
    let root = tmp_dir("provenance-serde");
    let plan = plan_install(&github_entry(), &root).expect("plan");
    let text = serde_json::to_string(&plan.provenance).expect("encode");
    assert!(text.contains("\"kind\":\"github\""));
    let decoded: Provenance = serde_json::from_str(&text).expect("decode");
    assert_eq!(decoded, plan.provenance);
    fs::remove_dir_all(&root).ok();
}

#[test]
fn hub_update_check_reports_statuses_and_fails_closed() {
    let root = tmp_dir("update-check");
    let skills_dir = root.join("skills");
    fs::create_dir_all(&skills_dir).expect("skills dir");
    let v1 = BTreeMap::from([(SKILL_FILE.to_string(), b"# v1\n".to_vec())]);
    let v2 = BTreeMap::from([(SKILL_FILE.to_string(), b"# v2\n".to_vec())]);
    let v1_hash = hermes_agent_rs::skills_guard::bundle_content_hash(&v1);
    let v2_hash = hermes_agent_rs::skills_guard::bundle_content_hash(&v2);

    let mut lock = SkillLock::new();
    let mut add =
        |name: &str, source: Source, identifier: &str, install_path: &str, content_hash: &str| {
            let mut provenance = plan_install(&HubEntry::new(name, source, "fixture"), &skills_dir)
                .expect("plan fixture")
                .provenance;
            provenance.identifier = Some(identifier.to_string());
            provenance.install_path = Some(install_path.to_string());
            provenance.content_hash = Some(content_hash.to_string());
            lock.insert(name, provenance);
        };
    add(
        "demo",
        Source::Official,
        "official/notes/demo",
        "notes/demo",
        &v1_hash,
    );
    add(
        "edited",
        Source::Official,
        "official/edited",
        "edited",
        &v1_hash,
    );
    add("gone", Source::Official, "official/gone", "gone", &v1_hash);
    add(
        "invalid",
        Source::Official,
        "official/invalid",
        "../escape/invalid",
        &v1_hash,
    );
    add(
        "remote",
        Source::ClawHub {
            slug: "remote".to_string(),
        },
        "clawhub:remote",
        "remote",
        &v1_hash,
    );
    drop(add);

    for rel in ["notes/demo", "edited", "remote"] {
        let dir = skills_dir.join(rel);
        fs::create_dir_all(&dir).expect("install dir");
        fs::write(dir.join(SKILL_FILE), "# installed\n").expect("installed skill");
    }

    let fetches = Cell::new(0);
    let results = check_hub_updates(&lock, &skills_dir, None, |identifier, provenance| {
        fetches.set(fetches.get() + 1);
        match (provenance.source.clone(), identifier) {
            (Source::Official, "official/notes/demo") => Some(v1.clone()),
            (Source::Official, "official/edited") => Some(v2.clone()),
            _ => None,
        }
    });
    assert_eq!(results.len(), 5);
    assert_eq!(fetches.get(), 3, "orphaned/invalid entries must not fetch");
    let by_name: BTreeMap<&str, _> = results.iter().map(|row| (row.name.as_str(), row)).collect();

    assert_eq!(by_name["demo"].source_id(), "official");
    assert_eq!(by_name["demo"].status.label(), "up_to_date");
    match &by_name["demo"].status {
        UpdateStatus::UpToDate {
            current_hash,
            latest_hash,
        } => {
            assert_eq!(current_hash, &v1_hash);
            assert_eq!(latest_hash, &v1_hash);
        }
        other => panic!("expected up_to_date, got {other:?}"),
    }

    assert_eq!(by_name["edited"].status.label(), "update_available");
    assert!(by_name["edited"].status.is_update_available());
    match &by_name["edited"].status {
        UpdateStatus::UpdateAvailable {
            current_hash,
            latest_hash,
        } => {
            assert_eq!(current_hash, &v1_hash);
            assert_eq!(latest_hash, &v2_hash);
        }
        other => panic!("expected update_available, got {other:?}"),
    }

    assert_eq!(by_name["gone"].status, UpdateStatus::Orphaned);
    assert!(matches!(
        &by_name["invalid"].status,
        UpdateStatus::InvalidInstall { .. }
    ));
    assert_eq!(by_name["remote"].status, UpdateStatus::Unavailable);

    let filtered = check_hub_updates(&lock, &skills_dir, Some("demo"), |_, _| Some(v1.clone()));
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].name, "demo");
    assert!(
        check_hub_updates(&lock, &skills_dir, Some("missing"), |_, _| Some(v1.clone())).is_empty()
    );

    fs::remove_dir_all(&root).ok();
}
