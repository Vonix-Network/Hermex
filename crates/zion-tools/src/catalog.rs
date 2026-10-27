//! Tool classification for the console.
//!
//! The registry knows which tools exist and what their JSON schema is. It does
//! not know, and must not guess, whether a tool mutates state. That is a policy
//! judgement, so it lives here as an explicit table keyed by tool name.
//!
//! Fail-closed rule: a tool with no entry in this table is reported as
//! `mutating = true`, `requires_approval = true`, and `category = "unknown"`.
//! Registering a new tool therefore makes the console cautious by default instead
//! of quietly advertising it as safe.

use serde_json::Value;
use zion_core::tool_contract::ToolDefinition;

/// How a tool affects the world.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// Reads only. Safe to expose without approval.
    ReadOnly,
    /// Writes to the workspace. Requires approval and a write-enabled context.
    Mutating,
    /// Runs a subprocess. Requires approval; can do anything the shell can.
    Destructive,
    /// Not classified. Treated as the most dangerous class.
    Unknown,
}

impl Effect {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::Mutating => "mutating",
            Self::Destructive => "destructive",
            Self::Unknown => "unknown",
        }
    }
}

/// One tool, described for the console.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolInfo {
    pub name: String,
    pub description: String,
    pub category: &'static str,
    pub effect: Effect,
    /// Whether the tool can change state the operator cares about.
    pub mutating: bool,
    /// Whether the server's policy requires an approval before this tool may run.
    pub requires_approval: bool,
    /// Whether the running server will actually allow it right now.
    pub enabled: bool,
    /// Why it is disabled, when it is.
    pub disabled_reason: Option<&'static str>,
    /// Parameter names the schema requires, in schema order.
    pub required_parameters: Vec<String>,
    /// Every declared parameter name.
    pub parameters: Vec<String>,
    /// The raw JSON schema, so the console can render it without re-deriving.
    pub schema: Value,
}

struct Class {
    category: &'static str,
    effect: Effect,
}

fn classify(name: &str) -> Class {
    match name {
        "read_file" => Class {
            category: "filesystem",
            effect: Effect::ReadOnly,
        },
        "list_dir" => Class {
            category: "filesystem",
            effect: Effect::ReadOnly,
        },
        "write_file" => Class {
            category: "filesystem",
            effect: Effect::Mutating,
        },
        "exec" => Class {
            category: "process",
            effect: Effect::Destructive,
        },
        _ => Class {
            category: "unknown",
            effect: Effect::Unknown,
        },
    }
}

/// Describe every registered tool.
///
/// `write_allowed` is the context flag the loop actually runs with. A mutating
/// tool under a read-only context is reported as present but disabled, with the
/// reason — the console must not offer a control that the loop will refuse.
pub fn describe(definitions: &[ToolDefinition], write_allowed: bool) -> Vec<ToolInfo> {
    definitions
        .iter()
        .map(|definition| {
            let class = classify(&definition.name);
            let mutating = !matches!(class.effect, Effect::ReadOnly);
            let (enabled, disabled_reason) = match class.effect {
                Effect::ReadOnly => (true, None),
                Effect::Mutating | Effect::Destructive | Effect::Unknown => {
                    if write_allowed {
                        (true, None)
                    } else {
                        (
                            false,
                            Some("the server runs with writes disabled for this context"),
                        )
                    }
                }
            };
            let (required_parameters, parameters) = parameter_names(&definition.parameters);
            ToolInfo {
                name: definition.name.clone(),
                description: definition.description.clone(),
                category: class.category,
                effect: class.effect,
                mutating,
                requires_approval: mutating,
                enabled,
                disabled_reason,
                required_parameters,
                parameters,
                schema: definition.parameters.clone(),
            }
        })
        .collect()
}

fn parameter_names(schema: &Value) -> (Vec<String>, Vec<String>) {
    let mut required = Vec::new();
    let mut all = Vec::new();
    if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
        all.extend(properties.keys().cloned());
    }
    if let Some(list) = schema.get("required").and_then(Value::as_array) {
        for item in list {
            if let Some(name) = item.as_str() {
                required.push(name.to_string());
            }
        }
    }
    (required, all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::ExecShell;
    use crate::standard_registry;

    fn infos(write_allowed: bool) -> Vec<ToolInfo> {
        let registry = standard_registry(ExecShell::cmd());
        describe(&registry.definitions(), write_allowed)
    }

    #[test]
    fn the_four_built_ins_are_classified() {
        let infos = infos(true);
        assert_eq!(infos.len(), 4);
        let read = infos.iter().find(|i| i.name == "read_file").unwrap();
        assert_eq!(read.effect, Effect::ReadOnly);
        assert!(!read.mutating);
        assert!(!read.requires_approval);
        assert!(read.enabled);
        assert_eq!(read.required_parameters, vec!["path".to_string()]);
        assert!(read.parameters.contains(&"offset".to_string()));

        let write = infos.iter().find(|i| i.name == "write_file").unwrap();
        assert_eq!(write.effect, Effect::Mutating);
        assert!(write.requires_approval);
        assert!(write.enabled);

        let exec = infos.iter().find(|i| i.name == "exec").unwrap();
        assert_eq!(exec.effect, Effect::Destructive);
        assert!(exec.requires_approval);
    }

    #[test]
    fn a_read_only_context_disables_mutating_tools_and_says_why() {
        let infos = infos(false);
        let read = infos.iter().find(|i| i.name == "read_file").unwrap();
        assert!(read.enabled, "reads stay available");
        for name in ["write_file", "exec"] {
            let tool = infos.iter().find(|i| i.name == name).unwrap();
            assert!(!tool.enabled, "{name} must be disabled");
            assert!(tool.disabled_reason.is_some());
        }
    }

    #[test]
    fn an_unclassified_tool_fails_closed() {
        let definition = ToolDefinition::new(
            "mystery",
            "does something",
            serde_json::json!({"type": "object", "properties": {"x": {"type": "string"}}}),
        )
        .unwrap();
        let infos = describe(&[definition], true);
        assert_eq!(infos[0].effect, Effect::Unknown);
        assert_eq!(infos[0].category, "unknown");
        assert!(infos[0].mutating);
        assert!(infos[0].requires_approval);
    }
}
