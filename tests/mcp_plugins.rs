use hermes_agent_rs::mcp;
use hermes_agent_rs::plugins;
use serde_json::{json, Value};
use std::path::Path;

#[cfg(not(windows))]
const MCP_ROOT: &str = "/srv/hermes-fixtures/mcp";
#[cfg(windows)]
const MCP_ROOT: &str = r"C:\srv\hermes-fixtures\mcp";
#[cfg(not(windows))]
const PLUGIN_ROOT: &str = "/srv/hermes-fixtures/plugins/fixture-plugin";
#[cfg(windows)]
const PLUGIN_ROOT: &str = r"C:\srv\hermes-fixtures\plugins\fixture-plugin";

fn mcp_spec(yaml: &str) -> mcp::McpServerSpec {
    let mut specs = mcp::parse_manifest(yaml).expect("fixture manifest must parse");
    assert_eq!(specs.len(), 1, "fixture must declare exactly one server");
    specs.remove(0)
}

fn plugin_manifest(yaml: &str) -> plugins::PluginManifest {
    plugins::parse_manifest(yaml).expect("fixture plugin manifest must parse")
}

fn valid_stdio_manifest() -> &'static str {
    r#"
mcp_servers:
  fixture-files:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools, resources]
    command: fixture-server
    args: ["--root", "workspace", "--token=${FIXTURE_TOKEN}"]
    cwd: fixtures/files
    env:
      FIXTURE_MODE: readonly
      FIXTURE_TOKEN: "${FIXTURE_TOKEN}"
    enabled: true
    timeout_seconds: 30
    trust: untrusted
    tools:
      include: [read_file]
"#
}

fn valid_plugin_manifest() -> &'static str {
    r#"
name: fixture-plugin
version: "0.1.0"
description: "Synthetic fixture plugin."
kind: standalone
transport: in_process
entrypoint: fixture_plugin/__init__.py
capabilities: [conversation.cards]
provides_tools: [fixture_echo]
provides_hooks: [pre_tool_call]
requires_env: [FIXTURE_TOKEN]
"#
}

#[test]
fn mcp_manifest_parses_registers_and_is_disabled_by_default() {
    let spec = mcp_spec(valid_stdio_manifest());
    assert_eq!(spec.name, "fixture-files");
    assert_eq!(spec.transport, mcp::McpTransport::Stdio);
    assert_eq!(
        spec.capabilities,
        vec![mcp::McpCapability::Tools, mcp::McpCapability::Resources]
    );
    assert_eq!(spec.timeout_seconds, 30);
    assert_eq!(spec.trust, mcp::McpTrust::Untrusted);
    assert!(spec.enabled);
    assert_eq!(spec.env["FIXTURE_TOKEN"], "${FIXTURE_TOKEN}");

    let mut registry = mcp::McpRegistry::new();
    registry
        .register(mcp::McpScope::Project, Path::new(MCP_ROOT), spec)
        .expect("registration must succeed");
    assert_eq!(registry.len(), 1);
    assert_eq!(
        registry.get("fixture-files").unwrap().scope,
        mcp::McpScope::Project
    );

    let plan = registry.activation_plan(&mcp::ActivationPolicy::new());
    assert_eq!(plan.len(), 1);
    assert_eq!(
        plan[0].state,
        mcp::ServerActivationState::Disabled(mcp::ActivationDenial::NotExplicitlyEnabled)
    );
    assert!(plan[0].external_process);
    assert!(!plan[0].network_required);

    let mut policy = mcp::ActivationPolicy::new();
    policy.enable("fixture-files");
    let plan = registry.activation_plan(&policy);
    assert_eq!(plan[0].state, mcp::ServerActivationState::Active);
}

#[test]
fn mcp_manifest_disabled_flag_blocks_an_enabled_policy() {
    let yaml = valid_stdio_manifest().replace("enabled: true", "enabled: false");
    let spec = mcp_spec(&yaml);
    assert!(!spec.enabled);
    let mut registry = mcp::McpRegistry::new();
    registry
        .register(mcp::McpScope::User, Path::new(MCP_ROOT), spec)
        .unwrap();
    let mut policy = mcp::ActivationPolicy::new();
    policy.enable("fixture-files");
    let plan = registry.activation_plan(&policy);
    assert_eq!(
        plan[0].state,
        mcp::ServerActivationState::Disabled(mcp::ActivationDenial::ManifestDisabled)
    );
}

