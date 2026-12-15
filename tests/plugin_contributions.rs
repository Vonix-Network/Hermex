use hermes_agent_rs::plugins::{
    self, audit_plugin_dir, cached_plugin_profiles, store_plugin_profiles, HostedHttpAdmission,
    LocaleMetadata, PlatformContribution, PluginContributionError, PluginContributionRegistry,
    PluginContributor, PluginObject, PluginRestartTracker, PluginSectionContent, PluginToolSpec,
    ProviderKind, DEFAULT_SYSTEM_PROMPT_SECTION_MAX_CHARS, INHERITABLE_CORE_BLOCKS,
    PLUGIN_SECTIONS_END, PLUGIN_SECTIONS_START, SYSTEM_PROMPT_SECTION_HEADING_PREFIX, VERDICT_HOST,
    VERDICT_IN_PROCESS,
};
use serde_json::json;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "hermes-plugin-contrib-{}-{label}-{sequence}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("temp dir must be creatable");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn contributor(scope: &str, id: &str) -> PluginContributor {
    PluginContributor::new(scope, id, format!("{id}-plugin"))
}

fn tool(name: &str, override_builtin: bool) -> PluginToolSpec {
    PluginToolSpec {
        name: name.to_owned(),
        toolset: "plugin_tools".to_owned(),
        schema: json!({"type": "object", "properties": {}}),
        description: "plugin tool".to_owned(),
        emoji: "".to_owned(),
        override_builtin,
        default_platforms: Vec::new(),
    }
}

fn platform(name: &str) -> PlatformContribution {
    let mut contribution = PlatformContribution::new(name, "Friendly Name");
    contribution.adapter_factory = Some("build_adapter".to_owned());
    contribution.check_fn = Some("check_platform".to_owned());
    contribution
}

fn manifest_yaml(extra: &str) -> String {
    format!(
        r#"
name: demo-plugin
version: "0.1.0"
description: "Plugin contributions fixture."
kind: standalone
transport: in_process
entrypoint: __init__.py
capabilities: []
provides_tools: []
provides_hooks: []
{extra}
"#
    )
}

#[test]
fn isolation_audit_classifies_portable_host_and_in_process_reasons() {
    let temp = TempDir::new("audit-portable");
    let report = audit_plugin_dir(&temp.path, None);
    assert_eq!(report.verdict, "portable");
    assert!(report.host_ready());
    assert!(report.reasons.is_empty());
    assert_eq!(
        report.summary(),
        "portable plugin (no Python): runs anywhere"
    );

    fs::write(
        temp.path.join("__init__.py"),
        "def _register(ctx):\n    pass\n",
    )
    .unwrap();
    let host_manifest = plugins::parse_manifest(&manifest_yaml("")).unwrap();
    let report = audit_plugin_dir(&temp.path, Some(&host_manifest));
    assert_eq!(report.verdict, VERDICT_HOST);
    assert!(report.reasons.is_empty());

    let platform_manifest =
        plugins::parse_manifest(&manifest_yaml("").replace("kind: standalone", "kind: platform"))
            .unwrap();
    let report = audit_plugin_dir(&temp.path, Some(&platform_manifest));
    assert_eq!(report.verdict, VERDICT_IN_PROCESS);
    assert!(report
        .reasons
        .iter()
        .any(|reason| reason.contains("kind 'platform'")));

    // Tests are skipped by the audit and never contribute reasons.
    fs::create_dir_all(temp.path.join("tests")).unwrap();
    fs::write(
        temp.path.join("tests/test_bad.py"),
        "ctx.register_platform('x', 'y')\n",
    )
    .unwrap();
    fs::write(
        temp.path.join("test_root.py"),
        "ctx.register_platform('x', 'y')\n",
    )
    .unwrap();
    let report = audit_plugin_dir(&temp.path, Some(&host_manifest));
    assert!(report.reasons.is_empty());
}

