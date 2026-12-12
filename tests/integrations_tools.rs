//! Production-dispatch tests for the external-host integration lane:
//! browser tools, connector/catalog tools, and Discord tools.
//!
//! Every call goes through `ToolRuntime::dispatch` on a temp profile home.
//! The lane owns no browser/CDP transport, connector portal, catalog card,
//! vault backend, or Discord REST client, so the witnesses prove three
//! things: the oracle schema/argument gates reject bad calls, the valid call
//! fails closed with an explicit result, and nothing reads or writes an
//! external credential or effect.

use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    CatalogueClass, DispatchOutcome, DispatchRequest, DispatchStatus, ToolRuntime,
    EXTERNAL_HOST_CONTRACT_TOOLS,
};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "rume-integrations-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn runtime(home: ProfileHome) -> ToolRuntime {
    ToolRuntime::production_for_home(home)
}

fn call(rt: &ToolRuntime, tool: &str, args: Value) -> (DispatchStatus, Value, DispatchOutcome) {
    let outcome = rt.dispatch(DispatchRequest::new(tool, &args.to_string()));
    let parsed: Value = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, parsed, outcome)
}

fn text(out: &Value, outcome: &DispatchOutcome) -> String {
    out["error"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| outcome.content.clone())
}

#[test]
fn external_host_tools_are_classified_and_registered() {
    let rt = ToolRuntime::production();
    for name in EXTERNAL_HOST_CONTRACT_TOOLS {
        let tool = hermes_agent_rs::tools::oracle_tool(name).expect("oracle row");
        assert_eq!(
            tool.class,
            CatalogueClass::ContractCompleteHostUnavailable,
            "{name} class"
        );
        assert!(rt.registry().get(name).is_some(), "{name} registered");
    }
}

