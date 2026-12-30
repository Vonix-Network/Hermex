//! Top-level one-shot query transport.
//!
//! Upstream accepts a single prompt at the top level (`-z/--oneshot PROMPT`)
//! and the same query/file pair on `chat` (`-q/--query`, `--query-file`).
//! The port's clap tree only declares the chat form, so a top-level one-shot
//! invocation is normalised into `chat` before clap (or the front door) sees
//! it. Query-file contents are read here, which is what gives the transport
//! its `exit 2` contract for an unreadable or empty file: argparse owns usage
//! errors, while a provider/turn failure stays `exit 1` in `main`.

use super::frontdoor::FrontDoorError;
use super::CliError;
use std::ffi::OsString;
use std::io::{IsTerminal, Read};

pub fn normalize(raw: Vec<OsString>) -> Result<Vec<OsString>, CliError> {
    if raw.is_empty() {
        return Ok(raw);
    }
    let tokens = raw
        .iter()
        .map(|token| token.to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    let mut prefix = vec![raw[0].clone()];
    let mut pass_through: Vec<OsString> = Vec::new();
    let mut query: Option<String> = None;
    let mut query_file: Option<String> = None;
    let mut json = false;
    let mut saw_oneshot = false;
    let mut force_repl = false;
    let mut index = 1;

    while index < raw.len() {
        let token = tokens[index].as_str();
        if token == "--" {
            break;
        }
        if !token.starts_with('-') || token == "-" {
            if token == "chat" && !pass_through.is_empty() {
                let mut rewritten = prefix;
                rewritten.push(OsString::from("chat"));
                rewritten.extend(pass_through);
                rewritten.extend(raw[index + 1..].iter().cloned());
                return Ok(rewritten);
            }
            // A real subcommand follows: this is not a top-level one-shot/bare invocation.
            return Ok(raw);
        }

        let (flag, inline_value) = match token.split_once('=') {
            Some((flag, value)) => (flag, Some(value.to_owned())),
            None => (token, None),
        };
        match flag {
            "-h" | "--help" | "-V" | "--version" => return Ok(raw),
            "-p" | "--profile" | "--ignore-user-config" => {
                if inline_value.is_some() || flag == "--ignore-user-config" {
                    prefix.push(raw[index].clone());
                    index += 1;
                } else {
                    let Some(value) = next_value(&tokens, index)? else {
                        return Ok(raw);
                    };
                    prefix.push(raw[index].clone());
                    prefix.push(OsString::from(value));
                    index += 2;
                }
            }
            "-q" | "--query" | "-z" | "--oneshot" => {
                let Some(value) = inline_value.or(next_value(&tokens, index)?) else {
                    return Ok(raw);
                };
                if query.replace(value).is_some() {
                    return Err(usage_error(format!(
                        "Error: {flag} may be given only once\n"
                    )));
                }
                saw_oneshot = true;
                index += 1 + usize::from(tokens[index].split_once('=').is_none());
            }
            "--query-file" => {
                let Some(value) = inline_value.or(next_value(&tokens, index)?) else {
                    return Ok(raw);
                };
                if query_file.replace(value).is_some() {
                    return Err(usage_error(
                        "Error: --query-file may be given only once\n".to_owned(),
                    ));
                }
                saw_oneshot = true;
                index += 1 + usize::from(tokens[index].split_once('=').is_none());
            }
            "--json" => {
                json = true;
                index += 1;
            }
            "-m" | "--model" | "--provider" | "--base-url" | "-r" | "--resume" | "--reasoning"
            | "-t" | "--toolsets" | "-s" | "--skills" | "--api-key" | "--in" | "--max-turns"
            | "--run-budget" | "--source" | "--usage-file" | "--cpu-profile" | "--image" => {
                let Some(value) = inline_value.or(next_value(&tokens, index)?) else {
                    return Ok(raw);
                };
                let canonical = match flag {
                    "-r" => "--resume",
                    other => other,
                };
                pass_through.push(OsString::from(canonical));
                pass_through.push(OsString::from(value));
                index += 1 + usize::from(tokens[index].split_once('=').is_none());
            }
            "-c" | "--continue" => {
                if let Some(value) = inline_value {
                    pass_through.push(OsString::from("--continue"));
                    pass_through.push(OsString::from(value));
                    index += 1;
                } else if let Some(next) = tokens.get(index + 1) {
                    if !next.starts_with('-') && next != "chat" {
                        pass_through.push(OsString::from("--continue"));
                        pass_through.push(OsString::from(next.clone()));
                        index += 2;
                    } else {
                        pass_through.push(OsString::from("--continue"));
                        index += 1;
                    }
                } else {
                    pass_through.push(OsString::from("--continue"));
                    index += 1;
                }
            }
            "--tui"
            | "--native"
            | "--tui-native"
            | "--cli"
            | "--dev"
            | "--no-restore-cwd"
            | "--create-if-missing"
            | "--accept-hooks"
            | "--checkpoints"
            | "--yolo"
            | "--pass-session-id"
            | "--ignore-rules"
            | "--safe-mode"
            | "-w"
            | "--worktree"
            | "-v"
            | "--verbose"
            | "--repl"
            | "--tools"
            | "--no-tools"
            | "-Q"
            | "--quiet" => {
                if matches!(flag, "--repl" | "--tui" | "--native" | "--tui-native") {
                    force_repl = true;
                }
                pass_through.push(raw[index].clone());
                index += 1;
            }
            _ => {
                // An unsupported top-level flag: leave the invocation to the
                // front door so its recorded argparse error is unchanged.
                return Ok(raw);
            }
        }
    }

    if !saw_oneshot {
        if force_repl {
            let mut rewritten = prefix;
            rewritten.push(OsString::from("chat"));
            rewritten.extend(pass_through);
            return Ok(rewritten);
        }
        // A bare non-interactive invocation reads its prompt from stdin.
        if !std::io::stdin().is_terminal() {
            let mut input = String::new();
            if std::io::stdin().read_to_string(&mut input).is_ok() && !input.trim().is_empty() {
                query = Some(input);
                saw_oneshot = true;
            }
        }
        if !saw_oneshot {
            // Bare `hermex` (and top-level flags without a subcommand) defaults to chat,
            // matching upstream `_default_to_chat`.
            let mut rewritten = prefix;
            rewritten.push(OsString::from("chat"));
            rewritten.extend(pass_through);
            return Ok(rewritten);
        }
    }

    if query.is_some() && query_file.is_some() {
        return Err(usage_error(
            "Error: -q/--query and --query-file are mutually exclusive\n".to_owned(),
        ));
    }
    if json && query.is_none() && query_file.is_none() {
        // `--json` alone carries no prompt and no command.
        return Ok(raw);
    }

    let prompt = match (query, query_file) {
        (Some(query), None) if query == "-" => read_stdin("-q/--query")?,
        (Some(query), None) => {
            if query.trim().is_empty() {
                return Err(usage_error("Error: -q/--query is empty\n".to_owned()));
            }
            query
        }
        (None, Some(path)) => read_query_file(&path)?,
        (Some(_), Some(_)) => unreachable!("mutual exclusion checked above"),
        (None, None) => return Ok(raw),
    };

    let mut rewritten = prefix;
    rewritten.push(OsString::from("chat"));
    rewritten.push(OsString::from("--query"));
    rewritten.push(OsString::from(prompt));
    rewritten.push(OsString::from(if json { "--json" } else { "--quiet" }));
    rewritten.extend(pass_through);
    Ok(rewritten)
}

/// The following token, unless this is the last argument. `None` leaves the
/// malformed invocation to the existing parser so its usage text is unchanged.
fn next_value(tokens: &[String], index: usize) -> Result<Option<String>, CliError> {
    Ok(tokens.get(index + 1).cloned())
}

fn read_query_file(path: &str) -> Result<String, CliError> {
    if path == "-" {
        return read_stdin("--query-file");
    }
    let bytes = std::fs::read(path).map_err(|error| {
        usage_error(format!("Error: cannot read --query-file {path}: {error}\n"))
    })?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    if text.trim().is_empty() {
        return Err(usage_error(format!(
            "Error: --query-file {path} is empty\n"
        )));
    }
    Ok(text.to_owned())
}

fn read_stdin(label: &str) -> Result<String, CliError> {
    let mut input = String::new();
    std::io::stdin()
        .read_to_string(&mut input)
        .map_err(|error| {
            usage_error(format!("Error: cannot read {label} from stdin: {error}\n"))
        })?;
    if input.trim().is_empty() {
        return Err(usage_error(format!("Error: {label} is empty\n")));
    }
    Ok(input)
}

fn usage_error(text: String) -> CliError {
    CliError::FrontDoor(FrontDoorError {
        text,
        code: 2,
        stderr: true,
    })
}