#[test]
fn isolation_audit_flags_ctx_and_registry_escapes_and_dashboard_streams() {
    let temp = TempDir::new("audit-reasons");
    fs::write(temp.path.join("__init__.py"), "").unwrap();
    fs::write(
        temp.path.join("main.py"),
        r#"
import hermes_cli.plugins as plugins
from tools import registry

def register(ctx):
    ctx.register_platform("acme", "Acme")
    ctx.register_cli_command("acme")
    plugins.LIVE = True
    registry.register("tool", object())
    # a local assignment is fine
    local = 1
"#,
    )
    .unwrap();
    let report = audit_plugin_dir(&temp.path, None);
    assert_eq!(report.verdict, VERDICT_IN_PROCESS);
    assert!(report
        .reasons
        .iter()
        .any(|reason| reason.contains("ctx.register_platform(): platform adapters")));
    assert!(report
        .reasons
        .iter()
        .any(|reason| reason.contains("patches hermes_cli.plugins.LIVE")));
    assert!(report
        .reasons
        .iter()
        .any(|reason| reason.contains("tools.registry.register()")));
    assert!(report
        .notes
        .iter()
        .any(|note| note.contains("ctx.register_cli_command() is skipped")));
    assert!(report.ctx_methods.contains("register_platform"));
    assert!(report.ctx_methods.contains("register_cli_command"));
    assert!(!report.reasons.iter().any(|reason| reason.contains("local")));

    let dashboard = temp.path.join("dashboard");
    fs::create_dir_all(&dashboard).unwrap();
    fs::write(dashboard.join("manifest.json"), r#"{"api": "api.py"}"#).unwrap();
    fs::write(
        dashboard.join("api.py"),
        "from fastapi.responses import StreamingResponse\n",
    )
    .unwrap();
    let report = audit_plugin_dir(&temp.path, None);
    assert!(report
        .reasons
        .iter()
        .any(|reason| reason.contains("dashboard backend API streams")));
}

#[test]
fn restart_tracker_bounds_deaths_and_skips_culprit() {
    let mut tracker = PluginRestartTracker::default();
    assert_eq!(
        tracker.record_death(0.0).unwrap(),
        Duration::from_secs_f64(0.5)
    );
    assert_eq!(
        tracker.record_death(10.0).unwrap(),
        Duration::from_secs_f64(1.0)
    );
    assert_eq!(
        tracker.record_death(20.0).unwrap(),
        Duration::from_secs_f64(1.5)
    );
    let refusal = tracker.record_death(30.0).unwrap_err();
    assert_eq!(refusal.deaths, 4);
    assert_eq!(tracker.deaths_in_window(), 4);
    // At the exact window edge a death no longer counts; the newer one still does.
    let mut tracker = PluginRestartTracker::new();
    tracker.record_death(0.0).unwrap();
    tracker.record_death(1.0).unwrap();
    assert_eq!(
        tracker.record_death(600.0).unwrap(),
        Duration::from_secs_f64(1.0)
    );
    assert_eq!(tracker.deaths_in_window(), 2);
    // Past the window every old death is pruned before the new one is recorded.
    let mut tracker = PluginRestartTracker::new();
    tracker.record_death(0.0).unwrap();
    tracker.record_death(1.0).unwrap();
    assert_eq!(
        tracker.record_death(700.5).unwrap(),
        Duration::from_secs_f64(0.5)
    );
    assert_eq!(tracker.deaths_in_window(), 1);
    assert!(!tracker.record_death(f64::NAN).is_ok());

    let keys = vec!["a".to_owned(), "b".to_owned(), "a".to_owned()];
    assert_eq!(
        PluginRestartTracker::restart_targets(&keys, Some("b")),
        vec!["a".to_owned()]
    );
    assert_eq!(
        PluginRestartTracker::restart_targets(&keys, None),
        vec!["a".to_owned(), "b".to_owned()]
    );
}

#[test]
fn profile_cache_round_trips_and_invalidates_on_fingerprint_change() {
    let temp = TempDir::new("profile-cache");
    let home = temp.path.join("home");
    let plugin_dir = temp.path.join("plugin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&plugin_dir).unwrap();
    fs::write(plugin_dir.join("plugin.yaml"), manifest_yaml("")).unwrap();
    fs::write(plugin_dir.join("__init__.py"), "PROFILES = []\n").unwrap();
    let payload = json!({"profiles": [{"id": "demo"}]});
    assert!(store_plugin_profiles(&home, &plugin_dir, "demo_plugin", &payload).unwrap());
    assert_eq!(
        cached_plugin_profiles(&home, &plugin_dir, "demo_plugin"),
        Some(payload)
    );
    assert_eq!(
        cached_plugin_profiles(&home, &plugin_dir, "other_module"),
        None
    );

    // Error payloads are never cached.
    let error_payload = json!({"error": "cannot import"});
    assert!(!store_plugin_profiles(&home, &plugin_dir, "demo_plugin", &error_payload).unwrap());

    fs::write(plugin_dir.join("__init__.py"), "PROFILES = [1]\n").unwrap();
    assert_eq!(
        cached_plugin_profiles(&home, &plugin_dir, "demo_plugin"),
        None
    );
    let cache_path = plugins::plugin_profiles_cache_path(&home, &plugin_dir).unwrap();
    assert!(cache_path.starts_with(home.join("cache/plugin_host")));
}

#[test]
fn hosted_http_admission_prefers_local_guard_and_maps_401() {
    let authenticated = HostedHttpAdmission::for_request(true);
    let anonymous = HostedHttpAdmission::for_request(false);
    assert!(authenticated.is_authenticated());
    assert!(!anonymous.is_authenticated());
    assert!(anonymous.admitted(|| Ok(())).unwrap());
    assert!(authenticated.admitted(|| Err(401)).unwrap());
    assert!(!anonymous.admitted(|| Err(401)).unwrap());
    assert_eq!(anonymous.admitted(|| Err(503)), Err(503));

    assert!(HostedHttpAdmission::from_route_guard(|| Ok(()))
        .unwrap()
        .is_authenticated());
    assert!(!HostedHttpAdmission::from_route_guard(|| Err(401))
        .unwrap()
        .is_authenticated());
    assert_eq!(
        HostedHttpAdmission::from_route_guard(|| Err(403)).err(),
        Some(403)
    );
}

#[test]
fn tools_require_override_permission_and_shadowing_warns() {
    let mut registry = PluginContributionRegistry::new("home-a");
    registry.seed_builtin_tool("write_file");
    let plain = contributor("home-a", "acme");
    let error = registry
        .register_tool(&plain, tool("write_file", true))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Plugin \"acme-plugin\" cannot override built-in tool \"write_file\". Set \
         plugins.entries.acme.allow_tool_override: true in config.yaml to allow this plugin to \
         replace built-in tools."
    );
    assert_eq!(
        registry
            .register_tool(&plain, tool("write_file", false))
            .unwrap(),
        false
    );
    assert!(registry
        .warnings()
        .iter()
        .any(|warning| warning
            .contains("tried to shadow global tool write_file without override=True")));

    let mut allowed = plain.clone();
    allowed.allow_tool_override = true;
    assert!(registry
        .register_tool(&allowed, tool("write_file", true))
        .unwrap());
    assert_eq!(
        registry
            .resolve_tool("home-a", "write_file")
            .unwrap()
            .plugin_id,
        "acme"
    );

    // A second plugin overriding displaces acme; unloading restores acme.
    let mut bundled = contributor("home-a", "beta");
    bundled.bundled = true;
    assert!(registry
        .register_tool(&bundled, tool("write_file", true))
        .unwrap());
    assert_eq!(
        registry
            .resolve_tool("home-a", "write_file")
            .unwrap()
            .plugin_id,
        "beta"
    );
    registry.unload(&bundled);
    assert_eq!(
        registry
            .resolve_tool("home-a", "write_file")
            .unwrap()
            .plugin_id,
        "acme"
    );

    // Re-registering your own tool without override is allowed.
    assert!(registry
        .register_tool(&allowed, tool("write_file", false))
        .unwrap());

    let bad_schema = PluginToolSpec {
        schema: json!("not an object"),
        ..tool("bad_tool", false)
    };
    assert!(matches!(
        registry.register_tool(&plain, bad_schema),
        Err(PluginContributionError::InvalidValue(_))
    ));
    let bad_name = tool("Bad Name", false);
    assert!(matches!(
        registry.register_tool(&plain, bad_name),
        Err(PluginContributionError::InvalidValue(_))
    ));
}

#[test]
fn platforms_refuse_core_trusted_inbound_and_restore_previous() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    let mut trusted = platform("telegram");
    trusted.trusted_inbound = true;
    let error = registry.register_platform(&acme, trusted).unwrap_err();
    assert!(error
        .to_string()
        .contains("tried to register core platform 'telegram' with trusted_inbound"));
    assert_eq!(registry.plugin_platform_names().len(), 0);

    let mut bundled = acme.clone();
    bundled.plugin_id = "bundled".to_owned();
    bundled.bundled = true;
    let mut trusted = platform("telegram");
    trusted.trusted_inbound = true;
    assert!(registry.register_platform(&bundled, trusted).unwrap());
    assert_eq!(
        registry
            .resolve_platform("home-a", "telegram")
            .unwrap()
            .plugin_id,
        "bundled"
    );

    // A non-core trusted platform is admitted.
    let mut custom = platform("acme_chat");
    custom.trusted_inbound = true;
    assert!(registry.register_platform(&acme, custom).unwrap());

    // Scoped registration supersedes and unload restores the earlier entry.
    let mut replacement = contributor("home-a", "beta");
    replacement.plugin_id = "beta".to_owned();
    let mut beta_platform = platform("acme_chat");
    beta_platform.label = "Beta".to_owned();
    assert!(registry
        .register_platform(&replacement, beta_platform)
        .unwrap());
    assert_eq!(
        registry
            .resolve_platform("home-a", "acme_chat")
            .unwrap()
            .plugin_id,
        "beta"
    );
    assert!(registry.plugin_platform_names().contains("acme_chat"));
    registry.unload(&replacement);
    assert_eq!(
        registry
            .resolve_platform("home-a", "acme_chat")
            .unwrap()
            .plugin_id,
        "acme"
    );

    // Missing callables and unknown extra keys are refused.
    let mut missing_adapter = platform("acme_two");
    missing_adapter.adapter_factory = None;
    assert!(matches!(
        registry.register_platform(&acme, missing_adapter),
        Err(PluginContributionError::InvalidValue(_))
    ));
    let mut wrong_key = platform("acme_three");
    wrong_key.extra.insert("unknown".to_owned(), json!(true));
    assert!(registry
        .register_platform(&acme, wrong_key)
        .unwrap_err()
        .to_string()
        .contains("unexpected keyword argument"));
}

