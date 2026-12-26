use hermes_agent_rs::cli::families::{FamilyStatus, FAMILIES};
use serde_json::Value;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);
static CLI_LOCK: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    CLI_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

struct TempHome {
    root: PathBuf,
}

impl TempHome {
    fn new(label: &str) -> Self {
        let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermes-cli-families-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self { root }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }

    fn run_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("hermes binary failed to start");
        child
            .stdin
            .as_mut()
            .expect("piped stdin")
            .write_all(input.as_bytes())
            .expect("write stdin");
        child.wait_with_output().expect("hermes binary failed")
    }

    fn run_with_env(&self, args: &[&str], key: &str, value: &str) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .env(key, value)
            .arg("--profile")
            .arg("alpha")
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }
}

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).replace("\r\n", "\n")
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).replace("\r\n", "\n")
}

fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    stdout(output)
}

#[test]
fn every_family_is_wired_or_refused() {
    let _guard = serial();
    let home = TempHome::new("matrix");
    assert_eq!(FAMILIES.len(), 64, "the upstream family tree changed");
    for family in FAMILIES {
        let output = home.run(&[family.command, "--help"]);
        match family.status {
            FamilyStatus::Wired => {
                let text = stdout(&output) + &stderr(&output);
                assert!(
                    output.status.success(),
                    "{} --help failed: {text}",
                    family.command
                );
                assert!(
                    text.contains(&format!("usage: hermex {}", family.command)),
                    "{} --help did not print a usage block: {text}",
                    family.command
                );
            }
            FamilyStatus::Refused { capability, .. } => {
                if hermes_agent_rs::cli::frontdoor::has_command_help(family.command) {
                    assert_eq!(
                        output.status.code(),
                        Some(0),
                        "{} --help did not print captured oracle help: {}",
                        family.command,
                        stderr(&output)
                    );
                    let text = stdout(&output);
                    assert!(
                        text.contains(&format!("usage: hermex {}", family.command)),
                        "{} --help has no oracle usage block: {text}",
                        family.command
                    );
                    continue;
                }
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "{} did not exit 2: {}",
                    family.command,
                    stderr(&output)
                );
                let text = stderr(&output);
                assert!(
                    text.contains(&format!("usage: hermex {}", family.command)),
                    "{} refusal is not argparse-shaped: {text}",
                    family.command
                );
                assert!(
                    text.contains("is not available in this port"),
                    "{} refusal does not name the gap: {text}",
                    family.command
                );
                assert!(
                    !capability.is_empty() && text.contains(capability),
                    "{} refusal does not name its capability {capability:?}: {text}",
                    family.command
                );
            }
        }
    }
}

#[test]
fn one_shot_query_flag_file_stdin_and_json() {
    let _guard = serial();
    let home = TempHome::new("oneshot");

    let flag = home.run(&["-q", "hello", "--provider", "mock"]);
    assert_eq!(success(&flag), "mock: hello\n");

    let json = home.run(&["--json", "-q", "hello", "--provider", "mock"]);
    let json: Value = serde_json::from_str(&success(&json)).expect("json one-shot output");
    assert_eq!(json["type"], "final");
    assert_eq!(json["content"], "mock: hello");
    assert!(json["session_id"].as_str().is_some_and(|id| !id.is_empty()));

    let query_file = home.root.join("prompt.txt");
    fs::write(&query_file, "from file\n").unwrap();
    let file = home.run(&[
        "--query-file",
        query_file.to_str().unwrap(),
        "--provider",
        "mock",
    ]);
    assert_eq!(success(&file).trim_end(), "mock: from file");

    let stdin_file = home.run_stdin(&["--query-file", "-", "--provider", "mock"], "from stdin\n");
    assert_eq!(success(&stdin_file).trim_end(), "mock: from stdin");

    let bare_stdin = home.run_stdin(&["--provider", "mock"], "bare stdin\n");
    assert_eq!(success(&bare_stdin).trim_end(), "mock: bare stdin");

    let missing = home.run(&[
        "--query-file",
        "/nonexistent/hermes-prompt",
        "--provider",
        "mock",
    ]);
    assert_eq!(missing.status.code(), Some(2));
    assert!(stderr(&missing).contains("cannot read --query-file"));

    let both = home.run(&["-q", "one", "--query-file", "-", "--provider", "mock"]);
    assert_eq!(both.status.code(), Some(2));
    assert!(stderr(&both).contains("mutually exclusive"));
}

