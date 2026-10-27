//! The model-backed harness editor.
//!
//! A proposer turns a [`ProposeJob`] into a [`Reply`]: a delta tree, notes, and
//! a cost. The delta obeys omitted-is-inherited — it contains only the
//! components the model changed. Malformed output is an error. A path outside
//! the surface rejects the whole proposal.

use crate::component::{Component, ComponentTree, TreeError};
use crate::prompts::ProposeJob;
use crate::surface::SurfaceSpec;
use crate::ComponentId;
use crate::Proposal;
use async_trait::async_trait;
use serde_json::Value;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use thiserror::Error;

/// What the editor returned for one job.
#[derive(Debug, Clone, PartialEq)]
pub struct Reply {
    /// Components this proposal changes. Omitted components are inherited.
    pub delta: ComponentTree,
    /// Free-form rationale. `KEEP_BASE` means the editor declined to edit.
    pub notes: String,
    /// Model cost in USD. `0.0` when the channel did not report one.
    pub usd: f64,
}

impl Reply {
    pub fn new(delta: ComponentTree, notes: impl Into<String>, usd: f64) -> Self {
        Self {
            delta,
            notes: notes.into(),
            usd,
        }
    }

    /// Wrap the delta as a recursion [`Proposal`]. Cost stays on the reply.
    pub fn into_proposal(self, dimension: impl Into<String>) -> Proposal {
        Proposal::new(dimension, self.delta).with_notes(self.notes)
    }
}

/// A proposer call failed, or the reply was not a usable delta.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ProposerError {
    #[error("empty proposer reply")]
    Empty,
    #[error("malformed proposer output: {0}")]
    Malformed(String),
    #[error("proposal failed validation: {0}")]
    Validation(String),
    #[error("proposer command failed: {0}")]
    Command(String),
    #[error("proposer I/O error: {0}")]
    Io(String),
    #[error("mock proposer has no scripted reply")]
    Exhausted,
}

/// Generates a harness delta for one prompt job.
#[async_trait]
pub trait Proposer: Send + Sync {
    async fn propose(&self, job: &ProposeJob) -> Result<Reply, ProposerError>;
}

/// Shells out to an external coding CLI and parses its JSON reply.
///
/// `command` and `args` are the process to run. The user mission is written to
/// stdin. The system prompt and job label are passed as
/// `HARNESS_PROPOSER_SYSTEM` and `HARNESS_PROPOSER_LABEL`. A non-zero exit is
/// an error. Stdout is parsed by [`parse_reply`] against `surface`.
#[derive(Debug, Clone)]
pub struct CliProposer {
    pub command: String,
    pub args: Vec<String>,
    pub surface: SurfaceSpec,
}

impl CliProposer {
    pub fn new(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
        surface: SurfaceSpec,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            surface,
        }
    }
}

#[async_trait]
impl Proposer for CliProposer {
    async fn propose(&self, job: &ProposeJob) -> Result<Reply, ProposerError> {
        std::future::ready(()).await;
        let output = run_cli(&self.command, &self.args, job)?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(ProposerError::Command(format!(
                "exit status {}: {}",
                output.status,
                clip(&stderr, 2_000)
            )));
        }
        let stdout = String::from_utf8(output.stdout)
            .map_err(|_| ProposerError::Malformed("proposer stdout is not utf-8".to_string()))?;
        parse_reply(&stdout, &self.surface)
    }
}

fn run_cli(
    command: &str,
    args: &[String],
    job: &ProposeJob,
) -> Result<std::process::Output, ProposerError> {
    let mut cmd = std::process::Command::new(command);
    cmd.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .env("HARNESS_PROPOSER_SYSTEM", &job.system)
        .env("HARNESS_PROPOSER_LABEL", &job.label);
    let mut child = cmd
        .spawn()
        .map_err(|err| ProposerError::Io(err.to_string()))?;
    if let Some(mut stdin) = child.stdin.take() {
        use std::io::Write;
        stdin
            .write_all(job.user.as_bytes())
            .map_err(|err| ProposerError::Io(err.to_string()))?;
    }
    child
        .wait_with_output()
        .map_err(|err| ProposerError::Io(err.to_string()))
}

