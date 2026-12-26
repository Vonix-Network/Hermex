//! Incremental typed config section schemas (#151791 Step 7).
//!
//! Each registered [`SectionSchema`] is the single declarative owner for one
//! section of `config.yaml`. Invalid values never crash readers: each field
//! resolves to its declared fallback and records a [`SchemaProblem`] surfaced
//! by [`validate_registered_sections`].

use crate::config::{ConfigIssue, IssueSeverity};
use serde_yaml::{Mapping, Number, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;

const BOOL_WORDS: &[(&str, bool)] = &[
    ("true", true),
    ("yes", true),
    ("on", true),
    ("false", false),
    ("no", false),
    ("off", false),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Str,
    Int,
    Float,
    Bool,
    List,
    Map,
}

impl FieldKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Str => "str",
            Self::Int => "int",
            Self::Float => "float",
            Self::Bool => "bool",
            Self::List => "list",
            Self::Map => "map",
        }
    }
}

/// Fallback for an invalid field value: the declared default, or a fixed value.
#[derive(Debug, Clone, PartialEq)]
pub enum InvalidValue {
    UseDefault,
    Value(Value),
}

impl Default for InvalidValue {
    fn default() -> Self {
        Self::UseDefault
    }
}

/// Declarative specification for one key inside a [`SectionSchema`].
#[derive(Debug, Clone)]
pub struct FieldSpec {
    pub name: &'static str,
    pub default: Value,
    pub kind: FieldKind,
    pub nullable: bool,
    pub false_as_none: bool,
    pub strict_type: bool,
    pub invalid_value: InvalidValue,
    pub choices: Option<&'static [&'static str]>,
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    pub hint: &'static str,
}

impl FieldSpec {
    fn new(name: &'static str, default: Value, kind: FieldKind) -> Self {
        Self {
            name,
            default,
            kind,
            nullable: false,
            false_as_none: false,
            strict_type: false,
            invalid_value: InvalidValue::UseDefault,
            choices: None,
            min_value: None,
            max_value: None,
            hint: "",
        }
    }

    pub fn nullable(mut self, value: bool) -> Self {
        self.nullable = value;
        self
    }

    pub fn false_as_none(mut self, value: bool) -> Self {
        self.false_as_none = value;
        self
    }

    pub fn strict_type(mut self, value: bool) -> Self {
        self.strict_type = value;
        self
    }

    pub fn invalid_value(mut self, value: InvalidValue) -> Self {
        self.invalid_value = value;
        self
    }

    pub fn choices(mut self, choices: &'static [&'static str]) -> Self {
        self.choices = Some(choices);
        self
    }

    pub fn min_value(mut self, value: f64) -> Self {
        self.min_value = Some(value);
        self
    }

    pub fn max_value(mut self, value: f64) -> Self {
        self.max_value = Some(value);
        self
    }

    pub fn hint(mut self, hint: &'static str) -> Self {
        self.hint = hint;
        self
    }
}

/// A validation problem recorded while parsing a config section (non-crashing).
#[derive(Debug, Clone, PartialEq)]
pub struct SchemaProblem {
    pub path: String,
    pub expected: String,
    pub found: Value,
    pub message: String,
    pub hint: String,
    pub severity: String,
}

impl SchemaProblem {
    pub fn to_config_issue(&self) -> ConfigIssue {
        ConfigIssue {
            code: "config.schema".to_owned(),
            path: self.path.clone(),
            message: self.message.clone(),
            severity: if self.severity == "error" {
                IssueSeverity::Error
            } else {
                IssueSeverity::Warning
            },
        }
    }
}

/// Parsed view of one section: known fields resolved, unknown keys preserved.
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedSection {
    pub values: BTreeMap<String, Value>,
    pub unknown: BTreeMap<String, Value>,
    pub problems: Vec<SchemaProblem>,
}

impl ParsedSection {
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.get(name)
    }
}

/// Declarative base schema for one typed config section.
#[derive(Debug, Clone)]
pub struct SectionSchema {
    pub section_path: &'static [&'static str],
    pub fields: Vec<FieldSpec>,
}