#[test]
fn sessions_browse_export_and_repair_use_state_db() {
    let _guard = serial();
    let home = TempHome::new("sessions");
    let chat = home.run(&["chat", "-q", "hello", "-Q", "--provider", "mock"]);
    success(&chat);

    let listed = home.run(&["sessions", "list"]);
    let listed: Value = serde_json::from_str(&success(&listed)).expect("sessions list JSON");
    let id = listed[0]["id"].as_str().expect("session id").to_owned();

    let browse = success(&home.run(&["sessions", "browse"]));
    assert!(browse.contains(&id), "{browse}");
    assert!(browse.contains("MESSAGES"), "{browse}");
    let refused = home.run(&["sessions", "browse", "--source", "cli"]);
    assert_eq!(refused.status.code(), Some(1));
    assert!(stderr(&refused).contains("no source column"));

    let jsonl = success(&home.run(&[
        "sessions",
        "export",
        "--session-id",
        &id,
        "--format",
        "jsonl",
        "-",
    ]));
    assert!(jsonl.contains("hello"), "{jsonl}");
    let markdown = success(&home.run(&[
        "sessions",
        "export",
        "--session-id",
        &id,
        "--format",
        "md",
        "-",
    ]));
    assert!(markdown.contains("hello"), "{markdown}");

    let check = success(&home.run(&["sessions", "repair", "--check-only"]));
    assert!(check.contains("opens cleanly"), "{check}");

    let state = home.root.join("profiles/alpha/state.db");
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", state.display()));
        if path.exists() {
            fs::remove_file(path).unwrap();
        }
    }
    fs::write(&state, b"not a sqlite database").unwrap();
    let corrupt = home.run(&["sessions", "repair", "--check-only"]);
    assert_eq!(corrupt.status.code(), Some(1));
    assert!(stderr(&corrupt).contains("does not open cleanly"));
}

#[test]
fn config_edit_and_migrate_use_real_local_state() {
    let _guard = serial();
    let home = TempHome::new("config");
    success(&home.run(&["status"]));
    let config = home.root.join("profiles/alpha/config.yaml");
    fs::write(&config, "_config_version: 1\nmodel: {}\n").unwrap();

    let migrated = success(&home.run(&["config", "migrate"]));
    assert!(migrated.contains("Configuration updated"), "{migrated}");
    let text = fs::read_to_string(&config).unwrap();
    assert!(text.contains("_config_version: 59"), "{text}");
    assert!(home.root.join("profiles/alpha/config.yaml.bak").is_file());

    let edit = home.run_with_env(&["config", "edit"], "EDITOR", "true");
    let edit = success(&edit);
    assert!(edit.contains("Opening"), "{edit}");
}

#[test]
fn auxiliary_commands_use_local_stores() {
    let _guard = serial();
    let home = TempHome::new("auxiliary");

    let dump = success(&home.run(&["dump"]));
    assert!(dump.contains("--- hermes dump ---"), "{dump}");
    assert!(dump.contains("profile:          alpha"), "{dump}");
    assert!(dump.contains("--- end dump ---"), "{dump}");

    let prompt = success(&home.run(&["prompt-size", "--json"]));
    let prompt: Value = serde_json::from_str(&prompt).expect("prompt-size JSON");
    assert!(prompt["system_prompt"]["bytes"].as_u64().unwrap_or(0) > 0);
    assert!(prompt["tools"]["count"].as_u64().unwrap_or(0) > 0);

    let bash = success(&home.run(&["completion", "bash"]));
    assert!(bash.contains("complete -F"), "{bash}");
    let zsh = success(&home.run(&["completion", "zsh"]));
    assert!(zsh.contains("#compdef hermes"), "{zsh}");
    let fish = success(&home.run(&["completion", "fish"]));
    assert!(fish.contains("complete -c hermes"), "{fish}");

    let secrets = success(&home.run(&["secrets", "list"]));
    assert!(secrets.contains("bitwarden"), "{secrets}");
    assert!(secrets.contains("onepassword"), "{secrets}");
    let secrets_json = success(&home.run(&["secrets", "list", "--json"]));
    let secrets_json: Value = serde_json::from_str(&secrets_json).expect("secrets JSON");
    assert_eq!(secrets_json["sources"].as_array().unwrap().len(), 2);

    let config = home.root.join("profiles/alpha/config.yaml");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    fs::write(
        &config,
        "hooks:\n  pre_tool_call:\n    - command: /bin/true\n      matcher: read\n",
    )
    .unwrap();
    let hooks = success(&home.run(&["hooks", "list"]));
    assert!(hooks.contains("[pre_tool_call]"), "{hooks}");
    assert!(hooks.contains("/bin/true"), "{hooks}");
    assert!(hooks.contains("not allowlisted"), "{hooks}");

    let checkpoints = success(&home.run(&["checkpoints", "list"]));
    assert!(checkpoints.contains("Checkpoint base:"), "{checkpoints}");
    assert!(checkpoints.contains("Projects:"), "{checkpoints}");

    let unsupported = home.run(&["secrets", "bitwarden"]);
    assert_eq!(unsupported.status.code(), Some(1));
    assert!(stderr(&unsupported).contains("not available in this port"));
}