/// A test double that returns scripted replies, in order, one per call.
#[derive(Debug)]
pub struct MockProposer {
    pending: Mutex<VecDeque<Result<Reply, ProposerError>>>,
}

impl MockProposer {
    pub fn scripted(replies: impl IntoIterator<Item = Result<Reply, ProposerError>>) -> Self {
        Self {
            pending: Mutex::new(replies.into_iter().collect()),
        }
    }

    pub fn once(reply: Reply) -> Self {
        Self::scripted(vec![Ok(reply)])
    }
}

#[async_trait]
impl Proposer for MockProposer {
    async fn propose(&self, _job: &ProposeJob) -> Result<Reply, ProposerError> {
        std::future::ready(()).await;
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match pending.pop_front() {
            Some(result) => result,
            None => Err(ProposerError::Exhausted),
        }
    }
}

/// Parse a coding-CLI transcript into a delta.
///
/// Mirrors the reference `_parse_json` search (whole document, then the last
/// JSON line, then the outer brace span) and `_strip_oc_banner`. An OpenCode
/// JSONL event stream is folded into assistant text first. A document that
/// does not yield a complete delta is [`ProposerError::Malformed`] — this
/// port does not fall back to treating raw prose as a successful edit.
pub fn parse_reply(stdout: &str, surface: &SurfaceSpec) -> Result<Reply, ProposerError> {
    let stripped = strip_oc_banner(stdout);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return Err(ProposerError::Empty);
    }
    if let Some((text, cost)) = opencode_stream(trimmed) {
        return parse_model_payload(&text, surface, cost, 0);
    }
    let value = parse_json_object(trimmed)?;
    interpret(&value, surface, 0.0, 0)
}

/// Drop OpenCode's one-time sqlite migration banner lines.
pub fn strip_oc_banner(stdout: &str) -> String {
    let mut out = String::new();
    for line in stdout.split_inclusive('\n') {
        let body = line.trim_end_matches(['\n', '\r']);
        if is_oc_banner(body.trim()) {
            continue;
        }
        out.push_str(line);
    }
    out
}

fn is_oc_banner(line: &str) -> bool {
    line.starts_with("Performing one time database migration")
        || line.starts_with("sqlite-migration:")
        || line == "Database migration complete."
}

fn opencode_stream(stdout: &str) -> Option<(String, f64)> {
    let mut texts = Vec::new();
    let mut cost = 0.0;
    let mut saw_event = false;
    let mut json_lines = 0usize;
    for line in stdout.lines() {
        let line = line.trim();
        if !line.starts_with('{') || !line.ends_with('}') {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(obj) = value.as_object() else {
            continue;
        };
        json_lines += 1;
        if obj.contains_key("delta") {
            return None;
        }
        let part = obj.get("part").and_then(Value::as_object);
        let ptype = part
            .and_then(|part| part.get("type"))
            .and_then(Value::as_str)
            .or_else(|| obj.get("type").and_then(Value::as_str));
        match ptype {
            Some("text") => {
                saw_event = true;
                if let Some(text) = part
                    .and_then(|part| part.get("text"))
                    .and_then(Value::as_str)
                {
                    if !text.trim().is_empty() {
                        texts.push(text.to_string());
                    }
                }
            }
            Some("error") | Some("step-finish") | Some("step_finish") => {
                saw_event = true;
                if matches!(ptype, Some("step-finish") | Some("step_finish")) {
                    if let Some(step_cost) = part
                        .and_then(|part| part.get("cost"))
                        .and_then(Value::as_f64)
                    {
                        if step_cost.is_finite() {
                            cost += step_cost;
                        }
                    }
                }
            }
            Some(_) => saw_event = true,
            None => {}
        }
    }
    if !saw_event || json_lines == 0 || texts.is_empty() {
        return None;
    }
    Some((texts.join("\n\n"), round_usd(cost)))
}

fn parse_json_object(stdout: &str) -> Result<Value, ProposerError> {
    let s = stdout.trim();
    if s.is_empty() {
        return Err(ProposerError::Empty);
    }
    if let Ok(value) = serde_json::from_str::<Value>(s) {
        if value.is_object() {
            return Ok(value);
        }
    }
    for line in s.lines().rev() {
        let line = line.trim();
        if line.starts_with('{') && line.ends_with('}') {
            if let Ok(value) = serde_json::from_str::<Value>(line) {
                if value.is_object() {
                    return Ok(value);
                }
            }
        }
    }
    if let (Some(start), Some(end)) = (s.find('{'), s.rfind('}')) {
        if start < end {
            if let Ok(value) = serde_json::from_str::<Value>(&s[start..=end]) {
                if value.is_object() {
                    return Ok(value);
                }
            }
        }
    }
    Err(ProposerError::Malformed(
        "no JSON object in proposer output".to_string(),
    ))
}

fn parse_model_payload(
    text: &str,
    surface: &SurfaceSpec,
    inherited_usd: f64,
    depth: u8,
) -> Result<Reply, ProposerError> {
    let text = strip_fences(text.trim());
    let text = text.trim();
    if text.is_empty() {
        return Err(ProposerError::Empty);
    }
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        if value.is_object() {
            return interpret(&value, surface, inherited_usd, depth);
        }
    }
    let objects = scan_json_objects(text);
    let payload = pick_payload(&objects)?;
    interpret(payload, surface, inherited_usd, depth)
}

