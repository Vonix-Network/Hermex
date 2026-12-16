//! v1.0.4 L16-03 witnesses: native manual compaction wired into the agent turn loop.
//!
//! Public API only: durable sessions, the agent turn entry points, and an explicit
//! Responses compaction transport.

use hermes_agent_rs::agent::{
    Agent, AgentToolOptions, ClosureNativeCompactionTransport, ManualCompactionFallback,
    ManualCompactionOptions, ManualCompactionOutcome, NativeCompactionTransport,
};
use hermes_agent_rs::compress::{NativeCompactionMode, NATIVE_COMPACTION_CHECKPOINT_NOTICE};
use hermes_agent_rs::error::AppError;
use hermes_agent_rs::home::ProfileHome;
use hermes_agent_rs::persistence::SessionStore;
use hermes_agent_rs::provider::{
    CompletionMode, CompletionRequest, CompletionResponse, Provider, ProviderError,
    ProviderResponse, ProviderRoute, ProviderToolCallingRequest,
};
use hermes_agent_rs::tools::CancelToken;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temp_home(label: &str) -> ProfileHome {
    let root = std::env::temp_dir().join(format!(
        "hermes-rs-agent-compaction-{label}-{}-{}",
        std::process::id(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).expect("create compaction test home");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))
            .expect("restrict compaction test home");
    }
    let home = ProfileHome::resolve_from(Some("default"), Some(root.into_os_string()), None)
        .expect("resolve compaction test home");
    home.ensure().expect("ensure compaction test home");
    home
}

fn route() -> ProviderRoute {
    ProviderRoute {
        provider: "openai-responses".to_string(),
        model: "gpt-5.6-codex".to_string(),
        base_url: Some("https://api.openai.com/v1".to_string()),
    }
}

fn seed_session(home: &ProfileHome, route: &ProviderRoute, rows: &[(&str, &str)]) -> String {
    let store = SessionStore::open(home).expect("open seed store");
    let session = store
        .create_session(
            &home.name,
            &route.model,
            Some(&format!(
                "compaction test {}",
                TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
            )),
        )
        .expect("create compaction session");
    for (role, content) in rows {
        store
            .append_message(&session, role, content)
            .expect("seed compaction message");
    }
    session
}

fn completed_checkpoint(encrypted_content: &str) -> Value {
    json!({
        "status": "completed",
        "output": [
            {"type": "reasoning", "encrypted_content": "unrelated"},
            {"type": "compaction", "encrypted_content": encrypted_content}
        ]
    })
}

type SentRequests = Arc<Mutex<Vec<Value>>>;

fn queued_transport(
    responses: Vec<Result<Value, String>>,
) -> (impl NativeCompactionTransport, SentRequests) {
    let queue = Arc::new(Mutex::new(VecDeque::from(responses)));
    let requests: SentRequests = Arc::new(Mutex::new(Vec::new()));
    let queued = Arc::clone(&queue);
    let sent = Arc::clone(&requests);
    let transport = ClosureNativeCompactionTransport::new(
        move |request: &Value,
              _cancel: Option<&CancelToken>,
              _deadline: Option<Instant>|
              -> Result<Value, String> {
            sent.lock().expect("sent lock").push(request.clone());
            queued
                .lock()
                .expect("queue lock")
                .pop_front()
                .unwrap_or_else(|| Err("no queued compaction response".to_string()))
        },
    );
    (transport, requests)
}

fn compaction_agent(
    home: ProfileHome,
    route: ProviderRoute,
    transport: impl NativeCompactionTransport + 'static,
) -> Agent {
    Agent::open(home, route)
        .expect("open agent")
        .with_native_compaction_mode(NativeCompactionMode::Enabled, None)
        .with_native_compaction_transport(transport)
}

struct RecordingProvider {
    calls: Arc<Mutex<Vec<Vec<String>>>>,
    answer: String,
}

impl RecordingProvider {
    fn new(answer: &str) -> (Self, Arc<Mutex<Vec<Vec<String>>>>) {
        let calls = Arc::new(Mutex::new(Vec::new()));
        (
            Self {
                calls: Arc::clone(&calls),
                answer: answer.to_string(),
            },
            calls,
        )
    }
}

impl Provider for RecordingProvider {
    fn complete(&self, _request: &CompletionRequest<'_>) -> Result<CompletionResponse, AppError> {
        Err(AppError::Provider(
            "text completion is not part of this witness".into(),
        ))
    }

