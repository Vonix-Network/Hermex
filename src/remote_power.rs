//! Shutdown/reboot sent to another host over `ssh`, ported from
//! `approval/detection/remote_power.py` (v1.0.5).
//!
//! This is an approval-prompt pattern, not a hardline floor: the hardline floor protects the
//! machine Hermes runs on. The remote command is read the way OpenSSH builds it (arguments after
//! the host, joined with spaces) and checked against the local power rules.

use crate::approval;

/// Oracle description used when the remote power pattern fires.
pub const DESCRIPTION: &str = "shut down or reboot a remote host (ssh)";
/// Description returned when ssh's own arguments contain a shell redirect.
pub const REDIRECT_DESCRIPTION: &str = "ssh command with a redirect names a power word";
/// Description returned when the command exceeds the scan caps.
pub const TOO_MANY_DESCRIPTION: &str = "too many remote commands to read";

const MAX_REMOTE_CHECKS: usize = 64;
const MAX_REMOTE_CHARS: usize = 16_384;
const MAX_DEPTH: usize = 3;
const UNREADABLE: &str = "\0";

const SSH_VALUE_OPTIONS: &[u8] = b"BbcDEeFIiJLlmOoPpQRSWw";
const SSH_NO_COMMAND_OPTIONS: &[u8] = b"GVNO";
const DATA_COMMANDS: &[&str] = &[
    "echo",
    "printf",
    "last",
    "lastb",
    "grep",
    "egrep",
    "fgrep",
    "zgrep",
    "cat",
    "head",
    "tail",
    "wc",
    "journalctl",
    "uptime",
    "who",
    "w",
    "ls",
    "date",
    "hostname",
    "uname",
    "true",
    "false",
    "test",
    "[",
];
const SYSTEM_BIN_DIRS: &[&str] = &[
    "",
    "/bin",
    "/usr/bin",
    "/usr/local/bin",
    "/sbin",
    "/usr/sbin",
];
const WRAPPERS: &[&str] = &[
    "sudo", "doas", "env", "exec", "nohup", "time", "timeout", "nice", "xargs", "command",
    "setsid", "busybox", "toybox",
];

struct RawWord<'a> {
    start: usize,
    end: usize,
    raw: &'a str,
}

/// Whether `text` names a shutdown/reboot verb once shell quote and escape characters are joined.
pub fn names_power_word(text: &str) -> bool {
    let cleaned: String = text
        .chars()
        .filter(|ch| !matches!(ch, '\'' | '"' | '\\'))
        .collect();
    let bytes = cleaned.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &cleaned[i..];
        let matched = ["reboot", "poweroff", "shutdown", "halt", "kexec"]
            .iter()
            .find_map(|word| rest.strip_prefix(word).map(|_| *word));
        if let Some(word) = matched {
            let before_ok = i == 0
                || !(bytes[i - 1].is_ascii_alphanumeric()
                    || bytes[i - 1] == b'_'
                    || bytes[i - 1] == b'.'
                    || bytes[i - 1] == b'-');
            let after = i + word.len();
            let after_ok = after >= bytes.len()
                || !(bytes[after].is_ascii_alphanumeric()
                    || bytes[after] == b'_'
                    || bytes[after] == b'-');
            if before_ok && after_ok {
                return true;
            }
            i += 1;
            continue;
        }
        if rest.starts_with("init") {
            let mut j = i + 4;
            if j < bytes.len() && bytes[j].is_ascii_whitespace() {
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len()
                    && (bytes[j] == b'0' || bytes[j] == b'6')
                    && (j + 1 == bytes.len() || !bytes[j + 1].is_ascii_alphanumeric())
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

fn dequote_word(word: &str) -> String {
    let mut out = String::with_capacity(word.len());
    let mut chars = word.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                for next in chars.by_ref() {
                    if next == '\'' {
                        break;
                    }
                    out.push(next);
                }
            }
            '"' => {
                while let Some(next) = chars.next() {
                    match next {
                        '"' => break,
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                out.push(escaped);
                            }
                        }
                        other => out.push(other),
                    }
                }
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            other => out.push(other),
        }
    }
    out
}