fn interpret(
    value: &Value,
    surface: &SurfaceSpec,
    inherited_usd: f64,
    depth: u8,
) -> Result<Reply, ProposerError> {
    if depth > 4 {
        return Err(ProposerError::Malformed(
            "nested result exceeded 4 levels".to_string(),
        ));
    }
    let obj = value
        .as_object()
        .ok_or_else(|| ProposerError::Malformed("proposer JSON must be an object".to_string()))?;
    if obj.get("is_error").and_then(Value::as_bool) == Some(true) {
        let msg = match obj.get("result") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            _ => "model reported is_error".to_string(),
        };
        return Err(ProposerError::Command(msg));
    }
    let usd = match read_usd(obj)? {
        Some(value) => value,
        None => inherited_usd,
    };
    if obj.contains_key("delta") || (obj.contains_key("notes") && !obj.contains_key("result")) {
        return reply_from_object(obj, surface, usd);
    }
    match obj.get("result") {
        Some(Value::String(text)) => parse_model_payload(text, surface, usd, depth + 1),
        Some(result @ Value::Object(_)) => interpret(result, surface, usd, depth + 1),
        Some(_) => Err(ProposerError::Malformed(
            "result must be a string or object".to_string(),
        )),
        None => Err(ProposerError::Malformed(
            "JSON object has neither delta nor result".to_string(),
        )),
    }
}

fn reply_from_object(
    obj: &serde_json::Map<String, Value>,
    surface: &SurfaceSpec,
    usd: f64,
) -> Result<Reply, ProposerError> {
    if !usd.is_finite() {
        return Err(ProposerError::Malformed(
            "usd must be a finite number".to_string(),
        ));
    }
    let notes = match obj.get("notes") {
        None => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(_) => {
            return Err(ProposerError::Malformed(
                "notes must be a string".to_string(),
            ))
        }
    };
    let delta = match obj.get("delta") {
        None | Some(Value::Null) => ComponentTree::new(),
        Some(value) => tree_from_delta(value, surface)?,
    };
    delta
        .validate(surface)
        .map_err(|err| ProposerError::Validation(err.to_string()))?;
    Ok(Reply { delta, notes, usd })
}

fn read_usd(obj: &serde_json::Map<String, Value>) -> Result<Option<f64>, ProposerError> {
    for key in ["usd", "cost_usd", "total_cost_usd"] {
        if let Some(value) = obj.get(key) {
            let number = value.as_f64().filter(|n| n.is_finite()).ok_or_else(|| {
                ProposerError::Malformed(format!("{key} must be a finite number"))
            })?;
            return Ok(Some(round_usd(number)));
        }
    }
    Ok(None)
}

