use crate::{standard_registry, ExecShell, ToolContext, ToolDispatchError, ToolRegistry};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zion_core::tool_contract::ToolCall;

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall::new(id, name, arguments).expect("test tool call is valid")
}

fn ctx(workspace: &Path, write_allowed: bool, timeout: Duration) -> ToolContext {
    ToolContext {
        workspace: workspace.to_path_buf(),
        timeout,
        write_allowed,
    }
}

fn registry() -> (ToolRegistry, ExecShell) {
    let shell = ExecShell::detect();
    (standard_registry(shell.clone()), shell)
}

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let nonce = NEXT.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "zion-tools-{}-{}-{nanos}",
            std::process::id(),
            nonce
        ));
        fs::create_dir_all(root.join("ws")).unwrap();
        fs::create_dir_all(root.join("outside")).unwrap();
        Self { root }
    }

    fn ws(&self) -> PathBuf {
        self.root.join("ws")
    }

    fn outside(&self) -> PathBuf {
        self.root.join("outside")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Remove reparse points first so a junction cannot redirect deletion.
        for name in ["escape-link", "via-link"] {
            let link = self.root.join("ws").join(name);
            let _ = fs::remove_dir(&link);
            let _ = fs::remove_file(&link);
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn total_lines(result: &zion_core::tool_contract::ToolResult) -> Option<u64> {
    result
        .metadata
        .extensions
        .get("total_lines")
        .and_then(|value| value.as_u64())
}

fn link_dir(link: &Path, target: &Path) -> String {
    #[cfg(windows)]
    if std::os::windows::fs::symlink_dir(target, link).is_ok() && link.exists() {
        return "symlink".into();
    }
    #[cfg(unix)]
    if std::os::unix::fs::symlink(target, link).is_ok() && link.exists() {
        return "symlink".into();
    }
    let output = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("spawn mklink");
    assert!(
        output.status.success(),
        "could not create a symlink or junction: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    "junction".into()
}

#[tokio::test]
async fn jail_rejects_absolute_path_outside_workspace() {
    let fixture = Fixture::new();
    let secret = fixture.outside().join("secret.txt");
    fs::write(&secret, "top-secret-absolute").unwrap();
    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(5));
    let outside = secret.to_string_lossy().to_string();

    let read = registry
        .execute(
            &call("abs-read", "read_file", json!({"path": outside})),
            &context,
        )
        .await
        .expect_err("absolute path outside the workspace must be rejected");
    match read {
        ToolDispatchError::InvalidArguments { tool, message } => {
            assert_eq!(tool, "read_file");
            assert!(
                message.contains("escapes") || message.contains("outside"),
                "{message}"
            );
            assert!(!message.contains("top-secret-absolute"), "{message}");
        }
        other => panic!("expected InvalidArguments, got {other}"),
    }
    assert_eq!(fs::read_to_string(&secret).unwrap(), "top-secret-absolute");

    let write = registry
        .execute(
            &call("abs-write", "write_file", json!({"path": fixture.outside().join("pwned.txt").to_string_lossy(), "content": "nope"})),
            &context,
        )
        .await
        .expect_err("absolute write outside the workspace must be rejected");
    assert!(matches!(write, ToolDispatchError::InvalidArguments { .. }));
    assert!(!fixture.outside().join("pwned.txt").exists());
}

#[tokio::test]
async fn jail_rejects_parent_traversal_that_leaves_workspace() {
    let fixture = Fixture::new();
    let secret = fixture.outside().join("secret.txt");
    fs::write(&secret, "top-secret-traversal").unwrap();
    fs::write(fixture.ws().join("keep.txt"), "kept").unwrap();
    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(5));
    let outside_name = fixture
        .outside()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .to_string();
    let escaped = format!("../{outside_name}/secret.txt");

    let read = registry
        .execute(
            &call("trav-read", "read_file", json!({"path": escaped})),
            &context,
        )
        .await
        .expect_err("traversal must be rejected");
    match read {
        ToolDispatchError::InvalidArguments { message, .. } => {
            assert!(
                message.contains("escapes") || message.contains("outside"),
                "{message}"
            );
            assert!(!message.contains("top-secret-traversal"), "{message}");
        }
        other => panic!("expected InvalidArguments, got {other}"),
    }
    assert_eq!(fs::read_to_string(&secret).unwrap(), "top-secret-traversal");

    let write = registry
        .execute(
            &call(
                "trav-write",
                "write_file",
                json!({"path": format!("../{outside_name}/pwned.txt"), "content": "nope"}),
            ),
            &context,
        )
        .await
        .expect_err("traversal write must be rejected");
    assert!(matches!(write, ToolDispatchError::InvalidArguments { .. }));
    assert!(!fixture.outside().join("pwned.txt").exists());

    let inside = registry
        .execute(
            &call(
                "trav-inside",
                "read_file",
                json!({"path": "nested/../keep.txt"}),
            ),
            &context,
        )
        .await
        .expect("a .. that stays inside the workspace is readable");
    assert!(!inside.is_error, "{inside:?}");
    assert_eq!(inside.content, "1|kept");
    assert_eq!(total_lines(&inside), Some(1));
}

#[tokio::test]
async fn symlink_escape_is_rejected() {
    let fixture = Fixture::new();
    let secret = fixture.outside().join("secret.txt");
    fs::write(&secret, "top-secret-symlink").unwrap();
    let link = fixture.ws().join("escape-link");
    let kind = link_dir(&link, &fixture.outside());
    let canonical = fs::canonicalize(&link).expect("reparse point canonicalizes");
    assert_eq!(
        fs::canonicalize(fixture.outside()).unwrap(),
        canonical,
        "{kind} did not point outside the workspace"
    );

    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(5));
    let read = registry
        .execute(
            &call(
                "link-read",
                "read_file",
                json!({"path": "escape-link/secret.txt"}),
            ),
            &context,
        )
        .await
        .expect_err("symlink or junction escape must be rejected");
    match read {
        ToolDispatchError::InvalidArguments { message, .. } => {
            assert!(
                message.contains("outside") || message.contains("escapes"),
                "{message}"
            );
            assert!(!message.contains("top-secret-symlink"), "{message}");
        }
        other => panic!("expected InvalidArguments, got {other}"),
    }

    let write = registry
        .execute(
            &call(
                "link-write",
                "write_file",
                json!({"path": "escape-link/pwned.txt", "content": "nope"}),
            ),
            &context,
        )
        .await
        .expect_err("write through a symlink or junction must be rejected");
    assert!(matches!(write, ToolDispatchError::InvalidArguments { .. }));
    assert!(!fixture.outside().join("pwned.txt").exists());
    assert_eq!(fs::read_to_string(&secret).unwrap(), "top-secret-symlink");

    fs::create_dir(fixture.ws().join("inner")).unwrap();
    fs::write(fixture.ws().join("inner").join("note.txt"), "inside-ok\n").unwrap();
    let via = fixture.ws().join("via-link");
    let _inside_kind = link_dir(&via, &fixture.ws().join("inner"));
    let allowed = registry
        .execute(
            &call(
                "link-inside",
                "read_file",
                json!({"path": "via-link/note.txt"}),
            ),
            &context,
        )
        .await
        .expect("a link that stays inside the workspace is readable");
    assert!(!allowed.is_error, "{allowed:?}");
    assert!(allowed.content.contains("inside-ok"), "{allowed:?}");
    assert_eq!(total_lines(&allowed), Some(1));
}

