//! In-memory transcripts.
//!
//! The map and each transcript are capped so a long-running process cannot
//! grow without a limit. Eviction drops the oldest session id. Transcript
//! trimming keeps a leading system message when one exists, then drops the
//! oldest remaining messages until the count, the byte size, and the provider
//! transcript rules all hold.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use hermes_transport::provider_wire::{validate_message_transcript, MessageRole, ProviderMessage};
use tokio::sync::Mutex;

/// Oldest sessions are evicted past this many ids.
pub(crate) const MAX_SESSIONS: usize = 100;
/// Messages kept per session, including a leading system message.
pub(crate) const MAX_TRANSCRIPT_MESSAGES: usize = 64;
/// Serialized transcript ceiling per session.
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;

pub(crate) struct SessionSlot {
    pub(crate) messages: Mutex<Vec<ProviderMessage>>,
}

pub(crate) struct Sessions {
    max_sessions: usize,
    order: VecDeque<String>,
    map: HashMap<String, Arc<SessionSlot>>,
}

impl Sessions {
    pub(crate) fn production() -> Self {
        Self {
            max_sessions: MAX_SESSIONS,
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }

    #[cfg(test)]
    fn contains(&self, id: &str) -> bool {
        self.map.contains_key(id)
    }

    /// Return the existing slot or insert a new one, evicting the oldest id
    /// when the map is already at the cap.
    pub(crate) fn open(&mut self, requested: Option<&str>) -> (String, Arc<SessionSlot>) {
        if let Some(id) = requested.map(str::trim).filter(|id| !id.is_empty()) {
            if let Some(slot) = self.map.get(id) {
                return (id.to_string(), Arc::clone(slot));
            }
            let owned = id.to_string();
            let slot = self.insert(owned.clone());
            return (owned, slot);
        }
        let id = hermes_core::new_id();
        let slot = self.insert(id.clone());
        (id, slot)
    }

    fn insert(&mut self, id: String) -> Arc<SessionSlot> {
        while self.map.len() >= self.max_sessions {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.map.remove(&oldest);
        }
        let slot = Arc::new(SessionSlot {
            messages: Mutex::new(Vec::new()),
        });
        self.order.push_back(id.clone());
        self.map.insert(id, Arc::clone(&slot));
        slot
    }
}

pub(crate) fn bound_transcript(messages: &mut Vec<ProviderMessage>) {
    trim_message_count(messages, MAX_TRANSCRIPT_MESSAGES);
    repair_transcript(messages);
    trim_byte_size(messages);
    repair_transcript(messages);
}

fn trim_message_count(messages: &mut Vec<ProviderMessage>, max_messages: usize) {
    if max_messages == 0 {
        messages.clear();
        return;
    }
    let keep_system = messages
        .first()
        .is_some_and(|message| message.role == MessageRole::System);
    let rest_budget = max_messages - usize::from(keep_system);
    let start = usize::from(keep_system);
    if messages.len().saturating_sub(start) > rest_budget {
        let drop_count = messages.len() - start - rest_budget;
        messages.drain(start..start + drop_count);
    }
}

fn trim_byte_size(messages: &mut Vec<ProviderMessage>) {
    while messages.len() > 1 && transcript_bytes(messages) > MAX_TRANSCRIPT_BYTES {
        let index = if messages[0].role == MessageRole::System {
            1
        } else {
            0
        };
        messages.remove(index);
    }
    if transcript_bytes(messages) > MAX_TRANSCRIPT_BYTES {
        messages.clear();
    }
}

fn repair_transcript(messages: &mut Vec<ProviderMessage>) {
    while messages.len() > 1 && validate_message_transcript(messages).is_err() {
        let index = if messages[0].role == MessageRole::System {
            1
        } else {
            0
        };
        messages.remove(index);
    }
    if validate_message_transcript(messages).is_err() {
        messages.clear();
    }
}

fn transcript_bytes(messages: &[ProviderMessage]) -> usize {
    serde_json::to_vec(messages)
        .map(|bytes| bytes.len())
        .unwrap_or(usize::MAX)
}

impl Sessions {
    /// Every live session id with its transcript length, oldest first.
    ///
    /// Read-only: the console uses this to show what exists, never to infer what
    /// a session contains.
    pub(crate) fn snapshot(&self) -> Vec<(String, usize)> {
        let mut out = Vec::with_capacity(self.order.len());
        for id in &self.order {
            if let Some(slot) = self.map.get(id) {
                let len = slot
                    .messages
                    .try_lock()
                    .map(|guard| guard.len())
                    .unwrap_or(0);
                out.push((id.clone(), len));
            }
        }
        out
    }

