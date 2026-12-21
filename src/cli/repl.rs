//! Interactive chat REPL (`hermes chat` on a TTY, or `hermes chat --repl`).
//!
//! Line-oriented prompt with persistent history, slash commands, live
//! streaming/reasoning/tool rendering, Ctrl-C turn cancellation, Ctrl-D exit,
//! and width-aware tool rendering (`COLUMNS` re-read each turn so a resize is
//! picked up without unsafe terminal ioctls).

use super::{models, ChatArgs};
use crate::agent::{Agent, AgentToolOptions, TurnEvent};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::provider;
use crate::tools::{self, CancelToken};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HISTORY_LIMIT: usize = 1000;

pub fn run(
    home: &ProfileHome,
    ignore_user_config: bool,
    mut agent: Agent,
    args: ChatArgs,
) -> Result<String, AppError> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let history_path = home.home.join(".hermes_history");
    let mut history = load_history(&history_path);
    let mut session_id = args.resume.clone();
    let cancel_slot: Arc<Mutex<Option<CancelToken>>> = Arc::new(Mutex::new(None));
    let in_turn = Arc::new(AtomicBool::new(false));
    if stdin_is_tty {
        spawn_interrupt_watcher(cancel_slot.clone(), in_turn.clone());
    }

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        write!(std::io::stdout(), "hermes> ")?;
        std::io::stdout().flush()?;
        let line = match lines.next() {
            Some(Ok(line)) => line,
            Some(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Some(Err(error)) if error.kind() == std::io::ErrorKind::InvalidData => {
                return Err(AppError::Io(error))
            }
            Some(Err(error)) => return Err(AppError::Io(error)),
            None => {
                if stdout_is_tty {
                    writeln!(std::io::stdout())?;
                }
                break;
            }
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        append_history(&history_path, &mut history, input)?;
        if let Some(command) = input.strip_prefix('/') {
            match handle_slash(
                command.trim(),
                home,
                ignore_user_config,
                &mut agent,
                &mut session_id,
                &history,
            )? {
                SlashOutcome::Continue(output) => {
                    if !output.is_empty() {
                        write!(std::io::stdout(), "{output}")?;
                    }
                    std::io::stdout().flush()?;
                }
                SlashOutcome::Exit => break,
            }
            continue;
        }

        let width = terminal_width();
        let token = CancelToken::new();
        *cancel_slot.lock().unwrap() = Some(token.clone());
        in_turn.store(true, Ordering::SeqCst);
        let prior_session = session_id.clone();
        let mut stdout = std::io::stdout();
        let mut wrote_text = false;
        let mut ended_with_newline = true;
        let mut saw_error = false;
        let mut unsupported_streaming = false;
        let mut emit = |event: TurnEvent| -> Result<(), AppError> {
            match event {
                TurnEvent::TextDelta { text } => {
                    if !text.is_empty() {
                        write!(stdout, "{text}")?;
                        stdout.flush()?;
                        wrote_text = true;
                        ended_with_newline = text.ends_with('\n');
                    }
                }
                TurnEvent::ReasoningDelta { text } => {
                    if !text.is_empty() {
                        if stdout_is_tty {
                            write!(stdout, "\x1b[2m{text}\x1b[0m")?;
                        } else {
                            write!(stdout, "[reasoning] {text}")?;
                        }
                        stdout.flush()?;
                        wrote_text = true;
                        ended_with_newline = text.ends_with('\n');
                    }
                }
                TurnEvent::ToolStart {
                    call_id: _,
                    name,
                    arguments,
                } => {
                    if !ended_with_newline {
                        writeln!(stdout)?;
                    }
                    let preview = truncate_width(&arguments, width.saturating_sub(name.len() + 8));
                    writeln!(stdout, "[tool] {name} {preview}")?;
                    stdout.flush()?;
                    wrote_text = true;
                    ended_with_newline = true;
                }
                TurnEvent::ToolResult {
                    call_id: _,
                    name,
                    content,
                    is_error,
                } => {
                    if !ended_with_newline {
                        writeln!(stdout)?;
                    }
                    let marker = if is_error { "error" } else { "result" };
                    let preview = truncate_width(&content, width.saturating_sub(name.len() + 12));
                    writeln!(stdout, "[tool {marker}] {name}: {preview}")?;
                    stdout.flush()?;
                    wrote_text = true;
                    ended_with_newline = true;
                }
                TurnEvent::TurnDone {
                    session_id: done_session,
                    content,
                    usage,
                } => {
                    session_id = Some(done_session);
                    let _cost = usage.cost_usd;
                    if !wrote_text && !content.is_empty() {
                        write!(stdout, "{content}")?;
                        wrote_text = true;
                        ended_with_newline = content.ends_with('\n');
                    }
                }
                TurnEvent::Error { message } => {
                    if message.contains("streaming completion is unsupported") {
                        unsupported_streaming = true;
                    } else {
                        saw_error = true;
                        if !ended_with_newline {
                            writeln!(stdout)?;
                        }
                        writeln!(stdout, "error: {message}")?;
                        stdout.flush()?;
                        wrote_text = true;
                        ended_with_newline = true;
                    }
                }
            }
            Ok(())
        };
        let mut result = if args.tools {
            let mut options = tool_options(&args);
            options.cancel = Some(token.clone());
            agent.chat_with_tools_streaming(
                input,
                prior_session.as_deref(),
                None,
                &options,
                &mut emit,
            )
        } else {
            agent.chat_streaming(input, prior_session.as_deref(), None, &mut emit)
        };
        drop(emit);
        if unsupported_streaming {
            // Providers such as `mock` implement only non-streaming completion.
            result = if args.tools {
                agent.chat_with_tools_options(
                    input,
                    session_id.as_deref(),
                    None,
                    &tool_options(&args),
                )
            } else {
                agent.chat(input, session_id.as_deref(), None)
            };
            if let Ok((sid, content)) = &result {
                session_id = Some(sid.clone());
                if !wrote_text && !content.is_empty() {
                    write!(std::io::stdout(), "{content}")?;
                    ended_with_newline = content.ends_with('\n');
                }
            }
        }
        in_turn.store(false, Ordering::SeqCst);
        *cancel_slot.lock().unwrap() = None;
        if let Err(error) = result {
            if !saw_error {
                let mut stdout = std::io::stdout();
                if !ended_with_newline {
                    writeln!(stdout)?;
                }
                if token.is_cancelled() {
                    writeln!(stdout, "^C cancelled turn")?;
                } else {
                    writeln!(stdout, "error: {error}")?;
                }
            }
        } else if token.is_cancelled() {
            let mut stdout = std::io::stdout();
            if !ended_with_newline {
                writeln!(stdout)?;
            }
            writeln!(stdout, "^C cancelled turn")?;
        } else if !ended_with_newline {
            writeln!(std::io::stdout())?;
        }
        std::io::stdout().flush()?;
    }
    Ok(String::new())
}