impl SectionSchema {
    pub fn new(section_path: &'static [&'static str], fields: Vec<FieldSpec>) -> Self {
        Self {
            section_path,
            fields,
        }
    }

    /// Return a fresh defaults mapping for this section.
    pub fn defaults(&self) -> Value {
        let mut out = Mapping::new();
        for spec in &self.fields {
            out.insert(Value::String(spec.name.to_owned()), spec.default.clone());
        }
        Value::Mapping(out)
    }

    /// Parse a section value (or `None` for an absent section) into a view.
    pub fn parse(&self, mapping: Option<&Value>) -> ParsedSection {
        let mut problems = Vec::new();
        let empty = Mapping::new();
        let source = match mapping {
            None | Some(Value::Null) => &empty,
            Some(Value::Mapping(map)) => map,
            Some(other) => {
                let dotted = self.section_path.join(".");
                problems.push(SchemaProblem {
                    path: dotted.clone(),
                    expected: "mapping".to_owned(),
                    found: other.clone(),
                    message: format!(
                        "{dotted} should be a YAML mapping, got {}; using defaults",
                        python_type_name(other)
                    ),
                    hint: format!("Replace {dotted} in config.yaml with a YAML mapping"),
                    severity: "warning".to_owned(),
                });
                &empty
            }
        };

        let mut values = BTreeMap::new();
        let mut known = std::collections::HashSet::new();
        for spec in &self.fields {
            known.insert(spec.name);
            let raw = source.get(Value::String(spec.name.to_owned()));
            let parsed = parse_field_value(self.section_path, spec, raw, &mut problems);
            values.insert(spec.name.to_owned(), parsed);
        }
        let mut unknown = BTreeMap::new();
        for (name, value) in source {
            let Some(name) = name.as_str() else {
                continue;
            };
            if !known.contains(name) {
                unknown.insert(name.to_owned(), value.clone());
            }
        }
        ParsedSection {
            values,
            unknown,
            problems,
        }
    }

    /// Extract this section from a full config tree and parse it.
    pub fn from_config(&self, config: Option<&Value>) -> ParsedSection {
        let Some(config) = config else {
            return self.parse(None);
        };
        if !config.is_mapping() {
            return self.parse(None);
        }
        let mut node = config;
        for segment in self.section_path {
            let Some(map) = node.as_mapping() else {
                return self.parse(None);
            };
            let Some(next) = map.get(Value::String((*segment).to_owned())) else {
                return self.parse(None);
            };
            node = next;
        }
        self.parse(Some(node))
    }
}

fn python_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) => {
            if number.is_f64() {
                "float"
            } else {
                "int"
            }
        }
        Value::String(_) => "str",
        Value::Sequence(_) => "list",
        Value::Mapping(_) => "dict",
        Value::Tagged(tagged) => python_type_name(&tagged.value),
    }
}

pub(crate) fn py_repr(value: &Value) -> String {
    match value {
        Value::Null => "None".to_owned(),
        Value::Bool(flag) => {
            if *flag {
                "True".into()
            } else {
                "False".into()
            }
        }
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else if let Some(uint) = number.as_u64() {
                uint.to_string()
            } else if let Some(float) = number.as_f64() {
                python_float_str(float)
            } else {
                String::new()
            }
        }
        Value::String(text) => format!("'{text}'"),
        Value::Sequence(items) => {
            let parts: Vec<String> = items.iter().map(py_repr).collect();
            format!("[{}]", parts.join(", "))
        }
        Value::Mapping(map) => {
            let parts: Vec<String> = map
                .iter()
                .map(|(name, value)| format!("{}: {}", py_repr(name), py_repr(value)))
                .collect();
            format!("{{{}}}", parts.join(", "))
        }
        Value::Tagged(tagged) => py_repr(&tagged.value),
    }
}

fn python_float_str(float: f64) -> String {
    let mut text = float.to_string();
    if !text.contains('.') && !text.contains('e') && !text.contains('E') {
        text.push_str(".0");
    }
    text
}

