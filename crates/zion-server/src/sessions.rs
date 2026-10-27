//! In-memory transcripts, session metadata, and per-session turn telemetry.
//!
//! The map and each transcript are capped so a long-running process cannot grow
//! without a limit. Eviction drops the oldest session id. Transcript trimming
//! keeps a leading system message when one exists, then drops the oldest
//! remaining messages until the count, the byte size, and the provider
//! transcript rules all hold.
//!
//! Metadata is a separate lock from the transcript on purpose: the console reads
//! names, tags and telemetry while a turn holds the transcript, and it must never
//! wait on (or block) a provider call to render a session list.
//!
//! Every value here is produced by the process that served the turn. Nothing is
//! estimated: a field the transport did not report stays `None` and the UI says
//! so.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use tokio::sync::Mutex;
use zion_transport::provider_wire::{validate_message_transcript, MessageRole, ProviderMessage};

use crate::redact;

/// Oldest sessions are evicted past this many ids.
pub(crate) const MAX_SESSIONS: usize = 100;
/// Messages kept per session, including a leading system message.
pub(crate) const MAX_TRANSCRIPT_MESSAGES: usize = 64;
/// Serialized transcript ceiling per session.
pub(crate) const MAX_TRANSCRIPT_BYTES: usize = 256 * 1024;
/// Tag catalog ceiling. Matches the reference product rule.
pub(crate) const MAX_TAGS: usize = 256;
/// Tags one session may carry.
pub(crate) const MAX_TAGS_PER_SESSION: usize = 32;
/// Longest tag name.
pub(crate) const MAX_TAG_NAME_CHARS: usize = 80;
/// Longest session name.
pub(crate) const MAX_SESSION_NAME_CHARS: usize = 120;
/// Tool events retained per session, newest last.
pub(crate) const MAX_TOOL_EVENTS: usize = 64;
/// Characters kept from a tool argument or result preview.
const PREVIEW_CHARS: usize = 400;

/// The twelve tag colours the reference product allows. A tag colour is a
/// classification mark, never a run-state colour.
pub(crate) const TAG_COLORS: &[&str] = &[
    "red", "orange", "yellow", "green", "blue", "purple", "gray", "pink", "coral", "teal",
    "indigo", "white",
];

/// One tag in the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tag {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) color: String,
    /// Position in the catalog. New tags append.
    pub(crate) seq: u64,
}

/// One tool invocation observed during a turn.
///
/// `duration_ms` is `None` because the provider wire carries no per-call timing;
/// the turn reports total duration instead. Reporting a number here would be an
/// invention.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolEvent {
    pub(crate) call_id: String,
    pub(crate) name: String,
    pub(crate) arguments_preview: String,
    /// `ok`, `error`, or `unanswered` (the model emitted a call the loop never
    /// got a result for, which is a real and reportable state).
    pub(crate) status: &'static str,
    pub(crate) result_preview: Option<String>,
    pub(crate) at_s: u64,
}

/// What one turn actually measured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TurnTelemetry {
    pub(crate) at_s: u64,
    pub(crate) session_id: String,
    pub(crate) iterations: usize,
    pub(crate) tool_calls: usize,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) duration_ms: u64,
    pub(crate) stop_reason: String,
    /// Set when the turn failed. A failed turn still records its attempt.
    pub(crate) error: Option<String>,
}

/// Per-session metadata and counters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionMeta {
    pub(crate) id: String,
    pub(crate) name: Option<String>,
    pub(crate) tags: Vec<String>,
    pub(crate) pinned: bool,
    pub(crate) created_s: u64,
    pub(crate) updated_s: u64,
    pub(crate) turns: u64,
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
    pub(crate) last: Option<TurnTelemetry>,
    pub(crate) tool_events: VecDeque<ToolEvent>,
}

impl SessionMeta {
    fn new(id: String, now: u64) -> Self {
        Self {
            id,
            name: None,
            tags: Vec::new(),
            pinned: false,
            created_s: now,
            updated_s: now,
            turns: 0,
            input_tokens: 0,
            output_tokens: 0,
            last: None,
            tool_events: VecDeque::new(),
        }
    }

    /// A display name that is always present: the operator's name, else a short
    /// stable form of the id. The console never shows an empty title.
    pub(crate) fn display_name(&self) -> String {
        match &self.name {
            Some(name) if !name.trim().is_empty() => name.clone(),
            _ => {
                let short: String = self.id.chars().take(8).collect();
                format!("Session {short}")
            }
        }
    }
}

