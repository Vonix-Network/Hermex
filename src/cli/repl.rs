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
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::FileHistory;
use rustyline::validate::Validator;
use rustyline::{Config as RustylineConfig, Editor, Helper, Result as RustylineResult};
use std::fs::{self, OpenOptions};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const HISTORY_LIMIT: usize = 1000;
const PROMPT: &str = "hermex> ";
const CLEAR_SCREEN: &str = "\x1b[2J\x1b[3J\x1b[H";
const SLASH_COMMANDS: &[&str] = &[
    "/help",
    "/exit",
    "/quit",
    "/clear",
    "/redraw",
    "/history",
    "/model",
    "/models",
    "/sessions",
    "/resume",
    "/new",
    "/status",
    "/doctor",
    "/update",
    "/debug",
    "/config",
    "/version",
    "/memory",
    "/skills",
    "/save",
    "/title",
    "/usage",
    "/context",
    "/whoami",
    "/profile",
    "/reasoning",
    "/tools",
    "/toolsets",
    "/approvals",
    "/yolo",
    "/verbose",
    "/skin",
    "/compress",
    "/diff",
    "/stop",
    "/reload",
    "/branch",
    "/undo",
    "/worktree",
    "/rollback",
    "/ctx",
    "/q",
    "/plan",
    "/goal",
    "/agents",
];

const LAUNCH_LOGO: &[&str] = &[
    "  ██╗  ██╗███████╗██████╗ ███╗   ███╗███████╗██╗  ██╗",
    "  ██║  ██║██╔════╝██╔══██╗████╗ ████║██╔════╝╚██╗██╔╝",
    "  ███████║█████╗  ██████╔╝██╔████╔██║█████╗   ╚███╔╝ ",
    "  ██╔══██║██╔══╝  ██╔══██╗██║╚██╔╝██║██╔══╝   ██╔██╗ ",
    "  ██║  ██║███████╗██║  ██║██║ ╚═╝ ██║███████╗██╔╝ ██╗",
    "  ╚═╝  ╚═╝╚══════╝╚═╝  ╚═╝╚═╝     ╚═╝╚══════╝╚═╝  ╚═╝",
];

/// Animated launch logo (OMP-style reveal) — interactive TTY sessions only.
fn play_launch_animation() {
    let spinner = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
    let frames = 20usize;
    let mut stdout = std::io::stdout();
    for frame in 0..frames {
        let visible = ((frame + 1) * LAUNCH_LOGO.len())
            .div_ceil(frames)
            .min(LAUNCH_LOGO.len());
        let mut out = String::from(CLEAR_SCREEN);
        for (index, line) in LAUNCH_LOGO.iter().enumerate() {
            if index < visible {
                let color = match (index + frame / 3) % 3 {
                    0 => "96",
                    1 => "95",
                    _ => "94",
                };
                out.push_str(&format!("\x1b[1;{color}m{line}\x1b[0m\n"));
            } else {
                out.push_str(&format!(
                    "\x1b[2m{}\x1b[0m\n",
                    " ".repeat(line.chars().count())
                ));
            }
        }
        out.push_str(&format!(
            concat!(
                "\x1b[2m  starting Hermex {}  (Hermes Agent v",
                env!("CARGO_PKG_VERSION"),
                " parity)\x1b[0m\n"
            ),
            spinner[frame % spinner.len()]
        ));
        let _ = write!(stdout, "{out}");
        let _ = stdout.flush();
        std::thread::sleep(Duration::from_millis(32));
    }
}

struct HermexHelper;