#[test]
fn browser_exec_validates_then_fails_closed() {
    let rt = runtime(temp_home("exec"));
    let (status, out, outcome) = call(&rt, "browser_exec", json!({}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("missing_argument")
    );

    let (status, out, outcome) = call(&rt, "browser_exec", json!({"code": "   "}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(text(&out, &outcome).contains("No code provided"));

    let (status, out, outcome) = call(
        &rt,
        "browser_exec",
        json!({"code": "print(1)", "session": "-bad name"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(text(&out, &outcome).contains("Invalid session name"));

    let (status, out, outcome) = call(
        &rt,
        "browser_exec",
        json!({"code": "print(1)", "session": "r7k2", "timeout_s": 5}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("unsupported_host")
    );
    assert!(text(&out, &outcome).contains("not executed"));
}

#[test]
fn browser_cdp_validates_method_then_fails_closed() {
    let rt = runtime(temp_home("cdp"));
    let (status, out, outcome) = call(&rt, "browser_cdp", json!({"method": ""}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(text(&out, &outcome).contains("'method' is required"));

    let (status, out, _) = call(
        &rt,
        "browser_cdp",
        json!({"method": "Runtime.evaluate", "params": "not-an-object"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(out["code"], "argument_type");

    let (status, out, outcome) = call(
        &rt,
        "browser_cdp",
        json!({"method": "Target.getTargets", "params": {}, "timeout": 30}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("unsupported_host")
    );
    assert!(text(&out, &outcome).contains("CDP"));
}

#[test]
fn browser_dialog_returns_the_oracle_no_supervisor_result() {
    let rt = runtime(temp_home("dialog"));
    let (status, out, _) = call(&rt, "browser_dialog", json!({"action": "explode"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");

    let (status, out, _) = call(&rt, "browser_dialog", json!({"action": "accept"}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["success"], false);
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("No CDP supervisor is attached"));
}

#[test]
fn browser_vault_validates_and_refuses_without_touching_the_vault() {
    let rt = runtime(temp_home("vault"));
    let (status, out, _) = call(&rt, "browser_vault", json!({"action": "steal"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");

    let (status, out, _) = call(
        &rt,
        "browser_vault",
        json!({"action": "fill", "target": "window"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(out["code"], "argument_range");

    let (status, out, _) = call(&rt, "browser_vault", json!({"action": "unlock"}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["success"], false);
    assert!(out["error"].as_str().unwrap().contains("unlockable"));

    let (status, out, outcome) = call(&rt, "browser_vault", json!({"action": "list"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("unsupported_host")
    );
    assert!(
        text(&out, &outcome).contains("No vault was read")
            || text(&out, &outcome).contains("no vault")
    );
}

#[test]
fn manage_catalog_validates_then_returns_the_desktop_refusal() {
    let rt = runtime(temp_home("catalog"));
    let (status, out, outcome) = call(&rt, "manage_catalog", json!({"action": "search"}));
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(text(&out, &outcome).contains("available only in the Hermes desktop app"));

    let (status, out, _) = call(&rt, "manage_catalog", json!({"action": "install"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("install needs 'items'"));

    let (status, out, _) = call(
        &rt,
        "manage_catalog",
        json!({"action": "install", "items": [{"kind": "plugin", "id": "x", "version": "1"}]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("unknown argument in items[0]: version"));

    let (status, out, _) = call(
        &rt,
        "manage_catalog",
        json!({"action": "install", "items": [{"kind": "plugin", "id": "x"}]}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("available only in the Hermes desktop app"));

    let (status, out, _) = call(
        &rt,
        "manage_catalog",
        json!({"action": "search", "version": "1"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(out["code"], "unknown_argument");
}

#[test]
fn manage_connections_status_reads_profile_mcp_config_read_only() {
    let home = temp_home("conn-status");
    std::fs::write(
        home.config_path(),
        "mcp_servers:\n  alpha:\n    url: https://example.com/mcp\n  beta:\n    command: node\n    enabled: false\n",
    )
    .unwrap();
    let rt = runtime(home);

    let (status, out, _) = call(&rt, "manage_connections", json!({}));
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    assert_eq!(out["hosted_available"], false);
    let rows = out["mcp_servers"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{out}");
    let alpha = rows.iter().find(|row| row["name"] == "alpha").unwrap();
    assert_eq!(alpha["state"], "not_connected");
    assert_eq!(alpha["transport"], "http");
    assert_eq!(alpha["tool_count"], 0);
    let beta = rows.iter().find(|row| row["name"] == "beta").unwrap();
    assert_eq!(beta["state"], "disabled");
    assert_eq!(beta["next_action"], "enable");

    let (status, out, outcome) = call(
        &rt,
        "manage_connections",
        json!({"action": "status", "kind": "hosted"}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(text(&out, &outcome).contains("Hosted connectors are not available"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "status", "kind": "mcp", "state": "disabled"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let rows = out["mcp_servers"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{out}");
    assert_eq!(rows[0]["name"], "beta");

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "status", "kind": "mcp", "query": "alp"}),
    );
    assert_eq!(status, DispatchStatus::Ok, "{out}");
    let rows = out["mcp_servers"].as_array().unwrap();
    assert_eq!(rows.len(), 1, "{out}");
    assert_eq!(rows[0]["name"], "alpha");
}

#[test]
fn manage_connections_validates_targets_and_refuses_effects() {
    let rt = runtime(temp_home("conn-effects"));

    let (status, out, outcome) = call(
        &rt,
        "manage_connections",
        json!({"action": "connect", "connectors": ["gmail"]}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(text(&out, &outcome).contains("Connectors are not available"));

    let (status, out, outcome) = call(
        &rt,
        "manage_connections",
        json!({"action": "install", "connectors": [{"name": "linear", "mcp": true, "url": "https://example.com/mcp"}]}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(text(&out, &outcome).contains("Cannot run MCP 'install'"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "install", "connectors": [{
            "name": "linear", "mcp": true, "url": "https://example.com/mcp",
            "headers": {"Authorization": "literal-token"}
        }]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Refused raw credential in header"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "status", "connectors": [{"name": "gmail", "bogus": 1}]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("unknown target field(s) bogus"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "connect", "connectors": [{"name": "gmail", "url": "https://example.com"}]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("require \"mcp\": true"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "enable", "connectors": ["gmail"]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"].as_str().unwrap().contains("is an MCP action"));

    let (status, out, _) = call(
        &rt,
        "manage_connections",
        json!({"action": "enable", "connectors": [{"name": "missing", "mcp": true}]}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("unknown MCP server(s) for enable"));
}

#[test]
fn discord_validates_snowflakes_and_fails_closed() {
    let rt = runtime(temp_home("discord"));

    let (status, out, _) = call(&rt, "discord", json!({"action": "fetch_messages"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Missing required parameters for 'fetch_messages': channel_id"));

    let (status, out, _) = call(
        &rt,
        "discord",
        json!({"action": "fetch_messages", "channel_id": "abc"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Invalid Discord channel_id"));

    let (status, out, outcome) = call(
        &rt,
        "discord",
        json!({"action": "fetch_messages", "channel_id": "123"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("unsupported_host")
    );
    assert!(text(&out, &outcome).contains("no request was sent"));

    let (status, out, _) = call(&rt, "discord_admin", json!({"action": "fetch_messages"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    // The static admin schema does not advertise a core action, so dispatch
    // rejects it before the handler's unknown-action branch.
    assert_eq!(out["code"], "argument_range");

    let (status, out, _) = call(
        &rt,
        "discord_admin",
        json!({"action": "add_role", "guild_id": "1", "user_id": "2", "role_id": "abc"}),
    );
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("Invalid Discord role_id"));
}

#[test]
fn discord_respects_the_server_actions_allowlist() {
    let home = temp_home("discord-allowlist");
    std::fs::write(
        home.config_path(),
        "discord:\n  server_actions: [list_guilds]\n",
    )
    .unwrap();
    let rt = runtime(home);

    let (status, out, outcome) = call(&rt, "discord_admin", json!({"action": "list_guilds"}));
    assert_eq!(status, DispatchStatus::Rejected, "{out}");
    assert_eq!(
        outcome.code.map(|code| code.as_str()),
        Some("unsupported_host")
    );

    let (status, out, _) = call(
        &rt,
        "discord_admin",
        json!({"action": "server_info", "guild_id": "123"}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("disabled by config (discord.server_actions)"));

    let (status, out, _) = call(
        &rt,
        "discord",
        json!({"action": "fetch_messages", "channel_id": "123"}),
    );
    assert_eq!(status, DispatchStatus::Failed, "{out}");
    assert!(out["error"]
        .as_str()
        .unwrap()
        .contains("disabled by config (discord.server_actions)"));
}
