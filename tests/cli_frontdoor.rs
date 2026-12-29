use hermes_agent_rs::cli::frontdoor;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
const V111_INSTALL_DIR: &str = "/home/vibegonex/DEV/hermes-agent-rust/hermes-agent-upstream-v1.1.1";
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
            "hermes-cli-frontdoor-{label}-{}-{unique}",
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

fn lf(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn stdout(output: &Output) -> String {
    lf(&String::from_utf8_lossy(&output.stdout))
}

fn stderr(output: &Output) -> String {
    lf(&String::from_utf8_lossy(&output.stderr))
}

fn success(output: &Output) -> String {
    assert!(
        output.status.success(),
        "command failed\nstdout:\n{}\nstderr:\n{}",
        stdout(output),
        stderr(output)
    );
    assert!(
        output.stderr.is_empty(),
        "stderr not empty:\n{}",
        stderr(output)
    );
    stdout(output)
}

#[test]
fn version_is_hermex_branded() {
    let _guard = serial();
    let home = TempHome::new("version");
    let output = home.run(&["--version"]);
    let text = success(&output);
    assert_eq!(text, lf(&frontdoor::version_text()));
    assert!(text.contains("Hermex v1.1.2"));
    assert!(text.contains("upstream Hermes Agent 4f19896848cf"));
    assert!(text.contains("License: MIT"));
    assert!(text.contains("independent fork"));
    assert!(!text.contains("/home/vibegonex"));
    assert!(!text.contains("Python:"));
    assert!(!text.contains("OpenAI SDK:"));
}

#[test]
fn top_level_help_matches_v108_oracle() {
    let _guard = serial();
    let home = TempHome::new("help");
    let output = home.run(&["--help"]);
    let text = success(&output);
    assert_eq!(
        text,
        lf(&frontdoor::brand_text(include_str!(
            "../parity/app-cases/example-002-help.stdout"
        )))
    );
    assert_eq!(text, lf(&frontdoor::top_help()));
}

#[test]
fn command_help_matches_v108_corpus() {
    let _guard = serial();
    let home = TempHome::new("command-help");
    let cases: &[(&str, &str)] = &[
        (
            "tools",
            include_str!("../parity/app-cases/example-004-tools.stdout"),
        ),
        (
            "config",
            include_str!("../parity/app-cases/example-008-config.stdout"),
        ),
        (
            "mcp",
            include_str!("../parity/app-cases/example-009-mcp.stdout"),
        ),
        (
            "doctor",
            include_str!("../parity/app-cases/example-012-doctor.stdout"),
        ),
        (
            "gateway",
            include_str!("../parity/app-cases/example-013-gateway.stdout"),
        ),
        (
            "cron",
            include_str!("../parity/app-cases/example-014-cron.stdout"),
        ),
        (
            "skills",
            include_str!("../parity/app-cases/example-015-skills.stdout"),
        ),
        (
            "memory",
            include_str!("../parity/app-cases/example-016-memory.stdout"),
        ),
        (
            "kanban",
            include_str!("../parity/app-cases/example-018-kanban.stdout"),
        ),
    ];
    for (command, expected) in cases {
        let output = home.run(&[command, "--help"]);
        let text = success(&output);
        assert_eq!(
            text,
            lf(&frontdoor::brand_text(expected)),
            "{command} --help"
        );
        let expected_help = frontdoor::command_help(command).map(|s| lf(&s));
        assert_eq!(
            Some(text.as_str()),
            expected_help.as_deref(),
            "{command} --help front-door text"
        );
    }
}

#[test]
fn changed_v108_help_assets_match_oracle() {
    let _guard = serial();
    let home = TempHome::new("changed-help");
    let worktree = home.run(&["worktree", "--help"]);
    let worktree = success(&worktree);
    assert_eq!(worktree, lf(&frontdoor::brand_text(WORKTREE_HELP)));
    let prune = home.run(&["worktree", "prune", "--help"]);
    let prune = success(&prune);
    assert_eq!(prune, lf(&frontdoor::brand_text(WORKTREE_PRUNE_HELP)));
    let auto_update = home.run(&["plugins", "auto-update", "--help"]);
    let auto_update = success(&auto_update);
    assert_eq!(
        auto_update,
        lf(&frontdoor::brand_text(PLUGINS_AUTO_UPDATE_HELP))
    );
    let connectors = home.run(&["connectors", "--help"]);
    let connectors = success(&connectors);
    assert_eq!(
        connectors,
        lf(&frontdoor::command_help("connectors").unwrap())
    );
    assert!(connectors.contains("enable,disable"), "{connectors}");
    let machines = home.run(&["machines", "--help"]);
    let machines = success(&machines);
    assert_eq!(machines, lf(&frontdoor::command_help("machines").unwrap()));
}

#[test]
fn tools_list_and_plugins_list_match_v108_outputs() {
    let _guard = serial();
    let home = TempHome::new("lists");
    let tools = success(&home.run(&["tools", "list"]));
    assert_eq!(
        tools,
        lf(include_str!("../parity/app-cases/example-003-tools.stdout"))
    );
    let plugins = success(&home.run(&["plugins", "list"]));
    assert_eq!(
        plugins,
        lf(include_str!(
            "../parity/app-cases/example-010-plugins.stdout"
        ))
    );

    // The front door stops before clap only for the exact bare list command;
    // the port's machine-readable catalogue stays reachable.
    let json = success(&home.run(&["tools", "list", "--json"]));
    let parsed: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(parsed["count"], 89);
}

#[test]
fn models_help_is_v108_refusal_without_legacy_warning() {
    let _guard = serial();
    let home = TempHome::new("models");
    let output = home.run(&["models", "--help"]);
    assert_eq!(output.status.code(), Some(2), "stderr: {}", stderr(&output));
    assert!(output.stdout.is_empty(), "stdout: {}", stdout(&output));
    assert_eq!(
        stderr(&output),
        "hermex: 'models' is not a `hermex` command.\n\
Did you mean: model?\n\
Run `hermex --help` to see all commands.\n"
    );
}

#[test]
fn config_show_reports_v108_install_directory() {
    let _guard = serial();
    let home = TempHome::new("config");
    let text = success(&home.run(&["config", "show"]));
    assert!(
        text.contains(&format!("  Install:      {V111_INSTALL_DIR}\n")),
        "config show did not report the v1.1.1 install directory:\n{text}"
    );
    assert!(!text.contains("hermes-oracle-v103"));
}

const WORKTREE_HELP: &str = r#"usage: hermes worktree [-h] {list,ls,audit,prune,restore} ...

Audit, reclaim and restore the .worktrees/ trees Hermes sessions accumulate.
Idle trees with uncommitted changes or unpushed commits are archived to
refs/hermes/archive/<tree> before removal (worktrees.archive_dirty); `restore`
brings one back. In-use trees are never touched. See: https://hermes-
agent.nousresearch.com/docs/user-guide/git-worktrees

positional arguments:
  {list,ls,audit,prune,restore}
    list (ls, audit)    Classify every tree: age, size, verdict, reason
                        (default action)
    prune               Remove safe trees and delete fully-merged local
                        branches
    restore             Recreate an archived worktree (tracked, staged and
                        untracked files)

options:
  -h, --help            show this help message and exit
"#;

const WORKTREE_PRUNE_HELP: &str = r#"usage: hermes worktree prune [-h] [--repo REPO] [--json] [--older-than DAYS]
                             [--dry-run] [--trees-only] [--branches-only]
                             [--emergency]

options:
  -h, --help         show this help message and exit
  --repo REPO        Repo root (default: current repo)
  --json             Machine-readable result (actions taken/planned, preserved
                     trees)
  --older-than DAYS  Only reap trees idle for at least DAYS days (safety gates
                     still apply)
  --dry-run          Show the plan without changing anything
  --trees-only       Only remove worktrees; leave local branches alone
  --branches-only    Only delete merged local branches; leave worktrees alone
  --emergency        Disk full: in every repo with Hermes worktrees, delete
                     reinstallable dependency folders (node_modules, .venv,
                     caches) from idle trees, then prune trees (no --json)
"#;

const PLUGINS_AUTO_UPDATE_HELP: &str = r#"usage: hermes plugins auto-update [-h] [{on,off}]

With auto-update on, the gateway's update check (every
plugins.auto_update_check_hours) applies the catalog and tracked Git updates
`hermes plugins update` would apply, through the same security scan. Updated
code loads in new sessions; a widened catalog pin or new capabilities are
never accepted unattended. On by default; `off` turns it off.

positional arguments:
  {on,off}    Omit to show the current setting

options:
  -h, --help  show this help message and exit
"#;
