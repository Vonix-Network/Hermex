//! Interactive chat REPL (`hermes chat` on a TTY, or `hermes chat --repl`).
//!
//! Interactive TTY sessions use a Rustyline line editor with persistent history,
//! slash-command completion, `@file` completion, arrow-key history recall, Ctrl-C
//! turn cancel / prompt interrupt, Ctrl-D exit and Ctrl-L redraw. A clear-screen
//! banner is drawn at start (and on `/clear` / `/redraw`) and an exit summary with
//! the resume command is printed on leave. Non-TTY stdin keeps the line-oriented
//! loop (tests and scripted `--repl` sessions).
//!
//! Streaming/reasoning/tool rendering, width-aware tool previews, and slash
//! commands are shared by both paths.

use super::{models, ChatArgs};
use crate::agent::{Agent, AgentToolOptions, TurnEvent};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::persistence::UsageRecord;
use crate::provider;
use crate::tools::{self, CancelToken};
use rustyline::completion::{Completer, Pair};
use rustyline::config::CompletionType;
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::validate::Validator;
use rustyline::{Context, Editor, Helper};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HISTORY_LIMIT: usize = 1000;
const PROMPT: &str = "hermex> ";

/// Slash commands the REPL answers; also the tab-completion vocabulary.
const SLASH_COMMANDS: &[&str] = &[
    "help", "exit", "quit", "clear", "redraw", "history", "model", "models", "sessions", "resume",
    "new", "status", "doctor", "update", "config", "version", "usage", "title", "skin", "memory",
    "skills",
];

const CLEAR_SCREEN: &str = "\x1b[2J\x1b[3J\x1b[H";

#[derive(Default)]
struct UsageTotals {
    turns: u32,
    prompt_tokens: u64,
    completion_tokens: u64,
    cached_tokens: u64,
    cache_creation_tokens: u64,
    reasoning_tokens: u64,
    cost_usd: Option<f64>,
}

impl UsageTotals {
    fn record(&mut self, usage: &UsageRecord) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(usage.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(usage.completion_tokens);
        self.cached_tokens = self.cached_tokens.saturating_add(usage.cached_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(usage.cache_creation_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(usage.reasoning_tokens);
        if let Some(cost) = usage.cost_usd {
            self.cost_usd = Some(self.cost_usd.unwrap_or(0.0) + cost);
        }
    }

    fn render(&self) -> String {
        let total = self.prompt_tokens + self.completion_tokens;
        let mut output = format!(
            "Usage (this session)\n  turns: {}\n  tokens: {} (in {}, out {}, cache {}, reasoning {})\n",
            self.turns,
            total,
            self.prompt_tokens,
            self.completion_tokens,
            self.cached_tokens + self.cache_creation_tokens,
            self.reasoning_tokens
        );
        if let Some(cost) = self.cost_usd {
            output.push_str(&format!("  cost: ${cost:.4}\n"));
        }
        output
    }
}

#[derive(Clone)]
struct CliHelper;

impl Completer for CliHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let head = &line[..pos];
        if let Some(token) = head.split_whitespace().last() {
            if let Some(prefix) = token.strip_prefix('@') {
                let (base, fragment) = match prefix.rsplit_once('/') {
                    Some((dir, file)) => (format!("{dir}/"), file),
                    None => (String::new(), prefix),
                };
                let directory = if base.is_empty() {
                    PathBuf::from(".")
                } else {
                    PathBuf::from(&base)
                };
                let mut names = Vec::new();
                if let Ok(entries) = fs::read_dir(&directory) {
                    for entry in entries.flatten() {
                        let name = entry.file_name().to_string_lossy().into_owned();
                        if name.starts_with(fragment) {
                            names.push(name);
                        }
                    }
                }
                names.sort();
                let start = pos - token.len();
                let pairs = names
                    .into_iter()
                    .map(|name| Pair {
                        display: name.clone(),
                        replacement: format!("@{base}{name} "),
                    })
                    .collect::<Vec<_>>();
                return Ok((start, pairs));
            }
        }
        if line.starts_with('/') && !line.contains(char::is_whitespace) {
            let fragment = &line[1..pos.min(line.len())];
            let pairs = SLASH_COMMANDS
                .iter()
                .filter(|command| command.starts_with(fragment))
                .map(|command| Pair {
                    display: format!("/{command}"),
                    replacement: format!("/{command} "),
                })
                .collect::<Vec<_>>();
            if !pairs.is_empty() {
                return Ok((0, pairs));
            }
        }
        Ok((pos, Vec::new()))
    }
}