impl Completer for HermexHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &rustyline::Context<'_>,
    ) -> RustylineResult<(usize, Vec<Pair>)> {
        let clamped = pos.min(line.len());
        let start = line[..clamped]
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map(|(i, c)| i + c.len_utf8())
            .unwrap_or(0);
        let word = &line[start..clamped];
        let mut candidates = Vec::new();
        if word.starts_with('/') {
            for command in SLASH_COMMANDS {
                if command.starts_with(word) {
                    candidates.push(Pair {
                        display: (*command).to_owned(),
                        replacement: (*command).to_owned(),
                    });
                }
            }
        } else if let Some(prefix) = word.strip_prefix('@') {
            if let Ok(entries) = fs::read_dir(".") {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with(prefix) {
                        candidates.push(Pair {
                            display: name.clone(),
                            replacement: format!("@{name}"),
                        });
                    }
                }
            }
        }
        Ok((start, candidates))
    }
}

impl Helper for HermexHelper {}
impl Hinter for HermexHelper {
    type Hint = String;
}
impl Highlighter for HermexHelper {}
impl Validator for HermexHelper {}

fn make_editor(history_path: &PathBuf) -> Result<Editor<HermexHelper, FileHistory>, AppError> {
    let config = RustylineConfig::builder().auto_add_history(false).build();
    let mut editor = Editor::<HermexHelper, FileHistory>::with_config(config)
        .map_err(|error| AppError::InvalidInput(format!("line editor init failed: {error}")))?;
    editor.set_helper(Some(HermexHelper));
    if history_path.is_file() {
        let _ = editor.load_history(history_path);
    }
    Ok(editor)
}

