use crate::ToolDispatchError;
use hermes_core::tool_contract::{ResultMetadata, ToolError, ToolResult, MAX_TEXT_CHARS};

pub(crate) fn invalid(tool: &str, message: impl Into<String>) -> ToolDispatchError {
    ToolDispatchError::InvalidArguments {
        tool: tool.to_string(),
        message: clamp_message(message.into()),
    }
}

pub(crate) fn execution(tool: &str, message: impl Into<String>) -> ToolDispatchError {
    ToolDispatchError::Execution {
        tool: tool.to_string(),
        message: clamp_message(message.into()),
    }
}

pub(crate) fn success(
    tool: &str,
    call_id: &str,
    content: impl Into<String>,
    mut metadata: ResultMetadata,
) -> Result<ToolResult, ToolDispatchError> {
    let content = content.into();
    let original_chars = content.chars().count();
    let (content, cut) = clamp_text(content, MAX_TEXT_CHARS);
    if cut {
        metadata.truncated = true;
        metadata.original_chars = Some(original_chars);
    }
    ToolResult::success(call_id, content, metadata)
        .map_err(|error| execution(tool, error.to_string()))
}

pub(crate) fn failure(
    tool: &str,
    call_id: &str,
    code: &str,
    message: impl Into<String>,
    retryable: bool,
    metadata: ResultMetadata,
) -> Result<ToolResult, ToolDispatchError> {
    let (message, _) = clamp_text(message.into(), MAX_TEXT_CHARS);
    let error = ToolError::new(code, message, retryable)
        .map_err(|error| execution(tool, error.to_string()))?;
    ToolResult::failure(call_id, error, metadata)
        .map_err(|error| execution(tool, error.to_string()))
}

pub(crate) fn io_failure(
    tool: &str,
    call_id: &str,
    code: &str,
    error: &std::io::Error,
) -> Result<ToolResult, ToolDispatchError> {
    failure(
        tool,
        call_id,
        code,
        error.to_string(),
        false,
        ResultMetadata::default(),
    )
}

fn clamp_message(message: String) -> String {
    clamp_text(message, 2_000).0
}

fn clamp_text(text: String, limit: usize) -> (String, bool) {
    let count = text.chars().count();
    if count <= limit {
        (text, false)
    } else {
        (text.chars().take(limit).collect(), true)
    }
}
