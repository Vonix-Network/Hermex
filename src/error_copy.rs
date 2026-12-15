//! Operator-facing failure copy for provider turns and durable cron stores.
//!
//! Oracle: `hermes_cli/cli_chat_error_copy.py` (chat-panel two-line failure), `locales/en.yaml`
//! under `cli.error.*` (the exact English strings) and `cron/jobs_error_text.py` (scrub + bound
//! error text before it lands in `jobs.json` / `executions.db`).
//!
//! The copy tables are data, not branches: [`FailureReason::key`] maps a classifier verdict onto
//! the catalog key and [`template`] holds the oracle string for that key. Provider and model
//! default to the oracle's "the provider" / "the current model" filler.
//!
//! [`sanitize_persisted_error`] is the safety boundary for errors that outlive a restart. It is a
//! bounded credential scrubber (private-key blocks, URL userinfo and credential-named query
//! parameters, Bearer tokens, known token prefixes, credential-shaped assignments) capped at
//! [`MAX_PERSISTED_ERROR_CHARS`]; it deliberately errs toward redaction and, unlike the oracle's
//! regex engine, cannot fail, so there is no "redaction failed" placeholder path.

/// Same bound as the cron incident/delivery caps: enough to diagnose, never unbounded.
pub const MAX_PERSISTED_ERROR_CHARS: usize = 2_000;

/// Markers for a sanitized value.
pub const REDACTED: &str = "[REDACTED]";

/// Summary limit for the chat panel's `Details:` line (`_SUMMARY_LIMIT`).
pub const DETAIL_SUMMARY_LIMIT: usize = 120;

/// Failure codes minted by turn-loop sites rather than provider verdicts.
pub const SITE_FAILURE_CODES: [&str; 9] = [
    "context_overflow",
    "truncated",
    "invalid_response",
    "empty_response",
    "loop_error",
    "interpreter_shutdown",
    "session_busy",
    "gateway_connection",
    "host_error",
];

/// Classifier verdict (`agent/error_classifier.py::FailoverReason`) with copy in the catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FailureReason {
    Auth,
    AuthPermanent,
    Billing,
    ModelNotFound,
    RateLimit,
    UpstreamRateLimit,
    UpstreamBlocked,
    Overloaded,
    ServerError,
    Timeout,
    Unknown,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::AuthPermanent => "auth_permanent",
            Self::Billing => "billing",
            Self::ModelNotFound => "model_not_found",
            Self::RateLimit => "rate_limit",
            Self::UpstreamRateLimit => "upstream_rate_limit",
            Self::UpstreamBlocked => "upstream_blocked",
            Self::Overloaded => "overloaded",
            Self::ServerError => "server_error",
            Self::Timeout => "timeout",
            Self::Unknown => "unknown",
        }
    }

    /// Catalog key suffix; reasons that share copy point at one key.
    pub fn key(self) -> &'static str {
        reason_key(self.as_str())
    }
}

/// `FailoverReason.value` -> `cli.error.*` key suffix. Unknown reasons use `unknown`.
pub fn reason_key(reason: &str) -> &'static str {
    match reason {
        "auth" | "auth_permanent" => "auth",
        "billing" => "billing",
        "model_not_found" => "model_not_found",
        "rate_limit" | "upstream_rate_limit" => "rate_limit",
        "upstream_blocked" => "upstream_blocked",
        "overloaded" => "overloaded",
        "server_error" => "server_error",
        "timeout" => "timeout",
        _ => "unknown",
    }
}

/// The exact English catalog string for a `cli.error.*` key.
pub fn template(key: &str) -> &'static str {
    match key {
        "auth" => "Your {provider} key was rejected. Run `hermes model` to re-enter it.",
        "billing" => {
            "Your {provider} account is out of credit. Top up at the provider, or run /model to switch."
        }
        "model_not_found" => {
            "'{model}' isn't available on {provider}. Run /model to pick a valid model."
        }
        "rate_limit" => "Rate limited by {provider}; wait a minute or /model to switch.",
        "upstream_blocked" => "A firewall/CDN in front of {provider} blocked the request (not your key). Set a User-Agent via extra_headers, or /model to switch.",
        "overloaded" => {
            "{provider} is overloaded right now. Send /retry in a moment, or /model to switch."
        }
        "server_error" => {
            "{provider} had an internal error. Send /retry in a moment, or /model to switch."
        }
        "timeout" => "{provider} did not answer in time. Send /retry, or /model to switch.",
        _ => "The model request failed. Run /model to switch or `hermes doctor` to check the setup.",
    }
}