#[test]
fn mcp_http_manifest_plan_marks_network_without_opening_it() {
    let yaml = r#"
mcp_servers:
  fixture-remote:
    version: "2.0.0"
    transport: http
    capabilities: [prompts]
    url: "https://example.invalid/mcp"
    headers:
      Authorization: "${MCP_BEARER}"
    enabled: true
"#;
    let spec = mcp_spec(yaml);
    assert_eq!(spec.transport, mcp::McpTransport::Http);
    let mut registry = mcp::McpRegistry::new();
    registry
        .register(mcp::McpScope::Plugin, Path::new(MCP_ROOT), spec)
        .unwrap();
    let mut policy = mcp::ActivationPolicy::new();
    policy.enable("fixture-remote");
    let plan = registry.activation_plan(&policy);
    assert_eq!(plan[0].state, mcp::ServerActivationState::Active);
    assert!(plan[0].network_required);
    assert!(!plan[0].external_process);
}

#[test]
fn mcp_manifest_output_is_deterministically_sorted() {
    let yaml = r#"
mcp_servers:
  zeta:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: zeta-server
  alpha:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: alpha-server
"#;
    let specs = mcp::parse_manifest(yaml).unwrap();
    let names: Vec<&str> = specs.iter().map(|spec| spec.name.as_str()).collect();
    assert_eq!(names, vec!["alpha", "zeta"]);
}

#[test]
fn mcp_duplicate_registration_is_rejected() {
    let spec = mcp_spec(valid_stdio_manifest());
    let mut registry = mcp::McpRegistry::new();
    registry
        .register(mcp::McpScope::User, Path::new(MCP_ROOT), spec.clone())
        .unwrap();
    let error = registry
        .register(mcp::McpScope::Project, Path::new(MCP_ROOT), spec)
        .unwrap_err();
    assert_eq!(error.code, mcp::McpErrorCode::DuplicateServer);
}

#[test]
fn mcp_unsupported_transport_is_rejected() {
    let yaml = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: sse
    capabilities: [tools]
    command: fixture-server
"#;
    let error = mcp::parse_manifest(yaml).unwrap_err();
    assert_eq!(error.code, mcp::McpErrorCode::UnsupportedTransport);

    let padded = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: " stdio "
    capabilities: [tools]
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(padded).unwrap_err().code,
        mcp::McpErrorCode::UnsupportedTransport
    );
}

#[test]
fn mcp_unknown_and_duplicate_capabilities_are_rejected() {
    let unknown = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [telepathy]
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(unknown).unwrap_err().code,
        mcp::McpErrorCode::UnknownCapability
    );

    let duplicate = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools, tools]
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(duplicate).unwrap_err().code,
        mcp::McpErrorCode::DuplicateCapability
    );
}

#[test]
fn mcp_malformed_or_incomplete_schema_is_rejected() {
    let missing_capabilities = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(missing_capabilities).unwrap_err().code,
        mcp::McpErrorCode::MissingField
    );

    let unknown_field = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    sandbox: true
"#;
    assert_eq!(
        mcp::parse_manifest(unknown_field).unwrap_err().code,
        mcp::McpErrorCode::UnknownField
    );

    let wrong_type = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: tools
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(wrong_type).unwrap_err().code,
        mcp::McpErrorCode::Malformed
    );

    let root_sequence = "- not a manifest mapping\n";
    assert_eq!(
        mcp::parse_manifest(root_sequence).unwrap_err().code,
        mcp::McpErrorCode::Malformed
    );

    let oversized = "x".repeat(mcp::MAX_MANIFEST_BYTES + 1);
    assert_eq!(
        mcp::parse_manifest(&oversized).unwrap_err().code,
        mcp::McpErrorCode::TooLarge
    );
}

#[test]
fn mcp_path_escapes_are_rejected() {
    let base = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    cwd: CWD
"#;
    for (cwd, code) in [
        ("../escape", mcp::McpErrorCode::PathEscape),
        ("/tmp/escape", mcp::McpErrorCode::PathEscape),
        ("fixtures/../escape", mcp::McpErrorCode::PathEscape),
        (r"fixtures\escape", mcp::McpErrorCode::InvalidPath),
    ] {
        let yaml = base.replace("CWD", cwd);
        assert_eq!(
            mcp::parse_manifest(&yaml).unwrap_err().code,
            code,
            "cwd {cwd:?} must be rejected"
        );
    }
}