pub(crate) struct SessionSlot {
    pub(crate) messages: Mutex<Vec<ProviderMessage>>,
    /// A plain `std` mutex, never held across an await: metadata reads must not
    /// queue behind a provider call, and they must not be able to stall a turn.
    meta: std::sync::Mutex<SessionMeta>,
}

impl SessionSlot {
    pub(crate) fn meta(&self) -> std::sync::MutexGuard<'_, SessionMeta> {
        self.meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record a finished turn and the tool events it produced.
    pub(crate) fn record_turn(&self, telemetry: TurnTelemetry, events: Vec<ToolEvent>) {
        let mut meta = self
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.turns = meta.turns.saturating_add(1);
        meta.input_tokens = meta.input_tokens.saturating_add(telemetry.input_tokens);
        meta.output_tokens = meta.output_tokens.saturating_add(telemetry.output_tokens);
        meta.updated_s = telemetry.at_s;
        for event in events {
            if meta.tool_events.len() >= MAX_TOOL_EVENTS {
                meta.tool_events.pop_front();
            }
            meta.tool_events.push_back(event);
        }
        meta.last = Some(telemetry);
    }
}

pub(crate) struct Sessions {
    max_sessions: usize,
    order: VecDeque<String>,
    map: HashMap<String, Arc<SessionSlot>>,
    tags: BTreeMap<String, Tag>,
    next_tag_seq: u64,
}