    fn execute_tool_calling(
        &self,
        request: &ProviderToolCallingRequest<'_>,
    ) -> Result<ProviderResponse, ProviderError> {
        self.calls.lock().expect("calls lock").push(
            request
                .messages
                .iter()
                .map(|message| message.content.clone())
                .collect(),
        );
        Ok(ProviderResponse {
            content: self.answer.clone(),
            mode: CompletionMode::NonStreaming,
            finish_reason: Some("stop".to_string()),
            tool_calls: Vec::new(),
            usage: Default::default(),
        })
    }
}

#[test]
fn manual_trigger_request_and_checkpoint_commit() {
    let home = temp_home("manual-trigger");
    let route = route();
    let session = seed_session(
        &home,
        &route,
        &[
            ("user", "first question"),
            ("assistant", "first answer"),
            ("user", "second question"),
            ("assistant", "second answer"),
        ],
    );
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![Ok(completed_checkpoint("cp-one"))]);
    let agent = compaction_agent(home, route, transport);

    let outcome = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("manual compaction outcome");
    let messages = match outcome {
        ManualCompactionOutcome::Compacted { messages } => messages,
        other => panic!("expected compacted outcome, got {other:?}"),
    };
    assert_eq!(messages.len(), 4);

    let sent = requests.lock().expect("requests lock");
    assert_eq!(sent.len(), 1);
    let request = &sent[0];
    assert_eq!(request["stream"], json!(true));
    assert!(request.get("context_management").is_none());
    let input = request["input"].as_array().expect("input must be an array");
    assert_eq!(input.last(), Some(&json!({"type": "compaction_trigger"})));
    assert_eq!(
        input
            .iter()
            .filter(|item| item["type"] == json!("compaction_trigger"))
            .count(),
        1
    );
    let wire_messages = request["messages"]
        .as_array()
        .expect("messages must be an array");
    assert_eq!(wire_messages.len(), 4);
    assert_eq!(wire_messages[0]["content"], json!("first question"));
    assert_eq!(wire_messages[1]["content"], json!("first answer"));
    assert_eq!(wire_messages[2]["content"], json!("second question"));
    assert_eq!(wire_messages[3]["content"], json!("second answer"));

    let transcript = agent
        .session_transcript_with_checkpoints(&session)
        .expect("checkpointed transcript");
    assert_eq!(transcript.len(), 4);
    assert_eq!(transcript[0]["content"], json!("first question"));
    assert_eq!(transcript[3]["content"], json!("second answer"));
    let items = transcript[3]["codex_reasoning_items"]
        .as_array()
        .expect("checkpoint attached to newest assistant");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["type"], json!("compaction"));
    assert_eq!(items[0]["encrypted_content"], json!("cp-one"));
    assert_eq!(items[0]["_issuer_model"], json!("gpt-5.6-codex"));
    assert_eq!(items[0]["_codex_output_index"], json!(1));
    assert!(
        items[0]["_issuer_kind"]
            .as_str()
            .is_some_and(|kind| !kind.is_empty()),
        "issuer provenance must be stamped"
    );

    let state = agent.session_compressor_state(&session);
    assert!(state.last_compression_made_progress);
    assert!(state.awaiting_real_usage_after_compression);
    assert_eq!(state.last_compression_rough_tokens, 0);
    assert!(!state.last_compress_aborted);
    assert!(!state.last_compress_refused_would_grow);
    assert!(!state.last_summary_fallback_used);
    assert!(!state.last_feasibility_skip);
    assert!(state.last_summary_error.is_none());

    let durable = store.read_messages(&session).expect("read durable");
    assert_eq!(
        durable.len(),
        4,
        "native compaction preserves plaintext rows"
    );
}