enum SlashOutcome {
    Continue(String),
    Exit,
}

fn handle_slash(
    command: &str,
    home: &ProfileHome,
    ignore_user_config: bool,
    agent: &mut Agent,
    session_id: &mut Option<String>,
    history: &[String],
) -> Result<SlashOutcome, AppError> {
    let (name, argument) = command
        .split_once(char::is_whitespace)
        .map(|(name, argument)| (name, argument.trim()))
        .unwrap_or((command, ""));
    let output = match name {
        "exit" | "quit" => return Ok(SlashOutcome::Exit),
        "help" => {
            "Slash commands:\n  /help                 Show this help\n  /exit, /quit          Leave the REPL\n  /clear                Clear the screen\n  /history              Show input history\n  /model [provider/model] Show or set the default model\n  /models               List configured providers\n  /sessions             List recent sessions\n  /resume <session-id>  Resume a session\n  /new                  Start a new session\n  /status               Show profile and model status\n  /doctor               Show doctor preflight checks\n  /update               Show update guidance\n  /config               Show config path\n  /memory [pending|approve|reject|approval]  Review pending memory writes\n  /skills pending|diff|approve|reject|approval  Review pending skill writes\n".to_owned()
        }
        "clear" => {
            if std::io::stdout().is_terminal() {
                "\x1b[2J\x1b[H".to_owned()
            } else {
                "[cleared]\n".to_owned()
            }
        }
        "history" => {
            if history.is_empty() {
                "No history.\n".to_owned()
            } else {
                let mut output = String::new();
                for (index, entry) in history.iter().enumerate() {
                    output.push_str(&format!("{:4}  {entry}\n", index + 1));
                }
                output
            }
        }
        "new" => {
            *session_id = None;
            "Started a new session.\n".to_owned()
        }
        "model" => {
            if argument.is_empty() {
                let configured = config::load(home, ignore_user_config)?;
                match provider::route(&configured, None, None) {
                    Ok(route) => format!(
                        "Current model:    {}\nActive provider:  {}\n",
                        route.model, route.provider
                    ),
                    Err(_) => {
                        "Current model:    (not set)\nActive provider:  (not set)\n".to_owned()
                    }
                }
            } else {
                models::set_route(home, ignore_user_config, argument)?;
                let route = provider::route(&config::load(home, ignore_user_config)?, None, None)?;
                *agent = Agent::open(home.clone(), route)?;
                format!("Default model set: {argument}\n")
            }
        }
        "models" => models::models_command(
            home,
            ignore_user_config,
            models::ModelsArgs {
                json: false,
                command: None,
            },
        )?,
        "sessions" => {
            let summaries = agent.sessions(10)?;
            if summaries.is_empty() {
                "No sessions yet.\n".to_owned()
            } else {
                let mut output = String::new();
                for summary in summaries {
                    output.push_str(&format!(
                        "{}  {}  ({} messages)\n",
                        summary.id,
                        summary.title.as_deref().unwrap_or("-"),
                        summary.message_count
                    ));
                }
                output
            }
        }
        "resume" => {
            if argument.is_empty() {
                return Err(AppError::InvalidInput(
                    "usage: /resume <session-id>".to_owned(),
                ));
            }
            *session_id = Some(argument.to_owned());
            format!("Resuming session {argument}\n")
        }
        "status" => super::status(home, ignore_user_config)?,
        "doctor" => crate::operations::doctor_preflight(home, ignore_user_config)?,
        "update" => {
            "Run `hermes update --check` to inspect updates; live updates are not implemented.\n"
                .to_owned()
        }
        "config" => format!("{}\n", home.config_path().display()),
        "version" => format!("hermes {}\n", crate::operations::RELEASE_VERSION),
        "memory" => {
            let args: Vec<&str> = argument.split_whitespace().collect();
            let body = crate::write_approval::handle_pending_subcommand(
                home,
                crate::write_approval::MEMORY,
                &args,
            )
            .unwrap_or_else(|| {
                "Unknown /memory subcommand. Use: pending, approve, reject, approval.".to_owned()
            });
            format!("{body}\n")
        }
        "skills" => {
            let args: Vec<&str> = argument.split_whitespace().collect();
            const REVIEW_WORDS: [&str; 9] = [
                "pending", "approve", "apply", "reject", "deny", "drop", "diff", "approval",
                "mode",
            ];
            let is_review = args
                .first()
                .map(|word| REVIEW_WORDS.contains(&word.to_ascii_lowercase().as_str()))
                .unwrap_or(false);
            if is_review {
                let body = crate::write_approval::handle_pending_subcommand(
                    home,
                    crate::write_approval::SKILLS,
                    &args,
                )
                .unwrap_or_else(|| {
                    "Unknown /skills subcommand. Use: pending, diff, approve, reject, approval."
                        .to_owned()
                });
                format!("{body}\n")
            } else {
                "Unknown command: /skills. Type /help for commands.\n".to_owned()
            }
        }
        other => format!("Unknown command: /{other}. Type /help for commands.\n"),
    };
    Ok(SlashOutcome::Continue(output))
}

