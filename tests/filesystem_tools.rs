//! Production-path witnesses for the filesystem tools lane.
//!
//! Every case enters through `hermes_agent_rs::tools::ToolRuntime::dispatch`
//! (or, for the agent-path case in `agent_tool_loop.rs`, through
//! `Agent::chat_with_tools`). Handlers are never called directly.

use hermes_agent_rs::tools::{
    oracle_tool, production_registry_with_workspace, DispatchLimits, DispatchOutcome,
    DispatchRequest, DispatchStatus, ToolErrorCode, ToolRuntime, MAX_WRITE_BYTES,
};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_base(label: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!(
        "hermes-rs-fs-tools-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).expect("create temp base");
    base
}

fn temp_workspace(label: &str) -> PathBuf {
    let ws = temp_base(label).join("ws");
    fs::create_dir_all(&ws).expect("create temp workspace");
    fs::canonicalize(&ws).expect("canonicalize temp workspace")
}

fn runtime(workspace: &Path) -> ToolRuntime {
    ToolRuntime::production_with_workspace(workspace.to_path_buf())
}

fn large_runtime(workspace: &Path) -> ToolRuntime {
    let limits = DispatchLimits::new(
        4 * 1024 * 1024,
        4 * 1024 * 1024,
        // Generous on purpose: this suite asserts filesystem behavior, not the deadline, and a
        // 5s budget lost the race to a loaded machine more than once.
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

fn error_json(outcome: &DispatchOutcome) -> Value {
    assert_ne!(
        outcome.status,
        DispatchStatus::Ok,
        "expected failure: {}",
        outcome.content
    );
    serde_json::from_str(&outcome.content).expect("error outcome is JSON")
}

#[test]
fn schemas_match_oracle_and_register_in_production() {
    let workspace = temp_workspace("schemas");
    let runtime = runtime(&workspace);
    for name in ["read_file", "write_file", "patch", "search_files"] {
        assert!(
            runtime.registry().get(name).is_some(),
            "{name} is registered"
        );
        let oracle = oracle_tool(name).expect("oracle catalogue entry");
        let definition = runtime
            .definitions()
            .into_iter()
            .find(|definition| definition["function"]["name"] == name)
            .expect("definition is exported");
        let parameters = &definition["function"]["parameters"];
        let mut required: Vec<&str> = parameters["required"]
            .as_array()
            .expect("required array")
            .iter()
            .map(|value| value.as_str().expect("required name"))
            .collect();
        let mut oracle_required: Vec<&str> = oracle.required.to_vec();
        required.sort_unstable();
        oracle_required.sort_unstable();
        assert_eq!(required, oracle_required, "{name} required parity");
    }
    let definitions = runtime.definitions();
    let read = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "read_file")
        .expect("read_file definition");
    assert_eq!(
        read["function"]["parameters"]["properties"]["limit"]["maximum"], 2000,
        "oracle read_file limit maximum is preserved"
    );
    let search = definitions
        .iter()
        .find(|definition| definition["function"]["name"] == "search_files")
        .expect("search_file definition");
    assert_eq!(
        search["function"]["parameters"]["properties"]["target"]["enum"],
        json!(["content", "files"])
    );
    assert_eq!(
        search["function"]["parameters"]["properties"]["output_mode"]["enum"],
        json!(["content", "files_only", "count"])
    );
    fs::remove_dir_all(workspace.parent().expect("base")).expect("cleanup");
}

#[test]
fn write_read_patch_search_round_trip() {
    let workspace = temp_workspace("round-trip");
    let runtime = runtime(&workspace);

    let written = ok_json(&call(
        &runtime,
        "write_file",
        json!({"path": "nested/dir/file.txt", "content": "alpha\nbeta\ngamma\n"}),
    ));
    assert_eq!(written["bytes_written"], 17);
    assert_eq!(written["dirs_created"], true);
    assert_eq!(written["verified"], true);
    let resolved = Path::new(written["resolved_path"].as_str().expect("resolved path"));
    assert!(
        resolved.ends_with(Path::new("nested").join("dir").join("file.txt")),
        "resolved path: {}",
        resolved.display()
    );
    assert!(
        resolved.starts_with(&workspace),
        "resolved path escaped the workspace: {}",
        resolved.display()
    );

    let read = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "nested/dir/file.txt"}),
    ));
    assert_eq!(read["content"], "1|alpha\n2|beta\n3|gamma");
    assert_eq!(read["total_lines"], 3);
    assert_eq!(read["file_size"], 17);
    assert_eq!(read["truncated"], false);

    let page = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "nested/dir/file.txt", "offset": 2, "limit": 1}),
    ));
    assert_eq!(page["content"], "2|beta");
    assert_eq!(page["truncated"], true);
    assert!(page["hint"].as_str().expect("hint").contains("offset=3"));

    let tail = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "nested/dir/file.txt", "offset": -1}),
    ));
    assert_eq!(tail["content"], "3|gamma");

    let patched = ok_json(&call(
        &runtime,
        "patch",
        json!({"path": "nested/dir/file.txt", "old_string": "beta", "new_string": "BETA"}),
    ));
    assert_eq!(patched["success"], true);
    assert!(patched["diff"].as_str().expect("diff").contains("-beta"));
    assert!(patched["diff"].as_str().expect("diff").contains("+BETA"));
    assert_eq!(
        patched["files_modified"].as_array().expect("files").len(),
        1
    );

    let reread = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "nested/dir/file.txt"}),
    ));
    assert_eq!(reread["content"], "1|alpha\n2|BETA\n3|gamma");

    let found = ok_json(&call(&runtime, "search_files", json!({"pattern": "BETA"})));
    assert_eq!(found["total_count"], 1);
    assert_eq!(found["matches"][0]["path"], "nested/dir/file.txt");
    assert_eq!(found["matches"][0]["line"], 2);
    assert_eq!(found["matches"][0]["content"], "BETA");

    let files = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "*.txt", "target": "files"}),
    ));
    assert_eq!(files["files"], json!(["nested/dir/file.txt"]));

    let counts = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "BETA", "output_mode": "count"}),
    ));
    assert_eq!(counts["counts"], json!({"nested/dir/file.txt": 1}));

    fs::remove_dir_all(workspace.parent().expect("base")).expect("cleanup");
}