impl Hinter for CliHelper {
    type Hint = String;
}

impl Highlighter for CliHelper {}

impl Validator for CliHelper {}

impl Helper for CliHelper {}

fn build_editor(
    history_path: &Path,
) -> Result<Editor<CliHelper, rustyline::history::DefaultHistory>, AppError> {
    let config = rustyline::Config::builder()
        .max_history_size(HISTORY_LIMIT)
        .map_err(|error| AppError::InvalidInput(format!("terminal config failed: {error}")))?
        .history_ignore_dups(true)
        .map_err(|error| AppError::InvalidInput(format!("terminal config failed: {error}")))?
        .auto_add_history(true)
        .completion_type(CompletionType::List)
        .completion_show_all_if_ambiguous(true)
        .build();
    let mut editor: Editor<CliHelper, rustyline::history::DefaultHistory> =
        Editor::with_config(config)
            .map_err(|error| AppError::InvalidInput(format!("terminal init failed: {error}")))?;
    editor.set_helper(Some(CliHelper));
    let _ = editor.load_history(history_path);
    Ok(editor)
}

#[cfg(windows)]
fn enable_console_ansi() {
    // crossterm enables ENABLE_VIRTUAL_TERMINAL_PROCESSING on the Windows console
    // as a side effect of this probe; the bool result is irrelevant here.
    let _ = crossterm::ansi_support::supports_ansi();
}

#[cfg(not(windows))]
fn enable_console_ansi() {}

fn print_banner(home: &ProfileHome, route: &provider::ProviderRoute, ignore_user_config: bool) {
    enable_console_ansi();
    let mut out = std::io::stdout();
    let version = crate::operations::RELEASE_VERSION;
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| ".".to_owned());
    let _ = write!(out, "{CLEAR_SCREEN}");
    let _ = writeln!(
        out,
        "\x1b[1m Hermex Agent v{version}\x1b[0m \x1b[2m— 1:1 Rust port by Zeryn Agents\x1b[0m"
    );
    let _ = writeln!(
        out,
        " model: {}   provider: {}",
        route.model, route.provider
    );
    let _ = writeln!(
        out,
        " profile: {}   home: {}",
        home.name,
        home.home.display()
    );
    let _ = writeln!(out, " cwd: {cwd}");
    if ignore_user_config {
        let _ = writeln!(out, " (user config ignored)");
    }
    let _ = writeln!(
        out,
        " Type /help for commands · /exit or Ctrl-D to leave · Ctrl-C cancels a turn"
    );
    let _ = writeln!(out);
    let _ = out.flush();
}

fn print_exit_summary(home: &ProfileHome, session_id: Option<&str>, started: Instant) {
    enable_console_ansi();
    let mut out = std::io::stdout();
    let _ = write!(out, "{CLEAR_SCREEN}");
    let elapsed = started.elapsed();
    let messages = session_id
        .and_then(|id| {
            crate::persistence::SessionStore::open(home)
                .ok()
                .and_then(|store| store.resume(id).ok())
                .map(|resume| resume.messages.len())
        })
        .unwrap_or(0);
    let _ = writeln!(out);
    match session_id {
        Some(id) => {
            let _ = writeln!(out, "Resume this session with:\n  hermex --resume {id}");
            let _ = writeln!(out, "\nSession:        {id}");
            let _ = writeln!(out, "Messages:       {messages}");
            let _ = writeln!(out, "Duration:       {}s", elapsed.as_secs());
        }
        None => {
            let _ = writeln!(out, "Session:        (none)");
            let _ = writeln!(out, "Messages:       0");
            let _ = writeln!(out, "Duration:       {}s", elapsed.as_secs());
            let _ = writeln!(out, "Goodbye.");
        }
    }
    let _ = out.flush();
}

