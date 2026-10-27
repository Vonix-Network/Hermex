use std::fmt;

use serde::{Deserialize, Serialize};

use crate::provider_wire::{Extensions, JsonValue};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolEventPhase {
    Started,
    Delta,
    Finished,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    Text {
        sequence: u64,
        correlation_id: String,
        text: String,
        #[serde(default, flatten, skip_serializing_if = "Extensions::is_empty")]
        extensions: Extensions,
    },
    Tool {
        sequence: u64,
        correlation_id: String,
        tool_call_id: String,
        tool_name: String,
        phase: ToolEventPhase,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<JsonValue>,
        #[serde(default, flatten, skip_serializing_if = "Extensions::is_empty")]
        extensions: Extensions,
    },
    Progress {
        sequence: u64,
        correlation_id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u64>,
        #[serde(default, flatten, skip_serializing_if = "Extensions::is_empty")]
        extensions: Extensions,
    },
    Stop {
        sequence: u64,
        correlation_id: String,
        reason: String,
        #[serde(default, flatten, skip_serializing_if = "Extensions::is_empty")]
        extensions: Extensions,
    },
    Error {
        sequence: u64,
        correlation_id: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retryable: Option<bool>,
        #[serde(default, flatten, skip_serializing_if = "Extensions::is_empty")]
        extensions: Extensions,
    },
}

impl StreamEvent {
    pub fn sequence(&self) -> u64 {
        match self {
            Self::Text { sequence, .. }
            | Self::Tool { sequence, .. }
            | Self::Progress { sequence, .. }
            | Self::Stop { sequence, .. }
            | Self::Error { sequence, .. } => *sequence,
        }
    }

    pub fn correlation_id(&self) -> &str {
        match self {
            Self::Text { correlation_id, .. }
            | Self::Tool { correlation_id, .. }
            | Self::Progress { correlation_id, .. }
            | Self::Stop { correlation_id, .. }
            | Self::Error { correlation_id, .. } => correlation_id,
        }
    }

    pub fn set_sequence_for_test(&mut self, sequence: u64) {
        match self {
            Self::Text {
                sequence: current, ..
            }
            | Self::Tool {
                sequence: current, ..
            }
            | Self::Progress {
                sequence: current, ..
            }
            | Self::Stop {
                sequence: current, ..
            }
            | Self::Error {
                sequence: current, ..
            } => *current = sequence,
        }
    }

    pub fn is_terminal(&self) -> bool {
        matches!(self, Self::Stop { .. } | Self::Error { .. })
    }
}

#[derive(Debug, Clone)]
pub struct StreamEventBuilder {
    correlation_id: String,
    next_sequence: u64,
}

impl StreamEventBuilder {
    pub fn new(correlation_id: impl Into<String>) -> Result<Self, StreamEventError> {
        let correlation_id = correlation_id.into();
        if correlation_id.trim().is_empty() {
            return Err(StreamEventError::Invalid(
                "correlation_id must not be empty".to_string(),
            ));
        }
        Ok(Self {
            correlation_id,
            next_sequence: 0,
        })
    }

    fn sequence(&mut self) -> u64 {
        let sequence = self.next_sequence;
        self.next_sequence = self.next_sequence.saturating_add(1);
        sequence
    }

    pub fn text(&mut self, text: impl Into<String>) -> StreamEvent {
        StreamEvent::Text {
            sequence: self.sequence(),
            correlation_id: self.correlation_id.clone(),
            text: text.into(),
            extensions: Extensions::new(),
        }
    }

    pub fn tool(
        &mut self,
        tool_call_id: impl Into<String>,
        tool_name: impl Into<String>,
        phase: ToolEventPhase,
        data: Option<JsonValue>,
    ) -> StreamEvent {
        StreamEvent::Tool {
            sequence: self.sequence(),
            correlation_id: self.correlation_id.clone(),
            tool_call_id: tool_call_id.into(),
            tool_name: tool_name.into(),
            phase,
            data,
            extensions: Extensions::new(),
        }
    }

    pub fn progress(
        &mut self,
        message: impl Into<String>,
        completed: Option<u64>,
        total: Option<u64>,
    ) -> StreamEvent {
        StreamEvent::Progress {
            sequence: self.sequence(),
            correlation_id: self.correlation_id.clone(),
            message: message.into(),
            completed,
            total,
            extensions: Extensions::new(),
        }
    }

    pub fn stop(&mut self, reason: impl Into<String>) -> StreamEvent {
        StreamEvent::Stop {
            sequence: self.sequence(),
            correlation_id: self.correlation_id.clone(),
            reason: reason.into(),
            extensions: Extensions::new(),
        }
    }

    pub fn error(&mut self, message: impl Into<String>) -> StreamEvent {
        StreamEvent::Error {
            sequence: self.sequence(),
            correlation_id: self.correlation_id.clone(),
            message: message.into(),
            code: None,
            retryable: None,
            extensions: Extensions::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEventError {
    Invalid(String),
}

impl fmt::Display for StreamEventError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(message) => write!(formatter, "invalid stream event sequence: {message}"),
        }
    }
}

impl std::error::Error for StreamEventError {}

pub fn validate_event_order(events: &[StreamEvent]) -> Result<(), StreamEventError> {
    let Some(first) = events.first() else {
        return Ok(());
    };
    if first.sequence() != 0 {
        return Err(StreamEventError::Invalid(
            "sequence must start at zero".to_string(),
        ));
    }
    if first.correlation_id().trim().is_empty() {
        return Err(StreamEventError::Invalid(
            "correlation_id must not be empty".to_string(),
        ));
    }

    let correlation_id = first.correlation_id();
    let mut terminal_seen = false;
    for (expected_sequence, event) in events.iter().enumerate() {
        if event.sequence() != expected_sequence as u64 {
            return Err(StreamEventError::Invalid(format!(
                "expected sequence {}, got {}",
                expected_sequence,
                event.sequence()
            )));
        }
        if event.correlation_id() != correlation_id {
            return Err(StreamEventError::Invalid(
                "all events in a sequence must share correlation_id".to_string(),
            ));
        }
        if terminal_seen {
            return Err(StreamEventError::Invalid(
                "no event may follow a terminal stop or error".to_string(),
            ));
        }
        if let StreamEvent::Tool {
            tool_call_id,
            tool_name,
            phase,
            ..
        } = event
        {
            if tool_call_id.trim().is_empty() || tool_name.trim().is_empty() {
                return Err(StreamEventError::Invalid(
                    "tool events require tool_call_id and tool_name".to_string(),
                ));
            }
            if matches!(phase, ToolEventPhase::Finished) && tool_call_id.trim().is_empty() {
                return Err(StreamEventError::Invalid(
                    "finished tool events require tool_call_id".to_string(),
                ));
            }
        }
        terminal_seen = event.is_terminal();
    }
    Ok(())
}
