//! `setup_beat`: schema-complete onboarding card refusal.
//!
//! The pinned oracle implements this tool inline in the agent loop with the
//! session's onboarding record and a desktop card callback
//! (`agent/inline_tool_executors.py`). A bare registry dispatch has neither,
//! so this lane advertises the exact oracle schema, accepts the documented
//! arguments, and fails closed with `unsupported_host` instead of fabricating
//! an onboarding card, record transition, or user answer.

use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode,
    ToolRegistry, ToolSchema,
};
use serde_json::Value;

/// Beat ids from the oracle's `session_rules/onboarding_flow.py`.
const BEATS: &[&str] = &[
    "next",
    "name",
    "theme",
    "layout",
    "connectors",
    "plugins",
    "tour",
    "build",
    "done",
];

const SETUP_BEAT_DESCRIPTION: &str = concat!(
    "Run the first-run onboarding in this chat. Shows the card for a beat and waits for the user, then ",
    "returns their answer and what to do next. beat=next shows the next beat. Pass value to record an answer ",
    "they gave in words, skip to record that they skipped a beat. The build card needs options: your picks ",
    "from the list its reminder gives. beat=done ends onboarding after the first ",
    "build is shown and its close card is answered. Nothing here ends it early: a user who wants to stop ",
    "presses Skip setup."
);

pub(super) fn register_setup_beat_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "setup_beat",
        SETUP_BEAT_DESCRIPTION,
        setup_beat_schema(),
        &[Scope::Local],
        setup_beat_handler,
    )
}

fn setup_beat_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "beat",
            PropertySchema::plain_string_enum(BEATS),
            "Onboarding beat: next, name, theme, layout, connectors, plugins, tour, build, or done.",
        )
        .property_documented(
            "question",
            PropertySchema::plain_string(),
            "Your line above the card.",
        )
        .property_documented(
            "value",
            PropertySchema::plain_string(),
            "Record an answer given in words (a name, or an option id). No card.",
        )
        .property_documented(
            "skip",
            PropertySchema::boolean(),
            "They skipped this beat in words. No card.",
        )
        .property_documented(
            "suggest",
            PropertySchema::string_array(64, 256),
            "connectors only: slugs pinned as Suggested.",
        )
        .property_documented(
            "options",
            PropertySchema::object_array(
                vec![
                    ObjectProperty::new("id", PropertySchema::plain_string()),
                    ObjectProperty::new("label", PropertySchema::string(0, 32)),
                ],
                &["id", "label"],
            ),
            "build only: up to four picks, ids from the list.",
        )
        .require("beat")
}

fn setup_beat_handler(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let beat = arguments
        .get("beat")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !BEATS.contains(&beat) {
        return Ok(serde_json::json!({
            "error": format!("beat must be one of: {}.", BEATS.join(", ")),
        }));
    }
    Err(ToolError::new(
        ToolErrorCode::UnsupportedHost,
        "setup_beat requires the onboarding agent loop, a session onboarding record, and the desktop card callback; this runtime has none, so no card was shown and no record was changed",
    ))
}
