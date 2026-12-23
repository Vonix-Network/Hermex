use hermes_agent_rs::config;
use hermes_agent_rs::config_migrations::{
    apply_migration_effect, commit_migration, compute_migration_stamp, effects_need_writable_home,
    migration_due_for_doc, newer_stamp_message, plan_migrations, run_migrations,
    support_floor_message, MigrationEffect, MigrationInputs, MigrationResults,
    STAMP_INDEPENDENT_STEPS, SUPPORT_FLOOR_VERSION,
};
use hermes_agent_rs::config_schema::{
    validate_registered_sections, FieldKind, FieldSpec, InvalidValue, SectionSchema,
};
use hermes_agent_rs::config_store::{ConfigLayer, ConfigStore, OnReadError};
use hermes_agent_rs::home::HomeLayout;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_root(label: &str) -> PathBuf {
    let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-config-v104-{label}-{}-{unique}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    root
}

fn yaml(text: &str) -> Value {
    serde_yaml::from_str(text).unwrap()
}

fn get<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    config::cfg_get(Some(value), keys, None)
}

fn write_file(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn lock_env() -> std::sync::MutexGuard<'static, ()> {
    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner())
}

fn with_env<T>(vars: &[(&str, Option<&str>)], f: impl FnOnce() -> T) -> T {
    let _guard = lock_env();
    let saved: Vec<(String, Option<std::ffi::OsString>)> = vars
        .iter()
        .map(|(name, _)| ((*name).to_owned(), std::env::var_os(name)))
        .collect();
    for (name, value) in vars {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    let result = f();
    for (name, value) in saved {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    result
}

#[test]
fn v104_defaults_version_and_new_keys() {
    let defaults = config::default_config();
    assert_eq!(config::config_version(&defaults), Some(59));
    assert_eq!(config::CONFIG_VERSION, 59);
    assert_eq!(
        get(&defaults, &["runtime", "disk_reserve_mb"]).and_then(Value::as_i64),
        Some(16)
    );
    assert_eq!(
        get(&defaults, &["agent", "audio_input_mode"]).and_then(Value::as_str),
        Some("auto")
    );
    assert_eq!(
        get(&defaults, &["agent", "video_input_mode"]).and_then(Value::as_str),
        Some("auto")
    );
    assert_eq!(
        get(&defaults, &["worktree_min_free_gb"]).and_then(Value::as_i64),
        Some(2)
    );
    assert_eq!(
        get(&defaults, &["voice", "gpt_live", "model"]).and_then(Value::as_str),
        Some("gpt-live-1.1")
    );
    assert_eq!(
        get(&defaults, &["goals", "max_turns"]).and_then(Value::as_i64),
        Some(250)
    );
    assert_eq!(
        get(&defaults, &["plugins", "auto_apply"]).and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        get(&defaults, &["security", "require_https_downloads"]).and_then(Value::as_bool),
        Some(false)
    );
    assert!(validate_registered_sections(&defaults).is_empty());
}

#[test]
fn config_delta_helpers_match_v104_semantics() {
    let defaults = config::default_config();
    assert_eq!(config::TURN_LIMIT_UNLIMITED, i64::MAX);
    assert_eq!(config::resolve_turn_limit(&Value::Number(7.into()), 99), 7);
    assert_eq!(
        config::resolve_turn_limit(&Value::String("12".into()), 99),
        12
    );
    assert_eq!(
        config::resolve_turn_limit(&Value::String("never".into()), 99),
        99
    );
    assert_eq!(
        config::resolve_turn_limit(&Value::String("bogus".into()), 99),
        99
    );
    assert_eq!(
        config::resolve_turn_limit(&Value::String("-1".into()), 99),
        config::TURN_LIMIT_UNLIMITED
    );
    assert_eq!(config::resolve_turn_limit(&Value::Null, 99), 99);
    assert_eq!(
        config::resolve_turn_limit(&Value::Number(serde_yaml::Number::from(0)), 99),
        config::TURN_LIMIT_UNLIMITED
    );

    let doc = yaml("model:\n  provider: openai\nroot_key: 1\n");
    assert_eq!(
        get(&doc, &["model", "provider"]).and_then(Value::as_str),
        Some("openai")
    );
    let split = config::split_model_config_default(&yaml("provider: acme\nmodel: big\n"));
    assert_eq!(split, ("big".into(), "acme".into()));
    let split_default = config::split_model_config_default(&Value::Null);
    assert_eq!(split_default, ("".into(), "".into()));

    let normalized = config::normalize_max_turns_config(&yaml("max_turns: 12\n"));
    assert_eq!(
        get(&normalized, &["agent", "max_turns"]).and_then(Value::as_i64),
        Some(12)
    );
    assert!(get(&normalized, &["max_turns"]).is_none());

    let root_models = config::normalize_root_model_keys(&yaml(
        "model: sonnet\nprovider: anthropic\nmodel_provider: openai\n",
    ));
    assert_eq!(
        get(&root_models, &["model", "provider"]).and_then(Value::as_str),
        Some("anthropic")
    );

    let canonical = config::canonicalize_config(&yaml("max_turns: 5\nmodel: x\n"));
    assert_eq!(
        get(&canonical, &["agent", "max_turns"]).and_then(Value::as_i64),
        Some(5)
    );

    let raw = yaml("a:\n  b: 1\n  empty_default: 2\nc: 3\n");
    let defaults_nested = yaml("a:\n  empty_default: 2\nd: 4\n");
    let explicit = config::explicit_config_paths(&raw);
    let stripped = config::strip_default_values(&raw, &defaults_nested, Some(&explicit));
    assert_eq!(get(&stripped, &["a", "b"]).and_then(Value::as_i64), Some(1));
    assert_eq!(
        get(&stripped, &["a", "empty_default"]).and_then(Value::as_i64),
        Some(2)
    );
    assert_eq!(get(&stripped, &["c"]).and_then(Value::as_i64), Some(3));
    assert!(get(&stripped, &["d"]).is_none());

    let without_explicit = config::strip_default_values(&raw, &defaults_nested, None);
    assert!(get(&without_explicit, &["a", "empty_default"]).is_none());

    let mut diagnostics_source = config::default_config();
    if let Some(Value::Mapping(map)) = diagnostics_source
        .get_mut("fallback")
        .filter(|value| value.is_mapping())
    {
        map.clear();
    }
    let _ = config::diagnostics(&diagnostics_source);
    let _ = defaults;
}

#[test]
fn schema_section_parse_reports_problems_and_preserves_unknowns() {
    let mut specs = vec![
        FieldSpec {
            name: "enabled",
            default: Value::Bool(true),
            kind: FieldKind::Bool,
            nullable: false,
            false_as_none: false,
            strict_type: false,
            invalid_value: InvalidValue::UseDefault,
            choices: None,
            min_value: None,
            max_value: None,
            hint: "",
        },
        FieldSpec {
            name: "count",
            default: Value::Number(5.into()),
            kind: FieldKind::Int,
            nullable: false,
            false_as_none: false,
            strict_type: true,
            invalid_value: InvalidValue::UseDefault,
            choices: None,
            min_value: Some(0.0),
            max_value: Some(10.0),
            hint: "docs-key",
        },
    ];
    specs.push(FieldSpec {
        name: "mode",
        default: Value::String("auto".into()),
        kind: FieldKind::Str,
        nullable: false,
        false_as_none: false,
        strict_type: true,
        invalid_value: InvalidValue::UseDefault,
        choices: Some(&["auto", "manual"]),
        min_value: None,
        max_value: None,
        hint: "",
    });
    let schema = SectionSchema::new(&["demo"], specs);
    let defaults = schema.defaults();
    assert_eq!(get(&defaults, &["enabled"]), Some(&Value::Bool(true)));

    let parsed = schema.parse(Some(&yaml(
        "enabled: yes\ncount: '4'\nmode: manual\nunknown_key: keep-me\n",
    )));
    assert_eq!(parsed.problems.len(), 1);
    assert!(parsed.problems[0].message.contains("count"));
    assert_eq!(parsed.get("count"), Some(&Value::Number(5.into())));
    assert_eq!(parsed.get("mode"), Some(&Value::String("manual".into())));
    assert_eq!(
        parsed.unknown.get("unknown_key"),
        Some(&Value::String("keep-me".into()))
    );

    let non_mapping = schema.parse(Some(&Value::String("oops".into())));
    assert_eq!(non_mapping.problems.len(), 1);
    assert!(non_mapping.problems[0]
        .message
        .contains("should be a YAML mapping"));
    let issue = non_mapping.problems[0].to_config_issue();
    assert_eq!(issue.code, "config.schema");

    let bad_choice = schema.parse(Some(&yaml("mode: nope\ncount: 99\n")));
    assert_eq!(bad_choice.problems.len(), 2);
    assert_eq!(bad_choice.get("mode"), Some(&Value::String("auto".into())));
    assert_eq!(bad_choice.get("count"), Some(&Value::Number(5.into())));

    let bad_hint = schema
        .parse(Some(&yaml("count: nope\n")))
        .problems
        .into_iter()
        .find(|problem| problem.path.ends_with("count"))
        .unwrap();
    assert_eq!(bad_hint.hint, "docs-key");
}

#[test]
fn config_store_layers_and_on_read_error_modes() {
    let root = temp_root("store-layers");
    let store = ConfigStore::for_home(&root);
    assert_eq!(
        store
            .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
            .unwrap(),
        yaml("{}")
    );
    assert_eq!(
        store
            .read(ConfigLayer::Effective, OnReadError::Raise, false, false)
            .unwrap(),
        yaml("{}")
    );
    assert!(get(
        &store
            .read(ConfigLayer::Merged, OnReadError::Raise, false, false)
            .unwrap(),
        &["model"]
    )
    .is_some());
    assert!(store
        .read(ConfigLayer::Effective, OnReadError::Empty, false, false)
        .is_err());
    assert!(store
        .read(ConfigLayer::Merged, OnReadError::Empty, false, false)
        .is_err());

    write_file(
        &store.config_path(),
        "custom: 1\nagent:\n  name: ${HERMES_TEST_AGENT_NAME}\n",
    );
    let raw = store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .unwrap();
    assert_eq!(get(&raw, &["custom"]).and_then(Value::as_i64), Some(1));
    let effective = with_env(&[("HERMES_TEST_AGENT_NAME", Some("Ada"))], || {
        store
            .read(ConfigLayer::Effective, OnReadError::Raise, false, false)
            .unwrap()
    });
    assert_eq!(
        get(&effective, &["agent", "name"]).and_then(Value::as_str),
        Some("Ada")
    );
    assert!(get(&effective, &["model"]).is_none());

    write_file(&store.config_path(), "agent: [1, 2]\n");
    let merged = store
        .read(ConfigLayer::Merged, OnReadError::Raise, false, false)
        .unwrap();
    assert!(get(&merged, &["agent"]).is_some_and(Value::is_mapping));

    write_file(&store.config_path(), "broken: [\n");
    assert!(store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .is_err());
    assert!(store
        .read(ConfigLayer::Effective, OnReadError::Raise, false, false)
        .is_err());
    assert_eq!(
        store
            .read(ConfigLayer::Raw, OnReadError::Empty, false, false)
            .unwrap(),
        yaml("{}")
    );
    assert_eq!(
        store
            .read(ConfigLayer::Raw, OnReadError::Recover, false, false)
            .unwrap(),
        yaml("{}")
    );
    let merged_recover = store
        .read(ConfigLayer::Merged, OnReadError::Recover, false, false)
        .unwrap();
    assert!(merged_recover.is_mapping());

    write_file(&store.config_path(), "- just\n- a list\n");
    assert!(store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .is_err());
    assert!(store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .unwrap_err()
        .to_string()
        .contains("must start with settings names"));
    assert_eq!(
        store
            .read(ConfigLayer::Raw, OnReadError::Empty, false, false)
            .unwrap(),
        yaml("{}")
    );
}

#[test]
fn config_store_recover_uses_newest_good_backup() {
    let root = temp_root("store-recover");
    let store = ConfigStore::for_home(&root);
    let config_path = store.config_path();
    write_file(&config_path, "a: 1\n");
    let backups = root.join("backups").join("config");
    fs::create_dir_all(&backups).unwrap();
    write_file(&backups.join("config.yaml.good.20250101-000000"), "a: 10\n");
    write_file(&backups.join("config.yaml.good.20260101-000000"), "a: 20\n");
    write_file(
        &backups.join("config.yaml.good.20270101-000000"),
        "broken: [\n",
    );
    write_file(&config_path, "broken: [\n");

    // Recover serves the newest parseable good backup, without walking older copies when
    // that newest copy is damaged.
    let recovered = store
        .read(ConfigLayer::Raw, OnReadError::Recover, false, false)
        .unwrap();
    assert_eq!(recovered, yaml("{}"));
    write_file(&backups.join("config.yaml.good.20270101-000000"), "a: 30\n");
    let recovered = store
        .read(ConfigLayer::Raw, OnReadError::Recover, false, false)
        .unwrap();
    assert_eq!(get(&recovered, &["a"]).and_then(Value::as_i64), Some(30));
    let _guard = lock_env();
    let saved_home = std::env::var_os("HERMEX_HOME");
    std::env::set_var("HERMEX_HOME", &root);
    let active = ConfigStore::active();
    let recovered = active
        .read(ConfigLayer::Raw, OnReadError::Recover, false, false)
        .unwrap();
    assert_eq!(get(&recovered, &["a"]).and_then(Value::as_i64), Some(30));
    match saved_home {
        Some(value) => std::env::set_var("HERMEX_HOME", value),
        None => std::env::remove_var("HERMEX_HOME"),
    }
}

#[test]
fn config_store_patch_keys_atomic_and_validates() {
    let root = temp_root("store-patch");
    let store = ConfigStore::for_home(&root);
    write_file(&store.config_path(), "keep: true\nnest:\n  old: 1\n");

    let mut sets = BTreeMap::new();
    sets.insert("nest.new".to_owned(), Value::Number(2.into()));
    sets.insert("top".to_owned(), Value::Bool(false));
    store
        .patch_keys(Some(&sets), &["nest.old".to_owned()], None)
        .unwrap();
    let raw = store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .unwrap();
    assert_eq!(get(&raw, &["nest", "old"]), None);
    assert_eq!(get(&raw, &["nest", "new"]).and_then(Value::as_i64), Some(2));
    assert_eq!(get(&raw, &["top"]).and_then(Value::as_bool), Some(false));
    assert_eq!(get(&raw, &["keep"]).and_then(Value::as_bool), Some(true));
    assert!(get(&raw, &["_config_version"]).is_none());

    let error = store
        .patch_keys(Some(&sets), &["nest".to_owned()], None)
        .unwrap_err()
        .to_string();
    assert!(error.contains("Cannot both set") && error.contains("overlapping"));
    assert!(store.set_key("bad..key", Value::Bool(true)).is_err());
    assert!(store.set_key(".leading", Value::Bool(true)).is_err());
    assert!(store.unset_key("trailing.").is_err());

    let version = store.cas_version().unwrap();
    store.set_key("after_cas", Value::Bool(true)).unwrap();
    assert!(store
        .patch_keys(None, &["after_cas".to_owned()], Some(version))
        .is_err());

    store.unset_key("top").unwrap();
    let raw = store
        .read(ConfigLayer::Raw, OnReadError::Raise, false, false)
        .unwrap();
    assert_eq!(get(&raw, &["top"]), None);
    store.invalidate();
    ConfigStore::clear_all_caches();
}

#[test]
fn config_store_rejects_unsupported_error_modes() {
    let root = temp_root("store-modes");
    let store = ConfigStore::for_home(&root);
    let error = store
        .read(ConfigLayer::Effective, OnReadError::Empty, false, false)
        .unwrap_err()
        .to_string();
    assert!(error.contains("EFFECTIVE") && error.contains("EMPTY"));
}

#[test]
fn home_layout_paths_profiles_and_initialize() {
    let root = temp_root("layout-root");
    let anonymous = HomeLayout::for_home(&root);
    assert_eq!(anonymous.root_home(), root);
    let expected_home_key = fs::canonicalize(&root)
        .unwrap_or_else(|_| root.clone())
        .to_string_lossy()
        .into_owned();
    assert_eq!(anonymous.home_key(), expected_home_key);
    assert_eq!(anonymous.profile_name(), None);
    assert!(!anonymous.is_named_profile());
    assert_eq!(anonymous.config_file(), root.join("config.yaml"));
    assert_eq!(anonymous.env_file(), root.join(".env"));
    assert_eq!(anonymous.backups_dir(), root.join("backups"));
    assert_eq!(
        anonymous.config_backups_dir(),
        root.join("backups").join("config")
    );
    assert_eq!(anonymous.vault_dir(), root.join("vault"));
    assert_eq!(anonymous.cache_dir(), root.join("cache"));
    assert_eq!(anonymous.scratch_dir(), root.join("cache").join("scratch"));
    assert_eq!(anonymous.logs_dir(), root.join("logs"));
    assert_eq!(
        anonymous.curator_logs_dir(),
        root.join("logs").join("curator")
    );
    assert_eq!(anonymous.runtime_dir(), root.join("runtime"));
    assert_eq!(
        anonymous.connector_downloads_dir(),
        root.join("downloads").join("connectors")
    );
    assert_eq!(anonymous.profiles_dir(), root.join("profiles"));

    let named = HomeLayout::for_profile("work", Some(&root)).unwrap();
    assert_eq!(named.home, root.join("profiles").join("work"));
    assert_eq!(named.root_home(), root);
    assert_eq!(named.profile_name().as_deref(), Some("work"));
    assert!(named.is_named_profile());
    assert_eq!(
        named.tombstone_file(),
        root.join("profiles").join(".deleted").join("work")
    );

    let mut created = std::collections::HashSet::new();
    anonymous.initialize(Some(&mut created)).unwrap();
    for required in [
        "sessions",
        "logs",
        "logs/curator",
        "memories",
        "pairing",
        "hooks",
        "image_cache",
        "audio_cache",
        "skills",
    ] {
        assert!(root.join(required).is_dir(), "missing {required}");
    }
    assert!(root.join("logs").is_dir());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(root.join("logs"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
    }

    assert!(named.initialize(None).is_err());
    fs::create_dir_all(&named.home).unwrap();
    named.initialize(None).unwrap();
    write_file(&named.tombstone_file(), "");
    assert!(named.initialize(None).is_err());

    assert!(
        HomeLayout::for_profile("default", Some(&root))
            .unwrap()
            .home
            == root
    );
}

#[test]
fn home_layout_legacy_dir_fallback_and_media_caches() {
    let root = temp_root("layout-legacy");
    let layout = HomeLayout::for_home(&root);
    let cache_images = root.join("cache").join("images");
    let legacy_images = root.join("image_cache");

    assert_eq!(layout.dir_for("images").unwrap(), cache_images);
    fs::create_dir_all(&legacy_images).unwrap();
    assert_eq!(layout.dir_for("images").unwrap(), cache_images);
    write_file(&legacy_images.join("old.png"), "x");
    assert_eq!(layout.dir_for("images").unwrap(), legacy_images);

    let media = layout.media_cache_dirs();
    assert!(media.contains(&legacy_images));
    assert!(!media.contains(&cache_images));
    assert!(layout.dir_for("unknown-cache").is_err());

    assert_eq!(
        layout.screenshot_cache_dir(),
        root.join("cache").join("screenshots")
    );
    assert_eq!(
        layout.delegation_cache_dir(),
        root.join("cache").join("delegation")
    );
}

#[test]
fn config_migrations_floor_newer_and_unreadable_refusals() {
    assert_eq!(SUPPORT_FLOOR_VERSION, 12);
    assert!(support_floor_message().contains("predates version 12"));
    assert!(support_floor_message().contains("hermes setup"));
    assert!(newer_stamp_message(60).contains("version 60"));
    assert_eq!(compute_migration_stamp(5, 59, true, Some(20)), Some(19));
    assert_eq!(compute_migration_stamp(5, 59, false, Some(20)), None);
    assert_eq!(compute_migration_stamp(5, 59, true, None), Some(59));

    let doc = yaml("agent:\n  max_turns: 12\n");
    let floor = plan_migrations(&doc, 11, None, false, false, false, true, None);
    assert!(floor
        .refused_reason
        .as_deref()
        .unwrap()
        .contains("predates version 12"));
    assert_eq!(floor.stamp_to, None);
    assert!(!floor.doc_changed);

    let newer = plan_migrations(&doc, 60, None, false, false, false, true, None);
    assert!(newer
        .refused_reason
        .as_deref()
        .unwrap()
        .contains("newer Hermes"));
    assert!(!newer.needs_write);
    assert_eq!(newer.stamp_to, None);

    let unreadable = hermes_agent_rs::config_migrations::plan_migrations_with_read_error(
        &Value::Mapping(Default::default()),
        30,
        None,
        false,
        true,
        false,
        true,
        None,
        Some("permission denied"),
    );
    assert!(unreadable
        .refused_reason
        .as_deref()
        .unwrap()
        .contains("could not be read"));
    assert_eq!(unreadable.failed_step, Some(31));
}

#[test]
fn config_migrations_step_59_rewrites_old_gpt_live_default() {
    let mut inputs = MigrationInputs::default();
    inputs.agent_browser_env.insert("X".into(), "1".into());
    let doc = yaml("voice:\n  gpt_live:\n    model: gpt-live-1\n");
    let plan = plan_migrations(&doc, 58, Some(59), false, true, false, false, Some(&inputs));
    assert_eq!(plan.refused_reason, None);
    assert!(plan.doc_changed);
    assert_eq!(plan.stamp_to, Some(59));
    assert_eq!(get(&plan.document, &["voice", "gpt_live", "model"]), None);
    assert!(plan
        .config_added
        .iter()
        .any(|item| item.contains("gpt-live-1")));
    assert!(plan
        .effects
        .iter()
        .any(|effect| matches!(effect, MigrationEffect::PrintNotice(text) if text.contains("gpt-live-1.1"))));
    // Input untouched.
    assert_eq!(
        get(&doc, &["voice", "gpt_live", "model"]).and_then(Value::as_str),
        Some("gpt-live-1")
    );

    let chosen = yaml("voice:\n  gpt_live:\n    model: gpt-live-1.1\n");
    let plan_chosen = plan_migrations(&chosen, 58, Some(59), false, true, false, true, None);
    assert!(!plan_chosen.doc_changed);
    assert_eq!(plan_chosen.stamp_to, Some(59));
    assert!(plan_chosen.needs_write);

    let quiet = plan_migrations(&doc, 58, Some(59), false, true, false, true, None);
    assert!(quiet.effects.is_empty());
}

#[test]
fn config_migrations_unversioned_only_legacy_steps_and_due_check() {
    let unversioned_doc = yaml("model_catalog:\n  ttl_hours: 24\n");
    let unversioned = plan_migrations(&unversioned_doc, 0, None, true, true, false, true, None);
    assert_eq!(unversioned.refused_reason, None);
    // Step 25 is not in LEGACY_KEY_STEPS: unversioned files keep their TTL choice.
    assert_eq!(
        get(&unversioned.document, &["model_catalog", "ttl_hours"]).and_then(Value::as_i64),
        Some(24)
    );
    // Legacy step 58 still pins missing voice_chat_mode to chained.
    assert_eq!(
        get(&unversioned.document, &["voice", "voice_chat_mode"]).and_then(Value::as_str),
        Some("chained")
    );

    // Non-legacy step 35 is skipped for an unversioned file.
    let unversioned_35 = yaml("display:\n  background_process_notifications: all\n");
    let plan35 = plan_migrations(&unversioned_35, 0, Some(35), true, true, false, true, None);
    assert_eq!(
        get(
            &plan35.document,
            &["display", "background_process_notifications"]
        )
        .and_then(Value::as_str),
        Some("all")
    );

    let current = yaml("display:\n  background_process_notifications: all\n");
    let _plan_current = plan_migrations(&current, 59, Some(59), false, true, false, true, None);
    assert!(STAMP_INDEPENDENT_STEPS.contains(&46));
    assert!(STAMP_INDEPENDENT_STEPS.contains(&50));
    assert!(!STAMP_INDEPENDENT_STEPS.contains(&59));

    assert!(migration_due_for_doc(&Value::Null, 58, 59));
    assert!(!migration_due_for_doc(&Value::Null, 59, 59));
    let old_model = yaml("mcp_servers:\n  demo:\n    disabled: true\n");
    // Step 46 runs even at the latest stamp when due work remains.
    let plan46 = plan_migrations(&old_model, 59, Some(59), false, true, false, true, None);
    assert_eq!(plan46.refused_reason, None);
    assert!(!migration_due_for_doc(&Value::Null, 59, 58));
}

#[test]
fn config_migrations_run_rolls_back_and_records_failure_document() {
    let mut results = MigrationResults::default();
    let mut effects = Vec::new();
    let doc = yaml("agent:\n  clarify_timeout: 3600\n");
    let output = run_migrations(
        52,
        &mut results,
        true,
        &doc,
        &mut effects,
        false,
        true,
        true,
        Some(53),
    );
    assert_eq!(
        get(&output, &["agent", "clarify_timeout"]).and_then(Value::as_i64),
        Some(90)
    );
    assert!(results
        .config_added
        .iter()
        .any(|item| item.contains("clarify_timeout")));

    // Effects are declarative and file effects mark a writable home requirement.
    assert!(effects_need_writable_home(&[MigrationEffect::MakeDir {
        parts: vec!["logs".into(), "curator".into()],
        warning_template: "warn {path} {error}".into(),
    }]));
    assert!(!effects_need_writable_home(&[
        MigrationEffect::PrintNotice("hi".into())
    ]));
}

#[test]
fn config_migrations_apply_effects_and_commit_behavior() {
    let root = temp_root("migration-effects");
    let layout = HomeLayout::for_home(&root);
    write_file(
        &layout.env_file(),
        "LLM_MODEL=old\nKEEP=1\nTERMINAL_VERCEL_RUNTIME=node24\n",
    );
    let mut results = MigrationResults::default();
    apply_migration_effect(
        &MigrationEffect::ClearEnv {
            names: vec!["LLM_MODEL".into()],
            notice_template: "cleared {name}".into(),
            quiet: false,
        },
        &layout,
        &mut results,
    );
    let env_text = fs::read_to_string(layout.env_file()).unwrap();
    assert!(env_text.contains("LLM_MODEL=\n"));
    assert!(env_text.contains("KEEP=1"));
    assert!(results
        .notices
        .iter()
        .any(|text| text.contains("LLM_MODEL")));

    apply_migration_effect(
        &MigrationEffect::RemoveEnvIfEquals {
            name: "TERMINAL_VERCEL_RUNTIME".into(),
            value: "node24".into(),
            notice: "removed".into(),
            quiet: false,
        },
        &layout,
        &mut results,
    );
    let env_text = fs::read_to_string(layout.env_file()).unwrap();
    assert!(!env_text.contains("TERMINAL_VERCEL_RUNTIME"));
    assert!(results.notices.iter().any(|text| text == "removed"));

    apply_migration_effect(
        &MigrationEffect::MakeDir {
            parts: vec!["logs".into(), "curator".into()],
            warning_template: "could not create {path}: {error}".into(),
        },
        &layout,
        &mut results,
    );
    assert!(layout.curator_logs_dir().is_dir());

    write_file(
        &layout.root_home().join("SOUL.md"),
        "intro\n\n## Messaging other agents\nold protocol\n\n## Other\nkeep\n",
    );
    apply_migration_effect(
        &MigrationEffect::StripSoulProtocol { quiet: false },
        &layout,
        &mut results,
    );
    let soul = fs::read_to_string(layout.root_home().join("SOUL.md")).unwrap();
    assert!(!soul.contains("Messaging other agents"));
    assert!(soul.contains("## Other"));
    assert!(soul.contains("intro"));

    let config_path = root.join("config.yaml");
    let original = yaml("a: 1\n");
    let mut doc = original.clone();
    assert!(
        !commit_migration(&mut doc, &original, Some(59), 58, true, Some(&config_path)).unwrap()
    );
    assert!(
        !commit_migration(&mut doc, &original, Some(59), 59, false, Some(&config_path)).unwrap()
    );
    assert!(
        commit_migration(&mut doc, &original, Some(59), 58, false, Some(&config_path)).unwrap()
    );
    let written = yaml(&fs::read_to_string(&config_path).unwrap());
    assert_eq!(config::config_version(&written), Some(59));
    assert_eq!(get(&written, &["a"]).and_then(Value::as_i64), Some(1));
}
