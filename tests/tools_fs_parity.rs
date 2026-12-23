//! Differential witnesses for the filesystem and project tools.
//!
//! Every case enters through `ToolRuntime::dispatch` (or the exported CLI
//! `parse`/`execute` pair for the human-vs-`--json` split); handlers are never
//! called directly. The expectations are the pinned v1.0.3 oracle behaviors:
//! BOM/UTF-16 decoding, CRLF/BOM preservation, the char/line caps, the fuzzy
//! patch strategy chain and its failure strings, the path-escape refusal table,
//! and `desktop_project` show/list/switch output.

use hermes_agent_rs::cli;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::tools::{
    production_registry_with_workspace, DispatchLimits, DispatchOutcome, DispatchRequest,
    DispatchStatus, ToolRuntime,
};
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

static COUNTER: AtomicU64 = AtomicU64::new(0);
static ENV_LOCK: Mutex<()> = Mutex::new(());

fn temp_base(label: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "hermes-rs-fs-parity-{label}-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("create temp base");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).expect("private temp base");
    }
    base
}

fn temp_workspace(label: &str) -> PathBuf {
    let workspace = temp_base(label).join("ws");
    fs::create_dir_all(&workspace).expect("create temp workspace");
    fs::canonicalize(&workspace).expect("canonicalize temp workspace")
}

fn runtime(workspace: &Path) -> ToolRuntime {
    ToolRuntime::production_with_workspace(workspace.to_path_buf())
}

fn large_runtime(workspace: &Path) -> ToolRuntime {
    let limits = DispatchLimits::new(
        4 * 1024 * 1024,
        4 * 1024 * 1024,
        Duration::from_secs(30),
        Duration::from_secs(30),
    )
    .expect("large test limits are valid");
    ToolRuntime::from_registry_with_limits(
        production_registry_with_workspace(workspace.to_path_buf()),
        limits,
    )
    .expect("large runtime builds")
}

fn call(runtime: &ToolRuntime, tool: &str, arguments: Value) -> DispatchOutcome {
    runtime.dispatch(DispatchRequest::new(tool, &arguments.to_string()))
}

fn ok_json(outcome: &DispatchOutcome) -> Value {
    assert_eq!(
        outcome.status,
        DispatchStatus::Ok,
        "expected success, got {}: {}",
        outcome.code.map(|code| code.as_str()).unwrap_or("?"),
        outcome.content
    );
    serde_json::from_str(&outcome.content).expect("success outcome is JSON")
}

fn error_text(outcome: &DispatchOutcome) -> String {
    assert_ne!(
        outcome.status,
        DispatchStatus::Ok,
        "expected failure: {}",
        outcome.content
    );
    serde_json::from_str::<Value>(&outcome.content)
        .ok()
        .and_then(|value| value["error"].as_str().map(str::to_owned))
        .unwrap_or_else(|| outcome.content.clone())
}

fn cleanup(workspace: &Path) {
    if let Some(base) = workspace.parent() {
        let _ = fs::remove_dir_all(base);
    }
}