#[test]
fn second_compaction_preserves_old_checkpoint_for_wire_and_shadows_it_locally() {
    let home = temp_home("checkpoint-preservation");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u1"), ("assistant", "a1")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![
        Ok(completed_checkpoint("cp-one")),
        Ok(completed_checkpoint("cp-two")),
    ]);
    let agent = compaction_agent(home, route, transport);

    let first = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("first compaction");
    assert!(matches!(first, ManualCompactionOutcome::Compacted { .. }));

    store
        .append_message(&session, "assistant", "a2")
        .expect("append later assistant");
    let second = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("second compaction");
    assert!(matches!(second, ManualCompactionOutcome::Compacted { .. }));

    let sent = requests.lock().expect("requests lock");
    assert_eq!(sent.len(), 2);
    let second_messages = sent[1]["messages"]
        .as_array()
        .expect("second request messages");
    assert_eq!(second_messages.len(), 3);
    let preserved = second_messages[1]["codex_reasoning_items"]
        .as_array()
        .expect("wire request must carry the existing checkpoint");
    assert_eq!(preserved[0]["encrypted_content"], json!("cp-one"));

    let transcript = agent
        .session_transcript_with_checkpoints(&session)
        .expect("transcript");
    assert_eq!(transcript.len(), 3);
    assert_eq!(transcript[0]["content"], json!("u1"));
    assert_eq!(transcript[1]["content"], json!("a1"));
    assert_eq!(transcript[2]["content"], json!("a2"));
    assert!(
        transcript[1].get("codex_reasoning_items").is_none(),
        "older shadowed checkpoint must be dropped from the active transcript"
    );
    let newest = transcript[2]["codex_reasoning_items"]
        .as_array()
        .expect("newest assistant carries new checkpoint");
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[0]["encrypted_content"], json!("cp-two"));
    assert!(transcript[0].get("codex_reasoning_items").is_none());

    let durable = store.read_messages(&session).expect("durable rows");
    assert_eq!(durable.len(), 3, "every plaintext row stays durable");
    assert!(durable
        .iter()
        .all(|row| row.content != NATIVE_COMPACTION_CHECKPOINT_NOTICE));
}

#[test]
fn checkpoint_without_assistant_appends_notice_row_and_persists_it() {
    let home = temp_home("no-assistant");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "only user")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, _requests) = queued_transport(vec![Ok(completed_checkpoint("cp-notice"))]);
    let agent = compaction_agent(home, route, transport);

    let outcome = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("manual compaction");
    let messages = match outcome {
        ManualCompactionOutcome::Compacted { messages } => messages,
        other => panic!("expected compacted outcome, got {other:?}"),
    };
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[1]["role"], json!("assistant"));
    assert_eq!(
        messages[1]["content"],
        json!(NATIVE_COMPACTION_CHECKPOINT_NOTICE)
    );
    assert_eq!(
        messages[1]["codex_reasoning_items"][0]["encrypted_content"],
        json!("cp-notice")
    );

    let durable = store.read_messages(&session).expect("durable rows");
    assert_eq!(durable.len(), 2);
    assert_eq!(durable[1].role, "assistant");
    assert_eq!(durable[1].content, NATIVE_COMPACTION_CHECKPOINT_NOTICE);

    let transcript = agent
        .session_transcript_with_checkpoints(&session)
        .expect("transcript");
    assert_eq!(transcript.len(), 2);
    assert_eq!(
        transcript[1]["codex_reasoning_items"][0]["encrypted_content"],
        json!("cp-notice")
    );
}

#[test]
fn ineligible_routes_focus_and_force_leave_transcript_unchanged() {
    let home = temp_home("gating");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u"), ("assistant", "a")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![Ok(completed_checkpoint("cp-never"))]);
    let agent = compaction_agent(home.clone(), route.clone(), transport);

    let focused = agent
        .manual_compact_session(
            &session,
            &ManualCompactionOptions::manual().with_focus("release notes"),
        )
        .expect("focused outcome");
    assert_eq!(
        focused,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::NotEligible
        }
    );
    let mut non_forced = ManualCompactionOptions::manual();
    non_forced.force = false;
    let not_forced = agent
        .manual_compact_session(&session, &non_forced)
        .expect("non-forced outcome");
    assert_eq!(
        not_forced,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::NotEligible
        }
    );
    assert!(requests.lock().expect("requests lock").is_empty());
    assert!(
        agent.session_transcript_with_checkpoints(&session).unwrap()[1]
            .get("codex_reasoning_items")
            .is_none()
    );

    let (mock_transport, mock_requests) =
        queued_transport(vec![Ok(completed_checkpoint("cp-mock"))]);
    let mock_agent = compaction_agent(
        home.clone(),
        ProviderRoute {
            provider: "mock".to_string(),
            model: "gpt-5.6-codex".to_string(),
            base_url: None,
        },
        mock_transport,
    );
    let not_route = mock_agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("mock route outcome");
    assert_eq!(
        not_route,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::NotEligible
        }
    );
    assert!(mock_requests.lock().expect("mock requests lock").is_empty());

    let (old_model_transport, old_model_requests) =
        queued_transport(vec![Ok(completed_checkpoint("cp-old-model"))]);
    let old_model_agent = compaction_agent(
        home,
        ProviderRoute {
            provider: "openai-responses".to_string(),
            model: "gpt-6.2-sol".to_string(),
            base_url: Some("https://api.openai.com/v1".to_string()),
        },
        old_model_transport,
    );
    let old_model = old_model_agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("old model outcome");
    assert_eq!(
        old_model,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::NotEligible
        }
    );
    assert!(old_model_requests
        .lock()
        .expect("old model requests lock")
        .is_empty());
    let durable = store.read_messages(&session).expect("durable rows");
    assert_eq!(durable.len(), 2);
}

