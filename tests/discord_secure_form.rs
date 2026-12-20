//! Secure-input Discord form contract: card body, requester-only button and modal submit,
//! ephemeral acknowledgement, and the store hand-off. No live Discord; payloads are shaped like
//! the interactions Discord posts to the bot.

use hermes_agent_rs::platforms::discord::{
    secret_form_closed_patch, secret_form_expired_patch, secret_form_saved_response,
    DiscordAdapter, InteractionOutcome, SecretFormError, SecretFormModal, SECURE_INPUT_OPEN_PREFIX,
    SECURE_INPUT_VALUE_PREFIX,
};
use hermes_agent_rs::platforms::{AdapterConfig, TriggerPolicy};
use hermes_agent_rs::secure_input;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

const BOT_ID: &str = "999";
const GUILD: &str = "100";
const CHANNEL: &str = "200";
const REQUESTER: &str = "300";
const OTHER: &str = "301";

static NEXT: AtomicU64 = AtomicU64::new(1);

fn make_adapter() -> DiscordAdapter {
    let config = AdapterConfig::new("test-bot-token-secret")
        .with_bot_user(BOT_ID)
        .with_allowlists(&[GUILD], &[CHANNEL])
        .with_trigger(TriggerPolicy {
            require_mention: true,
            command_prefix: None,
            allow_direct_messages: false,
        });
    DiscordAdapter::new(config)
}

fn component(interaction_id: &str, channel: &str, user: &str, custom_id: &str) -> Value {
    json!({
        "id": interaction_id,
        "type": 3,
        "channel_id": channel,
        "guild_id": GUILD,
        "member": {"user": {"id": user, "username": "alice"}},
        "data": {"custom_id": custom_id, "component_type": 2}
    })
}

fn modal_submit(
    interaction_id: &str,
    channel: &str,
    user: &str,
    request_id: &str,
    value: &str,
) -> Value {
    let custom_id = format!("{SECURE_INPUT_VALUE_PREFIX}{request_id}");
    json!({
        "id": interaction_id,
        "type": 5,
        "channel_id": channel,
        "guild_id": GUILD,
        "member": {"user": {"id": user, "username": "alice"}},
        "data": {
            "custom_id": custom_id,
            "components": [{
                "type": 1,
                "components": [{
                    "type": 4,
                    "custom_id": custom_id,
                    "value": value
                }]
            }]
        }
    })
}

struct TempRoot(PathBuf);

impl TempRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "hermes-rs-discord-secure-form-{}-{label}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn card_body_names_the_variable_and_carries_only_the_open_button() {
    let mut adapter = make_adapter();
    let body = adapter
        .begin_secret_form(
            "r1",
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .expect("card body");
    assert!(body["content"].as_str().unwrap().contains("GITHUB_TOKEN"));
    assert!(body["content"]
        .as_str()
        .unwrap()
        .contains(&format!("<@{REQUESTER}>")));
    assert_eq!(body["allowed_mentions"]["users"], json!([REQUESTER]));
    assert_eq!(
        body["embeds"][0]["title"],
        "Hermes is asking for GITHUB_TOKEN"
    );
    assert_eq!(body["embeds"][0]["description"], "Create the release");
    assert_eq!(
        body["components"][0]["components"][0]["custom_id"],
        format!("{SECURE_INPUT_OPEN_PREFIX}r1")
    );
    assert_eq!(body["components"][0]["components"][0]["type"], 2);
    assert_eq!(adapter.pending_secret_forms(), 1);
    assert!(!body.to_string().contains("secret value"));
}

#[test]
fn begin_secret_form_refuses_bad_ids_names_and_malformed_requests() {
    let mut adapter = make_adapter();
    assert!(matches!(
        adapter.begin_secret_form("r1", "lower", "reason", REQUESTER, CHANNEL),
        Err(SecretFormError::InvalidValue(_))
    ));
    assert!(matches!(
        adapter.begin_secret_form("r1", "TOKEN_X", "reason", "not-an-id", CHANNEL),
        Err(SecretFormError::InvalidId("requester id"))
    ));
    assert!(matches!(
        adapter.begin_secret_form("r1", "TOKEN_X", "reason", REQUESTER, "has space"),
        Err(SecretFormError::InvalidId("channel id"))
    ));
    assert!(matches!(
        adapter.begin_secret_form("bad id", "TOKEN_X", "reason", REQUESTER, CHANNEL),
        Err(SecretFormError::InvalidValue(_))
    ));
    for index in 0..16 {
        adapter
            .begin_secret_form(
                &format!("r{index}"),
                "TOKEN_X",
                "reason",
                REQUESTER,
                CHANNEL,
            )
            .unwrap();
    }
    assert!(matches!(
        adapter.begin_secret_form("r99", "TOKEN_X", "reason", REQUESTER, CHANNEL),
        Err(SecretFormError::TooMany)
    ));
}

