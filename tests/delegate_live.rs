//! Live production executor witnesses for `delegate_task` (L6-11):
//! an in-process child runs through the mock provider, continues its own
//! durable conversation, and accepts steering/stop through the live registry.

#![allow(clippy::type_complexity)]

use hermes_agent_rs::delegate::{
    steer_subagent, stop_subagent, DelegateScheduler, Executors, ParentScope, TaskSpec, TaskStatus,
};
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::provider::{
    CompletionMode, CompletionRequest, CompletionResponse, Provider, ProviderMessageRole,
    ProviderResponse, ProviderRoute, ProviderToolCallingRequest, Usage,
};
use hermes_agent_rs::tools::{DispatchRequest, DispatchStatus, ToolRuntime};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "hermes-delegate-live-{label}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let home =
        ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None).unwrap();
    home.ensure().unwrap();
    home
}

fn dispatch_session(
    rt: &ToolRuntime,
    tool: &str,
    args: Value,
    session: &str,
) -> (DispatchStatus, Value) {
    let raw = args.to_string();
    let outcome = rt.dispatch(DispatchRequest::new(tool, &raw).session(session));
    let payload = serde_json::from_str(&outcome.content).unwrap_or(Value::Null);
    (outcome.status, payload)
}

#[test]
fn live_child_runs_through_mock_provider_and_continues_its_own_session() {
    let home = temp_home("mock");
    std::fs::write(
        home.config_path(),
        "model:\n  provider: mock\n  default: mock-model\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(home.config_path(), std::fs::Permissions::from_mode(0o600))
            .unwrap();
    }
    let rt = ToolRuntime::production_for_home(home.clone());
    let session = "parent-live-mock-session";

    let (status, spawned) = dispatch_session(
        &rt,
        "delegate_task",
        json!({"tasks": [{"goal": "Inspect the live child execution path"}]}),
        session,
    );
    assert_eq!(status, DispatchStatus::Ok, "{spawned}");
    let entry = &spawned["results"][0];
    assert_eq!(entry["status"], "completed", "{spawned}");
    let summary = entry["summary"].as_str().expect("summary string");
    assert!(
        summary.contains("TASK:\nInspect the live child execution path"),
        "{summary}"
    );
    assert!(summary.starts_with("mock: "), "{summary}");
    let subagent_id = entry["subagent_id"]
        .as_str()
        .expect("subagent id")
        .to_owned();

    let child_dirs: Vec<_> = std::fs::read_dir(home.home.join("subagents"))
        .expect("child subagents directory")
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(child_dirs.len(), 1, "{child_dirs:?}");
    let child_dir = &child_dirs[0];
    assert!(
        child_dir.join("state.db").is_file(),
        "child durable session missing"
    );
    let transcript =
        std::fs::read_to_string(child_dir.join("transcript.jsonl")).expect("child transcript");
    assert!(
        transcript.contains("Inspect the live child execution path"),
        "{transcript}"
    );
    assert!(transcript.contains("mock: "), "{transcript}");

    let (status, continued) = dispatch_session(
        &rt,
        "delegate_task",
        json!({
            "action": "continue",
            "subagent_id": subagent_id,
            "message": "Follow up on the inspection"
        }),
        session,
    );
    assert_eq!(status, DispatchStatus::Ok, "{continued}");
    let continued_entry = &continued["results"][0];
    assert_eq!(continued_entry["status"], "completed", "{continued}");
    let continued_summary = continued_entry["summary"].as_str().unwrap();
    assert!(
        continued_summary.contains("Follow up on the inspection"),
        "{continued_summary}"
    );
    let transcript =
        std::fs::read_to_string(child_dir.join("transcript.jsonl")).expect("transcript");
    assert!(
        transcript.contains("Follow up on the inspection"),
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("\"role\":\"user\"").count(),
        2,
        "{transcript}"
    );
    assert_eq!(
        transcript.matches("\"role\":\"assistant\"").count(),
        2,
        "{transcript}"
    );
}

#[derive(Default)]
struct GateState {
    entered: bool,
    released: bool,
    calls: usize,
}

struct GateProvider {
    state: Arc<(Mutex<GateState>, Condvar)>,
}