#[tokio::test]
async fn write_gate_refuses_write_file_and_exec_without_touching_files() {
    let fixture = Fixture::new();
    let (registry, shell) = registry();
    let context = ctx(&fixture.ws(), false, Duration::from_secs(8));
    let slow_write = if shell.is_cmd() {
        "echo leaked> leaked.txt & ping -n 30 127.0.0.1 >NUL"
    } else {
        "echo leaked > leaked.txt; sleep 30"
    };

    let started = Instant::now();
    let write = registry
        .execute(
            &call(
                "gate-write",
                "write_file",
                json!({"path": "nested/new.txt", "content": "nope"}),
            ),
            &context,
        )
        .await
        .expect_err("write_file must refuse when writes are disabled");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "write refusal took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(write, ToolDispatchError::InvalidArguments { .. }),
        "{write}"
    );
    assert!(!fixture.ws().join("nested").exists());
    assert!(!fixture.ws().join("new.txt").exists());

    let started = Instant::now();
    let exec = registry
        .execute(
            &call("gate-exec", "exec", json!({"command": slow_write})),
            &context,
        )
        .await
        .expect_err("exec must refuse when writes are disabled");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "exec refusal took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(exec, ToolDispatchError::InvalidArguments { .. }),
        "{exec}"
    );
    assert!(!fixture.ws().join("leaked.txt").exists());
    let leftovers: Vec<_> = fs::read_dir(fixture.ws()).unwrap().collect();
    assert!(
        leftovers.is_empty(),
        "write gate created files: {leftovers:?}"
    );
}

