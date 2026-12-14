use hermes_agent_rs::plugins::{
    self, discover_plugins, DiscoveredPlugin, PluginActivationPolicy, PluginActivationState,
    PluginDiscoveryRoot, PluginErrorCode, PluginLifecycle, PluginLifecycleError,
    PluginLifecycleStatus, PluginRegistry, PluginScope, PluginTransactionJournal,
    PluginTransactionObserver, PluginTransactionPhase, RemovePluginOptions,
    PLUGIN_LIFECYCLE_FORMAT_VERSION, SUPPORTED_MANIFEST_VERSION,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempHome {
    path: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hermes-plugin-lifecycle-{}-{label}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp home must be creatable");
        Self { path }
    }

    fn join(&self, relative: &str) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn manifest_doc(
    name: &str,
    version: &str,
    manifest_version: Option<u32>,
    capabilities: &[&str],
) -> String {
    let mut text = format!("name: {name}\nversion: \"{version}\"\n");
    if let Some(version) = manifest_version {
        text.push_str(&format!("manifest_version: {version}\n"));
    }
    text.push_str("description: \"Lifecycle fixture plugin.\"\n");
    text.push_str("transport: in_process\nentrypoint: main.py\n");
    text.push_str(&format!("capabilities: [{}]\n", capabilities.join(", ")));
    text.push_str("provides_tools: []\nprovides_hooks: []\nrequires_env: []\n");
    text
}

fn write_plugin(directory: &Path, name: &str, version: &str, body: &str) {
    fs::create_dir_all(directory).unwrap();
    fs::write(
        directory.join("plugin.yaml"),
        manifest_doc(name, version, None, &[]),
    )
    .unwrap();
    fs::write(directory.join("main.py"), body).unwrap();
}

fn source_plugin(home: &TempHome, label: &str, name: &str, version: &str, body: &str) -> PathBuf {
    let directory = home.join(&format!("sources/{label}"));
    write_plugin(&directory, name, version, body);
    directory
}

#[test]
fn discovery_is_deterministic_and_later_roots_win() {
    let home = TempHome::new("discovery-order");
    let bundled = home.join("bundled");
    let user = home.join("user");
    let project = home.join("project");
    // Created out of order on purpose: listing order must not depend on it.
    write_plugin(&bundled.join("zeta"), "zeta", "0.1.0", "");
    write_plugin(&bundled.join("category/beta"), "beta", "0.1.0", "");
    write_plugin(&bundled.join("alpha"), "alpha", "0.1.0", "");
    write_plugin(&user.join("alpha"), "alpha", "0.2.0", "");
    write_plugin(&project.join("alpha"), "alpha", "0.3.0", "");

    let roots = [
        PluginDiscoveryRoot::new(PluginScope::Bundled, bundled.clone()),
        PluginDiscoveryRoot::new(PluginScope::User, user.clone()),
        PluginDiscoveryRoot::new(PluginScope::Project, project.clone()),
    ];
    let first = discover_plugins(&roots);
    assert_eq!(
        first.keys().collect::<Vec<_>>(),
        ["alpha", "category/beta", "zeta"]
    );
    assert!(first.rejected.is_empty());

    let alpha = first
        .plugins
        .iter()
        .find(|plugin| plugin.key == "alpha")
        .unwrap();
    assert_eq!(alpha.scope, PluginScope::Project);
    assert_eq!(alpha.manifest.version, "0.3.0");
    assert_eq!(alpha.manifest.manifest_version, 1);
    let category = first
        .plugins
        .iter()
        .find(|plugin| plugin.key == "category/beta")
        .unwrap();
    assert_eq!(category.scope, PluginScope::Bundled);
    assert_eq!(category.manifest.name, "beta");

    let second = discover_plugins(&roots);
    assert_eq!(first, second);
}

#[test]
fn discovery_refuses_a_newer_manifest_and_keeps_the_rest() {
    let home = TempHome::new("discovery-version");
    let root = home.join("user");
    write_plugin(&root.join("current"), "current", "0.1.0", "");
    let newer = root.join("newer");
    fs::create_dir_all(&newer).unwrap();
    fs::write(
        newer.join("plugin.yaml"),
        manifest_doc("newer", "0.1.0", Some(SUPPORTED_MANIFEST_VERSION + 1), &[]),
    )
    .unwrap();
    let v2 = root.join("v2");
    fs::create_dir_all(&v2).unwrap();
    fs::write(
        v2.join("plugin.yaml"),
        manifest_doc("v2", "0.1.0", Some(SUPPORTED_MANIFEST_VERSION), &[]),
    )
    .unwrap();

    let report = discover_plugins(&[PluginDiscoveryRoot::new(PluginScope::User, root.clone())]);
    assert_eq!(report.keys().collect::<Vec<_>>(), ["current", "v2"]);
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(
        report.rejected[0].error.code,
        PluginErrorCode::UnsupportedManifestVersion
    );
    assert_eq!(report.rejected[0].key.as_deref(), Some("newer"));

    let error = plugins::parse_manifest(&manifest_doc(
        "newer",
        "0.1.0",
        Some(SUPPORTED_MANIFEST_VERSION + 1),
        &[],
    ))
    .unwrap_err();
    assert_eq!(error.code, PluginErrorCode::UnsupportedManifestVersion);
    let parsed = plugins::parse_manifest(&manifest_doc(
        "v2",
        "0.1.0",
        Some(SUPPORTED_MANIFEST_VERSION),
        &[],
    ))
    .unwrap();
    assert_eq!(parsed.manifest_version, SUPPORTED_MANIFEST_VERSION);
    let error = plugins::parse_manifest(
        "name: v2\nversion: \"0.1.0\"\nmanifest_version: \"2\"\ndescription: x\ntransport: \
         in_process\nentrypoint: main.py\ncapabilities: []\n",
    )
    .unwrap_err();
    assert_eq!(error.code, PluginErrorCode::UnsupportedManifestVersion);
}

#[test]
fn discovery_refuses_an_impostor_of_a_bundled_key() {
    let home = TempHome::new("discovery-impostor");
    let bundled = home.join("bundled");
    let user = home.join("user");
    write_plugin(&bundled.join("kanban"), "kanban", "0.1.0", "bundled");
    write_plugin(&user.join("other"), "kanban", "0.9.0", "impostor");

    let roots = [
        PluginDiscoveryRoot::new(PluginScope::Bundled, bundled.clone()),
        PluginDiscoveryRoot::new(PluginScope::User, user.clone()),
    ];
    let report = discover_plugins(&roots);
    assert_eq!(report.plugins.len(), 1);
    assert_eq!(report.plugins[0].key, "kanban");
    assert_eq!(report.plugins[0].scope, PluginScope::Bundled);
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(
        report.rejected[0].error.code,
        PluginErrorCode::DuplicatePlugin
    );
    assert_eq!(report.rejected[0].key.as_deref(), Some("other"));

    // The documented override is a directory with the bundled plugin's own name.
    write_plugin(&user.join("kanban"), "kanban", "1.0.0", "override");
    let report = discover_plugins(&roots);
    assert_eq!(report.plugins.len(), 1);
    assert_eq!(report.plugins[0].scope, PluginScope::User);
    assert_eq!(report.plugins[0].manifest.version, "1.0.0");
    assert_eq!(report.rejected.len(), 1);
    assert_eq!(report.rejected[0].key.as_deref(), Some("other"));
}

#[test]
fn manifest_capability_declarations_fail_closed() {
    let unknown = manifest_doc(
        "capabilities",
        "0.1.0",
        None,
        &["tools.override", "network.everything"],
    );
    let error = plugins::parse_manifest(&unknown).unwrap_err();
    assert_eq!(error.code, PluginErrorCode::UnknownCapability);

    let duplicate = manifest_doc(
        "capabilities",
        "0.1.0",
        None,
        &["tools.override", "tools.override"],
    );
    let error = plugins::parse_manifest(&duplicate).unwrap_err();
    assert_eq!(error.code, PluginErrorCode::DuplicateCapability);

    let too_many = vec!["tools.override"; 17];
    let error = plugins::parse_manifest(&manifest_doc("capabilities", "0.1.0", None, &too_many))
        .unwrap_err();
    assert_eq!(error.code, PluginErrorCode::InvalidValue);

    let accepted = plugins::parse_manifest(&manifest_doc(
        "capabilities",
        "0.1.0",
        None,
        &["tools.override", "llm.side_question"],
    ))
    .unwrap();
    assert_eq!(accepted.capabilities.len(), 2);
}

#[test]
fn discovered_plugins_register_under_path_keys_and_plan_in_order() {
    let home = TempHome::new("registry-keys");
    let root = home.join("user");
    write_plugin(&root.join("zeta"), "zeta", "0.1.0", "");
    write_plugin(&root.join("category/beta"), "beta", "0.1.0", "");
    write_plugin(&root.join("alpha"), "alpha", "0.1.0", "");

    let report = discover_plugins(&[PluginDiscoveryRoot::new(PluginScope::User, root.clone())]);
    let mut registry = PluginRegistry::new();
    let mut registered: Vec<DiscoveredPlugin> = Vec::new();
    for plugin in report.plugins {
        registry.register_discovered(&plugin).unwrap();
        registered.push(plugin);
    }
    assert_eq!(registry.len(), 3);
    assert_eq!(registry.get("category/beta").unwrap().manifest.name, "beta");
    assert!(registry.get("beta").is_none());
    let error = registry.register_discovered(&registered[0]).unwrap_err();
    assert_eq!(error.code, PluginErrorCode::DuplicatePlugin);

    let mut policy = PluginActivationPolicy::new();
    policy.enable("category/beta");
    let plan = registry.activation_plan(&policy);
    assert_eq!(
        plan.iter()
            .map(|plugin| plugin.key.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "category/beta", "zeta"]
    );
    assert_eq!(plan[0].state, PluginActivationState::Disabled);
    assert_eq!(plan[1].state, PluginActivationState::Active);
}

struct AbortAt(PluginTransactionPhase);

impl PluginTransactionObserver for AbortAt {
    fn observe(&self, phase: PluginTransactionPhase) -> Result<(), PluginLifecycleError> {
        if phase == self.0 {
            return Err(PluginLifecycleError::Io(format!(
                "injected abort at {phase:?}"
            )));
        }
        Ok(())
    }
}

#[test]
fn install_records_the_plugin_and_refuses_a_second_install() {
    let home = TempHome::new("install");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let source = source_plugin(&home, "one", "alpha", "0.1.0", "print('v1')\n");
    let record = lifecycle.install(&source).unwrap();
    assert_eq!(record.name, "alpha");
    assert_eq!(record.version, "0.1.0");
    assert_eq!(record.manifest_version, 1);
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "print('v1')\n"
    );

    let state: Value =
        serde_json::from_str(&fs::read_to_string(lifecycle.state_path()).unwrap()).unwrap();
    assert_eq!(state["version"], PLUGIN_LIFECYCLE_FORMAT_VERSION);
    assert_eq!(state["installed"]["alpha"]["version"], "0.1.0");
    let list = lifecycle.list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].status, PluginLifecycleStatus::Inactive);

    let error = lifecycle.install(&source).unwrap_err();
    assert!(
        matches!(&error, PluginLifecycleError::AlreadyInstalled(key) if key == "alpha"),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "print('v1')\n"
    );

    let empty = home.join("sources/empty");
    fs::create_dir_all(&empty).unwrap();
    let error = lifecycle.install(&empty).unwrap_err();
    assert!(
        matches!(error, PluginLifecycleError::InvalidSource(_)),
        "{error:?}"
    );
    assert!(lifecycle
        .list()
        .unwrap()
        .iter()
        .all(|entry| entry.key != "empty"));
}