#[test]
fn read_truncation_metadata_and_long_line_clamp() {
    let workspace = temp_workspace("truncation");
    let runtime = large_runtime(&workspace);

    let mut body = String::new();
    for index in 1..=300 {
        body.push_str(&format!("line-{index}-{}", "x".repeat(500)));
        body.push('\n');
    }
    fs::write(workspace.join("big.txt"), &body).expect("seed big file");

    let read = ok_json(&call(
        &runtime,
        "read_file",
        json!({"path": "big.txt", "limit": 2000}),
    ));
    assert_eq!(read["total_lines"], 300);
    assert_eq!(read["truncated"], true);
    assert_eq!(read["truncated_by"], "bytes");
    assert!(read["next_offset"].as_u64().expect("next_offset") > 1);
    assert!(read["content"].as_str().expect("content").len() <= 100_000);
    assert!(read["hint"]
        .as_str()
        .expect("hint")
        .contains("Partial read"));

    fs::write(
        workspace.join("long.txt"),
        format!("{}\nshort\n", "y".repeat(3000)),
    )
    .expect("seed long-line file");
    let long_read = ok_json(&call(&runtime, "read_file", json!({"path": "long.txt"})));
    assert_eq!(long_read["truncated_lines"], true);
    assert!(long_read["content"]
        .as_str()
        .expect("content")
        .contains("... [truncated]"));

    fs::remove_dir_all(workspace.parent().expect("base")).expect("cleanup");
}

#[test]
fn directory_read_lists_without_credential_entries() {
    let workspace = temp_workspace("listing");
    let runtime = runtime(&workspace);
    fs::create_dir_all(workspace.join("sub")).expect("create subdir");
    fs::write(workspace.join("sub/a.txt"), "a\n").expect("seed a");
    fs::write(workspace.join("sub/.env"), "SECRET=1\n").expect("seed env");
    fs::create_dir_all(workspace.join("sub/inner")).expect("create inner");

    let listing = ok_json(&call(&runtime, "read_file", json!({"path": "sub"})));
    assert_eq!(listing["is_directory"], true);
    assert_eq!(listing["total_entries"], 2);
    let content = listing["content"].as_str().expect("listing content");
    assert!(content.contains("a.txt"), "{content}");
    assert!(content.contains("inner/"), "{content}");
    assert!(!content.contains(".env"), "{content}");

    fs::remove_dir_all(workspace.parent().expect("base")).expect("cleanup");
}