fn tree_from_delta(delta: &Value, surface: &SurfaceSpec) -> Result<ComponentTree, ProposerError> {
    let mut grouped: BTreeMap<ComponentId, Vec<Component>> = BTreeMap::new();
    match delta {
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                let component = component_from_value(item).map_err(|err| match err {
                    ProposerError::Malformed(msg) => {
                        ProposerError::Malformed(format!("delta[{index}]: {msg}"))
                    }
                    other => other,
                })?;
                let id = classify(surface, &component.path)?;
                grouped.entry(id).or_default().push(component);
            }
        }
        Value::Object(map) if map.contains_key("path") => {
            let component = component_from_value(delta)?;
            let id = classify(surface, &component.path)?;
            grouped.entry(id).or_default().push(component);
        }
        Value::Object(map) => {
            for (key, value) in map {
                let id = parse_component_id(key)?;
                let components = components_under(key, value)?;
                for component in &components {
                    let actual = classify(surface, &component.path)?;
                    if actual != id {
                        return Err(ProposerError::Malformed(format!(
                            "path '{}' belongs to {}, not {key}",
                            component.path,
                            actual.as_str()
                        )));
                    }
                }
                if grouped.insert(id, components).is_some() {
                    return Err(ProposerError::Malformed(format!(
                        "duplicate component key {key}"
                    )));
                }
            }
        }
        _ => {
            return Err(ProposerError::Malformed(
                "delta must be an array or object".to_string(),
            ))
        }
    }
    let mut tree = ComponentTree::new();
    for (id, components) in grouped {
        tree.set(id, components);
    }
    Ok(tree)
}

fn components_under(key: &str, value: &Value) -> Result<Vec<Component>, ProposerError> {
    match value {
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let component = component_from_value(item).map_err(|err| match err {
                    ProposerError::Malformed(msg) => {
                        ProposerError::Malformed(format!("{key}[{index}]: {msg}"))
                    }
                    other => other,
                })?;
                out.push(component);
            }
            Ok(out)
        }
        Value::Null => Ok(Vec::new()),
        other => Ok(vec![component_from_value(other).map_err(
            |err| match err {
                ProposerError::Malformed(msg) => ProposerError::Malformed(format!("{key}: {msg}")),
                other => other,
            },
        )?]),
    }
}

fn component_from_value(value: &Value) -> Result<Component, ProposerError> {
    let obj = value
        .as_object()
        .ok_or_else(|| ProposerError::Malformed("delta entry must be an object".to_string()))?;
    let path = match obj.get("path") {
        Some(Value::String(path)) => path.clone(),
        Some(_) => {
            return Err(ProposerError::Malformed(
                "delta entry path must be a string".to_string(),
            ))
        }
        None => {
            return Err(ProposerError::Malformed(
                "delta entry needs a string path".to_string(),
            ))
        }
    };
    let content = match obj.get("content") {
        Some(Value::String(content)) => content.clone(),
        Some(_) => {
            return Err(ProposerError::Malformed(
                "delta entry content must be a string".to_string(),
            ))
        }
        None => {
            return Err(ProposerError::Malformed(
                "delta entry needs a string content".to_string(),
            ))
        }
    };
    Ok(Component { path, content })
}

fn classify(surface: &SurfaceSpec, path: &str) -> Result<ComponentId, ProposerError> {
    if path.trim().is_empty() {
        return Err(validation(TreeError::EmptyPath(path.to_string())));
    }
    if !surface.allows(path) {
        return Err(validation(TreeError::PathNotInSurface(path.to_string())));
    }
    surface
        .component_for(path)
        .ok_or_else(|| validation(TreeError::PathNotInSurface(path.to_string())))
}

fn validation(err: TreeError) -> ProposerError {
    ProposerError::Validation(err.to_string())
}

