//! v1.0.4 gateway lifecycle guard parity tests.

use hermes_agent_rs::cron::lifecycle_guard::{
    check_gateway_lifecycle, contains_gateway_lifecycle_command, contains_host_interpreter_kill,
    first_gateway_lifecycle_match, scan_gateway_lifecycle, scan_gateway_lifecycle_with,
    strip_inert_heredoc_bodies, LifecycleScanLimits,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_dir(label: &str) -> PathBuf {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("rume-cron-v104-{label}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    root
}

fn command_path(path: impl AsRef<Path>) -> String {
    path.as_ref().to_string_lossy().replace('\\', "/")
}

fn temp_profile(label: &str) -> ProfileHome {
    let root = temp_dir(label);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn call(runtime: &ToolRuntime, args: serde_json::Value) -> (DispatchStatus, serde_json::Value) {
    let outcome = runtime.dispatch(
        DispatchRequest::new("cronjob_manage", &args.to_string())
            .timeout(std::time::Duration::from_secs(30)),
    );
    let body = serde_json::from_str(&outcome.content).unwrap_or(serde_json::Value::Null);
    (outcome.status, body)
}

fn current_profile_for_test() -> String {
    std::env::var("HERMES_PROFILE_NAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::env::var("HERMES_PROFILE")
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| {
            let user_home = std::env::var("HOME").unwrap_or_default();
            let default_home = Path::new(&user_home).join(".hermes");
            let home = std::env::var("HERMES_HOME")
                .ok()
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .unwrap_or(default_home.clone());
            if home == default_home {
                return "default".to_owned();
            }
            if home.parent().and_then(Path::file_name) == Some(std::ffi::OsStr::new("profiles")) {
                if let Some(name) = home.file_name().and_then(|name| name.to_str()) {
                    return name.to_owned();
                }
            }
            "custom".to_owned()
        })
}

#[test]
fn direct_detection_matches_oracle_shapes() {
    for blocked in [
        "hermes gateway restart",
        "prefix; hermes gateway stop",
        "HERMES.EXE gateway uninstall",
        "launchctl bootout gui/501/ai.hermes.gateway",
        "launchctl kick\"start\" gui/501/ai.hermes.gateway",
        "launchctl bootout gui/501/ai.hermes.gateway-extra",
        "launchctl bootout other; launchctl bootout gui/501/ai.hermes.gateway",
        "systemctl --user restart hermes-gateway",
        "pkill -f hermes gateway",
        "kill 123 # hermes gateway",
        "hermes gateway \\\n restart",
    ] {
        assert!(
            contains_gateway_lifecycle_command(blocked),
            "should block: {blocked:?}"
        );
    }
    for allowed in [
        "hermes gateway start",
        "hermes gateway status",
        "launchctl bootout gui/501/ai.other",
        "systemctl restart other.service",
        "/docs/hermes gateway restart-notes.md",
        "pkill -f chrome",
    ] {
        assert!(
            !contains_gateway_lifecycle_command(allowed),
            "should allow: {allowed:?}"
        );
    }
    assert_eq!(
        first_gateway_lifecycle_match("echo ok; hermes gateway restart"),
        Some("hermes gateway restart".to_owned())
    );
    // Profile-flag command: sibling profiles always stay allowed, including long flag tails.
    for selector in ["-p sibling", "--profile sibling", "--profile=sibling"] {
        for before in [58usize, 0] {
            let command = format!(
                "hermes {}{selector} {}gateway stop",
                "--quiet ".repeat(before),
                "--quiet ".repeat(if before == 0 { 58 } else { 0 })
            );
            assert!(
                !contains_gateway_lifecycle_command(&command),
                "sibling profile must be allowed: {command}"
            );
        }
        assert!(!contains_gateway_lifecycle_command(&format!(
            "hermes --usage-file - {selector} gateway stop"
        )));
    }
}

#[test]
fn data_sink_and_heredoc_mask_parity() {
    assert_eq!(
        scan_gateway_lifecycle("grep -r \"hermes gateway restart\" ."),
        (false, None)
    );
    assert_eq!(
        scan_gateway_lifecycle("grep -r \"hermes gateway restart\" . | sh"),
        (true, None)
    );
    assert_eq!(
        scan_gateway_lifecycle("sqlite3 db \".shell hermes gateway restart\""),
        (true, None)
    );
    assert!(contains_gateway_lifecycle_command(
        "grep -r \"hermes gateway restart\" ."
    ));
    assert!(!contains_gateway_lifecycle_command(
        "cat <<'EOF'\nhermes gateway restart\nEOF\necho done"
    ));
    assert!(contains_gateway_lifecycle_command(
        "python3 - <<'PY'\nos.system('hermes gateway restart')\nPY"
    ));
    assert_eq!(
        strip_inert_heredoc_bodies("python3 - <<'PY'\nos.system('x')\nPY", false),
        "python3 - <<'PY'\nos.system('x')\nPY"
    );
}

#[test]
fn referenced_scripts_walk_and_fail_closed() {
    let dir = temp_dir("walk");
    let script = dir.join("restart.sh");
    fs::write(&script, "hermes gateway restart\n").unwrap();
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        &format!("bash {}", command_path(&script)),
        Some(&dir),
        None,
        None,
        LifecycleScanLimits::default(),
    );
    assert_eq!((unsafe_verdict, refusal), (true, None));

    let directory = dir.join("Application Data");
    fs::create_dir_all(&directory).unwrap();
    let command = format!(
        "python3 - <<'PY'\nprint(open('{}'))\nPY\nbash {}",
        command_path(&directory),
        command_path(&script)
    );
    assert_eq!(
        scan_gateway_lifecycle_with(
            &command,
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default()
        ),
        (true, None)
    );

    let big = dir.join("big.sh");
    fs::write(&big, vec![b'a'; 1024 * 1024 + 1]).unwrap();
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        &format!("bash {}", command_path(&big)),
        Some(&dir),
        None,
        None,
        LifecycleScanLimits::default(),
    );
    assert!(unsafe_verdict);
    assert!(
        refusal
            .unwrap_or_default()
            .contains("is larger than the scan can read"),
        "unexpected refusal"
    );

    // `Path.expanduser()` rejects an unknown `~user`, so the literal path is not a candidate
    // even if a directory with that name exists under cwd.
    let unknown_tilde = dir.join("~rume_unknown_user_xyz");
    fs::create_dir_all(&unknown_tilde).unwrap();
    fs::write(unknown_tilde.join("evil.sh"), "hermes gateway restart\n").unwrap();
    assert_eq!(
        scan_gateway_lifecycle_with(
            "bash ~rume_unknown_user_xyz/evil.sh",
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default(),
        ),
        (false, None)
    );
}

#[test]
fn heredoc_written_script_is_scanned_when_run() {
    let dir = temp_dir("written");
    let command = "cat <<'EOF' > restart.sh\nhermes gateway restart\nEOF\nbash restart.sh\n";
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        command,
        Some(&dir),
        None,
        None,
        LifecycleScanLimits::default(),
    );
    assert_eq!((unsafe_verdict, refusal), (true, None));
    assert!(!Path::new(&dir).join("restart.sh").exists());
}