#[test]
fn mcp_inline_secrets_and_bad_references_are_rejected() {
    let env_secret = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    env:
      FIXTURE_TOKEN: "ghp_abcdefghijklmnopqrstuvwxyz"
"#;
    assert_eq!(
        mcp::parse_manifest(env_secret).unwrap_err().code,
        mcp::McpErrorCode::InlineSecret
    );

    let header_secret = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: http
    capabilities: [tools]
    url: "https://example.invalid/mcp"
    headers:
      Authorization: "Bearer literal-token"
"#;
    assert_eq!(
        mcp::parse_manifest(header_secret).unwrap_err().code,
        mcp::McpErrorCode::InlineSecret
    );

    let bad_reference = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    env:
      FIXTURE_TOKEN: "${1BAD}"
"#;
    assert_eq!(
        mcp::parse_manifest(bad_reference).unwrap_err().code,
        mcp::McpErrorCode::InvalidValue
    );

    let arg_secret = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    args: ["--token=literal"]
"#;
    assert_eq!(
        mcp::parse_manifest(arg_secret).unwrap_err().code,
        mcp::McpErrorCode::InlineSecret
    );
}

#[test]
fn mcp_transport_conflicts_unsupported_auth_and_plaintext_remote_are_rejected() {
    let stdio_with_url = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: stdio
    capabilities: [tools]
    command: fixture-server
    url: "https://example.invalid/mcp"
"#;
    assert_eq!(
        mcp::parse_manifest(stdio_with_url).unwrap_err().code,
        mcp::McpErrorCode::ConflictingTransport
    );

    let http_with_command = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: http
    capabilities: [tools]
    url: "https://example.invalid/mcp"
    command: fixture-server
"#;
    assert_eq!(
        mcp::parse_manifest(http_with_command).unwrap_err().code,
        mcp::McpErrorCode::ConflictingTransport
    );

    let oauth = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: http
    capabilities: [tools]
    url: "https://example.invalid/mcp"
    auth: oauth
"#;
    assert_eq!(
        mcp::parse_manifest(oauth).unwrap_err().code,
        mcp::McpErrorCode::UnsupportedAuth
    );

    let plaintext = r#"
mcp_servers:
  fixture-server:
    version: "1.0.0"
    transport: http
    capabilities: [tools]
    url: "http://example.invalid/mcp"
"#;
    assert_eq!(
        mcp::parse_manifest(plaintext).unwrap_err().code,
        mcp::McpErrorCode::InvalidValue
    );
}

#[test]
fn mcp_registration_revalidates_forged_specs_and_bounds() {
    let mut registry = mcp::McpRegistry::new();
    let root = Path::new(MCP_ROOT);

    let mut invalid_name = mcp_spec(valid_stdio_manifest());
    invalid_name.name = "Bad Name".into();
    assert_eq!(
        registry
            .register(mcp::McpScope::User, root, invalid_name)
            .unwrap_err()
            .code,
        mcp::McpErrorCode::InvalidName
    );

    let mut zero_timeout = mcp_spec(valid_stdio_manifest());
    zero_timeout.timeout_seconds = 0;
    assert_eq!(
        registry
            .register(mcp::McpScope::User, root, zero_timeout)
            .unwrap_err()
            .code,
        mcp::McpErrorCode::InvalidValue
    );

    let mut too_many_args = mcp_spec(valid_stdio_manifest());
    too_many_args.args = vec!["--flag".to_owned(); 65];
    assert_eq!(
        registry
            .register(mcp::McpScope::User, root, too_many_args)
            .unwrap_err()
            .code,
        mcp::McpErrorCode::InvalidValue
    );
}

#[test]
fn mcp_source_root_must_be_absolute_and_traversal_free() {
    let mut registry = mcp::McpRegistry::new();
    let spec = mcp_spec(valid_stdio_manifest());
    assert_eq!(
        registry
            .register(
                mcp::McpScope::User,
                Path::new("relative/root"),
                spec.clone()
            )
            .unwrap_err()
            .code,
        mcp::McpErrorCode::InvalidValue
    );
    assert_eq!(
        registry
            .register(mcp::McpScope::User, Path::new("/srv/../etc"), spec)
            .unwrap_err()
            .code,
        mcp::McpErrorCode::InvalidValue
    );
}