fn utf16_bytes(text: &str, little_endian: bool, bom: bool) -> Vec<u8> {
    let mut bytes = Vec::new();
    if bom {
        bytes.extend_from_slice(if little_endian {
            &[0xFF, 0xFE]
        } else {
            &[0xFE, 0xFF]
        });
    }
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&if little_endian {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    bytes
}

#[test]
fn utf8_bom_and_crlf_survive_read_write_and_patch() {
    let workspace = temp_workspace("bom-crlf");
    let runtime = runtime(&workspace);
    let path = workspace.join("notes.txt");
    let mut bytes = vec![0xEF, 0xBB, 0xBF];
    bytes.extend_from_slice(b"alpha\r\nbeta\r\n");
    fs::write(&path, &bytes).expect("seed BOM/CRLF file");

    let read = ok_json(&call(&runtime, "read_file", json!({"path": "notes.txt"})));
    assert_eq!(read["content"], "1|alpha\n2|beta");
    assert_eq!(read["total_lines"], 2);

    let patched = ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "notes.txt", "old_string": "beta", "new_string": "gamma"}),
    ));
    assert_eq!(patched["success"], true);
    let patched_bytes = fs::read(&path).expect("read patched file");
    assert!(patched_bytes.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert_eq!(&patched_bytes[3..], b"alpha\r\ngamma\r\n");

    let written = ok_json(&call(
        &runtime,
        "write_file",
        json!({"path": "notes.txt", "content": "one\ntwo\n"}),
    ));
    assert_eq!(written["verified"], true);
    let rewritten = fs::read(&path).expect("read rewritten file");
    assert!(rewritten.starts_with(&[0xEF, 0xBB, 0xBF]));
    assert_eq!(&rewritten[3..], b"one\r\ntwo\r\n");

    // Patch preserves each untouched line's own ending in a mixed file, and new
    // lines take the ending of the line they replace.
    let mixed = workspace.join("mixed.txt");
    fs::write(&mixed, "one\r\ntwo\nthree\r\n").expect("seed mixed file");
    ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "mixed.txt", "old_string": "two", "new_string": "TWO\nSECOND"}),
    ));
    assert_eq!(
        fs::read(&mixed).expect("read mixed file"),
        b"one\r\nTWO\nSECOND\nthree\r\n"
    );

    let crlf = workspace.join("crlf.txt");
    fs::write(&crlf, "a\r\nb\r\nc\r\n").expect("seed CRLF file");
    ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "crlf.txt", "old_string": "b", "new_string": "B\nD"}),
    ));
    assert_eq!(
        fs::read(&crlf).expect("read CRLF file"),
        b"a\r\nB\r\nD\r\nc\r\n"
    );

    let lone_cr = workspace.join("cr.txt");
    fs::write(&lone_cr, "x\rY\r\nz\r\n").expect("seed lone CR file");
    ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "cr.txt", "old_string": "Y", "new_string": "Q"}),
    ));
    assert_eq!(
        fs::read(&lone_cr).expect("read lone CR file"),
        b"x\rQ\r\nz\r\n"
    );

    cleanup(&workspace);
}