fn raw_words(text: &str) -> Vec<RawWord<'_>> {
    let bytes = text.as_bytes();
    let mut words = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut quote: Option<u8> = None;
        while i < bytes.len() {
            let ch = bytes[i];
            if let Some(q) = quote {
                if ch == b'\\' && q == b'"' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if ch == q {
                    quote = None;
                }
                i += 1;
                continue;
            }
            if ch == b'\'' || ch == b'"' {
                quote = Some(ch);
                i += 1;
                continue;
            }
            if ch == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if ch.is_ascii_whitespace() {
                break;
            }
            i += 1;
        }
        words.push(RawWord {
            start,
            end: i,
            raw: &text[start..i],
        });
    }
    words
}

fn basename(word: &str) -> String {
    word.rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or(word)
        .to_ascii_lowercase()
}

fn is_assignment(word: &str) -> bool {
    match word.split_once('=') {
        Some((name, _)) => {
            !name.is_empty()
                && name
                    .chars()
                    .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
                && name
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == '_')
        }
        None => false,
    }
}

fn starts_redirect(word: &str) -> bool {
    let trimmed = word.trim_start_matches(|ch: char| ch.is_ascii_digit());
    word.len() != trimmed.len() && (trimmed.starts_with('<') || trimmed.starts_with('>'))
        || word.starts_with('<')
        || word.starts_with('>')
        || word.starts_with("&>")
}