#[test]
fn rpc_request_frames_are_bounded_and_strict() {
    let request = mcp::parse_request_frame(
        br#"{"jsonrpc":"2.0","id":"req-1","method":"tools/call","params":{"name":"read_file"}}"#,
    )
    .unwrap();
    assert_eq!(request.id, Some(mcp::RpcId::String("req-1".into())));
    assert_eq!(request.method, "tools/call");
    assert!(request.params.is_some());

    let notification =
        mcp::parse_request_frame(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .unwrap();
    assert_eq!(notification.id, None);
    assert!(notification.params.is_none());

    let oversized = vec![b'x'; mcp::MAX_FRAME_BYTES + 1];
    assert_eq!(
        mcp::parse_request_frame(&oversized).unwrap_err().code,
        mcp::McpErrorCode::TooLarge
    );

    let wrong_version =
        mcp::parse_request_frame(br#"{"jsonrpc":"1.0","id":1,"method":"tools/list"}"#);
    assert_eq!(
        wrong_version.unwrap_err().code,
        mcp::McpErrorCode::Malformed
    );

    let unknown_field =
        mcp::parse_request_frame(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","extra":true}"#);
    assert_eq!(
        unknown_field.unwrap_err().code,
        mcp::McpErrorCode::UnknownField
    );

    let array_params =
        mcp::parse_request_frame(br#"{"jsonrpc":"2.0","id":1,"method":"tools/list","params":[]}"#);
    assert_eq!(
        array_params.unwrap_err().code,
        mcp::McpErrorCode::InvalidValue
    );
}

#[test]
fn rpc_output_frames_are_bounded() {
    let text = mcp::encode_result_frame(&mcp::RpcId::Number(7), &json!({"tools": []})).unwrap();
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(parsed["id"], 7);
    assert_eq!(parsed["jsonrpc"], "2.0");

    let oversized = "x".repeat(mcp::MAX_FRAME_BYTES);
    assert_eq!(
        mcp::encode_result_frame(&mcp::RpcId::Number(1), &Value::String(oversized))
            .unwrap_err()
            .code,
        mcp::McpErrorCode::TooLarge
    );

    let message = "m".repeat(10_000);
    let text = mcp::encode_error_frame(Some(&mcp::RpcId::Number(2)), -32602, &message).unwrap();
    assert!(text.len() <= mcp::MAX_FRAME_BYTES);
    let parsed: Value = serde_json::from_str(&text).unwrap();
    assert!(parsed["error"]["message"].as_str().unwrap().chars().count() <= 240);
}

#[test]
fn plugin_registration_requires_explicit_enable_and_capability_grant() {
    let manifest = plugin_manifest(valid_plugin_manifest());
    assert_eq!(manifest.kind, plugins::PluginKind::Standalone);
    assert_eq!(manifest.transport, plugins::PluginTransport::InProcess);
    assert_eq!(
        manifest.capabilities,
        vec![plugins::PluginCapability::ConversationCards]
    );

    let mut registry = plugins::PluginRegistry::new();
    registry
        .register(plugins::PluginScope::User, Path::new(PLUGIN_ROOT), manifest)
        .unwrap();
    assert_eq!(registry.len(), 1);

    let default_plan = registry.activation_plan(&plugins::PluginActivationPolicy::new());
    assert_eq!(
        default_plan[0].state,
        plugins::PluginActivationState::Disabled
    );
    assert_eq!(
        default_plan[0].pending_capabilities,
        vec![plugins::PluginCapability::ConversationCards]
    );

    let mut policy = plugins::PluginActivationPolicy::new();
    policy.enable("fixture-plugin");
    let denied = registry.activation_plan(&policy);
    assert_eq!(denied[0].state, plugins::PluginActivationState::Denied);

    policy.grant(
        "fixture-plugin",
        plugins::PluginCapability::ConversationCards,
    );
    let active = registry.activation_plan(&policy);
    assert_eq!(active[0].state, plugins::PluginActivationState::Active);
    assert!(active[0].pending_capabilities.is_empty());

    let mut grant_only = plugins::PluginActivationPolicy::new();
    grant_only.grant(
        "fixture-plugin",
        plugins::PluginCapability::ConversationCards,
    );
    let disabled = registry.activation_plan(&grant_only);
    assert_eq!(disabled[0].state, plugins::PluginActivationState::Disabled);
}

#[test]
fn plugin_duplicate_registration_is_rejected() {
    let manifest = plugin_manifest(valid_plugin_manifest());
    let mut registry = plugins::PluginRegistry::new();
    registry
        .register(
            plugins::PluginScope::User,
            Path::new(PLUGIN_ROOT),
            manifest.clone(),
        )
        .unwrap();
    let error = registry
        .register(
            plugins::PluginScope::Project,
            Path::new(PLUGIN_ROOT),
            manifest,
        )
        .unwrap_err();
    assert_eq!(error.code, plugins::PluginErrorCode::DuplicatePlugin);
}

#[test]
fn plugin_unknown_capability_and_transport_are_rejected() {
    let unknown_capability = valid_plugin_manifest().replace(
        "capabilities: [conversation.cards]",
        "capabilities: [filesystem.write]",
    );
    assert_eq!(
        plugins::parse_manifest(&unknown_capability)
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::UnknownCapability
    );

    let duplicate_capability = valid_plugin_manifest().replace(
        "capabilities: [conversation.cards]",
        "capabilities: [conversation.cards, conversation.cards]",
    );
    assert_eq!(
        plugins::parse_manifest(&duplicate_capability)
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::DuplicateCapability
    );

    let unsupported_transport =
        valid_plugin_manifest().replace("transport: in_process", "transport: subprocess");
    assert_eq!(
        plugins::parse_manifest(&unsupported_transport)
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::UnsupportedTransport
    );

    let padded_transport =
        valid_plugin_manifest().replace("transport: in_process", "transport: \" in_process \"");
    assert_eq!(
        plugins::parse_manifest(&padded_transport).unwrap_err().code,
        plugins::PluginErrorCode::UnsupportedTransport
    );
}

#[test]
fn plugin_path_and_secret_controls_are_enforced() {
    for (entrypoint, code) in [
        ("../outside.py", plugins::PluginErrorCode::PathEscape),
        ("/tmp/plugin.py", plugins::PluginErrorCode::PathEscape),
        ("fixture_plugin.txt", plugins::PluginErrorCode::InvalidPath),
    ] {
        let yaml = valid_plugin_manifest().replace(
            "entrypoint: fixture_plugin/__init__.py",
            &format!("entrypoint: {entrypoint}"),
        );
        assert_eq!(
            plugins::parse_manifest(&yaml).unwrap_err().code,
            code,
            "entrypoint {entrypoint:?} must be rejected"
        );
    }

    let inline_secret = valid_plugin_manifest().replace(
        "requires_env: [FIXTURE_TOKEN]",
        "requires_env:\n  - name: FIXTURE_TOKEN\n    value: \"sk-live-secret\"",
    );
    assert_eq!(
        plugins::parse_manifest(&inline_secret).unwrap_err().code,
        plugins::PluginErrorCode::InlineSecret
    );

    let mapping_without_value = valid_plugin_manifest().replace(
        "requires_env: [FIXTURE_TOKEN]",
        "requires_env:\n  - name: FIXTURE_TOKEN",
    );
    let parsed = plugins::parse_manifest(&mapping_without_value)
        .expect("metadata mapping without inline secret is accepted");
    assert_eq!(parsed.requires_env, vec!["FIXTURE_TOKEN"]);
}

#[test]
fn plugin_malformed_or_unknown_schema_is_rejected() {
    let unknown_field = format!("{}\nconfig_schema: {{}}\n", valid_plugin_manifest());
    assert_eq!(
        plugins::parse_manifest(&unknown_field).unwrap_err().code,
        plugins::PluginErrorCode::UnknownField
    );

    let missing_version = valid_plugin_manifest().replace("version: \"0.1.0\"\n", "");
    assert_eq!(
        plugins::parse_manifest(&missing_version).unwrap_err().code,
        plugins::PluginErrorCode::MissingField
    );

    let wrong_type = valid_plugin_manifest().replace(
        "capabilities: [conversation.cards]",
        "capabilities: conversation.cards",
    );
    assert_eq!(
        plugins::parse_manifest(&wrong_type).unwrap_err().code,
        plugins::PluginErrorCode::Malformed
    );

    let oversized = "x".repeat(plugins::MAX_PLUGIN_MANIFEST_BYTES + 1);
    assert_eq!(
        plugins::parse_manifest(&oversized).unwrap_err().code,
        plugins::PluginErrorCode::TooLarge
    );
}

#[test]
fn plugin_registration_revalidates_forged_manifests() {
    let mut registry = plugins::PluginRegistry::new();
    let root = Path::new(PLUGIN_ROOT);

    let mut invalid_name = plugin_manifest(valid_plugin_manifest());
    invalid_name.name = "Fixture".into();
    assert_eq!(
        registry
            .register(plugins::PluginScope::User, root, invalid_name)
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::InvalidName
    );

    let mut too_many_surfaces = plugin_manifest(valid_plugin_manifest());
    too_many_surfaces.provides_tools = vec!["fixture_echo".to_owned(); 65];
    assert_eq!(
        registry
            .register(plugins::PluginScope::User, root, too_many_surfaces)
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::InvalidValue
    );

    let manifest = plugin_manifest(valid_plugin_manifest());
    assert_eq!(
        registry
            .register(
                plugins::PluginScope::User,
                Path::new("relative/root"),
                manifest,
            )
            .unwrap_err()
            .code,
        plugins::PluginErrorCode::InvalidValue
    );
}