impl GateProvider {
    fn wait_entered(&self) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut guard = self.state.0.lock().unwrap();
        while !guard.entered {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "provider was never entered");
            let (next, _) = self.state.1.wait_timeout(guard, remaining).unwrap();
            guard = next;
        }
    }

    fn release(&self) {
        let mut guard = self.state.0.lock().unwrap();
        guard.released = true;
        self.state.1.notify_all();
    }
}

impl Provider for GateProvider {
    fn complete(
        &self,
        request: &CompletionRequest<'_>,
    ) -> Result<CompletionResponse, hermes_agent_rs::AppError> {
        Ok(CompletionResponse {
            content: format!("live answer: {}", request.user_message),
        })
    }

    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, hermes_agent_rs::provider::ProviderError> {
        let call = {
            let mut guard = self.state.0.lock().unwrap();
            guard.calls += 1;
            guard.entered = true;
            self.state.1.notify_all();
            guard.calls
        };
        if call == 1 {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut guard = self.state.0.lock().unwrap();
            while !guard.released {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                let (next, _) = self.state.1.wait_timeout(guard, remaining).unwrap();
                guard = next;
            }
        }
        let user_message = request
            .messages
            .iter()
            .rev()
            .find(|message| message.role == ProviderMessageRole::User)
            .map(|message| message.content.as_str())
            .unwrap_or_default();
        Ok(ProviderResponse {
            content: format!("live answer: {user_message}"),
            mode: CompletionMode::NonStreaming,
            finish_reason: None,
            tool_calls: Vec::new(),
            usage: Usage::default(),
        })
    }
}

fn route() -> ProviderRoute {
    ProviderRoute {
        provider: "mock".into(),
        model: "mock-model".into(),
        base_url: None,
    }
}

fn scheduler_for(
    home: &ProfileHome,
    session: &str,
    state: Arc<(Mutex<GateState>, Condvar)>,
) -> DelegateScheduler {
    let executor = Arc::new(Executors::live(home.clone()).with_provider_factory(
        route(),
        move || {
            Box::new(GateProvider {
                state: state.clone(),
            })
        },
    ));
    let parent = ParentScope::new(session, home.home.clone()).unwrap();
    DelegateScheduler::new(parent, executor).with_control_registry()
}

#[test]
fn live_child_accepts_steering_and_delivers_it_after_the_current_turn() {
    let home = temp_home("steer");
    let state = Arc::new((Mutex::new(GateState::default()), Condvar::new()));
    let scheduler = scheduler_for(&home, "parent-live-steer", state.clone());
    let task = TaskSpec::new("sa-steer", "Run a task that can be steered");
    let runner = std::thread::spawn(move || scheduler.run(vec![task]));
    let provider = GateProvider {
        state: state.clone(),
    };
    provider.wait_entered();

    steer_subagent(
        "parent-live-steer",
        Some("sa-steer"),
        Some("include the steering marker"),
    )
    .expect("steer accepted");
    provider.release();

    let reports = runner.join().unwrap().expect("batch succeeds");
    let report = &reports[0];
    assert_eq!(report.status, TaskStatus::Completed, "{report:?}");
    assert_eq!(report.summary, "live answer: include the steering marker");
    let transcript = std::fs::read_to_string(
        home.home
            .join("subagents")
            .join("000-sa-steer")
            .join("transcript.jsonl"),
    )
    .expect("steered child transcript");
    assert!(
        transcript.contains("Run a task that can be steered"),
        "{transcript}"
    );
    assert!(
        transcript.contains("include the steering marker"),
        "{transcript}"
    );
}

#[test]
fn live_child_stop_returns_cancelled_partial_result() {
    let home = temp_home("stop");
    let state = Arc::new((Mutex::new(GateState::default()), Condvar::new()));
    let scheduler = scheduler_for(&home, "parent-live-stop", state.clone());
    let task = TaskSpec::new("sa-stop", "Run a task that will be stopped");
    let runner = std::thread::spawn(move || scheduler.run(vec![task]));
    let provider = GateProvider {
        state: state.clone(),
    };
    provider.wait_entered();

    stop_subagent("parent-live-stop", Some("sa-stop")).expect("stop accepted");
    let reports = runner.join().unwrap().expect("batch succeeds");
    provider.release();
    let report = &reports[0];
    assert_eq!(report.status, TaskStatus::Cancelled, "{report:?}");
    assert!(
        report
            .error
            .as_deref()
            .is_some_and(|error| error.contains("cancelled")),
        "{report:?}"
    );
}