pub fn run(
    home: &ProfileHome,
    ignore_user_config: bool,
    mut agent: Agent,
    args: ChatArgs,
    route: &provider::ProviderRoute,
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
    let mut editor = if stdin_is_tty && stdout_is_tty {
        Some(build_editor(&history_path)?)
    } else {
        None
    };
    let started = Instant::now();
    let mut usage_totals = UsageTotals::default();
    if stdout_is_tty {
        print_banner(home, route, ignore_user_config);
    }

    let stdin = std::io::stdin();
    let mut lines = stdin.lock().lines();
    loop {
        let line = match editor.as_mut() {
            Some(ed) => match ed.readline(PROMPT) {
                Ok(line) => line,
                Err(ReadlineError::Interrupted) => {
                    if stdout_is_tty {
                        let mut out = std::io::stdout();
                        let _ = writeln!(out, "\n(Use /exit or Ctrl-D to leave Hermex)");
                        let _ = out.flush();
                    }
                    continue;
                }
                Err(ReadlineError::Eof) => break,
                Err(ReadlineError::Io(error)) => return Err(AppError::Io(error)),
                Err(error) => {
                    return Err(AppError::InvalidInput(format!(
                        "terminal input failed: {error}"
                    )))
                }
            },
            None => {
                write!(std::io::stdout(), "{PROMPT}")?;
                std::io::stdout().flush()?;
                match lines.next() {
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
                }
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
                &usage_totals,
            )? {
                SlashOutcome::Continue(output) => {
                    if !output.is_empty() {
                        write!(std::io::stdout(), "{output}")?;
                    }
                    std::io::stdout().flush()?;
                }
                SlashOutcome::Clear => {
                    if stdout_is_tty {
                        print_banner(home, route, ignore_user_config);
                    } else {
                        let mut out = std::io::stdout();
                        let _ = writeln!(out, "[cleared]");
                        let _ = out.flush();
                    }
                }
                SlashOutcome::Exit => break,
            }
            continue;
        }

        usage_totals.turns = usage_totals.turns.saturating_add(1);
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
                    usage_totals.record(&usage);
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
    drop(editor);
    if stdout_is_tty {
        print_exit_summary(home, session_id.as_deref(), started);
    }
    Ok(String::new())
}

enum SlashOutcome {
    Continue(String),
    Clear,
    Exit,
}

fn handle_slash(
    command: &str,
    home: &ProfileHome,
    ignore_user_config: bool,
    agent: &mut Agent,
    session_id: &mut Option<String>,
    history: &[String],
    usage: &UsageTotals,
) -> Result<SlashOutcome, AppError> {
    let (name, argument) = command
        .split_once(char::is_whitespace)
        .map(|(name, argument)| (name, argument.trim()))
        .unwrap_or((command, ""));
    let output = match name {
        "exit" | "quit" => return Ok(SlashOutcome::Exit),
        "help" => {
            "Slash commands:\n  /help                 Show this help\n  /exit, /quit          Leave the REPL\n  /clear                Clear the screen and redraw the banner\n  /redraw               Force a full UI repaint\n  /history              Show input history\n  /model [provider/model] Show or set the default model\n  /models               List configured providers\n  /sessions             List recent sessions\n  /resume <session-id>  Resume a session\n  /new                  Start a new session\n  /status               Show profile and model status\n  /doctor               Show doctor preflight checks\n  /update               Show update guidance\n  /config               Show config path\n  /version              Show the CLI version\n  /usage                Show token usage for this session\n  /title <name>         Set the current session title\n  /skin [name]          List skins or switch the active skin\n  /memory [pending|approve|reject|approval]  Review pending memory writes\n  /skills pending|diff|approve|reject|approval  Review pending skill writes\n".to_owned()
        }
        "clear" | "redraw" => return Ok(SlashOutcome::Clear),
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
            "Run `hermex update --check` to inspect updates; live updates are not implemented.\n"
                .to_owned()
        }
        "config" => format!("{}\n", home.config_path().display()),
        "version" => format!("hermex {}\n", crate::operations::RELEASE_VERSION),
        "usage" => usage.render(),
        "title" => {
            if argument.is_empty() {
                "usage: /title <name>\n".to_owned()
            } else if let Some(id) = session_id.as_deref() {
                match crate::persistence::SessionStore::open(home)
                    .and_then(|store| store.set_title(id, Some(argument)))
                {
                    Ok(true) => format!("Session title set: {argument}\n"),
                    Ok(false) => "No session to title yet.\n".to_owned(),
                    Err(error) => format!("error: {error}\n"),
                }
            } else {
                "Start a conversation before setting a title.\n".to_owned()
            }
        }
        "skin" => {
            let command = if argument.is_empty() {
                crate::skin::SkinCommand::List
            } else {
                crate::skin::SkinCommand::Use {
                    name: argument.to_owned(),
                }
            };
            crate::skin::skin_command(home, ignore_user_config, command)?
        }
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
    if let Some(rounds) = args.max_tool_rounds.or(args.max_turns) {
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
    if let Some(seconds) = args.run_budget {
        options.deadline = Some(Instant::now() + Duration::from_secs(seconds));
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
                    let _ = writeln!(std::io::stderr(), "\n(Use /exit or Ctrl-D to leave Hermex)");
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
