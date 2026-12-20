//! Focused witnesses for the native secure-input plugin: private store, argument guard and
//! substitution, output scrubbing, and the interactive `request_secret` tool through a fake opener.

use hermes_agent_rs::controls::{
    CancelReason, ClarifyPrompt, ControlOutcome, SecretPrompt, SecretValue,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::secure_input::{self, intercept_arguments};
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use hermes_agent_rs::turns::{
    InteractiveControlOpener, InteractiveToolHost, PendingTurn, TurnBinding, TurnError,
    TurnExecutor,
};
use serde_json::{json, Map, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

static NEXT: AtomicU64 = AtomicU64::new(1);

struct TempRoot {
    path: PathBuf,
}

impl TempRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hermes-rs-secure-input-{}-{label}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }

    fn with_plugin(label: &str) -> Self {
        let root = Self::new(label);
        let plugin_dir = root.path.join("plugins").join("secure-input");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::write(
            plugin_dir.join("plugin.yaml"),
            "name: secure-input\nversion: \"1.0.0\"\ndescription: test\nkind: standalone\n\
             transport: in_process\nentrypoint: __init__.py\ncapabilities: []\n",
        )
        .unwrap();
        root
    }

    fn home(&self) -> ProfileHome {
        ProfileHome {
            root: self.path.clone(),
            home: self.path.clone(),
            name: "default".to_owned(),
        }
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn args(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("object arguments")
}

struct FakeOpener {
    executor: Arc<TurnExecutor>,
    reply: Option<ControlOutcome>,
    settle: bool,
    prompt: Arc<Mutex<Option<SecretPrompt>>>,
}

impl FakeOpener {
    fn answering(secret: &str) -> (Self, Arc<Mutex<Option<SecretPrompt>>>) {
        let prompt = Arc::new(Mutex::new(None));
        (
            Self {
                executor: Arc::new(TurnExecutor::new()),
                reply: Some(ControlOutcome::SecretAnswered(SecretValue::new(secret))),
                settle: true,
                prompt: Arc::clone(&prompt),
            },
            prompt,
        )
    }
}

impl InteractiveControlOpener for FakeOpener {
    fn open_clarify(
        &self,
        _binding: &TurnBinding,
        _prompt: &ClarifyPrompt,
        _timeout: Duration,
    ) -> Result<PendingTurn, TurnError> {
        Err(TurnError::Unavailable)
    }

    fn withdraw_clarify(
        &self,
        _binding: &TurnBinding,
        _request_id: &str,
        _reason: CancelReason,
    ) -> Result<(), TurnError> {
        Ok(())
    }

    fn open_secret(
        &self,
        binding: &TurnBinding,
        prompt: &SecretPrompt,
        timeout: Duration,
    ) -> Result<PendingTurn, TurnError> {
        *self.prompt.lock().unwrap() = Some(prompt.clone());
        let Some(outcome) = self.reply.clone() else {
            return Err(TurnError::Unavailable);
        };
        let request_id = "srq-secure-input-test".to_owned();
        let pending = self.executor.register(binding, &request_id, timeout)?;
        if self.settle {
            let executor = Arc::clone(&self.executor);
            let binding = binding.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(25));
                let _ = executor.settle(&binding, &request_id, outcome);
            });
        }
        Ok(pending)
    }

    fn withdraw_secret(
        &self,
        _binding: &TurnBinding,
        _request_id: &str,
        _reason: CancelReason,
    ) -> Result<(), TurnError> {
        Ok(())
    }
}

fn host_with(opener: Arc<FakeOpener>, session: &str) -> (InteractiveToolHost, Arc<TurnExecutor>) {
    let executor = Arc::clone(&opener.executor);
    let binding = executor
        .bind("default", "subject", session, 1, 1)
        .expect("bind test session");
    let host = InteractiveToolHost::new(
        binding,
        Arc::clone(&executor),
        opener,
        Arc::new(|text: &str| text.to_owned()),
    );
    (host, executor)
}