#[cfg(unix)]
#[test]
fn atomic_writes_preserve_an_existing_files_mode() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = temp_workspace("atomic-mode");
    let runtime = runtime(&workspace);
    let path = workspace.join("private.txt");
    fs::write(&path, "before\n").expect("seed private file");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).expect("private mode");

    ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "private.txt", "old_string": "before", "new_string": "after"}),
    ));
    let patched_mode = fs::metadata(&path)
        .expect("patched metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(patched_mode, 0o640, "patch must keep the target's mode");

    ok_json(&call(
        &runtime,
        "write_file",
        json!({"path": "private.txt", "content": "again\n"}),
    ));
    let rewritten_mode = fs::metadata(&path)
        .expect("rewritten metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(rewritten_mode, 0o640, "write must keep the target's mode");

    ok_json(&call(
        &runtime,
        "write_file",
        json!({"path": "fresh.txt", "content": "x\n"}),
    ));
    let fresh_mode = fs::metadata(workspace.join("fresh.txt"))
        .expect("fresh metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        fresh_mode & 0o600,
        0o600,
        "a new file gets the umask default, not the temp's 0600"
    );

    cleanup(&workspace);
}

#[test]
fn utf16_text_is_transcoded_for_display() {
    let workspace = temp_workspace("utf16");
    let runtime = runtime(&workspace);

    fs::write(
        workspace.join("le.txt"),
        utf16_bytes("hello\nworld\n", true, true),
    )
    .expect("seed UTF-16 LE");
    let le = ok_json(&call(&runtime, "read_file", json!({"path": "le.txt"})));
    assert_eq!(le["content"], "1|hello\n2|world");
    assert_eq!(le["total_lines"], 2);
    assert!(le["hint"]
        .as_str()
        .expect("transcode hint")
        .contains("Transcoded from UTF-16 LE to UTF-8"));

    fs::write(
        workspace.join("be.txt"),
        utf16_bytes("alpha\nbeta\n", false, true),
    )
    .expect("seed UTF-16 BE");
    let be = ok_json(&call(&runtime, "read_file", json!({"path": "be.txt"})));
    assert_eq!(be["content"], "1|alpha\n2|beta");
    assert!(be["hint"]
        .as_str()
        .expect("transcode hint")
        .contains("Transcoded from UTF-16 BE"));

    // No BOM: zero-byte parity still identifies both byte orders.
    fs::write(
        workspace.join("bare-le.txt"),
        utf16_bytes("one\ntwo", true, false),
    )
    .expect("seed BOM-less LE");
    let bare_le = ok_json(&call(&runtime, "read_file", json!({"path": "bare-le.txt"})));
    assert_eq!(bare_le["content"], "1|one\n2|two");

    fs::write(
        workspace.join("bare-be.txt"),
        utf16_bytes("one\ntwo", false, false),
    )
    .expect("seed BOM-less BE");
    let bare_be = ok_json(&call(&runtime, "read_file", json!({"path": "bare-be.txt"})));
    assert_eq!(bare_be["content"], "1|one\n2|two");

    cleanup(&workspace);
}

#[test]
fn read_caps_report_empty_beyond_eof_and_budget_continuation() {
    let workspace = temp_workspace("read-caps");
    let runtime = runtime(&workspace);

    fs::write(workspace.join("empty.txt"), b"").expect("seed empty file");
    let empty = ok_json(&call(&runtime, "read_file", json!({"path": "empty.txt"})));
    assert_eq!(empty["content"], "");
    assert_eq!(empty["total_lines"], 0);
    assert_eq!(empty["hint"], "File is empty (0 bytes).");

    fs::write(workspace.join("two.txt"), "a\nb\n").expect("seed two-line file");
    let beyond = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "two.txt", "offset": 5}),
    ));
    assert_eq!(beyond["content"], "");
    assert_eq!(beyond["truncated"], false);
    assert!(beyond["hint"]
        .as_str()
        .expect("beyond-EOF hint")
        .contains("offset 5 is beyond the end of the file (2 lines total)"));

    let large = large_runtime(&workspace);
    let mut body = String::new();
    for index in 1..=300 {
        body.push_str(&format!("line-{index}-{}\n", "x".repeat(500)));
    }
    fs::write(workspace.join("big.txt"), body).expect("seed big file");
    let big = ok_json(&call(&large, "read_file", json!({"path": "big.txt"})));
    assert_eq!(big["total_lines"], 300);
    assert_eq!(big["truncated"], true);
    assert_eq!(big["truncated_by"], "bytes");
    assert!(big["next_offset"].as_u64().expect("next_offset") > 1);
    let content = big["content"].as_str().expect("big content");
    assert!(
        content.chars().count() <= 100_000,
        "read budget is 100k chars, got {}",
        content.chars().count()
    );
    let hint = big["hint"].as_str().expect("budget hint");
    assert!(hint.contains("Partial read"), "{hint}");
    assert!(hint.contains("read budget"), "{hint}");
    assert!(hint.contains("Use offset="), "{hint}");

    fs::write(
        workspace.join("long.txt"),
        format!("{}\nshort\n", "y".repeat(3000)),
    )
    .expect("seed long-line file");
    let long = ok_json(&call(&runtime, "read_file", json!({"path": "long.txt"})));
    assert_eq!(long["truncated_lines"], true);
    assert!(long["content"]
        .as_str()
        .expect("long content")
        .contains("... [truncated]"));

    cleanup(&workspace);
}