#[test]
fn negatives_fail_closed_and_preserve_files() {
    let base = temp_base("negatives");
    let workspace = base.join("ws");
    fs::create_dir_all(&workspace).expect("workspace");
    let workspace = fs::canonicalize(&workspace).expect("canonical workspace");
    let runtime = large_runtime(&workspace);

    fs::write(base.join("outside.txt"), "outside\n").expect("seed outside file");
    fs::write(workspace.join("keep.txt"), "one\ntwo\none\n").expect("seed keep");
    fs::write(workspace.join(".env"), "SECRET=hunter2\n").expect("seed env");
    fs::create_dir_all(workspace.join("adir")).expect("seed dir");
    fs::write(workspace.join("binary.txt"), [0u8, 1, 2, 0]).expect("seed binary");

    // Missing file.
    let missing = call(&runtime, "read_file", json!({"path": "nope.txt"}));
    assert_eq!(missing.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&missing)["error"]
        .as_str()
        .expect("error")
        .contains("not found"));

    // `..` and absolute escapes.
    for raw in ["../outside.txt", "sub/../../outside.txt"] {
        let escaped = call(&runtime, "read_file", json!({"path": raw}));
        assert_eq!(escaped.code, Some(ToolErrorCode::HandlerError), "{raw}");
        assert!(error_json(&escaped)["error"]
            .as_str()
            .expect("error")
            .contains("outside the workspace root"));
    }
    let absolute = base.join("outside.txt");
    let escaped = call(
        &runtime,
        "read_file",
        json!({"path": absolute.to_string_lossy()}),
    );
    assert_eq!(escaped.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&escaped)["error"]
        .as_str()
        .expect("error")
        .contains("outside the workspace root"));

    // Symlink escape.
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(base.join("outside.txt"), workspace.join("link.txt"))
            .expect("create escaping symlink");
        let linked = call(&runtime, "read_file", json!({"path": "link.txt"}));
        assert_eq!(linked.code, Some(ToolErrorCode::HandlerError));
        assert!(error_json(&linked)["error"]
            .as_str()
            .expect("error")
            .contains("outside the workspace root"));
    }

    // Credential paths refuse read, write, and patch; content is unchanged.
    for outcome in [
        call(&runtime, "read_file", json!({"path": ".env"})),
        call(
            &runtime,
            "write_file",
            json!({"path": ".env", "content": "X=1\n"}),
        ),
        call(
            &runtime,
            "patch",
            json!({"path": ".env", "old_string": "hunter2", "new_string": "x"}),
        ),
    ] {
        assert_eq!(outcome.code, Some(ToolErrorCode::HandlerError));
        assert!(error_json(&outcome)["error"]
            .as_str()
            .expect("error")
            .contains("credential"));
    }
    assert_eq!(
        fs::read_to_string(workspace.join(".env")).expect("env unchanged"),
        "SECRET=hunter2\n"
    );

    // Binary content refuses a text read.
    let binary = call(&runtime, "read_file", json!({"path": "binary.txt"}));
    assert_eq!(binary.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&binary)["error"]
        .as_str()
        .expect("error")
        .contains("binary"));

    // Directory as a write target refuses and stays a directory.
    let dir_write = call(
        &runtime,
        "write_file",
        json!({"path": "adir", "content": "nope\n"}),
    );
    assert_eq!(dir_write.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&dir_write)["error"]
        .as_str()
        .expect("error")
        .contains("directory"));
    assert!(workspace.join("adir").is_dir());

    // Oversized and NUL-bearing writes refuse before creating anything.
    let oversized = "x".repeat(MAX_WRITE_BYTES + 1);
    let big = call(
        &runtime,
        "write_file",
        json!({"path": "big.txt", "content": oversized}),
    );
    assert_eq!(big.code, Some(ToolErrorCode::HandlerError));
    assert!(!workspace.join("big.txt").exists());
    let nul = call(
        &runtime,
        "write_file",
        json!({"path": "nul.txt", "content": "a\u{0}b"}),
    );
    assert_eq!(nul.code, Some(ToolErrorCode::HandlerError));
    assert!(!workspace.join("nul.txt").exists());

    // Patch misses and ambiguity leave bytes untouched; replace_all works.
    let before = fs::read(workspace.join("keep.txt")).expect("keep before");
    let miss = call(
        &runtime,
        "patch",
        json!({"path": "keep.txt", "old_string": "absent", "new_string": "x"}),
    );
    assert_eq!(miss.code, Some(ToolErrorCode::HandlerError));
    assert_eq!(
        fs::read(workspace.join("keep.txt")).expect("keep after miss"),
        before
    );

    let ambiguous = call(
        &runtime,
        "patch",
        json!({"path": "keep.txt", "old_string": "one", "new_string": "1"}),
    );
    assert_eq!(ambiguous.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&ambiguous)["error"]
        .as_str()
        .expect("error")
        .contains("occurs 2 times"));
    assert_eq!(
        fs::read(workspace.join("keep.txt")).expect("keep after ambiguous"),
        before
    );

    let replaced = ok_json(&call(
        &runtime,
        "patch",
        json!({
            "path": "keep.txt",
            "old_string": "one",
            "new_string": "1",
            "replace_all": true
        }),
    ));
    assert_eq!(replaced["success"], true);
    assert_eq!(
        fs::read_to_string(workspace.join("keep.txt")).expect("keep after replace_all"),
        "1\ntwo\n1\n"
    );

    // Schema-level invalid arguments fail at dispatch, before any handler.
    let missing_arg = call(&runtime, "read_file", json!({}));
    assert_eq!(missing_arg.status, DispatchStatus::Rejected);
    assert!(error_json(&missing_arg)["error"]
        .as_str()
        .expect("error")
        .contains("path"));
    let out_of_range = call(
        &runtime,
        "read_file",
        json!({"path": "keep.txt", "limit": 2001}),
    );
    assert_eq!(out_of_range.status, DispatchStatus::Rejected);

    // Search with no workspace root fails closed.
    let rootless = ToolRuntime::production_with_root(None);
    let unrooted = call(&rootless, "search_files", json!({"pattern": "one"}));
    assert_eq!(unrooted.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&unrooted)["error"]
        .as_str()
        .expect("error")
        .contains("no workspace root"));

    // Empty content pattern and malformed regex fail in-handler.
    let empty_pattern = call(&runtime, "search_files", json!({"pattern": ""}));
    assert_eq!(empty_pattern.code, Some(ToolErrorCode::HandlerError));
    let bad_regex = call(&runtime, "search_files", json!({"pattern": "["}));
    assert_eq!(bad_regex.code, Some(ToolErrorCode::HandlerError));
    assert!(error_json(&bad_regex)["error"]
        .as_str()
        .expect("error")
        .contains("invalid regex"));

    fs::remove_dir_all(&base).expect("cleanup");
}

