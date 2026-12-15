use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use serde_json::{json, Value};

use super::discord::chunk_message;
use super::webhook::http_request;
use super::{
    AdapterConfig, DeliveryAck, DeliveryError, InboundAttachment, OutboundMessage, PlatformAdapter,
    TurnRequest,
};

pub const WHATSAPP_MAX_MESSAGE_LENGTH: usize = 4096;
pub const WHATSAPP_MIN_CHUNK_LIMIT: usize = 1024;
pub const DEFAULT_REPLY_PREFIX: &str = "☤ *Hermes Agent*\n────────────\n";

pub fn outgoing_chunk_limit(reply_prefix: &str) -> usize {
    WHATSAPP_MIN_CHUNK_LIMIT
        .max(WHATSAPP_MAX_MESSAGE_LENGTH.saturating_sub(reply_prefix.chars().count()))
}

pub fn sanitize_outbound_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\u{200b}' | '\u{2060}' | '\u{2063}' | '\u{feff}' => {}
            '\u{00a0}' | '\u{1680}' | '\u{180e}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => {
                out.push(' ')
            }
            '\u{2000}'..='\u{200a}' => out.push(' '),
            other => out.push(other),
        }
    }
    out
}

fn stash_pattern(
    text: &str,
    tag: &str,
    matcher: impl Fn(&str, usize) -> Option<usize>,
) -> (String, Vec<String>) {
    let mut result = String::with_capacity(text.len());
    let mut saved = Vec::new();
    let mut cursor = 0usize;
    while cursor < text.len() {
        if let Some(end) = matcher(text, cursor) {
            let token = format!("\x00{tag}{}\x00", saved.len());
            saved.push(text[cursor..end].to_string());
            result.push_str(&token);
            cursor = end;
        } else {
            let ch = text[cursor..].chars().next().unwrap();
            result.push(ch);
            cursor += ch.len_utf8();
        }
    }
    (result, saved)
}

fn match_fence(text: &str, start: usize) -> Option<usize> {
    if !text[start..].starts_with("```") {
        return None;
    }
    let rest = &text[start + 3..];
    rest.find("```").map(|offset| start + 3 + offset + 3)
}

fn match_inline_code(text: &str, start: usize) -> Option<usize> {
    if !text[start..].starts_with('`') {
        return None;
    }
    let rest = &text[start + 1..];
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if first == '`' || first == '\n' {
        return None;
    }
    for (position, ch) in rest.char_indices().skip(1) {
        if ch == '`' {
            return Some(start + 1 + position + 1);
        }
        if ch == '\n' {
            return None;
        }
    }
    None
}

