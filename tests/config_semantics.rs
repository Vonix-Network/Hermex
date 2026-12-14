use hermes_agent_rs::config;
use hermes_agent_rs::home::ProfileHome;
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

fn temp_home(label: &str) -> (PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-config-semantics-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home = ProfileHome {
        root: root.clone(),
        home: root.clone(),
        name: "default".into(),
    };
    (root, home)
}

fn yaml(text: &str) -> Value {
    serde_yaml::from_str(text).unwrap()
}

#[test]
fn defaults_match_the_pinned_oracle_shape() {
    let defaults = config::default_config();
    assert_eq!(config::config_version(&defaults), Some(58));
    assert_eq!(
        config::get(&defaults, "model").and_then(Value::as_str),
        Some("")
    );
    assert_eq!(
        config::get(&defaults, "toolsets").and_then(Value::as_sequence),
        Some(&vec![Value::String("hermes-cli".into())])
    );
    assert_eq!(
        config::get(&defaults, "database.journal_mode").and_then(Value::as_str),
        Some("wal")
    );
    assert_eq!(
        config::get(&defaults, "agent.verify_on_stop").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        config::get(&defaults, "voice.voice_chat_mode").and_then(Value::as_str),
        Some("auto")
    );
    assert_eq!(
        config::get(&defaults, "delegation.max_concurrent_children").and_then(Value::as_i64),
        Some(10)
    );
    for section in [
        "terminal",
        "display",
        "voice",
        "auxiliary",
        "gateway",
        "sessions",
        "secrets",
        "plugins",
    ] {
        assert!(
            config::get(&defaults, section).is_some_and(Value::is_mapping),
            "missing default section {section}"
        );
    }
    assert!(defaults.as_mapping().unwrap().len() > 80);
}

#[test]
fn strict_reads_distinguish_missing_keys_from_wrong_types() {
    let defaults = config::default_config();
    assert!(config::strict_get(&defaults, "agent.max_turns")
        .unwrap()
        .unwrap()
        .is_null());
    assert!(config::strict_get(&defaults, "agent.not_a_key")
        .unwrap()
        .is_none());

    let wrong_section = yaml("agent: 5\n");
    let error = config::strict_mapping(&wrong_section, "agent.max_turns").unwrap_err();
    assert_eq!(error.path, "agent.max_turns");
    assert_eq!(error.expected, config::ConfigValueKind::Mapping);
    assert_eq!(error.found, config::ConfigValueKind::Number);
    assert!(error.to_string().contains("must be a mapping"));

    let error = config::strict_string(&defaults, "agent.max_turns").unwrap_err();
    assert_eq!(error.path, "agent.max_turns");
    assert_eq!(error.expected, config::ConfigValueKind::String);
    assert_eq!(error.found, config::ConfigValueKind::Null);

    assert_eq!(
        config::strict_i64(&defaults, "agent.gateway_timeout").unwrap(),
        Some(1800)
    );
    assert_eq!(
        config::strict_bool(&defaults, "agent.verify_on_stop").unwrap(),
        Some(false)
    );
}

