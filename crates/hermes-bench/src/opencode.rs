//! OpenCode substrate launcher.
//!
//! The reference `run_argv` starts the upstream checkout through `bun`. This
//! brief locates a CLI instead: `HERMES_OPENCODE_BIN`, or `opencode` on `PATH`.
//! The arguments after the binary are the reference `run` contract. Argv is a
//! `Vec<String>` passed to `Command`; it is never joined into a shell string.

use std::env;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hermes_harness::SurfaceSpec;
use serde_json::{Map, Number, Value};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::substrate::{LaunchOutcome, LaunchRequest, Substrate, SubstrateError};

/// Reference output-token ceiling (`OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX`).
pub const OUTPUT_TOKEN_MAX: u32 = 64_000;

const COST_KEYS: &[&str] = &["total_cost_usd", "cost_usd", "usd", "cost"];
const NEST_KEYS: &[&str] = &["info", "session", "usage", "data", "result"];

/// Numeric cost found in CLI output, or an explicit "not reported".
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReportedCost {
    pub usd: f64,
    /// `false` when no numeric cost field was present. `usd` is then `0.0`.
    pub reported: bool,
}

/// Optional flags from the reference `run_argv`.
#[derive(Debug, Clone, Copy)]
pub struct OpencodeLaunchOpts<'a> {
    pub title: &'a str,
    pub agent: &'a str,
    pub variant: Option<&'a str>,
    pub session: Option<&'a str>,
}

impl Default for OpencodeLaunchOpts<'static> {
    fn default() -> Self {
        Self {
            title: "adapt",
            agent: "",
            variant: None,
            session: None,
        }
    }
}

impl<'a> OpencodeLaunchOpts<'a> {
    /// Reference defaults: title `adapt`, no agent, variant, or session.
    pub fn new(title: &'a str) -> Self {
        Self {
            title,
            agent: "",
            variant: None,
            session: None,
        }
    }
}

/// OpenCode CLI launcher.
#[derive(Debug, Clone)]
pub struct OpencodeSubstrate {
    bin: Option<PathBuf>,
    title: String,
    agent: String,
    variant: Option<String>,
    session: Option<String>,
}

impl Default for OpencodeSubstrate {
    fn default() -> Self {
        Self::new()
    }
}

impl OpencodeSubstrate {
    /// Resolve the binary at launch time from `HERMES_OPENCODE_BIN` or `PATH`.
    pub fn new() -> Self {
        Self {
            bin: None,
            title: "adapt".to_string(),
            agent: String::new(),
            variant: None,
            session: None,
        }
    }

    /// Use this binary and do not consult the environment.
    /// A path that is not a file becomes [`SubstrateError::NotInstalled`].
    pub fn with_bin(mut self, bin: impl Into<PathBuf>) -> Self {
        self.bin = Some(bin.into());
        self
    }

    /// Session title passed as `--title`. The reference default is `adapt`.
    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = title.into();
        self
    }

    /// Optional `--agent`. Empty omits the flag, matching the reference.
    pub fn with_agent(mut self, agent: impl Into<String>) -> Self {
        self.agent = agent.into();
        self
    }

    /// Optional `--variant`.
    pub fn with_variant(mut self, variant: impl Into<String>) -> Self {
        self.variant = Some(variant.into());
        self
    }

    /// Optional `--session`.
    pub fn with_session(mut self, session: impl Into<String>) -> Self {
        self.session = Some(session.into());
        self
    }

    fn opts(&self) -> OpencodeLaunchOpts<'_> {
        OpencodeLaunchOpts {
            title: &self.title,
            agent: &self.agent,
            variant: self.variant.as_deref(),
            session: self.session.as_deref(),
        }
    }
}

impl Substrate for OpencodeSubstrate {
    fn surface(&self) -> SurfaceSpec {
        hermes_harness::opencode_like()
    }