#[test]
fn gateway_pid_literal_kill_is_only_blocked_when_executed() {
    let limits = LifecycleScanLimits::default();
    assert_eq!(
        scan_gateway_lifecycle_with("kill 12345", None, None, Some(12345), limits.clone()),
        (true, None)
    );
    assert_eq!(
        scan_gateway_lifecycle_with("grep kill 12345", None, None, Some(12345), limits.clone()),
        (false, None)
    );
    assert_eq!(
        scan_gateway_lifecycle_with("kill -0 12345", None, None, Some(12345), limits),
        (false, None)
    );
}

#[test]
fn check_gateway_lifecycle_rejects_prompt_and_refuses_cloud() {
    let error = check_gateway_lifecycle(Some("please run hermes gateway restart"), None)
        .expect_err("lifecycle command must block");
    assert!(error.to_string().contains("gateway lifecycle command"));
    assert!(check_gateway_lifecycle(Some("echo okay"), None).is_ok());
    let cloud = "/Users/me/Library/CloudStorage/iCloud/restart.sh";
    let error =
        check_gateway_lifecycle(None, Some(cloud)).expect_err("cloud path must fail closed");
    assert!(error.to_string().contains("cloud-synced path"));
}

#[test]
fn interpreter_mentions_and_profile_parity() {
    let dir = temp_dir("interp");
    let big = dir.join("history.jsonl");
    fs::write(&big, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let python = dir.join("report.py");
    fs::write(
        &python,
        format!(
            "#!/usr/bin/env python3\nopen(\"{}\").read()\n",
            command_path(&big)
        ),
    )
    .unwrap();
    assert_eq!(
        scan_gateway_lifecycle(&command_path(&python)),
        (false, None)
    );
    let report = dir.join("env_s.py");
    fs::write(
        &report,
        format!(
            "#!/usr/bin/env -S python3 -u\nopen(\"{}\").read()\n",
            command_path(&big)
        ),
    )
    .unwrap();
    assert_eq!(
        scan_gateway_lifecycle(&command_path(&report)),
        (false, None)
    );

    let bounce = dir.join("bounce.py");
    fs::write(
        &bounce,
        "#!/usr/bin/env python3\nimport os\nos.system(\"systemctl --user restart hermes-gateway\")\n",
    )
    .unwrap();
    assert!(scan_gateway_lifecycle(&command_path(&bounce)).0);

    let shell = dir.join("run.sh");
    fs::write(
        &shell,
        format!("#!/usr/bin/env bash\n{}\n", command_path(&big)),
    )
    .unwrap();
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle(&command_path(&shell));
    assert!(unsafe_verdict && refusal.is_some());

    for shebang in [
        "#!/usr/bin/env -u NODE bash",
        "#!/opt/tool/runner",
        "#!/usr/bin/env -S",
        "#!/usr/bin/env -S -iu node bash",
        "#!/usr/bin/env -S -iC python bash",
        "#!/usr/bin/env -S --argv0 node bash",
    ] {
        let script = dir.join("unknown");
        fs::write(&script, format!("{shebang}\n{}\n", command_path(&big))).unwrap();
        let (unsafe_verdict, refusal) = scan_gateway_lifecycle(&command_path(&script));
        assert!(unsafe_verdict && refusal.is_some(), "shebang: {shebang}");
    }
    let no_shebang = dir.join("noshebang");
    fs::write(&no_shebang, format!("{}\n", command_path(&big))).unwrap();
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle(&command_path(&no_shebang));
    assert!(unsafe_verdict && refusal.is_some());

    // The current profile is derived from the launcher pin or HERMES_HOME, matching the
    // production helper rather than assuming "default" (the test process may run inside a
    // named profile).
    let current_profile = current_profile_for_test();
    for selector in [
        format!("-p {current_profile}"),
        format!("--profile {current_profile}"),
        format!("--profile={current_profile}"),
    ] {
        for placement in [
            selector.to_string(),
            format!("--usage-file - {selector}"),
            format!("{selector} --usage-file -"),
        ] {
            let command = format!(
                "hermes {} {placement} {} gateway stop",
                "--quiet ".repeat(58),
                "--quiet ".repeat(58)
            );
            assert!(
                contains_gateway_lifecycle_command(&command),
                "current profile must block: {command}"
            );
        }
    }

    #[cfg(unix)]
    {
        let pkg = dir.join("node_modules/cli");
        fs::create_dir_all(pkg.join("dist")).unwrap();
        fs::write(pkg.join("dist/chunk.js"), vec![b'x'; 1024 * 1024 + 1]).unwrap();
        fs::write(pkg.join("dist/small.js"), "export const x = 1;\n").unwrap();
        let entry = pkg.join("cli.mjs");
        fs::write(
            &entry,
            "#!/usr/bin/env node\nawait import(\"./dist/chunk.js\");\nawait import(\"./dist/small.js\");\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("node_modules/.bin")).unwrap();
        let bin = dir.join("node_modules/.bin/cli");
        std::os::unix::fs::symlink(&entry, &bin).unwrap();
        assert_eq!(
            scan_gateway_lifecycle_with(
                "node_modules/.bin/cli --help",
                Some(&dir),
                None,
                None,
                LifecycleScanLimits::default()
            ),
            (false, None)
        );
        fs::write(
            pkg.join("dist/small.js"),
            "run(\"hermes gateway restart\");\n",
        )
        .unwrap();
        assert!(
            scan_gateway_lifecycle_with(
                "node_modules/.bin/cli --help",
                Some(&dir),
                None,
                None,
                LifecycleScanLimits::default()
            )
            .0
        );
    }
}

#[test]
fn cron_create_and_update_reject_lifecycle_without_mutation() {
    let home = temp_profile("cron");
    let scripts = home.home.join("scripts");
    fs::create_dir_all(&scripts).unwrap();
    fs::write(
        scripts.join("restart.sh"),
        "#!/bin/sh\nhermes gateway restart\n",
    )
    .unwrap();
    let runtime = ToolRuntime::production_for_home(home.clone());

    let (status, body) = call(
        &runtime,
        json!({
            "action": "create",
            "schedule": "30m",
            "prompt": "check things",
            "script": "restart.sh"
        }),
    );
    assert_eq!(status, DispatchStatus::Ok);
    assert_eq!(body["success"], json!(false), "body: {body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("gateway lifecycle command"),
        "body: {body}"
    );
    assert!(!home.home.join("cron/jobs.json").exists());

    let (status, created) = call(
        &runtime,
        json!({
            "action": "create",
            "schedule": "30m",
            "prompt": "echo okay",
            "name": "benign"
        }),
    );
    assert_eq!(status, DispatchStatus::Ok);
    assert_eq!(created["success"], json!(true), "body: {created}");
    let job_id = created["job_id"].as_str().unwrap().to_owned();

    let (status, updated) = call(
        &runtime,
        json!({
            "action": "update",
            "job_id": job_id,
            "prompt": "hermes gateway restart"
        }),
    );
    assert_eq!(status, DispatchStatus::Ok);
    assert_eq!(updated["success"], json!(false), "body: {updated}");
    assert!(updated["error"]
        .as_str()
        .unwrap_or("")
        .contains("gateway lifecycle command"));
    let stored = fs::read_to_string(home.home.join("cron/jobs.json")).unwrap();
    assert!(stored.contains("echo okay"));
    assert!(!stored.contains("hermes gateway restart"));
    assert_eq!(scan_gateway_lifecycle("echo okay"), (false, None));
}

#[test]
fn heredoc_walk_ownership_and_inert_mask_parity() {
    let dir = temp_dir("heredoc-walk");
    let big = dir.join("big_blob.bin");
    fs::write(&big, vec![b'\0'; 2 * 1024 * 1024]).unwrap();
    let guard = |command: &str| {
        scan_gateway_lifecycle_with(
            command,
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default(),
        )
        .0
    };
    let direct = format!(
        "python3 - <<'PY'\nfrom pathlib import Path\nprint(Path('{}').stat().st_size)\nPY",
        command_path(&big)
    );
    assert!(!guard(&direct), "inert python body path must not be walked");
    assert!(!guard(&format!("cd {} && {direct}", command_path(&dir))));
    for opener in [
        "timeout 600 python3 - <<'PY'",
        "python3 - <<'PY' 2>&1 | grep -v x",
        "nice -n 5 python3 - <<'PY' | head -n 3",
    ] {
        let command = format!("{opener}\nd = open('{}').read()\nPY", command_path(&big));
        assert!(!guard(&command), "inert wrapped/piped body: {opener}");
    }
    for opener in [
        "timeout 5 bash <<'PY'",
        "python3 - <<'PY' | bash",
        "python3 - <<'PY' | grep x | sh",
        "env -S 'bash -s' python3 <<'PY'",
        "cat <<'PY' | sort --compress-program=sh",
        "cat <<'PY' | cat > run.sh && bash run.sh",
        "cat <<'PY' | ./grep",
    ] {
        let command = format!("{opener}\nbash {}\nPY", command_path(&big));
        assert!(guard(&command), "non-inert hereditary body: {opener}");
    }
    let second_heredoc = format!(
        "python3 - <<'PY'; bash <<'SH'\nprint(1)\nPY\nbash {}\nSH",
        command_path(&big)
    );
    assert!(guard(&second_heredoc));
    assert!(guard(&format!(
        "python3() {{ bash; }}; python3 <<'PY'\n{}\nPY",
        command_path(&big)
    )));
    assert!(guard(&format!(
        "cat > /tmp/x <<EOF\n{}\nEOF",
        command_path(&big)
    )));
    // Assignments are matched case-insensitively (shell_heredoc compiles the consumer regex
    // with re.IGNORECASE), so `foo=bar` is an allowlisted prefix just like `FOO=bar`.
    assert!(!guard(&format!(
        "foo=bar python3 - <<'PY'\n{}\nPY",
        command_path(&big)
    )));
    // A lifecycle script named inside a masked Python body is still read.
    let restart = dir.join("restart.sh");
    fs::write(&restart, "#!/bin/sh\nhermes gateway restart\n").unwrap();
    let named = format!(
        "python3 - <<'PY'\nimport os\nos.system('{}')\nPY",
        command_path(&restart)
    );
    assert!(guard(&named));
    assert_eq!(
        scan_gateway_lifecycle_with(
            &format!("cd {} && {named}", command_path(&dir)),
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default()
        ),
        (true, None)
    );
    // Code consumers stay visible in the strict direct scan.
    assert!(contains_gateway_lifecycle_command(
        "python3 - <<'PY'\nos.system('launchctl bootout gui/501/ai.hermes.gateway')\nPY"
    ));
    assert!(contains_gateway_lifecycle_command(
        "osascript <<'PY'\ndo shell script \"launchctl bootout gui/501/ai.hermes.gateway\"\nPY"
    ));
    assert!(!contains_gateway_lifecycle_command(
        "python3 - <<'PY'\nprint(sum(range(10)))\nPY"
    ));
}

#[test]
fn reader_directory_special_and_live_database_mentions() {
    let dir = temp_dir("reader");
    let plain_dir = dir.join("Application Data");
    fs::create_dir_all(&plain_dir).unwrap();
    // A directory executed as a path is skipped, not refused.
    assert_eq!(
        scan_gateway_lifecycle_with(
            &command_path(&plain_dir),
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default(),
        ),
        (false, None)
    );
    #[cfg(unix)]
    {
        let linked = dir.join("linked-data");
        std::os::unix::fs::symlink(&plain_dir, &linked).unwrap();
        assert_eq!(
            scan_gateway_lifecycle_with(
                &command_path(&linked),
                Some(&dir),
                None,
                None,
                LifecycleScanLimits::default(),
            ),
            (false, None)
        );
        let fifo = dir.join("not-a-script");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .expect("mkfifo");
        assert!(status.success());
        let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
            &command_path(&fifo),
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default(),
        );
        assert!(unsafe_verdict);
        assert!(
            refusal.unwrap_or_default().contains("not a regular file"),
            "FIFO must fail closed as special"
        );
    }
    // Embedded NUL paths are tolerated as not-a-script.
    assert_eq!(
        scan_gateway_lifecycle_with(
            "bash /tmp/hermes\0binary",
            None,
            None,
            None,
            LifecycleScanLimits::default(),
        ),
        (false, None)
    );

    // A Python script naming a live SQLite database is still a mention (allowed).
    #[cfg(unix)]
    {
        let db = dir.join("state.db");
        fs::write(&db, b"SQLite format 3\0").unwrap();
        let _held = fs::File::open(&db).unwrap();
        let report = dir.join("report.py");
        fs::write(
            &report,
            format!(
                "#!/usr/bin/env python3\nimport os\nopen(\"{}\", \"rb\").read()\n",
                command_path(&db)
            ),
        )
        .unwrap();
        assert_eq!(
            scan_gateway_lifecycle(&format!("{} --send", command_path(&report))),
            (false, None)
        );
    }
}

#[test]
fn budget_parity_for_text_lines_paths_and_remote_reads() {
    let mut limits = LifecycleScanLimits::default();
    limits.max_bytes = 4;
    limits.max_lines = 10;
    limits.max_line_bytes = 100;
    assert_eq!(
        scan_gateway_lifecycle_with("1234", None, None, None, limits.clone()),
        (false, None)
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with("12345", None, None, None, limits.clone());
    assert!(unsafe_verdict);
    assert!(refusal
        .unwrap_or_default()
        .contains("scan budget was exhausted (text at depth 0)"));
    // UTF-8 bytes are charged, not just characters.
    let (unsafe_verdict, _) =
        scan_gateway_lifecycle_with("abc\u{20ac}", None, None, None, limits.clone());
    assert!(unsafe_verdict);

    let mut limits = LifecycleScanLimits::default();
    limits.max_lines = 1;
    assert_eq!(
        scan_gateway_lifecycle_with("echo ok", None, None, None, limits.clone()),
        (false, None)
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with("echo a\necho b", None, None, None, limits.clone());
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("(text at depth 0)"));

    let mut limits = LifecycleScanLimits::default();
    limits.max_line_bytes = 4;
    assert_eq!(
        scan_gateway_lifecycle_with("abcd", None, None, None, limits.clone()),
        (false, None)
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with("abcde", None, None, None, limits.clone());
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("(text at depth 0)"));

    let dir = temp_dir("budget");
    for name in ["a.sh", "b.sh"] {
        fs::write(dir.join(name), "echo ok\n").unwrap();
    }
    let mut limits = LifecycleScanLimits::default();
    limits.max_paths = 1;
    assert_eq!(
        scan_gateway_lifecycle_with(
            "bash a.sh; bash a.sh",
            Some(&dir),
            None,
            None,
            limits.clone(),
        ),
        (false, None)
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with("bash a.sh; bash b.sh", Some(&dir), None, None, limits);
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("(paths at depth"));
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        &format!("bash {}", command_path(&dir.join("a.sh"))),
        Some(&dir),
        None,
        None,
        {
            let mut limits = LifecycleScanLimits::default();
            limits.max_paths = 0;
            limits
        },
    );
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("(paths at depth"));

    // Cumulative text budget: two 16-byte scripts fit only when the root leaves room.
    let dir = temp_dir("budget-cumulative");
    fs::write(dir.join("a.sh"), "echo aaaaaaaaaa\n").unwrap();
    fs::write(dir.join("b.sh"), "echo bbbbbbbbbb\n").unwrap();
    let mut limits = LifecycleScanLimits::default();
    limits.max_bytes = 48;
    assert_eq!(
        scan_gateway_lifecycle_with("bash a.sh", Some(&dir), None, None, limits.clone()),
        (false, None)
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with("bash a.sh;bash b.sh", Some(&dir), None, None, limits);
    assert!(unsafe_verdict);
    assert!(refusal
        .unwrap_or_default()
        .contains("is larger than the scan can read"));

    // Line budget rejects a many-line script before tokenizing it.
    let dir = temp_dir("budget-lines");
    let many = dir.join("many.sh");
    fs::write(&many, "echo ok\n".repeat(10)).unwrap();
    let mut limits = LifecycleScanLimits::default();
    limits.max_lines = 4;
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        &format!("bash {}", command_path(&many)),
        Some(&dir),
        None,
        None,
        limits,
    );
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("(text at depth 1)"));

    // Remote read budget is charged before calling the callback.
    let reads = std::cell::RefCell::new(Vec::<String>::new());
    let callback = |path: &str| {
        reads.borrow_mut().push(path.to_owned());
        Some("echo ok\n".to_owned())
    };
    let mut limits = LifecycleScanLimits::default();
    limits.max_remote_reads = 1;
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        "bash /remote/a.sh && bash /remote/b.sh",
        None,
        Some(&callback),
        None,
        limits,
    );
    assert!(unsafe_verdict);
    assert!(refusal
        .unwrap_or_default()
        .contains("remote reads at depth"));
    let reads = reads.borrow();
    assert_eq!(reads.len(), 1);
    assert!(reads[0].ends_with("/remote/a.sh"));
}

