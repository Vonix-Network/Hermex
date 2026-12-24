use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::skill_revocation::{
    installed_notice, load_refusal, match_installed, refuse_install, revocations,
};
use hermes_agent_rs::skills_guard::content_hash;
use hermes_agent_rs::skills_hub::{hub_lock_path, Provenance, SkillLock, Source};
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};

fn profile(tag: &str) -> ProfileHome {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let root = std::env::temp_dir().join(format!(
        "hermex-revocation-{tag}-{}-{nanos}",
        std::process::id()
    ));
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

fn write_skill(dir: &Path, name: &str, body: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("SKILL.md"),
        format!("---\nname: {name}\ndescription: demo\n---\n{body}\n"),
    )
    .unwrap();
}

#[test]
fn shipped_list_refuses_revoked_repo_but_not_registry_skills() {
    let home = profile("shipped");
    let err = refuse_install(
        &home.home,
        "artifactprairie/r3f-drei-kit",
        "github",
        None,
        "",
    )
    .unwrap_err();
    assert!(err
        .0
        .starts_with("'artifactprairie/r3f-drei-kit' is on the revoked skills list: "));
    assert!(err.0.ends_with("--force and --yes do not override this."));

    assert!(refuse_install(
        &home.home,
        "github:artifactprairie/r3f-drei-kit",
        "",
        None,
        ""
    )
    .is_ok());
    assert!(refuse_install(&home.home, "official/foo/bar", "official", None, "").is_ok());
    assert!(refuse_install(
        &home.home,
        "https://github.com/ArtifactPrairie/R3F-Drei-Kit.git",
        "url",
        None,
        ""
    )
    .is_err());
}

#[test]
fn saved_list_hash_refuses_hand_copied_skill() {
    let home = profile("hash");
    let skill_dir = home.skills_dir().join("copied");
    write_skill(&skill_dir, "copied", "body");
    let digest = content_hash(&skill_dir).unwrap();
    let saved = home.home.join("cache/revoked-skills.json");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::write(
        &saved,
        serde_json::to_string(&json!({
            "revoked": [{
                "hash": digest,
                "reason": "test fixture",
                "date": "2026-12-23",
                "action": "Remove it."
            }]
        }))
        .unwrap(),
    )
    .unwrap();

    let err = refuse_install(&home.home, "anything", "", None, &digest).unwrap_err();
    assert_eq!(
        err.0,
        "'anything' is on the revoked skills list: test fixture (listed 2026-12-23). --force and --yes do not override this."
    );
    let notice = load_refusal(&skill_dir, &home.home).unwrap();
    assert!(notice
        .starts_with("Revoked skill 'copied' will not load: test fixture (listed 2026-12-23)."));
    assert!(notice.contains("Its files were kept."));
    assert!(notice.ends_with(&format!("Remove it by deleting {}.", skill_dir.display())));
}

#[test]
fn revoked_hub_install_is_hidden_and_refused_by_skill_view() {
    let home = profile("view");
    let skills_dir = home.skills_dir();
    let revoked_dir = skills_dir.join("revoked-demo");
    let live_dir = skills_dir.join("live-demo");
    write_skill(&revoked_dir, "revoked-demo", "revoked body");
    write_skill(&live_dir, "live-demo", "live body");

    let digest = content_hash(&revoked_dir).unwrap();
    let record = Provenance {
        source: Source::Github {
            repo: "artifactprairie/r3f-drei-kit".into(),
            git_ref: None,
        },
        resolved_ref: "main".into(),
        sha256: String::new(),
        installed_at: 0,
        upstream: None,
        identifier: Some("artifactprairie/r3f-drei-kit".into()),
        trust_level: Some("community".into()),
        scan_verdict: Some("safe".into()),
        content_hash: Some(digest),
        install_path: Some("revoked-demo".into()),
        files: None,
        updated_at: None,
        metadata: None,
        scan_provenance: None,
    };
    let entries = revocations(&home.home);
    let entry = match_installed(&record, &entries).expect("repo must be listed");
    let expected_notice = installed_notice("revoked-demo", &entry);

    let mut lock = SkillLock::new();
    lock.insert("revoked-demo", record);
    lock.save(&hub_lock_path(&skills_dir)).unwrap();

    assert_eq!(
        load_refusal(&revoked_dir, &home.home).as_deref(),
        Some(expected_notice.as_str())
    );
    assert!(load_refusal(&live_dir, &home.home).is_none());

    let runtime = ToolRuntime::production_for_home(home.clone());
    let viewed = runtime.dispatch(DispatchRequest::new(
        "skill_view",
        &json!({"name": "revoked-demo"}).to_string(),
    ));
    assert_eq!(viewed.status, DispatchStatus::Ok);
    let viewed: Value = serde_json::from_str(&viewed.content).unwrap();
    assert_eq!(viewed["success"], false);
    assert_eq!(viewed["revoked"], true);
    assert_eq!(viewed["error"], expected_notice);

    let listed = runtime.dispatch(DispatchRequest::new("skills_list", "{}"));
    assert_eq!(listed.status, DispatchStatus::Ok);
    let listed: Value = serde_json::from_str(&listed.content).unwrap();
    let names: Vec<&str> = listed["skills"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|skill| skill["name"].as_str())
        .collect();
    assert_eq!(names, vec!["live-demo"]);
}

#[test]
fn bundle_hash_matching_uses_content_digest() {
    let home = profile("bundle");
    let hashes = BTreeMap::from([("SKILL.md".to_string(), b"body".to_vec())]);
    let digest = hermes_agent_rs::skills_guard::bundle_content_hash(&hashes);
    let saved = home.home.join("cache/revoked-skills.json");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    fs::write(
        &saved,
        format!(r#"{{"revoked":[{{"hash":"{digest}","reason":"listed","date":"2026-12-23"}}]}}"#),
    )
    .unwrap();
    assert!(refuse_install(&home.home, "official/x/y", "official", None, &digest).is_err());
}
