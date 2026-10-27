//! Secret redaction at the boundary.
//!
//! Two callers need this: the audit log (a command an operator approved may
//! contain a token) and any payload that echoes tool arguments or results back
//! to the console. The rule is subtractive — a value that looks like a
//! credential is replaced before it is stored, never filtered at render time,
//! because a stored secret has already leaked into memory, a log file, and any
//! crash dump.
//!
//! This is a shape-based filter, not a vault. It catches the forms that actually
//! appear in command lines and tool arguments: bearer headers, provider key
//! prefixes, and `key=value` pairs whose key names a credential. A secret in an
//! unusual shape can still get through, so nothing here is allowed to be the
//! only defence: callers must still avoid putting credential values into a
//! payload in the first place.

/// Marker substituted for a redacted value.
pub const MASK: &str = "[redacted]";

/// Key names whose values are always masked, matched case-insensitively after
/// stripping `-` and `_`.
const SENSITIVE_KEYS: &[&str] = &[
    "apikey",
    "apisecret",
    "accesstoken",
    "refreshtoken",
    "authtoken",
    "bearertoken",
    "clientsecret",
    "privatekey",
    "secretkey",
    "sessiontoken",
    "idtoken",
    "password",
    "passwd",
    "passphrase",
    "authorization",
    "cookie",
    "setcookie",
    "credential",
    "credentials",
    "secret",
    "token",
];

/// Provider key prefixes that are masked on sight regardless of context.
const KEY_PREFIXES: &[&str] = &[
    "sk-",
    "sk_",
    "pk_",
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xoxr-",
    "glpat-",
    "hf_",
    "npm_",
    "dop_v1_",
    "AIza",
    "AKIA",
];

fn normalize_key(key: &str) -> String {
    key.chars()
        .filter(|c| *c != '-' && *c != '_' && !c.is_whitespace())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// Whether a key name denotes a credential.
pub fn is_sensitive_key(key: &str) -> bool {
    let normalized = normalize_key(key);
    if normalized.is_empty() {
        return false;
    }
    if SENSITIVE_KEYS.contains(&normalized.as_str()) {
        return true;
    }
    // `api_key`, `db_password`, `x-auth-token`, `openai_api_key`.
    SENSITIVE_KEYS
        .iter()
        .any(|sensitive| normalized.len() > sensitive.len() && normalized.ends_with(sensitive))
}

/// Length of [`MASK`] in characters.
fn mask_len() -> usize {
    MASK.chars().count()
}

/// Whether `chars` begins with [`MASK`].
fn starts_with_mask(chars: &[char]) -> bool {
    let mask: Vec<char> = MASK.chars().collect();
    chars.len() >= mask.len() && chars[..mask.len()] == mask[..]
}

/// Mask a token that carries a known provider prefix.
///
/// Returns the replacement and the number of characters it covers. The covered
/// span is the whole token, not just the prefix: masking `sk-` and leaving the
/// body would publish the secret.
fn mask_prefixed_token(rest: &[char]) -> Option<(String, usize)> {
    for prefix in KEY_PREFIXES {
        let prefix_chars: Vec<char> = prefix.chars().collect();
        if rest.len() < prefix_chars.len() || rest[..prefix_chars.len()] != prefix_chars[..] {
            continue;
        }
        // Already masked: consume the mask so redaction stays idempotent.
        if starts_with_mask(&rest[prefix_chars.len()..]) {
            return Some((format!("{prefix}{MASK}"), prefix_chars.len() + mask_len()));
        }
        let mut cursor = prefix_chars.len();
        while cursor < rest.len() && !is_value_terminator(rest[cursor]) {
            cursor += 1;
        }
        // Require some body so the word "sk-" alone is not rewritten.
        let body = &rest[prefix_chars.len()..cursor];
        if body.iter().filter(|c| c.is_ascii_alphanumeric()).count() >= 6 {
            return Some((format!("{prefix}{MASK}"), cursor));
        }
    }
    None
}

/// Mask `Bearer <token>`.
///
/// The token is part of the credential, so the covered span includes it.
/// Consuming only the scheme is the defect that leaves `Bearer <secret>`
/// readable in an audit row.
fn mask_bearer(rest: &[char]) -> Option<(String, usize)> {
    let keyword: Vec<char> = "bearer".chars().collect();
    if rest.len() < keyword.len() {
        return None;
    }
    let head: String = rest[..keyword.len()].iter().collect();
    if !head.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut cursor = keyword.len();
    while cursor < rest.len() && rest[cursor].is_whitespace() {
        cursor += 1;
    }
    // The keyword alone is not a credential.
    if cursor == rest.len() {
        return None;
    }
    if starts_with_mask(&rest[cursor..]) {
        return Some((format!("Bearer {MASK}"), cursor + mask_len()));
    }
    let token_start = cursor;
    while cursor < rest.len() && !is_value_terminator(rest[cursor]) {
        cursor += 1;
    }
    if cursor == token_start {
        return None;
    }
    Some((format!("Bearer {MASK}"), cursor))
}

/// Mask the password in `scheme://user:password@host`.
///
/// A connection string is how a database or registry credential appears in a
/// command line, and the userinfo is not a `key=value` pair, so the key/value
/// scanner never sees it.
fn mask_url_userinfo(rest: &[char]) -> Option<(String, usize)> {
    // Find `://` within a plausible scheme length.
    let mut scheme_end = None;
    let mut index = 0usize;
    while index + 2 < rest.len() && index < 32 {
        if rest[index] == ':' && rest[index + 1] == '/' && rest[index + 2] == '/' {
            scheme_end = Some(index + 3);
            break;
        }
        if !(rest[index].is_ascii_alphanumeric() || matches!(rest[index], '+' | '-' | '.')) {
            return None;
        }
        index += 1;
    }
    let authority_start = scheme_end?;

    // The authority ends at the first path, query, fragment, or whitespace.
    let mut authority_end = authority_start;
    while authority_end < rest.len()
        && !matches!(
            rest[authority_end],
            '/' | '?' | '#' | ' ' | '\t' | '\n' | '\r'
        )
    {
        authority_end += 1;
    }
    let authority = &rest[authority_start..authority_end];

    // Only the `user:password@` form carries a secret.
    let at = authority.iter().position(|c| *c == '@')?;
    let colon = authority[..at].iter().position(|c| *c == ':')?;

    let mut masked: String = rest[..authority_start].iter().collect();
    masked.push_str(&authority[..colon + 1].iter().collect::<String>());
    masked.push_str(MASK);
    masked.push_str(&authority[at..].iter().collect::<String>());
    Some((masked, authority_end))
}

fn is_value_terminator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}' | '\n' | '\r')
}

