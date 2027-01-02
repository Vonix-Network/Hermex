use hermes_agent_rs::backup_keep_host::import_record::{self, ImportEntry};
use hermes_agent_rs::cli::frontdoor;
use hermes_agent_rs::cli::worktree::{
    configured_min_free_bytes, format_size, shortfall_message, shortfall_summary,
    worktree_space_shortfall,
};
use hermes_agent_rs::home::ProfileHome;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU32, Ordering};

const HERMES: &str = env!("CARGO_BIN_EXE_hermes-agent-rs");
static NEXT_TEMP: AtomicU32 = AtomicU32::new(0);

fn strip_windows_verbatim(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(text) = path.to_str() {
            if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
                return PathBuf::from(format!(r"\\{rest}"));
            }
            if let Some(rest) = text.strip_prefix(r"\\?\") {
                if rest.as_bytes().get(1) == Some(&b':') {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

fn canonical_test_path(path: &Path) -> PathBuf {
    let mut current = path;
    let mut tail = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(current) {
            let mut result = strip_windows_verbatim(canonical);
            for part in tail.iter().rev() {
                result.push(part);
            }
            return result;
        }
        let Some(name) = current.file_name() else {
            break;
        };
        tail.push(name.to_os_string());
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        current = parent;
    }
    path.to_path_buf()
}

fn same_test_path(actual: &str, expected: &Path) -> bool {
    canonical_test_path(Path::new(actual)) == canonical_test_path(expected)
}

struct Sandbox {
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
}

impl Sandbox {
    fn new(label: &str) -> Self {
        let unique = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let base = if Path::new("/dev/shm").is_dir() {
            PathBuf::from("/dev/shm")
        } else {
            std::env::temp_dir()
        };
        let root = base.join(format!(
            "hermes-cli-remaining-{label}-{}-{unique}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = canonical_test_path(&root);
        let home = root.join("home");
        let repo = root.join("repo");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        }
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "tester@example.com"]);
        git(&repo, &["config", "user.name", "Tester"]);
        write(&repo.join(".gitignore"), ".worktrees/\nnode_modules/\n");
        write(&repo.join("README.md"), "initial\n");
        git(&repo, &["add", ".gitignore", "README.md"]);
        git(&repo, &["commit", "-q", "-m", "initial"]);
        Self { root, home, repo }
    }

    fn run_in(&self, cwd: &Path, args: &[&str]) -> Output {
        Command::new(HERMES)
            .env("HERMEX_HOME", &self.home)
            .env_remove("HERMES_IGNORE_USER_CONFIG")
            .current_dir(cwd)
            .args(args)
            .output()
            .expect("hermes binary failed to start")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_in(&self.repo, args)
    }

    fn repo_str(&self) -> &str {
        self.repo.to_str().unwrap()
    }

    fn add_tree(&self, name: &str, branch: &str) -> PathBuf {
        let path = self.repo.join(".worktrees").join(name);
        git(
            &self.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                path.to_str().unwrap(),
            ],
        );
        path
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write(path: &Path, content: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn git(cwd: &Path, args: &[&str]) -> String {
    // Match the product's isolated git environment: ambient Windows `core.autocrlf`
    // would check out CRLF fixtures while product git (config-neutralized) sees them
    // as modified, making clean trees look dirty and freshly touched.
    let null_config = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let output = Command::new("git")
        .current_dir(cwd)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.safecrlf=false",
            "-c",
            "core.eol=lf",
        ])
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", null_config)
        .output()
        .expect("git failed to start");
    assert!(
        output.status.success(),
        "git {:?} failed\nstdout:\n{}\nstderr:\n{}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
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
    stdout(output)
}

fn json(output: &Output) -> Value {
    serde_json::from_str(&success(output)).expect("stdout is not JSON")
}

fn touch_old(path: &Path, days: u32) {
    let stamp = std::time::SystemTime::now()
        - std::time::Duration::from_secs(u64::from(days) * 24 * 60 * 60);
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
        fs::File::options()
            .write(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(path)
            .expect("open tree path for mtime update")
    };
    #[cfg(not(windows))]
    let file = fs::File::open(path).expect("open tree path for mtime update");
    file.set_modified(stamp).expect("set tree mtime");
}

#[test]
fn worktree_help_matches_captured_oracle_text() {
    let sandbox = Sandbox::new("help");
    let cases = [
        ("--help", include_str!("../src/cli/help/worktree.txt")),
        ("prune", include_str!("../src/cli/help/worktree-prune.txt")),
        ("list", include_str!("../src/cli/help/worktree-list.txt")),
        ("ls", include_str!("../src/cli/help/worktree-list.txt")),
        ("audit", include_str!("../src/cli/help/worktree-list.txt")),
        (
            "restore",
            include_str!("../src/cli/help/worktree-restore.txt"),
        ),
    ];
    for (position, expected) in cases {
        let mut args = vec!["worktree"];
        if position != "--help" {
            args.push(position);
        }
        args.push("--help");
        let output = sandbox.run(&args);
        assert_eq!(
            output.status.code(),
            Some(0),
            "worktree {:?} --help failed: {}",
            args,
            stderr(&output)
        );
        assert!(output.stderr.is_empty(), "stderr: {}", stderr(&output));
        assert_eq!(
            stdout(&output),
            lf(&hermes_agent_rs::cli::frontdoor::brand_text(expected)),
            "help mismatch for {args:?}"
        );
    }
}

#[test]
fn captured_help_files_cover_new_families() {
    for command in [
        "acp",
        "approvals",
        "auth",
        "backup",
        "browser",
        "bundles",
        "checkpoints",
        "clipboard",
        "cloud",
        "codex-runtime",
        "completion",
        "computer-use",
        "connectors",
        "console",
        "curator",
        "dashboard",
        "debug",
        "dump",
        "egress",
        "fallback",
        "hooks",
        "import",
        "insights",
        "journey",
        "login",
        "logout",
        "mail",
        "migrate",
        "moa",
        "monitoring",
        "pairing",
        "pause",
        "peer",
        "pets",
        "prompt-size",
        "secrets",
        "security",
        "slack",
        "uninstall",
        "usage",
        "vault",
        "verify",
        "webapp",
        "webhook",
        "whatsapp",
    ] {
        let help = frontdoor::command_help(command)
            .unwrap_or_else(|| panic!("no captured help for {command}"));
        assert!(
            help.contains(&format!("usage: hermex {command}")),
            "{command} help has no oracle usage block: {help}"
        );
    }
}

#[test]
fn worktree_list_prune_flags_and_json() {
    let sandbox = Sandbox::new("list-prune");
    let repo = sandbox.repo_str();

    let empty = json(&sandbox.run(&["worktree", "list", "--repo", repo, "--json"]));
    assert!(
        same_test_path(empty["repo"].as_str().unwrap(), &sandbox.repo),
        "repo: {}",
        empty["repo"]
    );
    for key in ["trees", "external_trees", "archives"] {
        assert_eq!(empty[key].as_array().unwrap().len(), 0, "{key}");
    }
    let empty_branches = empty["branches"].as_array().unwrap();
    assert_eq!(empty_branches.len(), 1, "branches: {empty_branches:?}");
    assert_eq!(empty_branches[0]["name"], "main");
    assert_eq!(empty_branches[0]["verdict"], "keep");
    let empty_text = success(&sandbox.run(&["worktree", "list", "--repo", repo]));
    assert!(empty_text.contains("No worktrees under .worktrees/ — nothing to reclaim."));

    let clean = sandbox.add_tree("clean-merged", "feature/clean");
    let dirty = sandbox.add_tree("dirty", "feature/dirty");
    write(&dirty.join("README.md"), "changed tracked content\n");
    let unpushed = sandbox.add_tree("unpushed", "feature/unpushed");
    write(&unpushed.join("work.txt"), "unpushed work\n");
    git(&unpushed, &["add", "work.txt"]);
    git(&unpushed, &["commit", "-q", "-m", "unique commit"]);
    let _kanban = sandbox.add_tree("t_abcdef", "feature/kanban");
    git(&sandbox.repo, &["branch", "feature/stale"]);

    let external_ok = sandbox.root.join("external-ok");
    git(
        &sandbox.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/external",
            external_ok.to_str().unwrap(),
        ],
    );
    let external_missing = sandbox.root.join("external-missing");
    git(
        &sandbox.repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/missing",
            external_missing.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(&external_missing).unwrap();

    let listed = json(&sandbox.run(&["worktree", "list", "--repo", repo, "--json"]));
    let trees = listed["trees"].as_array().unwrap();
    let find_tree = |name: &str| {
        trees
            .iter()
            .find(|record| record["name"] == name)
            .unwrap_or_else(|| panic!("tree {name} missing: {listed}"))
    };
    assert_eq!(find_tree("clean-merged")["verdict"], "reap");
    assert_eq!(
        find_tree("clean-merged")["reason"],
        "clean and fully merged/pushed"
    );
    assert_eq!(find_tree("dirty")["verdict"], "keep");
    assert_eq!(
        find_tree("dirty")["reason"],
        "uncommitted tracked changes (real work)"
    );
    assert_eq!(find_tree("unpushed")["verdict"], "keep");
    assert_eq!(
        find_tree("unpushed")["reason"],
        "unpushed commits not found upstream"
    );
    assert_eq!(find_tree("t_abcdef")["verdict"], "keep");
    assert_eq!(
        find_tree("t_abcdef")["reason"],
        "kanban task tree (owned by kanban gc)"
    );

    let branches = listed["branches"].as_array().unwrap();
    let stale_branch = branches
        .iter()
        .find(|record| record["name"] == "feature/stale")
        .expect("feature/stale branch missing");
    assert_eq!(stale_branch["verdict"], "delete");
    assert_eq!(stale_branch["reason"], "fully merged into main");

    let external = listed["external_trees"].as_array().unwrap();
    assert!(external.iter().any(|record| {
        same_test_path(record["path"].as_str().unwrap(), &external_ok)
            && record["branch"] == "feature/external"
            && record["missing"] == false
    }));
    assert!(external.iter().any(|record| {
        same_test_path(record["path"].as_str().unwrap(), &external_missing)
            && record["branch"] == "feature/missing"
            && record["missing"] == true
    }));

    let list_text = success(&sandbox.run(&["worktree", "list", "--repo", repo]));
    assert!(list_text.contains("TREE"));
    assert!(list_text.contains("reclaimable now via `hermex worktree prune`."));
    assert!(list_text.contains("externally-registered worktree(s)"));

    let dry = json(&sandbox.run(&["worktree", "prune", "--repo", repo, "--dry-run", "--json"]));
    assert!(
        same_test_path(dry["repo"].as_str().unwrap(), &sandbox.repo),
        "repo: {}",
        dry["repo"]
    );
    assert_eq!(dry["dry_run"], true);
    let actions = dry["actions"].as_array().unwrap();
    assert!(
        actions.iter().any(|action| action
            .as_str()
            .unwrap()
            .starts_with("would remove clean-merged (")),
        "actions: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| action
            .as_str()
            .unwrap()
            .starts_with("would delete branch feature/stale (")),
        "actions: {actions:?}"
    );
    assert!(
        actions.iter().any(|action| {
            action
                .as_str()
                .unwrap()
                .starts_with("would prune stale registration ")
        }),
        "actions: {actions:?}"
    );
    let preserved = dry["preserved"].as_array().unwrap();
    let preserved_names: Vec<&str> = preserved
        .iter()
        .map(|record| record["name"].as_str().unwrap())
        .collect();
    assert!(preserved_names.contains(&"dirty"), "{preserved_names:?}");
    assert!(preserved_names.contains(&"unpushed"), "{preserved_names:?}");
    assert!(!preserved_names.contains(&"clean-merged"));
    assert!(!preserved_names.contains(&"t_abcdef"));
    let sweep = dry["sweep"].as_array().unwrap();
    assert!(sweep
        .iter()
        .any(|decision| { decision["name"] == "t_abcdef" && decision["action"] == "skip-kanban" }));
    assert!(sweep.iter().any(|decision| {
        decision["name"] == "clean-merged" && decision["action"] == "skip-young"
    }));
    assert!(clean.exists(), "--dry-run removed a tree");

    let age_guarded = json(&sandbox.run(&[
        "worktree",
        "prune",
        "--repo",
        repo,
        "--older-than",
        "9999",
        "--dry-run",
        "--json",
    ]));
    assert!(
        !age_guarded["actions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|action| action.as_str().unwrap().contains("clean-merged")),
        "older-than ignored: {}",
        age_guarded["actions"]
    );
    assert!(clean.exists());

    let pruned = json(&sandbox.run(&["worktree", "prune", "--repo", repo, "--json"]));
    assert_eq!(pruned["dry_run"], false);
    assert!(!clean.exists(), "clean merged tree was not removed");
    assert!(dirty.exists());
    assert!(unpushed.exists());
    assert!(sandbox.repo.join(".worktrees/t_abcdef").exists());
    let after = json(&sandbox.run(&["worktree", "list", "--repo", repo, "--json"]));
    assert!(
        !after["branches"]
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["name"] == "feature/stale"),
        "stale merged branch survived prune: {after}"
    );
    assert!(after["external_trees"]
        .as_array()
        .unwrap()
        .iter()
        .all(|record| !same_test_path(record["path"].as_str().unwrap(), &external_missing)));

    let _trees_only_clean = sandbox.add_tree("trees-only-clean", "feature/treesonly");
    git(&sandbox.repo, &["branch", "feature/branchesonly"]);
    let branches_only = json(&sandbox.run(&[
        "worktree",
        "prune",
        "--repo",
        repo,
        "--branches-only",
        "--json",
    ]));
    let branch_actions = branches_only["actions"].as_array().unwrap();
    assert!(branch_actions.iter().any(|action| {
        action
            .as_str()
            .unwrap()
            .starts_with("deleted branch feature/branchesonly")
    }));
    assert!(
        !branch_actions
            .iter()
            .any(|action| action.as_str().unwrap().contains("trees-only-clean")),
        "branches-only touched a tree: {branch_actions:?}"
    );
    assert!(sandbox.repo.join(".worktrees/trees-only-clean").exists());

    let trees_only = json(&sandbox.run(&[
        "worktree",
        "prune",
        "--repo",
        repo,
        "--trees-only",
        "--json",
    ]));
    let tree_actions = trees_only["actions"].as_array().unwrap();
    assert!(tree_actions.iter().any(|action| {
        action
            .as_str()
            .unwrap()
            .starts_with("removed trees-only-clean")
    }));
    assert!(!sandbox.repo.join(".worktrees/trees-only-clean").exists());
}

#[test]
fn worktree_sweep_archives_and_restore_recovers_tree() {
    let sandbox = Sandbox::new("archive-restore");
    let repo = sandbox.repo_str();
    let tree = sandbox.add_tree("archived-tree", "feature/archived");
    write(&tree.join("README.md"), "changed tracked content\n");
    write(&tree.join("stage.txt"), "staged content\n");
    git(&tree, &["add", "stage.txt"]);
    write(&tree.join("notes.txt"), "untracked content\n");

    let admin = sandbox.repo.join(".git/worktrees/archived-tree");
    for path in [
        tree.join("README.md"),
        tree.join("stage.txt"),
        tree.join("notes.txt"),
        tree.clone(),
        admin.join("HEAD"),
        admin.join("logs/HEAD"),
    ] {
        if path.exists() {
            touch_old(&path, 4);
        }
    }

    let output = sandbox.run(&["worktree", "prune", "--repo", repo]);
    let text = success(&output);
    assert!(
        text.contains("archived + removed → refs/hermes/archive/archived-tree"),
        "prune output did not report the archive: {text}"
    );
    assert!(text.contains("1 action(s) done."), "prune output: {text}");
    assert!(!tree.exists(), "archived tree was not removed");
    assert!(
        !git(&sandbox.repo, &["branch", "--list", "feature/archived"]).contains("feature/archived"),
        "archived branch should be deleted when it is not published"
    );

    let listed = json(&sandbox.run(&["worktree", "list", "--repo", repo, "--json"]));
    let archives = listed["archives"].as_array().unwrap();
    let archive = archives
        .iter()
        .find(|archive| archive["name"] == "archived-tree")
        .unwrap_or_else(|| panic!("archive missing: {listed}"));
    assert_eq!(archive["ref"], "refs/hermes/archive/archived-tree");
    assert_eq!(archive["meta"]["branch"], "feature/archived");
    assert!(archive["meta"]["path"]
        .as_str()
        .unwrap()
        .ends_with("archived-tree"));

    let restored = sandbox.root.join("restored-tree");
    let output = sandbox.run(&[
        "worktree",
        "restore",
        "archived-tree",
        "--repo",
        repo,
        "--path",
        restored.to_str().unwrap(),
    ]);
    let restore_text = success(&output);
    assert!(
        restore_text.contains(&format!(
            "✓ Restored refs/hermes/archive/archived-tree → {}",
            restored.to_str().unwrap()
        )),
        "restore output: {restore_text}"
    );
    assert!(
        restore_text.contains("  Branch: feature/archived"),
        "restore output: {restore_text}"
    );
    assert_eq!(
        fs::read_to_string(restored.join("README.md")).unwrap(),
        "changed tracked content\n"
    );
    assert_eq!(
        fs::read_to_string(restored.join("stage.txt")).unwrap(),
        "staged content\n"
    );
    assert_eq!(
        fs::read_to_string(restored.join("notes.txt")).unwrap(),
        "untracked content\n"
    );
    let staged = git(&restored, &["status", "--porcelain", "--", "stage.txt"]);
    assert!(
        staged.starts_with("A  stage.txt"),
        "restored staged state was not preserved: {staged:?}"
    );
    let untracked = git(&restored, &["status", "--porcelain", "--", "notes.txt"]);
    assert!(
        untracked.starts_with("?? notes.txt"),
        "restored untracked file status: {untracked:?}"
    );

    let unknown = sandbox.run(&["worktree", "restore", "does-not-exist", "--repo", repo]);
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        stderr(&unknown).contains("✗ no archive named does-not-exist"),
        "stderr: {}",
        stderr(&unknown)
    );
}