fn tool_options(args: &ChatArgs) -> AgentToolOptions {
    let mut options = AgentToolOptions::default();
    if let Some(rounds) = args.max_tool_rounds {
        options.max_rounds = rounds;
    }
    if let Some(calls) = args.max_tool_calls {
        options.max_calls = calls;
    }
    if let Some(scope) = args.tool_scope {
        options.scope = match scope {
            super::ToolScopeArg::Local => tools::Scope::Local,
            super::ToolScopeArg::Hosted => tools::Scope::Hosted,
        };
    }
    if let Some(millis) = args.tool_timeout_ms {
        options.timeout = Some(Duration::from_millis(millis));
    }
    options
}

fn spawn_interrupt_watcher(cancel_slot: Arc<Mutex<Option<CancelToken>>>, in_turn: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        else {
            return;
        };
        runtime.block_on(async move {
            loop {
                if tokio::signal::ctrl_c().await.is_err() {
                    break;
                }
                if in_turn.load(Ordering::SeqCst) {
                    if let Ok(slot) = cancel_slot.lock() {
                        if let Some(token) = slot.as_ref() {
                            token.cancel();
                        }
                    }
                    let _ = writeln!(std::io::stderr(), "\n^C cancelling turn");
                } else {
                    let _ = writeln!(std::io::stderr(), "\n(Use /exit or Ctrl-D to leave Hermes)");
                }
            }
        });
    });
}

fn terminal_width() -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|width| *width >= 20)
        .unwrap_or(80)
}

fn truncate_width(text: &str, max: usize) -> String {
    if max == 0 || !std::io::stdout().is_terminal() {
        return text.to_owned();
    }
    let single_line = text.replace('\n', " ");
    if single_line.chars().count() <= max {
        return single_line;
    }
    let mut truncated = single_line
        .chars()
        .take(max.saturating_sub(3))
        .collect::<String>();
    truncated.push_str("...");
    truncated
}

fn load_history(path: &PathBuf) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut entries = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    if entries.len() > HISTORY_LIMIT {
        entries = entries.split_off(entries.len() - HISTORY_LIMIT);
    }
    entries
}

fn append_history(path: &PathBuf, entries: &mut Vec<String>, input: &str) -> Result<(), AppError> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_file() => {
            return Err(AppError::InvalidInput(format!(
                "refusing to write history through unsafe path: {}",
                path.display()
            )))
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    writeln!(file, "{input}")?;
    entries.push(input.to_owned());
    if entries.len() > HISTORY_LIMIT {
        let drain = entries.len() - HISTORY_LIMIT;
        entries.drain(0..drain);
    }
    Ok(())
}
