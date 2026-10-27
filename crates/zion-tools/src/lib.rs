//! Tool execution lane for the Rust port.
//!
//! Every tool call the model emits is dispatched through [`ToolRegistry`]. The
//! registry is the single effect boundary: nothing reaches the filesystem or a
//! subprocess without passing an approved [`ToolContext`].

mod args;
pub mod catalog;
mod exec;
mod jail;
mod list_dir;
mod outcome;
mod read_file;
mod runtime;
mod shell;
mod winutil;
pub mod workspace;
mod write_file;

use async_trait::async_trait;
use std::path::PathBuf;
use std::time::Duration;
use thiserror::Error;
use zion_core::tool_contract::{ToolCall, ToolDefinition, ToolResult};

pub use exec::ExecTool;
pub use list_dir::ListDirTool;
pub use read_file::ReadFileTool;
pub use shell::ExecShell;
pub use write_file::WriteFileTool;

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
    async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError>;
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

    /// Register `tool`. A later registration with the same name replaces the earlier one.
    pub fn register(&mut self, tool: Box<dyn Tool>) {
        let name = tool.definition().name;
        if let Some(existing) = self
            .tools
            .iter_mut()
            .find(|candidate| candidate.definition().name == name)
        {
            *existing = tool;
            return;
        }
        self.tools.push(tool);
    }

    /// Provider-facing definitions in registration order.
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        self.tools.iter().map(|tool| tool.definition()).collect()
    }

    /// Dispatch `call` by tool name. An unknown name is [`ToolDispatchError::UnknownTool`].
    pub async fn execute(
        &self,
        call: &ToolCall,
        ctx: &ToolContext,
    ) -> Result<ToolResult, ToolDispatchError> {
        let tool = self
            .tools
            .iter()
            .find(|candidate| candidate.definition().name == call.name);
        match tool {
            Some(tool) => tool.execute(call, ctx).await,
            None => Err(ToolDispatchError::UnknownTool(call.name.clone())),
        }
    }
}

/// The four built-in tools: `read_file`, `write_file`, `list_dir`, and `exec`.
///
/// `shell` is stored on the exec tool. `execute` does not choose a shell itself.
pub fn standard_registry(shell: ExecShell) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(Box::new(ReadFileTool));
    registry.register(Box::new(WriteFileTool));
    registry.register(Box::new(ListDirTool));
    registry.register(Box::new(ExecTool::new(shell)));
    registry
}

#[cfg(test)]
mod tests;