#[test]
fn search_modes_filters_and_pagination() {
    let workspace = temp_workspace("search");
    let runtime = runtime(&workspace);
    fs::create_dir_all(workspace.join("sub")).expect("sub");
    fs::create_dir_all(workspace.join("node_modules")).expect("ignored dir");
    fs::write(workspace.join("a.py"), "needle one\nplain\n").expect("a.py");
    fs::write(workspace.join("b.txt"), "needle two\nneedle three\n").expect("b.txt");
    fs::write(workspace.join("sub/c.py"), "other\n").expect("c.py");
    fs::write(workspace.join("node_modules/x.py"), "needle hidden\n").expect("x.py");
    fs::write(workspace.join(".env"), "needle secret\n").expect("env");
    fs::write(workspace.join(".hidden.py"), "needle hidden\n").expect("hidden");

    let content = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle"}),
    ));
    assert_eq!(content["total_count"], 3);
    let paths: Vec<&str> = content["matches"]
        .as_array()
        .expect("matches")
        .iter()
        .map(|row| row["path"].as_str().expect("path"))
        .collect();
    assert_eq!(paths, ["a.py", "b.txt", "b.txt"]);
    assert!(content["_omitted"]
        .as_str()
        .expect("omitted note")
        .contains("1 result(s) omitted"));

    let globbed = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "file_glob": "*.py"}),
    ));
    assert_eq!(globbed["total_count"], 1);
    assert_eq!(globbed["matches"][0]["path"], "a.py");

    let counts = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "output_mode": "count"}),
    ));
    assert_eq!(counts["counts"], json!({"a.py": 1, "b.txt": 2}));

    let files_only = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "output_mode": "files_only"}),
    ));
    assert_eq!(files_only["files"], json!(["a.py", "b.txt"]));

    let by_name = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "*.py", "target": "files"}),
    ));
    assert_eq!(by_name["files"], json!(["a.py", "sub/c.py"]));

    let paged = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle", "limit": 1, "offset": 1}),
    ));
    assert_eq!(paged["total_count"], 3);
    assert_eq!(paged["matches"].as_array().expect("page").len(), 1);
    assert_eq!(paged["matches"][0]["path"], "b.txt");
    assert_eq!(paged["matches"][0]["line"], 1);
    assert_eq!(paged["truncated"], true);

    let with_context = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle two", "context": 1}),
    ));
    let context_lines: Vec<&str> = with_context["matches"]
        .as_array()
        .expect("context matches")
        .iter()
        .map(|row| row["content"].as_str().expect("content"))
        .collect();
    assert_eq!(context_lines, ["needle two", "needle three"]);

    let regex = ok_json(&call(
        &runtime,
        "search_files",
        json!({"pattern": "needle th(re)+e$"}),
    ));
    assert_eq!(regex["total_count"], 1);
    assert_eq!(regex["matches"][0]["path"], "b.txt");

    fs::remove_dir_all(workspace.parent().expect("base")).expect("cleanup");
}
