use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::auth::{
    require_credential, resolve_credential, AuthError, AuthFileStore, CredentialRequest,
    CredentialSource, MapEnvironment, Secret, StoredCredentialSource, MODEL_API_KEY_ENV,
};
use serde_yaml::Value;
use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
struct MemoryStore {
    entries: BTreeMap<String, String>,
}

impl MemoryStore {
    fn with(mut self, provider: impl Into<String>, value: impl Into<String>) -> Self {
        self.entries.insert(provider.into(), value.into());
        self
    }
}

impl StoredCredentialSource for MemoryStore {
    fn load(&self, provider: &str) -> Result<Option<Secret>, AuthError> {
        Ok(self
            .entries
            .get(provider)
            .map(|value| Secret::new(value.clone())))
    }
}

fn resolve(
    explicit: Option<&str>,
    config: Option<&Value>,
    env_names: &[&str],
    env: &MapEnvironment,
    store: Option<&dyn StoredCredentialSource>,
) -> Result<Option<hermes_agent_rs::provider::auth::ResolvedCredential>, AuthError> {
    resolve_credential(&CredentialRequest {
        provider: "anthropic",
        explicit_api_key: explicit,
        config,
        env_names,
        env,
        store,
    })
}

#[test]
fn resolution_order_is_explicit_config_env_generic_env_then_store() {
    let config: Value = serde_yaml::from_str(
        "providers:\n  anthropic:\n    api_key: config-provider-secret\nmodel:\n  provider: anthropic\n  api_key: config-model-secret\n",
    )
    .expect("valid auth config");
    let env = MapEnvironment::new()
        .with("ANTHROPIC_API_KEY", "provider-env-secret")
        .with("ANTHROPIC_TOKEN", "provider-env-token")
        .with(MODEL_API_KEY_ENV, "generic-env-secret");
    let store = MemoryStore::default().with("anthropic", "stored-secret-123");

    let resolved = resolve(
        Some("explicit-secret"),
        Some(&config),
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &env,
        Some(&store),
    )
    .expect("explicit resolution")
    .expect("explicit credential");
    assert_eq!(resolved.key.expose(), "explicit-secret");
    assert_eq!(resolved.source, CredentialSource::ExplicitConfig);

    let resolved = resolve(
        None,
        Some(&config),
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &env,
        Some(&store),
    )
    .expect("config resolution")
    .expect("config credential");
    assert_eq!(resolved.key.expose(), "config-provider-secret");
    assert_eq!(
        resolved.source,
        CredentialSource::ProviderConfig("anthropic".into())
    );

    let env_only = MapEnvironment::new()
        .with("ANTHROPIC_API_KEY", "provider-env-secret")
        .with(MODEL_API_KEY_ENV, "generic-env-secret");
    let resolved = resolve(
        None,
        None,
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &env_only,
        Some(&store),
    )
    .expect("env resolution")
    .expect("env credential");
    assert_eq!(resolved.key.expose(), "provider-env-secret");
    assert_eq!(
        resolved.source,
        CredentialSource::Env("ANTHROPIC_API_KEY".into())
    );

    let generic_only = MapEnvironment::new().with(MODEL_API_KEY_ENV, "generic-env-secret");
    let resolved = resolve(
        None,
        None,
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &generic_only,
        Some(&store),
    )
    .expect("generic resolution")
    .expect("generic credential");
    assert_eq!(resolved.key.expose(), "generic-env-secret");
    assert_eq!(resolved.source, CredentialSource::GenericEnv);

    let empty = MapEnvironment::new();
    let resolved = resolve(
        None,
        None,
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &empty,
        Some(&store),
    )
    .expect("stored resolution")
    .expect("stored credential");
    assert_eq!(resolved.key.expose(), "stored-secret-123");
    assert_eq!(resolved.source, CredentialSource::AuthFile);
}

#[test]
fn provider_env_vars_keep_declared_priority_and_skip_placeholders() {
    let env = MapEnvironment::new()
        .with("ANTHROPIC_API_KEY", "your_api_key")
        .with("ANTHROPIC_TOKEN", "second-provider-secret");
    let resolved = resolve(
        None,
        None,
        &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        &env,
        None,
    )
    .expect("placeholder resolution")
    .expect("second env credential");
    assert_eq!(resolved.key.expose(), "second-provider-secret");
    assert_eq!(
        resolved.source,
        CredentialSource::Env("ANTHROPIC_TOKEN".into())
    );
}

