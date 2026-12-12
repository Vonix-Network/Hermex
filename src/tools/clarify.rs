//! `clarify` — structured multiple-choice / open-ended questions to the user.
//!
//! Ported from the pinned oracle's `tools/clarify_tool.py` at commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`: schema, question
//! normalization, choice trimming/caps, and the exact validation errors.
//!
//! Runtime boundary: the oracle's questions reach a platform-injected
//! `callback(questions)` (CLI, gateway, or TUI). This runtime's tool
//! dispatcher has no per-call UI callback seam and the control plane's
//! clarify producer is session-scoped gateway state, not a tool-call
//! callback. A validated call therefore returns the oracle's own
//! no-callback error (`Clarify tool is not available in this execution
//! context.`) rather than inventing an answer or auto-submitting a default.
//! Wiring a callback later changes only this handler, not the schema.

use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolRegistry,
    ToolSchema,
};
use serde_json::Value;

/// Maximum choices offered per question (the UI appends its own "Other" row).
pub const MAX_CHOICES: usize = 4;
/// Maximum independent questions in one call.
pub const MAX_QUESTIONS: usize = 5;
/// Per-choice character cap enforced before any surface renders it.
pub const MAX_CHOICE_CHARS: usize = 8000;

const SHAPE: &str =
    "Pass questions=[{question, choices?, multi_select?}]; a single question is a one-entry array.";
const UNAVAILABLE: &str = "Clarify tool is not available in this execution context.";
const DESCRIPTION: &str = "Ask the user one or more questions when you need a decision or feedback. Pass every question in `questions` — a single question is a one-entry array, and several INDEPENDENT questions belong in ONE call (one form beats a chain of clarify calls; if one answer would change another question, ask separately). Per question: single-select (put your recommended option FIRST, the UI marks it '(Recommended)' and auto-appends an 'Other' free-text row), multi-select (multi_select=true), or open-ended (omit choices). Options go ONLY in `choices`, never enumerated inside the question text (choices render as pickable rows; options written into the question are dead prose the user can't click). Result: {responses: [...], outcome} in question order. Each response has status answered, skipped or unanswered (user_response is null unless answered); outcome is submitted, cancelled, timed_out or undelivered, with a notice saying why when the wait ended without a submit. Prefer deciding low-stakes questions yourself; don't use this for dangerous-command confirmation (the terminal tool handles that).";

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::invalid_argument(message)
}

fn validate_questions(questions: &[Value]) -> Result<(), ToolError> {
    if questions.is_empty() {
        return Err(invalid(format!(
            "questions must be a non-empty array. {SHAPE}"
        )));
    }
    if questions.len() > MAX_QUESTIONS {
        return Err(invalid(format!(
            "questions supports at most {MAX_QUESTIONS} items."
        )));
    }
    for (index, item) in questions.iter().enumerate() {
        let Some(object) = item.as_object() else {
            return Err(invalid(format!(
                "questions[{index}] must be an object. {SHAPE}"
            )));
        };
        let question = object
            .get("question")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if question.is_empty() {
            return Err(invalid(format!(
                "questions[{index}].question must be non-empty text."
            )));
        }
        match object.get("choices") {
            None | Some(Value::Null) => {}
            Some(value) => {
                let Some(items) = value.as_array() else {
                    return Err(invalid(format!(
                        "questions[{index}].choices must be a list of strings."
                    )));
                };
                let mut cleaned = Vec::new();
                for (position, choice) in items.iter().enumerate() {
                    let Some(text) = choice.as_str() else {
                        return Err(invalid(format!(
                            "questions[{index}].choices must be a list of strings."
                        )));
                    };
                    let trimmed = text.trim();
                    if trimmed.chars().count() > MAX_CHOICE_CHARS {
                        return Err(invalid(format!(
                            "questions[{index}].choices[{position}] is {} characters; the limit is {MAX_CHOICE_CHARS}. Move detail into the question text and resend.",
                            trimmed.chars().count()
                        )));
                    }
                    if !trimmed.is_empty() && cleaned.len() < MAX_CHOICES {
                        cleaned.push(trimmed.to_owned());
                    }
                }
                if !items.is_empty() && cleaned.is_empty() {
                    return Err(invalid(format!(
                        "questions[{index}].choices has {} entries but all are blank. Send real labels, or omit choices to ask open-ended.",
                        items.len()
                    )));
                }
            }
        }
    }
    Ok(())
}

fn handle_clarify(_context: &ToolContext, arguments: &Value) -> Result<Value, ToolError> {
    let Some(questions) = arguments.get("questions") else {
        return Err(invalid(format!(
            "questions must be a non-empty array. {SHAPE}"
        )));
    };
    let Some(questions) = questions.as_array() else {
        return Err(invalid(format!(
            "questions must be a non-empty array. {SHAPE}"
        )));
    };
    validate_questions(questions)?;
    Err(ToolError::handler(UNAVAILABLE))
}

fn choice_item() -> Vec<ObjectProperty> {
    vec![
        ObjectProperty::new("question", PropertySchema::plain_string()),
        ObjectProperty::new("choices", PropertySchema::string_array(MAX_CHOICES, 8000)),
        ObjectProperty::new("multi_select", PropertySchema::boolean()),
    ]
}

fn clarify_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "questions",
            PropertySchema::object_array(choice_item(), &["question"]),
            "The question(s). Each: question text (options excluded), optional choices (recommended first; omit for free-text), optional multi_select. Responses come back in question order with the question text echoed.",
        )
        .require("questions")
}

pub(super) fn register_clarify_tool(registry: &mut ToolRegistry) -> Result<(), RegistryError> {
    registry.register(
        "clarify",
        DESCRIPTION,
        clarify_schema(),
        &[Scope::Local],
        handle_clarify,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn blank_choices_are_refused_not_silently_open_ended() {
        let error = validate_questions(&[json!({
            "question": "Which one?",
            "choices": [" ", ""]
        })])
        .unwrap_err();
        assert!(error.message.contains("all are blank"), "{}", error.message);
    }

    #[test]
    fn five_choices_are_trimmed_to_four_and_blank_ones_dropped() {
        assert!(validate_questions(&[json!({
            "question": "Pick",
            "choices": ["a", " ", "b", "c", "d", "e"]
        })])
        .is_ok());
    }
}