    async fn launch(&self, req: LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
        let bin = resolve_opencode_bin(self.bin.as_deref())?;
        if !req.harness_dir.is_dir() {
            return Err(SubstrateError::Spawn(format!(
                "harness_dir does not exist: {}",
                req.harness_dir.display()
            )));
        }
        if !req.work_dir.is_dir() {
            return Err(SubstrateError::Spawn(format!(
                "work_dir does not exist: {}",
                req.work_dir.display()
            )));
        }
        let argv = opencode_argv(
            &bin,
            &req.task_prompt,
            &req.work_dir,
            &req.model,
            &self.opts(),
        );
        run_argv(&argv, &req).await
    }
}

/// Locate the OpenCode CLI.
///
/// An explicit path, or `HERMES_OPENCODE_BIN` when `explicit` is `None`, is used
/// as given. A missing file is [`SubstrateError::NotInstalled`] and does not
/// fall back to `PATH`. `PATH` is searched only when no override is set.
pub fn resolve_opencode_bin(explicit: Option<&Path>) -> Result<PathBuf, SubstrateError> {
    if let Some(path) = explicit {
        return require_bin(path, "explicit binary");
    }
    match env::var("HERMES_OPENCODE_BIN") {
        Ok(val) if val.trim().is_empty() => Err(SubstrateError::NotInstalled(
            "HERMES_OPENCODE_BIN is set but empty. Point it at the opencode binary. A missing CLI is not a successful run.".to_string(),
        )),
        Ok(val) => {
            let path = PathBuf::from(&val);
            if path.is_file() {
                Ok(path)
            } else if is_bare_name(&path) {
                search_path(&path).ok_or_else(|| {
                    SubstrateError::NotInstalled(format!(
                        "OpenCode CLI `{val}` from HERMES_OPENCODE_BIN was not found on PATH. A missing CLI is not a successful run."
                    ))
                })
            } else {
                Err(SubstrateError::NotInstalled(format!(
                    "OpenCode CLI not found at {val} (HERMES_OPENCODE_BIN). Install opencode or point HERMES_OPENCODE_BIN at the binary. A missing CLI is not a successful run."
                )))
            }
        }
        Err(env::VarError::NotUnicode(_)) => Err(SubstrateError::NotInstalled(
            "HERMES_OPENCODE_BIN is not valid Unicode".to_string(),
        )),
        Err(env::VarError::NotPresent) => search_path(Path::new("opencode")).ok_or_else(|| {
            SubstrateError::NotInstalled(
                "opencode not found on PATH. Install it or set HERMES_OPENCODE_BIN to the binary. A missing CLI is not a successful run.".to_string(),
            )
        }),
    }
}

fn require_bin(path: &Path, origin: &str) -> Result<PathBuf, SubstrateError> {
    if path.is_file() {
        Ok(path.to_path_buf())
    } else {
        Err(SubstrateError::NotInstalled(format!(
            "OpenCode CLI not found at {} ({origin}). A missing CLI is not a successful run.",
            path.display()
        )))
    }
}

fn is_bare_name(path: &Path) -> bool {
    path.components().count() == 1
}

fn search_path(name: &Path) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    let file_name = name.file_name()?;
    let candidates = candidate_names(file_name);
    for dir in env::split_paths(&path_var) {
        for candidate in &candidates {
            let full = dir.join(candidate);
            if full.is_file() {
                return Some(full);
            }
        }
    }
    None
}

fn candidate_names(file_name: &OsStr) -> Vec<std::ffi::OsString> {
    #[cfg(windows)]
    let mut names = vec![file_name.to_os_string()];
    #[cfg(not(windows))]
    let names = vec![file_name.to_os_string()];
    #[cfg(windows)]
    {
        let base = file_name.to_string_lossy();
        if !base.contains('.') {
            for ext in ["exe", "cmd", "bat"] {
                names.push(format!("{base}.{ext}").into());
            }
        }
    }
    names
}