impl Sessions {
    pub(crate) fn production() -> Self {
        Self {
            max_sessions: MAX_SESSIONS,
            order: VecDeque::new(),
            map: HashMap::new(),
            tags: BTreeMap::new(),
            next_tag_seq: 1,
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
        let id = zion_core::new_id();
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
            meta: std::sync::Mutex::new(SessionMeta::new(id.clone(), now_s())),
        });
        self.order.push_back(id.clone());
        self.map.insert(id, Arc::clone(&slot));
        slot
    }

    pub(crate) fn slot(&self, id: &str) -> Option<Arc<SessionSlot>> {
        self.map.get(id).map(Arc::clone)
    }

    /// Every live session id with its transcript length, oldest first.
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

    /// Every live session's metadata, pinned first then newest first.
    pub(crate) fn metas(&self) -> Vec<SessionMeta> {
        let mut out: Vec<SessionMeta> = self
            .order
            .iter()
            .filter_map(|id| self.map.get(id))
            .map(|slot| slot.meta().clone())
            .collect();
        out.sort_by(|left, right| {
            right
                .pinned
                .cmp(&left.pinned)
                .then(right.updated_s.cmp(&left.updated_s))
                .then(left.id.cmp(&right.id))
        });
        out
    }

    #[cfg(test)]
    pub(crate) fn meta(&self, id: &str) -> Option<SessionMeta> {
        self.map.get(id).map(|slot| slot.meta().clone())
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

    // ---- names ----

    /// Rename a session. A blank name clears the override and returns to the
    /// generated one, which is the reference product's behaviour.
    pub(crate) fn rename(
        &mut self,
        id: &str,
        name: Option<&str>,
    ) -> Result<SessionMeta, MetaError> {
        let slot = self.map.get(id).ok_or(MetaError::NoSession)?;
        let cleaned = name.map(str::trim).filter(|name| !name.is_empty());
        if let Some(name) = cleaned {
            if name.chars().count() > MAX_SESSION_NAME_CHARS {
                return Err(MetaError::NameTooLong {
                    max: MAX_SESSION_NAME_CHARS,
                    actual: name.chars().count(),
                });
            }
            if name.chars().any(|c| c.is_control()) {
                return Err(MetaError::ControlCharacter("name"));
            }
        }
        let mut meta = slot
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.name = cleaned.map(str::to_string);
        meta.updated_s = now_s();
        Ok(meta.clone())
    }

    pub(crate) fn set_pinned(&mut self, id: &str, pinned: bool) -> Result<SessionMeta, MetaError> {
        let slot = self.map.get(id).ok_or(MetaError::NoSession)?;
        let mut meta = slot
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        meta.pinned = pinned;
        Ok(meta.clone())
    }

    // ---- tag catalog ----

    pub(crate) fn tags(&self) -> Vec<Tag> {
        let mut out: Vec<Tag> = self.tags.values().cloned().collect();
        out.sort_by_key(|tag| tag.seq);
        out
    }

    /// Create a tag. Names are deduplicated case-insensitively after trimming,
    /// so two tags can never be indistinguishable in the picker.
    pub(crate) fn create_tag(&mut self, name: &str, color: &str) -> Result<Tag, MetaError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(MetaError::Empty("tag name"));
        }
        if name.chars().count() > MAX_TAG_NAME_CHARS {
            return Err(MetaError::NameTooLong {
                max: MAX_TAG_NAME_CHARS,
                actual: name.chars().count(),
            });
        }
        if name.chars().any(|c| c.is_control()) {
            return Err(MetaError::ControlCharacter("tag name"));
        }
        if self.tags.len() >= MAX_TAGS {
            return Err(MetaError::TooManyTags { max: MAX_TAGS });
        }
        if self
            .tags
            .values()
            .any(|tag| tag.name.to_lowercase() == name.to_lowercase())
        {
            return Err(MetaError::DuplicateTag(name.to_string()));
        }
        let color = normalize_color(color)?;
        let id = zion_core::new_id();
        let tag = Tag {
            id: id.clone(),
            name: name.to_string(),
            color,
            seq: self.next_tag_seq,
        };
        self.next_tag_seq = self.next_tag_seq.saturating_add(1);
        self.tags.insert(id, tag.clone());
        Ok(tag)
    }

    pub(crate) fn update_tag(
        &mut self,
        id: &str,
        name: Option<&str>,
        color: Option<&str>,
    ) -> Result<Tag, MetaError> {
        let existing = self.tags.get(id).cloned().ok_or(MetaError::NoTag)?;
        let mut next = existing.clone();
        if let Some(name) = name {
            let name = name.trim();
            if name.is_empty() {
                return Err(MetaError::Empty("tag name"));
            }
            if name.chars().count() > MAX_TAG_NAME_CHARS {
                return Err(MetaError::NameTooLong {
                    max: MAX_TAG_NAME_CHARS,
                    actual: name.chars().count(),
                });
            }
            if name.chars().any(|c| c.is_control()) {
                return Err(MetaError::ControlCharacter("tag name"));
            }
            if self
                .tags
                .values()
                .any(|tag| tag.id != id && tag.name.to_lowercase() == name.to_lowercase())
            {
                return Err(MetaError::DuplicateTag(name.to_string()));
            }
            next.name = name.to_string();
        }
        if let Some(color) = color {
            next.color = normalize_color(color)?;
        }
        self.tags.insert(id.to_string(), next.clone());
        Ok(next)
    }

    /// Delete a tag and unlink it from every session. Returns the number of
    /// sessions it was removed from, which is the impact the UI must state.
    pub(crate) fn delete_tag(&mut self, id: &str) -> Result<usize, MetaError> {
        if self.tags.remove(id).is_none() {
            return Err(MetaError::NoTag);
        }
        let mut affected = 0usize;
        for slot in self.map.values() {
            let mut meta = slot
                .meta
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let before = meta.tags.len();
            meta.tags.retain(|tag| tag != id);
            if meta.tags.len() != before {
                affected += 1;
            }
        }
        Ok(affected)
    }

    /// How many sessions carry a tag, for the delete-impact preview.
    pub(crate) fn tag_usage(&self, id: &str) -> usize {
        self.map
            .values()
            .filter(|slot| slot.meta().tags.iter().any(|tag| tag == id))
            .count()
    }

    pub(crate) fn assign_tags(
        &mut self,
        session_id: &str,
        add: &[String],
        remove: &[String],
    ) -> Result<SessionMeta, MetaError> {
        for id in add.iter().chain(remove.iter()) {
            if !self.tags.contains_key(id) {
                return Err(MetaError::NoTag);
            }
        }
        let slot = self.map.get(session_id).ok_or(MetaError::NoSession)?;
        let mut meta = slot
            .meta
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for id in add {
            if !meta.tags.contains(id) {
                if meta.tags.len() >= MAX_TAGS_PER_SESSION {
                    return Err(MetaError::TooManyTags {
                        max: MAX_TAGS_PER_SESSION,
                    });
                }
                meta.tags.push(id.clone());
            }
        }
        meta.tags.retain(|tag| !remove.contains(tag));
        meta.updated_s = now_s();
        Ok(meta.clone())
    }
}

