use hermes_config::{
    profile_scope::{HomeResolver, ProfileScope},
    session_store::{SessionRecord, SessionStore},
};
use std::{
    env, fs,
    path::PathBuf,
    sync::Arc,
    thread,
    time::{SystemTime, UNIX_EPOCH},
};

fn temp_home(label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock before unix epoch")
        .as_nanos();
    let path = env::temp_dir().join(format!(
        "hermes-config-{label}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&path).expect("create temporary home");
    path
}

#[test]
fn home_resolution_uses_explicit_then_environment_then_platform_default() {
    let explicit = PathBuf::from("/explicit/hermes");
    let environment = PathBuf::from("/environment/hermes");
    let platform = PathBuf::from("/platform/hermes");

    let resolver = HomeResolver::from_sources(
        Some(explicit.clone()),
        Some(environment.clone()),
        platform.clone(),
    );
    assert_eq!(resolver.explicit_override(), Some(explicit.as_path()));
    assert_eq!(resolver.environment_home(), Some(environment.as_path()));
    assert_eq!(resolver.platform_default(), platform.as_path());
    assert_eq!(
        resolver.resolve_scope("worker").expect("scope").profile(),
        "worker"
    );
    assert_eq!(
        resolver.scope("worker").expect("scope alias").profile(),
        "worker"
    );
    assert_eq!(resolver.resolve(), explicit);
    assert_eq!(
        HomeResolver::from_sources(None, Some(environment.clone()), platform.clone()).resolve(),
        environment
    );
    assert_eq!(
        HomeResolver::from_sources(None, None, platform.clone()).resolve(),
        platform
    );

    let before = env::var_os("HERMES_HOME");
    let resolved = HomeResolver::new(Some(PathBuf::from("/explicit/no-env-mutation"))).resolve();
    assert_eq!(resolved, PathBuf::from("/explicit/no-env-mutation"));
    assert_eq!(env::var_os("HERMES_HOME"), before);
}

#[test]
fn profile_paths_are_isolated_and_reject_traversal() {
    let home = temp_home("paths");
    let default_scope = ProfileScope::new(&home, "default").expect("default scope");
    let worker_scope = ProfileScope::new(&home, "worker").expect("worker scope");

    assert_eq!(default_scope.profile_dir(), home);
    assert_eq!(default_scope.profile(), "default");
    assert_eq!(default_scope.profile_name(), "default");
    assert_eq!(
        default_scope.config_path(),
        default_scope.home().join("config.yaml")
    );
    assert_eq!(
        worker_scope.profile_dir(),
        worker_scope.home().join("profiles").join("worker")
    );
    assert_ne!(
        default_scope.session_store_path(),
        worker_scope.session_store_path()
    );
    assert!(ProfileScope::new(&home, "../escape").is_err());
    assert!(worker_scope.scoped_path("../escape").is_err());

    fs::remove_dir_all(default_scope.home()).expect("remove temporary home");
}

#[test]
fn session_store_atomically_round_trips_stable_records() {
    let home = temp_home("roundtrip");
    let scope = ProfileScope::new(&home, "worker").expect("worker scope");
    let store = SessionStore::open(scope.clone()).expect("open session store");
    assert_eq!(store.scope().profile_name(), "worker");
    let first = SessionRecord::new("session-1", "hello\n\"quoted\" 🌙").expect("record");

    store.append(&first).expect("append first record");
    let second = store.create("generated").expect("generated record");
    let report = store.read_report().expect("read records");
    assert_eq!(report.malformed_records, 0);
    assert_eq!(report.records, vec![first.clone(), second.clone()]);
    assert_eq!(store.read_all().expect("read all records"), report.records);
    assert_eq!(report.records[1].id, second.id);
    assert!(store.path().exists());

    let temporary_files = fs::read_dir(store.path().parent().expect("store parent"))
        .expect("read store parent")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
        .count();
    assert_eq!(temporary_files, 0);

    fs::remove_dir_all(home).expect("remove temporary home");
}

#[test]
fn session_store_decodes_surrogate_pair_escapes() {
    let home = temp_home("surrogate");
    let scope = ProfileScope::new(&home, "worker").expect("worker scope");
    let store = SessionStore::open(scope).expect("open session store");
    fs::write(
        store.path(),
        "{\"id\":\"pair\",\"payload\":\"\\ud83c\\udf19\"}\n",
    )
    .expect("write surrogate record");

    let report = store.read_report().expect("read surrogate record");
    assert_eq!(report.malformed_records, 0);
    assert_eq!(report.records[0].payload, "🌙");

    fs::remove_dir_all(home).expect("remove temporary home");
}

#[test]
fn malformed_json_lines_are_skipped_and_reported() {
    let home = temp_home("malformed");
    let scope = ProfileScope::new(&home, "worker").expect("worker scope");
    let store = SessionStore::open(scope).expect("open session store");
    let valid = SessionRecord::new("valid", "kept").expect("record");
    store.append(&valid).expect("append valid record");

    let original = fs::read_to_string(store.path()).expect("read store file");
    fs::write(
        store.path(),
        format!("not-json\n{{\"id\":\"trailing\",\"payload\":\"bad\",}}\n{original}"),
    )
    .expect("prepend malformed records");

    let report = store.read_report().expect("read malformed store");
    assert_eq!(report.records, vec![valid]);
    assert_eq!(report.malformed_records, 2);

    fs::remove_dir_all(home).expect("remove temporary home");
}

#[test]
fn concurrent_appends_preserve_every_record() {
    let home = temp_home("concurrent");
    let scope = ProfileScope::new(&home, "worker").expect("worker scope");
    let store = Arc::new(SessionStore::open(scope).expect("open session store"));
    let handles = (0..8)
        .map(|index| {
            let store = Arc::clone(&store);
            thread::spawn(move || {
                let record =
                    SessionRecord::new(format!("session-{index}"), format!("payload-{index}"))
                        .expect("record");
                store.append(&record).expect("concurrent append");
            })
        })
        .collect::<Vec<_>>();

    for handle in handles {
        handle.join().expect("append thread");
    }

    let report = store.read_report().expect("read concurrent records");
    assert_eq!(report.malformed_records, 0);
    assert_eq!(report.records.len(), 8);
    for index in 0..8 {
        assert!(report
            .records
            .iter()
            .any(|record| record.id == format!("session-{index}")));
    }

    fs::remove_dir_all(home).expect("remove temporary home");
}