fn replace_italic_stars(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i];
        if ch == '*' {
            let prev_star = i > 0 && chars[i - 1] == '*';
            let next = chars.get(i + 1).copied();
            if !prev_star && next.is_some_and(|c| !c.is_whitespace() && c != '*') {
                let mut j = i + 1;
                let mut found = None;
                while j < chars.len() {
                    if chars[j] == '\n' || chars[j] == '*' {
                        if chars[j] == '*' {
                            let prev_ok = j > i + 1 && !chars[j - 1].is_whitespace();
                            let next_ok = chars.get(j + 1).copied() != Some('*');
                            if prev_ok && next_ok {
                                found = Some(j);
                            }
                        }
                        break;
                    }
                    j += 1;
                }
                if let Some(close) = found {
                    out.push('_');
                    for item in &chars[i + 1..close] {
                        out.push(*item);
                    }
                    out.push('_');
                    i = close + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn replace_pair_once(
    text: &str,
    open: &str,
    close: &str,
    replacement_open: &str,
    replacement_close: &str,
) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some(relative) = text[cursor..].find(open) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let start = cursor + relative;
        let inner_start = start + open.len();
        let Some(close_rel) = text[inner_start..].find(close) else {
            out.push_str(&text[cursor..]);
            break;
        };
        let inner_end = inner_start + close_rel;
        let inner = &text[inner_start..inner_end];
        if inner.is_empty() || inner.contains('\n') {
            out.push_str(&text[cursor..inner_start]);
            cursor = inner_start;
            continue;
        }
        out.push_str(&text[cursor..start]);
        out.push_str(replacement_open);
        out.push_str(inner);
        out.push_str(replacement_close);
        cursor = inner_end + close.len();
    }
    out
}

fn replace_headers(text: &str) -> String {
    let mut lines = Vec::new();
    for line in text.split('\n') {
        let hashes = line.chars().take_while(|ch| *ch == '#').count();
        if (1..=6).contains(&hashes) {
            let rest = &line[hashes..];
            if rest.starts_with(' ') || rest.starts_with('\t') {
                let mut inner = rest.trim().to_string();
                while inner.chars().count() > 1 && inner.starts_with('*') && inner.ends_with('*') {
                    let chars: Vec<char> = inner.chars().collect();
                    inner = chars[1..chars.len() - 1]
                        .iter()
                        .collect::<String>()
                        .trim()
                        .to_string();
                }
                lines.push(format!("*{inner}*"));
                continue;
            }
        }
        lines.push(line.to_string());
    }
    lines.join("\n")
}

fn replace_links(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == '[' {
            if let Some(close) = (i + 1..chars.len()).find(|index| chars[*index] == ']') {
                if close > i + 1 && chars.get(close + 1) == Some(&'(') {
                    if let Some(paren) = (close + 2..chars.len()).find(|index| chars[*index] == ')')
                    {
                        let label: String = chars[i + 1..close].iter().collect();
                        let url: String = chars[close + 2..paren].iter().collect();
                        if !url.contains('\n') {
                            out.push_str(&label);
                            out.push_str(" (");
                            out.push_str(&url);
                            out.push(')');
                            i = paren + 1;
                            continue;
                        }
                    }
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn format_message(content: &str) -> String {
    if content.is_empty() {
        return String::new();
    }
    let sanitized = sanitize_outbound_text(content);
    let (mut result, fences) = stash_pattern(&sanitized, "FENCE", match_fence);
    let codes;
    let stashed = stash_pattern(&result, "CODE", match_inline_code);
    result = stashed.0;
    codes = stashed.1;
    result = replace_italic_stars(&result);
    result = replace_pair_once(&result, "**", "**", "*", "*");
    result = replace_pair_once(&result, "__", "__", "*", "*");
    result = replace_pair_once(&result, "~~", "~~", "~", "~");
    result = replace_headers(&result);
    result = replace_links(&result);
    for (index, original) in fences.iter().enumerate() {
        result = result.replace(&format!("\x00FENCE{index}\x00"), original);
    }
    for (index, original) in codes.iter().enumerate() {
        result = result.replace(&format!("\x00CODE{index}\x00"), original);
    }
    result
}

pub fn normalize_whatsapp_id(value: &str) -> String {
    let trimmed = value.trim();
    let mut out = String::with_capacity(trimmed.len());
    let chars: Vec<char> = trimmed.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i] == ':' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j] == '@' {
                i = j;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

pub fn is_broadcast_chat(chat_id: &str) -> bool {
    let lower = chat_id.trim().to_ascii_lowercase();
    lower == "status@broadcast" || lower.ends_with("@broadcast") || lower.ends_with("@newsletter")
}

pub fn to_whatsapp_jid(value: &str) -> String {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if trimmed.contains('@') {
        return normalize_whatsapp_id(trimmed);
    }
    let mut digits = String::new();
    let mut valid = true;
    let mut seen_plus = false;
    for ch in trimmed.chars() {
        if ch == '+' && !seen_plus && digits.is_empty() {
            seen_plus = true;
        } else if ch.is_ascii_digit() {
            digits.push(ch);
        } else if matches!(ch, ' ' | '\t' | '\n' | '\r' | '(' | ')' | '.' | '-') {
            continue;
        } else {
            valid = false;
            break;
        }
    }
    if valid && !digits.is_empty() {
        format!("{digits}@s.whatsapp.net")
    } else {
        trimmed.to_string()
    }
}

pub fn classify_bridge_message(data: &Value) -> &'static str {
    let media_type = data.get("mediaType").and_then(Value::as_str).unwrap_or("");
    match media_type {
        "location" | "live_location" => return "LOCATION",
        "sticker" => return "STICKER",
        _ => {}
    }
    if !data
        .get("hasMedia")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return "TEXT";
    }
    let lower = media_type.to_ascii_lowercase();
    for (needle, kind) in [
        ("image", "PHOTO"),
        ("video", "VIDEO"),
        ("ptt", "VOICE"),
        ("audio", "AUDIO"),
    ] {
        if lower.contains(needle) {
            return kind;
        }
    }
    "DOCUMENT"
}

fn string_list(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(text) => Some(text.clone()),
                Value::Number(number) => Some(number.to_string()),
                _ => None,
            })
            .collect(),
        Some(Value::String(text)) if !text.is_empty() => vec![text.clone()],
        _ => Vec::new(),
    }
}

