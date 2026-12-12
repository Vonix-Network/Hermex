use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::provider::{
    default_provider_registry, CompletionMode, ProviderRegistry, ProviderRequest, ProviderRoute,
};

pub struct Agent {
    home: ProfileHome,
    route: ProviderRoute,
    registry: ProviderRegistry,
    store: SessionStore,
}

impl Agent {
    pub fn open(home: ProfileHome, route: ProviderRoute) -> Result<Self, AppError> {
        Self::open_with_registry(home, route, default_provider_registry())
    }

    pub fn open_with_registry(
        home: ProfileHome,
        route: ProviderRoute,
        registry: ProviderRegistry,
    ) -> Result<Self, AppError> {
        let store = SessionStore::open(&home)?;
        Ok(Self {
            home,
            route,
            registry,
            store,
        })
    }

    pub fn chat(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
    ) -> Result<(String, String), AppError> {
        self.chat_with_mode(message, session_id, title, CompletionMode::NonStreaming)
    }

    pub fn chat_with_mode(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
        mode: CompletionMode,
    ) -> Result<(String, String), AppError> {
        if message.trim().is_empty() {
            return Err(AppError::InvalidInput("query must not be empty".into()));
        }
        let session = match session_id {
            Some(value) if !value.trim().is_empty() => value.to_owned(),
            _ => self
                .store
                .create_session(&self.home.name, &self.route.model, title)?,
        };
        self.store.append_message(&session, "user", message)?;
        let provider = self.registry.resolve(&self.route)?;
        let response = provider
            .execute(&ProviderRequest {
                model: &self.route.model,
                user_message: message,
                mode,
            })
            .map_err(AppError::from)?
            .content;
        self.store
            .append_message(&session, "assistant", &response)?;
        Ok((session, response))
    }

    pub fn sessions(
        &self,
        limit: u32,
    ) -> Result<Vec<crate::persistence::SessionSummary>, AppError> {
        self.store.list(limit)
    }

    pub fn resume(&self, session_id: &str) -> Result<crate::persistence::SessionResume, AppError> {
        self.store.resume(session_id)
    }
}

#[cfg(test)]
mod tests {
    use super::Agent;
    use crate::home::ProfileHome;
    use crate::provider::{CompletionMode, ProviderRoute};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn unsupported_streaming_does_not_append_assistant_output() {
        let suffix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "hermes-agent-provider-test-{}-{suffix}",
            std::process::id()
        ));
        let home =
            ProfileHome::resolve_from(Some("runtime"), Some(root.clone().into_os_string()), None)
                .unwrap();
        let agent = Agent::open(
            home,
            ProviderRoute {
                provider: "mock".into(),
                model: "mock".into(),
                base_url: None,
            },
        )
        .unwrap();

        let error = agent
            .chat_with_mode("hello", None, None, CompletionMode::Streaming)
            .unwrap_err();

        assert!(error.to_string().contains("streaming"));
        assert_eq!(agent.sessions(10).unwrap()[0].message_count, 1);
        fs::remove_dir_all(root).unwrap();
    }
}
