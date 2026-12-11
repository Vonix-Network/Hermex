use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::SessionStore;
use crate::provider::{provider_for, CompletionRequest, ProviderRoute};

pub struct Agent {
    home: ProfileHome,
    route: ProviderRoute,
    store: SessionStore,
}

impl Agent {
    pub fn open(home: ProfileHome, route: ProviderRoute) -> Result<Self, AppError> {
        let store = SessionStore::open(&home)?;
        Ok(Self { home, route, store })
    }

    pub fn chat(
        &self,
        message: &str,
        session_id: Option<&str>,
        title: Option<&str>,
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
        let provider = provider_for(&self.route)?;
        let response = provider
            .complete(&CompletionRequest {
                user_message: message,
            })?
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
}