#[test]
fn provider_failure_missing_checkpoint_and_empty_transcript_fall_back_cleanly() {
    let home = temp_home("fallback");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u"), ("assistant", "a")]);
    let empty_session = seed_session(&home, &route, &[]);
    let (transport, requests) = queued_transport(vec![
        Err("upstream failed".to_string()),
        Ok(json!({"status": "completed", "output": []})),
        Ok(
            json!({"status": "failed", "output": [{"type": "compaction", "encrypted_content": "cp"}]}),
        ),
    ]);
    let agent = compaction_agent(home, route, transport);

    let failed = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("provider failure outcome");
    assert_eq!(
        failed,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::ProviderFailed
        }
    );
    let missing = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("missing checkpoint outcome");
    assert_eq!(
        missing,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::MissingCheckpoint
        }
    );
    let incomplete = agent
        .manual_compact_session(&session, &ManualCompactionOptions::manual())
        .expect("incomplete response outcome");
    assert_eq!(
        incomplete,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::MissingCheckpoint
        }
    );
    let empty = agent
        .manual_compact_session(&empty_session, &ManualCompactionOptions::manual())
        .expect("empty transcript outcome");
    assert_eq!(
        empty,
        ManualCompactionOutcome::Unchanged {
            reason: ManualCompactionFallback::EmptyTranscript
        }
    );
    assert_eq!(requests.lock().expect("requests lock").len(), 3);

    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    assert_eq!(state.last_compression_rough_tokens, 0);
    assert!(state.last_summary_error.is_none());
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert_eq!(transcript.len(), 2);
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn pre_cancelled_and_pre_expired_compaction_do_nothing() {
    let home = temp_home("pre-control");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u"), ("assistant", "a")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![Ok(completed_checkpoint("cp-never"))]);
    let agent = compaction_agent(home, route, transport);

    let cancel = CancelToken::new();
    cancel.cancel();
    let cancelled = agent.manual_compact_session(
        &session,
        &ManualCompactionOptions::manual().with_cancel(cancel),
    );
    assert!(matches!(cancelled, Err(AppError::InvalidInput(_))));

    let expired = agent.manual_compact_session(
        &session,
        &ManualCompactionOptions::manual().with_deadline(Instant::now() - Duration::from_secs(1)),
    );
    assert!(matches!(expired, Err(AppError::Deadline(_))));
    assert!(requests.lock().expect("requests lock").is_empty());

    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn cancel_during_compaction_does_not_commit_checkpoint_or_flags() {
    let home = temp_home("cancel-during");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u"), ("assistant", "a")]);
    let store = SessionStore::open(&home).expect("open store");
    let cancel = CancelToken::new();
    let cancel_for_transport = cancel.clone();
    let calls = Arc::new(Mutex::new(0usize));
    let calls_for_transport = Arc::clone(&calls);
    let transport = ClosureNativeCompactionTransport::new(
        move |_request: &Value,
              _cancel: Option<&CancelToken>,
              _deadline: Option<Instant>|
              -> Result<Value, String> {
            *calls_for_transport.lock().expect("calls lock") += 1;
            cancel_for_transport.cancel();
            Ok(completed_checkpoint("cp-cancelled"))
        },
    );
    let agent = compaction_agent(home, route, transport);

    let outcome = agent.manual_compact_session(
        &session,
        &ManualCompactionOptions::manual().with_cancel(cancel),
    );
    assert!(matches!(outcome, Err(AppError::InvalidInput(_))));
    assert_eq!(*calls.lock().expect("calls lock"), 1);

    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn deadline_crossing_during_compaction_does_not_commit_checkpoint_or_flags() {
    let home = temp_home("deadline-during");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "u"), ("assistant", "a")]);
    let store = SessionStore::open(&home).expect("open store");
    let transport = ClosureNativeCompactionTransport::new(
        move |_request: &Value,
              _cancel: Option<&CancelToken>,
              _deadline: Option<Instant>|
              -> Result<Value, String> {
            thread::sleep(Duration::from_millis(25));
            Ok(completed_checkpoint("cp-expired"))
        },
    );
    let agent = compaction_agent(home, route, transport);

    let outcome = agent.manual_compact_session(
        &session,
        &ManualCompactionOptions::manual()
            .with_deadline(Instant::now() + Duration::from_millis(10)),
    );
    assert!(matches!(outcome, Err(AppError::Deadline(_))));

    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn armed_manual_compaction_runs_before_the_next_turn_provider_request() {
    let home = temp_home("pending-turn");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "old q"), ("assistant", "old a")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![Ok(completed_checkpoint("cp-turn"))]);
    let agent = compaction_agent(home, route, transport);
    let (provider, provider_calls) = RecordingProvider::new("turn answer");

    agent
        .request_manual_compaction(&session, None)
        .expect("arm manual compaction");
    let answer = agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "next question",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("turn after pending compaction");
    assert_eq!(answer, "turn answer");

    let sent = requests.lock().expect("requests lock");
    assert_eq!(sent.len(), 1, "armed compaction must run exactly once");
    let compaction_messages = sent[0]["messages"].as_array().expect("request messages");
    assert_eq!(compaction_messages.len(), 2);
    assert_eq!(compaction_messages[0]["content"], json!("old q"));
    assert_eq!(compaction_messages[1]["content"], json!("old a"));
    assert_eq!(
        sent[0]["input"].as_array().unwrap().last(),
        Some(&json!({"type": "compaction_trigger"}))
    );
    drop(sent);

    let calls = provider_calls.lock().expect("provider calls lock");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].last().map(String::as_str), Some("next question"));
    drop(calls);

    let durable = store.read_messages(&session).expect("durable rows");
    assert_eq!(durable.len(), 4);
    assert_eq!(durable[2].content, "next question");
    assert_eq!(durable[3].content, "turn answer");
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert_eq!(transcript.len(), 4);
    assert_eq!(
        transcript[1]["codex_reasoning_items"][0]["encrypted_content"],
        json!("cp-turn")
    );
    assert!(transcript[3].get("codex_reasoning_items").is_none());
    assert!(
        agent
            .session_compressor_state(&session)
            .awaiting_real_usage_after_compression
    );

    let second_answer = agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "third question",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("second regular turn");
    assert_eq!(second_answer, "turn answer");
    assert_eq!(
        requests.lock().expect("requests lock").len(),
        1,
        "pending compaction is one-shot"
    );
}