#[test]
fn worktree_errors_match_oracle_text() {
    let sandbox = Sandbox::new("errors");
    let repo = sandbox.repo_str();

    let missing_name = sandbox.run(&["worktree", "restore", "--repo", repo]);
    assert_eq!(missing_name.status.code(), Some(1));
    assert!(
        stderr(&missing_name).contains("Usage: hermex worktree restore <name> [--path DIR]"),
        "stderr: {}",
        stderr(&missing_name)
    );

    let negative = sandbox.run(&["worktree", "prune", "--repo", repo, "--older-than", "-1"]);
    assert_eq!(negative.status.code(), Some(1));
    assert!(
        stderr(&negative).contains("--older-than must be a non-negative number of days."),
        "stderr: {}",
        stderr(&negative)
    );

    let outside = sandbox.root.join("not-a-repo");
    fs::create_dir_all(&outside).unwrap();
    let not_repo = sandbox.run_in(&outside, &["worktree", "list"]);
    assert_eq!(not_repo.status.code(), Some(1));
    assert!(
        stderr(&not_repo).contains("Not inside a git repository (or pass --repo <path>)."),
        "stderr: {}",
        stderr(&not_repo)
    );

    let emergency = sandbox.run(&[
        "worktree",
        "prune",
        "--repo",
        repo,
        "--emergency",
        "--branches-only",
    ]);
    assert_eq!(emergency.status.code(), Some(1));
    assert!(
        stderr(&emergency).contains(
            "--branches-only leaves worktrees alone and --emergency removes them; nothing was done. \
             Run `hermex worktree prune --emergency` or `hermex worktree prune --branches-only`."
        ),
        "stderr: {}",
        stderr(&emergency)
    );
}