#[test]
fn lifecycle_listing_is_sorted_by_key() {
    let home = TempHome::new("listing");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let zeta = source_plugin(&home, "zeta", "zeta", "0.1.0", "");
    let alpha = source_plugin(&home, "alpha", "alpha", "0.1.0", "");
    lifecycle.install(&zeta).unwrap();
    lifecycle.install(&alpha).unwrap();
    assert_eq!(
        lifecycle
            .list()
            .unwrap()
            .iter()
            .map(|entry| entry.key.as_str())
            .collect::<Vec<_>>(),
        ["alpha", "zeta"]
    );
}

#[test]
fn update_restores_the_previous_tree_and_state_when_a_phase_aborts() {
    let home = TempHome::new("update-rollback");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let v1 = source_plugin(&home, "v1", "alpha", "0.1.0", "v1\n");
    lifecycle.install(&v1).unwrap();
    lifecycle.enable("alpha").unwrap();

    for (label, phase, version) in [
        (
            "abort-published",
            PluginTransactionPhase::Published,
            "0.2.0",
        ),
        (
            "abort-state-recorded",
            PluginTransactionPhase::StateRecorded,
            "0.3.0",
        ),
        ("abort-backed-up", PluginTransactionPhase::BackedUp, "0.4.0"),
    ] {
        let candidate = source_plugin(&home, label, "alpha", version, version);
        let error = lifecycle
            .update_with_observer(&candidate, &AbortAt(phase))
            .unwrap_err();
        assert!(
            matches!(&error, PluginLifecycleError::Io(detail) if detail.contains("injected abort")),
            "{error:?}"
        );
        assert_eq!(
            fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
            "v1\n"
        );
        let list = lifecycle.list().unwrap();
        assert_eq!(list[0].version, "0.1.0");
        assert_eq!(list[0].status, PluginLifecycleStatus::Enabled);
        assert!(!lifecycle.journal_path().exists());
        assert!(!lifecycle.transactions_dir().join("backup").exists());
        assert!(!lifecycle.transactions_dir().join("staged").exists());
    }

    let v2 = source_plugin(&home, "v2", "alpha", "0.2.0", "v2\n");
    lifecycle.update(&v2).unwrap();
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "v2\n"
    );
    assert_eq!(lifecycle.list().unwrap()[0].version, "0.2.0");
}