/// `cli.error.the_provider`.
pub const THE_PROVIDER: &str = "the provider";
/// `cli.error.the_current_model`.
pub const THE_CURRENT_MODEL: &str = "the current model";

const LAUNCH_CREDENTIALS_TEMPLATE: &str = "⚠️ This chat can't use the API key it was started with any more{detail}, so nothing can run in it. An open chat never switches to a different key on its own, so /retry fails the same way. Use /new to start a new chat on your current key.";

const AGENT_INIT_FAILED_TEMPLATE: &str = "Hermes couldn't start the model connection: {error}. Your message was not sent. Run `hermes doctor` to check the setup, or /model to pick a different provider.";

/// Two-line chat-panel text: a plain sentence with the fix, then `Details: <raw>`.
///
/// `failure_reason` is the verdict the turn loop already stamped on its result. When it is a
/// [`SITE_FAILURE_CODES`] entry the error text is already user-facing copy, so it is returned
/// verbatim. Without a stamped reason the result is `unknown`: this build has no error classifier,
/// and re-guessing from a summarised string would almost always land there anyway.
pub fn chat_error_response(
    error: &str,
    provider: &str,
    model: &str,
    failure_reason: Option<&str>,
) -> String {
    let stamped = failure_reason
        .map(str::trim)
        .filter(|reason| !reason.is_empty());
    if let Some(reason) = stamped {
        if SITE_FAILURE_CODES.contains(&reason) {
            let text = error.trim();
            if !text.is_empty() {
                return text.to_owned();
            }
        }
    }
    let key = stamped.map(reason_key).unwrap_or("unknown");
    let provider = blank_default(provider, THE_PROVIDER);
    let model = blank_default(model, THE_CURRENT_MODEL);
    let lead = template(key)
        .replace("{provider}", &provider)
        .replace("{model}", &model);
    format!(
        "{lead}\nDetails: {}",
        shorten(&refusal_text(error, None, None), Some(300))
    )
}

/// The refusal as the client shows it: the raw error plus the check that fired when the gateway
/// named one (`field`/`detail` from the JSON-RPC error `data`). A refusal with neither reads
/// exactly as before.
pub fn refusal_text(error: &str, field: Option<&str>, detail: Option<&str>) -> String {
    if error == "launch_credentials_unavailable" {
        let named = field
            .filter(|field| !field.is_empty())
            .map(|field| {
                let detail = detail
                    .filter(|detail| !detail.is_empty())
                    .unwrap_or("unavailable");
                format!(" ({field}: {detail})")
            })
            .unwrap_or_default();
        let text = LAUNCH_CREDENTIALS_TEMPLATE.replace("{detail}", &named);
        return if field.is_some_and(|field| !field.is_empty()) {
            format!("{text}\n\nDetails: launch_credentials_unavailable{named}")
        } else {
            text
        };
    }
    let field = field.unwrap_or_default().trim();
    let detail = detail.unwrap_or_default().trim();
    if field.is_empty() && detail.is_empty() {
        return error.to_owned();
    }
    let named = if field.is_empty() {
        "unnamed field"
    } else {
        field
    };
    if detail.is_empty() {
        format!("{error} ({named})")
    } else {
        format!("{error} ({named}: {detail})")
    }
}

/// Copy for a failed AIAgent build on the first message: the user's turn was dropped.
///
/// `limit` is `None` when the caller knows the detail is already bounded and ends in a repair
/// command (the oracle's `GatewayUnavailableError` path), `Some(DETAIL_SUMMARY_LIMIT)` otherwise.
pub fn agent_init_failure_message(error: &str, limit: Option<usize>) -> String {
    let text = shorten(&refusal_text(error, None, None), limit);
    let text = if text.is_empty() { "error" } else { &text };
    AGENT_INIT_FAILED_TEMPLATE.replace("{error}", text)
}

