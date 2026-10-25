pub mod approval_policy;
pub mod turn;

pub use turn::{
    AgentConfig, AgentError, ApiMode, ProviderMessage, TurnOutcome, TurnRunner, TurnStopReason,
};

use async_trait::async_trait;
use hermes_core::{ChatRequest, ChatResponse, HermesError, Message};

#[async_trait]
pub trait Provider: Send + Sync {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, HermesError>;
}

#[derive(Debug, Clone, Default)]
pub struct EchoProvider;

#[async_trait]
impl Provider for EchoProvider {
    async fn complete(&self, request: ChatRequest) -> Result<ChatResponse, HermesError> {
        let last = request
            .messages
            .last()
            .ok_or_else(|| HermesError::InvalidRequest("messages must not be empty".into()))?;
        Ok(ChatResponse {
            message: Message::assistant(format!("echo: {}", last.content)),
            stop_reason: "stop".into(),
        })
    }
}

#[derive(Debug, Clone)]
pub struct Agent<P> {
    provider: P,
}

impl<P> Agent<P> {
    pub fn new(provider: P) -> Self {
        Self { provider }
    }
}

impl<P: Provider> Agent<P> {
    pub async fn run_turn(&self, prompt: impl Into<String>) -> Result<ChatResponse, HermesError> {
        let request = ChatRequest {
            messages: vec![Message::user(prompt)],
            model: None,
        };
        self.provider.complete(request).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn echo_provider_runs_one_turn() {
        let response = Agent::new(EchoProvider).run_turn("hello").await.unwrap();
        assert_eq!(response.message.content, "echo: hello");
        assert_eq!(response.stop_reason, "stop");
    }

    #[tokio::test]
    async fn empty_requests_are_rejected() {
        let result = EchoProvider
            .complete(ChatRequest {
                messages: vec![],
                model: None,
            })
            .await;
        assert!(matches!(result, Err(HermesError::InvalidRequest(_))));
    }
}