/// Why a metadata mutation was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MetaError {
    NoSession,
    NoTag,
    Empty(&'static str),
    NameTooLong { max: usize, actual: usize },
    ControlCharacter(&'static str),
    TooManyTags { max: usize },
    DuplicateTag(String),
    InvalidColor(String),
}

impl MetaError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NoSession => "session_not_found",
            Self::NoTag => "tag_not_found",
            Self::Empty(_) => "empty_field",
            Self::NameTooLong { .. } => "name_too_long",
            Self::ControlCharacter(_) => "control_character",
            Self::TooManyTags { .. } => "too_many_tags",
            Self::DuplicateTag(_) => "duplicate_tag",
            Self::InvalidColor(_) => "invalid_color",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::NoSession => "session not found".into(),
            Self::NoTag => "tag not found".into(),
            Self::Empty(field) => format!("{field} must not be empty"),
            Self::NameTooLong { max, actual } => {
                format!("name is {actual} characters; the limit is {max}")
            }
            Self::ControlCharacter(field) => format!("{field} contains control characters"),
            Self::TooManyTags { max } => format!("tag limit is {max}"),
            Self::DuplicateTag(name) => format!("a tag named {name:?} already exists"),
            Self::InvalidColor(color) => format!(
                "unknown colour {color:?}; allowed: {}",
                TAG_COLORS.join(", ")
            ),
        }
    }
}

fn normalize_color(color: &str) -> Result<String, MetaError> {
    let lowered = color.trim().to_ascii_lowercase();
    if TAG_COLORS.contains(&lowered.as_str()) {
        Ok(lowered)
    } else {
        Err(MetaError::InvalidColor(color.to_string()))
    }
}

