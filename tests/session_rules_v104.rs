//! v1.0.4 delta witnesses for session rules and the approval hardline power floor
//! (`session_rules/api_payloads.py`, `session_rules/turns.py`, `approval/detection/patterns.py`).

use hermes_agent_rs::approval::{
    ApprovalMode, ApprovalPolicy, ApprovalRequest, ApprovalScope, Decision,
};
use hermes_agent_rs::session_rules::{
    carries_audio, compacted_api_payload, durable_content, history_without_audio,
};
use serde_json::{json, Value};

const AUDIO_OMITTED: &str = "[audio omitted: not kept after the request settled]";
const SAVED_AUDIO_OMITTED: &str = "[audio omitted: not kept in saved history]";

fn audio_part(payload: &str) -> Value {
    json!({"type": "input_audio", "input_audio": {"data": payload, "format": "wav"}})
}

// ── session_rules/api_payloads.py ─────────────────────────────────────────────────────────

#[test]
fn settled_payload_drops_inline_audio_in_text_and_kept_history() {
    let turn = json!([
        {"type": "text", "text": "beeps?"},
        audio_part("UklGRlRBR0FEQVRB"),
    ]);
    let payload = json!({
        "text": turn,
        "api_turn_v1": {
            "media": [],
            "history": [{"role": "user", "content": turn}],
        },
    });
    assert!(carries_audio(&payload));

    let out = compacted_api_payload(&payload, "responses:scope:key").expect("audio compacts");
    assert_eq!(
        out["text"],
        json!([{"type": "text", "text": "beeps?"}, {"type": "text", "text": AUDIO_OMITTED}])
    );
    assert_eq!(
        out["api_turn_v1"]["history"][0]["content"],
        json!([{"type": "text", "text": "beeps?"}, {"type": "text", "text": AUDIO_OMITTED}])
    );
    let rendered = serde_json::to_string(&out).expect("json serializes");
    assert!(!rendered.contains("UklGRlRBR0FEQVRB"), "{rendered}");
    assert!(!carries_audio(&out));
}

#[test]
fn audio_in_kept_history_api_content_sidecar_is_replaced_too() {
    let history = json!([
        {"role": "assistant", "content": "earlier"},
        {
            "role": "user",
            "content": "beeps?",
            "api_content": [{"type": "text", "text": "beeps?"}, audio_part("UklGRg==")],
        },
    ]);
    let payload = json!({
        "text": "next",
        "api_turn_v1": {"media": [], "history": history},
    });
    assert!(carries_audio(&payload));

    let out = compacted_api_payload(&payload, "responses:chain:1").expect("history audio compacts");
    assert_eq!(
        out["api_turn_v1"]["history"][1]["api_content"],
        json!([{"type": "text", "text": "beeps?"}, {"type": "text", "text": AUDIO_OMITTED}])
    );
    // The unchanged row stays exactly as it was.
    assert_eq!(
        out["api_turn_v1"]["history"][0],
        json!({"role": "assistant", "content": "earlier"})
    );
    assert!(!carries_audio(&out));
}

#[test]
fn non_responses_terminal_row_drops_history_and_strips_text_audio() {
    let payload = json!({
        "text": [{"type": "text", "text": "beeps?"}, audio_part("UklGRg==")],
        "api_turn_v1": {"media": [], "history": [{"role": "user", "content": "old"}]},
    });
    let out = compacted_api_payload(&payload, "api:request:1").expect("payload compacts");
    assert_eq!(out["api_turn_v1"]["history"], Value::Null);
    assert_eq!(
        out["text"],
        json!([{"type": "text", "text": "beeps?"}, {"type": "text", "text": AUDIO_OMITTED}])
    );
    assert!(!carries_audio(&out));
}

#[test]
fn payload_without_audio_or_images_is_left_unchanged() {
    let payload = json!({
        "text": [{"type": "text", "text": "plain"}],
        "api_turn_v1": {"media": [], "history": [{"role": "user", "content": "plain"}]},
    });
    assert!(!carries_audio(&payload));
    assert_eq!(compacted_api_payload(&payload, "responses:scope:key"), None);
    assert_eq!(
        history_without_audio(&payload["api_turn_v1"]["history"]),
        payload["api_turn_v1"]["history"]
    );
}