#[test]
fn platform_and_slack_handlers_validate_and_normalize() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    registry
        .register_platform_handler(&acme, " Telegram ", Some("factory"))
        .unwrap();
    assert_eq!(registry.platform_handlers("telegram").len(), 1);
    assert_eq!(
        registry.platform_handlers("TELEGRAM")[0].platform,
        "telegram"
    );
    assert!(registry
        .register_platform_handler(&acme, "  ", Some("factory"))
        .unwrap_err()
        .to_string()
        .contains("empty platform name"));
    assert!(registry
        .register_platform_handler(&acme, "slack", None)
        .unwrap_err()
        .to_string()
        .contains("non-callable factory"));

    registry
        .register_slack_action_handler(&acme, "approve", Some("callback"))
        .unwrap();
    assert_eq!(registry.slack_action_handlers().len(), 1);
    assert!(registry
        .register_slack_action_handler(&acme, "approve", None)
        .unwrap_err()
        .to_string()
        .contains("non-callable callback"));
    assert!(registry
        .register_slack_action_handler(&acme, "  ", Some("callback"))
        .unwrap_err()
        .to_string()
        .contains("empty action_id"));
}

#[test]
fn dashboard_auth_ignores_wrong_scope_and_upserts_globally() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    let other_scope = contributor("home-b", "acme");
    assert_eq!(
        registry.register_dashboard_auth_provider(&acme, PluginObject::wrong_type(json!({}))),
        None
    );
    assert!(registry
        .warnings()
        .iter()
        .any(|warning| warning.contains("does not inherit from DashboardAuthProvider")));
    assert_eq!(
        registry.register_dashboard_auth_provider(
            &other_scope,
            PluginObject::typed("acme-auth", json!({"display_name": "Acme"}))
        ),
        None
    );
    assert!(registry
        .warnings()
        .iter()
        .any(|warning| warning.contains("owned by launch scope home-a")));
    assert_eq!(
        registry.register_dashboard_auth_provider(&acme, PluginObject::typed("", json!({}))),
        None
    );
    assert!(registry
        .warnings()
        .iter()
        .any(|warning| warning.contains("missing name")));

    assert_eq!(
        registry
            .register_dashboard_auth_provider(
                &acme,
                PluginObject::typed("acme-auth", json!({"display_name": "Acme"}))
            )
            .as_deref(),
        Some("acme-auth")
    );
    assert_eq!(
        registry
            .dashboard_auth_provider("acme-auth")
            .unwrap()
            .display_name,
        "Acme"
    );

    // Replacement by another plugin survives unloading the original and unload_all of the original.
    let beta = contributor("home-a", "beta");
    registry
        .register_dashboard_auth_provider(
            &beta,
            PluginObject::typed("acme-auth", json!({"display_name": "Beta"})),
        )
        .expect("upsert");
    registry.unload(&acme);
    registry.unload_all(&acme);
    assert_eq!(
        registry
            .dashboard_auth_provider("acme-auth")
            .unwrap()
            .plugin_id,
        "beta"
    );
    registry.unload_all(&beta);
    assert!(registry.dashboard_auth_provider("acme-auth").is_none());
}