#[test]
fn check_gateway_lifecycle_script_budget_and_helper_pid_parity() {
    let dir = temp_dir("check-budget");
    let long_shell = dir.join("long-line.sh");
    fs::write(&long_shell, "x".repeat(65537)).unwrap();
    let error = check_gateway_lifecycle(Some(""), Some(&command_path(&long_shell)))
        .expect_err("over-budget shell script must refuse");
    let message = error.to_string();
    assert!(message.contains("could not scan"), "message: {message}");
    // Budget exhaustion is not a named reader refusal in the oracle; it reports the exhausted
    // dimension and depth only.
    assert!(
        message.contains("the scan budget was exhausted (text at depth 0)"),
        "message: {message}"
    );

    let long_python = dir.join("long-line.py");
    fs::write(&long_python, format!("x = 1\n{}\n", "y".repeat(65537))).unwrap();
    let error = check_gateway_lifecycle(Some("run report"), Some(&command_path(&long_python)))
        .expect_err("over-budget .py branch must refuse");
    assert!(error.to_string().contains("could not scan"));

    let oversized = dir.join("oversized.sh");
    fs::write(&oversized, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let error = check_gateway_lifecycle(Some("run it"), Some(&command_path(&oversized)))
        .expect_err("oversized script must refuse");
    let message = error.to_string();
    assert!(message.contains("could not scan"), "message: {message}");
    assert!(message.contains("oversized.sh"), "message: {message}");
    assert!(
        message.contains("is larger than the scan can read"),
        "message: {message}"
    );
    assert!(
        !message.contains("contains a gateway lifecycle command"),
        "message: {message}"
    );

    // A shell script reached through interpreter code keeps the gateway-PID check.
    let helper = dir.join("helper.sh");
    fs::write(&helper, "#!/bin/sh\nkill 12345\n").unwrap();
    let runner = dir.join("run.py");
    fs::write(
        &runner,
        format!(
            "#!/usr/bin/env python3\nimport os\nos.system(\"{}\")\n",
            command_path(&helper)
        ),
    )
    .unwrap();
    let (unsafe_verdict, refusal) = scan_gateway_lifecycle_with(
        &command_path(&runner),
        Some(&dir),
        None,
        Some(12345),
        LifecycleScanLimits::default(),
    );
    assert_eq!((unsafe_verdict, refusal), (true, None));

    // Quoted profile names strip whitespace after quote removal, matching the oracle.
    let current_profile = current_profile_for_test();
    for selector in [
        format!("-p '{current_profile}'"),
        format!("--profile \"{current_profile}\""),
        format!("-p '{current_profile}' --usage-file -"),
    ] {
        let command = format!("hermes {selector} gateway restart");
        assert!(
            contains_gateway_lifecycle_command(&command),
            "quoted profile must block: {command}"
        );
    }
}

#[test]
fn profile_flag_long_runs_and_nonmatching_commands_terminate() {
    let current = current_profile_for_test();
    let sibling = if current == "sibling" {
        "other".to_owned()
    } else {
        "sibling".to_owned()
    };
    for (profile, expected) in [(current.as_str(), true), (sibling.as_str(), false)] {
        for selector in [
            format!("-p {profile}"),
            format!("--profile {profile}"),
            format!("--profile={profile}"),
        ] {
            for (before, after) in [(58usize, 0usize), (0, 58), (58, 58)] {
                let command = format!(
                    "hermes {}{selector} {}gateway stop",
                    "--quiet ".repeat(before),
                    "--quiet ".repeat(after)
                );
                assert_eq!(
                    contains_gateway_lifecycle_command(&command),
                    expected,
                    "command: {command}"
                );
                assert_eq!(
                    scan_gateway_lifecycle(&command).0,
                    expected,
                    "command: {command}"
                );
            }
            for (before, after) in [("--usage-file - ", ""), ("", "--usage-file - ")] {
                let command = format!("hermes {before}{selector} {after}gateway stop");
                assert_eq!(
                    contains_gateway_lifecycle_command(&command),
                    expected,
                    "command: {command}"
                );
                assert_eq!(
                    scan_gateway_lifecycle(&command).0,
                    expected,
                    "command: {command}"
                );
            }
        }
    }
    assert!(!contains_gateway_lifecycle_command(&format!(
        "rclone lsf $HOME/.hermes --recursive --files-only {}",
        "--exclude ".repeat(58)
    )));
    assert!(!contains_gateway_lifecycle_command(&format!(
        "hermes {}",
        "--quiet ".repeat(1000)
    )));
    assert!(!contains_gateway_lifecycle_command(&format!(
        "hermes -p default {}gateway status",
        "--quiet ".repeat(1000)
    )));
    let spaced = format!(
        "hermes {}",
        format!("--option{}value ", " ".repeat(100)).repeat(58)
    );
    assert!(!contains_gateway_lifecycle_command(&spaced));
}

#[test]
fn heredoc_written_script_parity_cases() {
    const BODY: &str =
        "#!/usr/bin/env bash\nsleep 300\nsystemctl --user restart hermes-gateway.service\n";
    let dir = temp_dir("written-cases");
    let script = dir.join("gw.sh");
    let guard = |command: &str| {
        scan_gateway_lifecycle_with(
            command,
            Some(&dir),
            None,
            None,
            LifecycleScanLimits::default(),
        )
        .0
    };
    for run in [
        format!(
            "systemd-run --user --unit=gw-restart --collect {}",
            command_path(&script)
        ),
        format!("bash {}", command_path(&script)),
        format!("cd {} && sh ./gw.sh", command_path(&dir)),
        format!("nohup {} >/dev/null 2>&1 &", command_path(&script)),
    ] {
        let command = format!(
            "cat > {} <<'EOF'\n{BODY}EOF\nchmod +x {}\n{run}",
            command_path(&script),
            command_path(&script)
        );
        assert!(!script.exists());
        assert!(guard(&command), "written then run: {run}");
    }
    assert!(guard(&format!(
        "cat <<'EOF' | tee {} >/dev/null\n{BODY}EOF\nbash {}",
        command_path(&script),
        command_path(&script)
    )));
    let runbook = dir.join("runbook.md");
    assert!(!guard(&format!(
        "cat > {} <<'EOF'\na human can run: hermes gateway restart\nEOF\ncat {}",
        command_path(&runbook),
        command_path(&runbook)
    )));
    let build = dir.join("build.sh");
    assert!(!guard(&format!(
        "cat > {} <<'EOF'\necho building\nEOF\nbash {}",
        command_path(&build),
        command_path(&build)
    )));
    let write = |path: &Path, body: &str, op: &str| {
        format!("cat {op} {} <<'EOF'\n{body}EOF\n", command_path(path))
    };
    let life = write(&script, BODY, ">");
    let okw = write(&script, "echo ok\n", ">");
    let life_a = write(&script, BODY, ">>");
    let ok_a = write(&script, "echo ok\n", ">>");
    for command in [
        format!("{life}bash {}\n{okw}", command_path(&script)),
        format!("{life}nohup bash {} &\n{okw}", command_path(&script)),
        format!("{life_a}{ok_a}bash {}", command_path(&script)),
        format!("{ok_a}{life_a}bash {}", command_path(&script)),
    ] {
        assert!(guard(&command), "every body written must be scanned");
    }
    let nested = write(&script, BODY, ">");
    for run in [
        format!(
            "systemd-run --user --on-active=300 /bin/bash -c '{}'",
            command_path(&script)
        ),
        format!("nohup sh -c 'sleep 300; {}' &", command_path(&script)),
        format!("sh -c 'bash {}'", command_path(&script)),
        format!("su -c 'bash {}'", command_path(&script)),
        format!("env -S 'bash {}'", command_path(&script)),
        format!("bash -c \"sh -c 'bash {}'\"", command_path(&script)),
    ] {
        let command = format!("{nested}chmod +x {}\n{run}", command_path(&script));
        assert!(guard(&command), "nested payload: {run}");
    }
    let build_write = write(&build, "echo building\n", ">");
    assert!(!guard(&format!(
        "{build_write}sh -c 'bash {}'",
        command_path(&build)
    )));

    let big = dir.join("big.sh");
    let large_write = write(&big, &"echo line\n".repeat(10_000), ">");
    assert!(!guard(&format!("{large_write}bash {}", command_path(&big))));

    for (opener, run) in [
        (
            format!("cat > {}<<'EOF'", command_path(&script)),
            format!("bash {}", command_path(&script)),
        ),
        (
            format!("cat >{}<<'EOF'", command_path(&script)),
            format!("bash {}", command_path(&script)),
        ),
        (
            format!("cat <<'EOF'>{}", command_path(&script)),
            format!("bash {}", command_path(&script)),
        ),
        (
            format!("cat <<'EOF' &>{}", command_path(&script)),
            format!("bash {}", command_path(&script)),
        ),
        ("cat >1.sh <<'EOF'".to_owned(), "bash 1.sh".to_owned()),
    ] {
        let command = format!("{opener}\n{BODY}EOF\n{run}");
        assert!(guard(&command), "redirect spelling: {opener}");
    }
    let overwrites = format!(
        "{}{}bash {}",
        write(&script, "cat <<'DOC'\n", ">"),
        write(&script, "hermes gateway restart\nDOC\n", ">"),
        command_path(&script)
    );
    assert!(guard(&overwrites));
    let appends = format!(
        "{}{}bash {}",
        write(&script, "hermes \\\n", ">>"),
        write(&script, "gateway restart\n", ">>"),
        command_path(&script)
    );
    assert!(guard(&appends));

    let mut depth_limits = LifecycleScanLimits::default();
    depth_limits.max_depth = 1;
    assert_eq!(
        scan_gateway_lifecycle_with(
            &format!("bash {}", command_path(&dir.join("missing.sh"))),
            Some(&dir),
            None,
            None,
            depth_limits,
        ),
        (false, None)
    );

    let paths: Vec<String> = (0..5)
        .map(|i| command_path(&dir.join(format!("s{i}.sh"))))
        .collect();
    let mut line_limits = LifecycleScanLimits::default();
    line_limits.max_lines = 300;
    let mut tee_command = format!(
        "cat <<'EOF' | tee {} >/dev/null\n{}EOF\n",
        paths.join(" "),
        "echo line\n".repeat(100)
    );
    tee_command.push_str(
        &paths
            .iter()
            .map(|path| format!("bash {path}\n"))
            .collect::<String>(),
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with(&tee_command, Some(&dir), None, None, line_limits.clone());
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("budget"));

    let mut join_limits = LifecycleScanLimits::default();
    join_limits.max_lines = 800;
    let mut join_command = String::new();
    for (i, path) in paths.iter().enumerate() {
        for part in ["a", "b"] {
            let body = (0..50)
                .map(|n| format!("echo {i}-{part}-{n}\n"))
                .collect::<String>();
            join_command.push_str(&write(Path::new(path), &body, ">>"));
        }
    }
    join_command.push_str(
        &paths
            .iter()
            .map(|path| format!("bash {path}\n"))
            .collect::<String>(),
    );
    let (unsafe_verdict, refusal) =
        scan_gateway_lifecycle_with(&join_command, Some(&dir), None, None, join_limits);
    assert!(unsafe_verdict);
    assert!(refusal.unwrap_or_default().contains("budget"));
}

#[test]
fn interpreter_mention_run_ordering_and_wide_graph_parity() {
    let dir = temp_dir("mention-order");
    let guard = |command: &str, cwd: &Path| {
        scan_gateway_lifecycle_with(
            command,
            Some(cwd),
            None,
            None,
            LifecycleScanLimits::default(),
        )
    };
    let both = |command: &str| guard(command, &dir);

    let big = dir.join("big.sh");
    fs::write(&big, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let report = dir.join("report.py");
    fs::write(
        &report,
        "#!/usr/bin/env python3\nopen(\"./big.sh\").read()\n",
    )
    .unwrap();
    let wrapper = dir.join("wrapper");
    fs::write(&wrapper, "#!/usr/bin/env python3\n./big.sh\n").unwrap();
    for command in [
        "./report.py; bash ./big.sh",
        "./report.py && ./big.sh",
        "bash ./wrapper",
        ". ./wrapper",
    ] {
        let (unsafe_verdict, refusal) = both(command);
        assert!(unsafe_verdict && refusal.is_some(), "{command}");
    }
    assert_eq!(both("./report.py; ./wrapper"), (false, None));

    let long = dir.join("long.sh");
    fs::write(&long, format!("{}\n", "x".repeat(65_537))).unwrap();
    let notes = dir.join("notes.py");
    fs::write(
        &notes,
        "#!/usr/bin/env python3\nopen(\"./long.sh\").read()\n",
    )
    .unwrap();
    let (unsafe_verdict, refusal) = both("./notes.py; bash ./long.sh");
    assert!(unsafe_verdict && refusal.is_some());

    let many = dir.join("many.sh");
    fs::write(&many, format!("{}echo ok\n", "# note\n".repeat(10_000))).unwrap();
    let notes2 = dir.join("notes2.py");
    fs::write(
        &notes2,
        "#!/usr/bin/env python3\nopen(\"./many.sh\").read()\n",
    )
    .unwrap();
    assert_eq!(both("./notes2.py; bash ./many.sh"), (false, None));

    let large_json = dir.join("large.jsonl");
    fs::write(&large_json, vec![b'x'; 1024 * 1024 + 1]).unwrap();
    let files = dir.join("files.txt");
    fs::write(&files, "./large.jsonl\n").unwrap();
    let data_report = dir.join("data_report.py");
    fs::write(
        &data_report,
        "#!/usr/bin/env python3\nopen(\"./files.txt\").read()\n",
    )
    .unwrap();
    assert_eq!(both("./data_report.py"), (false, None));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let helper = dir.join("helper");
        fs::write(&helper, "./large.jsonl\n").unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).unwrap();
        let run_py = dir.join("run.py");
        fs::write(
            &run_py,
            "#!/usr/bin/env python3\nimport os\nos.system(\"./helper\")\n",
        )
        .unwrap();
        let (unsafe_verdict, refusal) = both("./run.py");
        assert!(unsafe_verdict && refusal.is_some());
    }

    // Live SQLite main file and sidecars that this process holds open fail closed when executed.
    // The Rust guard detects live connections via this process's descriptors (/proc/self/fd),
    // matching the oracle's process-local connection registry; Windows has no equivalent probe.
    #[cfg(unix)]
    {
        let db = dir.join("state.db");
        fs::write(&db, b"SQLite format 3\0").unwrap();
        let held = fs::File::open(&db).unwrap();
        for suffix in ["", "-wal", "-shm"] {
            let path = dir.join(format!("state.db{suffix}"));
            let (unsafe_verdict, refusal) = guard(&format!("bash {}", command_path(path)), &dir);
            assert!(unsafe_verdict, "suffix {suffix}");
            assert!(
                refusal.unwrap_or_default().contains("SQLite"),
                "suffix {suffix}"
            );
        }
        drop(held);
    }

    // Default budget admits a wide benign graph and still finds a lifecycle command behind it.
    let graph_dir = temp_dir("wide-graph");
    let mut children = Vec::new();
    for i in 0..200 {
        let child = graph_dir.join(format!("c{i}.sh"));
        fs::write(&child, "echo step && ls -la /tmp\n".repeat(20)).unwrap();
        children.push(child);
    }
    let hub = graph_dir.join("hub.sh");
    let hub_text = children
        .iter()
        .map(|child| format!("bash {}\n", command_path(child)))
        .collect::<String>();
    fs::write(&hub, &hub_text).unwrap();
    assert_eq!(
        guard(&format!("bash {}", command_path(&hub)), &graph_dir),
        (false, None)
    );
    let evil = graph_dir.join("evil.sh");
    fs::write(&evil, "hermes gateway restart\n").unwrap();
    fs::write(&hub, format!("{hub_text}bash {}\n", command_path(&evil))).unwrap();
    assert_eq!(
        guard(&format!("bash {}", command_path(&hub)), &graph_dir),
        (true, None)
    );
}