    /// The configured session cap.
    pub(crate) fn capacity(&self) -> usize {
        self.max_sessions
    }

    /// Remove one session. Returns whether it existed.
    pub(crate) fn remove(&mut self, id: &str) -> bool {
        let existed = self.map.remove(id).is_some();
        if existed {
            self.order.retain(|existing| existing != id);
        }
        existed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_transport::provider_wire::{JsonValue, ProviderToolCall, ProviderToolResult};

    #[test]
    fn exceeding_the_session_cap_does_not_grow_the_map() {
        let mut sessions = Sessions::production();
        let extra = 50;
        for index in 0..MAX_SESSIONS + extra {
            sessions.open(Some(&format!("session-{index}")));
        }
        assert_eq!(sessions.len(), MAX_SESSIONS);
        assert_eq!(sessions.order.len(), MAX_SESSIONS);
        assert!(!sessions.contains("session-0"));
        assert!(!sessions.contains(&format!("session-{}", extra - 1)));
        assert!(sessions.contains(&format!("session-{extra}")));
        assert!(sessions.contains(&format!("session-{}", MAX_SESSIONS + extra - 1)));
    }

    #[test]
    fn reopening_an_existing_session_does_not_grow_the_map() {
        let mut sessions = Sessions::production();
        for index in 0..MAX_SESSIONS {
            sessions.open(Some(&format!("session-{index}")));
        }
        sessions.open(Some("session-0"));
        assert_eq!(sessions.len(), MAX_SESSIONS);
        assert!(sessions.contains("session-0"));
    }

    #[test]
    fn transcript_length_is_capped_and_stays_valid() {
        let mut messages = vec![ProviderMessage::system("system")];
        for index in 0..80 {
            messages.push(ProviderMessage::user(format!("user-{index}")));
            messages.push(ProviderMessage::assistant(format!("assistant-{index}")));
        }
        let before = messages.len();
        assert!(before > MAX_TRANSCRIPT_MESSAGES);
        bound_transcript(&mut messages);
        assert!(messages.len() <= MAX_TRANSCRIPT_MESSAGES);
        assert!(transcript_bytes(&messages) <= MAX_TRANSCRIPT_BYTES);
        assert_eq!(messages[0].role, MessageRole::System);
        validate_message_transcript(&messages).expect("capped transcript stays valid");
        assert_eq!(
            messages.last().expect("tail").content,
            JsonValue::String("assistant-79".into())
        );
    }

    #[test]
    fn trimming_drops_orphaned_tool_results() {
        let mut messages = vec![
            ProviderMessage::system("system"),
            ProviderMessage::user("keep-me"),
            ProviderMessage::assistant_with_tool_calls(vec![ProviderToolCall::new(
                "call-1",
                "read_file",
                JsonValue::Object(Default::default()),
            )]),
            ProviderToolResult::new("call-1", JsonValue::String("ok".into()))
                .with_tool_name("read_file")
                .to_message(),
            ProviderMessage::assistant("done"),
        ];
        // Force the window to start on the tool result by shrinking past the call.
        trim_message_count(&mut messages, 3);
        repair_transcript(&mut messages);
        validate_message_transcript(&messages).expect("orphan tool result is removed");
        assert!(messages
            .iter()
            .all(|message| message.role != MessageRole::Tool));
    }

    #[test]
    fn a_single_oversized_message_is_not_retained() {
        let mut messages = vec![ProviderMessage::user("x".repeat(MAX_TRANSCRIPT_BYTES + 64))];
        bound_transcript(&mut messages);
        assert!(transcript_bytes(&messages) <= MAX_TRANSCRIPT_BYTES);
        assert!(messages.is_empty());
    }
}