fn number_display(value: f64) -> String {
    if value.fract() == 0.0 && value.is_finite() {
        format!("{}", value as i64)
    } else {
        python_float_str(value)
    }
}

fn is_ascii_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

fn trim_ascii(text: &str) -> &str {
    text.trim_matches(is_ascii_space)
}

fn parse_int(raw: &Value, strict_type: bool) -> Option<Value> {
    match raw {
        Value::Bool(_) => None,
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                Some(Value::Number(Number::from(int)))
            } else if let Some(uint) = number.as_u64() {
                Some(Value::Number(Number::from(uint)))
            } else if !strict_type {
                let float = number.as_f64()?;
                if float.is_finite()
                    && float.fract() == 0.0
                    && float.abs() <= 9_007_199_254_740_992.0
                {
                    let int = float as i64;
                    Some(Value::Number(Number::from(int)))
                } else {
                    None
                }
            } else {
                None
            }
        }
        Value::String(text) if !strict_type => {
            let cleaned = trim_ascii(text);
            if cleaned.is_empty() {
                return None;
            }
            let (sign, digits) = match cleaned.as_bytes()[0] {
                b'+' => ("+", &cleaned[1..]),
                b'-' => ("-", &cleaned[1..]),
                _ => ("", cleaned),
            };
            if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let signed = format!("{sign}{digits}");
            if let Ok(int) = signed.parse::<i64>() {
                Some(Value::Number(Number::from(int)))
            } else if sign != "-" {
                signed
                    .parse::<u64>()
                    .ok()
                    .map(|uint| Value::Number(Number::from(uint)))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_float(raw: &Value) -> Option<Value> {
    let float = match raw {
        Value::Bool(_) => return None,
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int as f64
            } else if let Some(uint) = number.as_u64() {
                uint as f64
            } else {
                number.as_f64()?
            }
        }
        Value::String(text) => trim_ascii(text).parse::<f64>().ok()?,
        _ => return None,
    };
    if !float.is_finite() {
        return None;
    }
    Some(Value::Number(Number::from(float)))
}