#[test]
fn armed_compaction_aborts_turn_without_provider_or_commit_on_pre_cancel_or_deadline() {
    let home = temp_home("pending-pre-control");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "old q"), ("assistant", "old a")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![
        Ok(completed_checkpoint("cp-never-1")),
        Ok(completed_checkpoint("cp-never-2")),
    ]);
    let agent = compaction_agent(home, route, transport);
    let (provider, provider_calls) = RecordingProvider::new("never used");

    let cancel = CancelToken::new();
    cancel.cancel();
    agent
        .request_manual_compaction(&session, None)
        .expect("arm for cancel");
    let cancelled = agent.chat_existing_with_tools_options_and_provider(
        &session,
        "msg 1",
        &provider,
        &AgentToolOptions {
            cancel: Some(cancel),
            ..Default::default()
        },
    );
    assert!(matches!(cancelled, Err(AppError::InvalidInput(_))));

    agent
        .request_manual_compaction(&session, None)
        .expect("arm for deadline");
    let expired = agent.chat_existing_with_tools_options_and_provider(
        &session,
        "msg 2",
        &provider,
        &AgentToolOptions {
            deadline: Some(Instant::now() - Duration::from_secs(1)),
            ..Default::default()
        },
    );
    assert!(matches!(expired, Err(AppError::Deadline(_))));

    assert!(requests.lock().expect("requests lock").is_empty());
    assert!(provider_calls
        .lock()
        .expect("provider calls lock")
        .is_empty());
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn armed_compaction_cancelled_after_response_does_not_call_provider_or_commit() {
    let home = temp_home("pending-post-cancel");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "old q"), ("assistant", "old a")]);
    let store = SessionStore::open(&home).expect("open store");
    let cancel = CancelToken::new();
    let cancel_for_transport = cancel.clone();
    let transport = ClosureNativeCompactionTransport::new(
        move |_request: &Value,
              _cancel: Option<&CancelToken>,
              _deadline: Option<Instant>|
              -> Result<Value, String> {
            cancel_for_transport.cancel();
            Ok(completed_checkpoint("cp-late-cancel"))
        },
    );
    let agent = compaction_agent(home, route, transport);
    let (provider, provider_calls) = RecordingProvider::new("never used");

    agent
        .request_manual_compaction(&session, None)
        .expect("arm compaction");
    let outcome = agent.chat_existing_with_tools_options_and_provider(
        &session,
        "new msg",
        &provider,
        &AgentToolOptions {
            cancel: Some(cancel),
            ..Default::default()
        },
    );
    assert!(matches!(outcome, Err(AppError::InvalidInput(_))));
    assert!(provider_calls
        .lock()
        .expect("provider calls lock")
        .is_empty());
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn armed_compaction_deadline_expired_after_response_does_not_call_provider_or_commit() {
    let home = temp_home("pending-post-deadline");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "old q"), ("assistant", "old a")]);
    let store = SessionStore::open(&home).expect("open store");
    let transport = ClosureNativeCompactionTransport::new(
        move |_request: &Value,
              _cancel: Option<&CancelToken>,
              _deadline: Option<Instant>|
              -> Result<Value, String> {
            thread::sleep(Duration::from_millis(25));
            Ok(completed_checkpoint("cp-late-deadline"))
        },
    );
    let agent = compaction_agent(home, route, transport);
    let (provider, provider_calls) = RecordingProvider::new("never used");

    agent
        .request_manual_compaction(&session, None)
        .expect("arm compaction");
    let outcome = agent.chat_existing_with_tools_options_and_provider(
        &session,
        "new msg",
        &provider,
        &AgentToolOptions {
            deadline: Some(Instant::now() + Duration::from_millis(10)),
            ..Default::default()
        },
    );
    assert!(matches!(outcome, Err(AppError::Deadline(_))));
    assert!(provider_calls
        .lock()
        .expect("provider calls lock")
        .is_empty());
    assert_eq!(store.read_messages(&session).unwrap().len(), 2);
    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}