#[test]
fn patch_fuzzy_chain_lands_whitespace_and_anchor_drift() {
    let workspace = temp_workspace("fuzzy");
    let runtime = runtime(&workspace);

    // Indentation drift: the matched region is re-anchored on the file indent.
    fs::write(
        workspace.join("code.rs"),
        "fn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
    )
    .expect("seed code");
    ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "code.rs",
            "old_string": "let x = 1;\nprintln!(\"{x}\");",
            "new_string": "let y = 2;\nprintln!(\"{y}\");"
        }),
    ));
    assert_eq!(
        fs::read_to_string(workspace.join("code.rs")).expect("code after patch"),
        "fn main() {\n    let y = 2;\n    println!(\"{y}\");\n}\n"
    );

    // Intra-line whitespace run drift.
    fs::write(workspace.join("space.txt"), "let value = a  +  b;\n").expect("seed space");
    ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "space.txt",
            "old_string": "let value = a + b;",
            "new_string": "let value = a * b;"
        }),
    ));
    assert_eq!(
        fs::read_to_string(workspace.join("space.txt")).expect("space after patch"),
        "let value = a * b;\n"
    );

    // Middle-line drift with matching anchors uses block_anchor and says so.
    fs::write(
        workspace.join("block.txt"),
        "def compute():\n    a = 1\n    b = 2\n    return a + b\n",
    )
    .expect("seed block");
    let anchored = ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "block.txt",
            "old_string": "def compute():\n    a = 1\n    b = 3\n    return a + b",
            "new_string": "def compute():\n    a = 1\n    b = 4\n    return a + b"
        }),
    ));
    assert!(anchored["note"]
        .as_str()
        .expect("boundary note")
        .contains("strategy: block_anchor"));
    assert_eq!(
        fs::read_to_string(workspace.join("block.txt")).expect("block after patch"),
        "def compute():\n    a = 1\n    b = 4\n    return a + b\n"
    );

    // A literal `\n` in old_string stands in for a real line break.
    fs::write(workspace.join("escape.txt"), "line one\nline two\n").expect("seed escape");
    ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "escape.txt",
            "old_string": "line one\\nline two",
            "new_string": "line A\nline B"
        }),
    ));
    assert_eq!(
        fs::read_to_string(workspace.join("escape.txt")).expect("escape after patch"),
        "line A\nline B\n"
    );

    cleanup(&workspace);
}

#[test]
fn patch_unicode_normalized_preserves_file_typography() {
    let workspace = temp_workspace("unicode-preserve");
    let runtime = runtime(&workspace);

    // A tolerant unicode-normalized match must not flatten the file's smart
    // quotes/em-dashes into the ASCII spelling the model sent.
    let path = workspace.join("typography.rs");
    fs::write(&path, "let msg = \u{201c}keep \u{2014} this\u{201d};\n").expect("seed typography");
    ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "typography.rs",
            "old_string": "let msg = \"keep -- this\";",
            "new_string": "let msg = \"keep -- that\";"
        }),
    ));
    assert_eq!(
        fs::read_to_string(&path).expect("typography after patch"),
        "let msg = \u{201c}keep \u{2014} that\u{201d};\n"
    );

    // replace_all computes one old->new plan, but each occurrence keeps its own
    // typography on the unchanged spans while taking new_string's edits.
    let multi = workspace.join("multi.txt");
    fs::write(
        &multi,
        "let a = \u{201c}x\u{201d};\nlet a = \u{201d}x\u{201c};\n",
    )
    .expect("seed multi typography");
    ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "multi.txt",
            "old_string": "let a = \"x\";",
            "new_string": "let a = \"z\";",
            "replace_all": true
        }),
    ));
    assert_eq!(
        fs::read_to_string(&multi).expect("multi after patch"),
        "let a = \u{201c}z\u{201d};\nlet a = \u{201d}z\u{201c};\n"
    );

    cleanup(&workspace);
}