fn value_string(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Number(number)) => number.to_string(),
        Some(Value::Bool(flag)) => flag.to_string(),
        _ => String::new(),
    }
}

pub struct WhatsAppAdapter {
    config: AdapterConfig,
    free_response_chats: Vec<String>,
    mention_patterns: Vec<String>,
    reply_prefix_chars: usize,
    seen: VecDeque<String>,
    deliveries: HashMap<String, DeliveryAck>,
    delivery_order: VecDeque<String>,
}

impl WhatsAppAdapter {
    pub fn new(config: AdapterConfig) -> Self {
        Self {
            config,
            free_response_chats: Vec::new(),
            mention_patterns: Vec::new(),
            reply_prefix_chars: DEFAULT_REPLY_PREFIX.chars().count(),
            seen: VecDeque::new(),
            deliveries: HashMap::new(),
            delivery_order: VecDeque::new(),
        }
    }

    pub fn with_free_response_chats(mut self, chats: &[&str]) -> Self {
        self.free_response_chats = chats.iter().map(|chat| (*chat).to_string()).collect();
        self
    }

    pub fn with_mention_patterns(mut self, patterns: &[&str]) -> Self {
        self.mention_patterns = patterns
            .iter()
            .filter(|pattern| !pattern.trim().is_empty())
            .map(|pattern| (*pattern).to_string())
            .collect();
        self
    }

    pub fn with_reply_prefix(mut self, prefix: &str) -> Self {
        self.reply_prefix_chars = prefix.chars().count();
        self
    }

    fn chunk_limit(&self) -> usize {
        WHATSAPP_MIN_CHUNK_LIMIT
            .max(WHATSAPP_MAX_MESSAGE_LENGTH.saturating_sub(self.reply_prefix_chars))
    }

    fn allowed(allowlist: &[String], candidates: &[String]) -> bool {
        if allowlist.is_empty() {
            return false;
        }
        if allowlist.iter().any(|entry| entry.trim() == "*") {
            return true;
        }
        allowlist.iter().any(|entry| {
            let entry = entry.trim();
            let normalized_entry = normalize_whatsapp_id(entry);
            candidates.iter().any(|candidate| {
                candidate == entry || normalize_whatsapp_id(candidate) == normalized_entry
            })
        })
    }

    fn bot_ids(&self, data: &Value) -> Vec<String> {
        let mut ids = string_list(data.get("botIds"));
        if ids.is_empty() && !self.config.bot_user_id.trim().is_empty() {
            ids.push(self.config.bot_user_id.trim().to_string());
        }
        ids
    }

    fn message_is_reply_to_bot(&self, data: &Value) -> bool {
        if !data
            .get("hasQuotedMessage")
            .and_then(Value::as_bool)
            .unwrap_or(true)
        {
            return false;
        }
        let quoted = normalize_whatsapp_id(&value_string(data.get("quotedParticipant")));
        if quoted.is_empty() {
            return false;
        }
        self.bot_ids(data)
            .iter()
            .any(|id| normalize_whatsapp_id(id) == quoted)
    }

    fn message_mentions_bot(&self, data: &Value) -> bool {
        let bots = self.bot_ids(data);
        if bots.is_empty() {
            return false;
        }
        let mentioned = string_list(data.get("mentionedIds"));
        if mentioned.iter().any(|candidate| {
            let normalized = normalize_whatsapp_id(candidate);
            bots.iter()
                .any(|bot| normalize_whatsapp_id(bot) == normalized)
        }) {
            return true;
        }
        let body = value_string(data.get("body"));
        let lower_body = body.to_ascii_lowercase();
        bots.iter().any(|bot| {
            let bare = normalize_whatsapp_id(bot)
                .split('@')
                .next()
                .unwrap_or("")
                .to_ascii_lowercase();
            !bare.is_empty() && lower_body.contains(&format!("@{bare}"))
        })
    }