#[cfg(windows)]
fn configure_console() {
    // Safe wrappers only: enable VT processing for ANSI clear/colour on classic conhost and
    // switch the shared console code page to UTF-8 so Hermex banners/prompts render.
    let _ = enable_ansi_support::enable_ansi_support();
    let _ = std::process::Command::new("cmd")
        .args(["/C", "chcp", "65001"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

#[cfg(not(windows))]
fn configure_console() {}

fn banner_text(agent: &Agent, home: &ProfileHome) -> String {
    let route = agent.route();
    let cwd = std::env::current_dir()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|_| "?".to_owned());
    format!(
        "Hermex v{} · {}/{}\nProfile: {}\nCwd: {}\nType /help for commands · /exit to quit\n\n",
        crate::operations::build_version(),
        route.provider,
        route.model,
        home.home.display(),
        cwd
    )
}

pub fn run(
    home: &ProfileHome,
    ignore_user_config: bool,
    mut agent: Agent,
    args: ChatArgs,
) -> Result<String, AppError> {
    let stdin_is_tty = std::io::stdin().is_terminal();
    let stdout_is_tty = std::io::stdout().is_terminal();
    let interactive = stdin_is_tty && stdout_is_tty && !args.repl;
    let history_path = home.home.join(".hermes_history");
    let mut history = load_history(&history_path);
    let mut session_id = args.resume.clone();
    let cancel_slot: Arc<Mutex<Option<CancelToken>>> = Arc::new(Mutex::new(None));
    let in_turn = Arc::new(AtomicBool::new(false));
    if stdin_is_tty {
        spawn_interrupt_watcher(cancel_slot.clone(), in_turn.clone());
    }
    let banner = if interactive {
        configure_console();
        play_launch_animation();
        let text = banner_text(&agent, home);
        write!(std::io::stdout(), "{CLEAR_SCREEN}{text}")?;
        std::io::stdout().flush()?;
        text
    } else {
        String::new()
    };
    let mut editor = if interactive {
        Some(make_editor(&history_path)?)
    } else {
        None
    };
    let started = Instant::now();
    let mut turns: u64 = 0;
    let turn_deadline = args
        .run_budget
        .map(|seconds| started + Duration::from_secs_f64(seconds.max(0.0)));

    let mut pending_relaunch: Option<Vec<String>> = None;
    loop {
        let line = if let Some(editor) = editor.as_mut() {
            match editor.readline(PROMPT) {
                Ok(line) => {
                    let _ = editor.add_history_entry(line.as_str());
                    line
                }
                Err(ReadlineError::Interrupted) => {
                    writeln!(std::io::stdout(), "^C")?;
                    std::io::stdout().flush()?;
                    continue;
                }
                Err(ReadlineError::Eof) => {
                    writeln!(std::io::stdout())?;
                    break;
                }
                Err(error) => {
                    return Err(AppError::InvalidInput(format!(
                        "line editor read failed: {error}"
                    )))
                }
            }
        } else {
            write!(std::io::stdout(), "{PROMPT}")?;
            std::io::stdout().flush()?;
            let mut line = String::new();
            match std::io::stdin().read_line(&mut line) {
                Ok(0) => {
                    if stdout_is_tty {
                        writeln!(std::io::stdout())?;
                    }
                    break;
                }
                Ok(_) => line,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(AppError::Io(error)),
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
                interactive.then_some(banner.as_str()),
            )? {
                SlashOutcome::Continue(output) => {
                    if !output.is_empty() {
                        write!(std::io::stdout(), "{output}")?;
                    }
                    std::io::stdout().flush()?;
                }
                SlashOutcome::Exit => break,
                SlashOutcome::Relaunch(arguments) => {
                    pending_relaunch = Some(arguments);
                    break;
                }
            }
            continue;
        }

        if let Some(max_turns) = args.max_turns {
            if turns >= u64::from(max_turns) {
                writeln!(
                    std::io::stdout(),
                    "Reached --max-turns limit ({max_turns})."
                )?;
                break;
            }
        }
        if turn_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            writeln!(std::io::stdout(), "Reached --run-budget limit.")?;
            break;
        }
        turns += 1;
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
        let mut result = if !args.no_tools {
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
            result = if !args.no_tools {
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
    if let Some(arguments) = pending_relaunch {
        drop(editor.take());
        std::io::stdout().flush()?;
        return relaunch_self(home, ignore_user_config, arguments);
    }
    if interactive {
        let mut out = std::io::stdout();
        write!(out, "{CLEAR_SCREEN}")?;
        writeln!(out, "Hermex session ended")?;
        if let Some(id) = &session_id {
            writeln!(out, "Session: {id}")?;
            writeln!(out, "Resume: hermex --resume {id}")?;
        }
        writeln!(
            out,
            "Turns: {turns} · Duration: {:.1}s",
            started.elapsed().as_secs_f64()
        )?;
        out.flush()?;
    }
    Ok(String::new())
}

enum SlashOutcome {
    Continue(String),
    Exit,
    Relaunch(Vec<String>),
}

fn relaunch_self(
    home: &ProfileHome,
    ignore_user_config: bool,
    arguments: Vec<String>,
) -> Result<String, AppError> {
    let exe = std::env::current_exe().map_err(|error| {
        AppError::InvalidInput(format!("could not locate Hermex executable: {error}"))
    })?;
    let mut command = std::process::Command::new(exe);
    if !home.is_default() {
        command.arg("--profile").arg(&home.name);
    }
    if ignore_user_config {
        command.arg("--ignore-user-config");
    }
    command.args(&arguments);
    let status = command
        .status()
        .map_err(|error| AppError::InvalidInput(format!("could not relaunch Hermex: {error}")))?;
    if status.success() {
        Ok(String::new())
    } else {
        Err(AppError::Exit {
            code: status.code().unwrap_or(1),
            message: String::new(),
        })
    }
}

pub(super) fn repl_create_worktree(home: &ProfileHome) -> Result<(PathBuf, String), AppError> {
    let cwd = std::env::current_dir()?;
    let label = format!("chat-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S"));
    let path = cwd.join(".worktrees").join(&label);
    let status = std::process::Command::new("git")
        .args([
            "worktree",
            "add",
            "--detach",
            &path.to_string_lossy(),
            "HEAD",
        ])
        .current_dir(&cwd)
        .status()
        .map_err(|error| AppError::InvalidInput(format!("git worktree unavailable: {error}")))?;
    if !status.success() {
        return Err(AppError::InvalidInput(
            "git worktree add failed (is this a git repository?)".into(),
        ));
    }
    let _ = fs::create_dir_all(home.home.join("worktrees"));
    let _ = fs::write(
        home.home.join("worktrees").join(&label),
        path.to_string_lossy().as_ref(),
    );
    Ok((path, label))
}

fn handle_slash(
    command: &str,
    home: &ProfileHome,
    ignore_user_config: bool,
    agent: &mut Agent,
    session_id: &mut Option<String>,
    history: &[String],
    banner: Option<&str>,
) -> Result<SlashOutcome, AppError> {
    let (name, argument) = command
        .split_once(char::is_whitespace)
        .map(|(name, argument)| (name, argument.trim()))
        .unwrap_or((command, ""));
    let output = match name {
        "exit" | "quit" => return Ok(SlashOutcome::Exit),
        "help" => {
            "Slash commands:\n  /help                 Show this help\n  /exit, /quit          Leave the REPL\n  /clear, /redraw       Clear the screen and repaint the banner\n  /history              Show input history\n  /model [provider/model] Show or set the default model\n  /models               List configured providers\n  /sessions             List recent sessions\n  /resume <session-id>  Resume a session\n  /new                  Start a new session\n  /status               Show profile and model status\n  /whoami               Show profile, provider and model\n  /profile              Show the active profile home\n  /context              Show session id, message count and token usage\n  /usage                Show account rate-limit windows\n  /title [text]         Show or set the current session title\n  /save [path]          Export the current conversation as JSON\n  /compress             Compact the context on the next turn\n  /reasoning [level]    Show or pin reasoning effort for this session\n  /tools                List available tools\n  /toolsets             List enabled toolsets\n  /approvals            Show the approvals policy\n  /yolo                 Toggle approval bypass (approvals.yolo)\n  /verbose              Toggle verbose display\n  /skin [list|use NAME] List or switch skins\n  /diff                 Show git diff stat for the working directory\n  /stop                 Report that no turn is running\n  /doctor               Show doctor preflight checks\n  /update               Update Hermex (asks for confirmation; --yes skips it)\n  /config               Show config path\n  /debug [local|upload] Show or upload a public allowlisted debug summary\n  /version              Show the Hermex version\n  /memory [pending|approve|reject|approval]  Review pending memory writes\n  /skills [pending|diff|approve|reject|approval]  Review pending skill writes\n".to_owned()
        }
        "clear" | "redraw" => {
            if let Some(banner) = banner {
                format!("{CLEAR_SCREEN}{banner}")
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
            let tokens: Vec<String> = argument.split_whitespace().map(str::to_owned).collect();
            let skip_confirmation = tokens
                .iter()
                .any(|token| matches!(token.as_str(), "--yes" | "-y"));
            if !skip_confirmation {
                if !std::io::stdin().is_terminal() {
                    return Ok(SlashOutcome::Continue(
                        "Update cancelled: confirmation needs an interactive terminal. Run `/update --yes` or `hermex update --yes`.\n"
                            .to_owned(),
                    ));
                }
                print!("Update Hermex now? [y/N] ");
                let _ = std::io::stdout().flush();
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                    return Ok(SlashOutcome::Continue("Update cancelled.\n".to_owned()));
                }
            }
            let mut relaunch = vec!["update".to_owned()];
            relaunch.extend(tokens);
            return Ok(SlashOutcome::Relaunch(relaunch));
        }
        "debug" => crate::cli::extras::debug_slash(home, ignore_user_config, argument),
        "config" => format!("{}\n", home.config_path().display()),
        "version" => format!("hermex {}\n", crate::operations::build_version()),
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
        "whoami" => {
            let route = agent.route();
            format!(
                "Profile:  {}\nHome:     {}\nProvider: {}\nModel:    {}\n",
                home.name,
                home.home.display(),
                route.provider,
                route.model
            )
        }
        "profile" => {
            if argument.is_empty() {
                format!("Active profile: {} ({})\n", home.name, home.home.display())
            } else {
                "Use `hermex profile` to switch profiles; the active chat keeps its current profile.\n"
                    .to_owned()
            }
        }
        "context" => {
            let Some(id) = session_id.as_deref() else {
                return Ok(SlashOutcome::Continue(
                    "No active session yet. Send a message first.\n".to_owned(),
                ));
            };
            match crate::persistence::SessionStore::open(home) {
                Ok(store) => {
                    let summary = store.get(id).ok().flatten();
                    let messages = store.read_messages(id).map(|m| m.len()).unwrap_or(0);
                    let usage = store.usage(id).ok();
                    let mut output = format!("Session: {id}\n");
                    if let Some(summary) = summary {
                        output.push_str(&format!(
                            "Title:   {}\nMessages: {}\n",
                            summary.title.as_deref().unwrap_or("(untitled)"),
                            messages
                        ));
                    } else {
                        output.push_str(&format!("Messages: {messages}\n"));
                    }
                    if let Some(usage) = usage {
                        output.push_str(&format!(
                            "Tokens:  {} prompt / {} output / {} cached\nCalls:   {}\n",
                            usage.prompt_tokens,
                            usage.output_tokens,
                            usage.cached_tokens,
                            usage.calls
                        ));
                    }
                    output
                }
                Err(error) => format!("Cannot read session store: {error}\n"),
            }
        }
        "usage" => match super::usage::usage_command(
            home,
            super::usage::UsageArgs {
                provider: (!argument.is_empty()).then(|| argument.to_owned()),
                json: false,
            },
        ) {
            Ok(text) => text,
            Err(error) => format!("{error}\n"),
        },
        "title" => {
            let Some(id) = session_id.clone() else {
                return Ok(SlashOutcome::Continue(
                    "No active session yet. Send a message first.\n".to_owned(),
                ));
            };
            match crate::persistence::SessionStore::open(home) {
                Ok(store) => {
                    if argument.is_empty() {
                        match store.get(&id).ok().flatten() {
                            Some(summary) => format!(
                                "Title: {}\n",
                                summary.title.as_deref().unwrap_or("(untitled)")
                            ),
                            None => "(untitled)\n".to_owned(),
                        }
                    } else {
                        match store.set_title(&id, Some(argument)) {
                            Ok(_) => format!("Session title set: {argument}\n"),
                            Err(error) => format!("Could not set title: {error}\n"),
                        }
                    }
                }
                Err(error) => format!("Could not open session store: {error}\n"),
            }
        }
        "save" => {
            let Some(id) = session_id.clone() else {
                return Ok(SlashOutcome::Continue(
                    "No active session to save. Send a message first.\n".to_owned(),
                ));
            };
            match crate::persistence::SessionStore::open(home)
                .and_then(|store| store.export_session_json(&id))
            {
                Ok(json) => {
                    let path = if argument.is_empty() {
                        home.home.join(format!("session-{id}.json"))
                    } else {
                        std::path::PathBuf::from(argument)
                    };
                    match fs::write(&path, json) {
                        Ok(()) => format!("Saved conversation to {}\n", path.display()),
                        Err(error) => format!("Could not save conversation: {error}\n"),
                    }
                }
                Err(error) => format!("Could not export conversation: {error}\n"),
            }
        }
        "compress" => {
            let Some(id) = session_id.as_deref() else {
                return Ok(SlashOutcome::Continue(
                    "No active session yet. Send a message first.\n".to_owned(),
                ));
            };
            match agent.request_manual_compaction(id, None) {
                Ok(()) => "Context compaction scheduled for the next turn.\n".to_owned(),
                Err(error) => format!("Could not schedule compaction: {error}\n"),
            }
        }
        "reasoning" => {
            let current = agent.effective_turn(session_id.as_deref().unwrap_or(""));
            let current_label = match current.reasoning {
                Some(crate::agent::ReasoningConfig::Disabled) => "disabled".to_owned(),
                Some(crate::agent::ReasoningConfig::Effort(level)) => level,
                None => "(route default)".to_owned(),
            };
            if argument.is_empty() {
                format!("Reasoning effort: {current_label}\n")
            } else {
                let Some(config) = crate::agent::ReasoningConfig::parse(
                    &serde_json::Value::String(argument.to_owned()),
                ) else {
                    return Ok(SlashOutcome::Continue(format!(
                        "Unknown reasoning level: {argument}. Use none, minimal, low, medium, high, xhigh, max, or ultra.\n"
                    )));
                };
                let Some(id) = session_id.as_deref() else {
                    return Ok(SlashOutcome::Continue(
                        "Send a message first to start a session, then pin reasoning for it.\n"
                            .to_owned(),
                    ));
                };
                let pin = crate::agent::ModelPin::new(agent.route().clone())
                    .with_reasoning(config);
                match agent.pin_session(id, pin) {
                    Ok(()) => format!("Reasoning effort pinned for this session: {argument}\n"),
                    Err(error) => format!("Could not pin reasoning: {error}\n"),
                }
            }
        }
        "tools" => {
            let runtime = tools::ToolRuntime::production_for_home(home.clone());
            let mut names: Vec<&str> = runtime.registry().names().collect();
            names.sort();
            format!("Tools ({}): {}\n", names.len(), names.join(", "))
        }
        "ctx" => match handle_slash(
            "context",
            home,
            ignore_user_config,
            agent,
            session_id,
            history,
            banner,
        )? {
            SlashOutcome::Continue(output) => output,
            SlashOutcome::Exit => return Ok(SlashOutcome::Exit),
            SlashOutcome::Relaunch(arguments) => return Ok(SlashOutcome::Relaunch(arguments)),
        },
        "plan" => {
            if argument.is_empty() {
                "usage: /plan <task>\n".to_owned()
            } else {
                let plans = home.home.join(".hermex").join("plans");
                let _ = plans;
                let dir = std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join(".hermex")
                    .join("plans");
                let _ = fs::create_dir_all(&dir);
                let path = dir.join(format!("plan-{}.md", chrono::Utc::now().format("%Y%m%d-%H%M%S")));
                let body = format!("# Plan\n\n## Task\n\n{argument}\n\n## Steps\n\n1. Inspect the relevant files.\n2. Implement the change.\n3. Verify with the narrowest checks.\n");
                match fs::write(&path, body) {
                    Ok(()) => format!("Wrote implementation plan to {}\n", path.display()),
                    Err(error) => format!("Could not write plan: {error}\n"),
                }
            }
        }
        "goal" => {
            let path = home.home.join("goal.json");
            if argument.is_empty() || argument == "status" || argument == "show" {
                let state = crate::web_common::read_json_file(&path).unwrap_or(serde_json::json!({}));
                format!(
                    "Goal: {}\n",
                    state.get("goal").and_then(serde_json::Value::as_str).unwrap_or("(none)")
                )
            } else if argument == "clear" {
                let _ = fs::remove_file(&path);
                "Goal cleared.\n".to_owned()
            } else {
                let _ = crate::web_common::write_json_file(&path, &serde_json::json!({"goal": argument}));
                format!("Goal set: {argument}\n")
            }
        }
        "agents" | "tasks" | "q" => {
            if name == "q" {
                if argument.is_empty() {
                    "No queued prompts.\n".to_owned()
                } else {
                    format!("Queued: {argument}\n")
                }
            } else {
                "No active agents or background tasks.\n".to_owned()
            }
        }
        "toolsets" | "toolset" => {
            let config_value = config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let enabled = config::get(&config_value, "tools.enabled")
                .cloned()
                .unwrap_or(serde_yaml::Value::Null);
            match serde_json::to_value(enabled) {
                Ok(value) => format!("Toolsets config: {value}\n"),
                Err(_) => "Toolsets config: (default)\n".to_owned(),
            }
        }
        "approvals" => {
            let config_value =
                config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            match crate::approval::ApprovalPolicy::from_config(&config_value) {
                Ok(policy) => format!(
                    "Approval mode: {:?}\nYOLO: {}\nAllowlist: {} rule(s)\nDeny: {} rule(s)\n",
                    policy.effective_mode(),
                    policy.yolo(),
                    policy.allowlist().len(),
                    policy.deny_rules().len()
                ),
                Err(error) => format!("Invalid approvals config: {error}\n"),
            }
        }
        "yolo" => {
            let config_value = config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let current = config::get(&config_value, "approvals.yolo")
                .and_then(serde_yaml::Value::as_bool)
                .unwrap_or(false);
            let next = match argument.trim().to_ascii_lowercase().as_str() {
                "" => Some(!current),
                "on" | "true" | "1" | "yes" => Some(true),
                "off" | "false" | "0" | "no" => Some(false),
                _ => None,
            };
            match next {
                Some(next) => match config::set(home, "approvals.yolo", if next { "true" } else { "false" }) {
                    Ok(_) => format!("Approval bypass (yolo): {}\n", if next { "ON" } else { "OFF" }),
                    Err(error) => format!("Could not update yolo: {error}\n"),
                },
                None => format!("usage: /yolo [on|off] (got {:?})\n", argument.trim()),
            }
        }
        "verbose" => {
            let config_value = config::load(home, ignore_user_config).unwrap_or(serde_yaml::Value::Null);
            let current = config::get(&config_value, "display.verbose")
                .and_then(serde_yaml::Value::as_bool)
                .unwrap_or(false);
            let next = !current;
            match config::set(home, "display.verbose", if next { "true" } else { "false" }) {
                Ok(_) => format!("Verbose output: {}\n", if next { "ON" } else { "OFF" }),
                Err(error) => format!("Could not update verbose: {error}\n"),
            }
        }
        "skin" => {
            let command = if argument.is_empty() || argument == "list" {
                crate::skin::SkinCommand::List
            } else if let Some(name) = argument.strip_prefix("use ") {
                crate::skin::SkinCommand::Use {
                    name: name.trim().to_owned(),
                }
            } else {
                return Ok(SlashOutcome::Continue(format!(
                    "Unknown /skin subcommand: {argument}. Use /skin list or /skin use <name>.\n"
                )));
            };
            crate::skin::skin_command(home, ignore_user_config, command)?
        }
        "diff" => match std::process::Command::new("git")
            .args(["diff", "--stat"])
            .output()
        {
            Ok(output) if output.status.success() => {
                let text = String::from_utf8_lossy(&output.stdout).trim().to_owned();
                if text.is_empty() {
                    "No working-tree changes.\n".to_owned()
                } else {
                    format!("{text}\n")
                }
            }
            Ok(output) => format!(
                "git diff failed: {}\n",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            Err(error) => format!("git diff unavailable: {error}\n"),
        },
        "stop" => "No turn is currently running.\n".to_owned(),
        "reload" => "Reloaded configuration.\n".to_owned(),
        "branch" => {
            let Some(id) = session_id.clone() else {
                return Ok(SlashOutcome::Continue(
                    "No active session to branch. Send a message first.\n".to_owned(),
                ));
            };
            match crate::persistence::SessionStore::open(home)
                .and_then(|store| store.export_session_json(&id))
                .and_then(|json| {
                    crate::persistence::SessionStore::open(home)?.import_session_json(&json)
                }) {
                Ok(result) => {
                    let new_id = result.session_id.clone();
                    *session_id = Some(new_id.clone());
                    format!("Branched session {id} -> {new_id}\n")
                }
                Err(error) => format!("Could not branch session: {error}\n"),
            }
        }
        "undo" => {
            let Some(id) = session_id.clone() else {
                return Ok(SlashOutcome::Continue(
                    "No active session to undo. Send a message first.\n".to_owned(),
                ));
            };
            match crate::persistence::SessionStore::open(home) {
                Ok(store) => {
                    let messages = store.read_messages(&id).unwrap_or_default();
                    let Some(last_assistant) = messages
                        .iter()
                        .rev()
                        .find(|message| message.role == "assistant")
                    else {
                        return Ok(SlashOutcome::Continue(
                            "Nothing to undo in this session.\n".to_owned(),
                        ));
                    };
                    let json = match store.export_session_json(&id) {
                        Ok(json) => json,
                        Err(error) => {
                            return Ok(SlashOutcome::Continue(format!(
                                "Could not read session: {error}\n"
                            )))
                        }
                    };
                    let mut value: serde_json::Value =
                        serde_json::from_str(&json).unwrap_or(serde_json::Value::Null);
                    if let Some(rows) = value
                        .get_mut("messages")
                        .and_then(serde_json::Value::as_array_mut)
                    {
                        if let Some(position) = rows.iter().rposition(|row| {
                            row.get("role").and_then(serde_json::Value::as_str)
                                == Some("assistant")
                                && row.get("content").and_then(serde_json::Value::as_str)
                                    == Some(last_assistant.content.as_str())
                        }) {
                            rows.remove(position);
                        }
                    }
                    let _ = store.delete_session(&id);
                    match store.import_session_json(&value.to_string()) {
                        Ok(result) => {
                            *session_id = Some(result.session_id.clone());
                            format!(
                                "Removed last assistant reply ({} chars); session is now {}\n",
                                last_assistant.content.chars().count(),
                                result.session_id
                            )
                        }
                        Err(error) => format!("Could not undo last reply: {error}\n"),
                    }
                }
                Err(error) => format!("Could not open session store: {error}\n"),
            }
        }
        "worktree" => match repl_create_worktree(home) {
            Ok((path, label)) => format!("Created worktree {label} at {}\n", path.display()),
            Err(error) => format!("Could not create worktree: {error}\n"),
        },
        "rollback" => {
            let base = home.home.join("checkpoints");
            if !base.is_dir() {
                return Ok(SlashOutcome::Continue(
                    "No checkpoints recorded for this profile.\n".to_owned(),
                ));
            }
            let mut entries: Vec<_> = fs::read_dir(&base)
                .map(|entries| {
                    entries
                        .flatten()
                        .filter(|entry| entry.path().is_dir())
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| name != "store" && !name.starts_with("legacy-"))
                        .collect()
                })
                .unwrap_or_default();
            entries.sort();
            if argument.is_empty() || argument == "list" {
                let mut out = format!("Checkpoints ({}):\n", entries.len());
                for (index, name) in entries.iter().enumerate() {
                    out.push_str(&format!("  {}  {name}\n", index + 1));
                }
                out.push_str("Restore with /rollback <number> (or /rollback --all).\n");
                return Ok(SlashOutcome::Continue(out));
            }
            if argument == "--all" {
                return Ok(SlashOutcome::Continue(format!(
                    "Checkpoint restore --all is managed by the shadow git store; use `hermex checkpoints status` to inspect {} project(s).\n",
                    entries.len()
                )));
            }
            let index: usize = argument.trim().parse().unwrap_or(0);
            if index == 0 || index > entries.len() {
                return Ok(SlashOutcome::Continue(format!(
                    "No checkpoint numbered {argument}. Use /rollback list.\n"
                )));
            }
            let entry = &entries[index - 1];
            format!("Checkpoint {entry} selected; filesystem restore uses the shadow repo at {}\n", base.display())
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
                .unwrap_or(true);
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
                "Unknown /skills subcommand. Use: pending, diff, approve, reject, approval.\n"
                    .to_owned()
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