#[tokio::test]
async fn read_file_round_trips_write_file_and_reports_total_lines() {
    let fixture = Fixture::new();
    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(5));
    let written = registry
        .execute(
            &call(
                "round-write",
                "write_file",
                json!({"path": "notes/page.txt", "content": "alpha\nbeta\ngamma\n"}),
            ),
            &context,
        )
        .await
        .expect("write_file succeeds");
    assert!(!written.is_error, "{written:?}");
    assert_eq!(
        fs::read_to_string(fixture.ws().join("notes").join("page.txt")).unwrap(),
        "alpha\nbeta\ngamma\n"
    );

    let read = registry
        .execute(
            &call("round-read", "read_file", json!({"path": "notes/page.txt"})),
            &context,
        )
        .await
        .expect("read_file succeeds");
    assert!(!read.is_error, "{read:?}");
    assert_eq!(read.content, "1|alpha\n2|beta\n3|gamma");
    assert_eq!(total_lines(&read), Some(3));

    let window = registry
        .execute(
            &call(
                "round-window",
                "read_file",
                json!({"path": "notes/page.txt", "offset": 2, "limit": 1}),
            ),
            &context,
        )
        .await
        .unwrap();
    assert_eq!(window.content, "2|beta");
    assert_eq!(total_lines(&window), Some(3));
}

#[tokio::test]
async fn exec_timeout_kills_a_sleeping_command() {
    let fixture = Fixture::new();
    let (registry, shell) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(8));
    // Record the sleeping grandchild's pid. `$$` would be the shell itself,
    // which can die while `sleep` is left behind. On WSL `/proc/<pid>/winpid`
    // gives the Windows pid that process_alive() needs; on real Linux the
    // process_alive() check already speaks /proc natively, so the Linux pid is
    // the right value. Reading winpid unconditionally left the file empty on
    // non-WSL hosts and failed the test for a reason the code was not guilty of.
    let command = if shell.is_cmd() {
        "ping -n 60 127.0.0.1 >NUL"
    } else {
        "sleep 60 & sp=$!; if [ -r /proc/$sp/winpid ]; then cat /proc/$sp/winpid; \
         else echo $sp; fi > sleeper.pid; wait"
    };

    let started = Instant::now();
    let result = registry
        .execute(
            &call("timeout", "exec", json!({"command": command})),
            &context,
        )
        .await
        .expect("timeout is a tool result");
    let elapsed = started.elapsed();
    assert!(
        result.is_error,
        "shell {} result {result:?}",
        shell.describe()
    );
    assert_eq!(
        result.error.as_ref().map(|error| error.code.as_str()),
        Some("timeout")
    );
    assert!(result.content.contains("timed out"), "{result:?}");
    assert!(
        elapsed < Duration::from_secs(20),
        "timeout was not enforced: {elapsed:?}"
    );
    assert!(
        elapsed >= Duration::from_secs(3),
        "command returned before the timeout: {elapsed:?} {result:?}"
    );
    // `cmd /C ping` has no grandchild pid file. The elapsed bound is the timeout
    // proof for that fallback. The detected POSIX shell records the sleeper pid.
    if shell.is_cmd() {
        return;
    }

    let pid_path = fixture.ws().join("sleeper.pid");
    let pid_text = fs::read_to_string(&pid_path).unwrap_or_else(|error| {
        panic!(
            "sleeper pid file missing ({error}); shell {} result {result:?}",
            shell.describe()
        );
    });
    let pid: u32 = pid_text
        .split_whitespace()
        .next()
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| panic!("unreadable pid {pid_text:?}"));
    if crate::winutil::process_alive(pid) {
        std::thread::sleep(Duration::from_millis(400));
    }
    assert!(
        !crate::winutil::process_alive(pid),
        "sleeping process {pid} was still alive after timeout (shell {})",
        shell.describe()
    );
}