    fn matches_mention_patterns(&self, body: &str) -> bool {
        let lower = body.to_ascii_lowercase();
        self.mention_patterns.iter().any(|pattern| {
            let lower_pattern = pattern.to_ascii_lowercase();
            // Oracle uses re.search case-insensitive; literal/regex via shared engine best effort.
            lower.contains(&lower_pattern)
                || super::webhook::regex_is_match(pattern, body)
                || super::webhook::regex_is_match(&lower_pattern, &lower)
        })
    }

    fn clean_bot_mentions(&self, body: &str, data: &Value) -> String {
        let bots = self.bot_ids(data);
        let mut result = body.to_string();
        for bot in &bots {
            let bare = normalize_whatsapp_id(bot)
                .split('@')
                .next()
                .unwrap_or("")
                .to_string();
            if bare.is_empty() {
                continue;
            }
            result = remove_mention(&result, &bare);
        }
        let trimmed = result.trim().to_string();
        if trimmed.is_empty() {
            body.trim().to_string()
        } else {
            trimmed
        }
    }

    fn remember_seen(&mut self, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        if self.seen.iter().any(|existing| existing == id) {
            return true;
        }
        self.seen.push_back(id.to_string());
        let capacity = self.config.dedupe_capacity.max(1);
        while self.seen.len() > capacity {
            self.seen.pop_front();
        }
        false
    }

    fn post_send(
        &self,
        chunk: &str,
        chat_id: &str,
        reply_to: Option<&str>,
    ) -> Result<String, DeliveryError> {
        let mut payload = json!({
            "chatId": chat_id,
            "message": chunk,
        });
        if let Some(reply) = reply_to.filter(|value| !value.is_empty()) {
            payload["replyTo"] = Value::String(reply.to_string());
        }
        let body = serde_json::to_string(&payload)
            .map_err(|error| DeliveryError::InvalidMessage(error.to_string()))?;
        let headers = vec![("Content-Type".to_string(), "application/json".to_string())];
        let max_attempts = self.config.max_attempts.max(1);
        let mut attempt = 0usize;
        loop {
            attempt += 1;
            let response = http_request(
                "POST",
                &self.config.api_base,
                "/send",
                &headers,
                Some(&body),
                self.config.http_timeout,
            );
            match response {
                Ok(response) if (200..300).contains(&response.status) => {
                    let message_id = serde_json::from_str::<Value>(&response.body)
                        .ok()
                        .and_then(|value| value.get("messageId").cloned())
                        .map(|value| match value {
                            Value::String(text) => text,
                            Value::Number(number) => number.to_string(),
                            _ => String::new(),
                        })
                        .filter(|value| !value.is_empty());
                    return Ok(message_id.unwrap_or_default());
                }
                Ok(response) if response.status == 429 => {
                    if attempt >= max_attempts {
                        return Err(DeliveryError::RateLimited {
                            attempts: attempt,
                            body: summarize_body(&response.body),
                        });
                    }
                    let delay = retry_after_delay(&response, self.config.retry_after_ceiling)
                        .unwrap_or_else(|| backoff(&self.config, attempt));
                    std::thread::sleep(delay);
                }
                Ok(response) if (500..600).contains(&response.status) => {
                    if attempt >= max_attempts {
                        return Err(DeliveryError::ServerError {
                            status: response.status,
                            attempts: attempt,
                            body: summarize_body(&response.body),
                        });
                    }
                    std::thread::sleep(backoff(&self.config, attempt));
                }
                Ok(response) => {
                    return Err(DeliveryError::Permanent {
                        status: response.status,
                        body: summarize_body(&response.body),
                    });
                }
                Err(DeliveryError::Transport(message)) => {
                    if attempt >= max_attempts {
                        return Err(DeliveryError::Transport(message));
                    }
                    std::thread::sleep(backoff(&self.config, attempt));
                }
                Err(other) => return Err(other),
            }
        }
    }
}

fn remove_mention(text: &str, bare: &str) -> String {
    let needle = format!("@{bare}");
    let mut result = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(relative) = text[cursor..].find(&needle) {
        let start = cursor + relative;
        let after = start + needle.len();
        let boundary = text[after..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_alphanumeric() || ch == '_'));
        if !boundary {
            result.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        result.push_str(&text[cursor..start]);
        let mut next = after;
        if let Some(ch) = text[next..].chars().next() {
            if matches!(ch, ',' | ':' | '-' | '—') {
                next += ch.len_utf8();
            }
        }
        while let Some(ch) = text[next..].chars().next() {
            if ch.is_whitespace() {
                next += ch.len_utf8();
            } else {
                break;
            }
        }
        cursor = next;
    }
    result.push_str(&text[cursor..]);
    result
}