#[test]
fn patch_failures_are_pinned_and_never_write() {
    let workspace = temp_workspace("patch-failures");
    let runtime = runtime(&workspace);

    let original = "alpha beta gamma\nsecond line\n";
    fs::write(workspace.join("hint.txt"), original).expect("seed hint");
    let miss = call(
        &runtime,
        "patch",
        json!({
            "path": "hint.txt",
            "old_string": "alpha beta zzz",
            "new_string": "replacement"
        }),
    );
    let miss_text = error_text(&miss);
    assert!(
        miss_text.starts_with("Could not find a match for old_string in the file"),
        "{miss_text}"
    );
    assert!(
        miss_text.contains("Did you mean one of these sections?"),
        "{miss_text}"
    );
    assert!(miss_text.contains("| alpha beta gamma"), "{miss_text}");
    assert_eq!(
        fs::read_to_string(workspace.join("hint.txt")).expect("hint unchanged"),
        original
    );

    let duplicate = "one\ntwo\none\n";
    fs::write(workspace.join("dup.txt"), duplicate).expect("seed dup");
    let ambiguous = call(
        &runtime,
        "patch",
        json!({"path": "dup.txt", "old_string": "one", "new_string": "1"}),
    );
    let ambiguous_text = error_text(&ambiguous);
    assert!(
        ambiguous_text.starts_with("Found 2 matches for old_string."),
        "{ambiguous_text}"
    );
    assert!(
        ambiguous_text.contains("occurs 2 times"),
        "{ambiguous_text}"
    );
    assert!(ambiguous_text.contains("L1:"), "{ambiguous_text}");
    assert!(ambiguous_text.contains("L3:"), "{ambiguous_text}");
    assert_eq!(
        fs::read_to_string(workspace.join("dup.txt")).expect("dup unchanged"),
        duplicate
    );

    let identical = call(
        &runtime,
        "patch",
        json!({"path": "dup.txt", "old_string": "one", "new_string": "one"}),
    );
    assert!(error_text(&identical)
        .starts_with("No edit was applied because old_string and new_string are identical."));

    let empty = call(
        &runtime,
        "patch",
        json!({"path": "dup.txt", "old_string": "", "new_string": "x"}),
    );
    assert!(error_text(&empty).contains("old_string is empty — nothing to match."));

    let whitespace = call(
        &runtime,
        "patch",
        json!({"path": "dup.txt", "old_string": "   ", "new_string": "x"}),
    );
    assert!(error_text(&whitespace).contains("old_string is only whitespace"));

    let approximate = "alpha\nvalue 1\nomega\n---\nalpha\nvalue 2\nomega\n";
    fs::write(workspace.join("approx.txt"), approximate).expect("seed approx");
    let replace_all = call(
        &runtime,
        "patch",
        json!({
            "path": "approx.txt",
            "old_string": "alpha\nvalue 3\nomega",
            "new_string": "changed",
            "replace_all": true
        }),
    );
    let replace_all_text = error_text(&replace_all);
    assert!(
        replace_all_text.contains("replace_all only applies to exact matches"),
        "{replace_all_text}"
    );
    assert_eq!(
        fs::read_to_string(workspace.join("approx.txt")).expect("approx unchanged"),
        approximate
    );

    let applied_source = "new_value = 42\n";
    fs::write(workspace.join("applied.txt"), applied_source).expect("seed applied");
    let applied = ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "applied.txt",
            "old_string": "old_value = 1",
            "new_string": "new_value = 42"
        }),
    ));
    assert_eq!(applied["success"], true);
    assert_eq!(applied["no_change"], true);
    assert!(applied["note"]
        .as_str()
        .expect("already-applied note")
        .contains("already applied"));
    assert_eq!(
        fs::read_to_string(workspace.join("applied.txt")).expect("applied unchanged"),
        applied_source
    );

    cleanup(&workspace);
}

#[test]
fn patch_gutter_recovery_and_escape_drift() {
    let workspace = temp_workspace("patch-guards");
    let runtime = runtime(&workspace);

    fs::write(workspace.join("gutter.txt"), "alpha\nbeta\n").expect("seed gutter");
    let gutter = ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "gutter.txt",
            "old_string": "1|alpha\n2|beta",
            "new_string": "1|ALPHA\n2|BETA"
        }),
    ));
    assert_eq!(gutter["success"], true);
    assert!(gutter["note"]
        .as_str()
        .expect("gutter note")
        .contains("line-number prefixes"));
    assert_eq!(
        fs::read_to_string(workspace.join("gutter.txt")).expect("gutter after patch"),
        "ALPHA\nBETA\n"
    );

    fs::write(workspace.join("drift.txt"), "say('hi')\n").expect("seed drift");
    let drift = call(
        &runtime,
        "patch",
        json!({
            "path": "drift.txt",
            "old_string": "say(\\'hi\\')",
            "new_string": "say(\\'bye\\')"
        }),
    );
    assert!(error_text(&drift).contains("Escape-drift detected"));
    assert_eq!(
        fs::read_to_string(workspace.join("drift.txt")).expect("drift unchanged"),
        "say('hi')\n"
    );

    cleanup(&workspace);
}