/// Reference `run` argv. `prompt` is one element, even when it contains spaces
/// or shell metacharacters.
pub fn opencode_argv(
    bin: &Path,
    prompt: &str,
    workspace: &Path,
    model: &str,
    opts: &OpencodeLaunchOpts<'_>,
) -> Vec<String> {
    let mut argv = vec![
        path_key(bin),
        "run".to_string(),
        prompt.to_string(),
        "--dir".to_string(),
        path_key(workspace),
        "--model".to_string(),
        model.to_string(),
        "--title".to_string(),
        opts.title.to_string(),
        "--format".to_string(),
        "json".to_string(),
    ];
    if !opts.agent.is_empty() {
        argv.push("--agent".to_string());
        argv.push(opts.agent.to_string());
    }
    if let Some(variant) = opts.variant {
        argv.push("--variant".to_string());
        argv.push(variant.to_string());
    }
    if let Some(session) = opts.session {
        argv.push("--session".to_string());
        argv.push(session.to_string());
    }
    argv
}

/// `OPENCODE_PERMISSION` JSON: deny every external directory except the workspace.
pub fn opencode_permission(workspace: &Path, extra_allowed: &[PathBuf]) -> String {
    let mut allow = Map::new();
    allow.insert("*".to_string(), Value::String("deny".to_string()));
    insert_allow(&mut allow, workspace);
    for root in extra_allowed {
        insert_allow(&mut allow, root);
    }
    let mut root = Map::new();
    root.insert("external_directory".to_string(), Value::Object(allow));
    Value::Object(root).to_string()
}

fn insert_allow(allow: &mut Map<String, Value>, root: &Path) {
    let key = path_key(root);
    allow.insert(key.clone(), Value::String("allow".to_string()));
    allow.insert(format!("{key}/**"), Value::String("allow".to_string()));
}

fn path_key(path: &Path) -> String {
    path.as_os_str().to_string_lossy().into_owned()
}

/// Pull a cost out of OpenCode `--format json` output.
///
/// JSONL events are scanned in order. The last object that carries a numeric
/// `total_cost_usd`, `cost_usd`, `usd`, or `cost` (top-level, else one of
/// `info` / `session` / `usage` / `data` / `result`) wins. Costs are not summed.
/// A present cost field that is not a number is [`SubstrateError::Parse`].
/// When nothing reports a cost, `usd` is `0.0` and `reported` is `false`.
pub fn extract_cost(stdout: &str) -> Result<ReportedCost, SubstrateError> {
    let mut found: Option<f64> = None;
    let mut saw_json_line = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        saw_json_line = true;
        if let Some(cost) = cost_in_value(&value)? {
            found = Some(cost);
        }
    }
    if found.is_none() && !saw_json_line {
        let trimmed = stdout.trim();
        if trimmed.starts_with('{') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(cost) = cost_in_value(&value)? {
                    found = Some(cost);
                }
            }
        }
    }
    Ok(match found {
        Some(usd) => ReportedCost {
            usd,
            reported: true,
        },
        None => ReportedCost {
            usd: 0.0,
            reported: false,
        },
    })
}

fn cost_in_value(value: &Value) -> Result<Option<f64>, SubstrateError> {
    let Some(obj) = value.as_object() else {
        return Ok(None);
    };
    if let Some(cost) = pick_cost(obj)? {
        return Ok(Some(cost));
    }
    for key in NEST_KEYS {
        if let Some(child) = obj.get(*key).and_then(Value::as_object) {
            if let Some(cost) = pick_cost(child)? {
                return Ok(Some(cost));
            }
        }
    }
    Ok(None)
}

fn pick_cost(obj: &Map<String, Value>) -> Result<Option<f64>, SubstrateError> {
    for key in COST_KEYS {
        let Some(value) = obj.get(*key) else {
            continue;
        };
        match value {
            Value::Null => continue,
            Value::Number(number) => return number_cost(key, number),
            _ => {
                return Err(SubstrateError::Parse(format!(
                    "cost field {key} is not a number"
                )));
            }
        }
    }
    Ok(None)
}

fn number_cost(key: &str, number: &Number) -> Result<Option<f64>, SubstrateError> {
    match number.as_f64() {
        Some(value) => Ok(Some(value)),
        None => Err(SubstrateError::Parse(format!(
            "cost field {key} is not a finite number"
        ))),
    }
}

