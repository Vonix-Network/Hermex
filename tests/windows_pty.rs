//! Windows ConPTY bridge: parameterized helper-path lookup, JSON result parsing and the static
//! contract of `packaging/windows/conpty-helper.ps1`. These run on every host; the unix pty
//! behavior is covered by `terminal_advanced`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use hermes_agent_rs::terminal::pty::{
    conpty_helper_lookup, conpty_spec_json, parse_conpty_result, ConptyResult,
};
use hermes_agent_rs::terminal::{PtySize, TerminalError, TerminalSpec};

#[test]
fn helper_lookup_prefers_the_environment_override() {
    let override_path = PathBuf::from(r"C:\custom\conpty-helper.ps1");
    let exe_dir = PathBuf::from(r"C:\Program Files\Hermes");
    let present: HashSet<PathBuf> = [override_path.clone(), exe_dir.join("conpty-helper.ps1")]
        .into_iter()
        .collect();
    let found = conpty_helper_lookup(Some(&override_path), Some(&exe_dir), |path| {
        present.contains(path)
    });
    assert_eq!(found, Some(override_path));
}

#[test]
fn helper_lookup_treats_env_override_as_authoritative() {
    let override_path = PathBuf::from(r"C:\missing\conpty-helper.ps1");
    let exe_dir = PathBuf::from(r"C:\Program Files\Hermes");
    let exe_candidate = exe_dir.join("conpty-helper.ps1");
    let found = conpty_helper_lookup(Some(&override_path), Some(&exe_dir), |path| {
        path == exe_candidate
    });
    assert_eq!(found, None);
}

#[test]
fn helper_lookup_falls_back_to_next_to_the_executable() {
    let exe_dir = PathBuf::from(r"C:\Program Files\Hermes");
    let expected = exe_dir.join("conpty-helper.ps1");
    let found = conpty_helper_lookup(None, Some(&exe_dir), |path| path == expected);
    assert_eq!(found, Some(expected));
}

#[test]
fn helper_lookup_ignores_an_empty_override_and_reports_missing_script() {
    let exe_dir = PathBuf::from(r"C:\Program Files\Hermes");
    let found = conpty_helper_lookup(Some(Path::new("")), Some(&exe_dir), |path| {
        path == exe_dir.join("conpty-helper.ps1")
    });
    assert_eq!(found, Some(exe_dir.join("conpty-helper.ps1")));
    assert_eq!(conpty_helper_lookup(None, Some(&exe_dir), |_| false), None);
    assert_eq!(conpty_helper_lookup(None, None, |_| true), None);
}

#[test]
fn parses_successful_helper_json() {
    // stdout = "hello\n", stderr = "" (ConPTY merges stderr into its single output stream).
    let json = r#"{
        "stdout_b64": "aGVsbG8K",
        "stderr_b64": "",
        "exit_code": 7,
        "signal": null,
        "timed_out": false,
        "truncated": false,
        "stdout_bytes": 6,
        "stderr_bytes": 0,
        "stdout_truncated": false,
        "stderr_truncated": false
    }"#;
    let parsed = parse_conpty_result(json).expect("valid helper result");
    assert_eq!(
        parsed,
        ConptyResult {
            stdout: "hello\n".to_owned(),
            stderr: String::new(),
            exit_code: 7,
            signal: None,
            timed_out: false,
            stdout_truncated: false,
            stderr_truncated: false,
            stdout_bytes: 6,
            stderr_bytes: 0,
        }
    );
}

#[test]
fn parses_only_the_required_helper_keys() {
    let json = r#"{"stdout_b64":"YQ==","stderr_b64":"","exit_code":0,"signal":9,"timed_out":true,"truncated":true}"#;
    let parsed = parse_conpty_result(json).expect("valid helper result");
    assert_eq!(parsed.stdout, "a");
    assert_eq!(parsed.stderr, "");
    assert_eq!(parsed.signal, Some(9));
    assert!(parsed.timed_out);
    assert!(parsed.stdout_truncated);
    assert!(parsed.stderr_truncated);
    assert_eq!(parsed.stdout_bytes, 1);
    assert_eq!(parsed.stderr_bytes, 0);
}

#[test]
fn rejects_malformed_helper_json_and_base64() {
    let invalid_json = parse_conpty_result("not json").expect_err("must fail");
    assert!(invalid_json.to_string().contains("conpty-helper.ps1"));
    assert!(
        matches!(&invalid_json, TerminalError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData)
    );

    let invalid_base64 = parse_conpty_result(
        r#"{"stdout_b64":"%%%","stderr_b64":"","exit_code":0,"signal":null,"timed_out":false,"truncated":false}"#,
    )
    .expect_err("must fail");
    assert!(
        matches!(invalid_base64, TerminalError::Io(error) if error.kind() == std::io::ErrorKind::InvalidData)
    );
}

#[test]
fn spec_json_carries_command_size_timeout_and_isolated_environment() {
    let spec = TerminalSpec::new("echo hi")
        .with_cwd(r"C:\work")
        .with_timeout(std::time::Duration::from_millis(1500))
        .with_output_limit(4096)
        .with_env_allowlist(Vec::<String>::new());
    let json = conpty_spec_json(
        &spec,
        PtySize::new(24, 80),
        Path::new(r"C:\Windows\System32\cmd.exe"),
    );
    let value: serde_json::Value = serde_json::from_str(&json).expect("valid spec JSON");
    assert_eq!(value["command"], "echo hi");
    assert_eq!(value["cwd"], r"C:\work");
    assert_eq!(value["shell"], r"C:\Windows\System32\cmd.exe");
    assert_eq!(value["rows"], 24);
    assert_eq!(value["cols"], 80);
    assert_eq!(value["timeout_ms"], 1500);
    assert_eq!(value["output_limit_bytes"], 4096);
    assert!(value["env"].get("PATH").is_some());
}

#[test]
fn helper_script_keeps_the_conpty_and_json_contract() {
    let script_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packaging")
        .join("windows")
        .join("conpty-helper.ps1");
    let script = std::fs::read_to_string(&script_path).expect("read conpty-helper.ps1");

    for required in [
        "#Requires -Version 5.1",
        "param(",
        "[string]$Spec",
        "Add-Type",
        "CreatePseudoConsole",
        "ResizePseudoConsole",
        "ClosePseudoConsole",
        "CreateProcessW",
        "CreatePipe",
        "taskkill",
        "/T",
        "/F",
        "ConvertFrom-Json",
        "stdout_b64",
        "stderr_b64",
        "exit_code",
        "signal",
        "timed_out",
        "truncated",
    ] {
        assert!(
            script.contains(required),
            "conpty-helper.ps1 must contain {required:?}"
        );
    }
}
