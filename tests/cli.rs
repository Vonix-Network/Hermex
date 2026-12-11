use hermes_agent_rs::cli;
use hermes_agent_rs::config;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider;
use std::ffi::OsString;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_home(label: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("hermes-rs-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    }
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
    let _env_guard = ENV_LOCK.lock().unwrap();
    let root = temp_home("chat");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    alpha.ensure().unwrap();
    assert!(
        alpha.home.is_dir(),
        "alpha home was not created: {}",
        alpha.home.display()
    );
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
        "--control-socket",
        "/tmp/hermes-test-gateway.sock",
        "--readiness",
        "/tmp/hermes-test-readiness.json",
        "--issue-ticket",
    ])
    .unwrap();
    assert!(matches!(parsed.command, Some(cli::Command::Gateway(args)) if args.issue_ticket));
}

#[test]
fn gateway_issue_ticket_rejects_unprotected_cli_handoff_without_exposing_a_token() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    let root = temp_home("ticket-output");
    std::env::set_var("HERMES_HOME", &root);
    let cli = cli::parse([
        "hermes",
        "gateway",
        "--bind",
        "127.0.0.1:8765",
        "--control-socket",
        "/tmp/hermes-ticket-output.sock",
        "--readiness",
        "/tmp/hermes-ticket-output.json",
        "--issue-ticket",
    ])
    .unwrap();
    let error = cli::execute(cli).unwrap_err().to_string();
    std::env::remove_var("HERMES_HOME");
    assert!(error.contains("no protected credential handoff"));
    assert!(!error.contains("eyJ"));
}

#[cfg(unix)]
#[test]
fn profile_marker_and_random_temp_paths_do_not_follow_symlinks() {
    let _env_guard = ENV_LOCK.lock().unwrap();
    use std::os::unix::fs::symlink;

    let root = temp_home("profile-file-safety");
    let alpha = ProfileHome::resolve_from(Some("alpha"), Some(root.clone().into_os_string()), None)
        .unwrap();
    alpha.ensure().unwrap();

    let outside = root.with_file_name(format!(
        "{}-outside",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::write(&outside, "outside").unwrap();
    symlink(&outside, root.join("active_profile")).unwrap();
    std::env::set_var("HERMES_HOME", &root);
    let rejected = cli::execute(cli::parse(["hermes", "profile", "use", "alpha"]).unwrap());
    assert!(rejected.is_err());
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    fs::remove_file(root.join("active_profile")).unwrap();

    let predictable = root.join(format!(".active_profile.tmp-{}", std::process::id()));
    symlink(&outside, &predictable).unwrap();
    let output = cli::execute(cli::parse(["hermes", "profile", "use", "alpha"]).unwrap()).unwrap();
    std::env::remove_var("HERMES_HOME");
    assert_eq!(output, "active profile: alpha\n");
    assert_eq!(fs::read_to_string(&outside).unwrap(), "outside");
    assert!(predictable.is_symlink());
    assert_eq!(
        fs::read_to_string(root.join("active_profile")).unwrap(),
        "alpha"
    );

    let outside_profile = root.with_file_name(format!(
        "{}-outside-profile",
        root.file_name().unwrap().to_string_lossy()
    ));
    fs::create_dir_all(&outside_profile).unwrap();
    let beta_target = root.join("profiles/beta");
    symlink(&outside_profile, &beta_target).unwrap();
    let rejected_target = cli::execute(cli::parse(["hermes", "profile", "use", "beta"]).unwrap());
    std::env::remove_var("HERMES_HOME");
    assert!(rejected_target.is_err());
    assert!(outside_profile.is_dir());
}

#[cfg(unix)]
#[test]
fn profile_root_validation_rejects_a_symlinked_configured_root() {
    use std::os::unix::fs::symlink;

    let base = temp_home("profile-root-validation");
    let real = base.join("real");
    let alias = base.join("alias");
    fs::create_dir_all(&real).unwrap();
    symlink(&real, &alias).unwrap();
    let selected =
        ProfileHome::resolve_from(Some("alpha"), Some(alias.into_os_string()), None).unwrap();
    assert!(selected.ensure().is_err());
}