#[test]
fn model_level_key_requires_the_configured_provider_to_match() {
    let config: Value =
        serde_yaml::from_str("model:\n  provider: gemini\n  api_key: another-provider-secret\n")
            .expect("valid mismatched config");
    assert!(
        resolve(None, Some(&config), &[], &MapEnvironment::new(), None)
            .expect("mismatched resolution")
            .is_none()
    );
    let config: Value =
        serde_yaml::from_str("model:\n  provider: anthropic\n  api_key: matching-secret\n")
            .expect("valid matching config");
    let resolved = resolve(None, Some(&config), &[], &MapEnvironment::new(), None)
        .expect("matching resolution")
        .expect("matching credential");
    assert_eq!(resolved.key.expose(), "matching-secret");
    assert_eq!(resolved.source, CredentialSource::ModelConfig);
}

#[test]
fn missing_credential_refusal_names_the_provider_and_variables_without_values() {
    let env = MapEnvironment::new();
    let error = require_credential(&CredentialRequest {
        provider: "anthropic",
        explicit_api_key: None,
        config: None,
        env_names: &["ANTHROPIC_API_KEY", "ANTHROPIC_TOKEN"],
        env: &env,
        store: None,
    })
    .expect_err("missing credential must be refused");
    let message = error.to_string();
    assert!(message.contains("No usable credentials found for provider 'anthropic'."));
    assert!(message.contains("ANTHROPIC_API_KEY"));
    assert!(message.contains("ANTHROPIC_TOKEN"));
    assert!(message.contains(MODEL_API_KEY_ENV));
    assert!(!message.contains("fixture-secret"));
    assert!(!format!("{error:?}").contains("fixture-secret"));
}

#[test]
fn secrets_and_resolved_credentials_are_redacted_in_debug() {
    let secret = Secret::new("sk-live-fixture-secret");
    assert!(!format!("{secret:?}").contains("sk-live-fixture-secret"));
    assert!(format!("{secret:?}").contains("redacted"));
    let resolved = hermes_agent_rs::provider::auth::ResolvedCredential {
        key: secret,
        source: CredentialSource::Env("ANTHROPIC_API_KEY".into()),
    };
    let debug = format!("{resolved:?}");
    assert!(!debug.contains("sk-live-fixture-secret"));
    assert!(debug.contains("ANTHROPIC_API_KEY"));
}

#[test]
fn auth_store_payloads_resolve_provider_state_then_credential_pool() {
    let state = r#"{"version":1,"providers":{"anthropic":{"api_key":"state-secret-123"}},"credential_pool":{}}"#;
    let resolved = hermes_agent_rs::provider::auth::parse_auth_store(state, "anthropic")
        .expect("provider state parse")
        .expect("provider state credential");
    assert_eq!(resolved.expose(), "state-secret-123");

    let pool = r#"{"version":1,"providers":{},"credential_pool":{"anthropic":[{"access_token":"pool-token-456"}]}}"#;
    let resolved = hermes_agent_rs::provider::auth::parse_auth_store(pool, "anthropic")
        .expect("pool parse")
        .expect("pool credential");
    assert_eq!(resolved.expose(), "pool-token-456");

    let placeholder = r#"{"credential_pool":{"anthropic":[{"access_token":"your_api_key"}]}}"#;
    assert!(
        hermes_agent_rs::provider::auth::parse_auth_store(placeholder, "anthropic")
            .expect("placeholder parse")
            .is_none()
    );
    assert!(
        hermes_agent_rs::provider::auth::parse_auth_store("not json", "anthropic")
            .expect("corrupt store parse")
            .is_none()
    );
}

#[test]
fn missing_auth_file_yields_no_stored_credential() {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-provider-auth-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create auth test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict auth test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve auth test home");
    let store = AuthFileStore { home: &home };
    assert!(store
        .load("anthropic")
        .expect("missing auth file read")
        .is_none());
    fs::remove_dir_all(root).expect("remove auth test home");
}

#[test]
fn environment_debug_lists_names_only() {
    let env = MapEnvironment::new().with("ANTHROPIC_API_KEY", "fixture-secret-value");
    let debug = format!("{env:?}");
    assert!(debug.contains("ANTHROPIC_API_KEY"));
    assert!(!debug.contains("fixture-secret-value"));
}