#[test]
fn system_prompt_sections_render_bounded_sorted_blocks() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    registry
        .register_system_prompt_section(
            &acme,
            "beta",
            PluginSectionContent::Text("  beta body  ".to_owned()),
            None,
            None,
        )
        .unwrap();
    registry
        .register_system_prompt_section(
            &acme,
            "alpha",
            PluginSectionContent::Text("alpha body".to_owned()),
            Some("after_memory"),
            Some(50),
        )
        .unwrap();
    let output = registry.render_system_prompt_sections();
    let expected = format!(
        "{PLUGIN_SECTIONS_START}\n{SYSTEM_PROMPT_SECTION_HEADING_PREFIX}alpha\n\
         <!-- hermes-plugin-section-chars:10 -->\n\nalpha body\n\n\
         {SYSTEM_PROMPT_SECTION_HEADING_PREFIX}beta\n\
         <!-- hermes-plugin-section-chars:9 -->\n\nbeta body\n{PLUGIN_SECTIONS_END}"
    );
    assert_eq!(output, expected);

    // Reserved markers and over-limit content are skipped.
    registry
        .register_system_prompt_section(
            &acme,
            "gamma",
            PluginSectionContent::Text(PLUGIN_SECTIONS_START.to_owned()),
            None,
            None,
        )
        .unwrap();
    registry
        .register_system_prompt_section(
            &acme,
            "delta",
            PluginSectionContent::Text("x".repeat(10)),
            None,
            Some(5),
        )
        .unwrap();
    registry
        .register_system_prompt_section(
            &acme,
            "epsilon",
            PluginSectionContent::Callable("section_fn".to_owned()),
            None,
            None,
        )
        .unwrap();
    let output = registry.render_system_prompt_sections();
    assert!(!output.contains("gamma"));
    assert!(!output.contains("delta"));
    assert!(!output.contains("epsilon"));

    let duplicate = registry
        .register_system_prompt_section(
            &acme,
            "alpha",
            PluginSectionContent::Text("again".to_owned()),
            None,
            None,
        )
        .unwrap_err();
    assert!(duplicate
        .to_string()
        .contains("system prompt section 'alpha' is already registered by plugin 'acme'"));
    assert!(registry
        .register_system_prompt_section(
            &acme,
            "Bad Id",
            PluginSectionContent::Text("x".to_owned()),
            None,
            None,
        )
        .is_err());
    assert!(registry
        .register_system_prompt_section(
            &acme,
            "valid",
            PluginSectionContent::Text("x".to_owned()),
            Some("before_memory"),
            None,
        )
        .unwrap_err()
        .to_string()
        .contains("position must be one of: after_memory"));
    assert!(registry
        .register_system_prompt_section(
            &acme,
            "valid",
            PluginSectionContent::Text("x".to_owned()),
            None,
            Some(0),
        )
        .is_err());
    assert_eq!(
        registry.system_prompt_sections().len(),
        5,
        "skipped render sections remain registered"
    );

    // At most 32 sections render.
    let mut many = PluginContributionRegistry::new("home-a");
    for index in 0..40 {
        many.register_system_prompt_section(
            &acme,
            &format!("section_{index:02}"),
            PluginSectionContent::Text("body".to_owned()),
            None,
            None,
        )
        .unwrap();
    }
    assert_eq!(
        many.render_system_prompt_sections()
            .matches("## Plugin Context:")
            .count(),
        32
    );

    // Aggregate budget skips sections that would push past 8000 characters.
    let mut budget = PluginContributionRegistry::new("home-a");
    for (id, len) in [("one", 3900), ("two", 3900), ("three", 10)] {
        budget
            .register_system_prompt_section(
                &acme,
                id,
                PluginSectionContent::Text("z".repeat(len)),
                None,
                Some(DEFAULT_SYSTEM_PROMPT_SECTION_MAX_CHARS),
            )
            .unwrap();
    }
    let output = budget.render_system_prompt_sections();
    assert!(output.contains("## Plugin Context: one"));
    assert!(output.contains("## Plugin Context: three"));
    assert!(!output.contains("## Plugin Context: two"));
}

