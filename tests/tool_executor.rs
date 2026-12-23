//! Acceptance tests for the tool executor (L5-04) and approvals in the loop (L5-05).
//!
//! The batch tests enter through `ToolRuntime::dispatch_batch`; the approval
//! tests run a real `Agent` tool turn over a scripted provider, and the
//! control-path test drives the actual `ControlPlane` request/answer seam.

use hermes_agent_rs::agent::{
    Agent, AgentToolOptions, ApprovalPrompter, ApprovalResponse, ControlPlaneApprovalPrompter,
    SmartApprovalModel, SmartApprovalRequest, SmartVerdict, ToolApproval, UnavailableSmartApproval,
};
use hermes_agent_rs::approval::ApprovalPolicy;
use hermes_agent_rs::controls::{
    ApprovalAnswer, ApprovalChoice, ApprovalKind, ApprovalPrompt, ControlPlane, SessionHandle,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::{
    default_provider_registry, CompletionMode, CompletionRequest, CompletionResponse, Provider,
    ProviderError, ProviderErrorKind, ProviderResponse, ProviderRoute, ProviderToolCall,
    ProviderToolCallingRequest,
};
use hermes_agent_rs::tools::{
    BatchCall, BatchOptions, CancelToken, DispatchLimits, DispatchStatus, PropertySchema, Scope,
    ToolContext, ToolErrorCode, ToolRegistry, ToolRuntime, ToolSchema,
};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ── Fixtures ────────────────────────────────────────────────────────────────

static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

fn temp_home(label: &str) -> (std::path::PathBuf, ProfileHome) {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-tool-executor-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).expect("restrict test home");
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.clone().into_os_string()), None)
            .expect("resolve test home");
    home.ensure().expect("ensure test home");
    (root, home)
}

fn new_session(home: &ProfileHome) -> String {
    SessionStore::open(home)
        .expect("open store")
        .create_session("default", "fixture-model", Some("tool executor fixture"))
        .expect("create session")
}

fn agent_with(home: &ProfileHome, runtime: ToolRuntime) -> Agent {
    Agent::open_with_registry_and_tools(
        home.clone(),
        ProviderRoute {
            provider: "fixture".into(),
            model: "fixture-model".into(),
            base_url: None,
        },
        default_provider_registry(),
        runtime,
    )
    .expect("open agent")
}

fn runtime(registry: ToolRegistry) -> ToolRuntime {
    ToolRuntime::from_registry(registry).expect("runtime")
}

fn write_registry(calls: Arc<AtomicUsize>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            "write_file",
            "Write a file. Test fixture only.",
            ToolSchema::new()
                .property("path", PropertySchema::string(1, 1024))
                .property("content", PropertySchema::plain_string())
                .require("path")
                .require("content"),
            &[Scope::Local],
            move |_context: &ToolContext, arguments: &Value| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"written": arguments["path"], "fixture": true}))
            },
        )
        .expect("write_file registration");
    registry
}

fn read_registry(
    calls: Arc<AtomicUsize>,
    active: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry
        .register(
            "read_file",
            "Read a file. Test fixture only.",
            ToolSchema::new()
                .property("path", PropertySchema::string(1, 1024))
                .require("path"),
            &[Scope::Local],
            move |_context: &ToolContext, arguments: &Value| {
                calls.fetch_add(1, Ordering::SeqCst);
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(60));
                active.fetch_sub(1, Ordering::SeqCst);
                Ok(json!({"path": arguments["path"], "bytes": 1}))
            },
        )
        .expect("read_file registration");
    registry
}

struct ScriptedProvider {
    responses: Mutex<VecDeque<ProviderResponse>>,
}

impl ScriptedProvider {
    fn new(responses: Vec<ProviderResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
        }
    }
}

impl Provider for ScriptedProvider {
    fn complete(
        &self,
        _request: &CompletionRequest<'_>,
    ) -> Result<CompletionResponse, hermes_agent_rs::error::AppError> {
        Err(hermes_agent_rs::error::AppError::InvalidInput(
            "text completion is not scripted".into(),
        ))
    }

    fn execute_tool_calling(
        &self,
        _request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        self.responses
            .lock()
            .expect("script lock")
            .pop_front()
            .ok_or_else(|| ProviderError {
                kind: ProviderErrorKind::Internal,
                status: None,
                retry_after: None,
                message: "scripted provider ran out of responses".into(),
            })
    }
}