#[test]
fn requester_click_opens_the_modal_and_response_body_is_bounded() {
    let mut adapter = make_adapter();
    adapter
        .begin_secret_form(
            "r1",
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .unwrap();

    let outcome = adapter.handle_interaction(&component(
        "9001",
        CHANNEL,
        REQUESTER,
        &format!("{SECURE_INPUT_OPEN_PREFIX}r1"),
    ));
    let InteractionOutcome::Modal(modal) = outcome else {
        panic!("expected a modal outcome, got {outcome:?}");
    };
    assert_eq!(
        modal,
        SecretFormModal {
            request_id: "r1".to_owned(),
            name: "GITHUB_TOKEN".to_owned(),
        }
    );
    let body = modal.response_body();
    assert_eq!(body["type"], 9);
    assert_eq!(
        body["data"]["custom_id"],
        format!("{SECURE_INPUT_VALUE_PREFIX}r1")
    );
    let title = body["data"]["title"].as_str().unwrap();
    assert!(title.chars().count() <= 45, "{title}");
    let input = &body["data"]["components"][0]["components"][0];
    assert_eq!(input["type"], 4);
    assert_eq!(input["style"], 1);
    assert_eq!(input["required"], true);
    assert_eq!(input["max_length"], 4000);
    assert_eq!(input["custom_id"], format!("{SECURE_INPUT_VALUE_PREFIX}r1"));
}

#[test]
fn another_user_cannot_open_or_submit_the_form() {
    let mut adapter = make_adapter();
    adapter
        .begin_secret_form(
            "r1",
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .unwrap();

    let open = adapter.handle_interaction(&component(
        "9001",
        CHANNEL,
        OTHER,
        &format!("{SECURE_INPUT_OPEN_PREFIX}r1"),
    ));
    let InteractionOutcome::Refusal(refusal) = open else {
        panic!("expected refusal for another user, got {open:?}");
    };
    assert!(refusal.text.contains("Only the person"));
    assert_eq!(refusal.response_body()["data"]["flags"], 64);
    assert_eq!(adapter.pending_secret_forms(), 1);

    let submit = adapter.handle_interaction(&modal_submit("9002", CHANNEL, OTHER, "r1", "hunter2"));
    let InteractionOutcome::Refusal(refusal) = &submit else {
        panic!("expected refusal for another user submit, got {submit:?}");
    };
    assert!(refusal.text.contains("Only the person"));
    assert_eq!(adapter.pending_secret_forms(), 1);
    assert!(!format!("{submit:?}").contains("hunter2"));
}

#[test]
fn unauthorized_channel_and_duplicate_interactions_are_ignored() {
    let mut adapter = make_adapter();
    adapter
        .begin_secret_form(
            "r1",
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .unwrap();
    let custom_id = format!("{SECURE_INPUT_OPEN_PREFIX}r1");

    let ignored = adapter.handle_interaction(&component("9001", "999999", REQUESTER, &custom_id));
    assert_eq!(ignored, InteractionOutcome::Ignore);

    // First click is consumed; a duplicate interaction id is ignored.
    let first = adapter.handle_interaction(&component("9002", CHANNEL, REQUESTER, &custom_id));
    assert!(matches!(first, InteractionOutcome::Modal(_)));
    let duplicate = adapter.handle_interaction(&component("9002", CHANNEL, REQUESTER, &custom_id));
    assert_eq!(duplicate, InteractionOutcome::Ignore);

    // An unrelated component custom_id is not ours.
    let unrelated =
        adapter.handle_interaction(&component("9003", CHANNEL, REQUESTER, "other:button"));
    assert_eq!(unrelated, InteractionOutcome::Ignore);
}

#[test]
fn modal_submit_returns_the_secret_once_and_redacts_debug() {
    let mut adapter = make_adapter();
    adapter
        .begin_secret_form(
            "r1",
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .unwrap();

    let outcome = adapter.handle_interaction(&modal_submit(
        "9001",
        CHANNEL,
        REQUESTER,
        "r1",
        "  ghp_submitted_secret_123456  ",
    ));
    let InteractionOutcome::SecretSubmitted(submission) = outcome else {
        panic!("expected SecretSubmitted, got {outcome:?}");
    };
    assert_eq!(submission.request_id, "r1");
    assert_eq!(submission.name, "GITHUB_TOKEN");
    assert_eq!(submission.value.expose(), "ghp_submitted_secret_123456");
    assert!(!format!("{submission:?}").contains("ghp_submitted_secret_123456"));
    assert_eq!(adapter.pending_secret_forms(), 0);

    // A replay with a fresh interaction id is refused: the form is closed.
    let replay =
        adapter.handle_interaction(&modal_submit("9002", CHANNEL, REQUESTER, "r1", "again"));
    let InteractionOutcome::Refusal(refusal) = replay else {
        panic!("expected closed-form refusal, got {replay:?}");
    };
    assert!(refusal.text.contains("no longer open"));

    // Empty and oversized values are refused without closing the form.
    let mut fresh = make_adapter();
    fresh
        .begin_secret_form("r2", "TOKEN_X", "reason", REQUESTER, CHANNEL)
        .unwrap();
    let empty = fresh.handle_interaction(&modal_submit("9003", CHANNEL, REQUESTER, "r2", "   "));
    assert!(matches!(empty, InteractionOutcome::Refusal(_)));
    assert_eq!(fresh.pending_secret_forms(), 1);
    let oversized = fresh.handle_interaction(&modal_submit(
        "9004",
        CHANNEL,
        REQUESTER,
        "r2",
        &"x".repeat(4001),
    ));
    assert!(matches!(oversized, InteractionOutcome::Refusal(_)));
    assert_eq!(fresh.pending_secret_forms(), 1);
}

#[test]
fn response_bodies_are_ephemeral_and_never_contain_the_secret() {
    let saved = secret_form_saved_response("GITHUB_TOKEN");
    assert_eq!(saved["type"], 4);
    assert_eq!(saved["data"]["flags"], 64);
    assert!(saved["data"]["content"]
        .as_str()
        .unwrap()
        .contains("{{secret:GITHUB_TOKEN}}"));
    let closed = secret_form_closed_patch("GITHUB_TOKEN");
    assert_eq!(closed["components"], json!([]));
    assert_eq!(closed["embeds"], json!([]));
    let expired = secret_form_expired_patch("GITHUB_TOKEN");
    assert!(expired["content"].as_str().unwrap().contains("expired"));
}

#[test]
fn submitted_value_flows_into_the_secure_input_store() {
    let root = TempRoot::new("store");
    let request_id = secure_input::create_request(
        &root.0,
        "GITHUB_TOKEN",
        "Create the release",
        "session-1",
        CHANNEL,
        REQUESTER,
        None,
    )
    .expect("request record");
    let mut adapter = make_adapter();
    let body = adapter
        .begin_secret_form(
            &request_id,
            "GITHUB_TOKEN",
            "Create the release",
            REQUESTER,
            CHANNEL,
        )
        .expect("card body");
    assert_eq!(
        body["components"][0]["components"][0]["custom_id"],
        format!("{SECURE_INPUT_OPEN_PREFIX}{request_id}")
    );

    let outcome = adapter.handle_interaction(&modal_submit(
        "9001",
        CHANNEL,
        REQUESTER,
        &request_id,
        "ghp_flow_secret_123456",
    ));
    let InteractionOutcome::SecretSubmitted(submission) = outcome else {
        panic!("expected SecretSubmitted, got {outcome:?}");
    };
    let saved_name = secure_input::answer_request(
        &root.0,
        &submission.request_id,
        submission.value.expose(),
        None,
    )
    .expect("store answer");
    assert_eq!(saved_name, "GITHUB_TOKEN");
    assert_eq!(
        secure_input::request_status(&root.0, &request_id, None),
        "answered"
    );
    let (resolved, missing) =
        secure_input::resolve(&root.0, "Bearer {{secret:GITHUB_TOKEN}}", "session-1", None);
    assert_eq!(resolved, "Bearer ghp_flow_secret_123456");
    assert!(missing.is_empty());
}
