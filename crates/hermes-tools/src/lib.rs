//! Tool execution lane for the Rust port.
//!
//! Every tool call the model emits is dispatched through [`ToolRegistry`]. The
//! registry is the single effect boundary: nothing reaches the filesystem or a
//! subprocess without passing an approved [`ToolContext`].

use async_trait::async_trait;
use hermes_core::tool_contract::{ToolCall, ToolDefinition, ToolResult};
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ToolDispatchError {
    #[error("unknown tool '{0}'")]
    UnknownTool(String),
    #[error("tool '{tool}' rejected its arguments: {message}")]
    InvalidArguments { tool: String, message: String },
    #[error("tool '{tool}' failed: {message}")]
    Execution { tool: String, message: String },
}

/// Everything a tool is allowed to read. Deliberately small and explicit.
#[derive(Debug, Clone)]
pub struct ToolContext {
    /// Root the tool may read and write inside. Nothing outside is reachable.
    pub workspace: PathBuf,
    /// Hard ceiling for a single tool invocation.
    pub timeout: Duration,
    /// When false, mutating tools must refuse before touching anything.
    pub write_allowed: bool,
}

impl Default for ToolContext {
    fn default() -> Self {
        Self {
            workspace: PathBuf::from("."),
            timeout: Duration::from_secs(30),
            write_allowed: false,
        }
    }
}

/// One callable tool. Implementations must be side-effect free on construction.
#[async_trait]
pub trait Tool: Send + Sync {
    /// The provider-facing definition advertised to the model.
    fn definition(&self) -> ToolDefinition;

    /// Execute one call. Returning `Err` yields a structured tool error, not a panic.
    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolResult, ToolDispatchError>;
}

/// Ordered collection of available tools.
pub struct ToolRegistry {
    tools: Vec<Box<dyn Tool>>,
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self { tools: Vec::new() }
    }

    /// Number of registered tools.
    pub fn len(&self) -> usize {
        self.tools.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }
}