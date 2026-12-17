use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::machines::*;
use serde_json::json;

fn temp_home(tag: &str) -> ProfileHome {
    let root = std::env::temp_dir().join(format!("hermes-machines-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    ProfileHome {
        root: root.clone(),
        home: root,
        name: "default".into(),
    }
}

#[test]
fn ssh_targets_parse_and_validate_ports_and_keys() {
    let target = parse_ssh_target("ssh://dev@example.com:2222", None).unwrap();
    assert_eq!(target.host, "example.com");
    assert_eq!(target.user.as_deref(), Some("dev"));
    assert_eq!(target.port, Some(2222));
    assert!(parse_ssh_target("dev@host:notaport", None).is_err());
    assert!(parse_ssh_target("https://host", None).is_err());
    assert!(parse_ssh_target("ssh://u:p@host", None).is_err());
    assert!(parse_ssh_target("host", Some(0)).is_err());
    assert!(parse_ssh_target("host", Some(70000)).is_err());
    let plain = parse_ssh_target("devbox", None).unwrap();
    assert_eq!(plain.host, "devbox");
    assert_eq!(plain.port, None);
    assert!(validate_key_path("relative/key").is_err());
    assert!(validate_key_path("/definitely/missing/key").is_err());
    assert!(validate_key_path("~").is_err());
}

#[test]
fn registry_round_trips_public_fields_and_reserves_local_names() {
    let home = temp_home("registry");
    let (saved, _) = save_connection(
        &home,
        &json!({"kind":"ssh","label":"Build Box","host":"build.local","user":"dev","port":22,"agentExec":false}),
    )
    .unwrap();
    let id = saved["id"].as_str().unwrap();
    assert_eq!(id, "build-box");
    assert!(saved.get("keyPath").is_none());
    let again = save_connection(&home, &json!({"id":"build-box","kind":"ssh","label":"Build Box","host":"build2.local","user":"dev","agentExec":false})).unwrap().0;
    assert_eq!(again["id"], id);
    assert_eq!(again["host"], "build2.local");
    assert_eq!(
        read_registry(&home)["connections"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let pubreg = public_registry(&read_registry(&home));
    assert!(pubreg.get("connections").is_some());
    assert!(remove_connection(&home, LOCAL_CONNECTION_ID).is_err());
    let (machine, _) = save_connection(
        &home,
        &json!({"kind":"ssh","label":"Agent Vm","host":"vm.local","user":"dev","agentExec":true}),
    )
    .unwrap();
    let machines = list_agent_machines(&home);
    assert_eq!(machines.len(), 1);
    assert_eq!(machines[0].id, machine["id"].as_str().unwrap());
    assert_eq!(machines[0].target(), "dev@vm.local");
    let overrides = ssh_machine_overrides(&machines[0]);
    assert!(overrides.is_object() || overrides.is_null());
    assert!(find_agent_machine(&home, "build-box").is_none());
}

#[test]
fn cli_add_list_allow_deny_remove_json() {
    let home = temp_home("cli");
    let add = run_with_status(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::Add {
                label: "Lab".into(),
                target: "dev@lab.local".into(),
                key: String::new(),
                port: None,
                hermes_path: String::new(),
                remote_profile: String::new(),
                no_agent: false,
                no_test: true,
                json: true,
            }),
        },
    )
    .unwrap();
    assert_eq!(add.1, 0, "{}", add.0);
    let saved: serde_json::Value = serde_json::from_str(&add.0).unwrap();
    assert_eq!(saved["saved"]["id"], "lab");
    let list = run(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::List { json: true }),
        },
    )
    .unwrap();
    let parsed: serde_json::Value = serde_json::from_str(&list).unwrap();
    let ids: Vec<&str> = parsed["machines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["local", "lab"]);
    let allow = run(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::Allow {
                name: "lab".into(),
                json: true,
            }),
        },
    )
    .unwrap();
    assert!(allow.contains("\"agent_exec\": true"), "{allow}");
    assert!(list_agent_machines(&home).iter().any(|m| m.id == "lab"));
    let deny = run(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::Deny {
                name: "lab".into(),
                json: true,
            }),
        },
    )
    .unwrap();
    assert!(deny.contains("\"agent_exec\": false"), "{deny}");
    assert!(!list_agent_machines(&home).iter().any(|m| m.id == "lab"));
    let missing = run_with_status(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::Remove {
                name: "nope".into(),
                json: false,
            }),
        },
    );
    assert!(missing.is_err());
    let removed = run(
        &home,
        MachinesArgs {
            command: Some(MachinesCommand::Remove {
                name: "lab".into(),
                json: false,
            }),
        },
    )
    .unwrap();
    assert!(removed.contains("Removed machine lab"), "{removed}");
}
