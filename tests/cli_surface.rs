use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);
static CLI_LOCK: Mutex<()> = Mutex::new(());

/// These tests each spawn several full CLI processes that fsync their stores.
/// Running them one at a time keeps the tool deadlines measuring the command,
/// not contention from five sibling tests on the same scratch filesystem.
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
        // Tool stores fsync their files. A tmpfs root keeps these CLI tests
        // measuring the command instead of a loaded scratch disk.
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermes-cli-surface-{label}-{}-{unique}",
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

    fn profile(&self) -> PathBuf {
        self.root.join("profiles/alpha")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_as("alpha", args)
    }

    fn run_as(&self, profile: &str, args: &[&str]) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.root)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .arg("--profile")
            .arg(profile)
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
fn every_new_command_has_help() {
    let _guard = serial();
    let home = TempHome::new("help");
    for command in ["cron", "memory", "skills", "model", "logs"] {
        let output = home.run(&[command, "--help"]);
        let output = success(&output);
        assert!(
            output.contains("usage: hermex "),
            "{command} --help did not print oracle usage: {output}"
        );
    }
    // `models` is not an oracle command; its help request is the oracle
    // refusal, not a usage block.
    let refusal = home.run(&["models", "--help"]);
    assert!(!refusal.status.success());
    assert!(stderr(&refusal).contains("'models' is not a `hermex` command."));
    let top = home.run(&["--help"]);
    let top = success(&top);
    for command in ["cron", "memory", "skills", "model", "logs"] {
        assert!(top.contains(command), "top-level help omits {command}");
    }
}

#[test]
fn cron_lifecycle_uses_the_profile_job_store() {
    let _guard = serial();
    let home = TempHome::new("cron");
    let created = home.run(&[
        "tools",
        "call",
        "cronjob_manage",
        "--arguments",
        r#"{"action":"create","schedule":"30m","prompt":"check logs"}"#,
    ]);
    assert!(
        success(&created).contains("\"status\": \"ok\""),
        "cron create failed: {}",
        stderr(&created)
    );

    let listed = home.run(&["cron", "list", "--json"]);
    let listed: Value = serde_json::from_str(&success(&listed)).unwrap();
    assert_eq!(listed["count"], 1);
    let job_id = listed["jobs"][0]["job_id"].as_str().unwrap().to_owned();
    assert_eq!(listed["jobs"][0]["name"], "check logs");

    let table = home.run(&["cron", "list"]);
    let table = success(&table);
    assert!(table.contains("NAME"));
    assert!(table.contains("check logs"));
    assert!(table.contains(&job_id));

    let shown = home.run(&["cron", "show", &job_id]);
    let shown = success(&shown);
    assert!(shown.contains("Schedule:"));
    assert!(shown.contains("check logs"));

    let paused = home.run(&["cron", "pause", &job_id]);
    assert!(success(&paused).contains("Paused job:"));
    let listed = home.run(&["cron", "list", "--json"]);
    let listed: Value = serde_json::from_str(&success(&listed)).unwrap();
    assert_eq!(listed["jobs"][0]["state"], "paused");

    let resumed = home.run(&["cron", "resume", &job_id]);
    assert!(success(&resumed).contains("Resumed job:"));

    let run = home.run(&["cron", "run", &job_id]);
    assert!(!run.status.success());
    let run_err = stderr(&run);
    assert!(
        run_err.contains("not implemented") || run_err.contains("no provider route is configured"),
        "cron run did not surface the refusal: {run_err}"
    );

    let removed = home.run(&["cron", "remove", &job_id]);
    assert!(success(&removed).contains("Removed job:"));
    let listed = home.run(&["cron", "list", "--json"]);
    let listed: Value = serde_json::from_str(&success(&listed)).unwrap();
    assert_eq!(listed["count"], 0);
}

#[test]
fn memory_commands_read_and_write_the_builtin_store() {
    let _guard = serial();
    let home = TempHome::new("memory");
    let added = home.run(&["memory", "add", "Project uses Rust."]);
    assert!(success(&added).contains("Entry added."));
    let added = home.run(&["memory", "add", "User likes tea.", "--target", "user"]);
    assert!(success(&added).contains("Entry added."));

    let list = home.run(&["memory", "list"]);
    let list = success(&list);
    assert!(list.contains("1 entry"));
    assert!(list.contains("Project uses Rust."));
    assert!(!list.contains("User likes tea."));

    let beta = home.run_as("beta", &["memory", "list", "--json"]);
    let beta: Value = serde_json::from_str(&success(&beta)).unwrap();
    assert_eq!(beta["count"], 0, "alpha memory leaked into beta");
    assert_eq!(beta["target"], "memory");

    let list = home.run(&["memory", "list", "--target", "user", "--json"]);
    let list: Value = serde_json::from_str(&success(&list)).unwrap();
    assert_eq!(list["target"], "user");
    assert_eq!(list["count"], 1);
    assert_eq!(list["entries"][0], "User likes tea.");

    let shown = home.run(&["memory", "show", "--target", "user"]);
    assert_eq!(success(&shown), "User likes tea.\n");

    let removed = home.run(&["memory", "remove", "User likes tea.", "--target", "user"]);
    assert!(success(&removed).contains("Entry removed."));
    let list = home.run(&["memory", "list", "--target", "user"]);
    assert!(success(&list).contains("0 entries"));
}