#[test]
fn carries_audio_shape_table() {
    let cases: &[(Value, bool)] = &[
        (Value::Null, false),
        (json!({"text": "hello"}), false),
        (json!({"text": [{"type": "text", "text": "hello"}]}), false),
        (json!({"text": [audio_part("UklGRg==")]}), true),
        (
            json!({
                "text": "next",
                "api_turn_v1": {"history": [{"role": "user", "content": [audio_part("UklGRg==")]}]},
            }),
            true,
        ),
        (
            json!({
                "text": "next",
                "api_turn_v1": {"history": [{"role": "user", "api_content": [audio_part("UklGRg==")]}]},
            }),
            true,
        ),
    ];
    for (payload, expected) in cases {
        assert_eq!(carries_audio(payload), *expected, "payload {payload}");
    }
    // Non-list history is passed through untouched.
    let history = json!({"role": "user", "content": [audio_part("UklGRg==")]});
    assert_eq!(history_without_audio(&history), history);
}

// ── session_rules/turns.py: durable_content ───────────────────────────────────────────────

#[test]
fn saved_history_marks_the_audio_clip_it_does_not_keep() {
    let content = json!([
        {"type": "text", "text": "Describe this."},
        {"type": "input_audio", "input_audio": {"data": "UklGRg==", "format": "wav"}},
        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
    ]);
    assert_eq!(
        durable_content(&content),
        Value::String(format!(
            "Describe this.\n{SAVED_AUDIO_OMITTED}\n[screenshot]"
        ))
    );
}

#[test]
fn durable_content_keeps_detail_markers_audio_type_and_plain_strings() {
    assert_eq!(
        durable_content(&json!([
            {"type": "audio", "audio": {"data": "UklGRg=="}},
            {"type": "input_image", "image_url": {"url": "x", "detail": "high"}},
        ])),
        Value::String(format!("{SAVED_AUDIO_OMITTED}\n[screenshot detail=high]"))
    );
    assert_eq!(
        durable_content(&json!("plain text")),
        Value::String("plain text".to_owned())
    );
    assert_eq!(
        durable_content(&json!([{"type": "input_audio"}])),
        Value::String(SAVED_AUDIO_OMITTED.to_owned())
    );
    assert_eq!(durable_content(&json!([])), Value::Null);
}

// ── approval/detection/patterns.py: power hardline with sudo -l exemption ─────────────────

fn command_decision(command: &str) -> Decision {
    let policy = ApprovalPolicy::default();
    assert_eq!(policy.mode(), ApprovalMode::Ask);
    let arguments = json!({"command": command});
    policy.decide(&ApprovalRequest {
        tool: "terminal",
        arguments: &arguments,
        scope: ApprovalScope::Local,
        write: true,
        command: Some(command),
    })
}

fn assert_hardline(command: &str, description: &str) {
    match command_decision(command) {
        Decision::Deny { reason } => {
            assert!(
                reason.starts_with(&format!("BLOCKED (hardline): {description}.")),
                "{command:?}: {reason}"
            );
        }
        other => panic!("{command:?}: expected hardline Deny, got {other:?}"),
    }
}

fn assert_not_hardline(command: &str) {
    if let Decision::Deny { reason } = command_decision(command) {
        assert!(
            !reason.starts_with("BLOCKED (hardline)"),
            "{command:?}: unexpected hardline denial: {reason}"
        );
    }
}