fn parse_bool(raw: &Value) -> Option<Value> {
    match raw {
        Value::Bool(flag) => Some(Value::Bool(*flag)),
        Value::String(text) => {
            let word = trim_ascii(text).to_lowercase();
            BOOL_WORDS
                .iter()
                .find(|(candidate, _)| *candidate == word)
                .map(|(_, value)| Value::Bool(*value))
        }
        Value::Number(number) => {
            if number.is_f64() {
                return None;
            }
            if number.as_i64() == Some(0) || number.as_u64() == Some(0) {
                Some(Value::Bool(false))
            } else if number.as_i64() == Some(1) || number.as_u64() == Some(1) {
                Some(Value::Bool(true))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn parse_kind(kind: FieldKind, raw: &Value, strict_type: bool) -> Option<Value> {
    match kind {
        FieldKind::Str => match raw {
            Value::String(text) => Some(Value::String(text.clone())),
            _ if strict_type => None,
            Value::Bool(flag) => Some(Value::String(if *flag { "true" } else { "false" }.into())),
            Value::Number(number) => {
                if let Some(int) = number.as_i64() {
                    Some(Value::String(int.to_string()))
                } else if let Some(uint) = number.as_u64() {
                    Some(Value::String(uint.to_string()))
                } else if let Some(float) = number.as_f64() {
                    if float.is_finite() {
                        Some(Value::String(python_float_str(float)))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            _ => None,
        },
        FieldKind::Int => parse_int(raw, strict_type),
        FieldKind::Float => parse_float(raw),
        FieldKind::Bool => parse_bool(raw),
        FieldKind::List => {
            if raw.is_sequence() {
                Some(raw.clone())
            } else {
                None
            }
        }
        FieldKind::Map => {
            if raw.is_mapping() {
                Some(raw.clone())
            } else {
                None
            }
        }
    }
}

fn fallback_for(spec: &FieldSpec) -> (Value, String) {
    match &spec.invalid_value {
        InvalidValue::UseDefault => (
            spec.default.clone(),
            format!("using default {}", py_repr(&spec.default)),
        ),
        InvalidValue::Value(value) => {
            let action = if matches!(value, Value::Null) {
                "disabling".to_owned()
            } else {
                format!("using {}", py_repr(value))
            };
            (value.clone(), action)
        }
    }
}

fn parse_field_value(
    section_path: &[&str],
    spec: &FieldSpec,
    raw: Option<&Value>,
    problems: &mut Vec<SchemaProblem>,
) -> Value {
    let Some(raw) = raw else {
        return spec.default.clone();
    };
    if matches!(raw, Value::Null) {
        if spec.nullable {
            return Value::Null;
        }
        return spec.default.clone();
    }
    if spec.false_as_none && matches!(raw, Value::Bool(false)) {
        return Value::Null;
    }

    let Some(mut parsed) = parse_kind(spec.kind, raw, spec.strict_type) else {
        let dotted = joined_path(section_path, spec.name);
        let (fallback, action) = fallback_for(spec);
        problems.push(SchemaProblem {
            path: dotted.clone(),
            expected: spec.kind.as_str().to_owned(),
            found: raw.clone(),
            message: format!(
                "{dotted} should be {}, got {} ({}); {action}",
                spec.kind.as_str(),
                python_type_name(raw),
                py_repr(raw)
            ),
            hint: if spec.hint.is_empty() {
                format!(
                    "Set {dotted} to a valid {} value in config.yaml",
                    spec.kind.as_str()
                )
            } else {
                spec.hint.to_owned()
            },
            severity: "warning".to_owned(),
        });
        return fallback;
    };

    if let Some(choices) = spec.choices {
        let normalized = parsed
            .as_str()
            .map(|text| text.trim().to_lowercase())
            .filter(|text| choices.contains(&text.as_str()));
        let Some(normalized) = normalized else {
            let dotted = joined_path(section_path, spec.name);
            let mut allowed: Vec<&str> = choices.to_vec();
            allowed.sort_unstable();
            let allowed = allowed.join(", ");
            let (fallback, action) = fallback_for(spec);
            problems.push(SchemaProblem {
                path: dotted.clone(),
                expected: format!("one of ({allowed})"),
                found: raw.clone(),
                message: format!(
                    "{dotted} must be one of ({allowed}), got {}; {action}",
                    py_repr(raw)
                ),
                hint: if spec.hint.is_empty() {
                    format!("Set {dotted} to one of: {allowed}")
                } else {
                    spec.hint.to_owned()
                },
                severity: "warning".to_owned(),
            });
            return fallback;
        };
        parsed = Value::String(normalized);
    }

    let numeric = match &parsed {
        Value::Number(number) => {
            if number.is_f64() {
                number.as_f64()
            } else {
                number
                    .as_i64()
                    .map(|int| int as f64)
                    .or_else(|| number.as_u64().map(|uint| uint as f64))
            }
        }
        _ => None,
    };
    if let Some(numeric) = numeric {
        if let Some(minimum) = spec.min_value {
            if numeric < minimum {
                let dotted = joined_path(section_path, spec.name);
                let (fallback, action) = fallback_for(spec);
                let minimum_text = number_display(minimum);
                problems.push(SchemaProblem {
                    path: dotted.clone(),
                    expected: format!(">= {minimum_text}"),
                    found: raw.clone(),
                    message: format!(
                        "{dotted} must be >= {minimum_text}, got {}; {action}",
                        py_repr(raw)
                    ),
                    hint: if spec.hint.is_empty() {
                        format!("Set {dotted} to a number >= {minimum_text}")
                    } else {
                        spec.hint.to_owned()
                    },
                    severity: "warning".to_owned(),
                });
                return fallback;
            }
        }
        if let Some(maximum) = spec.max_value {
            if numeric > maximum {
                let dotted = joined_path(section_path, spec.name);
                let (fallback, action) = fallback_for(spec);
                let maximum_text = number_display(maximum);
                problems.push(SchemaProblem {
                    path: dotted.clone(),
                    expected: format!("<= {maximum_text}"),
                    found: raw.clone(),
                    message: format!(
                        "{dotted} must be <= {maximum_text}, got {}; {action}",
                        py_repr(raw)
                    ),
                    hint: if spec.hint.is_empty() {
                        format!("Set {dotted} to a number <= {maximum_text}")
                    } else {
                        spec.hint.to_owned()
                    },
                    severity: "warning".to_owned(),
                });
                return fallback;
            }
        }
    }
    parsed
}

fn joined_path(section_path: &[&str], name: &str) -> String {
    let mut dotted = section_path.join(".");
    if !dotted.is_empty() {
        dotted.push('.');
    }
    dotted.push_str(name);
    dotted
}

pub fn fallback_section() -> SectionSchema {
    SectionSchema::new(
        &["fallback"],
        vec![FieldSpec::new(
            "min_switch_reset_seconds",
            Value::Number(Number::from(0)),
            FieldKind::Float,
        )
        .min_value(0.0)
        .hint("Set fallback.min_switch_reset_seconds to a non-negative number (0 disables).")],
    )
}

pub fn database_section() -> SectionSchema {
    SectionSchema::new(
        &["database"],
        vec![
            FieldSpec::new("journal_mode", Value::String("wal".into()), FieldKind::Str)
                .choices(&["wal", "delete"])
                .hint("Set database.journal_mode to 'wal' or 'delete'."),
            FieldSpec::new("wal_autocheckpoint", Value::Null, FieldKind::Int)
                .nullable(true)
                .hint("Set database.wal_autocheckpoint to an integer or null."),
            FieldSpec::new("journal_size_limit", Value::Null, FieldKind::Int)
                .nullable(true)
                .hint("Set database.journal_size_limit to an integer or null."),
        ],
    )
}

pub fn runtime_section() -> SectionSchema {
    let runtime_field = |name: &'static str, default: u64| {
        FieldSpec::new(name, Value::Number(Number::from(default)), FieldKind::Int)
            .nullable(true)
            .false_as_none(true)
            .strict_type(true)
            .invalid_value(InvalidValue::Value(Value::Null))
            .min_value(0.0)
            .hint(match name {
                "nofile_soft_limit" => {
                    "Set runtime.nofile_soft_limit to a non-negative integer, false, or null."
                }
                "malloc_arena_max" => {
                    "Set runtime.malloc_arena_max to a non-negative integer, false, or null."
                }
                _ => "Set runtime.disk_reserve_mb to a non-negative integer, false, or null.",
            })
    };
    SectionSchema::new(
        &["runtime"],
        vec![
            runtime_field("nofile_soft_limit", 4096),
            runtime_field("malloc_arena_max", 4),
            runtime_field("disk_reserve_mb", 16),
        ],
    )
}

pub fn session_section() -> SectionSchema {
    SectionSchema::new(
        &["session"],
        vec![
            FieldSpec::new("terminal_continue", Value::Bool(true), FieldKind::Bool)
                .hint("Set session.terminal_continue to true or false."),
        ],
    )
}

pub fn attachments_section() -> SectionSchema {
    SectionSchema::new(
        &["attachments"],
        vec![FieldSpec::new(
            "storage",
            Value::String("hermex-home".into()),
            FieldKind::Str,
        )
        .choices(&["hermex-home", "hermes-home", "workspace"])
        .hint("Set attachments.storage to 'hermex-home', legacy 'hermes-home', or 'workspace'.")],
    )
}

static REGISTERED_SECTIONS: LazyLock<Vec<SectionSchema>> = LazyLock::new(|| {
    vec![
        fallback_section(),
        database_section(),
        runtime_section(),
        session_section(),
        attachments_section(),
    ]
});

pub fn registered_sections() -> &'static [SectionSchema] {
    &REGISTERED_SECTIONS
}

/// Validate every registered section present in `config`.
pub fn validate_registered_sections(config: &Value) -> Vec<ConfigIssue> {
    let mut issues = Vec::new();
    for schema in registered_sections() {
        let view = schema.from_config(Some(config));
        for problem in &view.problems {
            issues.push(problem.to_config_issue());
        }
    }
    issues
}