fn tool_response(calls: &[(&str, &str, &str)]) -> ProviderResponse {
    ProviderResponse {
        content: String::new(),
        mode: CompletionMode::NonStreaming,
        finish_reason: Some("tool_calls".into()),
        tool_calls: calls
            .iter()
            .map(|(id, name, arguments)| ProviderToolCall::new(*id, *name, (*arguments).to_owned()))
            .collect(),
        usage: Default::default(),
    }
}

fn final_response(content: &str) -> ProviderResponse {
    ProviderResponse {
        content: content.into(),
        mode: CompletionMode::NonStreaming,
        finish_reason: Some("stop".into()),
        tool_calls: Vec::new(),
        usage: Default::default(),
    }
}

#[derive(Debug, Default)]
struct RecorderPrompter {
    calls: AtomicUsize,
    answers: Mutex<VecDeque<ApprovalResponse>>,
    delay: Duration,
}

impl RecorderPrompter {
    fn answering(answers: Vec<ApprovalResponse>) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            answers: Mutex::new(answers.into()),
            delay: Duration::ZERO,
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl ApprovalPrompter for RecorderPrompter {
    fn present(
        &self,
        _prompt: &ApprovalPrompt,
        _timeout: Duration,
        _cancel: Option<&CancelToken>,
    ) -> ApprovalResponse {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.delay.is_zero() {
            thread::sleep(self.delay);
        }
        self.answers
            .lock()
            .expect("answer lock")
            .pop_front()
            .unwrap_or(ApprovalResponse::Unavailable)
    }
}

#[derive(Debug)]
struct FixedSmart(SmartVerdict);

impl SmartApprovalModel for FixedSmart {
    fn assess(&self, _request: &SmartApprovalRequest<'_>) -> SmartVerdict {
        self.0
    }
}

fn policy(mode: &str) -> ApprovalPolicy {
    let value = serde_yaml::from_str(&format!("mode: {mode}")).expect("policy yaml");
    ApprovalPolicy::from_config(&value).expect("policy")
}

fn result_content(message: &hermes_agent_rs::persistence::SessionMessage) -> Value {
    serde_json::from_str(&message.content).expect("tool result JSON")
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn approval_prompt() -> ApprovalPrompt {
    ApprovalPrompt {
        tool: Some("terminal".into()),
        kind: ApprovalKind::Command,
        command: "echo hello".into(),
        description: "run shell command".into(),
        path: None,
        access: None,
        host: None,
        label: None,
        risk: None,
        allow_session: true,
        allow_always: true,
    }
}

// ── L5-04: batch executor ───────────────────────────────────────────────────

#[test]
fn parallel_batch_runs_readers_concurrently_and_preserves_call_order() {
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = runtime(read_registry(
        Arc::clone(&calls),
        Arc::clone(&active),
        Arc::clone(&peak),
    ));
    let batch = vec![
        BatchCall::new("call_a", "read_file", r#"{"path":"/tmp/alpha"}"#),
        BatchCall::new("call_b", "read_file", r#"{"path":"/tmp/beta"}"#),
        BatchCall::new("call_c", "read_file", r#"{"path":"/tmp/gamma"}"#),
    ];

    let entries = runtime.dispatch_batch(&batch, &BatchOptions::default(), None);

    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.call_id.as_str())
            .collect::<Vec<_>>(),
        vec!["call_a", "call_b", "call_c"],
        "entries follow input order regardless of completion order"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "independent readers must overlap, peak was {}",
        peak.load(Ordering::SeqCst)
    );
    for (entry, path) in entries
        .iter()
        .zip(["/tmp/alpha", "/tmp/beta", "/tmp/gamma"])
    {
        assert_eq!(entry.outcome.status, DispatchStatus::Ok);
        let body: Value = serde_json::from_str(&entry.outcome.content).expect("ok JSON");
        assert_eq!(body["path"], path, "results stay attached to their call id");
    }
}

#[test]
fn batch_validates_and_deduplicates_before_any_handler_runs() {
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = runtime(write_registry(Arc::clone(&calls)));
    let batch = vec![
        BatchCall::new("call_missing", "write_file", r#"{"path":"/tmp/output"}"#),
        BatchCall::new(
            "call_valid",
            "write_file",
            r#"{"path":"/tmp/output","content":"hello"}"#,
        ),
        // Same tool and canonical arguments as call_valid, different key order.
        BatchCall::new(
            "call_duplicate",
            "write_file",
            r#"{"content":"hello","path":"/tmp/output"}"#,
        ),
    ];

    let entries = runtime.dispatch_batch(&batch, &BatchOptions::default(), None);

    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the first distinct call ran"
    );
    assert_eq!(entries[0].outcome.status, DispatchStatus::Rejected);
    assert_eq!(
        entries[0].outcome.code,
        Some(ToolErrorCode::MissingArgument)
    );
    assert!(entries[0].outcome.content.contains("write_file"));
    assert_eq!(entries[1].outcome.status, DispatchStatus::Ok);
    assert_eq!(entries[2].outcome.status, DispatchStatus::Rejected);
    assert_eq!(entries[2].outcome.code, Some(ToolErrorCode::DuplicateCall));
}

#[test]
fn batch_truncates_results_and_names_each_failing_tool() {
    let limits = DispatchLimits::new(
        16 * 1024,
        96,
        Duration::from_millis(200),
        Duration::from_millis(400),
    )
    .expect("bounded limits");
    let runtime = ToolRuntime::from_registry_with_limits(
        hermes_agent_rs::tools::production_registry(),
        limits,
    )
    .expect("bounded runtime");
    let batch = vec![
        BatchCall::new("call_big", "port_probe_big", r#"{"size":1000}"#),
        BatchCall::new("call_unknown", "not_a_tool", "{}"),
        BatchCall::new("call_invalid", "port_probe_echo", "{}"),
        BatchCall::new("call_fail", "port_probe_fail", "{}"),
    ];

    let entries = runtime.dispatch_batch(&batch, &BatchOptions::default(), None);

    assert_eq!(entries[0].outcome.status, DispatchStatus::Ok);
    assert!(entries[0].outcome.truncated);
    assert!(entries[0].outcome.content.len() <= 96);
    assert!(entries[0].outcome.content.contains("TRUNCATED tool result"));

    assert_eq!(entries[1].outcome.code, Some(ToolErrorCode::UnknownTool));
    assert!(entries[1].outcome.content.contains("not_a_tool"));

    assert_eq!(
        entries[2].outcome.code,
        Some(ToolErrorCode::MissingArgument)
    );
    assert!(
        entries[2].outcome.content.contains("port_probe_echo"),
        "validation copy names the failing tool: {}",
        entries[2].outcome.content
    );

    assert_eq!(entries[3].outcome.code, Some(ToolErrorCode::HandlerError));
}

#[test]
fn agent_drops_duplicate_calls_before_persisting_a_call_row() {
    let duplicate = ("call_one", "read_file", r#"{"path":"/tmp/same"}"#);
    let duplicate_later = ("call_two", "read_file", r#"{ "path" : "/tmp/same" }"#);
    let provider = ScriptedProvider::new(vec![
        tool_response(&[duplicate, duplicate_later]),
        final_response("done"),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let runtime = runtime(read_registry(
        Arc::clone(&calls),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    ));
    let (root, home) = temp_home("dedup");
    let agent = agent_with(&home, runtime);
    let session = new_session(&home);

    let response = agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "read twice",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("deduplicated turn");
    assert_eq!(response, "done");
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let resumed = agent.resume(&session).expect("resume");
    let roles = resumed
        .messages
        .iter()
        .map(|message| message.role.as_str())
        .collect::<Vec<_>>();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    let stored_calls = resumed.messages[1]
        .tool_calls
        .as_ref()
        .and_then(Value::as_array)
        .expect("assistant call row");
    assert_eq!(stored_calls.len(), 1, "the duplicate has no assistant row");
    assert_eq!(stored_calls[0]["id"], "call_one");
    drop(agent);
    fs::remove_dir_all(root).expect("remove dedup home");
}

#[test]
fn agent_loop_runs_a_parallel_batch_and_keeps_result_order() {
    let provider = ScriptedProvider::new(vec![
        tool_response(&[
            ("call_a", "read_file", r#"{"path":"/tmp/a"}"#),
            ("call_b", "read_file", r#"{"path":"/tmp/b"}"#),
            ("call_c", "read_file", r#"{"path":"/tmp/c"}"#),
        ]),
        final_response("batched"),
    ]);
    let calls = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let runtime = runtime(read_registry(
        Arc::clone(&calls),
        Arc::new(AtomicUsize::new(0)),
        Arc::clone(&peak),
    ));
    let (root, home) = temp_home("parallel-agent");
    let agent = agent_with(&home, runtime);
    let session = new_session(&home);

    let response = agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "read three",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("parallel turn");
    assert_eq!(response, "batched");
    assert!(
        peak.load(Ordering::SeqCst) >= 2,
        "loop dispatched concurrently"
    );
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let resumed = agent.resume(&session).expect("resume");
    let tool_ids = resumed
        .messages
        .iter()
        .filter(|message| message.role == "tool")
        .map(|message| message.tool_call_id.as_deref().unwrap_or_default())
        .collect::<Vec<_>>();
    assert_eq!(tool_ids, vec!["call_a", "call_b", "call_c"]);
    drop(agent);
    fs::remove_dir_all(root).expect("remove parallel home");
}

// ── L5-05: approvals in the loop ────────────────────────────────────────────

#[test]
fn allow_proceeds_and_deny_refuses_without_executing() {
    let allow_calls = Arc::new(AtomicUsize::new(0));
    let allow_prompter = Arc::new(RecorderPrompter::default());
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_allow",
            "write_file",
            r#"{"path":"/tmp/allow","content":"yes"}"#,
        )]),
        final_response("allowed"),
    ]);
    let (root, home) = temp_home("allow");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&allow_calls))))
        .with_tool_approval(
            ToolApproval::new(policy("allow"))
                .prompter(Arc::clone(&allow_prompter) as Arc<dyn ApprovalPrompter>),
        );
    let session = new_session(&home);
    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "write",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("allow turn");
    assert_eq!(allow_calls.load(Ordering::SeqCst), 1);
    assert_eq!(allow_prompter.calls(), 0, "allow mode never prompts");
    drop(agent);
    fs::remove_dir_all(root).expect("remove allow home");

    let deny_calls = Arc::new(AtomicUsize::new(0));
    let deny_prompter = Arc::new(RecorderPrompter::answering(vec![
        ApprovalResponse::Answered(ApprovalAnswer::deny(Some("not on this host".into()))),
    ]));
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_deny",
            "write_file",
            r#"{"path":"/tmp/deny","content":"no"}"#,
        )]),
        final_response("denied"),
    ]);
    let (root, home) = temp_home("deny");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&deny_calls))))
        .with_tool_approval(
            ToolApproval::new(policy("ask"))
                .prompter(Arc::clone(&deny_prompter) as Arc<dyn ApprovalPrompter>),
        );
    let session = new_session(&home);
    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "write",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("deny turn still answers the provider");
    assert_eq!(
        deny_calls.load(Ordering::SeqCst),
        0,
        "denied call never ran"
    );
    assert_eq!(deny_prompter.calls(), 1);
    let resumed = agent.resume(&session).expect("resume deny");
    let result = result_content(&resumed.messages[2]);
    assert_eq!(result["code"], "approval_denied");
    assert!(resumed.messages[2].content.contains("not on this host"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove deny home");
}

#[test]
fn approval_timeout_fails_closed_without_executing() {
    let calls = Arc::new(AtomicUsize::new(0));
    let prompter = Arc::new(RecorderPrompter {
        calls: AtomicUsize::new(0),
        answers: Mutex::new(VecDeque::new()),
        delay: Duration::from_millis(300),
    });
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_timeout",
            "write_file",
            r#"{"path":"/tmp/timeout","content":"late"}"#,
        )]),
        final_response("timed out"),
    ]);
    let (root, home) = temp_home("approval-timeout");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&calls)))).with_tool_approval(
        ToolApproval::new(policy("ask"))
            .timeout(Duration::from_millis(30))
            .prompter(Arc::clone(&prompter) as Arc<dyn ApprovalPrompter>),
    );
    let session = new_session(&home);

    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "write",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("timeout is a tool result");
    assert_eq!(prompter.calls.load(Ordering::SeqCst), 1);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let resumed = agent.resume(&session).expect("resume timeout");
    let result = result_content(&resumed.messages[2]);
    assert_eq!(result["code"], "approval_denied");
    assert!(resumed.messages[2].content.contains("timed out"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove timeout home");
}

#[test]
fn session_grant_suppresses_the_next_prompt_in_that_session() {
    let calls = Arc::new(AtomicUsize::new(0));
    let prompter = Arc::new(RecorderPrompter::answering(vec![
        ApprovalResponse::Answered(ApprovalAnswer::grant(ApprovalChoice::Session)),
        ApprovalResponse::Answered(ApprovalAnswer::grant(ApprovalChoice::Session)),
    ]));
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_first",
            "write_file",
            r#"{"path":"/tmp/session","content":"one"}"#,
        )]),
        final_response("first"),
        tool_response(&[(
            "call_second",
            "write_file",
            r#"{"path":"/tmp/session","content":"one"}"#,
        )]),
        final_response("second"),
    ]);
    let (root, home) = temp_home("session-grant");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&calls)))).with_tool_approval(
        ToolApproval::new(policy("ask"))
            .prompter(Arc::clone(&prompter) as Arc<dyn ApprovalPrompter>),
    );
    let session = new_session(&home);

    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "first",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("first turn");
    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "second",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("second turn");

    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the granted call runs on both turns"
    );
    assert_eq!(
        prompter.calls(),
        1,
        "the session grant suppresses the second prompt"
    );
    assert!(agent.approval_grants().is_granted(
        &session,
        &format!(
            "write_file\u{1f}{}",
            r#"{"content":"one","path":"/tmp/session"}"#
        )
    ));
    drop(agent);
    fs::remove_dir_all(root).expect("remove session-grant home");
}