#[test]
fn auxiliary_tasks_enforce_reserved_inheritance_and_defaults() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    let builtin = plugins::BUILTIN_AUXILIARY_TASKS[0];
    let error = registry
        .register_auxiliary_task(&acme, builtin, "Name", "Desc", None, None)
        .unwrap_err();
    assert!(error.to_string().contains("reserved for a built-in task"));
    assert!(registry
        .register_auxiliary_task(&acme, "Bad-Key", "Name", "Desc", None, None)
        .is_err());

    registry
        .register_auxiliary_task(
            &acme,
            "acme_summarize",
            "Acme Summarize",
            "Summarizes",
            Some(json!({"model": "acme-small"})),
            Some(&json!(INHERITABLE_CORE_BLOCKS[0])),
        )
        .unwrap();
    let entry = registry.auxiliary_task("acme_summarize").unwrap();
    assert_eq!(entry.display_name, "Acme Summarize");
    assert_eq!(entry.description, "Summarizes");
    assert_eq!(
        entry.inherit_from.as_deref(),
        Some(INHERITABLE_CORE_BLOCKS[0])
    );
    assert_eq!(entry.defaults, json!({"model": "acme-small"}));
    assert_eq!(entry.plugin_key, "acme");

    registry
        .register_auxiliary_task(&acme, "acme_plain", "Plain", "Desc", None, None)
        .unwrap();
    let defaulted = registry
        .auxiliary_task("acme_plain")
        .unwrap()
        .defaults
        .clone();
    assert_eq!(
        defaulted,
        json!({
            "provider": "auto",
            "model": "",
            "base_url": "",
            "api_key": "",
            "timeout": 60,
            "extra_body": {},
        })
    );

    for (key, bad_inherit) in [
        ("acme_bad_str", json!("missing")),
        ("acme_bad_num", json!(123)),
    ] {
        registry
            .register_auxiliary_task(&acme, key, "Bad", "Desc", None, Some(&bad_inherit))
            .unwrap();
    }
    let warnings = registry.warnings().join("\n");
    assert!(warnings.contains("ignoring inherit_from='missing'"));
    assert!(warnings.contains("ignoring inherit_from=123"));

    let mut beta = contributor("home-a", "beta");
    beta.plugin_id = "beta".to_owned();
    let duplicate = registry
        .register_auxiliary_task(&beta, "acme_plain", "Plain", "Desc", None, None)
        .unwrap_err();
    assert!(duplicate
        .to_string()
        .contains("already registered by plugin 'acme'"));

    // The owning plugin may replace its own entry.
    registry
        .register_auxiliary_task(
            &acme,
            "acme_plain",
            "Plain v2",
            "Desc",
            Some(json!({"timeout": 10})),
            None,
        )
        .unwrap();
    assert_eq!(
        registry.auxiliary_task("acme_plain").unwrap().display_name,
        "Plain v2"
    );
    assert!(registry
        .register_auxiliary_task(&acme, "acme_bad_defaults", "X", "Y", Some(json!([])), None)
        .is_err());
}

#[test]
fn locale_directory_registers_valid_files_and_warns_on_broken_ones() {
    let temp = TempDir::new("locales");
    let locales = temp.path.join("locales");
    fs::create_dir_all(&locales).unwrap();
    fs::write(
        locales.join("pl.yaml"),
        "greeting: Cześć\nnested:\n  a: A\n",
    )
    .unwrap();
    fs::write(locales.join("pt-br.tui.yml"), "greeting: Olá\n").unwrap();
    fs::write(locales.join("de.desktop.yaml"), "greeting: Hallo\n").unwrap();
    fs::write(locales.join("xx.bogus.yaml"), "greeting: Nope\n").unwrap();
    fs::write(locales.join("README.yaml"), "not: a locale\n").unwrap();
    fs::write(locales.join("PL.yaml"), "greeting: Upper\n").unwrap();
    fs::write(locales.join("pl.tar.yaml"), "greeting: Unknown surface\n").unwrap();
    fs::write(locales.join("es.yaml"), "- not\n- a mapping\n").unwrap();

    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    let metadata = BTreeMap::from([
        (
            "pl".to_owned(),
            LocaleMetadata {
                endonym: Some("Polski".to_owned()),
                rtl: false,
            },
        ),
        (
            "pt-br".to_owned(),
            LocaleMetadata {
                endonym: Some("Português (Brasil)".to_owned()),
                rtl: true,
            },
        ),
    ]);
    let registered = registry
        .register_locale_dir_with_metadata(&acme, &locales, &metadata)
        .unwrap();
    assert_eq!(registered, vec!["de.desktop", "pl.core", "pt-br.tui"]);
    assert!(registry.resolve_locale("home-a", "PL", "core").is_some());
    assert_eq!(
        registry
            .resolve_locale_messages("home-a", "pl", "core")
            .get("nested.a")
            .map(String::as_str),
        Some("A")
    );
    assert_eq!(
        registry
            .resolve_locale_metadata("home-a", "pl", "core")
            .unwrap()
            .endonym
            .as_deref(),
        Some("Polski")
    );
    assert!(
        registry
            .resolve_locale_metadata("home-a", "pt-br", "tui")
            .unwrap()
            .rtl
    );
    assert!(registry.resolve_locale("home-a", "fr", "core").is_none());

    let warnings = registry.drain_warnings();
    assert_eq!(warnings.len(), 3, "warnings: {warnings:?}");
    assert!(warnings
        .iter()
        .any(|warning| warning.contains("unknown surface 'bogus'")));
    assert!(warnings
        .iter()
        .any(|warning| warning.contains("unknown surface 'tar'")));
    assert!(warnings
        .iter()
        .any(|warning| warning.contains("top level must be a mapping, got list")));

    // Invalid ids and surfaces are rejected before registration.
    assert!(registry
        .register_locale(
            &acme,
            "not-a-language",
            "core",
            BTreeMap::from([("k".to_owned(), "v".to_owned())])
        )
        .unwrap_err()
        .to_string()
        .contains("locale with invalid language id 'not-a-language'"));
    assert!(registry
        .register_locale(
            &acme,
            "pl",
            "web",
            BTreeMap::from([("k".to_owned(), "v".to_owned())])
        )
        .unwrap_err()
        .to_string()
        .contains("locale 'pl' for unknown surface 'web' (one of core, tui, desktop)"));

    // Empty directory registers nothing.
    let missing = temp.path.join("missing");
    assert!(registry
        .register_locale_dir(&acme, &missing)
        .unwrap()
        .is_empty());
}