#[test]
fn path_refusal_table() {
    let base = temp_base("refusals");
    let workspace = base.join("ws");
    fs::create_dir_all(&workspace).expect("create workspace");
    let workspace = fs::canonicalize(&workspace).expect("canonical workspace");
    let runtime = runtime(&workspace);

    fs::write(base.join("outside.txt"), "outside\n").expect("seed outside");
    fs::write(workspace.join("ok.txt"), "ok\n").expect("seed ok");
    fs::write(workspace.join(".env"), "SECRET=hunter2\n").expect("seed env");

    let outside = base.join("outside.txt").to_string_lossy().into_owned();
    let cases = [
        (json!({"path": "a\u{0}b"}), "NUL"),
        (json!({"path": "a\tb"}), "control characters"),
        (
            json!({"path": "../outside.txt"}),
            "outside the workspace root",
        ),
        (
            json!({"path": "sub/../../outside.txt"}),
            "outside the workspace root",
        ),
        (json!({"path": outside}), "outside the workspace root"),
        (json!({"path": "/dev/null"}), "device or NT-namespace path"),
        (
            json!({"path": "\\\\?\\UNC\\server\\share"}),
            "device or NT-namespace path",
        ),
        (
            json!({"path": "GLOBALROOT\\Device\\Harddisk0"}),
            "device or NT-namespace path",
        ),
    ];
    for (arguments, needle) in cases {
        let outcome = call(&runtime, "read_file", arguments.clone());
        let message = error_text(&outcome);
        assert!(
            message.contains(needle),
            "{arguments} expected {needle:?}, got {message}"
        );
    }

    // Credential stores are refused for read, write and patch.
    for (tool, arguments) in [
        ("read_file", json!({"path": ".env"})),
        ("write_file", json!({"path": ".env", "content": "X=1\n"})),
        (
            "patch",
            json!({"path": ".env", "old_string": "hunter2", "new_string": "x"}),
        ),
    ] {
        let outcome = call(&runtime, tool, arguments);
        assert!(error_text(&outcome).contains("credential"));
    }
    assert_eq!(
        fs::read_to_string(workspace.join(".env")).expect("env unchanged"),
        "SECRET=hunter2\n"
    );

    // A symlinked target outside the workspace is refused.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("outside.txt"), workspace.join("link.txt"))
            .expect("create escaping symlink");
        let linked = call(&runtime, "read_file", json!({"path": "link.txt"}));
        assert!(error_text(&linked).contains("outside the workspace root"));
    }

    assert_eq!(
        fs::read_to_string(base.join("outside.txt")).expect("outside unchanged"),
        "outside\n"
    );
    let _ = fs::remove_dir_all(base);
}

#[test]
fn search_pagination_hint_and_dense_matches() {
    let workspace = temp_workspace("search");
    let runtime = runtime(&workspace);
    for (name, body) in [
        ("a.txt", "needle one\nneedle two\nneedle three\n"),
        ("b.txt", "needle four\n"),
        ("c.txt", "needle five\n"),
        ("d.txt", "needle six\n"),
    ] {
        fs::write(workspace.join(name), body).expect("seed search file");
    }

    let paged = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "limit": 2}),
    ));
    assert_eq!(paged["total_count"], 6);
    assert_eq!(paged["truncated"], true);
    assert!(paged["_hint"]
        .as_str()
        .expect("pagination hint")
        .contains("Use offset=2 to see more"));

    let dense = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "limit": 50}),
    ));
    assert!(dense.get("matches").is_none(), "dense mode omits the array");
    assert!(dense["matches_format"]
        .as_str()
        .expect("dense format")
        .contains("path-grouped"));
    assert!(dense["matches_text"]
        .as_str()
        .expect("dense text")
        .contains("needle six"));

    cleanup(&workspace);
}