#[test]
fn armed_compaction_failure_falls_back_and_still_runs_the_turn() {
    let home = temp_home("pending-fallback");
    let route = route();
    let session = seed_session(&home, &route, &[("user", "old q"), ("assistant", "old a")]);
    let store = SessionStore::open(&home).expect("open store");
    let (transport, requests) = queued_transport(vec![Err("compaction endpoint down".to_string())]);
    let agent = compaction_agent(home, route, transport);
    let (provider, provider_calls) = RecordingProvider::new("normal answer");

    agent
        .request_manual_compaction(&session, None)
        .expect("arm compaction");
    let answer = agent
        .chat_existing_with_tools_options_and_provider(
            &session,
            "question",
            &provider,
            &AgentToolOptions::default(),
        )
        .expect("turn survives fallback");
    assert_eq!(answer, "normal answer");
    assert_eq!(requests.lock().expect("requests lock").len(), 1);
    assert_eq!(provider_calls.lock().expect("provider calls lock").len(), 1);
    let durable = store.read_messages(&session).unwrap();
    assert_eq!(durable.len(), 4);
    assert_eq!(durable[2].content, "question");
    assert_eq!(durable[3].content, "normal answer");
    let state = agent.session_compressor_state(&session);
    assert!(!state.last_compression_made_progress);
    assert!(!state.awaiting_real_usage_after_compression);
    let transcript = agent.session_transcript_with_checkpoints(&session).unwrap();
    assert!(transcript[1].get("codex_reasoning_items").is_none());
}