#[test]
fn worktree_emergency_reclaims_dependencies() {
    let sandbox = Sandbox::new("emergency");
    let repo = sandbox.repo_str();
    let tree = sandbox.add_tree("deps-tree", "feature/deps");
    write(&tree.join("node_modules/pkg/index.js"), &"x".repeat(2048));

    let dry = success(&sandbox.run(&[
        "worktree",
        "prune",
        "--repo",
        repo,
        "--emergency",
        "--dry-run",
    ]));
    assert!(
        dry.contains("reinstallable dependency folders of idle worktrees"),
        "{dry}"
    );
    assert!(
        dry.contains("would delete deps-tree/node_modules ("),
        "{dry}"
    );
    assert!(tree.join("node_modules").exists());

    let real = success(&sandbox.run(&["worktree", "prune", "--repo", repo, "--emergency"]));
    assert!(real.contains("deleted deps-tree/node_modules"), "{real}");
    assert!(!tree.join("node_modules").exists());
    assert!(
        (!tree.exists()),
        "emergency sweep should remove the clean idle tree"
    );
}

#[test]
fn worktree_space_shortfall_messages() {
    let sandbox = Sandbox::new("space");
    let huge_floor = 1_000_000_000_u64.saturating_mul(1024 * 1024 * 1024);
    let shortfall = worktree_space_shortfall(&sandbox.repo, "HEAD", huge_floor)
        .expect("huge floor must shortfall");
    assert!(shortfall.free_bytes < shortfall.need_bytes);
    let summary = shortfall_summary(&shortfall);
    assert!(
        summary.starts_with("Not creating a worktree: "),
        "{summary}"
    );
    assert!(
        summary.contains("free so sessions and tools can still write."),
        "{summary}"
    );
    let message = shortfall_message(&shortfall, "run hermes without -w");
    assert!(message.contains("To get past this:"), "{message}");
    assert!(
        message.contains("hermex worktree prune --emergency"),
        "{message}"
    );
    assert!(
        message.contains("hermex config set worktree_min_free_gb 0"),
        "{message}"
    );
    assert!(message.contains("or run hermes without -w"), "{message}");
    assert!(worktree_space_shortfall(&sandbox.repo, "HEAD", 0).is_none());

    assert_eq!(format_size(0), "0 MB");
    assert_eq!(format_size(500 * 1024 * 1024), "500 MB");
    assert_eq!(format_size(1024 * 1024 * 1024), "1 GB");
    assert_eq!(format_size(2 * 1024 * 1024 * 1024), "2 GB");
    assert_eq!(format_size(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");

    let home_dir = sandbox.root.join("profile-space");
    fs::create_dir_all(&home_dir).unwrap();
    write(&home_dir.join("config.yaml"), "worktree_min_free_gb: 0\n");
    let home =
        ProfileHome::resolve_from(None, Some(home_dir.clone().into_os_string()), None).unwrap();
    assert_eq!(configured_min_free_bytes(&home, false), 0);
    write(
        &home_dir.join("config.yaml"),
        "worktree_min_free_gb: not-a-number\n",
    );
    assert_eq!(
        configured_min_free_bytes(&home, false),
        2 * 1024 * 1024 * 1024
    );
}

#[test]
fn import_record_protects_only_local_import_state_inside_backups() {
    let sandbox = Sandbox::new("import-record-paths");
    let home = &sandbox.home;
    for protected in [
        "backups/imports.json",
        "backups/IMPORTS.JSON",
        "backups/imports.lock",
        "backups/.transfer-unfinished",
    ] {
        assert!(
            import_record::protected_destination(&home.join(protected)),
            "{protected} must be protected"
        );
    }
    for ordinary in [
        "imports.json",
        "backups/other.json",
        "backups/imports.json.bak",
        "imports/imports.json",
    ] {
        assert!(
            !import_record::protected_destination(&home.join(ordinary)),
            "{ordinary} must stay restorable"
        );
    }
    assert!(import_record::protected_destination(Path::new(
        "backups/imports.json"
    )));
    assert!(!import_record::protected_destination(Path::new(
        "other/imports.json"
    )));
}

#[test]
fn import_record_parse_matches_upstream_defaults_and_rejects_bad_shapes() {
    let legacy: Value = serde_json::from_str(r#"{"pid":2000000000}"#).unwrap();
    let legacy = ImportEntry::parse(&legacy).expect("legacy record parses");
    assert!(legacy.plain_restore_started, "older records assume writes");
    assert!(!legacy.keep_host);
    assert!(legacy.may_replace());
    assert!(!legacy.finished());
    assert_eq!(legacy.undo_archive, None);

    let legacy_keep_host: Value =
        serde_json::from_str(r#"{"pid":2000000000,"keep_host":true}"#).unwrap();
    let legacy_keep_host = ImportEntry::parse(&legacy_keep_host).expect("legacy keep-host parses");
    assert!(legacy_keep_host.plain_restore_started);
    assert!(
        !legacy_keep_host.may_replace(),
        "a keep-host record without an undo point never reached the write phase"
    );

    let finished: Value = serde_json::from_str(
        r#"{"action_id":"a1","pid":10,"exit_code":0,"plain_restore_started":false,"undo_archive":"/tmp/u.zip"}"#,
    )
    .unwrap();
    let finished = ImportEntry::parse(&finished).expect("finished record parses");
    assert!(finished.finished());
    assert!(!finished.live());
    assert!(!finished.may_replace());
    let status = finished.status();
    assert_eq!(status["action_id"], "a1");
    assert_eq!(status["running"], false);
    assert_eq!(status["interrupted"], false);
    assert_eq!(status["exit_code"], 0);
    assert_eq!(status["undo_archive"], "/tmp/u.zip");

    for raw in [
        r#"{"pid":"10"}"#,
        r#"{"pid":10,"source":5}"#,
        r#"{"pid":10,"undo_archive":5}"#,
        r#"{"keep_host":true}"#,
    ] {
        let raw: Value = serde_json::from_str(raw).unwrap();
        assert!(ImportEntry::parse(&raw).is_none(), "{raw} must be rejected");
    }
}

#[test]
fn import_record_keeps_live_entries_and_tracks_own_restore_state() {
    let sandbox = Sandbox::new("import-record-state");
    let home = &sandbox.home;
    let pid = std::process::id() as i64;
    let mut entries = Vec::new();
    for index in 0..25 {
        entries.push(serde_json::json!({
            "action_id": format!("old-{index}"),
            "pid": if index == 0 { pid } else { 2_000_000_000_i64 + index },
            "start_time": null,
            "keep_host": false,
            "undo_archive": null,
            "exit_code": if index == 0 { Value::Null } else { Value::from(0) },
            "source": null,
            "plain_restore_started": true,
        }));
    }
    write(
        &home.join("backups/imports.json"),
        &serde_json::to_string(&entries).unwrap(),
    );
    import_record::register_child(home, "new", pid, true).expect("register child");
    let read = import_record::read_record(home);
    assert_eq!(
        read.len(),
        21,
        "one live old entry survives the keep window"
    );
    assert_eq!(read[0].action_id.as_deref(), Some("old-0"));
    assert_eq!(read.last().unwrap().action_id.as_deref(), Some("new"));
    assert!(read
        .iter()
        .all(|entry| entry.action_id.as_deref() != Some("old-5")));
    assert_eq!(
        import_record::running(home).unwrap().action_id.as_deref(),
        Some("new")
    );
    assert_eq!(import_record::find(home, "old-0").unwrap().pid, pid);

    let own = import_record::find(home, "new").unwrap();
    assert!(!own.plain_restore_started);
    import_record::record_plain_restore_start(home).expect("record restore start");
    let undo = home.join("backups/undo.zip");
    import_record::record_undo_point(home, &undo, Path::new("/tmp/source.zip"))
        .expect("record undo point");
    let updated = import_record::find(home, "new").unwrap();
    assert!(updated.plain_restore_started);
    assert_eq!(updated.undo_archive.as_deref(), undo.to_str());
    assert_eq!(updated.source.as_deref(), Some("/tmp/source.zip"));
    assert_eq!(
        import_record::find(home, "old-0").unwrap().undo_archive,
        None,
        "another process's entry is untouched"
    );
}

#[test]
fn import_record_undo_superseded_follows_latest_replacement_and_unfinished_marker() {
    let sandbox = Sandbox::new("import-record-superseded");
    let home = &sandbox.home;
    let old_undo = home.join("backups/pre-transfer-old.zip");
    let latest_undo = home.join("backups/pre-transfer-new.zip");
    let write_entries = |entries: Value| {
        write(
            &home.join("backups/imports.json"),
            &serde_json::to_string(&entries).unwrap(),
        );
    };
    write_entries(serde_json::json!([
        {"pid": 2_000_000_001_u64, "keep_host": true, "undo_archive": &old_undo, "exit_code": 0},
        {"pid": 2_000_000_002_u64, "keep_host": true, "undo_archive": &latest_undo, "exit_code": 0},
    ]));
    assert!(import_record::undo_superseded(
        home,
        old_undo.to_str().unwrap()
    ));
    assert!(!import_record::undo_superseded(
        home,
        latest_undo.to_str().unwrap()
    ));
    assert!(!import_record::undo_superseded(
        home,
        home.join("backups/never-taken.zip").to_str().unwrap()
    ));

    write_entries(serde_json::json!([
        {"pid": 2_000_000_003_u64, "keep_host": true, "undo_archive": &old_undo, "exit_code": 0},
        {"pid": 2_000_000_004_u64, "keep_host": true, "undo_archive": &latest_undo,
         "source": &old_undo, "exit_code": 1},
    ]));
    let marker = home.join("backups/.transfer-unfinished");
    write(&marker, latest_undo.to_str().unwrap());
    assert!(
        !import_record::undo_superseded(home, old_undo.to_str().unwrap()),
        "a retry continuing the same unfinished undo point does not supersede it"
    );
    write(&marker, old_undo.to_str().unwrap());
    assert!(
        import_record::undo_superseded(home, old_undo.to_str().unwrap()),
        "a new unfinished undo point supersedes the old one"
    );
    fs::remove_file(&marker).unwrap();
    assert!(
        import_record::undo_superseded(home, old_undo.to_str().unwrap()),
        "a missing marker leaves the stopped import superseded"
    );
}
