use crate::args::Arguments;
use crate::jail;
use crate::outcome::{failure, success};
use crate::runtime::block_on;
use crate::ToolContext;
use crate::{Tool, ToolDispatchError};
use async_trait::async_trait;
use hermes_core::tool_contract::{ResultMetadata, ToolCall, ToolDefinition, ToolResult};
use serde_json::json;
use std::io;
use std::time::Instant;

const TOOL: &str = "list_dir";
const MAX_ENTRIES: usize = 1_000;

pub struct ListDirTool;

#[async_trait]
impl Tool for ListDirTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            TOOL,
            "List one directory inside the workspace. Each entry is `d <name>` or `f <name> <bytes>`. At most 1000 entries are returned.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "path": {"type": "string", "description": "Directory path inside the workspace. Defaults to `.`"}
                }
            }),
        )
        .expect("list_dir definition is valid")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let call_id = call.id.clone();
        let arguments = call.arguments.clone();
        let workspace = ctx.workspace.clone();
        block_on(TOOL, move || list_dir(&call_id, &arguments, &workspace)).await
    }
}

fn list_dir(
    call_id: &str,
    arguments: &serde_json::Value,
    workspace: &std::path::Path,
) -> Result<ToolResult, ToolDispatchError> {
    let args = Arguments::parse(TOOL, arguments)?;
    args.reject_unknown(TOOL, &["path"])?;
    let requested = args
        .optional_str(TOOL, "path")?
        .unwrap_or_else(|| ".".to_string());
    let resolved =
        jail::resolve(workspace, &requested).map_err(|error| jail::map_resolve(TOOL, error))?;
    let started = Instant::now();
    let read = match std::fs::read_dir(&resolved.path) {
        Ok(read) => read,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return failure(
                TOOL,
                call_id,
                "not_found",
                format!("directory not found: {requested}"),
                false,
                ResultMetadata::default(),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotADirectory => {
            return failure(
                TOOL,
                call_id,
                "not_a_directory",
                format!("path is not a directory: {requested}"),
                false,
                ResultMetadata::default(),
            );
        }
        Err(error) => {
            return failure(
                TOOL,
                call_id,
                "io_error",
                error.to_string(),
                false,
                ResultMetadata::default(),
            );
        }
    };

    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in read {
        if entries.len() == MAX_ENTRIES {
            truncated = true;
            break;
        }
        let entry = entry.map_err(|error| crate::outcome::execution(TOOL, error.to_string()))?;
        let name = entry.file_name();
        let name = name.to_string_lossy().replace(['\r', '\n'], " ");
        // symlink_metadata does not follow links, so a symlink to the outside
        // cannot turn into a stat of that target.
        let meta = std::fs::symlink_metadata(entry.path())
            .map_err(|error| crate::outcome::execution(TOOL, error.to_string()))?;
        let file_type = meta.file_type();
        let line = if file_type.is_symlink() || !file_type.is_dir() {
            format!("f {name} {}", meta.len())
        } else {
            format!("d {name}")
        };
        entries.push(line);
    }
    entries.sort_by(|left, right| {
        let left_name = left.split_once(' ').map(|(_, name)| name).unwrap_or(left);
        let right_name = right.split_once(' ').map(|(_, name)| name).unwrap_or(right);
        left_name
            .to_lowercase()
            .cmp(&right_name.to_lowercase())
            .then_with(|| left.cmp(right))
    });
    if truncated {
        entries.push(format!("[truncated] showing {MAX_ENTRIES} entries"));
    }
    let content = entries.join("\n");
    let mut metadata = ResultMetadata {
        content_type: Some("text/plain".into()),
        truncated,
        duration_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        ..ResultMetadata::default()
    };
    metadata.extensions.insert(
        "returned_entries".into(),
        json!(if truncated {
            MAX_ENTRIES
        } else {
            entries.len()
        }),
    );
    success(TOOL, call_id, content, metadata)
}
