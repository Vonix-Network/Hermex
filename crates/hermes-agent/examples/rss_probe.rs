// Temporary measurement harness: run N concurrent in-process agent turns and
// report peak RSS. Uses the real provider/tools/agent crates, no network.
//
// Place in crates/hermes-agent/examples/ temporarily; delete after measuring.

use async_trait::async_trait;
use hermes_agent::{AgentConfig, TurnRunner};
use hermes_core::tool_contract::{ToolCall, ToolDefinition, ToolResult};
use hermes_provider::{ChatProvider, ProviderCallError};
use hermes_tools::{Tool, ToolContext, ToolRegistry};
use hermes_transport::provider_wire::{
    ApiMode, JsonValue, ProviderMessage, ProviderRequest, ProviderResponse, ProviderToolCall,
};
use std::sync::Arc;
use std::time::Duration;

struct ScriptedProvider {
    n: std::sync::atomic::AtomicUsize,
}
#[async_trait]
impl ChatProvider for ScriptedProvider {
    fn route_name(&self) -> String {
        "rss-probe".into()
    }
    async fn complete(&self, _req: ProviderRequest) -> Result<ProviderResponse, ProviderCallError> {
        let n = self.n.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n.is_multiple_of(2) {
            Ok(ProviderResponse::success(
                ApiMode::ChatCompletions,
                "probe",
                vec![ProviderMessage::assistant_with_tool_calls(vec![
                    ProviderToolCall::new("c", "noop", JsonValue::Null),
                ])],
            ))
        } else {
            Ok(ProviderResponse::success(
                ApiMode::ChatCompletions,
                "probe",
                vec![ProviderMessage::assistant("done")],
            ))
        }
    }
}

struct NoopTool;
#[async_trait]
impl Tool for NoopTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new("noop", "noop", serde_json::json!({"type":"object"})).unwrap()
    }
    async fn execute(
        &self,
        call: &ToolCall,
        _ctx: &ToolContext,
    ) -> Result<ToolResult, hermes_tools::ToolDispatchError> {
        ToolResult::success(call.id.clone(), "ok", Default::default()).map_err(|e| {
            hermes_tools::ToolDispatchError::Execution {
                tool: "noop".into(),
                message: e.to_string(),
            }
        })
    }
}

fn rss_mb() -> f64 {
    // Windows: read working set via wmic-free approach using sysinfo-less proc read.
    // Fall back to 0 if unavailable.
    std::fs::read_to_string("/proc/self/statm")
        .ok()
        .and_then(|s| {
            s.split_whitespace()
                .nth(1)
                .and_then(|p| p.parse::<f64>().ok())
        })
        .map(|pages| pages * 4096.0 / 1_048_576.0)
        .unwrap_or_else(|| {
            // Windows path
            let out = std::process::Command::new("powershell")
                .args([
                    "-NoProfile",
                    "-Command",
                    &format!("(Get-Process -Id {}).WorkingSet64", std::process::id()),
                ])
                .output()
                .ok();
            out.and_then(|o| {
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .parse::<f64>()
                    .ok()
            })
            .map(|b| b / 1_048_576.0)
            .unwrap_or(0.0)
        })
}

#[tokio::main]
async fn main() {
    let agents: usize = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(10);
    let turns: usize = std::env::args()
        .nth(2)
        .and_then(|s| s.parse().ok())
        .unwrap_or(50);

    println!("baseline RSS MB: {:.1}", rss_mb());

    let mut registry = ToolRegistry::new();
    registry.register(Box::new(NoopTool));
    let registry = Arc::new(registry);
    let ctx = ToolContext {
        workspace: std::env::temp_dir(),
        timeout: Duration::from_secs(5),
        write_allowed: false,
    };

    let mut handles = Vec::new();
    for a in 0..agents {
        let reg = registry.clone();
        let ctx = ctx.clone();
        handles.push(tokio::spawn(async move {
            let provider = Arc::new(ScriptedProvider {
                n: std::sync::atomic::AtomicUsize::new(0),
            });
            let cfg = AgentConfig {
                system_prompt: "probe".into(),
                max_iterations: 8,
                max_tool_calls: 16,
                max_turn_duration: Duration::from_secs(30),
                model: "probe".into(),
                api_mode: ApiMode::ChatCompletions,
            };
            let runner = TurnRunner::new(provider, reg, ctx, cfg);
            let mut transcript: Vec<ProviderMessage> = Vec::new();
            for t in 0..turns {
                let _ = runner
                    .run_turn(&mut transcript, format!("turn {t} for agent {a}"))
                    .await;
            }
            transcript.len()
        }));
    }

    let mut total = 0usize;
    for h in handles {
        total += h.await.unwrap_or(0);
    }

    println!("agents={agents} turns_each={turns} transcript_msgs_retained={total}");
    println!("after RSS MB: {:.1}", rss_mb());
}