#[test]
fn update_refuses_a_newer_manifest_before_touching_the_installed_tree() {
    let home = TempHome::new("update-version");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let v1 = source_plugin(&home, "v1", "alpha", "0.1.0", "v1\n");
    lifecycle.install(&v1).unwrap();

    let candidate = home.join("sources/newer");
    write_plugin(&candidate, "alpha", "9.9.9", "v9\n");
    fs::write(
        candidate.join("plugin.yaml"),
        manifest_doc("alpha", "9.9.9", Some(SUPPORTED_MANIFEST_VERSION + 1), &[]),
    )
    .unwrap();
    let error = lifecycle.update(&candidate).unwrap_err();
    assert!(
        matches!(
            &error,
            PluginLifecycleError::Plugin(plugin_error)
                if plugin_error.code == PluginErrorCode::UnsupportedManifestVersion
        ),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "v1\n"
    );
    assert_eq!(lifecycle.list().unwrap()[0].version, "0.1.0");
}

#[test]
fn enable_and_disable_are_atomic_and_idempotent() {
    let home = TempHome::new("toggle");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let source = source_plugin(&home, "alpha", "alpha", "0.1.0", "");
    lifecycle.install(&source).unwrap();

    assert_eq!(
        lifecycle.list().unwrap()[0].status,
        PluginLifecycleStatus::Inactive
    );
    assert!(lifecycle.enable("alpha").unwrap());
    assert!(!lifecycle.enable("alpha").unwrap());
    assert_eq!(
        lifecycle.list().unwrap()[0].status,
        PluginLifecycleStatus::Enabled
    );
    let state: Value =
        serde_json::from_str(&fs::read_to_string(lifecycle.state_path()).unwrap()).unwrap();
    assert_eq!(state["enabled"], serde_json::json!(["alpha"]));
    assert_eq!(state["disabled"], serde_json::json!([]));

    assert!(lifecycle.disable("alpha").unwrap());
    assert!(!lifecycle.disable("alpha").unwrap());
    assert_eq!(
        lifecycle.list().unwrap()[0].status,
        PluginLifecycleStatus::Disabled
    );
    let state: Value =
        serde_json::from_str(&fs::read_to_string(lifecycle.state_path()).unwrap()).unwrap();
    assert_eq!(state["enabled"], serde_json::json!([]));
    assert_eq!(state["disabled"], serde_json::json!(["alpha"]));

    for error in [
        lifecycle.enable("missing").unwrap_err(),
        lifecycle.disable("missing").unwrap_err(),
    ] {
        assert!(
            matches!(&error, PluginLifecycleError::NotInstalled(key) if key == "missing"),
            "{error:?}"
        );
    }
}