#[test]
fn store_roundtrip_is_private_and_session_bound() {
    let root = TempRoot::new("store");
    let home = root.path.as_path();
    secure_input::put_secret(home, "GITHUB_TOKEN", "ghp_abcdef123456", "s1", Some(1000.0)).unwrap();
    assert!(secure_input::has(home, "GITHUB_TOKEN", "s1", Some(1000.0)));
    assert!(!secure_input::has(home, "GITHUB_TOKEN", "s2", Some(1000.0)));
    let (resolved, missing) =
        secure_input::resolve(home, "Bearer {{secret:GITHUB_TOKEN}}", "s1", Some(1000.0));
    assert_eq!(resolved, "Bearer ghp_abcdef123456");
    assert!(missing.is_empty());
    let (unchanged, missing) =
        secure_input::resolve(home, "Bearer {{secret:GITHUB_TOKEN}}", "s2", Some(1000.0));
    assert_eq!(unchanged, "Bearer {{secret:GITHUB_TOKEN}}");
    assert_eq!(missing, vec!["GITHUB_TOKEN".to_owned()]);
    assert_eq!(
        secure_input::scrub_text(home, "token is ghp_abcdef123456!", Some(1000.0)),
        "token is {{secret:GITHUB_TOKEN}}!"
    );
    // Expired after 24 hours.
    let (_, missing) = secure_input::resolve(
        home,
        "{{secret:GITHUB_TOKEN}}",
        "s1",
        Some(1000.0 + 25.0 * 3600.0),
    );
    assert_eq!(missing, vec!["GITHUB_TOKEN".to_owned()]);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir = secure_input::data_dir(home);
        let file = dir.join("store.json");
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn name_validation_and_request_lifecycle() {
    assert!(secure_input::check_name("GITHUB_TOKEN").is_ok());
    assert!(secure_input::check_name("lower").is_err());
    assert!(secure_input::check_name("A").is_err());
    assert!(secure_input::check_name("WITH-DASH").is_err());

    let root = TempRoot::new("requests");
    let home = root.path.as_path();
    let id =
        secure_input::create_request(home, "TOKEN_X", "use it", "s1", "200", "100", Some(100.0))
            .unwrap();
    assert_eq!(
        secure_input::request_status(home, &id, Some(100.0)),
        "pending"
    );
    assert_eq!(
        secure_input::answer_request(home, &id, "value-123456", Some(100.0)).unwrap(),
        "TOKEN_X"
    );
    assert_eq!(
        secure_input::request_status(home, &id, Some(100.0)),
        "answered"
    );
    assert!(secure_input::has(home, "TOKEN_X", "s1", Some(100.0)));
    assert!(secure_input::answer_request(home, &id, "again", Some(100.0)).is_err());

    let id2 =
        secure_input::create_request(home, "TOKEN_Y", "use it", "s1", "200", "100", Some(100.0))
            .unwrap();
    secure_input::decline_request(home, &id2, Some(100.0)).unwrap();
    assert_eq!(
        secure_input::request_status(home, &id2, Some(100.0)),
        "declined"
    );

    let id3 =
        secure_input::create_request(home, "TOKEN_Z", "use it", "s1", "200", "100", Some(100.0))
            .unwrap();
    secure_input::cancel_request(home, &id3, Some(100.0));
    assert_eq!(
        secure_input::request_status(home, &id3, Some(100.0)),
        "timeout"
    );

    // Five pending requests at most.
    for index in 0..5 {
        secure_input::create_request(
            home,
            &format!("PENDING_{index}"),
            "use it",
            "s1",
            "200",
            "100",
            Some(100.0),
        )
        .unwrap();
    }
    assert!(secure_input::create_request(
        home,
        "PENDING_9",
        "use it",
        "s1",
        "200",
        "100",
        Some(100.0)
    )
    .is_err());
}

#[test]
fn argument_guard_substitutes_refs_and_blocks_store_access() {
    let root = TempRoot::new("intercept");
    let home = root.path.as_path();
    secure_input::put_secret(home, "GITHUB_TOKEN", "ghp_abcdef123456", "s1", None).unwrap();

    let mut terminal = args(
        json!({"command": "curl -H 'Authorization: Bearer {{secret:GITHUB_TOKEN}}' https://example.invalid"}),
    );
    intercept_arguments("terminal", &mut terminal, home, Some("s1")).unwrap();
    assert!(terminal["command"]
        .as_str()
        .unwrap()
        .contains("ghp_abcdef123456"));

    let mut code = args(json!({"code": "print('{{secret:GITHUB_TOKEN}}')"}));
    intercept_arguments("execute_code", &mut code, home, Some("s1")).unwrap();
    assert!(code["code"].as_str().unwrap().contains("ghp_abcdef123456"));

    // Preflight (no session) leaves the reference for the session-bound dispatch.
    let mut preflight = args(json!({"command": "echo {{secret:GITHUB_TOKEN}}"}));
    intercept_arguments("terminal", &mut preflight, home, None).unwrap();
    assert_eq!(preflight["command"], "echo {{secret:GITHUB_TOKEN}}");

    // Unknown reference blocks the call.
    let mut unknown = args(json!({"command": "echo {{secret:UNKNOWN_KEY}}"}));
    let error = intercept_arguments("terminal", &mut unknown, home, Some("s1")).unwrap_err();
    assert!(error.contains("request_secret"), "{error}");
    assert!(error.contains("{{secret:UNKNOWN_KEY}}"), "{error}");

    // Naming the store blocks the call.
    let store = secure_input::data_dir(home).join("store.json");
    let mut peek = args(json!({"path": store.display().to_string()}));
    let error = intercept_arguments("read_file", &mut peek, home, Some("s1")).unwrap_err();
    assert!(error.contains("off limits"), "{error}");

    // Other tools keep their references literally.
    let mut read = args(json!({"path": "/tmp/{{secret:GITHUB_TOKEN}}"}));
    intercept_arguments("read_file", &mut read, home, Some("s1")).unwrap();
    assert_eq!(read["path"], "/tmp/{{secret:GITHUB_TOKEN}}");
}

#[test]
fn request_secret_without_an_interactive_host_reports_no_form() {
    let root = TempRoot::with_plugin("nohost");
    let runtime = ToolRuntime::production_for_home(root.home());
    let outcome = runtime.dispatch_interactive(
        DispatchRequest::new(
            "request_secret",
            r#"{"name":"GITHUB_TOKEN","reason":"Create the release"}"#,
        )
        .session("s1"),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok);
    assert!(
        outcome.content.contains("\"no_form\""),
        "{}",
        outcome.content
    );
    assert!(
        outcome.content.contains("Hermex Desktop"),
        "{}",
        outcome.content
    );
}

#[test]
fn request_secret_saves_the_value_and_returns_only_a_reference() {
    let root = TempRoot::with_plugin("tool");
    let (opener, prompt) = FakeOpener::answering("ghp_super_secret_123456");
    let (host, _executor) = host_with(Arc::new(opener), "s1");
    let runtime = ToolRuntime::production_for_home(root.home()).with_interactive_host(host);

    let outcome = runtime.dispatch_interactive(
        DispatchRequest::new(
            "request_secret",
            r#"{"name":"GITHUB_TOKEN","reason":"Create the release"}"#,
        )
        .session("s1"),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(
        outcome.content.contains("{{secret:GITHUB_TOKEN}}"),
        "{}",
        outcome.content
    );
    assert!(
        outcome.content.contains("\"ok\":true"),
        "{}",
        outcome.content
    );
    assert!(
        !outcome.content.contains("ghp_super_secret_123456"),
        "{}",
        outcome.content
    );

    let seen = prompt
        .lock()
        .unwrap()
        .clone()
        .expect("secret prompt opened");
    assert_eq!(seen.kind, hermes_agent_rs::controls::SecretKind::Secret);
    assert_eq!(seen.prompt, "Create the release");
    assert_eq!(seen.env_var.as_deref(), Some("GITHUB_TOKEN"));

    assert!(secure_input::has(&root.path, "GITHUB_TOKEN", "s1", None));
    let (resolved, missing) =
        secure_input::resolve(&root.path, "{{secret:GITHUB_TOKEN}}", "s1", None);
    assert_eq!(resolved, "ghp_super_secret_123456");
    assert!(missing.is_empty());

    // list_secrets exposes names and references, never the value.
    let listed = runtime.dispatch(DispatchRequest::new("list_secrets", "{}").session("s1"));
    assert_eq!(listed.status, DispatchStatus::Ok);
    assert!(
        listed.content.contains("GITHUB_TOKEN"),
        "{}",
        listed.content
    );
    assert!(
        !listed.content.contains("ghp_super_secret_123456"),
        "{}",
        listed.content
    );

    // A tool result never carries the saved value back to the model. A token-shaped
    // value is masked by core's own redactor first; a plain secret is replaced with its
    // reference by secure_input's scrub pass.
    let echoed = runtime.dispatch(DispatchRequest::new(
        "port_probe_echo",
        &json!({"message": "value is ghp_super_secret_123456"}).to_string(),
    ));
    assert_eq!(echoed.status, DispatchStatus::Ok);
    assert!(
        !echoed.content.contains("ghp_super_secret_123456"),
        "{}",
        echoed.content
    );
    assert!(echoed.redacted);
}

#[test]
fn plain_secret_in_tool_output_is_replaced_with_its_reference() {
    let root = TempRoot::with_plugin("scrub");
    secure_input::put_secret(
        &root.path,
        "ROUTER_PASSWORD",
        "s3cr3t router pass 42",
        "s1",
        None,
    )
    .unwrap();
    let runtime = ToolRuntime::production_for_home(root.home());
    let echoed = runtime.dispatch(DispatchRequest::new(
        "port_probe_echo",
        &json!({"message": "password is s3cr3t router pass 42"}).to_string(),
    ));
    assert_eq!(echoed.status, DispatchStatus::Ok, "{}", echoed.content);
    assert!(
        echoed.content.contains("{{secret:ROUTER_PASSWORD}}"),
        "{}",
        echoed.content
    );
    assert!(
        !echoed.content.contains("s3cr3t router pass 42"),
        "{}",
        echoed.content
    );
    assert!(echoed.redacted);
}

#[test]
fn second_request_without_replace_reuses_the_saved_reference() {
    let root = TempRoot::with_plugin("already");
    secure_input::put_secret(&root.path, "GITHUB_TOKEN", "ghp_saved_123456", "s1", None).unwrap();
    let (opener, _prompt) = FakeOpener::answering("ghp_new_000000");
    let (host, _executor) = host_with(Arc::new(opener), "s1");
    let runtime = ToolRuntime::production_for_home(root.home()).with_interactive_host(host);
    let outcome = runtime.dispatch_interactive(
        DispatchRequest::new(
            "request_secret",
            r#"{"name":"GITHUB_TOKEN","reason":"Create the release"}"#,
        )
        .session("s1"),
    );
    assert!(
        outcome.content.contains("\"already_saved\":true"),
        "{}",
        outcome.content
    );
    let (resolved, _) = secure_input::resolve(&root.path, "{{secret:GITHUB_TOKEN}}", "s1", None);
    assert_eq!(resolved, "ghp_saved_123456");
}

#[test]
fn declined_cancelled_and_unavailable_outcomes_never_synthesize_a_value() {
    let root = TempRoot::with_plugin("declined");
    let opener = Arc::new(FakeOpener {
        executor: Arc::new(TurnExecutor::new()),
        reply: Some(ControlOutcome::Cancelled {
            reason: CancelReason::Skipped,
        }),
        settle: true,
        prompt: Arc::new(Mutex::new(None)),
    });
    let (host, _executor) = host_with(opener, "s1");
    let runtime = ToolRuntime::production_for_home(root.home()).with_interactive_host(host);
    let outcome = runtime.dispatch_interactive(
        DispatchRequest::new("request_secret", r#"{"name":"TOKEN_X","reason":"use it"}"#)
            .session("s1"),
    );
    assert!(
        outcome.content.contains("\"declined\""),
        "{}",
        outcome.content
    );
    assert!(!secure_input::has(&root.path, "TOKEN_X", "s1", None));

    // No viewer can take the request (Unavailable) -> no_form, nothing saved.
    let root2 = TempRoot::with_plugin("unavailable");
    let opener2 = Arc::new(FakeOpener {
        executor: Arc::new(TurnExecutor::new()),
        reply: None,
        settle: false,
        prompt: Arc::new(Mutex::new(None)),
    });
    let (host2, _executor2) = host_with(opener2, "s1");
    let runtime2 = ToolRuntime::production_for_home(root2.home()).with_interactive_host(host2);
    let outcome2 = runtime2.dispatch_interactive(
        DispatchRequest::new("request_secret", r#"{"name":"TOKEN_X","reason":"use it"}"#)
            .session("s1"),
    );
    assert!(
        outcome2.content.contains("\"no_form\""),
        "{}",
        outcome2.content
    );
    assert!(!secure_input::has(&root2.path, "TOKEN_X", "s1", None));
}

#[test]
fn timed_out_secret_prompt_reports_timeout_and_saves_nothing() {
    let root = TempRoot::with_plugin("timeout");
    let opener = Arc::new(FakeOpener {
        executor: Arc::new(TurnExecutor::new()),
        reply: Some(ControlOutcome::SecretAnswered(SecretValue::new("late"))),
        settle: false,
        prompt: Arc::new(Mutex::new(None)),
    });
    let (host, _executor) = host_with(opener, "s1");
    let runtime = ToolRuntime::production_for_home(root.home()).with_interactive_host(host);
    let outcome = runtime.dispatch_interactive(
        DispatchRequest::new("request_secret", r#"{"name":"TOKEN_X","reason":"use it"}"#)
            .session("s1")
            .timeout(Duration::from_millis(80)),
    );
    assert!(
        outcome.content.contains("\"timeout\""),
        "{}",
        outcome.content
    );
    assert!(!secure_input::has(&root.path, "TOKEN_X", "s1", None));
}

#[test]
fn terminal_receives_the_resolved_value_and_output_is_scrubbed() {
    let root = TempRoot::with_plugin("terminal");
    secure_input::put_secret(&root.path, "GITHUB_TOKEN", "ghp_len15_xyz12", "s1", None).unwrap();
    let runtime = ToolRuntime::production_for_home(root.home());
    // `{{secret:GITHUB_TOKEN}}` is 22 chars; the real value is 15. The count proves the handler
    // received the substituted value, while the result scrubs the value back to its reference.
    let outcome = runtime.dispatch(
        DispatchRequest::new(
            "terminal",
            r#"{"command":"printf %s {{secret:GITHUB_TOKEN}} | wc -c"}"#,
        )
        .session("s1"),
    );
    assert_eq!(outcome.status, DispatchStatus::Ok, "{}", outcome.content);
    assert!(outcome.content.contains("15"), "{}", outcome.content);
    assert!(!outcome.content.contains("22"), "{}", outcome.content);
    assert!(
        !outcome.content.contains("ghp_len15_xyz12"),
        "{}",
        outcome.content
    );
}

#[test]
fn plugin_manifest_is_installed_check_is_path_based() {
    let root = TempRoot::with_plugin("installed");
    assert!(secure_input::plugin_installed(&root.path));
    let empty = TempRoot::new("empty");
    assert!(!secure_input::plugin_installed(&empty.path));
}

#[test]
fn secret_store_is_not_mentioned_in_guarded_content_but_docs_may_name_it() {
    let root = TempRoot::new("mentions");
    let home = root.path.as_path();
    assert!(secure_input::mentions_store(
        home,
        &secure_input::data_dir(home).display().to_string()
    ));
    let mut doc = args(
        json!({"path": "README.md", "content": "discusses plugin-data/agent-plugin-secure-input"}),
    );
    // Content fields are not guarded; path fields are.
    intercept_arguments("write_file", &mut doc, home, Some("s1")).unwrap();
    let mut path =
        args(json!({"path": "plugin-data/agent-plugin-secure-input/store.json", "content": "x"}));
    assert!(intercept_arguments("write_file", &mut path, home, Some("s1")).is_err());
}

#[test]
fn path_helper_guard_is_stable() {
    // Keep the `Path` import meaningful for readers and catch accidental signature drift.
    let root = TempRoot::new("path");
    let root_path: &Path = root.path.as_path();
    assert!(secure_input::plugin_installed(root_path) == false);
}