/// Scrub secrets from, and bound, error text bound for `jobs.json` / `executions.db`.
///
/// `None` stays `None`; an empty string stays empty. Redaction runs before the bound so a secret
/// cannot survive by straddling the truncation point.
pub fn sanitize_persisted_error(error: Option<&str>) -> Option<String> {
    let error = error?;
    if error.is_empty() {
        return Some(String::new());
    }
    let scrubbed = redact_credentials(error);
    Some(scrubbed.chars().take(MAX_PERSISTED_ERROR_CHARS).collect())
}

/// Scrub, in place, the sticky stamps a cron run outcome keeps (`last_failure`,
/// `last_fire_error`). Their `detail` is the field that can hold raw provider/stderr text.
pub fn scrub_retained_stamps(job: &mut serde_json::Value) {
    for key in ["last_failure", "last_fire_error"] {
        let Some(retained) = job.get_mut(key).and_then(serde_json::Value::as_object_mut) else {
            continue;
        };
        let Some(detail) = retained
            .get("detail")
            .and_then(serde_json::Value::as_str)
            .filter(|detail| !detail.is_empty())
        else {
            continue;
        };
        if let Some(scrubbed) = sanitize_persisted_error(Some(detail)) {
            retained.insert("detail".to_owned(), serde_json::Value::String(scrubbed));
        }
    }
}

fn blank_default<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.trim().is_empty() {
        default
    } else {
        value
    }
}

/// First non-empty line, truncated to `limit` characters with the oracle's ellipsis.
fn shorten(text: &str, limit: Option<usize>) -> String {
    let trimmed = text.trim();
    let first = trimmed.lines().next().unwrap_or_default();
    match limit {
        Some(limit) if limit > 0 && first.chars().count() > limit => {
            let mut short: String = first.chars().take(limit - 1).collect();
            while short.ends_with(char::is_whitespace) {
                short.pop();
            }
            short.push('…');
            short
        }
        _ => first.to_owned(),
    }
}

fn redact_credentials(text: &str) -> String {
    let text = redact_private_key_blocks(text);
    let text = redact_url_userinfo(&text);
    let text = redact_query_params(&text);
    let text = redact_bearer_tokens(&text);
    let text = redact_token_prefixes(&text);
    redact_assignments(&text)
}

fn redact_private_key_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_block = false;
    for line in text.split_inclusive('\n') {
        let newline = line.ends_with('\n');
        let body = line.trim_end_matches('\n');
        if in_block {
            if body.contains("-----END") && body.contains("PRIVATE KEY-----") {
                in_block = false;
                out.push_str(REDACTED);
                if newline {
                    out.push('\n');
                }
            }
            continue;
        }
        if body.contains("-----BEGIN") && body.contains("PRIVATE KEY-----") {
            in_block = true;
            continue;
        }
        out.push_str(line);
    }
    if in_block {
        out.push_str(REDACTED);
    }
    out
}