#[test]
fn provider_registrars_enforce_builtin_tiers_and_settings() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let plain = contributor("home-a", "acme");
    let mut bundled = contributor("home-a", "bundled");
    bundled.bundled = true;
    let mut verified = contributor("home-a", "verified");
    verified.catalog_tier = Some("verified".to_owned());
    let mut community = contributor("home-a", "community");
    community.catalog_tier = Some("community".to_owned());

    let object = PluginObject::typed("acme-login", json!({}));
    assert_eq!(
        registry
            .register_provider(&plain, ProviderKind::LoginBackend, object.clone(), false)
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("password-manager login backends are accepted only"));
    assert_eq!(
        registry
            .register_provider(
                &community,
                ProviderKind::LoginBackend,
                object.clone(),
                false
            )
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("catalog entry is tier community"));
    assert_eq!(
        registry
            .register_provider(&verified, ProviderKind::LoginBackend, object.clone(), false)
            .unwrap()
            .as_deref(),
        Some("acme-login")
    );
    assert_eq!(
        registry
            .register_provider(&bundled, ProviderKind::BrowserPageBackend, object, false)
            .unwrap()
            .as_deref(),
        Some("acme-login")
    );

    // Built-in terminal backends (including managed_modal) are reserved.
    for name in ["local", "managed_modal"] {
        assert_eq!(
            registry
                .register_provider(
                    &plain,
                    ProviderKind::TerminalEnvironmentProvider,
                    PluginObject::typed(name, json!({})),
                    false,
                )
                .unwrap(),
            None
        );
        assert!(registry
            .warnings()
            .last()
            .unwrap()
            .contains("is reserved for the built-in"));
    }
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::TerminalEnvironmentProvider,
                PluginObject::typed(" ACME-Sandbox ", json!({})),
                false,
            )
            .unwrap()
            .as_deref(),
        Some("acme-sandbox")
    );

    // Secret source name, duplicate, and scheme checks.
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::SecretSource,
                PluginObject::typed("Bad", json!({})),
                false,
            )
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("Ignoring secret source with invalid name 'Bad'"));
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::SecretSource,
                PluginObject::typed("vault", json!({"scheme": "vault"})),
                false,
            )
            .unwrap()
            .as_deref(),
        Some("vault")
    );
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::SecretSource,
                PluginObject::typed("vault", json!({"scheme": "vault"})),
                false,
            )
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("already registered"));
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::SecretSource,
                PluginObject::typed("other", json!({"scheme": "vault"})),
                false,
            )
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("scheme 'vault://' is already owned by source 'vault'"));

    // Built-in TTS/STT names always win; configured command providers defer.
    for kind in [
        ProviderKind::TtsProvider,
        ProviderKind::TranscriptionProvider,
    ] {
        assert_eq!(
            registry
                .register_provider(
                    &plain,
                    kind,
                    PluginObject::typed("openai", json!({})),
                    false
                )
                .unwrap(),
            None
        );
        assert!(registry
            .warnings()
            .last()
            .unwrap()
            .contains("shadows a built-in name"));
        assert_eq!(
            registry
                .register_provider(
                    &plain,
                    kind,
                    PluginObject::typed("acme-voice", json!({})),
                    true
                )
                .unwrap(),
            None
        );
        assert!(registry.warnings().last().unwrap().contains("deferred: a "));
        assert_eq!(
            registry
                .register_provider(
                    &plain,
                    kind,
                    PluginObject::typed("acme-voice", json!({})),
                    false
                )
                .unwrap()
                .as_deref(),
            Some("acme-voice")
        );
    }

    // Wrong type and missing names warn; other kinds return normalized names.
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::ImageGenProvider,
                PluginObject::wrong_type(json!({})),
                false
            )
            .unwrap(),
        None
    );
    assert!(registry
        .warnings()
        .last()
        .unwrap()
        .contains("does not inherit from ImageGenProvider"));
    assert_eq!(
        registry
            .register_provider(
                &plain,
                ProviderKind::WebSearchProvider,
                PluginObject::typed(" acme-search ", json!({})),
                false
            )
            .unwrap()
            .as_deref(),
        Some("acme-search")
    );
    assert!(registry
        .register_provider_for_method(
            &plain,
            "register_missing",
            PluginObject::typed("x", json!({})),
            false
        )
        .is_err());

    // Unload removes the plugin's provider and reveals any displaced registration.
    let beta = {
        let mut beta = contributor("home-a", "beta");
        beta.plugin_id = "beta".to_owned();
        beta
    };
    registry
        .register_provider(
            &beta,
            ProviderKind::WebSearchProvider,
            PluginObject::typed("acme-search", json!({"v": 2})),
            false,
        )
        .unwrap();
    registry.unload(&beta);
    assert_eq!(
        registry
            .resolve_provider(ProviderKind::WebSearchProvider, "home-a", "acme-search")
            .unwrap()
            .plugin_id,
        "acme"
    );
}