#[test]
fn removal_keeps_data_unless_purge_is_requested() {
    let home = TempHome::new("remove-data");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let source = source_plugin(&home, "alpha", "alpha", "0.1.0", "");
    lifecycle.install(&source).unwrap();
    lifecycle.disable("alpha").unwrap();

    let data = lifecycle.plugin_data_path("alpha");
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.json"), "{\"keep\":true}").unwrap();
    lifecycle
        .remove("alpha", RemovePluginOptions::default())
        .unwrap();
    assert!(!lifecycle.plugins_dir().join("alpha").exists());
    assert!(data.join("state.json").exists());
    assert!(lifecycle.list().unwrap().is_empty());
    let state: Value =
        serde_json::from_str(&fs::read_to_string(lifecycle.state_path()).unwrap()).unwrap();
    assert!(state["installed"].as_object().unwrap().is_empty());
    assert!(state["enabled"].as_array().unwrap().is_empty());
    assert!(state["disabled"].as_array().unwrap().is_empty());

    lifecycle.install(&source).unwrap();
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("state.json"), "{}").unwrap();
    lifecycle
        .remove("alpha", RemovePluginOptions { purge_data: true })
        .unwrap();
    assert!(!data.exists());

    let error = lifecycle
        .remove("alpha", RemovePluginOptions::default())
        .unwrap_err();
    assert!(
        matches!(&error, PluginLifecycleError::NotInstalled(key) if key == "alpha"),
        "{error:?}"
    );
}

