use hermes_agent_rs::cli;
use hermes_agent_rs::config;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;

fn temp_home(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("hermes-rs-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    path
}

#[test]
fn config_round_trip_and_profile_isolation() {
    let root = temp_home("config");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    let beta =
        ProfileHome::resolve_from(Some("beta"), Some(root.clone().into_os_string()), None).unwrap();
    alpha.ensure().unwrap();
    beta.ensure().unwrap();
    config::set(&alpha, "model.provider", "mock").unwrap();
    config::set(&alpha, "model.default", "alpha-model").unwrap();
    assert_eq!(
        config::get(&config::load(&alpha, false).unwrap(), "model.provider")
            .unwrap()
            .as_str(),
        Some("mock")
    );
    assert!(config::get(&config::load(&beta, false).unwrap(), "model.provider").is_none());
    assert!(config::unset(&alpha, "model.default").unwrap());
    assert!(config::get(&config::load(&alpha, false).unwrap(), "model.default").is_none());
}

#[test]
fn unsupported_provider_fails_closed() {
    let value: serde_yaml::Value =
        serde_yaml::from_str("model:\n  provider: openai\n  default: gpt\n").unwrap();
    let error = provider::route(&value, None, None).unwrap_err().to_string();
    assert!(error.contains("unsupported provider"));
    let error = provider::route_with_base_url(
        &serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        Some("custom"),
        Some("local"),
        Some("http://example.invalid:8080/v1"),
    )
    .unwrap_err()
    .to_string();
    assert!(error.contains("loopback"));
}

#[test]
fn local_chat_persists_in_the_selected_profile() {
    let root = temp_home("chat");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    alpha.ensure().unwrap();
    config::set(&alpha, "model.provider", "mock").unwrap();
    std::env::set_var("HERMES_HOME", &root);
    let args = vec![
        OsString::from("hermes"),
        OsString::from("-p"),
        OsString::from("alpha"),
        OsString::from("chat"),
        OsString::from("-q"),
        OsString::from("hello"),
        OsString::from("--provider"),
        OsString::from("mock"),
        OsString::from("-Q"),
    ];
    let output = cli::execute(cli::parse(args).unwrap()).unwrap();
    assert_eq!(output, "mock: hello\n");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    assert!(alpha.state_path().is_file());
    assert!(!root.join("profiles/beta/state.db").exists());
    std::env::remove_var("HERMES_HOME");
}

#[test]
fn gateway_cli_requires_explicit_bind_and_supports_ticket_issue_flag() {
    assert!(cli::parse(["hermes", "gateway"]).is_err());
    let parsed = cli::parse([
        "hermes",
        "gateway",
        "--bind",
        "127.0.0.1:8765",
        "--issue-ticket",
    ])
    .unwrap();
    assert!(matches!(parsed.command, Some(cli::Command::Gateway(args)) if args.issue_ticket));
}