#[test]
fn redaction_events_and_subscriptions_are_policy_checked() {
    let mut registry = PluginContributionRegistry::new("home-a");
    let acme = contributor("home-a", "acme");
    let accepted = registry.register_redaction_patterns(
        &acme,
        &[
            "sk-[A-Za-z0-9]{8,}".to_owned(),
            "ab(?:x|y)".to_owned(),
            "sk-[A-Za-z0-9]{8,}".to_owned(),
            "  ".to_owned(),
            "ab|cd".to_owned(),
            "sk-(a+)+".to_owned(),
            "a[0-9]+".to_owned(),
        ],
    );
    assert_eq!(accepted, 2);
    assert_eq!(
        registry.redaction_patterns(),
        vec!["sk-[A-Za-z0-9]{8,}", "ab(?:x|y)"]
    );
    let warnings = registry.drain_warnings().join("\n");
    assert!(warnings.contains("skipping empty/non-string redaction pattern"));
    assert!(warnings.contains("top-level alternation"));
    assert!(warnings.contains("nested unbounded quantifiers"));
    assert!(warnings.contains("at least 2 literal characters"));

    assert!(registry
        .emit(&acme, "", None)
        .unwrap_err()
        .to_string()
        .contains("requires a non-empty event name"));
    assert!(registry
        .emit(&acme, "hermes:other", None)
        .unwrap_err()
        .to_string()
        .contains("may not emit 'hermes:other'"));
    assert!(registry
        .emit(&acme, "changed", Some(json!(["not", "a", "dict"])))
        .unwrap_err()
        .to_string()
        .contains("emit() payload must be a dict or None"));
    assert!(registry
        .subscribe(&acme, "", Some("cb"))
        .unwrap_err()
        .to_string()
        .contains("requires a non-empty event name"));
    assert!(registry
        .subscribe(&acme, "acme:changed", None)
        .unwrap_err()
        .to_string()
        .contains("must be callable"));
    registry
        .subscribe(&acme, "acme:changed", Some("callback"))
        .unwrap();
    assert_eq!(
        registry
            .emit(&acme, "changed", Some(json!({"k": 1})))
            .unwrap(),
        1
    );
    assert_eq!(registry.emit(&acme, "changed", None).unwrap(), 1);
    assert_eq!(
        registry.emit(&acme, "other", None).unwrap(),
        0,
        "emit forces the plugin namespace"
    );
    registry.unload(&acme);
    assert!(registry.subscriptions("acme:changed").is_empty());
}

#[test]
fn locale_provides_metadata_and_env_mapping_entries_parse() {
    let yaml = manifest_yaml(
        r#"
provides_locales:
  - pl
  - id: " pt-br "
    endonym: "  Português (Brasil)  "
    rtl: 1
  - id: INVALID!
  - pl
  - id: de
    endonym: "   "
    rtl: false
  - id: ar
    rtl: "yes"
optional_env:
  - name: ACME_CLIENT_ID
    description: "OAuth client id"
    prompt: "Client id"
    password: false
  - ACME_OTHER
requires_env:
  - name: ACME_SIGN_IN_TOKEN
    description: "Sign-in token"
"#,
    );
    let manifest = plugins::parse_manifest(&yaml).unwrap();
    assert_eq!(manifest.provides_locales, vec!["pl", "pt-br", "de", "ar"]);
    assert_eq!(
        manifest.locale_metadata.get("pt-br"),
        Some(&LocaleMetadata {
            endonym: Some("Português (Brasil)".to_owned()),
            rtl: true,
        })
    );
    assert_eq!(
        manifest.locale_metadata.get("de"),
        Some(&LocaleMetadata {
            endonym: None,
            rtl: false,
        })
    );
    assert_eq!(
        manifest.locale_metadata.get("ar"),
        Some(&LocaleMetadata {
            endonym: None,
            rtl: true,
        })
    );
    assert!(!manifest.locale_metadata.contains_key("pl"));
    assert_eq!(manifest.optional_env, vec!["ACME_CLIENT_ID", "ACME_OTHER"]);
    assert_eq!(manifest.requires_env, vec!["ACME_SIGN_IN_TOKEN"]);

    // Scalar provides_locales is wrapped as a one-item list.
    let scalar = plugins::parse_manifest(&manifest_yaml("provides_locales: pl")).unwrap();
    assert_eq!(scalar.provides_locales, vec!["pl"]);
    let mapping = plugins::parse_manifest(&manifest_yaml(
        "provides_locales:\n  id: ja\n  endonym: 日本語\n",
    ))
    .unwrap();
    assert_eq!(mapping.provides_locales, vec!["ja"]);
    assert_eq!(
        mapping
            .locale_metadata
            .get("ja")
            .unwrap()
            .endonym
            .as_deref(),
        Some("日本語")
    );
    let null = plugins::parse_manifest(&manifest_yaml("provides_locales: null")).unwrap();
    assert!(null.provides_locales.is_empty());

    // Inline secret fields on env metadata mappings are still refused.
    let inline_default =
        manifest_yaml("optional_env:\n  - name: ACME_OTHER\n    default: \"secret\"\n");
    assert_eq!(
        plugins::parse_manifest(&inline_default).unwrap_err().code,
        plugins::PluginErrorCode::InlineSecret
    );
    let inline_value =
        manifest_yaml("requires_env:\n  - name: ACME_OTHER\n    value: \"secret\"\n");
    assert_eq!(
        plugins::parse_manifest(&inline_value).unwrap_err().code,
        plugins::PluginErrorCode::InlineSecret
    );
    let missing_name = manifest_yaml("optional_env:\n  - description: nope\n");
    assert_eq!(
        plugins::parse_manifest(&missing_name).unwrap_err().code,
        plugins::PluginErrorCode::InvalidValue
    );
    let bad_password =
        manifest_yaml("optional_env:\n  - name: ACME_OTHER\n    password: \"yes\"\n");
    assert!(plugins::parse_manifest(&bad_password).is_err());
    let bad_env_name = manifest_yaml("optional_env: [\"lowercase\"]");
    assert_eq!(
        plugins::parse_manifest(&bad_env_name).unwrap_err().code,
        plugins::PluginErrorCode::InvalidValue
    );
}

fn oauth_manifest(extra: &str) -> String {
    manifest_yaml(&format!(
        r#"
requires_env: [ACME_CLIENT_ID]
{extra}
oauth:
  - id: acme
    authorize_url: https://idp.acme.example/authorize
    token_url: https://idp.acme.example/token
    scopes: [read, write]
    client_id_env: ACME_CLIENT_ID
    hosts: [api.acme.example]
"#
    ))
}