fn parse_component_id(key: &str) -> Result<ComponentId, ProposerError> {
    let normalized = key.trim().to_ascii_lowercase();
    let id = match normalized.as_str() {
        "system_prompt" | "c1" => Some(ComponentId::SystemPrompt),
        "guardrails" | "c2" => Some(ComponentId::Guardrails),
        "memory" | "c3" => Some(ComponentId::Memory),
        "tool_guidance" | "c4" => Some(ComponentId::ToolGuidance),
        "subagents" | "c5" => Some(ComponentId::Subagents),
        "skills" | "c6" => Some(ComponentId::Skills),
        "scripts" | "c7" => Some(ComponentId::Scripts),
        "plugins" | "c8" => Some(ComponentId::Plugins),
        _ => None,
    };
    id.ok_or_else(|| {
        ProposerError::Malformed(format!(
            "unknown component key {key:?}; expected one of the eight component ids"
        ))
    })
}

fn strip_fences(text: &str) -> String {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return trimmed.to_string();
    };
    let rest = rest.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '-' || c == '+');
    let rest = rest.trim_start_matches(['\r', '\n']);
    match rest.rfind("```") {
        Some(end) => rest[..end].trim().to_string(),
        None => rest.trim().to_string(),
    }
}

fn scan_json_objects(text: &str) -> Vec<Value> {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'{' {
            if let Some(end) = match_brace(text, index) {
                if let Ok(value) = serde_json::from_str::<Value>(&text[index..=end]) {
                    if value.is_object() {
                        out.push(value);
                    }
                }
                index = end + 1;
                continue;
            }
        }
        index += 1;
    }
    out
}

fn match_brace(text: &str, open: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 0i32;
    let mut in_string = false;
    let mut escape = false;
    for (offset, byte) in bytes.iter().enumerate().skip(open) {
        if in_string {
            if escape {
                escape = false;
            } else if *byte == b'\\' {
                escape = true;
            } else if *byte == b'"' {
                in_string = false;
            }
            continue;
        }
        match *byte {
            b'"' => in_string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(offset);
                }
            }
            _ => {}
        }
    }
    None
}

fn pick_payload(objects: &[Value]) -> Result<&Value, ProposerError> {
    if let Some(value) = objects.iter().rev().find(|value| {
        value
            .as_object()
            .map(|obj| obj.contains_key("delta"))
            .unwrap_or(false)
    }) {
        return Ok(value);
    }
    if let Some(value) = objects.iter().rev().find(|value| {
        value
            .as_object()
            .map(|obj| obj.contains_key("notes") || obj.contains_key("result"))
            .unwrap_or(false)
    }) {
        return Ok(value);
    }
    Err(ProposerError::Malformed(
        "no JSON object with a delta in proposer output".to_string(),
    ))
}

fn round_usd(value: f64) -> f64 {
    (value * 1_000_000.0).round() / 1_000_000.0
}

