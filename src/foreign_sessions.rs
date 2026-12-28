//! Import Claude Code and Codex CLI session logs (`sessions import`).
//!
//! Ported from the pinned upstream `hermes_cli/foreign_sessions.py`: foreign
//! files are only read; their role/content shape is normalized to a strict
//! alternating user/assistant transcript before it is imported through the
//! profile's own session store (never through a gateway required to be live).

use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::{MessageInput, SessionStore};
use chrono::Utc;
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const TITLE_MAX: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignSource {
    Claude,
    Codex,
}

impl ForeignSource {
    pub fn parse(value: &str) -> Result<Self, AppError> {
        match value.trim().to_ascii_lowercase().trim_start_matches('@') {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            other => Err(AppError::InvalidInput(format!(
                "Unknown foreign session source: {other:?}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude Code",
            Self::Codex => "Codex CLI",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ParsedForeignSession {
    pub turns: Vec<(String, String)>,
    pub cwd: Option<String>,
    pub title_guess: Option<String>,
    pub session_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ForeignSessionFile {
    pub source: ForeignSource,
    pub path: PathBuf,
    pub mtime: SystemTime,
    pub title_guess: Option<String>,
    pub turn_count: usize,
}

fn read_json_lines(path: &Path) -> Vec<Value> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    text.lines()
        .filter_map(|line| {
            let line = line.trim();
            if line.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(line).ok()
        })
        .filter(Value::is_object)
        .collect()
}

fn block_text(block: &Value) -> String {
    if let Some(text) = block.as_str() {
        return text.to_owned();
    }
    let Some(object) = block.as_object() else {
        return String::new();
    };
    match object.get("type").and_then(Value::as_str) {
        Some("text") | Some("input_text") | Some("output_text") => object
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Some("tool_use") => format!(
            "[ran tool: {}]",
            object.get("name").and_then(Value::as_str).unwrap_or("tool")
        ),
        Some("image") => "[image]".to_owned(),
        _ => String::new(),
    }
}

fn flatten_blocks(content: Option<&Value>) -> String {
    match content {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .map(block_text)
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        Some(_) => String::new(),
    }
}

fn is_wrapper_text(text: &str) -> bool {
    let trimmed = text.trim_start();
    let Some(rest) = trimmed.strip_prefix('<') else {
        return false;
    };
    let tag = rest
        .split(|character: char| character == '>' || character.is_whitespace() || character == '/')
        .next()
        .unwrap_or("");
    let lowered = tag.to_ascii_lowercase();
    matches!(
        lowered.as_str(),
        "user_instructions"
            | "environment_context"
            | "recommended_plugins"
            | "skills_instructions"
            | "permissions_instructions"
            | "permissions-instructions"
            | "turn_context"
            | "command-name"
            | "command-message"
            | "local-command-stdout"
            | "system-reminder"
    )
}

fn message_turn(message: Option<&Value>) -> Option<(String, String)> {
    let message = message?.as_object()?;
    let role = message.get("role")?.as_str()?;
    if !matches!(role, "user" | "assistant") {
        return None;
    }
    let text = flatten_blocks(message.get("content"));
    if text.trim().is_empty() {
        return None;
    }
    if role == "user" && is_wrapper_text(&text) {
        return None;
    }
    Some((role.to_owned(), text))
}

fn merge_turns(raw: Vec<(String, String)>) -> Vec<(String, String)> {
    let mut merged: Vec<(String, String)> = Vec::new();
    for (role, text) in raw {
        let text = text.trim().to_owned();
        if text.is_empty() {
            continue;
        }
        if let Some(last) = merged.last_mut() {
            if last.0 == role {
                last.1.push_str("\n\n");
                last.1.push_str(&text);
                continue;
            }
        }
        merged.push((role, text));
    }
    if merged.first().is_some_and(|turn| turn.0 == "assistant") {
        merged.insert(
            0,
            (
                "user".to_owned(),
                "(imported conversation begins with an assistant reply)".to_owned(),
            ),
        );
    }
    merged
}

fn first_user_line(turns: &[(String, String)]) -> Option<String> {
    turns.iter().find_map(|(role, text)| {
        if role != "user" {
            return None;
        }
        let line = text.trim().lines().next()?.trim();
        if line.is_empty() {
            None
        } else {
            Some(line.chars().take(TITLE_MAX * 2).collect())
        }
    })
}

fn truncate_chars(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn parsed(
    raw_turns: Vec<(String, String)>,
    cwd: Option<String>,
    session_id: Option<String>,
    title: Option<String>,
) -> ParsedForeignSession {
    let turns = merge_turns(raw_turns);
    let title_guess = title
        .filter(|value| !value.trim().is_empty())
        .or_else(|| first_user_line(&turns));
    ParsedForeignSession {
        turns,
        cwd,
        title_guess,
        session_id,
    }
}

pub fn parse_claude_session(path: &Path) -> ParsedForeignSession {
    let mut turns = Vec::new();
    let mut cwd = None;
    let mut summary = None;
    let mut session_id = None;
    for object in read_json_lines(path) {
        let object = match object.as_object() {
            Some(object) => object,
            None => continue,
        };
        match object.get("type").and_then(Value::as_str) {
            Some("summary") => {
                if let Some(text) = object.get("summary").and_then(Value::as_str) {
                    if !text.trim().is_empty() {
                        summary = Some(text.trim().to_owned());
                    }
                }
            }
            Some("user") | Some("assistant") => {
                if object
                    .get("isSidechain")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                    || object
                        .get("isMeta")
                        .and_then(Value::as_bool)
                        .unwrap_or(false)
                {
                    continue;
                }
                if cwd.is_none() {
                    cwd = object.get("cwd").and_then(Value::as_str).map(str::to_owned);
                }
                if session_id.is_none() {
                    session_id = object
                        .get("sessionId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                if let Some(turn) = message_turn(object.get("message")) {
                    turns.push(turn);
                }
            }
            _ => {}
        }
    }
    parsed(turns, cwd, session_id, summary)
}

pub fn parse_codex_session(path: &Path) -> ParsedForeignSession {
    let mut turns = Vec::new();
    let mut cwd = None;
    let mut session_id = None;
    for object in read_json_lines(path) {
        let Some(object) = object.as_object() else {
            continue;
        };
        let payload = match object.get("payload").and_then(Value::as_object) {
            Some(payload) => payload,
            None => continue,
        };
        match object.get("type").and_then(Value::as_str) {
            Some("session_meta") => {
                if let Some(value) = payload.get("cwd").and_then(Value::as_str) {
                    cwd = Some(value.to_owned());
                }
                if let Some(value) = payload
                    .get("session_id")
                    .or_else(|| payload.get("id"))
                    .and_then(Value::as_str)
                {
                    session_id = Some(value.to_owned());
                }
            }
            Some("response_item") => match payload.get("type").and_then(Value::as_str) {
                Some("message") => {
                    if let Some(turn) = message_turn(Some(&Value::Object(payload.clone()))) {
                        turns.push(turn);
                    }
                }
                Some("custom_tool_call") | Some("function_call") | Some("local_shell_call") => {
                    let name = payload
                        .get("name")
                        .or_else(|| payload.get("tool"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    turns.push(("assistant".to_owned(), format!("[ran tool: {name}]")));
                }
                _ => {}
            },
            _ => {}
        }
    }
    parsed(turns, cwd, session_id, None)
}

pub fn parse_foreign_session(
    source: ForeignSource,
    path: &Path,
) -> Result<ParsedForeignSession, AppError> {
    if !path.is_file() {
        return Err(AppError::InvalidInput(format!(
            "Session file not found: {}",
            path.display()
        )));
    }
    let parsed = match source {
        ForeignSource::Claude => parse_claude_session(path),
        ForeignSource::Codex => parse_codex_session(path),
    };
    if parsed.turns.is_empty() {
        return Err(AppError::InvalidInput(format!(
            "No user/assistant conversation turns found in {}",
            path.display()
        )));
    }
    Ok(parsed)
}

fn infer_source(path: &Path) -> Option<ForeignSource> {
    let raw = path.to_string_lossy().replace('\\', "/");
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("");
    let mut source = None;
    if raw.contains("/.claude/")
        || (raw.to_ascii_lowercase().ends_with(".jsonl")
            && raw.to_ascii_lowercase().contains("claude"))
    {
        source = Some(ForeignSource::Claude);
    }
    // A Codex match wins over a Claude match, matching upstream path inference.
    if raw.contains("/.codex/") || name.starts_with("rollout-") {
        source = Some(ForeignSource::Codex);
    }
    source
}

fn default_root(source: ForeignSource) -> PathBuf {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default();
    match source {
        ForeignSource::Claude => {
            let override_root = std::env::var("CLAUDE_CONFIG_DIR")
                .ok()
                .filter(|value| !value.trim().is_empty());
            let base = override_root
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            base.join("projects")
        }
        ForeignSource::Codex => {
            let override_root = std::env::var("CODEX_HOME")
                .ok()
                .filter(|value| !value.trim().is_empty());
            let base = override_root
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            base.join("sessions")
        }
    }
}

fn collect_files(dir: &Path, recursive: bool, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if metadata.is_dir() {
            if recursive {
                collect_files(&path, recursive, out);
            }
        } else if metadata.is_file() {
            out.push(path);
        }
    }
}

fn walk_source(source: ForeignSource) -> Vec<(PathBuf, SystemTime)> {
    let root = default_root(source);
    let mut files = Vec::new();
    match source {
        ForeignSource::Claude => {
            // projects/*/*.jsonl: one level of project directories under the root.
            if let Ok(projects) = fs::read_dir(&root) {
                for project in projects.flatten() {
                    let project_dir = project.path();
                    if project_dir.is_dir() {
                        if let Ok(entries) = fs::read_dir(&project_dir) {
                            for entry in entries.flatten() {
                                let path = entry.path();
                                if path.extension().and_then(|ext| ext.to_str()) == Some("jsonl")
                                    && path.is_file()
                                {
                                    files.push(path);
                                }
                            }
                        }
                    }
                }
            }
        }
        ForeignSource::Codex => {
            collect_files(&root, true, &mut files);
            files.retain(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            });
        }
    }
    let mut with_times: Vec<(PathBuf, SystemTime)> = files
        .into_iter()
        .filter_map(|path| {
            let metadata = fs::metadata(&path).ok()?;
            Some((path, metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH)))
        })
        .collect();
    with_times.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    with_times
}

pub fn gather_foreign_sessions(
    source: Option<ForeignSource>,
    limit: usize,
) -> Vec<ForeignSessionFile> {
    let sources: Vec<ForeignSource> = match source {
        Some(source) => vec![source],
        None => vec![ForeignSource::Claude, ForeignSource::Codex],
    };
    let mut sessions = Vec::new();
    for source in sources {
        for (path, mtime) in walk_source(source) {
            let parsed = match source {
                ForeignSource::Claude => parse_claude_session(&path),
                ForeignSource::Codex => parse_codex_session(&path),
            };
            if parsed.turns.is_empty() {
                continue;
            }
            sessions.push(ForeignSessionFile {
                source,
                path,
                mtime,
                title_guess: parsed.title_guess,
                turn_count: parsed.turns.len(),
            });
        }
    }
    sessions.sort_by_key(|session| std::cmp::Reverse(session.mtime));
    if limit > 0 {
        sessions.truncate(limit);
    }
    sessions
}

fn render_listing(sessions: &[ForeignSessionFile]) -> String {
    let mut out = String::from("Foreign sessions (newest first):\n");
    for (index, session) in sessions.iter().enumerate() {
        let title = session
            .title_guess
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| truncate_chars(value, TITLE_MAX))
            .unwrap_or_else(|| {
                session
                    .path
                    .file_stem()
                    .map(|stem| stem.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
        out.push_str(&format!(
            "  {:>2}. {}  [{}] {}  [{} turns]\n",
            index + 1,
            session.source.label(),
            session.source.as_str(),
            title,
            session.turn_count
        ));
    }
    out.push_str(
        "Non-interactive terminal — pass the file path directly:\n  hermex sessions import --from claude|codex <path>\n",
    );
    out
}

/// Import one Claude Code / Codex CLI session into the profile store; returns the new session id.
pub fn import_foreign_session(
    home: &ProfileHome,
    source: ForeignSource,
    path: &Path,
) -> Result<String, AppError> {
    let parsed = parse_foreign_session(source, path)?;
    let store = SessionStore::open(home)?;
    let id = crate::session_rules::mint_session_id(Utc::now());
    let messages: Vec<MessageInput> = parsed
        .turns
        .iter()
        .map(|(role, content)| MessageInput {
            role: role.clone(),
            content: content.clone(),
            created_at: 0,
            tool_name: None,
            tool_call_id: None,
            tool_calls: None,
        })
        .collect();
    store.import_session_messages(&id, None, "", messages, source.as_str(), source.as_str())?;
    let first_user = first_user_line(&parsed.turns).unwrap_or_else(|| {
        path.file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "session".to_owned())
    });
    let title = format!(
        "Imported from {}: {}",
        source.label(),
        truncate_chars(&first_user, TITLE_MAX)
    );
    // Upstream renames after the import because titles are unique; a duplicate title is cosmetic.
    let _ = store.set_title(&id, Some(&title));
    Ok(id)
}

/// `sessions import` CLI entry point.
pub fn sessions_import_command(
    home: &ProfileHome,
    source: Option<ForeignSource>,
    path: Option<PathBuf>,
) -> Result<String, AppError> {
    let (source, path) = match path {
        Some(path) => {
            if !path.exists() {
                return Err(AppError::InvalidInput(format!(
                    "Error: file not found: {}",
                    path.display()
                )));
            }
            let source = match source.or_else(|| infer_source(&path)) {
                Some(source) => source,
                None => {
                    return Err(AppError::InvalidInput(
                        "Cannot infer source from path; pass --from claude|codex.".to_owned(),
                    ))
                }
            };
            (source, path)
        }
        None => {
            let sessions = gather_foreign_sessions(source, 25);
            if sessions.is_empty() {
                let where_ = match source {
                    Some(source) => source.label().to_owned(),
                    None => "Claude Code or Codex CLI".to_owned(),
                };
                return Ok(format!("No {where_} sessions found on this machine.\n"));
            }
            // Without an explicit path, print the list like upstream's non-TTY picker;
            // interactive selection is not required for the command to be useful.
            return Ok(render_listing(&sessions));
        }
    };
    let session_id = import_foreign_session(home, source, &path)?;
    Ok(format!(
        "✓ Imported {} session as {session_id}\n  Continue it with:  hermex --resume {session_id}\n",
        source.label()
    ))
}