async fn run_argv(argv: &[String], req: &LaunchRequest) -> Result<LaunchOutcome, SubstrateError> {
    let program = argv.first().ok_or_else(|| {
        SubstrateError::Spawn("argv is empty; refusing to invoke a shell".to_string())
    })?;
    let mut cmd = Command::new(program);
    cmd.args(&argv[1..])
        .current_dir(&req.work_dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .env(
            "OPENCODE_PERMISSION",
            opencode_permission(&req.work_dir, &[]),
        )
        .env(
            "OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX",
            OUTPUT_TOKEN_MAX.to_string(),
        );
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);

    let mut child = cmd
        .spawn()
        .map_err(|err| SubstrateError::Spawn(format!("failed to spawn {program}: {err}")))?;
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| SubstrateError::Spawn("stdout pipe was not opened".to_string()))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| SubstrateError::Spawn("stderr pipe was not opened".to_string()))?;
    let stdout_task = tokio::spawn(read_owned(stdout_pipe));
    let stderr_task = tokio::spawn(read_owned(stderr_pipe));

    let status = match tokio::time::timeout(req.timeout, child.wait()).await {
        Err(_elapsed) => {
            if let Err(err) = child.kill().await {
                if err.kind() != std::io::ErrorKind::InvalidInput {
                    let _ = child.start_kill();
                }
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
            stdout_task.abort();
            stderr_task.abort();
            return Err(SubstrateError::Timeout);
        }
        Ok(Err(err)) => {
            stdout_task.abort();
            stderr_task.abort();
            return Err(SubstrateError::Spawn(format!("wait failed: {err}")));
        }
        Ok(Ok(status)) => status,
    };

    let stdout_bytes = join_pipe(stdout_task, "stdout").await?;
    let stderr_bytes = join_pipe(stderr_task, "stderr").await?;
    let stdout_text = String::from_utf8_lossy(&stdout_bytes).into_owned();
    let stderr_text = String::from_utf8_lossy(&stderr_bytes).into_owned();
    let cost = extract_cost(&stdout_text)?;
    let code = status.code();
    Ok(LaunchOutcome {
        exit_code: code,
        stdout: stdout_text,
        stderr: stderr_text,
        usd: cost.usd,
        cost_reported: cost.reported,
        delivered: code == Some(0),
    })
}

async fn read_owned(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    pipe.read_to_end(&mut buf).await?;
    Ok(buf)
}