fn clip(text: &str, max: usize) -> String {
    let mut out = String::new();
    for (index, ch) in text.chars().enumerate() {
        if index >= max {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompts::{propose, BenchPrompts};
    use crate::surface::opencode_like;
    use crate::ComponentId;

    fn surface() -> SurfaceSpec {
        opencode_like()
    }

    fn prompts() -> BenchPrompts {
        let mut bp = BenchPrompts::new("Ship the weekly pack.");
        bp.domain_word = "operations".into();
        bp.deliverable_word = "pack".into();
        bp
    }

    #[tokio::test]
    async fn mock_proposer_round_trips_scripted_reply() {
        let mut delta = ComponentTree::new();
        delta.set_text(ComponentId::SystemPrompt, "systemprompt.md", "edited");
        let scripted = Reply::new(delta, "tightened the opener", 0.25);
        let proposer = MockProposer::once(scripted.clone());
        let job = propose(&prompts(), "INV", &surface(), 1, 1).unwrap();
        let reply = proposer.propose(&job).await.unwrap();
        assert_eq!(reply.notes, "tightened the opener");
        assert_eq!(reply.usd, 0.25);
        assert_eq!(
            reply.delta.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "edited"
        );
        assert!(reply.delta.get(ComponentId::Guardrails).is_none());
        let proposal = reply.into_proposal("invariant");
        assert_eq!(proposal.dimension, "invariant");
        assert_eq!(proposal.notes, "tightened the opener");
    }

    #[tokio::test]
    async fn mock_proposer_errors_when_the_script_is_empty() {
        let proposer = MockProposer::scripted(Vec::new());
        let job = propose(&prompts(), "DOM", &surface(), 1, 1).unwrap();
        let err = proposer.propose(&job).await.unwrap_err();
        assert_eq!(err, ProposerError::Exhausted);
    }

    #[test]
    fn malformed_json_is_a_typed_error() {
        let err = parse_reply("this is not json", &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Malformed(_)));
        let err = parse_reply("{\"delta\":", &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Malformed(_)));
        let err = parse_reply("   ", &surface()).unwrap_err();
        assert_eq!(err, ProposerError::Empty);
        let err = parse_reply("{\"notes\": 3, \"delta\": []}", &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Malformed(_)));
    }

    #[test]
    fn out_of_surface_path_fails_validation() {
        let raw = r#"{"notes":"nope","delta":[{"path":"nope.txt","content":"z"}]}"#;
        let err = parse_reply(raw, &surface()).unwrap_err();
        match err {
            ProposerError::Validation(msg) => {
                assert!(msg.contains("nope.txt"), "{msg}");
                assert!(msg.contains("not part of this surface"), "{msg}");
            }
            other => panic!("expected validation, got {other:?}"),
        }
    }

    #[test]
    fn mixed_valid_and_invalid_paths_are_rejected_whole() {
        let raw = r#"{
            "notes":"partial",
            "delta":[
                {"path":"systemprompt.md","content":"ok"},
                {"path":"nope.txt","content":"bad"}
            ]
        }"#;
        let err = parse_reply(raw, &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Validation(_)), "{err:?}");
    }

    #[test]
    fn missing_content_is_malformed_not_partial() {
        let raw = r#"{"notes":"x","delta":[
            {"path":"systemprompt.md","content":"ok"},
            {"path":"guardrails.md"}
        ]}"#;
        let err = parse_reply(raw, &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Malformed(_)), "{err:?}");
    }

    #[test]
    fn banner_and_trailing_noise_still_parse() {
        let raw = "\
Performing one time database migration, please wait
sqlite-migration: 12
Database migration complete.
noise before
{\"notes\":\"kept\",\"delta\":[{\"path\":\"guardrails.md\",\"content\":\"be brief\"}]}
trailing junk
";
        let reply = parse_reply(raw, &surface()).unwrap();
        assert_eq!(reply.notes, "kept");
        assert_eq!(
            reply.delta.get(ComponentId::Guardrails).unwrap()[0].content,
            "be brief"
        );
        assert!(reply.delta.get(ComponentId::SystemPrompt).is_none());
    }

    #[test]
    fn claude_result_wrapper_extracts_delta_and_cost() {
        let inner =
            r#"{"notes":"wrapped","delta":[{"path":"systemprompt.md","content":"from-result"}]}"#;
        let outer = serde_json::json!({
            "type": "result",
            "result": format!("```json\n{inner}\n```"),
            "total_cost_usd": 0.25,
            "is_error": false
        });
        let reply = parse_reply(&outer.to_string(), &surface()).unwrap();
        assert_eq!(reply.notes, "wrapped");
        assert_eq!(reply.usd, 0.25);
        assert_eq!(
            reply.delta.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "from-result"
        );
    }

    #[test]
    fn opencode_jsonl_extracts_text_and_step_cost() {
        let text = r#"{"notes":"via-oc","delta":[{"path":"systemprompt.md","content":"p"}]}"#;
        let raw = format!(
            "{}\n{}\n",
            serde_json::json!({"part": {"type": "text", "text": text}}),
            serde_json::json!({"part": {"type": "step_finish", "cost": 0.125}})
        );
        let reply = parse_reply(&raw, &surface()).unwrap();
        assert_eq!(reply.notes, "via-oc");
        assert_eq!(reply.usd, 0.125);
        assert_eq!(
            reply.delta.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "p"
        );
    }

    #[test]
    fn keep_base_empty_delta_does_not_materialise_the_tree() {
        let reply = parse_reply(r#"{"notes":"KEEP_BASE","delta":[]}"#, &surface()).unwrap();
        assert_eq!(reply.notes, "KEEP_BASE");
        assert!(reply.delta.is_empty());
        assert_eq!(reply.delta.len(), 0);
    }

    #[test]
    fn component_map_groups_by_id_and_rejects_disagreement() {
        let raw = r#"{
            "notes":"map",
            "usd": 1,
            "delta": {
                "system_prompt": [{"path":"systemprompt.md","content":"a"}],
                "c6": [{"path":"skills/deploy/SKILL.md","content":"---\nname: deploy\ndescription: ships\n---\nbody"}]
            }
        }"#;
        let reply = parse_reply(raw, &surface()).unwrap();
        assert_eq!(reply.usd, 1.0);
        assert!(reply.delta.get(ComponentId::SystemPrompt).is_some());
        assert!(reply.delta.get(ComponentId::Skills).is_some());
        assert!(reply.delta.get(ComponentId::Memory).is_none());

        let bad = r#"{"notes":"x","delta":{"skills":[{"path":"systemprompt.md","content":"a"}]}}"#;
        let err = parse_reply(bad, &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Malformed(_)), "{err:?}");
    }

    #[test]
    fn duplicate_paths_fail_validation() {
        let raw = r#"{
            "notes":"dup",
            "delta":[
                {"path":"guardrails.md","content":"a"},
                {"path":"guardrails.md","content":"b"}
            ]
        }"#;
        let err = parse_reply(raw, &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Validation(_)), "{err:?}");
    }

    #[test]
    fn model_error_flag_is_not_accepted() {
        let raw = r#"{"is_error":true,"result":"overloaded"}"#;
        let err = parse_reply(raw, &surface()).unwrap_err();
        assert!(matches!(err, ProposerError::Command(msg) if msg == "overloaded"));
    }

    #[tokio::test]
    async fn cli_proposer_shells_out_and_parses_stdout() {
        let dir = std::env::temp_dir().join(format!("zion-proposer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let json = dir.join("out.json");
        std::fs::write(
            &json,
            "{\"notes\":\"from-cli\",\"usd\":0.5,\"delta\":[{\"path\":\"systemprompt.md\",\"content\":\"edited\"}]}\n",
        )
        .unwrap();

        // The proposer passes the job label as an environment variable, so the
        // helper script proves the value actually reached the child. The script
        // is written in the host shell's syntax: hardcoding a .cmd file made this
        // test fail on Linux for a reason that had nothing to do with the code.
        let (script, program, args) = if cfg!(windows) {
            let path = dir.join("emit.cmd");
            std::fs::write(
                &path,
                "@echo off\r\nif not \"%HARNESS_PROPOSER_LABEL%\"==\"INV.1\" exit /b 3\r\ntype \"%~dp0out.json\"\r\n",
            )
            .unwrap();
            let args = vec!["/C".to_string(), path.to_str().unwrap().to_string()];
            (path, "cmd".to_string(), args)
        } else {
            let path = dir.join("emit.sh");
            std::fs::write(
                &path,
                format!(
                    "#!/bin/sh\n[ \"$HARNESS_PROPOSER_LABEL\" = \"INV.1\" ] || exit 3\ncat '{}'\n",
                    json.display()
                ),
            )
            .unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = std::fs::metadata(&path).unwrap().permissions();
                perms.set_mode(0o755);
                std::fs::set_permissions(&path, perms).unwrap();
            }
            let args = vec![path.to_str().unwrap().to_string()];
            (path, "sh".to_string(), args)
        };
        let _ = &script;

        let proposer = CliProposer::new(program, args, surface());
        let job = propose(&prompts(), "INV", &surface(), 1, 1).unwrap();
        let reply = proposer.propose(&job).await.expect("cli reply");
        assert_eq!(reply.notes, "from-cli");
        assert!((reply.usd - 0.5).abs() < 1e-9);
        assert_eq!(
            reply.delta.get(ComponentId::SystemPrompt).unwrap()[0].content,
            "edited"
        );
        assert!(reply.delta.get(ComponentId::Guardrails).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