fn temp_home(label: &str) -> ProfileHome {
    let root = temp_base(label);
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

#[test]
fn project_show_list_switch_pin_fields_and_errors() {
    let home = temp_home("project");
    let runtime = ToolRuntime::production_for_home(home.clone());
    let folder = home.home.join("repo-one");

    let created = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Repo One", "path": folder.to_string_lossy()}),
    ));
    assert_eq!(created["success"], true);
    assert_eq!(created["slug"], "repo-one");
    assert_eq!(created["primary_path"], json!(folder.to_string_lossy()));
    assert!(created["id"].as_str().unwrap().starts_with("p_"));

    let again = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Another Name", "path": folder}),
    ));
    assert_eq!(again["id"], created["id"]);

    let listed = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "list"}),
    ));
    assert_eq!(listed["active_id"], Value::Null);
    assert_eq!(listed["projects"].as_array().expect("projects").len(), 1);
    assert_eq!(listed["projects"][0]["slug"], "repo-one");
    assert_eq!(listed["projects"][0]["active"], false);

    let shown = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "show", "name": "repo-one"}),
    ));
    assert_eq!(shown["id"], created["id"]);
    assert_eq!(shown["archived"], false);
    assert_eq!(shown["folders"].as_array().expect("folders").len(), 1);
    assert_eq!(shown["folders"][0]["path"], json!(folder.to_string_lossy()));
    assert_eq!(shown["folders"][0]["is_primary"], true);

    let switched = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "repo-one"}),
    ));
    assert_eq!(switched["success"], true);
    assert_eq!(switched["moved"], false);
    assert_eq!(switched["not_moved_reason"], "no calling session");

    let listed = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "list"}),
    ));
    assert_eq!(listed["active_id"], created["id"]);
    assert_eq!(listed["projects"][0]["active"], true);

    let missing = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "show", "name": "nope"}),
    ));
    assert_eq!(missing["success"], false);
    assert_eq!(missing["error"], "no project matching 'nope'");

    let missing_switch = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "nope"}),
    ));
    assert_eq!(missing_switch["error"], "no project matching 'nope'");

    let empty = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "   "}),
    ));
    assert_eq!(empty["success"], false);
    assert_eq!(empty["error"], "name is required");

    let pathless = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "create", "name": "Pathless"}),
    ));
    assert_eq!(pathless["primary_path"], Value::Null);
    let pathless_switch = ok_json(&call(
        &runtime,
        "desktop_project",
        json!({"action": "switch", "name": "pathless"}),
    ));
    assert_eq!(pathless_switch["moved"], false);
    assert_eq!(pathless_switch["not_moved_reason"], "project has no folder");

    let _ = fs::remove_dir_all(&home.home);
}

fn run_cli(args: &[&str]) -> Result<String, String> {
    let args = args.iter().map(OsString::from).collect::<Vec<_>>();
    cli::parse(args)
        .map_err(|error| error.to_string())
        .and_then(|cli| cli::execute(cli).map_err(|error| error.to_string()))
}

#[test]
fn project_cli_keeps_the_human_and_json_split() {
    let _guard = ENV_LOCK.lock().expect("env lock");
    let root = temp_base("project-cli");
    std::env::set_var("HERMEX_HOME", &root);

    let created = run_cli(&[
        "hermes",
        "project",
        "create",
        "CLI Project",
        "--path",
        root.to_str().expect("utf-8 temp path"),
    ])
    .expect("project create");
    let created: Value = serde_json::from_str(&created).expect("create is JSON");
    assert_eq!(created["success"], true);

    let machine = run_cli(&["hermes", "project", "list", "--json"]).expect("project list --json");
    let machine: Value = serde_json::from_str(&machine).expect("machine list is JSON");
    assert_eq!(machine["projects"].as_array().expect("projects").len(), 1);

    let human = run_cli(&["hermes", "project", "list"]).expect("project list");
    assert!(!human.trim_start().starts_with('{'), "{human}");
    assert!(human.contains("NAME"), "{human}");
    assert!(human.contains("CLI Project"), "{human}");

    std::env::remove_var("HERMEX_HOME");
    let _ = fs::remove_dir_all(&root);
}