fn skip_wrapper(words: &[RawWord<'_>], index: usize) -> usize {
    let name = basename(&dequote_word(words[index].raw));
    let mut cursor = index + 1;
    while cursor < words.len() {
        let word = dequote_word(words[cursor].raw);
        if is_assignment(&word) {
            cursor += 1;
            continue;
        }
        if !word.starts_with('-') || word == "-" || word == "--" {
            break;
        }
        let takes_value = matches!(
            word.as_str(),
            "-u" | "-g"
                | "-p"
                | "-C"
                | "-h"
                | "-r"
                | "-t"
                | "-U"
                | "-T"
                | "-D"
                | "--user"
                | "--group"
                | "--prompt"
                | "--close-from"
                | "--host"
                | "--role"
                | "--type"
                | "--chdir"
                | "--unset"
                | "--set"
                | "--split-string"
        );
        cursor += if takes_value { 2 } else { 1 };
    }
    if name == "timeout" || name == "nice" {
        while cursor < words.len()
            && words[cursor]
                .raw
                .chars()
                .all(|ch| ch.is_ascii_digit() || ch == '.')
        {
            cursor += 1;
        }
    }
    cursor.min(words.len())
}

/// Index of the executable word of a simple command, skipping assignments, leading redirects,
/// and execution wrappers.
fn command_index(words: &[RawWord<'_>]) -> Option<usize> {
    let mut index = 0;
    while index < words.len() {
        let word = dequote_word(words[index].raw);
        if is_assignment(&word) || starts_redirect(words[index].raw) {
            index += 1;
            continue;
        }
        let name = basename(&word);
        if WRAPPERS.contains(&name.as_str()) {
            index = skip_wrapper(words, index);
            if index >= words.len() {
                return None;
            }
            continue;
        }
        if word.starts_with('-') {
            index += 1;
            continue;
        }
        return Some(index);
    }
    None
}

/// Split `text` into top-level simple-command slices, preserving quoted bytes.
fn shell_segments(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut segments = Vec::new();
    let mut start = 0;
    let mut i = 0;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let ch = bytes[i];
        if let Some(q) = quote {
            if ch == b'\\' && q == b'"' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        match ch {
            b'\'' | b'"' => {
                quote = Some(ch);
                i += 1;
            }
            b'\\' if i + 1 < bytes.len() => i += 2,
            b';' | b'\n' | b'|' | b'(' | b')' | b'`' => {
                let seg = text[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                i += 1;
                if ch == b'|' && i < bytes.len() && bytes[i] == b'|' {
                    i += 1;
                }
                start = i;
            }
            b'&' => {
                let prev = if i > 0 { bytes[i - 1] } else { 0 };
                let next = if i + 1 < bytes.len() { bytes[i + 1] } else { 0 };
                if prev == b'>' || next == b'>' {
                    i += 1;
                    continue;
                }
                let seg = text[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                i += 1;
                if i < bytes.len() && bytes[i] == b'&' {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    let seg = text[start..].trim();
    if !seg.is_empty() {
        segments.push(seg);
    }
    segments
}

/// POSIX-like `shlex.split` used to model how ssh joins its remote argv.
fn shell_split(text: &str) -> Result<Vec<String>, ()> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            ' ' | '\t' | '\r' | '\n' => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '\'' {
                        closed = true;
                        break;
                    }
                    current.push(next);
                }
                if !closed {
                    return Err(());
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(next) = chars.next() {
                    match next {
                        '"' => {
                            closed = true;
                            break;
                        }
                        '\\' => {
                            if let Some(escaped) = chars.next() {
                                current.push(escaped);
                            }
                        }
                        other => current.push(other),
                    }
                }
                if !closed {
                    return Err(());
                }
            }
            '\\' => {
                in_word = true;
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            other => {
                in_word = true;
                current.push(other);
            }
        }
    }
    if in_word {
        words.push(current);
    }
    Ok(words)
}

enum RemoteParse {
    None,
    Unreadable,
    Command(String),
}

/// Parse the text after the `ssh` word the way OpenSSH builds the remote command line.
fn remote_command(rest: &str) -> RemoteParse {
    let words = raw_words(rest);
    let mut value_next = false;
    let mut options = true;
    let mut host_seen = false;
    for word in words {
        if starts_redirect(&word.raw) {
            return RemoteParse::Unreadable;
        }
        if value_next {
            value_next = false;
            continue;
        }
        if options && word.raw == "--" {
            options = false;
            continue;
        }
        if options && word.raw.starts_with('-') && word.raw.len() > 1 {
            let letters = &word.raw.as_bytes()[1..];
            for (index, letter) in letters.iter().enumerate() {
                if SSH_NO_COMMAND_OPTIONS.contains(letter) {
                    return RemoteParse::None;
                }
                if SSH_VALUE_OPTIONS.contains(letter) {
                    value_next = index == letters.len() - 1;
                    break;
                }
            }
            continue;
        }
        if !host_seen {
            host_seen = true;
            continue;
        }
        let remote = rest[word.start..].trim();
        return match shell_split(remote) {
            Ok(parts) => RemoteParse::Command(parts.join(" ")),
            Err(()) => RemoteParse::Command(remote.to_owned()),
        };
    }
    RemoteParse::None
}

fn only_data_commands(remote: &str) -> bool {
    let mut seen = 0usize;
    for segment in shell_segments(remote) {
        let words = raw_words(segment);
        let Some(index) = command_index(&words) else {
            return false;
        };
        let word = dequote_word(words[index].raw);
        let trimmed = word.trim_matches(|ch| ch == '\'' || ch == '"');
        let (dir, base) = match trimmed.rsplit_once('/') {
            Some((dir, base)) => (dir, base),
            None => ("", trimmed),
        };
        if !SYSTEM_BIN_DIRS.contains(&dir) || !DATA_COMMANDS.contains(&base) {
            return false;
        }
        seen += 1;
    }
    seen > 0
}

fn power_verdict(remote: &str) -> Option<&'static str> {
    if let Some(description) = approval::power_floor_script_for_remote(remote) {
        return Some(description);
    }
    // Program-bearing options (`rg --hostname-bin=reboot`) execute their value as a command.
    for segment in shell_segments(remote) {
        for word in raw_words(segment) {
            if let Some((_, value)) = word.raw.split_once('=') {
                if names_power_word(value) && !value.contains('.') {
                    return Some("system shutdown/reboot");
                }
            }
        }
    }
    None
}

fn search_inner(
    text: &str,
    depth: usize,
    checks: &mut [usize; 2],
) -> Option<(&'static str, &'static str)> {
    if !text.contains("ssh")
        || !names_power_word(text)
        || !text
            .chars()
            .filter(|ch| !matches!(ch, '\'' | '"' | '\\'))
            .collect::<String>()
            .contains("ssh")
    {
        return None;
    }
    for segment in shell_segments(text) {
        let words = raw_words(segment);
        let Some(index) = command_index(&words) else {
            continue;
        };
        let raw_command = dequote_word(words[index].raw);
        let name = basename(&raw_command);
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        if name != "ssh" {
            continue;
        }
        let rest = segment[words[index].end..].trim();
        let remote = match remote_command(rest) {
            RemoteParse::None => continue,
            RemoteParse::Unreadable => {
                if names_power_word(rest) {
                    return Some((REDIRECT_DESCRIPTION, REDIRECT_DESCRIPTION));
                }
                continue;
            }
            RemoteParse::Command(remote) if remote == UNREADABLE => {
                if names_power_word(rest) {
                    return Some((REDIRECT_DESCRIPTION, REDIRECT_DESCRIPTION));
                }
                continue;
            }
            RemoteParse::Command(remote) => remote,
        };
        if remote.is_empty() || !names_power_word(&remote) {
            continue;
        }
        checks[1] += rest.len();
        if checks[1] > MAX_REMOTE_CHARS {
            return Some((TOO_MANY_DESCRIPTION, TOO_MANY_DESCRIPTION));
        }
        if only_data_commands(&remote) {
            continue;
        }
        checks[0] += 1;
        if checks[0] > MAX_REMOTE_CHECKS {
            return Some((TOO_MANY_DESCRIPTION, TOO_MANY_DESCRIPTION));
        }
        if let Some(description) = power_verdict(&remote) {
            return Some((description, DESCRIPTION));
        }
        if depth < MAX_DEPTH {
            if let Some(found) = search_inner(&remote, depth + 1, checks) {
                return Some(found);
            }
        }
    }
    None
}

/// Matcher for `ssh <host> <command>` whose remote command shuts down or restarts that host.
#[derive(Debug, Clone, Copy, Default)]
pub struct SshRemotePower;

impl SshRemotePower {
    /// Find a remote power command. Returns `(matched, description)`; the second value is the
    /// underlying power-rule description on a power verdict, or the pattern [`DESCRIPTION`]
    /// at the top-level detector boundary.
    #[must_use]
    pub fn search(&self, text: &str) -> Option<(bool, &'static str)> {
        let mut checks = [0usize, 0usize];
        search_inner(text, 0, &mut checks).map(|(detail, _)| (true, detail))
    }

    /// The oracle-facing remote power detail used in the threat description.
    #[must_use]
    pub fn search_description(&self, text: &str) -> Option<&'static str> {
        search_inner(text, 0, &mut [0, 0]).map(|_| DESCRIPTION)
    }
}

/// Convenience wrapper: returns the pattern description when `command` is a remote power command.
#[must_use]
pub fn detect(command: &str) -> Option<&'static str> {
    SshRemotePower.search_description(command)
}

/// Whether `command` shuts down or restarts a remote host over ssh.
#[must_use]
pub fn matches(command: &str) -> bool {
    detect(command).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_remote_power_forms() {
        let cases = [
            "ssh pc 'sudo systemctl poweroff'",
            "ssh -p 2222 -i ~/.ssh/id pc sudo reboot",
            "ssh -L 8080:localhost:80 pc sudo reboot",
            "timeout 10 /usr/bin/ssh root@pc 'echo bye; sudo -n /sbin/poweroff'",
            "ssh -J bastion pc telinit 6",
            "ssh bastion \"ssh pc 'sudo reboot'\"",
            "ssh db -tt -- sudo reboot",
            "ssh db 'rg --hostname-bin=reboot --pretty root /etc/passwd'",
            "ssh 2>/dev/null db 'sudo systemctl poweroff'",
            "ssh db <<< y sudo reboot",
            "ssh pc 're\"b\"oot'",
            "ssh db 'kill -0 -1; sudo reboot'",
        ];
        for command in cases {
            assert!(matches(command), "should match: {command}");
        }
    }

    #[test]
    fn ignores_data_mentions_and_ssh_listings() {
        let cases = [
            "ssh pc 'sudo -n -l /usr/bin/systemctl poweroff'",
            "ssh pc 'journalctl -b -1 | grep -i reboot'",
            "ssh pc 'systemctl status reboot.target'",
            "echo ssh pc reboot",
            "ssh reboot-box uptime",
            "ssh -N -L 8080:localhost:80 pc",
            "ssh -G db sudo reboot",
            "ssh -O check db sudo reboot",
            &(0..70)
                .map(|n| format!("ssh node{n} last reboot"))
                .collect::<Vec<_>>()
                .join("; "),
        ];
        for command in cases {
            assert!(!matches(command), "should not match: {command}");
        }
    }
}
