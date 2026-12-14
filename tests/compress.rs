//! Transcript-compression witnesses.
//!
//! These tests exercise the deterministic half of context management against the pinned
//! v1.0.3 oracle's rules: the rough token estimator (ASCII, CJK, emoji, long tokens), the
//! byte-pinned elision marker, protected spans (first user turn, last N turns, pinned rows,
//! pending tool rounds), turn-aligned and stable compression plans, and prompt assembly
//! that honours the system > memory > project > tools > history priority under a hard cap.
//!
//! Everything enters through the public API; no oracle code runs here.

use hermes_agent_rs::compress::{
    assemble, elide_to_tokens, elision_marker, estimate_tokens, pending_tool_round, plan,
    projected_tokens, protected, AssembledPrompt, Budget, CompressAction, MessageView, PromptParts,
    Role, KEEP_LAST_TURNS, TRUNCATE_MIN_KEEP_TOKENS, TRUNCATE_MIN_MESSAGE_TOKENS,
};

fn big(tokens: usize) -> String {
    "a".repeat(tokens * 4)
}

fn assert_covered(messages: &[MessageView<'_>], actions: &[CompressAction]) {
    let mut cursor = 0usize;
    for action in actions {
        match *action {
            CompressAction::Keep | CompressAction::Truncate { .. } => cursor += 1,
            CompressAction::Compress { from, to } => {
                assert_eq!(from, cursor, "compress span must start at the cursor");
                assert!(to > from, "compress span must cover at least one row");
                cursor = to;
            }
        }
    }
    assert_eq!(cursor, messages.len(), "plan must cover every message");
}

fn assert_tool_pairs_not_split(messages: &[MessageView<'_>], actions: &[CompressAction]) {
    for action in actions {
        if let CompressAction::Compress { from, to } = *action {
            for (i, msg) in messages.iter().enumerate() {
                if msg.role != Role::Assistant || msg.tool_call_ids.is_empty() {
                    continue;
                }
                let inside = from <= i && i < to;
                if !inside {
                    continue;
                }
                for call in msg.tool_call_ids {
                    let result = messages
                        .iter()
                        .position(|m| m.role == Role::Tool && m.tool_call_id == Some(*call));
                    if let Some(result) = result {
                        assert!(
                            from <= result && result < to,
                            "compress span {from}..{to} splits call {call} from its result at {result}"
                        );
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Estimation
// ---------------------------------------------------------------------------

#[test]
fn estimator_matches_oracle_table() {
    // (text, expected tokens) — derived from
    // agent/model_metadata.py::estimate_tokens_rough.
    let cases: &[(&str, usize)] = &[
        ("", 0),
        ("a", 1),
        ("abcd", 1),
        ("abcde", 2),
        ("hello world!", 3), // 12 bytes -> ceil(12/4)
        ("日本語", 3),       // three dense CJK codepoints
        ("日本語abc", 4),    // 3 dense + ceil(3/4)=1
        ("😀", 1),           // 4 UTF-8 bytes -> ceil(4/4)
        ("😀😀😀", 3),       // 12 bytes -> 3
        ("Привет", 3),       // Cyrillic: 12 bytes -> 3 (chars/4 would say 1)
        ("café", 2),         // 5 bytes -> ceil(5/4)
        ("中a", 2),          // 1 dense + ceil(1/4)
        ("한국어", 3),       // Hangul syllables are dense
        ("ＡＢ", 2),         // fullwidth forms are dense
    ];
    for (text, expected) in cases {
        assert_eq!(
            estimate_tokens(text),
            *expected,
            "estimate_tokens({text:?})"
        );
    }
}

#[test]
fn estimator_charges_long_single_tokens_by_bytes_not_whitespace() {
    assert_eq!(estimate_tokens(&"a".repeat(10_000)), 2_500);
    assert_eq!(estimate_tokens(&"😀".repeat(2_500)), 2_500);
    assert_eq!(estimate_tokens(&"日".repeat(2_500)), 2_500);
    // The ceiling keeps a one-byte tail from estimating zero.
    assert_eq!(estimate_tokens("x"), 1);
}

// ---------------------------------------------------------------------------
// Elision marker
// ---------------------------------------------------------------------------

#[test]
fn elision_marker_wording_matches_the_oracle_byte_for_byte() {
    assert_eq!(
        elision_marker(5, 10),
        "⟪HERMES-CONTEXT-COMPRESSION: 5 of 10 chars omitted here by Hermes's context compressor.⟫"
    );
    let grouped = elision_marker(12_345, 999_999);
    assert!(grouped.contains("12,345 of 999,999 chars omitted"));
    assert!(grouped.starts_with("⟪HERMES-CONTEXT-COMPRESSION: "));
    assert!(grouped.ends_with("context compressor.⟫"));
}

#[test]
fn elide_to_tokens_never_exceeds_its_cap_and_keeps_accurate_counts() {
    let text = "x".repeat(4_000);
    assert_eq!(estimate_tokens(&text), 1_000);
    for limit in [1usize, 2, 5, 10, 37, 100, 999] {
        let out = elide_to_tokens(&text, limit);
        assert!(
            estimate_tokens(&out) <= limit,
            "limit {limit} produced {} tokens",
            estimate_tokens(&out)
        );
        if limit >= 30 {
            assert!(out.contains("chars omitted here by Hermes's context compressor."));
        }
    }
    assert_eq!(elide_to_tokens("short", 10), "short");
    assert_eq!(elide_to_tokens("anything", 0), "");
}

// ---------------------------------------------------------------------------
// Protected spans
// ---------------------------------------------------------------------------

#[test]
fn first_user_turn_is_protected() {
    let m = [
        MessageView::system("sys"),
        MessageView::user("first ask"),
        MessageView::assistant("answer"),
        MessageView::user("second ask"),
        MessageView::assistant("answer"),
        MessageView::user("third ask"),
        MessageView::assistant("answer"),
    ];
    let flags = protected(&m);
    // The preamble system row is its own turn; the first *user* turn is rows 1..3.
    assert!(
        flags[1] && flags[2],
        "first user message and its assistant reply are protected"
    );
}

#[test]
fn last_n_turns_are_protected() {
    let m = [
        MessageView::user("turn 0"),
        MessageView::assistant("a0"),
        MessageView::user("turn 1"),
        MessageView::assistant("a1"),
        MessageView::user("turn 2"),
        MessageView::assistant("a2"),
        MessageView::user("turn 3"),
        MessageView::assistant("a3"),
    ];
    let flags = protected(&m);
    let first_tail = m.len() - KEEP_LAST_TURNS * 2;
    for (i, flag) in flags.iter().enumerate() {
        if i >= first_tail {
            assert!(*flag, "row {i} belongs to the protected tail");
        } else if i > 1 {
            assert!(!*flag, "row {i} is old history and compressible");
        }
    }
}

#[test]
fn pinned_message_protects_its_whole_turn() {
    let m = [
        MessageView::user("first"),
        MessageView::assistant("a0"),
        MessageView::user("keep this"),
        MessageView::assistant("important answer").pinned(),
        MessageView::user("third"),
        MessageView::assistant("a2"),
        MessageView::user("fourth"),
        MessageView::assistant("a3"),
        MessageView::user("fifth"),
        MessageView::assistant("a4"),
    ];
    let flags = protected(&m);
    assert!(
        flags[2] && flags[3],
        "pinned reply and its user turn protected"
    );
    assert!(!flags[4], "the next turn stays compressible");
}

#[test]
fn pending_tool_round_is_recognised_and_protected() {
    let calls: [&str; 2] = ["call-1", "call-2"];
    let open = [
        MessageView::user("first"),
        MessageView::assistant("a0"),
        MessageView::user("run the tools"),
        MessageView::assistant_calls(&calls, ""),
        MessageView::tool_result("call-1", "result one"),
        MessageView::tool_result("call-2", "result two"),
    ];
    assert_eq!(pending_tool_round(&open), Some(3));
    for (i, flag) in protected(&open).iter().enumerate() {
        if i >= 3 {
            assert!(*flag, "pending round row {i} protected");
        }
    }

    let mut closed = open.to_vec();
    closed.push(MessageView::assistant("all done"));
    assert_eq!(pending_tool_round(&closed), None);
}

// ---------------------------------------------------------------------------
// Plans
// ---------------------------------------------------------------------------

#[test]
fn under_budget_plan_keeps_every_row() {
    let m = [
        MessageView::user("hi"),
        MessageView::assistant("hello"),
        MessageView::user("again"),
        MessageView::assistant("yes"),
    ];
    let budget = Budget::new(10_000, 1_000);
    let actions = plan(&m, &budget);
    assert_eq!(actions, vec![CompressAction::Keep; m.len()]);
    assert_covered(&m, &actions);
}

#[test]
fn over_budget_plan_compresses_whole_old_turns_and_keeps_the_tail() {
    let body1 = big(2_000);
    let body2 = big(2_000);
    let m = [
        MessageView::user("first ask"),
        MessageView::assistant("first answer"),
        MessageView::user(&body1),
        MessageView::assistant(&body2),
        MessageView::user(&body1),
        MessageView::assistant(&body2),
        MessageView::user("recent one"),
        MessageView::assistant("ok"),
        MessageView::user("recent two"),
        MessageView::assistant("ok"),
    ];
    let budget = Budget::new(3_000, 0);
    let actions = plan(&m, &budget);
    assert_covered(&m, &actions);

    assert!(matches!(actions[0], CompressAction::Keep));
    assert_eq!(actions[2], CompressAction::Compress { from: 2, to: 6 });
    assert!(actions[3..]
        .iter()
        .all(|a| matches!(a, CompressAction::Keep)));

    assert!(projected_tokens(&m, &actions) <= budget.usable());
    assert!(budget.usable() < estimate_tokens(&body1) * 2);
}

#[test]
fn compression_never_splits_a_tool_call_from_its_result() {
    let calls: [&str; 1] = ["call-1"];
    let user = big(1_000);
    let tool = big(2_500);
    let reply = big(3_000);
    let second = big(2_000);
    let m = [
        MessageView::user("first ask"),
        MessageView::assistant("first answer"),
        MessageView::user(&user),
        MessageView::assistant_calls(&calls, ""),
        MessageView::tool_result("call-1", &tool),
        MessageView::assistant(&reply),
        MessageView::user(&second),
        MessageView::assistant(&second),
        MessageView::user("recent one"),
        MessageView::assistant("ok"),
        MessageView::user("recent two"),
        MessageView::assistant("ok"),
    ];
    let budget = Budget::new(3_000, 0);
    let actions = plan(&m, &budget);
    assert_covered(&m, &actions);
    assert_tool_pairs_not_split(&m, &actions);
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, CompressAction::Compress { .. })),
        "the old tool-bearing turn is summarised"
    );
}

#[test]
fn oversized_tool_output_is_truncated_instead_of_summarised() {
    let calls: [&str; 1] = ["call-1"];
    let tool = big(3_000);
    let m = [
        MessageView::user("first ask"),
        MessageView::assistant("first answer"),
        MessageView::user("read it"),
        MessageView::assistant_calls(&calls, ""),
        MessageView::tool_result("call-1", &tool),
        MessageView::assistant("done"),
        MessageView::user("middle"),
        MessageView::assistant("ok"),
        MessageView::user("recent one"),
        MessageView::assistant("ok"),
        MessageView::user("recent two"),
        MessageView::assistant("ok"),
    ];
    let budget = Budget::new(200, 0);
    let actions = plan(&m, &budget);
    assert_covered(&m, &actions);

    let truncations: Vec<usize> = actions
        .iter()
        .filter_map(|a| match a {
            CompressAction::Truncate { keep_tail } => Some(*keep_tail),
            _ => None,
        })
        .collect();
    assert_eq!(
        truncations.len(),
        1,
        "exactly the oversized tool row is trimmed"
    );
    let keep_tail = truncations[0];
    assert!(keep_tail >= TRUNCATE_MIN_KEEP_TOKENS);
    assert!(keep_tail < estimate_tokens(&tool));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, CompressAction::Compress { .. })),
        "a truncation spares the surrounding turn"
    );
    // The tool result itself sits at index 4; the truncation must be there.
    let tool_position = actions
        .iter()
        .position(|a| matches!(a, CompressAction::Truncate { .. }))
        .expect("one truncation");
    assert_eq!(tool_position, 4);
    assert!(estimate_tokens(&tool) >= TRUNCATE_MIN_MESSAGE_TOKENS);
}

#[test]
fn plan_is_stable_for_the_same_input() {
    let body = big(2_500);
    let m = [
        MessageView::user("first"),
        MessageView::assistant("a"),
        MessageView::user(&body),
        MessageView::assistant(&body),
        MessageView::user(&body),
        MessageView::assistant(&body),
        MessageView::user("tail"),
        MessageView::assistant("ok"),
        MessageView::user("tail two"),
        MessageView::assistant("ok"),
    ];
    let budget = Budget::new(2_000, 100);
    let first = plan(&m, &budget);
    let second = plan(&m, &budget);
    assert_eq!(first, second);
}

#[test]
fn fully_protected_history_yields_no_compression() {
    let m = [
        MessageView::user("first"),
        MessageView::assistant("a0"),
        MessageView::user("second"),
        MessageView::assistant("a1"),
        MessageView::user("third"),
        MessageView::assistant("a2"),
    ];
    // Only three turns: the first and the last two are all protected.
    let actions = plan(&m, &Budget::new(1, 0));
    assert_eq!(actions, vec![CompressAction::Keep; m.len()]);
}

// ---------------------------------------------------------------------------
// Prompt assembly
// ---------------------------------------------------------------------------

fn sample_history<'a>(text: &'a str) -> [MessageView<'a>; 4] {
    [
        MessageView::user(text),
        MessageView::assistant("reply"),
        MessageView::user("continue"),
        MessageView::assistant("done"),
    ]
}

#[test]
fn assemble_orders_system_memory_project_tools_then_history() {
    let history = sample_history("HISTORY-BODY");
    let parts = PromptParts {
        system: "SYSTEM-BODY",
        memory: "MEMORY-BODY",
        project: "PROJECT-BODY",
        tools: "TOOLS-BODY",
        history: &history,
    };
    let out = assemble(&parts, &Budget::new(10_000, 0));
    let pos = |needle: &str| out.text.find(needle).expect("section present");
    assert!(pos("SYSTEM-BODY") < pos("MEMORY-BODY"));
    assert!(pos("MEMORY-BODY") < pos("PROJECT-BODY"));
    assert!(pos("PROJECT-BODY") < pos("TOOLS-BODY"));
    assert!(pos("TOOLS-BODY") < pos("HISTORY-BODY"));
    assert!(!out.truncated);
    assert_eq!(out.used_tokens, estimate_tokens(&out.text));
    assert!(out.fits_reserve());
}

#[test]
fn assembly_spends_on_history_last_and_keeps_the_newest_turns() {
    let mut owned: Vec<String> = Vec::new();
    for i in 0..20 {
        owned.push(format!("old message {i} {}", "z".repeat(360)));
    }
    let mut history: Vec<MessageView<'_>> = Vec::new();
    for (i, text) in owned.iter().enumerate() {
        history.push(MessageView::user(text));
        history.push(MessageView::assistant(if i + 1 == owned.len() {
            "NEWEST-REPLY"
        } else {
            "ack"
        }));
    }
    let parts = PromptParts {
        system: "SYSTEM-INTACT",
        memory: "MEMORY-INTACT",
        project: "",
        tools: "TOOLS-INTACT",
        history: &history,
    };
    let out = assemble(&parts, &Budget::new(220, 0));
    assert!(out.text.contains("SYSTEM-INTACT"));
    assert!(out.text.contains("MEMORY-INTACT"));
    assert!(out.text.contains("TOOLS-INTACT"));
    assert!(out.text.contains("NEWEST-REPLY"), "newest turn survives");
    assert!(
        !out.text.contains("old message 0 "),
        "oldest history is dropped first"
    );
    assert!(out.truncated);
    assert!(out.used_tokens <= 220);
    assert!(out.text.contains("⟪HERMES-CONTEXT-COMPRESSION: "));
    assert!(out
        .text
        .contains("chars omitted here by Hermes's context compressor.⟫"));
}

#[test]
fn assembly_hard_caps_every_budget() {
    let system = big(3_000);
    let memory = big(3_000);
    let project = big(3_000);
    let tools = big(3_000);
    let mut owned: Vec<String> = Vec::new();
    for i in 0..40 {
        owned.push(format!("{i}-{}", big(200)));
    }
    let history: Vec<MessageView<'_>> = owned.iter().map(|text| MessageView::user(text)).collect();
    let parts = PromptParts {
        system: &system,
        memory: &memory,
        project: &project,
        tools: &tools,
        history: &history,
    };
    for usable in [0usize, 1, 2, 5, 17, 100, 999, 4_000] {
        let out: AssembledPrompt = assemble(&parts, &Budget::new(usable + 17, 17));
        assert!(
            out.used_tokens <= out.limit,
            "usable {usable}: {} > {}",
            out.used_tokens,
            out.limit
        );
        assert!(out.fits_reserve(), "usable {usable} overspent its reserve");
        assert_eq!(out.used_tokens, estimate_tokens(&out.text));
    }
}

#[test]
fn assembly_is_stable_and_marks_elided_sections() {
    let body = big(4_000);
    let history = sample_history(&body);
    let parts = PromptParts {
        system: &big(500),
        memory: "memory",
        project: "",
        tools: &big(500),
        history: &history,
    };
    let budget = Budget::new(600, 0);
    let a = assemble(&parts, &budget);
    let b = assemble(&parts, &budget);
    assert_eq!(a, b);
    assert!(a.truncated);
    assert!(a.used_tokens <= 600);
    assert!(a
        .sections
        .iter()
        .any(|s| s.kind == hermes_agent_rs::compress::SectionKind::History && s.truncated));
}