#[test]
fn oauth_manifest_helpers_match_admission_and_notice_contracts() {
    let manifest = plugins::parse_manifest(&oauth_manifest("")).unwrap();
    assert!(manifest.oauth_problems.is_empty());
    assert_eq!(manifest.oauth.len(), 1);
    let client = &manifest.oauth[0];
    assert_eq!(client.id, "acme");
    assert_eq!(client.idp_hosts(), "idp.acme.example");
    assert_eq!(client.fingerprint(), client.fingerprint());

    let changed = plugins::parse_manifest(&oauth_manifest("")).unwrap().oauth[0].clone();
    assert_eq!(changed.fingerprint(), client.fingerprint());
    let different = plugins::parse_manifest(&oauth_manifest("")).unwrap();
    assert_eq!(different.oauth[0].scopes, vec!["read", "write"]);
    assert!(manifest
        .oauth_notice()
        .contains("Signs in to acme at idp.acme.example"));
    assert!(manifest
        .oauth_notice()
        .contains("hermes auth add demo-plugin:acme"));
    assert!(manifest
        .oauth_surface()
        .contains("acme (idp.acme.example -> api.acme.example; read write)"));

    let temp = TempDir::new("oauth");
    let plugin_dir = temp.path.join("demo-plugin");
    fs::create_dir_all(&plugin_dir).unwrap();
    assert!(manifest.oauth_admission_problems(&plugin_dir).is_empty());

    // Missing env declaration for a client variable is a problem.
    let undeclared_yaml = manifest_yaml(
        r#"
requires_env: []
oauth:
  - id: acme
    authorize_url: https://idp.acme.example/authorize
    token_url: https://idp.acme.example/token
    scopes: [read]
    client_id_env: ACME_CLIENT_ID
    hosts: [api.acme.example]
"#,
    );
    let undeclared = plugins::parse_manifest(&undeclared_yaml).unwrap();
    assert!(undeclared
        .oauth_admission_problems(&plugin_dir)
        .iter()
        .any(|problem| problem
            .contains("ACME_CLIENT_ID must be declared under requires_env or optional_env")));

    // Core sign-in provider ids are rejected and a plugin named custom cannot declare oauth.
    let core_id =
        plugins::parse_manifest(&oauth_manifest("").replace("id: acme", "id: openai-codex"))
            .unwrap();
    assert!(core_id
        .oauth_admission_problems(&plugin_dir)
        .iter()
        .any(|problem| problem.contains("is a Hermes sign-in provider")));
    let custom_dir = temp.path.join("custom");
    fs::create_dir_all(&custom_dir).unwrap();
    assert!(manifest
        .oauth_admission_problems(&custom_dir)
        .iter()
        .any(|problem| problem.contains("plugin named 'custom' cannot declare oauth")));

    // Malformed oauth blocks are recorded rather than rejecting the manifest as a whole, and
    // declared_oauth_clients combines the problems with "; ".
    let malformed_yaml = manifest_yaml(
        r#"
oauth:
  - id: acme
    authorize_url: https://idp.acme.example/authorize
    scopes: [read]
    client_id_env: ACME_CLIENT_ID
    hosts: [api.acme.example]
"#,
    );
    let malformed = plugins::parse_manifest(&malformed_yaml).unwrap();
    assert!(!malformed.oauth_problems.is_empty());
    assert!(malformed.oauth.is_empty());
    let error = malformed.declared_oauth_clients(&plugin_dir).unwrap_err();
    assert_eq!(
        error.detail,
        format!(
            "Plugin 'demo-plugin' has an invalid oauth: block in plugin.yaml: {}",
            malformed.oauth_problems.join("; ")
        )
    );
    assert!(malformed
        .oauth_admission_problems(&plugin_dir)
        .iter()
        .any(|problem| problem.contains("token_url")));
}

#[test]
fn oauth_admission_warnings_flag_tld_and_token_url_mentions() {
    let temp = TempDir::new("oauth-warn");
    let plugin_dir = temp.path.join("demo-plugin");
    fs::create_dir_all(&plugin_dir).unwrap();
    let manifest = plugins::parse_manifest(&oauth_manifest("")).unwrap();
    assert!(manifest.oauth_admission_warnings(&plugin_dir).is_empty());

    fs::write(
        plugin_dir.join("client.py"),
        "TOKEN_ENDPOINT = \"https://idp.acme.example/token\"\n",
    )
    .unwrap();
    let warnings = manifest.oauth_admission_warnings(&plugin_dir);
    assert!(warnings
        .iter()
        .any(|warning| warning
            .contains("client.py names the token URL https://idp.acme.example/token")));

    // A host that shares no parent domain with the IdP warns; matching parent domains do not.
    let unrelated = plugins::parse_manifest(
        &oauth_manifest("").replace("hosts: [api.acme.example]", "hosts: [api.other.example]"),
    )
    .unwrap();
    assert!(unrelated
        .oauth_admission_warnings(&temp.path)
        .iter()
        .any(|warning| warning.contains("host api.other.example shares no domain")));
    let parent = plugins::parse_manifest(&oauth_manifest("").replace(
        "hosts: [api.acme.example]",
        "hosts: [api.acme.example.evil.test]",
    ))
    .unwrap();
    assert!(parent
        .oauth_admission_warnings(&temp.path)
        .iter()
        .any(|warning| warning.contains("shares no domain")));
    let same_parent = plugins::parse_manifest(
        &oauth_manifest("").replace("idp.acme.example/authorize", "idp.example.com/authorize"),
    )
    .unwrap();
    assert!(!same_parent
        .oauth_admission_warnings(&temp.path)
        .iter()
        .any(|warning| warning.contains("api.acme.example shares no domain")));
}