#[test]
fn smart_approval_hook_approves_and_denies_without_a_prompt() {
    let approve_calls = Arc::new(AtomicUsize::new(0));
    let approve_prompter = Arc::new(RecorderPrompter::default());
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_smart_ok",
            "write_file",
            r#"{"path":"/tmp/smart","content":"ok"}"#,
        )]),
        final_response("approved"),
    ]);
    let (root, home) = temp_home("smart-approve");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&approve_calls))))
        .with_tool_approval(
            ToolApproval::new(policy("ask"))
                .smart(true)
                .smart_model(Arc::new(FixedSmart(SmartVerdict::Approve)))
                .prompter(Arc::clone(&approve_prompter) as Arc<dyn ApprovalPrompter>),
        );
    let session = new_session(&home);
    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "write",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("smart approve turn");
    assert_eq!(approve_calls.load(Ordering::SeqCst), 1);
    assert_eq!(approve_prompter.calls(), 0);
    drop(agent);
    fs::remove_dir_all(root).expect("remove smart-approve home");

    let deny_calls = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        tool_response(&[(
            "call_smart_deny",
            "write_file",
            r#"{"path":"/tmp/smart","content":"no"}"#,
        )]),
        final_response("denied"),
    ]);
    let (root, home) = temp_home("smart-deny");
    let agent = agent_with(&home, runtime(write_registry(Arc::clone(&deny_calls))))
        .with_tool_approval(
            ToolApproval::new(policy("ask"))
                .smart(true)
                .smart_model(Arc::new(FixedSmart(SmartVerdict::Deny))),
        );
    let session = new_session(&home);
    agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "write",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("smart deny turn");
    assert_eq!(deny_calls.load(Ordering::SeqCst), 0);
    let resumed = agent.resume(&session).expect("resume smart deny");
    assert_eq!(
        result_content(&resumed.messages[2])["code"],
        "approval_denied"
    );
    assert!(resumed.messages[2].content.contains("smart approval"));
    drop(agent);
    fs::remove_dir_all(root).expect("remove smart-deny home");

    // The default hook is unavailable, so an enabled smart mode escalates instead
    // of inventing a verdict.
    assert_eq!(
        UnavailableSmartApproval.assess(&SmartApprovalRequest {
            tool: "terminal",
            arguments: &json!({}),
            command: None,
            prompt: "approve?",
        }),
        SmartVerdict::Escalate
    );
}