#[test]
fn verify_detects_saves_and_runs_a_recipe() {
    let _guard = serial();
    let home = TempHome::new("verify");
    let project = home.root.join("project");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::write(project.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
    fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();

    let detected = success(&home.run(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--json",
    ]));
    let detected: Value = serde_json::from_str(&detected).expect("verify JSON");
    assert_eq!(detected["source"], "detected");
    assert_eq!(detected["recipe"]["kind"], "rust");

    let saved = success(&home.run(&[
        "verify",
        project.to_str().unwrap(),
        "--detect-only",
        "--save",
        "--json",
    ]));
    assert!(serde_json::from_str::<Value>(&saved).is_ok());
    assert!(project.join(".hermes/environment.json").is_file());

    let manifest_project = home.root.join("manifest-project");
    fs::create_dir_all(manifest_project.join(".hermes")).unwrap();
    fs::write(
        manifest_project.join(".hermes/environment.json"),
        r#"{"version":1,"recipe":{"name":"fixture","kind":"custom","build":["true"],"test":["true"]}}"#,
    )
    .unwrap();
    let executed =
        success(&home.run(&["verify", manifest_project.to_str().unwrap(), "--skip-start"]));
    assert!(executed.contains("Result: OK"), "{executed}");
    assert!(executed.contains("build"), "{executed}");

    let empty = home.root.join("empty");
    fs::create_dir_all(&empty).unwrap();
    let missing = home.run(&["verify", empty.to_str().unwrap(), "--detect-only"]);
    assert_eq!(missing.status.code(), Some(1));
    assert!(stderr(&missing).contains("No recognizable project"));
}

#[test]
fn extras_and_wired_families_accept_help() {
    let _guard = serial();
    let home = TempHome::new("wired-help");
    for command in [
        "auth",
        "serve",
        "resume",
        "moa",
        "fallback",
        "approvals",
        "monitoring",
        "insights",
        "bundles",
        "clipboard",
        "console",
        "acp",
        "journey",
        "learning",
        "memory-graph",
        "portal",
        "cloud",
        "connectors",
        "curator",
        "egress",
        "migrate",
        "peer",
        "pets",
        "security",
        "uninstall",
        "webapp",
        "whatsapp",
    ] {
        let output = home.run(&[command, "--help"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{command} --help failed: {}",
            stderr(&output)
        );
    }
}

#[test]
fn extra_commands_are_wired_with_argparse_help() {
    let _guard = serial();
    let home = TempHome::new("extra-wired");
    for command in [
        "connector-transfer",
        "lsp",
        "proxy",
        "send",
        "whatsapp-cloud",
    ] {
        let output = home.run(&[command, "--help"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{command} --help failed: {}",
            stderr(&output)
        );
        let text = stdout(&output);
        assert!(
            text.contains(&format!("usage: hermex {command}")),
            "{command} usage missing: {text}"
        );
    }
}

#[test]
fn unknown_command_gets_hermex_branded_refusal() {
    let _guard = serial();
    let home = TempHome::new("unknown");
    let output = home.run(&["not-a-command"]);
    assert_eq!(output.status.code(), Some(2));
    let text = stderr(&output);
    assert!(text.starts_with("hermex: 'not-a-command'"), "{text}");
    assert!(text.contains("Run `hermex --help`"), "{text}");
    assert!(home.run(&["--help"]).status.success());
}