#[tokio::test]
async fn unknown_tool_name_is_rejected_without_panic() {
    let fixture = Fixture::new();
    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(5));
    let error = registry
        .execute(&call("missing", "not_a_tool", json!({})), &context)
        .await
        .expect_err("unknown tools return an error");
    match error {
        ToolDispatchError::UnknownTool(name) => assert_eq!(name, "not_a_tool"),
        other => panic!("expected UnknownTool, got {other}"),
    }

    let empty = ToolRegistry::new();
    let error = empty
        .execute(
            &call("missing-empty", "read_file", json!({"path": "x"})),
            &context,
        )
        .await
        .expect_err("empty registry rejects every name");
    assert!(matches!(error, ToolDispatchError::UnknownTool(_)));
}

#[tokio::test]
async fn definitions_list_all_four_tools_with_parameter_schemas() {
    let (registry, shell) = registry();
    let definitions = registry.definitions();
    assert_eq!(definitions.len(), 4, "{definitions:?}");
    let mut names = Vec::new();
    for definition in &definitions {
        assert!(!definition.name.trim().is_empty(), "{definition:?}");
        assert!(
            definition.parameters.is_object(),
            "{} parameters are not a schema object",
            definition.name
        );
        assert_eq!(
            definition.parameters["type"], "object",
            "{}",
            definition.name
        );
        assert!(
            definition.parameters["properties"].is_object(),
            "{}",
            definition.name
        );
        names.push(definition.name.as_str());
    }
    for required in ["read_file", "write_file", "list_dir", "exec"] {
        assert!(names.contains(&required), "missing {required} in {names:?}");
    }
    assert!(shell.program().is_absolute(), "{}", shell.describe());
    assert!(shell.program().is_file(), "{}", shell.describe());
}

#[tokio::test]
async fn list_dir_reports_entries_and_marks_truncation() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.ws().join("sub")).unwrap();
    fs::write(fixture.ws().join("note.txt"), "hello").unwrap();
    let (registry, _) = registry();
    let context = ctx(&fixture.ws(), false, Duration::from_secs(5));
    let listed = registry
        .execute(&call("list", "list_dir", json!({"path": "."})), &context)
        .await
        .unwrap();
    assert!(!listed.is_error, "{listed:?}");
    assert!(
        listed.content.lines().any(|line| line == "d sub"),
        "{listed:?}"
    );
    assert!(
        listed.content.lines().any(|line| line == "f note.txt 5"),
        "{listed:?}"
    );

    for index in 0..1001 {
        fs::write(fixture.ws().join(format!("extra-{index:04}.txt")), b"x").unwrap();
    }
    let truncated = registry
        .execute(&call("list-cap", "list_dir", json!({})), &context)
        .await
        .unwrap();
    assert!(truncated.metadata.truncated, "{truncated:?}");
    assert!(truncated.content.contains("truncated"), "{truncated:?}");
    let entries = truncated
        .content
        .lines()
        .filter(|line| line.starts_with("d ") || line.starts_with("f "))
        .count();
    assert_eq!(entries, 1000, "{truncated:?}");
}

#[tokio::test]
async fn exec_echo_and_bounded_output() {
    let fixture = Fixture::new();
    let (registry, shell) = registry();
    let context = ctx(&fixture.ws(), true, Duration::from_secs(20));
    let echoed = registry
        .execute(
            &call("echo", "exec", json!({"command": "echo hello-exec"})),
            &context,
        )
        .await
        .unwrap();
    assert!(!echoed.is_error, "shell {} {echoed:?}", shell.describe());
    assert_eq!(echoed.metadata.exit_code, Some(0), "{echoed:?}");
    assert!(echoed.content.contains("hello-exec"), "{echoed:?}");

    let flood = if shell.is_cmd() {
        "for /L %i in (1,1,4000) do @echo abcdefghijklmnopqrstuvwxyz0123456789"
    } else {
        "i=0; while [ \"$i\" -lt 4000 ]; do echo abcdefghijklmnopqrstuvwxyz0123456789; i=$((i+1)); done"
    };
    let flooded = registry
        .execute(&call("flood", "exec", json!({"command": flood})), &context)
        .await
        .unwrap();
    assert!(
        flooded.metadata.truncated,
        "shell {} did not mark truncation: {flooded:?}",
        shell.describe()
    );
    assert!(flooded.content.contains("truncated") || flooded.metadata.truncated);
    assert!(flooded.content.chars().count() <= zion_core::tool_contract::MAX_TEXT_CHARS);
}