#[test]
fn control_plane_prompter_surfaces_and_accepts_an_approval() {
    let plane = Arc::new(Mutex::new(ControlPlane::new()));
    let session: SessionHandle = plane
        .lock()
        .expect("plane lock")
        .bind_session("default", "approval-session")
        .expect("bind session");
    let prompter = ControlPlaneApprovalPrompter::new(Arc::clone(&plane), session.clone());

    let answering_plane = Arc::clone(&plane);
    let answering_session = session.clone();
    let responder = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let open = answering_plane
                .lock()
                .expect("plane lock")
                .list_open(&answering_session, unix_millis())
                .expect("list open");
            if let Some(control) = open.iter().find(|control| control.method == "approval") {
                answering_plane
                    .lock()
                    .expect("plane lock")
                    .answer_approval(
                        &answering_session,
                        &control.id,
                        ApprovalAnswer::grant(ApprovalChoice::Once),
                        unix_millis(),
                    )
                    .expect("answer approval");
                return;
            }
            assert!(
                Instant::now() < deadline,
                "approval control was never opened"
            );
            thread::sleep(Duration::from_millis(2));
        }
    });

    let response = prompter.present(&approval_prompt(), Duration::from_secs(1), None);
    responder.join().expect("responder");
    assert_eq!(
        response,
        ApprovalResponse::Answered(ApprovalAnswer::grant(ApprovalChoice::Once))
    );
}