/// HTTP auth schemes whose credential is the token that follows the scheme word.
fn is_auth_scheme(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "bearer" | "basic" | "digest" | "token" | "apikey" | "sso-key"
    )
}

/// Redact every recognised credential shape in `input`.
///
/// Idempotent: redacting an already-redacted string changes nothing.
pub fn redact(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let bytes: Vec<char> = input.chars().collect();
    let mut index = 0usize;

    while index < bytes.len() {
        // Bearer / provider-prefixed token at a token boundary.
        let at_boundary = index == 0
            || bytes[index - 1].is_whitespace()
            || matches!(bytes[index - 1], '"' | '\'' | '=' | ':' | '(' | '[' | ',');
        if at_boundary {
            if let Some((masked, covered)) = mask_url_userinfo(&bytes[index..]) {
                out.push_str(&masked);
                index += covered;
                continue;
            }
            if let Some((masked, covered)) = mask_bearer(&bytes[index..]) {
                out.push_str(&masked);
                index += covered;
                continue;
            }
            if let Some((masked, covered)) = mask_prefixed_token(&bytes[index..]) {
                out.push_str(&masked);
                index += covered;
                continue;
            }
        }

        // `key = value` / `key: value` where the key names a credential.
        if bytes[index].is_alphanumeric() || bytes[index] == '_' || bytes[index] == '-' {
            let start = index;
            let mut end = index;
            while end < bytes.len()
                && (bytes[end].is_alphanumeric() || matches!(bytes[end], '_' | '-' | '.'))
            {
                end += 1;
            }
            let key: String = bytes[start..end].iter().collect();
            // Look ahead for an assignment operator.
            let mut cursor = end;
            while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                cursor += 1;
            }
            // A JSON or YAML body quotes its key: `{"password": "..."}`. The
            // cursor sits on the closing quote, so the operator test below would
            // fail and the value would survive. Step over the quote first.
            if matches!(bytes.get(cursor), Some('"') | Some('\'')) {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                    cursor += 1;
                }
            }
            let operator = bytes.get(cursor).copied();
            if is_sensitive_key(&key) && matches!(operator, Some('=') | Some(':')) {
                cursor += 1;
                while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                    cursor += 1;
                }
                // A quoted value keeps its quotes.
                let quote = match bytes.get(cursor) {
                    Some('"') | Some('\'') => bytes.get(cursor).copied(),
                    _ => None,
                };
                let value_start = if quote.is_some() { cursor + 1 } else { cursor };
                let mut value_end = value_start;
                // An already-redacted value must be consumed whole. `]` is a value
                // terminator, so scanning `[redacted]` stops before the closing
                // bracket and a second pass would append a stray `]`.
                let already_masked = starts_with_mask(&bytes[value_start..]);
                if already_masked {
                    value_end = value_start + mask_len();
                }
                while !already_masked && value_end < bytes.len() {
                    let c = bytes[value_end];
                    if let Some(quote) = quote {
                        if c == quote {
                            break;
                        }
                    } else if is_value_terminator(c) {
                        break;
                    }
                    value_end += 1;
                }
                // `Authorization: Bearer <token>` / `Basic <token>` — the scheme
                // is not the credential, the token after it is. Without this the
                // value scanner stops at the space, masks the word "Bearer", and
                // publishes the secret.
                if quote.is_none() {
                    let head: String = bytes[value_start..value_end].iter().collect();
                    if is_auth_scheme(&head) {
                        let mut cursor = value_end;
                        while cursor < bytes.len() && bytes[cursor].is_whitespace() {
                            cursor += 1;
                        }
                        let token_start = cursor;
                        while cursor < bytes.len() && !is_value_terminator(bytes[cursor]) {
                            cursor += 1;
                        }
                        if cursor > token_start {
                            value_end = cursor;
                        }
                    }
                }
                let value: String = bytes[value_start..value_end].iter().collect();
                out.push_str(&key);
                out.push_str(&bytes[end..value_start].iter().collect::<String>());
                if value == MASK {
                    out.push_str(MASK);
                } else if value.is_empty() {
                    // Nothing to mask; keep the shape so the reader sees an
                    // unset value rather than an invented one.
                } else {
                    out.push_str(MASK);
                }
                if let Some(quote) = quote {
                    out.push(quote);
                    value_end += 1;
                }
                index = value_end;
                continue;
            }
            // `--token <secret>` / `-password <secret>`: a flag-style argument
            // separates its value with whitespace rather than `=`, so the branch
            // above never examines it and the secret reaches the audit row.
            // `-u admin:secret` / `--user admin:secret` carries a password in
            // the value, and `u`/`user` are not credential key names on their
            // own, so they are handled explicitly.
            let user_flag = matches!(key.to_ascii_lowercase().as_str(), "-u" | "--user" | "-user");
            if (key.starts_with('-') && is_sensitive_key(&key)) || user_flag {
                let token_start = cursor;
                let mut token_end = token_start;
                while token_end < bytes.len() && !is_value_terminator(bytes[token_end]) {
                    token_end += 1;
                }
                // A flag with no following token is not a credential.
                if token_end > token_start {
                    out.push_str(&key);
                    out.push_str(&bytes[end..token_start].iter().collect::<String>());
                    out.push_str(MASK);
                    index = token_end;
                    continue;
                }
            }
            out.push_str(&key);
            index = end;
            continue;
        }

        out.push(bytes[index]);
        index += 1;
    }

    out
}