#[test]
fn plugin_data_namespace_is_stable_and_collision_resistant() {
    let namespace = plugins::plugin_data_namespace("dashboard_auth/basic");
    assert!(namespace.starts_with("agent-plugin-dashboard_auth-basic-"));
    assert_eq!(
        namespace,
        plugins::plugin_data_namespace("dashboard_auth/basic")
    );
    assert_ne!(
        plugins::plugin_data_namespace("a/b"),
        plugins::plugin_data_namespace("a-b")
    );
}

#[test]
fn remove_restores_the_tree_and_state_when_a_phase_aborts() {
    let home = TempHome::new("remove-rollback");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let source = source_plugin(&home, "alpha", "alpha", "0.1.0", "v1\n");
    lifecycle.install(&source).unwrap();
    lifecycle.enable("alpha").unwrap();

    let error = lifecycle
        .remove_with_observer(
            "alpha",
            RemovePluginOptions::default(),
            &AbortAt(PluginTransactionPhase::StateRecorded),
        )
        .unwrap_err();
    assert!(
        matches!(&error, PluginLifecycleError::Io(detail) if detail.contains("injected abort")),
        "{error:?}"
    );
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "v1\n"
    );
    let list = lifecycle.list().unwrap();
    assert_eq!(list[0].key, "alpha");
    assert_eq!(list[0].status, PluginLifecycleStatus::Enabled);
    assert!(!lifecycle.journal_path().exists());

    lifecycle
        .remove("alpha", RemovePluginOptions::default())
        .unwrap();
    assert!(!lifecycle.plugins_dir().join("alpha").exists());
    assert!(lifecycle.list().unwrap().is_empty());
}

#[test]
fn open_recovers_a_transaction_interrupted_after_publication() {
    let home = TempHome::new("recover-update");
    {
        let lifecycle = PluginLifecycle::open(&home.path).unwrap();
        let v1 = source_plugin(&home, "v1", "alpha", "0.1.0", "v1\n");
        lifecycle.install(&v1).unwrap();

        // Simulate a process killed after publishing the new tree and before recording state:
        // old tree parked in the backup, new tree in place, journal still on disk.
        let target = lifecycle.plugins_dir().join("alpha");
        fs::rename(&target, lifecycle.transactions_dir().join("backup")).unwrap();
        write_plugin(&target, "alpha", "0.2.0", "v2\n");
        let previous_state = fs::read_to_string(lifecycle.state_path()).unwrap();
        let journal = PluginTransactionJournal {
            version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
            operation: "update".to_owned(),
            key: "alpha".to_owned(),
            phase: PluginTransactionPhase::Published,
            had_previous: true,
            previous_state: Some(previous_state),
        };
        fs::write(
            lifecycle.journal_path(),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
    }

    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "v1\n"
    );
    let list = lifecycle.list().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].version, "0.1.0");
    assert!(!lifecycle.journal_path().exists());
    assert!(!lifecycle.transactions_dir().join("backup").exists());
}