#[test]
fn skills_commands_read_the_profile_index_and_refuse_the_hub() {
    let _guard = serial();
    let home = TempHome::new("skills");
    // Materialize the profile tree with the binary's private permissions before
    // writing a skill into it.
    assert!(success(&home.run(&["profile", "show"])).contains("name: alpha"));
    let skill_dir = home.profile().join("skills/demo");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: demo\ndescription: Demo skill for CLI tests\n---\n# Demo body\n\nFollow these steps.\n",
    )
    .unwrap();

    let list = home.run(&["skills", "list"]);
    let list = success(&list);
    assert!(list.contains("NAME"));
    assert!(list.contains("demo"));
    assert!(list.contains("Demo skill for CLI tests"));

    let list = home.run(&["skills", "list", "--json"]);
    let list: Value = serde_json::from_str(&success(&list)).unwrap();
    assert_eq!(list["count"], 1);
    assert_eq!(list["skills"][0]["name"], "demo");

    let shown = home.run(&["skills", "show", "demo"]);
    assert!(success(&shown).contains("# Demo body"));

    let install = home.run(&["skills", "install", "owner/repo/demo"]);
    assert!(!install.status.success());
    assert!(stderr(&install).contains("skills hub"));
    assert!(stderr(&install).contains("no skill was installed"));

    let update = home.run(&["skills", "update", "demo"]);
    assert!(!update.status.success());
    assert!(stderr(&update).contains("skills hub"));
}

#[test]
fn models_lists_registry_routes_and_model_set_validates() {
    let _guard = serial();
    let home = TempHome::new("models");
    let listed = home.run(&["models", "--json"]);
    let listed: Value = serde_json::from_str(&success(&listed)).unwrap();
    let providers = listed["providers"].as_array().unwrap();
    let names = providers
        .iter()
        .map(|provider| provider["provider"].as_str().unwrap())
        .collect::<Vec<_>>();
    for expected in ["anthropic", "custom", "gemini", "mock", "ollama"] {
        assert!(names.contains(&expected), "missing provider {expected}");
    }
    assert_eq!(listed["configured"]["provider"], Value::Null);
    assert_eq!(listed["configured"]["model"], Value::Null);

    let shown = home.run(&["model"]);
    assert!(success(&shown).contains("(not set)"));

    let set = home.run(&["model", "set", "mock/port-model"]);
    assert!(success(&set).contains("Default model set: mock/port-model"));

    let shown = home.run(&["model", "show"]);
    let shown = success(&shown);
    assert!(shown.contains("Current model:    port-model"));
    assert!(shown.contains("Active provider:  mock"));

    let listed = home.run(&["models", "--json"]);
    let listed: Value = serde_json::from_str(&success(&listed)).unwrap();
    assert_eq!(listed["configured"]["provider"], "mock");
    assert_eq!(listed["configured"]["model"], "port-model");

    let set = home.run(&["model", "set", "mock/meta/llama"]);
    assert!(success(&set).contains("mock/meta/llama"));
    let shown = home.run(&["model"]);
    assert!(success(&shown).contains("Current model:    meta/llama"));

    let refused = home.run(&["model", "set", "not-a-provider/model"]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("unknown provider"));
    assert!(stderr(&refused).contains("mock"));
}

#[test]
fn logs_tail_the_session_store_and_refuse_following() {
    let _guard = serial();
    let home = TempHome::new("logs");
    let empty = home.run(&["logs", "--limit", "5"]);
    assert!(success(&empty).contains("does not exist"));

    let chat = home.run(&["chat", "-q", "hello logs", "--provider", "mock", "-Q"]);
    assert_eq!(success(&chat), "mock: hello logs\n");

    let tailed = home.run(&["logs", "--limit", "5"]);
    let tailed = success(&tailed);
    assert!(tailed.contains("hello logs"));
    assert!(tailed.contains("assistant"));
    assert!(tailed.contains("user"));

    let followed = home.run(&["logs", "--follow"]);
    assert!(!followed.status.success());
    assert!(stderr(&followed).contains("no log watcher"));

    let zero = home.run(&["logs", "--limit", "0"]);
    assert!(!zero.status.success());
    assert!(stderr(&zero).contains("--limit must be at least 1"));
}