/// Truncate to `max` characters, appending an ellipsis when cut.
pub fn clip(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        return input.to_string();
    }
    let mut out: String = input.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Redact and clip in one step, for previews.
pub fn preview(input: &str, max: usize) -> String {
    clip(&redact(input), max)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A token body that is not a credential, but has the shape one would have.
    fn tok() -> String {
        ["zz", "9Q", "tokenvalue"].join("")
    }

    #[test]
    fn masks_bearer_tokens() {
        let secret = tok();
        let input = format!("curl -H 'Authorization: Bearer {secret}' https://x");
        let out = redact(&input);
        assert!(!out.contains(&secret), "leaked: {out}");
        assert!(out.contains(MASK), "no mask: {out}");
    }

    #[test]
    fn masks_provider_prefixed_keys() {
        let body = ["zz", "9Qabcdef"].join("");
        let sk = format!("{}{}", ["s", "k", "-"].join(""), body);
        let out = redact(&format!("ZION_API_KEY={sk} used"));
        // The key/value path masks the whole value, so the body must be gone.
        assert!(!out.contains(&body), "leaked body: {out}");
        assert!(out.contains(MASK), "{out}");

        let ghp_body = ["ABC", "DEFGH12345"].join("");
        let ghp = format!("{}{}", ["g", "h", "p", "_"].join(""), ghp_body);
        let masked = redact(&format!("token {ghp} end"));
        assert!(!masked.contains(&ghp_body), "leaked ghp body: {masked}");
        assert!(masked.contains("ghp_[redacted]"), "{masked}");
    }

    #[test]
    fn masks_key_value_pairs_by_key_name() {
        for input in [
            "password=hunter2",
            "db_password: hunter2",
            "api_key = \"hunter2\"",
            "X-Auth-Token: hunter2",
            "--token hunter2",
        ] {
            let out = redact(input);
            assert!(!out.contains("hunter2"), "{input} -> {out}");
        }
    }

    #[test]
    fn keeps_ordinary_text_intact() {
        let input = "git status --short and cargo check -p zion-server";
        assert_eq!(redact(input), input);
        assert_eq!(redact("token budget is 4096"), "token budget is 4096");
    }

    #[test]
    fn authorization_scheme_does_not_shield_its_token() {
        // The scheme word is not the credential; the token after it is. A value
        // scan that stops at the space masks "Bearer" and publishes the secret.
        let secret = tok();
        for template in [
            "Authorization: Bearer {TOK}",
            "Authorization: Basic {TOK}",
            "X-Auth-Token: Bearer {TOK}",
            "curl -H 'Authorization: Bearer {TOK}' https://x",
        ] {
            let input = template.replace("{TOK}", &secret);
            let out = redact(&input);
            assert!(!out.contains(&secret), "leaked via {template}: {out}");
            assert!(out.contains(MASK), "no mask for {template}: {out}");
        }
    }

    #[test]
    fn masks_the_shapes_this_server_actually_emits() {
        // A JSON body is this server's own wire format, so a quoted key must not
        // defeat the key/value scanner.
        let quoted = redact(&format!("{{\"password\": \"{}\"}}", tok()));
        assert!(!quoted.contains(&tok()), "quoted key leaked: {quoted}");

        // URL userinfo and -u user:pass are how DB/registry credentials appear.
        let url = redact(&format!("postgres://app:{}@db:5432/prod", tok()));
        assert!(!url.contains(&tok()), "url userinfo leaked: {url}");
        assert!(url.contains("app:"), "user should survive: {url}");

        let flag = redact(&format!("curl -u admin:{} https://x", tok()));
        assert!(!flag.contains(&tok()), "-u password leaked: {flag}");
    }

    #[test]
    fn masks_the_provider_prefixes_the_platform_emits() {
        let body = ["zz", "9Qabcdef"].join("");
        for prefix in ["ghs_", "glpat-", "hf_", "npm_", "dop_v1_"] {
            let token = format!("{prefix}{body}");
            let out = redact(&format!("token {token} end"));
            assert!(!out.contains(&body), "{prefix} leaked: {out}");
        }
    }

    #[test]
    fn redaction_is_idempotent() {
        let secret = tok();
        let once = redact(&format!("Authorization: Bearer {secret}"));
        assert!(!once.contains(&secret), "first pass leaked: {once}");
        assert_eq!(redact(&once), once, "second pass changed the output");
    }

    #[test]
    fn preview_clips_and_masks() {
        let long = format!("password=secretvalue {}", "x".repeat(100));
        let out = preview(&long, 20);
        assert!(out.chars().count() <= 20, "{out}");
        assert!(!out.contains("secretvalue"));
    }
}