async fn join_pipe(
    task: tokio::task::JoinHandle<std::io::Result<Vec<u8>>>,
    label: &str,
) -> Result<Vec<u8>, SubstrateError> {
    match task.await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(err)) => Err(SubstrateError::Spawn(format!("{label}: {err}"))),
        Err(err) => Err(SubstrateError::Spawn(format!("{label} task: {err}"))),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use std::sync::OnceLock;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn dummy_request() -> LaunchRequest {
        LaunchRequest {
            harness_dir: PathBuf::from("missing-harness-dir"),
            task_prompt: "hello".to_string(),
            work_dir: PathBuf::from("missing-work-dir"),
            model: "test-model".to_string(),
            timeout: Duration::from_secs(2),
        }
    }

    fn block_on<F: std::future::Future>(fut: F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(fut)
    }

    fn run_inner(test_name: &str, bin: &str) -> std::process::Output {
        let exe = env::current_exe().expect("current_exe");
        StdCommand::new(exe)
            .env("HERMES_BENCH_INNER", "1")
            .env("HERMES_OPENCODE_BIN", bin)
            .arg("--exact")
            .arg(test_name)
            .arg("--nocapture")
            .output()
            .expect("spawn inner test")
    }

    fn assert_inner_ok(out: &std::process::Output) {
        if !out.status.success() {
            panic!(
                "inner test failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn argv_matches_opencode_reference() {
        let argv = opencode_argv(
            Path::new("/opt/opencode"),
            "do the thing",
            Path::new("/work/tree"),
            "gpt-test",
            &OpencodeLaunchOpts::default(),
        );
        assert_eq!(
            argv,
            vec![
                path_key(Path::new("/opt/opencode")),
                "run".to_string(),
                "do the thing".to_string(),
                "--dir".to_string(),
                path_key(Path::new("/work/tree")),
                "--model".to_string(),
                "gpt-test".to_string(),
                "--title".to_string(),
                "adapt".to_string(),
                "--format".to_string(),
                "json".to_string(),
            ]
        );
    }

    #[test]
    fn argv_includes_agent_variant_and_session() {
        let opts = OpencodeLaunchOpts {
            title: "cell",
            agent: "build",
            variant: Some("high"),
            session: Some("sess-1"),
        };
        let argv = opencode_argv(
            Path::new("opencode"),
            "prompt",
            Path::new("workspace"),
            "model-a",
            &opts,
        );
        assert_eq!(
            argv,
            vec![
                "opencode".to_string(),
                "run".to_string(),
                "prompt".to_string(),
                "--dir".to_string(),
                "workspace".to_string(),
                "--model".to_string(),
                "model-a".to_string(),
                "--title".to_string(),
                "cell".to_string(),
                "--format".to_string(),
                "json".to_string(),
                "--agent".to_string(),
                "build".to_string(),
                "--variant".to_string(),
                "high".to_string(),
                "--session".to_string(),
                "sess-1".to_string(),
            ]
        );
    }

    #[test]
    fn argv_does_not_split_prompt_on_shell_metacharacters() {
        let prompt = r#"hello "; rm -rf / && echo pwned"#;
        let argv = opencode_argv(
            Path::new("opencode"),
            prompt,
            Path::new("work"),
            "m",
            &OpencodeLaunchOpts::default(),
        );
        assert_eq!(argv.len(), 11);
        assert_eq!(argv[2], prompt);
        let joined = argv.join(" ");
        assert_ne!(joined, argv[0]);
        assert!(!argv.iter().any(|arg| arg.contains(" && ") && arg != prompt));
    }

    #[test]
    fn missing_env_override_is_not_installed() {
        const NAME: &str = "missing_env_override_is_not_installed";
        if env::var("HERMES_BENCH_INNER").ok().as_deref() == Some("1") {
            let err = block_on(OpencodeSubstrate::new().launch(dummy_request()))
                .expect_err("missing CLI must not succeed");
            assert!(err.is_not_installed(), "{err}");
            assert!(err.to_string().contains("HERMES_OPENCODE_BIN"), "{err}");
            return;
        }
        let out = run_inner(NAME, r"C:\no\such\opencode-w4.exe");
        assert_inner_ok(&out);
    }

    #[test]
    fn empty_env_override_is_not_installed() {
        const NAME: &str = "empty_env_override_is_not_installed";
        if env::var("HERMES_BENCH_INNER").ok().as_deref() == Some("1") {
            let err = block_on(OpencodeSubstrate::new().launch(dummy_request()))
                .expect_err("empty override must not succeed");
            assert!(err.is_not_installed(), "{err}");
            assert!(err.to_string().contains("empty"), "{err}");
            return;
        }
        let out = run_inner(NAME, "   ");
        assert_inner_ok(&out);
    }

    #[test]
    fn explicit_missing_bin_is_not_installed() {
        let err = block_on(
            OpencodeSubstrate::new()
                .with_bin(PathBuf::from(r"C:\no\such\opencode-explicit.exe"))
                .launch(dummy_request()),
        )
        .expect_err("explicit missing bin must not succeed");
        assert!(matches!(err, SubstrateError::NotInstalled(_)), "{err}");
    }

    fn fixture_bin() -> PathBuf {
        static BIN: OnceLock<PathBuf> = OnceLock::new();
        BIN.get_or_init(compile_fixture).clone()
    }

    fn compile_fixture() -> PathBuf {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join("bench-fixture");
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let src = dir.join("fixture.rs");
        let exe = dir.join(format!("fixture{}", env::consts::EXE_SUFFIX));
        std::fs::write(&src, FIXTURE_SRC).expect("write fixture");
        let out = StdCommand::new("rustc")
            .arg(&src)
            .arg("-o")
            .arg(&exe)
            .output()
            .expect("invoke rustc for the fixture");
        if !out.status.success() {
            panic!(
                "rustc fixture failed\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
        exe
    }

    const FIXTURE_SRC: &str = r##"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    for (i, arg) in args.iter().enumerate() {
        eprintln!("ARG {i} {arg}");
    }
    let prompt = args.get(2).map(String::as_str).unwrap_or("");
    match prompt {
        "__sleep__" => std::thread::sleep(std::time::Duration::from_secs(60)),
        "__fail__" => std::process::exit(3),
        "__badcost__" => println!("{}", "{\"cost\":\"nope\"}"),
        "__nocost__" => println!("{}", "{\"type\":\"text\",\"text\":\"hello\"}"),
        "__cost__" => println!("{}", "{\"total_cost_usd\":0.125}"),
        "__env__" => {
            let perm = std::env::var("OPENCODE_PERMISSION").unwrap_or_default();
            let max = std::env::var("OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX").unwrap_or_default();
            println!("PERM {perm}");
            println!("MAX {max}");
        }
        _ => {}
    }
}
"##;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = env::temp_dir().join(format!(
                "hermes-bench-{label}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn launch_req(root: &Path, prompt: &str, timeout: Duration) -> LaunchRequest {
        let harness = root.join("harness");
        let work = root.join("work");
        std::fs::create_dir_all(&harness).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        LaunchRequest {
            harness_dir: harness,
            task_prompt: prompt.to_string(),
            work_dir: work,
            model: "fixture-model".to_string(),
            timeout,
        }
    }

    fn observed_argv(stderr: &str) -> Vec<String> {
        stderr
            .lines()
            .filter_map(|line| {
                let rest = line.strip_prefix("ARG ")?;
                let (_idx, arg) = rest.split_once(' ')?;
                Some(arg.to_string())
            })
            .collect()
    }

    #[tokio::test]
    async fn timeout_kills_the_child() {
        let bin = fixture_bin();
        let root = TempDir::new("timeout");
        let req = launch_req(root.path(), "__sleep__", Duration::from_millis(400));
        let started = Instant::now();
        let err = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect_err("a sleeping child must time out");
        let elapsed = started.elapsed();
        assert!(matches!(err, SubstrateError::Timeout), "{err}");
        assert!(
            elapsed < Duration::from_secs(8),
            "timeout did not kill the child quickly: {elapsed:?}"
        );
    }

    #[tokio::test]
    async fn reported_cost_is_extracted_from_stdout() {
        let bin = fixture_bin();
        let root = TempDir::new("cost");
        let req = launch_req(root.path(), "__cost__", Duration::from_secs(10));
        let outcome = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect("launch");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(outcome.delivered);
        assert!(outcome.cost_reported);
        assert_eq!(outcome.usd, 0.125);
        assert!(outcome.cost_note().contains("reported by the CLI"));
    }

    #[tokio::test]
    async fn unreported_cost_is_zero() {
        let bin = fixture_bin();
        let root = TempDir::new("nocost");
        let req = launch_req(root.path(), "__nocost__", Duration::from_secs(10));
        let outcome = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect("launch");
        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.cost_reported);
        assert_eq!(outcome.usd, 0.0);
        assert!(outcome.cost_note().contains("CLI did not report cost"));
    }

    #[tokio::test]
    async fn non_numeric_cost_is_a_parse_error() {
        let bin = fixture_bin();
        let root = TempDir::new("badcost");
        let req = launch_req(root.path(), "__badcost__", Duration::from_secs(10));
        let err = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect_err("bad cost");
        assert!(matches!(err, SubstrateError::Parse(_)), "{err}");
    }

    #[tokio::test]
    async fn nonzero_exit_is_not_a_successful_delivery() {
        let bin = fixture_bin();
        let root = TempDir::new("fail");
        let req = launch_req(root.path(), "__fail__", Duration::from_secs(10));
        let outcome = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect("non-zero still returns the outcome");
        assert_eq!(outcome.exit_code, Some(3));
        assert!(!outcome.delivered);
        assert!(!outcome.cost_reported);
        assert_eq!(outcome.usd, 0.0);
        let err = outcome.require_success().expect_err("non-zero");
        assert_eq!(err, SubstrateError::NonZero(3));
    }

    #[tokio::test]
    async fn child_observes_exact_argv() {
        let bin = fixture_bin();
        let root = TempDir::new("argv");
        let prompt = r#"hello "; rm -rf / && echo pwned"#;
        let req = launch_req(root.path(), prompt, Duration::from_secs(10));
        let expected = opencode_argv(
            &bin,
            prompt,
            &req.work_dir,
            &req.model,
            &OpencodeLaunchOpts::default(),
        );
        let outcome = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect("launch");
        let observed = observed_argv(&outcome.stderr);
        assert_eq!(observed, expected);
        assert_eq!(observed[2], prompt);
    }

    #[tokio::test]
    async fn permission_fence_is_passed_to_the_child() {
        let bin = fixture_bin();
        let root = TempDir::new("env");
        let req = launch_req(root.path(), "__env__", Duration::from_secs(10));
        let work = req.work_dir.clone();
        let outcome = OpencodeSubstrate::new()
            .with_bin(&bin)
            .launch(req)
            .await
            .expect("launch");
        let perm_line = outcome
            .stdout
            .lines()
            .find(|line| line.starts_with("PERM "))
            .expect("PERM line");
        let perm: Value =
            serde_json::from_str(perm_line.trim_start_matches("PERM ")).expect("permission json");
        let work_key = path_key(&work);
        assert_eq!(perm["external_directory"]["*"], "deny");
        assert_eq!(perm["external_directory"][&work_key], "allow");
        assert_eq!(
            perm["external_directory"][&format!("{work_key}/**")],
            "allow"
        );
        assert!(outcome.stdout.contains(&format!("MAX {OUTPUT_TOKEN_MAX}")));
    }

    #[test]
    fn extract_cost_last_reported_total_wins() {
        let stdout = "{\"cost\":9}\n{\"total_cost_usd\":0.25}\nnot json\n{\"total_cost_usd\":0.5,\"cost\":9}\n";
        let cost = extract_cost(stdout).expect("cost");
        assert!(cost.reported);
        assert_eq!(cost.usd, 0.5);
    }

    #[test]
    fn extract_cost_nested_info_and_reported_zero() {
        let nested = extract_cost("{\"info\":{\"cost\":1.5}}\n").expect("nested");
        assert_eq!(nested.usd, 1.5);
        assert!(nested.reported);
        let zero = extract_cost("{\"total_cost_usd\":0}\n").expect("zero");
        assert!(zero.reported);
        assert_eq!(zero.usd, 0.0);
        let absent = extract_cost("hello\n").expect("absent");
        assert!(!absent.reported);
        assert_eq!(absent.usd, 0.0);
    }

    #[test]
    fn extract_cost_rejects_non_numeric_field() {
        let err = extract_cost("{\"cost\":\"nope\"}\n").expect_err("parse");
        assert!(matches!(err, SubstrateError::Parse(_)));
    }

    #[test]
    fn surface_is_the_harness_opencode_surface() {
        let surface = OpencodeSubstrate::new().surface();
        assert_eq!(surface.name, "opencode-like");
        assert!(surface.always_on.contains(&"systemprompt.md"));
        assert_eq!(surface.always_on_max, 24_000);
    }

    #[test]
    fn permission_denies_star_and_allows_workspace() {
        let extra = PathBuf::from("/extra/root");
        let raw = opencode_permission(Path::new("/work"), std::slice::from_ref(&extra));
        let value: Value = serde_json::from_str(&raw).expect("json");
        let work = path_key(Path::new("/work"));
        let extra_key = path_key(&extra);
        assert_eq!(value["external_directory"]["*"], "deny");
        assert_eq!(value["external_directory"][&work], "allow");
        assert_eq!(value["external_directory"][&format!("{work}/**")], "allow");
        assert_eq!(value["external_directory"][&extra_key], "allow");
        assert_eq!(
            value["external_directory"][&format!("{extra_key}/**")],
            "allow"
        );
    }
}
