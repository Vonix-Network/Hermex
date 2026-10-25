use crate::args::Arguments;
use crate::jail;
use crate::outcome::{self, failure, invalid, success};
use crate::ToolContext;
use crate::{Tool, ToolDispatchError};
use async_trait::async_trait;
use hermes_core::tool_contract::{
    ResultMetadata, ToolCall, ToolDefinition, ToolResult, MAX_TEXT_CHARS,
};
use serde_json::json;
use std::io::{self, BufRead, BufReader};
use std::time::Instant;

const TOOL: &str = "read_file";
const DEFAULT_OFFSET: i64 = 1;
const DEFAULT_LIMIT: i64 = 2_000;
const MAX_LIMIT: usize = 100_000;
const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 64 * 1024;

pub struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            TOOL,
            "Read a UTF-8 text file inside the workspace. Lines are returned as `<n>|<line>`. `total_lines` is the number of lines in the file.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path"],
                "properties": {
                    "path": {"type": "string", "description": "File path inside the workspace"},
                    "offset": {"type": "integer", "minimum": 1, "default": DEFAULT_OFFSET, "description": "1-based first line to return"},
                    "limit": {"type": "integer", "minimum": 1, "default": DEFAULT_LIMIT, "description": "Maximum number of lines to return"}
                }
            }),
        )
        .expect("read_file definition is valid")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let call_id = call.id.clone();
        let arguments = call.arguments.clone();
        let workspace = ctx.workspace.clone();
        crate::runtime::block_on(TOOL, move || read_file(&call_id, &arguments, &workspace)).await
    }
}

fn read_file(
    call_id: &str,
    arguments: &serde_json::Value,
    workspace: &std::path::Path,
) -> Result<ToolResult, ToolDispatchError> {
    let args = Arguments::parse(TOOL, arguments)?;
    args.reject_unknown(TOOL, &["path", "offset", "limit"])?;
    let requested = args.require_str(TOOL, "path")?;
    let offset = args.optional_i64(TOOL, "offset")?.unwrap_or(DEFAULT_OFFSET);
    let limit = args.optional_i64(TOOL, "limit")?.unwrap_or(DEFAULT_LIMIT);
    if offset <= 0 {
        return Err(invalid(TOOL, "offset must be an integer >= 1"));
    }
    if limit <= 0 {
        return Err(invalid(TOOL, "limit must be an integer >= 1"));
    }
    let offset = u64::try_from(offset).unwrap_or(u64::MAX);
    let limit = usize::try_from(limit).unwrap_or(MAX_LIMIT).min(MAX_LIMIT);

    let resolved =
        jail::resolve(workspace, &requested).map_err(|error| jail::map_resolve(TOOL, error))?;
    let file = match std::fs::File::open(&resolved.path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return failure(
                TOOL,
                call_id,
                "not_found",
                format!("file not found: {requested}"),
                false,
                ResultMetadata::default(),
            );
        }
        Err(error) => return outcome::io_failure(TOOL, call_id, "io_error", &error),
    };
    let metadata = file.metadata().map_err(map_io)?;
    if metadata.is_dir() {
        return failure(
            TOOL,
            call_id,
            "not_a_file",
            format!("path is a directory: {requested}"),
            false,
            ResultMetadata::default(),
        );
    }
    if metadata.len() > MAX_FILE_BYTES {
        return failure(
            TOOL,
            call_id,
            "file_too_large",
            format!(
                "file is {} bytes; the read limit is {MAX_FILE_BYTES}",
                metadata.len()
            ),
            false,
            ResultMetadata {
                bytes: Some(metadata.len()),
                ..ResultMetadata::default()
            },
        );
    }

    let started = Instant::now();
    let mut reader = BufReader::new(file);
    let mut total_lines = 0u64;
    let mut rendered = String::new();
    let mut rendered_chars = 0usize;
    let mut returned = 0usize;
    let mut truncated = false;
    while let Some((line, line_truncated)) =
        read_capped_line(&mut reader, MAX_LINE_BYTES).map_err(map_utf8)?
    {
        total_lines += 1;
        if line_truncated {
            truncated = true;
        }
        if total_lines < offset || returned >= limit {
            continue;
        }
        let piece = format!("{total_lines}|{line}");
        let extra = piece.chars().count() + usize::from(!rendered.is_empty());
        if rendered_chars + extra > MAX_TEXT_CHARS {
            truncated = true;
            continue;
        }
        if !rendered.is_empty() {
            rendered.push('\n');
        }
        rendered.push_str(&piece);
        rendered_chars += extra;
        returned += 1;
    }

    let mut metadata = ResultMetadata {
        content_type: Some("text/plain".into()),
        truncated,
        bytes: Some(metadata.len()),
        duration_ms: Some(duration_ms(started.elapsed())),
        ..ResultMetadata::default()
    };
    metadata
        .extensions
        .insert("total_lines".into(), json!(total_lines));
    success(TOOL, call_id, rendered, metadata)
}

fn map_io(error: io::Error) -> ToolDispatchError {
    outcome::execution(TOOL, error.to_string())
}

fn map_utf8(error: io::Error) -> ToolDispatchError {
    if error.kind() == io::ErrorKind::InvalidData {
        invalid(TOOL, "file is not valid UTF-8")
    } else {
        outcome::execution(TOOL, error.to_string())
    }
}

fn read_capped_line<R: BufRead>(reader: &mut R, cap: usize) -> io::Result<Option<(String, bool)>> {
    let mut stored = Vec::new();
    let mut saw_any = false;
    let mut truncated = false;
    let mut skipping = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            if !saw_any {
                return Ok(None);
            }
            break;
        }
        saw_any = true;
        let newline = available.iter().position(|byte| *byte == b'\n');
        let chunk_end = newline.unwrap_or(available.len());
        let chunk = &available[..chunk_end];
        if !skipping {
            let room = cap.saturating_sub(stored.len());
            if chunk.len() > room {
                stored.extend_from_slice(&chunk[..room]);
                truncated = true;
                skipping = true;
            } else {
                stored.extend_from_slice(chunk);
            }
        } else if !chunk.is_empty() {
            truncated = true;
        }
        let consume = newline.map(|index| index + 1).unwrap_or(available.len());
        reader.consume(consume);
        if newline.is_some() {
            break;
        }
    }
    if stored.last() == Some(&b'\n') {
        stored.pop();
    }
    if stored.last() == Some(&b'\r') {
        stored.pop();
    }
    let text = String::from_utf8(stored)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok(Some((text, truncated)))
}

fn duration_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