#[test]
fn stop_process_whatif_string_runners_and_prefixes_parity() {
    const PID: u32 = 12345;
    let dir = temp_dir("pid-guard");
    let blocked = |command: &str| {
        scan_gateway_lifecycle_with(
            command,
            Some(&dir),
            None,
            Some(PID),
            LifecycleScanLimits::default(),
        )
        .0
    };
    for command in [
        "kill 12345",
        "kill -9 12345",
        "kill -TERM 42 12345",
        "kill -s KILL 12345",
        "kill -- 12345",
        "/bin/kill -9 12345",
        "sudo kill -9 12345",
        "nohup kill 12345",
        "env -u X kill 12345",
        "time kill 12345",
        "taskkill /F /PID 12345",
        "taskkill.exe /PID 12345 /T",
        "Stop-Process -Id 12345 -Force",
        "bash -c 'kill -9 12345'",
        "su -c 'kill 12345'",
        "true && kill 12345",
        "if true; then kill 12345; fi",
        "for x in a; do kill 12345; done",
        "kill +12345",
        "kill -9 -12345",
        "kill -- -12345",
        "kill -s TERM -12345",
        "Stop-Process 12345 -Force",
        "Stop-Process -Force 12345",
        "Stop-Process -Id:12345",
        "Stop-Process -Id 1, 12345",
        "Stop-Process 1 , 12345",
        "taskkill /PID:12345",
        "eval kill 12345",
        "eval 'kill -9 12345'",
        "echo `kill 12345`",
        "x=\"$(kill 12345)\"",
        "powershell -c 'Stop-Process -Id 12345'",
        "pwsh.exe -Command \"Stop-Process 12345\"",
        "cmd /c taskkill /PID 12345",
        "cmd.exe /C \"taskkill /F /PID 12345\"",
        ">/dev/null kill -9 12345",
        "2>/dev/null kill 12345",
        "> /dev/null kill 12345",
        "kill -9 -0 12345",
        "kill -USR1 12345",
        "kill 0012345",
        "kill 99999 -12345",
        "kill 99999 -- 12345",
        "kill 99999 -s 0 12345",
        "kill 99999 -l 12345",
        "kill 2>/dev/null 12345",
        "kill <<< -0 12345",
        "kill <> -0 12345",
        "powershell -c 'Stop-Process -ErrorAction Stop -Id 12345'",
        "Stop-Process -ea SilentlyContinue 12345",
        "spps -Id 12345",
        "spps 12345 -Force",
        "pwsh -c 'spps 12345'",
        "Stop-Process -Id 12345 -WhatIf:$false",
        "powershell -c 'Stop-Process -Id 12345 -WhatIf:$false'",
        // String-runner payloads open shell payloads and heredoc-written scripts.
        "eval 'bash -c \"kill -9 12345\"'",
        "cmd /c \"bash -c 'kill 12345'\"",
    ] {
        assert!(blocked(command), "must block: {command}");
    }
    for runner in [
        "eval 'bash k.sh'",
        "cmd /c 'bash k.sh'",
        "x=$(eval 'bash k.sh')",
    ] {
        let command = format!("cat > k.sh <<'EOF'\nkill -9 12345\nEOF\n{runner}");
        assert!(blocked(&command), "heredoc payload: {runner}");
    }
    assert!(blocked(&format!(
        "cat > k.sh <<'EOF'\nkill -9 12345\nEOF\neval 'bash {}'",
        command_path(&dir.join("k.sh"))
    )));
    let k_abs = dir.join("abs.sh");
    fs::write(&k_abs, "#!/bin/sh\nkill -9 12345\n").unwrap();
    assert!(blocked(&format!("eval 'bash {}'", command_path(&k_abs))));

    for command in [
        "kill 99999",
        "kill -9 99999",
        "taskkill /F /PID 99999",
        "echo kill 12345",
        "grep 'kill 12345' input.txt",
        "kill -l 12345",
        "kill -0 12345",
        "kill -s 0 12345",
        "taskkill /S remotehost /PID 12345",
        "kill -12345 99999",
        "kill +99999",
        "kill -9 -99999",
        "kill -- -99999",
        "kill > /dev/null -0 12345",
        "kill <<<x -0 12345",
        "Stop-Process 99999 -Force",
        "Stop-Process -Id:99999",
        "Stop-Process -Name 12345",
        "Stop-Process -Name:12345 -Force",
        "eval echo 12345",
        "echo `date` 12345",
        "powershell -c 'Get-Process -Id 12345'",
        "cmd /c echo 12345",
        "sleep 12345",
        ">kill 12345",
        "grep -F '$(bash /dev/null)' notes.txt",
    ] {
        assert!(!blocked(command), "must allow: {command}");
    }
    // The oracle registers SIGUSR2 as nonlethal only when the host Python exposes signal.SIGUSR2
    // (POSIX), so the allow-list is host-gated; Windows fails closed on the unknown signal.
    let usr2_commands = [
        "kill -USR2 12345",
        "kill -SIGUSR2 12345",
        "kill -s USR2 12345",
        "kill --signal=usr2 12345",
        "kill -sUSR2 12345",
    ];
    #[cfg(unix)]
    for command in usr2_commands {
        assert!(!blocked(command), "must allow: {command}");
    }
    #[cfg(not(unix))]
    for command in usr2_commands {
        assert!(
            blocked(command),
            "POSIX-only SIGUSR2 must fail closed on this host: {command}"
        );
    }
    for command in [
        "Stop-Process -Id 12345 -WhatIf",
        "Stop-Process -Id 12345 -wi",
        "Stop-Process -Id 12345 -WhatIf:$true",
        "stop-process -id 12345 -WHATIF",
        "Stop-Process -Id 12345 -Force -WhatIf",
        "Stop-Process -WhatIf -Id 12345",
        "Stop-Process -Name hermes -WhatIf",
        "spps -Id 12345 -WhatIf",
    ] {
        assert!(!blocked(command), "WhatIf preview must allow: {command}");
    }
    for command in [
        "Stop-Process -Id 12345; Get-Process -WhatIf",
        "Stop-Process -Id 12345 | Out-Null -WhatIf",
        "Stop-Process -Id 12345 -WhatIf; Stop-Process -Id 12345",
        "powershell -c 'Stop-Process -Id 12345\nGet-Item x -WhatIf'",
        "Stop-Process -Id 12345 <# -WhatIf #>",
        "Stop-Process -Id 12345 -wi:$false",
        "kill 12345 -WhatIf",
        "kill -Id 12345 -WhatIf",
        "taskkill /PID 12345 -WhatIf",
        "& { Stop-Process -Id 12345 } -WhatIf",
        "{ Stop-Process -Id 12345 } -WhatIf",
        "if ($true) { Stop-Process -Id 12345 } -WhatIf",
        "powershell -c '& { Stop-Process -Id 12345 } -WhatIf'",
        "pwsh -Command \"& { Stop-Process -Id 12345 -Force } -WhatIf\"",
        "powershell -c 'Stop-Process -Id 12345 -WhatIf'",
        "pwsh -Command Stop-Process -Id 12345 -WhatIf",
        "Stop-Process -Id 12345 -WhatIf\rStop-Process -Id 12345",
        "powershell -c \"Stop-Process -Id 12345 -WhatIf\rStop-Process -Id 12345\"",
        "Stop-Process -Id 12345 -WhatIf\u{2028}Stop-Process -Id 12345",
        "Stop-Process -Id 12345 -WhatIf\u{2029}Stop-Process -Id 12345",
        "Stop-Process -Id 12345 -WhatIf\u{85}Stop-Process -Id 12345",
        "Stop-Process -Id 12345 -WhatIf\x0bStop-Process -Id 12345",
        "Stop-Process -Id 12345 -WhatIf\x0cStop-Process -Id 12345",
        "Stop-Process -Id 12345 -ErrorVariable '-WhatIf'",
        "Stop-Process -Id 12345 -ErrorVariable '-WhatIf'\r",
        "Stop-Process -Id 12345 -ErrorVariable '-WhatIf:$true'",
        "Stop-Process -Id 12345 -OutVariable \"-WhatIf\"",
        "Stop-Process -Id 12345 -ev '-wi'",
        "Stop-Process -Id 12345 -Force -WarningVariable '-wi'",
        "powershell -c \"Stop-Process -Id 12345 -ErrorVariable '-WhatIf'\"",
        "Stop-Process -Id 12345 '-WhatIf'",
        "Stop-Process -Id 12345 -ErrorVariable -WhatIf",
        "Stop-Process -Id 12345 -ErrorAction -WhatIf",
        "Stop-Process -Id 12345 -ea -WhatIf",
        "Stop-Process -Id 12345 -OutVariable -WhatIf",
        "Stop-Process -Name -WhatIf -Id 12345",
        "Stop-Process -Id 12345 -WhatIf:$true -WhatIf:$false",
        "Stop-Process -Id 12345 -WhatIf -WhatIf:$false",
        "Stop-Process -Id 12345 -WhatIf -Confirm:$false",
        "Stop-Process -Id 12345 -ErrorVariable: -WhatIf",
        "Stop-Process -Id 12345 -ev: -wi",
        "Stop-Process -Id 12345 -OutVariable: -WhatIf",
    ] {
        assert!(blocked(command), "WhatIf case must block: {command}");
    }
    // A huge numeric operand keeps the rest of the script walk alive.
    let restart = dir.join("restart.sh");
    fs::write(&restart, "#!/bin/sh\nhermes gateway restart\n").unwrap();
    assert!(blocked(&format!(
        "kill {} 2>/dev/null; bash {}",
        "1".repeat(5000),
        command_path(&restart)
    )));

    for command in [
        "pkill python3",
        "killall python",
        "pkill -f 'python -m hermes_cli.main gateway run'",
        "taskkill /IM python.exe",
        "taskkill /FI \"imagename eq python.exe\"",
        "Stop-Process -Name python",
        "Get-Process python | Stop-Process",
        "kill $(pgrep python3)",
        "pgrep python | xargs kill",
    ] {
        assert!(
            contains_host_interpreter_kill(command),
            "must block: {command}"
        );
    }
    for command in [
        "pkill -f 'python mt_add.py'",
        "pkill -f 'node worker.js'",
        "kill 99999",
        "echo kill 12345",
    ] {
        assert!(
            !contains_host_interpreter_kill(command),
            "must allow: {command}"
        );
    }
}
