use crate::args::Arguments;
use crate::jail;
use crate::outcome::{self, failure, invalid, success};
use crate::runtime::block_on;
use crate::ToolContext;
use crate::{Tool, ToolDispatchError};
use async_trait::async_trait;
use hermes_core::tool_contract::{ResultMetadata, ToolCall, ToolDefinition, ToolResult};
use serde_json::json;
use std::io;

const TOOL: &str = "write_file";

pub struct WriteFileTool;

#[async_trait]
impl Tool for WriteFileTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            TOOL,
            "Create or replace a UTF-8 file inside the workspace, creating parent directories as needed. Refuses when writes are disabled.",
            json!({
                "type": "object",
                "additionalProperties": false,
                "required": ["path", "content"],
                "properties": {
                    "path": {"type": "string", "description": "File path inside the workspace"},
                    "content": {"type": "string", "description": "UTF-8 contents to write"}
                }
            }),
        )
        .expect("write_file definition is valid")
    }

    async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let call_id = call.id.clone();
        let arguments = call.arguments.clone();
        let workspace = ctx.workspace.clone();
        let write_allowed = ctx.write_allowed;
        block_on(TOOL, move || {
            write_file(&call_id, &arguments, &workspace, write_allowed)
        })
        .await
    }
}

fn write_file(
    call_id: &str,
    arguments: &serde_json::Value,
    workspace: &std::path::Path,
    write_allowed: bool,
) -> Result<ToolResult, ToolDispatchError> {
    let args = Arguments::parse(TOOL, arguments)?;
    args.reject_unknown(TOOL, &["path", "content"])?;
    let requested = args.require_str(TOOL, "path")?;
    let content = args.require_str(TOOL, "content")?;
    // Refuse before path resolution so a disabled write never touches the filesystem.
    if !write_allowed {
        return Err(invalid(
            TOOL,
            "writes are disabled for this context; write_file did not modify anything",
        ));
    }

    let resolved =
        jail::resolve(workspace, &requested).map_err(|error| jail::map_resolve(TOOL, error))?;
    if !jail::is_inside(&resolved.workspace, &resolved.path) {
        return Err(invalid(TOOL, "path escapes the workspace"));
    }
    let Some(parent) = resolved.path.parent() else {
        return Err(invalid(TOOL, "path escapes the workspace"));
    };
    if !jail::is_inside(&resolved.workspace, parent) {
        return Err(invalid(TOOL, "path escapes the workspace"));
    }
    std::fs::create_dir_all(parent).map_err(|error| outcome::execution(TOOL, error.to_string()))?;
    match std::fs::metadata(&resolved.path) {
        Ok(metadata) if metadata.is_dir() => {
            return failure(
                TOOL,
                call_id,
                "not_a_file",
                format!("path is a directory: {requested}"),
                false,
                ResultMetadata::default(),
            );
        }
        Ok(_) | Err(_) => {}
    }
    std::fs::write(&resolved.path, content.as_bytes()).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => {
            outcome::execution(TOOL, format!("parent directory is missing: {requested}"))
        }
        _ => outcome::execution(TOOL, error.to_string()),
    })?;
    success(
        TOOL,
        call_id,
        format!("wrote {} bytes to {requested}", content.len()),
        ResultMetadata {
            content_type: Some("text/plain".into()),
            bytes: Some(content.len() as u64),
            ..ResultMetadata::default()
        },
    )
}