#[test]
fn open_keeps_a_transaction_interrupted_after_the_commit_point() {
    let home = TempHome::new("recover-commit");
    {
        let lifecycle = PluginLifecycle::open(&home.path).unwrap();
        let v1 = source_plugin(&home, "v1", "alpha", "0.1.0", "v1\n");
        lifecycle.install(&v1).unwrap();
        let previous_state = fs::read_to_string(lifecycle.state_path()).unwrap();

        // The backup is already deleted and the new state recorded: the old tree no longer exists,
        // so recovery must keep the new tree + new state instead of rolling back to a version that
        // cannot be restored.
        let target = lifecycle.plugins_dir().join("alpha");
        fs::remove_dir_all(&target).unwrap();
        write_plugin(&target, "alpha", "0.2.0", "v2\n");
        fs::write(
            lifecycle.state_path(),
            "{\"version\":1,\"enabled\":[],\"disabled\":[],\"installed\":{\"alpha\":\
             {\"name\":\"alpha\",\"version\":\"0.2.0\",\"manifest_version\":1}}}",
        )
        .unwrap();
        let journal = PluginTransactionJournal {
            version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
            operation: "update".to_owned(),
            key: "alpha".to_owned(),
            phase: PluginTransactionPhase::StateRecorded,
            had_previous: true,
            previous_state: Some(previous_state),
        };
        fs::write(
            lifecycle.journal_path(),
            serde_json::to_vec_pretty(&journal).unwrap(),
        )
        .unwrap();
    }

    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    assert_eq!(
        fs::read_to_string(lifecycle.plugins_dir().join("alpha/main.py")).unwrap(),
        "v2\n"
    );
    assert_eq!(lifecycle.list().unwrap()[0].version, "0.2.0");
    assert!(!lifecycle.journal_path().exists());
}

#[test]
fn open_discards_a_first_install_interrupted_after_publication() {
    let home = TempHome::new("recover-install");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    let target = lifecycle.plugins_dir().join("alpha");
    write_plugin(&target, "alpha", "0.1.0", "v1\n");
    let journal = PluginTransactionJournal {
        version: PLUGIN_LIFECYCLE_FORMAT_VERSION,
        operation: "install".to_owned(),
        key: "alpha".to_owned(),
        phase: PluginTransactionPhase::Published,
        had_previous: false,
        previous_state: None,
    };
    fs::write(
        lifecycle.journal_path(),
        serde_json::to_vec_pretty(&journal).unwrap(),
    )
    .unwrap();
    drop(lifecycle);

    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    assert!(!lifecycle.plugins_dir().join("alpha").exists());
    assert!(lifecycle.list().unwrap().is_empty());
    assert!(!lifecycle.journal_path().exists());
}

#[test]
fn lifecycle_refuses_an_unsupported_state_version() {
    let home = TempHome::new("state-version");
    let lifecycle = PluginLifecycle::open(&home.path).unwrap();
    fs::write(
        lifecycle.state_path(),
        "{\"version\":99,\"enabled\":[],\"disabled\":[],\"installed\":{}}",
    )
    .unwrap();
    let error = lifecycle.state().unwrap_err();
    assert!(
        matches!(error, PluginLifecycleError::UnsupportedFormatVersion(99)),
        "{error:?}"
    );
    let source = source_plugin(&home, "alpha", "alpha", "0.1.0", "");
    let error = lifecycle.install(&source).unwrap_err();
    assert!(
        matches!(error, PluginLifecycleError::UnsupportedFormatVersion(99)),
        "{error:?}"
    );
    assert!(!lifecycle.plugins_dir().join("alpha").exists());
}