pub(crate) fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Pair the tool calls a turn emitted with the results it received.
///
/// Both sides are read from the provider transcript, which is the only record of
/// what actually happened. An assistant call with no matching result is reported
/// as `unanswered` rather than dropped: that is a real loop outcome.
pub(crate) fn tool_events_from(messages: &[ProviderMessage], at_s: u64) -> Vec<ToolEvent> {
    let mut results: HashMap<&str, &ProviderMessage> = HashMap::new();
    for message in messages {
        if message.role == MessageRole::Tool {
            if let Some(id) = message.tool_call_id.as_deref() {
                results.insert(id, message);
            }
        }
    }

    let mut events = Vec::new();
    for message in messages {
        if message.role != MessageRole::Assistant || message.tool_calls.is_empty() {
            continue;
        }
        for call in &message.tool_calls {
            let arguments = serde_json::to_value(&call.arguments)
                .map(|value| value.to_string())
                .unwrap_or_else(|_| "<unserializable>".to_string());
            let result = results.get(call.id.as_str());
            let (status, preview) = match result {
                Some(message) => {
                    let text = match &message.content {
                        zion_transport::provider_wire::JsonValue::String(text) => text.clone(),
                        other => serde_json::to_value(other)
                            .map(|value| value.to_string())
                            .unwrap_or_default(),
                    };
                    (
                        if message.is_error { "error" } else { "ok" },
                        Some(redact::preview(&text, PREVIEW_CHARS)),
                    )
                }
                None => ("unanswered", None),
            };
            events.push(ToolEvent {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments_preview: redact::preview(&arguments, PREVIEW_CHARS),
                status,
                result_preview: preview,
                at_s,
            });
        }
    }
    events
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

#[cfg(test)]
mod tests {
    use super::*;
    use zion_transport::provider_wire::{JsonValue, ProviderToolCall, ProviderToolResult};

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

    #[test]
    fn rename_round_trips_and_rejects_a_control_character() {
        let mut sessions = Sessions::production();
        let (id, _) = sessions.open(None);
        let renamed = sessions.rename(&id, Some("  Deploy audit  ")).unwrap();
        assert_eq!(renamed.name.as_deref(), Some("Deploy audit"));
        assert_eq!(renamed.display_name(), "Deploy audit");
        let cleared = sessions.rename(&id, Some("   ")).unwrap();
        assert!(cleared.name.is_none());
        assert!(cleared.display_name().starts_with("Session "));
        assert_eq!(
            sessions.rename(&id, Some("bad\nname")),
            Err(MetaError::ControlCharacter("name"))
        );
        assert_eq!(
            sessions.rename("nope", Some("x")),
            Err(MetaError::NoSession)
        );
    }

    #[test]
    fn tag_catalog_deduplicates_case_insensitively_and_bounds_itself() {
        let mut sessions = Sessions::production();
        let tag = sessions.create_tag("Urgent", "coral").unwrap();
        assert_eq!(tag.color, "coral");
        assert_eq!(
            sessions.create_tag("urgent", "red"),
            Err(MetaError::DuplicateTag("urgent".into()))
        );
        assert!(matches!(
            sessions.create_tag("x", "chartreuse"),
            Err(MetaError::InvalidColor(_))
        ));
        for index in 0..MAX_TAGS - 1 {
            sessions
                .create_tag(&format!("tag-{index}"), "blue")
                .unwrap();
        }
        assert!(matches!(
            sessions.create_tag("one-too-many", "blue"),
            Err(MetaError::TooManyTags { .. })
        ));
    }

    #[test]
    fn deleting_a_tag_reports_and_clears_its_usage() {
        let mut sessions = Sessions::production();
        let tag = sessions.create_tag("Work", "teal").unwrap();
        let (first, _) = sessions.open(None);
        let (second, _) = sessions.open(None);
        sessions
            .assign_tags(&first, std::slice::from_ref(&tag.id), &[])
            .unwrap();
        sessions
            .assign_tags(&second, std::slice::from_ref(&tag.id), &[])
            .unwrap();
        assert_eq!(sessions.tag_usage(&tag.id), 2);
        assert_eq!(sessions.delete_tag(&tag.id).unwrap(), 2);
        assert_eq!(sessions.tag_usage(&tag.id), 0);
        assert!(sessions.meta(&first).unwrap().tags.is_empty());
        assert_eq!(sessions.delete_tag(&tag.id), Err(MetaError::NoTag));
    }

    #[test]
    fn assigning_an_unknown_tag_is_refused_without_partial_application() {
        let mut sessions = Sessions::production();
        let tag = sessions.create_tag("Keep", "green").unwrap();
        let (id, _) = sessions.open(None);
        assert_eq!(
            sessions.assign_tags(&id, &[tag.id.clone(), "missing".into()], &[]),
            Err(MetaError::NoTag)
        );
        assert!(sessions.meta(&id).unwrap().tags.is_empty());
    }

    #[test]
    fn tool_events_pair_calls_with_results_and_mark_unanswered() {
        let messages = vec![
            ProviderMessage::user("do it"),
            ProviderMessage::assistant_with_tool_calls(vec![
                ProviderToolCall::new("call-1", "read_file", JsonValue::String("{}".into())),
                ProviderToolCall::new("call-2", "exec", JsonValue::String("{}".into())),
            ]),
            ProviderToolResult::new("call-1", JsonValue::String("file body".into()))
                .with_tool_name("read_file")
                .to_message(),
        ];
        let events = tool_events_from(&messages, 10);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].name, "read_file");
        assert_eq!(events[0].status, "ok");
        assert_eq!(events[0].result_preview.as_deref(), Some("file body"));
        assert_eq!(events[1].name, "exec");
        assert_eq!(events[1].status, "unanswered");
        assert!(events[1].result_preview.is_none());
    }

    #[test]
    fn tool_event_previews_are_redacted() {
        let messages = vec![ProviderMessage::assistant_with_tool_calls(vec![
            ProviderToolCall::new(
                "call-1",
                "exec",
                JsonValue::String("{\"command\":\"deploy --token sk-live-abcdef123456\"}".into()),
            ),
        ])];
        let events = tool_events_from(&messages, 1);
        assert!(!events[0].arguments_preview.contains("abcdef123456"));
    }

    #[test]
    fn turn_telemetry_accumulates_and_bounds_tool_events() {
        let mut sessions = Sessions::production();
        let (id, slot) = sessions.open(None);
        for index in 0..(MAX_TOOL_EVENTS + 5) {
            slot.record_turn(
                TurnTelemetry {
                    at_s: 100 + index as u64,
                    session_id: id.clone(),
                    iterations: 1,
                    tool_calls: 1,
                    input_tokens: 2,
                    output_tokens: 3,
                    duration_ms: 10,
                    stop_reason: "completed".into(),
                    error: None,
                },
                vec![ToolEvent {
                    call_id: format!("call-{index}"),
                    name: "read_file".into(),
                    arguments_preview: "{}".into(),
                    status: "ok",
                    result_preview: None,
                    at_s: 100 + index as u64,
                }],
            );
        }
        let meta = sessions.meta(&id).unwrap();
        assert_eq!(meta.turns, (MAX_TOOL_EVENTS + 5) as u64);
        assert_eq!(meta.input_tokens, 2 * (MAX_TOOL_EVENTS as u64 + 5));
        assert_eq!(meta.tool_events.len(), MAX_TOOL_EVENTS);
        assert_eq!(
            meta.tool_events.back().unwrap().call_id,
            format!("call-{}", MAX_TOOL_EVENTS + 4)
        );
        assert_eq!(meta.last.unwrap().at_s, 100 + MAX_TOOL_EVENTS as u64 + 4);
    }
}