fn redact_url_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find("://") {
        let (before, after) = rest.split_at(index + 3);
        out.push_str(before);
        let end = after
            .find(|ch: char| {
                ch == '/' || ch == '?' || ch == '#' || ch == '"' || ch == '\'' || ch.is_whitespace()
            })
            .unwrap_or(after.len());
        let authority = &after[..end];
        match authority.rfind('@') {
            Some(at) => {
                out.push_str("***:***@");
                out.push_str(&authority[at + 1..]);
            }
            None => out.push_str(authority),
        }
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn redact_query_params(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'?' || byte == b'&' {
            out.push(byte as char);
            index += 1;
            let key_start = index;
            while index < bytes.len()
                && !matches!(bytes[index], b'=' | b'&' | b'#')
                && !bytes[index].is_ascii_whitespace()
            {
                index += 1;
            }
            let key = &text[key_start..index];
            if !key.is_empty() && index < bytes.len() && bytes[index] == b'=' {
                out.push_str(key);
                out.push('=');
                index += 1;
                let value_start = index;
                while index < bytes.len()
                    && !matches!(bytes[index], b'&' | b'#' | b'"' | b'\'' | b'>')
                    && !bytes[index].is_ascii_whitespace()
                {
                    index += 1;
                }
                if is_credential_key(key) {
                    out.push_str(REDACTED);
                } else {
                    out.push_str(&text[value_start..index]);
                }
            } else {
                out.push_str(key);
            }
            continue;
        }
        let ch = text[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn redact_bearer_tokens(text: &str) -> String {
    let lowercase = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0usize;
    while let Some(relative) = lowercase[cursor..].find("bearer ") {
        let start = cursor + relative + "bearer ".len();
        out.push_str(&text[cursor..start]);
        let end = text[start..]
            .find(|ch: char| {
                ch.is_whitespace() || ch == '"' || ch == '\'' || ch == ',' || ch == '}'
            })
            .map(|offset| start + offset)
            .unwrap_or(text.len());
        if end > start {
            out.push_str(REDACTED);
        }
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

const TOKEN_PREFIXES: [&str; 17] = [
    "sk-",
    "sk_",
    "ghp_",
    "gho_",
    "ghs_",
    "ghr_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "xoxs-",
    "AKIA",
    "ASIA",
    "AIza",
    "glpat-",
    "hf_",
];

fn redact_token_prefixes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        let boundary = index == 0
            || text[..index]
                .chars()
                .next_back()
                .is_some_and(|previous| !previous.is_alphanumeric() && previous != '_');
        if boundary {
            if let Some(prefix) = TOKEN_PREFIXES
                .iter()
                .find(|prefix| text[index..].starts_with(*prefix))
            {
                let body_start = index + prefix.len();
                let body_end = text[body_start..]
                    .find(|body: char| {
                        !(body.is_ascii_alphanumeric()
                            || matches!(body, '-' | '_' | '.' | '~' | '/' | '+' | '='))
                    })
                    .map(|offset| body_start + offset)
                    .unwrap_or(text.len());
                if body_end.saturating_sub(body_start) >= 4 {
                    out.push_str(REDACTED);
                    index = body_end;
                    continue;
                }
            }
        }
        out.push(ch);
        index += ch.len_utf8();
    }
    out
}

fn redact_assignments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut index = 0usize;
    while index < text.len() {
        let ch = text[index..]
            .chars()
            .next()
            .expect("index is a char boundary");
        if ch != '=' && ch != ':' {
            out.push(ch);
            index += ch.len_utf8();
            continue;
        }
        let key = out
            .trim_end_matches(|candidate: char| {
                !(candidate.is_alphanumeric() || candidate == '_' || candidate == '-')
            })
            .rsplit(|candidate: char| {
                !(candidate.is_alphanumeric() || candidate == '_' || candidate == '-')
            })
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        out.push(ch);
        index += ch.len_utf8();
        if !is_credential_key(&key) {
            continue;
        }
        let whitespace_start = index;
        while index < text.len() && is_blank_at(text, index) {
            index += 1;
        }
        out.push_str(&text[whitespace_start..index]);
        let Some(quote) = text[index..]
            .chars()
            .next()
            .filter(|ch| *ch == '"' || *ch == '\'')
        else {
            let value_start = index;
            while index < text.len()
                && !matches!(
                    text.as_bytes()[index],
                    b',' | b';' | b'&' | b'}' | b'\n' | b'\r'
                )
                && !is_blank_at(text, index)
            {
                index += text[index..]
                    .chars()
                    .next()
                    .expect("index is a char boundary")
                    .len_utf8();
            }
            if index > value_start {
                out.push_str(REDACTED);
            }
            continue;
        };
        out.push(quote);
        index += quote.len_utf8();
        let value_start = index;
        while index < text.len() {
            let candidate = text[index..]
                .chars()
                .next()
                .expect("index is a char boundary");
            if candidate == quote || candidate == '\n' || candidate == '\r' {
                break;
            }
            index += candidate.len_utf8();
        }
        if index > value_start {
            out.push_str(REDACTED);
        }
        if index < text.len() {
            if let Some(closing) = text[index..].chars().next().filter(|ch| *ch == quote) {
                out.push(closing);
                index += closing.len_utf8();
            }
        }
    }
    out
}

fn is_blank_at(text: &str, index: usize) -> bool {
    matches!(text.as_bytes().get(index), Some(b' ' | b'\t'))
}

fn is_credential_key(key: &str) -> bool {
    let key = key.trim().to_ascii_lowercase();
    matches!(
        key.as_str(),
        "key"
            | "api_key"
            | "apikey"
            | "api-key"
            | "access_key"
            | "access_token"
            | "token"
            | "secret"
            | "client_secret"
            | "password"
            | "passwd"
            | "credential"
            | "authorization"
            | "private_key"
    ) || key.contains("token")
        || key.contains("secret")
        || key.ends_with("_key")
        || key.ends_with("-key")
}