#[test]
fn v30_migrates_to_58_preserving_existing_values_and_backing_up() {
    let (root, home) = temp_home("migrate");
    let fixture = "\
_config_version: 30
model:
  provider: openrouter
  default: keep-this-model
toolsets: [alpha, beta]
agent:
  max_turns: 7
display:
  personality: none
custom_extension:
  enabled: true
";
    let path = home.config_path();
    fs::write(&path, fixture).unwrap();

    let report = config::migrate(&home).unwrap();
    assert_eq!(report.from_version, 30);
    assert_eq!(report.to_version, 58);
    assert_eq!(report.applied.first(), Some(&31));
    assert_eq!(report.applied.last(), Some(&58));
    assert!(report.changed);
    let backup = report.backup.as_ref().expect("migration backup");
    assert_eq!(backup, &root.join("config.yaml.bak"));
    assert_eq!(fs::read_to_string(backup).unwrap(), fixture);

    let migrated = yaml(&fs::read_to_string(&path).unwrap());
    assert_eq!(config::config_version(&migrated), Some(58));
    assert_eq!(
        config::get(&migrated, "model.provider").and_then(Value::as_str),
        Some("openrouter")
    );
    assert_eq!(
        config::get(&migrated, "model.default").and_then(Value::as_str),
        Some("keep-this-model")
    );
    assert_eq!(
        config::get(&migrated, "toolsets").and_then(Value::as_sequence),
        Some(&vec![
            Value::String("alpha".into()),
            Value::String("beta".into())
        ])
    );
    assert_eq!(
        config::get(&migrated, "agent.max_turns").and_then(Value::as_i64),
        Some(7)
    );
    assert_eq!(
        config::get(&migrated, "custom_extension.enabled").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        config::get(&migrated, "voice.voice_chat_mode").and_then(Value::as_str),
        Some("chained")
    );
    assert_eq!(
        config::get(&migrated, "agent.verify_on_stop").and_then(Value::as_bool),
        Some(false)
    );

    let second = config::migrate(&home).unwrap();
    assert_eq!(second.from_version, 58);
    assert!(!second.changed);
    assert!(second.applied.is_empty());
    assert!(second.backup.is_none());
    assert_eq!(yaml(&fs::read_to_string(&path).unwrap()), migrated);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn migration_rewrites_legacy_defaults_and_retired_keys() {
    let (root, home) = temp_home("migrate-legacy");
    fs::write(
        home.config_path(),
        "\
_config_version: 28
model:
  provider: openrouter
  default: keep
agent:
  verify_on_stop: auto
  clarify_timeout: 3600
display:
  background_process_notifications: all
delegation:
  max_async_children: 5
  max_iterations: 50
  max_concurrent_children: 3
compression:
  threshold_tokens: 256000
curator:
  stale_after_days: 30
  archive_after_days: 90
memory:
  write_mode: approve
skills:
  write_mode: on
plugins:
  enabled: [nemo_relay, keep_plugin]
mcp_servers:
  old:
    disabled: true
security:
  tirith_enabled: true
terminal:
  docker_image: nikolaik/python-nodejs:python3.11-nodejs20
voice:
  voice_chat_mode: ''
",
    )
    .unwrap();
    let report = config::migrate(&home).unwrap();
    assert_eq!(report.to_version, 58);
    let migrated = yaml(&fs::read_to_string(home.config_path()).unwrap());

    assert_eq!(
        config::get(&migrated, "agent.verify_on_stop").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        config::get(&migrated, "agent.clarify_timeout").and_then(Value::as_i64),
        Some(90)
    );
    assert_eq!(
        config::get(&migrated, "display.background_process_notifications").and_then(Value::as_str),
        Some("concise")
    );
    assert_eq!(
        config::get(&migrated, "delegation.max_concurrent_children").and_then(Value::as_i64),
        Some(5)
    );
    assert!(config::get(&migrated, "delegation.max_iterations").is_none());
    assert!(config::get(&migrated, "compression.threshold_tokens").is_none());
    assert_eq!(
        config::get(&migrated, "curator.stale_after_days").and_then(Value::as_i64),
        Some(14)
    );
    assert_eq!(
        config::get(&migrated, "curator.archive_after_days").and_then(Value::as_i64),
        Some(30)
    );
    assert_eq!(
        config::get(&migrated, "memory.write_approval").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        config::get(&migrated, "skills.write_approval").and_then(Value::as_bool),
        Some(false)
    );
    assert!(config::get(&migrated, "memory.write_mode").is_none());
    assert_eq!(
        config::get(&migrated, "plugins.enabled").and_then(Value::as_sequence),
        Some(&vec![Value::String("keep_plugin".into())])
    );
    assert_eq!(
        config::get(&migrated, "mcp_servers.old.enabled").and_then(Value::as_bool),
        Some(false)
    );
    assert!(config::get(&migrated, "mcp_servers.old.disabled").is_none());
    assert!(config::get(&migrated, "security.tirith_enabled").is_none());
    assert!(config::get(&migrated, "terminal.docker_image").is_none());
    assert_eq!(
        config::get(&migrated, "voice.voice_chat_mode").and_then(Value::as_str),
        Some("chained")
    );

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn migration_promotes_custom_providers_to_the_providers_map() {
    let (root, home) = temp_home("migrate-custom-providers");
    fs::write(
        home.config_path(),
        "\
_config_version: 11
custom_providers:
  - name: Lab Endpoint
    base_url: https://lab.example/v1
    api_key: key
",
    )
    .unwrap();
    config::migrate(&home).unwrap();
    let migrated = yaml(&fs::read_to_string(home.config_path()).unwrap());
    assert!(config::get(&migrated, "custom_providers").is_none());
    assert_eq!(
        config::get(&migrated, "providers.lab-endpoint.base_url").and_then(Value::as_str),
        Some("https://lab.example/v1")
    );
    assert_eq!(config::config_version(&migrated), Some(58));

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn migration_refuses_a_newer_stamp_and_stamps_an_unversioned_file() {
    let (root, home) = temp_home("migrate-newer");
    let path = home.config_path();
    let newer = "_config_version: 59\nmodel: keep\n";
    fs::write(&path, newer).unwrap();
    let error = config::migrate(&home).unwrap_err().to_string();
    assert!(error.contains("newer than supported version 58"), "{error}");
    assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    assert!(!root.join("config.yaml.bak").exists());

    let mut value = yaml("model: bare-model\n");
    let report = config::migrate_value(&mut value).unwrap();
    assert_eq!(report.from_version, 0);
    assert_eq!(config::config_version(&value), Some(58));
    assert_eq!(
        config::get(&value, "model").and_then(Value::as_str),
        Some("bare-model")
    );

    let mut current = yaml("_config_version: 58\nmodel: unchanged\n");
    let original = current.clone();
    let report = config::migrate_value(&mut current).unwrap();
    assert!(!report.changed);
    assert_eq!(current, original);

    fs::remove_dir_all(root).unwrap();
}

#[test]
fn env_refs_expand_with_defaults_and_leave_external_sources_literal() {
    let mut value = yaml(
        "\
model:
  provider: ${PROVIDER}
  default: ${MODEL:-fallback-model}
list:
  - ${MISSING:-from-default}
  - ${op://vault/item/field}
",
    );
    let mut seen = Vec::new();
    config::expand_environment_with(&mut value, |name| {
        seen.push(name.to_owned());
        match name {
            "PROVIDER" => Some("openrouter".into()),
            _ => None,
        }
    })
    .unwrap();
    assert_eq!(
        config::get(&value, "model.provider").and_then(Value::as_str),
        Some("openrouter")
    );
    assert_eq!(
        config::get(&value, "model.default").and_then(Value::as_str),
        Some("fallback-model")
    );
    assert_eq!(
        config::get(&value, "list[0]"),
        None,
        "list paths are not dotted config keys"
    );
    assert_eq!(
        value
            .get("list")
            .and_then(Value::as_sequence)
            .map(|items| config::scalar_text(&items[0])),
        Some("from-default".into())
    );
    assert_eq!(
        value
            .get("list")
            .and_then(Value::as_sequence)
            .map(|items| config::scalar_text(&items[1])),
        Some("${op://vault/item/field}".into())
    );
    assert!(seen.contains(&"PROVIDER".to_owned()));

    let mut missing = yaml("model: ${DEFINITELY_UNSET_CONFIG_FIXTURE}\n");
    let error = config::expand_environment_with(&mut missing, |_| None).unwrap_err();
    assert!(error.to_string().contains("is not set"));
}

#[test]
fn secret_refs_resolve_behind_the_trait_and_redact_every_description() {
    let source = yaml(
        "\
model:
  provider: openrouter
  api_key: op://vault/openrouter/key
  default: model
providers:
  lab:
    api_key: bws://secret-id
    key_env: LAB_KEY
",
    );
    let mut resolver = BTreeMap::new();
    resolver.insert("op://vault/openrouter/key".into(), "one-secret".into());
    resolver.insert("bws://secret-id".into(), "two-secret".into());

    let resolved = config::resolve_secret_references(&source, &resolver).unwrap();
    assert_eq!(
        config::get(resolved.config(), "model.api_key").and_then(Value::as_str),
        Some("one-secret")
    );
    assert_eq!(
        config::get(resolved.config(), "providers.lab.api_key").and_then(Value::as_str),
        Some("two-secret")
    );
    assert!(resolved.secret_paths().contains("model.api_key"));
    assert!(resolved.secret_paths().contains("providers.lab.api_key"));

    let debug = format!("{resolved:?}");
    assert!(!debug.contains("one-secret"));
    assert!(!debug.contains("two-secret"));
    let display = format!("{resolved}");
    assert!(!display.contains("one-secret"));
    assert!(!display.contains("two-secret"));
    let redacted = serde_yaml::to_string(&resolved.redacted()).unwrap();
    assert!(!redacted.contains("one-secret"));
    assert!(!redacted.contains("two-secret"));
    assert!(redacted.contains("***"));

    let value = config::resolve_secret_reference("op://vault/openrouter/key", &resolver)
        .unwrap()
        .unwrap();
    assert_eq!(value.expose(), "one-secret");
    assert!(!format!("{value:?}").contains("one-secret"));
    assert!(!format!("{value}").contains("one-secret"));
}

#[test]
fn merge_uses_deep_maps_list_replacement_and_bare_model_promotion() {
    let user = yaml(
        "\
model: user-model
providers:
  lab:
    model: keep-user-model
    list: [1, 2]
    nested:
      user: true
",
    );
    let managed = yaml(
        "\
model:
  provider: anthropic
providers:
  lab:
    list: [3]
    nested:
      managed: true
",
    );
    let profile = yaml("toolsets: [profile-only]\n");

    let merged = config::merge_layers(user, managed, profile);
    assert_eq!(
        config::get(&merged, "model.default").and_then(Value::as_str),
        Some("user-model")
    );
    assert_eq!(
        config::get(&merged, "model.provider").and_then(Value::as_str),
        Some("anthropic")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.list").and_then(Value::as_sequence),
        Some(&vec![Value::Number(3u64.into()),])
    );
    assert_eq!(
        config::get(&merged, "providers.lab.model").and_then(Value::as_str),
        Some("keep-user-model")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.nested.user").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        config::get(&merged, "providers.lab.nested.managed").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        config::get(&merged, "toolsets").and_then(Value::as_sequence),
        Some(&vec![Value::String("profile-only".into())])
    );

    let managed_string = config::merge_layers(
        yaml("model:\n  provider: openrouter\n"),
        yaml("model: managed-model\n"),
        Value::Mapping(Default::default()),
    );
    assert_eq!(
        config::get(&managed_string, "model.provider").and_then(Value::as_str),
        Some("openrouter")
    );
    assert_eq!(
        config::get(&managed_string, "model.default").and_then(Value::as_str),
        Some("managed-model")
    );

    let mut base = yaml("agent:\n  max_turns: 5\n");
    config::merge_values(&mut base, yaml("agent: null\nmodel: x\n"));
    assert_eq!(
        config::get(&base, "agent.max_turns").and_then(Value::as_i64),
        Some(5)
    );
    assert_eq!(
        config::get(&base, "model").and_then(Value::as_str),
        Some("x")
    );
}

#[test]
fn route_guard_refuses_missing_fields_unknown_providers_and_custom_endpoints() {
    let missing_provider = config::validate_model_route(&yaml("model: {}\n")).unwrap_err();
    assert!(
        missing_provider.to_string().contains("missing 'provider'"),
        "{missing_provider}"
    );

    let missing_model =
        config::validate_model_route(&yaml("model:\n  provider: openrouter\n")).unwrap_err();
    assert!(
        missing_model.to_string().contains("missing 'model'"),
        "{missing_model}"
    );

    let missing_base_url =
        config::validate_model_route(&yaml("model:\n  provider: custom\n  default: x\n"))
            .unwrap_err();
    assert!(
        missing_base_url.to_string().contains("missing 'base_url'"),
        "{missing_base_url}"
    );

    let unknown =
        config::validate_model_route(&yaml("model:\n  provider: made-up\n  default: x\n"))
            .unwrap_err();
    assert!(
        unknown.to_string().contains("Unknown provider 'made-up'"),
        "{unknown}"
    );

    let route = config::validate_model_route(&yaml(
        "model:\n  provider: custom\n  default: x\n  base_url: http://127.0.0.1:8080/v1\n",
    ))
    .unwrap();
    assert_eq!(route.provider, "custom");
    assert_eq!(route.model, "x");
    assert_eq!(route.base_url.as_deref(), Some("http://127.0.0.1:8080/v1"));

    let bare = config::validate_model_route(&yaml("model: gpt-5\n")).unwrap();
    assert_eq!(bare.provider, "auto");
    assert_eq!(bare.model, "gpt-5");
}

#[test]
fn diagnostics_are_deterministic_and_map_errors_to_exit_code_one() {
    let healthy = config::default_config();
    assert!(
        config::diagnostics(&healthy).is_empty(),
        "the default tree should be diagnostic-clean"
    );

    let bad = yaml(
        "\
_config_version: 99
custom_providers:
  name: dict-not-list
voice:
  auto_tts_mode: sometimes
timezone: Mars/Olympus
toolsets: '[a,b]'
model:
  provider: made-up
  default: x
",
    );
    let first = config::diagnostics(&bad);
    let second = config::check_config(&bad);
    assert_eq!(first, second);
    assert_eq!(config::diagnostics_exit_code(&first), 1);
    let codes: Vec<_> = first.iter().map(|issue| issue.code.as_str()).collect();
    for expected in [
        "config.version.newer",
        "custom_providers.type",
        "voice.auto_tts_mode",
        "timezone.invalid",
        "config.quoted_container",
        "model.provider.unknown",
    ] {
        assert!(codes.contains(&expected), "missing {expected}: {codes:?}");
    }
    for issue in &first {
        assert!(!issue.message.contains("api_key"));
    }

    let warning = config::ConfigIssue {
        code: "test.warning".into(),
        path: "test".into(),
        message: "warning only".into(),
        severity: config::IssueSeverity::Warning,
    };
    assert_eq!(config::diagnostics_exit_code(&[warning]), 0);
}

#[test]
fn managed_overlay_deep_merges_and_keeps_profile_precedence() {
    let (root, _home) = temp_home("managed");
    let managed_dir = root.join("managed");
    fs::create_dir_all(&managed_dir).unwrap();
    fs::write(
        managed_dir.join("config.yaml"),
        "\
model:
  provider: managed-provider
providers:
  lab:
    url: managed-url
toolsets: [managed]
",
    )
    .unwrap();
    let managed = config::load_managed_config_from(&managed_dir)
        .unwrap()
        .expect("managed layer");
    let user = yaml(
        "\
model:
  default: user-model
providers:
  lab:
    key: user-key
toolsets: [user]
",
    );
    let profile = yaml("providers:\n  lab:\n    key: profile-key\n");

    let merged = config::merge_layers(user, managed, profile);
    assert_eq!(
        config::get(&merged, "model.default").and_then(Value::as_str),
        Some("user-model")
    );
    assert_eq!(
        config::get(&merged, "model.provider").and_then(Value::as_str),
        Some("managed-provider")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.url").and_then(Value::as_str),
        Some("managed-url")
    );
    assert_eq!(
        config::get(&merged, "providers.lab.key").and_then(Value::as_str),
        Some("profile-key")
    );
    assert_eq!(
        config::get(&merged, "toolsets").and_then(Value::as_sequence),
        Some(&vec![Value::String("managed".into())])
    );

    fs::remove_dir_all(root).unwrap();
}