#[test]
fn power_commands_are_hardline_blocked() {
    let cases: &[(&str, &str)] = &[
        ("reboot", "system shutdown/reboot"),
        ("/sbin/reboot", "system shutdown/reboot"),
        ("shutdown -h now", "system shutdown/reboot"),
        ("poweroff", "system shutdown/reboot"),
        ("halt", "system shutdown/reboot"),
        ("nice reboot", "system shutdown/reboot"),
        (
            "sudo -n /usr/bin/systemctl reboot",
            "systemctl poweroff/reboot",
        ),
        ("sudo -k /sbin/poweroff", "system shutdown/reboot"),
        ("init 0", "init 0/6 (shutdown/reboot)"),
        ("init 6", "init 0/6 (shutdown/reboot)"),
        ("systemctl reboot", "systemctl poweroff/reboot"),
        ("systemctl poweroff", "systemctl poweroff/reboot"),
        ("systemctl halt", "systemctl poweroff/reboot"),
        ("systemctl kexec", "systemctl poweroff/reboot"),
        ("telinit 0", "telinit 0/6 (shutdown/reboot)"),
        ("telinit 6", "telinit 0/6 (shutdown/reboot)"),
        // A sudo listing stays data; a later command, or a carrier's script, still runs.
        ("sudo -l reboot\nreboot", "system shutdown/reboot"),
        ("sudo -l echo $(reboot)", "system shutdown/reboot"),
        ("sudo -k su -c reboot", "system shutdown/reboot"),
        // `-l` is the prompt value, and `-ul` means user `l` — both run the command.
        ("sudo -p -l reboot", "system shutdown/reboot"),
        (
            "sudo -n -- /usr/bin/systemctl reboot",
            "systemctl poweroff/reboot",
        ),
        (
            "sudo -ul /usr/bin/systemctl reboot",
            "systemctl poweroff/reboot",
        ),
        ("sudo -ul su -c reboot", "system shutdown/reboot"),
        (
            "sudo -l /usr/bin/systemctl reboot; sudo -n /usr/bin/systemctl poweroff",
            "systemctl poweroff/reboot",
        ),
        // Substitutions expand even inside double quotes.
        ("echo \"$(su -c 'reboot')\"", "system shutdown/reboot"),
        (
            "x=\"$(runuser -u a -c 'reboot') tail\"",
            "system shutdown/reboot",
        ),
        // Heredoc text a shell remains in the scan; literal cat/tee bodies are data.
        (
            "bash <<'EOF'\ntrue; \"reboot\"\nEOF",
            "system shutdown/reboot",
        ),
        (
            "cat <<'EOF' | sh\ntrue; \"reboot\"\nEOF",
            "system shutdown/reboot",
        ),
        (
            "ssh host <<'EOF'\ntrue; \"reboot\"\nEOF",
            "system shutdown/reboot",
        ),
        (
            "cat <<'EOF'\nx\nEOF\ntrue; \"reboot\"",
            "system shutdown/reboot",
        ),
        ("cat <<EOF\ntrue; \"reboot\"\nEOF", "system shutdown/reboot"),
        (
            "cat <<'EOF' | sh\nnice reboot\nEOF",
            "system shutdown/reboot",
        ),
        ("bash <<'EOF'\nsu -c reboot\nEOF", "system shutdown/reboot"),
        (
            "cat <<'EOF' \\\n| sh\nnice reboot\nEOF",
            "system shutdown/reboot",
        ),
    ];
    for (command, description) in cases {
        assert_hardline(command, description);
    }
}

#[test]
fn sudo_listing_and_ordinary_prose_are_not_power_hardline() {
    let cases = [
        "sudo -n -l /usr/bin/systemctl reboot",
        "hostname; sudo -n -l /usr/bin/systemctl reboot; date",
        "sudo --non-interactive --list /sbin/init 6",
        "sudo --list /sbin/poweroff",
        "sudo -ll shutdown",
        "sudo -nl halt",
        "sudo -ln reboot",
        "sudo -l -- /sbin/telinit 0",
        "sudo -l su -c reboot",
        "sudo -ll su -c reboot",
        "sudo -nl su -c reboot",
        "sudo -ln su -c reboot",
        "echo reboot",
        "grep 'shutdown' log",
        "systemctl status",
        "init 5",
        "reboot.txt",
        "reboot-now",
        "systemctl poweroffx",
        "cat<< /etc/reboot",
        "cat</etc/reboot",
        // Single-quoted substitutions stay literal data.
        "echo '$(reboot)'",
        // Literal heredoc bodies written by cat/tee are data, not commands.
        "cat <<'EOF'\ntrue; \"reboot\"\nEOF",
        "cat <<'EOF' > notes.md\ntrue; \"reboot\"\nEOF",
        "tee docs.md <<\"EOF\"\nls; \"shutdown\" -h now\nEOF",
        "cat <<'EOF'\nnice reboot\nEOF",
        "cat <<'EOF'\nsu -c reboot\nEOF",
        "cat <<'EOF' \\\n> notes.md\nnice reboot\nEOF",
        "cat <<'EOF' \\\\\nnice reboot\nEOF",
        "su -c \"cat <<'EOF'\nnice reboot\nEOF\"",
    ];
    for command in cases {
        assert_not_hardline(command);
    }
}