pub(crate) fn backoff(config: &AdapterConfig, attempt: usize) -> Duration {
    let shift = attempt.saturating_sub(1).min(20) as u32;
    config
        .retry_base
        .checked_mul(1u32 << shift)
        .unwrap_or(config.retry_max)
        .min(config.retry_max)
}

pub(crate) fn retry_after_delay(
    response: &super::webhook::HttpResponse,
    ceiling: Duration,
) -> Option<Duration> {
    let header = response
        .header("Retry-After")
        .and_then(|value| value.trim().parse::<f64>().ok());
    let body = serde_json::from_str::<Value>(&response.body).ok();
    let body_value = body.as_ref().and_then(|value| {
        value
            .get("retry_after")
            .or_else(|| value.get("retryAfter"))
            .or_else(|| value.get("retry_after_ms"))
            .or_else(|| value.pointer("/error/data/retry_after"))
            .and_then(|value| {
                value
                    .as_f64()
                    .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
            })
    });
    let seconds = header.or(body_value)?;
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    Some(Duration::from_secs_f64(seconds).min(ceiling))
}

pub(crate) fn summarize_body(body: &str) -> String {
    let compact = body.trim();
    let truncated: String = compact.chars().take(200).collect();
    truncated
}

impl PlatformAdapter for WhatsAppAdapter {
    fn platform(&self) -> &'static str {
        "whatsapp"
    }

    fn handle_inbound(&mut self, message: &Value) -> Option<TurnRequest> {
        let data = message
            .get("data")
            .filter(|value| value.is_object())
            .unwrap_or(message);
        let chat_id = value_string(data.get("chatId"));
        if chat_id.is_empty() || is_broadcast_chat(&chat_id) {
            return None;
        }
        let is_group = data
            .get("isGroup")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let sender = {
            let primary = value_string(data.get("senderId"));
            if primary.is_empty() {
                value_string(data.get("from"))
            } else {
                primary
            }
        };
        if sender.is_empty() {
            return None;
        }
        // Allowlists. DM allowlist lives in `allowed_channels`, group chat allowlist in
        // `allowed_guilds`; empty lists fail closed and `*` is explicit wildcard.
        if !is_group {
            if !Self::allowed(
                &self.config.allowed_channels,
                &[sender.clone(), value_string(data.get("from"))],
            ) {
                return None;
            }
        } else if !Self::allowed(&self.config.allowed_guilds, &[chat_id.clone()]) {
            return None;
        }
        if is_group && self.config.trigger.require_mention {
            let body = value_string(data.get("body"));
            let free = self.free_response_chats.iter().any(|chat| chat == &chat_id);
            let slash = body.trim().starts_with('/');
            let reply = self.message_is_reply_to_bot(data);
            let mentions = self.message_mentions_bot(data);
            let pattern = self.matches_mention_patterns(&body);
            let spoken = data
                .get("spokenMention")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !(free || slash || reply || mentions || pattern || spoken) {
                return None;
            }
        }
        let message_id = value_string(data.get("messageId"));
        if self.remember_seen(&normalized_message_id(&chat_id, &message_id)) {
            return None;
        }
        let mut body = value_string(data.get("body"));
        if is_group {
            body = self.clean_bot_mentions(&body, data);
        }
        if data
            .get("fromOwner")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && !body.starts_with("[owner reply] ")
        {
            body = format!("[owner reply] {body}");
        }
        let kind = classify_bridge_message(data);
        let mut urls = string_list(data.get("mediaUrls"));
        if urls.is_empty() {
            let single = value_string(data.get("mediaUrl"));
            if !single.is_empty() {
                urls.push(single);
            }
        }
        let explicit_mime = value_string(data.get("mime")).trim().to_string();
        let default_mime = match kind {
            "PHOTO" => "image/jpeg",
            "VOICE" => "audio/ogg",
            "AUDIO" => "audio/mpeg",
            "VIDEO" => "video/mp4",
            _ => "application/octet-stream",
        };
        let attachments: Vec<InboundAttachment> = urls
            .iter()
            .enumerate()
            .map(|(index, url)| InboundAttachment {
                id: if message_id.is_empty() {
                    format!("{chat_id}:{index}")
                } else {
                    format!("{message_id}:{index}")
                },
                filename: url
                    .rsplit('/')
                    .next()
                    .filter(|name| !name.is_empty())
                    .unwrap_or("media")
                    .to_string(),
                mime: Some(if explicit_mime.is_empty() {
                    default_mime.to_string()
                } else {
                    explicit_mime.clone()
                }),
                url: url.clone(),
                size: 0,
            })
            .collect();
        if body.trim().is_empty() && attachments.is_empty() && kind == "TEXT" {
            return None;
        }
        let quoted = data
            .get("hasQuotedMessage")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let reply_to = if quoted {
            let id = value_string(data.get("quotedMessageId"));
            (!id.is_empty()).then_some(id)
        } else {
            None
        };
        let trimmed = body.trim();
        let command = if trimmed.starts_with('/') {
            trimmed
                .split_whitespace()
                .next()
                .and_then(|token| token.strip_prefix('/'))
                .filter(|name| !name.is_empty())
                .map(str::to_string)
        } else {
            None
        };
        let sender_name = {
            let name = value_string(data.get("senderName"));
            if name.is_empty() {
                sender.clone()
            } else {
                name
            }
        };
        Some(TurnRequest {
            platform: "whatsapp".into(),
            source: "whatsapp".into(),
            session_key: format!("whatsapp:{chat_id}"),
            guild_id: is_group.then(|| chat_id.clone()),
            channel_id: chat_id.clone(),
            parent_channel_id: None,
            author_id: sender,
            author_name: sender_name,
            text: body,
            attachments,
            reply_to,
            raw_id: message_id,
            command,
        })
    }

    fn deliver(&mut self, outbound: &OutboundMessage) -> Result<DeliveryAck, DeliveryError> {
        if outbound.text.trim().is_empty() && outbound.tool_output.is_none() {
            return Ok(DeliveryAck {
                message_ids: Vec::new(),
                chunks: 0,
            });
        }
        if let Some(key) = outbound.delivery_id.as_deref() {
            if let Some(ack) = self.deliveries.get(key) {
                return Ok(ack.clone());
            }
        }
        let chat_id = to_whatsapp_jid(&outbound.channel_id);
        if chat_id.is_empty() {
            return Err(DeliveryError::InvalidMessage("channel_id is empty".into()));
        }
        let mut text = outbound.text.clone();
        if let Some(tool) = &outbound.tool_output {
            if !text.is_empty() {
                text.push_str("\n\n");
            }
            if !tool.title.trim().is_empty() {
                text.push_str(tool.title.trim());
                text.push('\n');
            }
            text.push_str(&tool.body);
        }
        if text.trim().is_empty() {
            return Ok(DeliveryAck {
                message_ids: Vec::new(),
                chunks: 0,
            });
        }
        let formatted = format_message(&text);
        let limit = self.chunk_limit();
        let chunks = chunk_message(&formatted, limit);
        let chunks = if chunks.is_empty() {
            vec![formatted]
        } else {
            chunks
        };
        let mut message_ids = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            let reply_to = if index == 0 {
                outbound.reply_to.as_deref()
            } else {
                None
            };
            let id = self.post_send(chunk, &chat_id, reply_to)?;
            if !id.is_empty() {
                message_ids.push(id);
            }
        }
        let ack = DeliveryAck {
            message_ids,
            chunks: chunks.len(),
        };
        if let Some(key) = outbound.delivery_id.as_deref() {
            self.deliveries.insert(key.to_string(), ack.clone());
            self.delivery_order.push_back(key.to_string());
            let capacity = self.config.dedupe_capacity.max(1);
            while self.delivery_order.len() > capacity {
                if let Some(oldest) = self.delivery_order.pop_front() {
                    self.deliveries.remove(&oldest);
                }
            }
        }
        Ok(ack)
    }
}

fn normalized_message_id(chat_id: &str, message_id: &str) -> String {
    if message_id.is_empty() {
        String::new()
    } else {
        format!("{chat_id}:{message_id}")
    }
}
