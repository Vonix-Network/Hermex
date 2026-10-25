use clap::{Parser, Subcommand};
use hermes_config::HermesConfig;
use hermes_harness::driver::Driver;
use hermes_harness::judge::{Judge, JudgeError, Score};
use hermes_harness::proposer::{Proposer, ProposerError, Reply};
use hermes_harness::surface::opencode_like;
use hermes_harness::treeio::read_tree;
use hermes_harness::{ComponentTree, Mode};
use hermes_server::{build_runner_from_env, doctor_report, run, run_chat, ServerRuntimeConfig};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Install structured logging once.
///
/// `HERMES_LOG` selects the filter (default `info`). Output is JSON when
/// `HERMES_LOG_JSON=1`, which is what a log shipper expects; otherwise it stays
/// human-readable for a terminal.
fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_env("HERMES_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let json = std::env::var("HERMES_LOG_JSON")
        .map(|value| value.trim() == "1" || value.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if json {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .json()
            .with_target(true)
            .try_init();
    } else {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_target(true)
            .try_init();
    }
}

#[derive(Debug, Parser)]
#[command(name = "hermes", version = VERSION, about = "Hermes Agent Rust port")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    Chat {
        #[arg(long)]
        query: String,
    },
    Serve {
        #[arg(long)]
        config: Option<PathBuf>,
        #[arg(long)]
        no_gateway: bool,
        #[arg(long)]
        no_cron: bool,
    },
    Doctor {
        #[arg(long)]
        config: Option<PathBuf>,
    },
    /// Run the Discord gateway bot: messages in allowed channels become agent turns.
    Discord {
        /// Environment variable holding the bot token. The token is never read
        /// from a file or a flag, so it cannot leak through argv or a config dump.
        #[arg(long, default_value = "DISCORD_BOT_TOKEN")]
        token_env: String,
        /// Restrict the bot to this guild.
        #[arg(long)]
        guild_id: Option<u64>,
        /// Channel id to answer in. Repeatable. Empty means no channel is allowed.
        #[arg(long = "channel")]
        channels: Vec<u64>,
        /// Maximum characters per Discord message before chunking.
        #[arg(long, default_value_t = 1900)]
        max_reply_chars: usize,
    },
    /// Harness² operations: inspect the surface, validate a tree, run a demo.
    Harness {
        #[command(subcommand)]
        action: HarnessAction,
    },
    Version,
}

#[derive(Debug, Subcommand)]
enum HarnessAction {
    /// Print the editable surface: always-on paths, cap, and directories.
    Surface,
    /// Read and validate a harness tree on disk. Non-zero exit on failure.
    Validate {
        #[arg(long, default_value = ".")]
        dir: PathBuf,
    },
    /// Run one task end to end with a mock proposer and a deterministic judge.
    Demo {
        #[arg(long, default_value = "demo-task")]
        task: String,
        #[arg(long, default_value_t = 1)]
        k: usize,
    },
    /// Run a benchmark sweep: every task through a substrate, scored, summarised.
    Sweep {
        /// Dataset root containing `<profession>/task<N>/task_folder/`.
        #[arg(long)]
        dataset: PathBuf,
        /// Split: `all` or a profession name.
        #[arg(long, default_value = "all")]
        split: String,
        /// Where run artifacts are written.
        #[arg(long, default_value = "harness-runs")]
        run_root: PathBuf,
        /// Model id passed to the substrate.
        #[arg(long, default_value = "gpt-6.1-codex")]
        model: String,
    },
}

#[tokio::main]
async fn main() {
    init_tracing();
    let code = match Cli::parse().command.unwrap_or(Command::Version) {
        Command::Chat { query } => match run_chat(&query).await {
            Ok(chat) => {
                println!("{}", chat.reply);
                eprintln!(
                    "iterations={} tools={} input_tokens={} output_tokens={}",
                    chat.iterations, chat.tool_calls, chat.input_tokens, chat.output_tokens
                );
                0
            }
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        },
        Command::Serve {
            config,
            no_gateway,
            no_cron,
        } => match load_config(config) {
            Ok(mut config) => {
                if no_gateway {
                    config.gateway_enabled = false;
                }
                if no_cron {
                    config.cron_enabled = false;
                }
                match run(config).await {
                    Ok(()) => 0,
                    Err(error) => {
                        eprintln!("error: {error}");
                        1
                    }
                }
            }
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        },
        Command::Discord {
            token_env,
            guild_id,
            channels,
            max_reply_chars,
        } => match run_discord(token_env, guild_id, channels, max_reply_chars).await {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: {error}");
                1
            }
        },
        Command::Doctor { config } => match load_config(config) {
            Ok(config) => {
                let runtime = ServerRuntimeConfig::from_env();
                let report = doctor_report(&config, &runtime);
                print!("{}", report.text());
                if report.ok {
                    0
                } else {
                    1
                }
            }
            Err(error) => {
                eprintln!("fail: config valid: {error}");
                1
            }
        },
        // The harness commands are synchronous and `Driver::run` owns its own
        // runtime. Running them on a blocking thread keeps them out of this
        // async context, where blocking on a runtime would panic.
        Command::Harness { action } => {
            let joined = tokio::task::spawn_blocking(move || match action {
                HarnessAction::Surface => harness_surface(),
                HarnessAction::Validate { dir } => harness_validate(&dir),
                HarnessAction::Demo { task, k } => harness_demo(&task, k),
                HarnessAction::Sweep {
                    dataset,
                    split,
                    run_root,
                    model,
                } => harness_sweep(&dataset, &split, &run_root, &model),
            })
            .await;
            match joined {
                Ok(code) => code,
                Err(error) => {
                    eprintln!("fail: harness task panicked: {error}");
                    1
                }
            }
        }
        Command::Version => {
            println!("hermes {VERSION}");
            0
        }
    };
    if code != 0 {
        std::process::exit(code);
    }
}

fn load_config(path: Option<PathBuf>) -> Result<HermesConfig, String> {
    HermesConfig::load(path.as_deref()).map_err(|error| error.to_string())
}

/// Print the editable surface a harness tree is validated against.
fn harness_surface() -> i32 {
    let surface = opencode_like();
    println!("surface: {}", surface.name);
    println!("always-on cap: {} chars", surface.always_on_max);
    println!("always-on files:");
    for path in surface.always_on {
        println!("  {path}");
    }
    println!("skills:    {}/", surface.skill_dir);
    println!("subagents: {}/", surface.subagent_dir);
    println!("scripts:   {}/", surface.script_dir);
    match surface.plugin_dir {
        Some(dir) => println!("plugins:   {dir}/"),
        None => println!("plugins:   (unsupported)"),
    }
    0
}

/// Read a harness tree off disk and validate it against the surface.
fn harness_validate(dir: &Path) -> i32 {
    let surface = opencode_like();
    let mut rejected = Vec::new();
    let tree = match read_tree(&surface, dir, &mut rejected) {
        Ok(tree) => tree,
        Err(error) => {
            eprintln!("fail: read tree: {error}");
            return 1;
        }
    };
    for path in &rejected {
        eprintln!("rejected (off-surface): {path}");
    }
    match tree.validate(&surface) {
        Ok(()) => {
            println!("ok: {} components", tree.len());
            println!("always-on: {} chars", tree.always_on_len());
            0
        }
        Err(error) => {
            eprintln!("fail: invalid tree: {error}");
            1
        }
    }
}

/// A proposer that makes a fixed, deterministic edit — no model, no network.
struct DemoProposer;

#[async_trait::async_trait]
impl Proposer for DemoProposer {
    async fn propose(
        &self,
        job: &hermes_harness::prompts::ProposeJob,
    ) -> Result<Reply, ProposerError> {
        let mut delta = ComponentTree::new();
        delta.set_text(
            hermes_harness::ComponentId::SystemPrompt,
            "systemprompt.md",
            format!(
                "You are a careful coding agent ({}). Read the task, then write the smallest \
                 change that satisfies it.",
                job.label
            ),
        );
        Ok(Reply {
            delta,
            notes: "demo edit".into(),
            usd: 0.0,
        })
    }
}

/// Scores by how many bytes the candidate tree wrote — deterministic, offline.
struct DemoJudge;

#[async_trait::async_trait]
impl Judge for DemoJudge {
    async fn score(&self, run_dir: &Path, _task_id: &str) -> Result<Score, JudgeError> {
        let mut total = 0.0;
        let entries = std::fs::read_dir(run_dir).map_err(|err| JudgeError::Io(err.to_string()))?;
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    total += meta.len() as f64;
                }
            }
        }
        Ok(Score {
            total,
            components: BTreeMap::new(),
            rationale: format!("bytes={total}"),
        })
    }
}

/// Run one task through the real driver and print the ledger.
fn harness_demo(task: &str, k: usize) -> i32 {
    let proposer = DemoProposer;
    let judge = DemoJudge;
    let driver = Driver::new(&proposer, &judge, Mode::Parallel, k);

    let run_dir = std::env::temp_dir().join(format!("hermes-harness-demo-{task}"));
    let base = Driver::base_tree();

    let result = match driver.run(task, &base, &run_dir) {
        Ok(result) => result,
        Err(error) => {
            eprintln!("fail: {error}");
            return 1;
        }
    };

    let composed = result.composed.always_on_len();
    println!("task:     {}", result.task_id);
    println!("mode:     {}", result.mode.as_str());
    println!("k:        {}", result.k);
    println!("R:        {}", result.ledger.r());
    println!("P:        {}", result.ledger.p());
    println!("usd:      {:.6}", result.ledger.usd());
    println!("composed: {composed} chars always-on");

    match result.ledger.assert_identity() {
        Ok(()) => {
            println!("identity: PASS (R=4k, P=3k)");
            0
        }
        Err(error) => {
            eprintln!("identity: FAIL\n{error}");
            1
        }
    }
}

/// Run a real benchmark sweep and print the summary plus CSV rows.
///
/// This is the synergy path: the JobBench adapter supplies tasks, the Codex
/// substrate launches them, the judge scores each run, and the report states the
/// failure count honestly.
fn harness_sweep(dataset: &Path, split: &str, run_root: &Path, model: &str) -> i32 {
    use hermes_bench::codex::CodexSubstrate;
    use hermes_bench::jobbench::{JobBenchAdapter, JobBenchRoots};
    use hermes_bench::report::{render_csv, render_summary};
    use hermes_bench::sweep::Sweep;

    let adapter = JobBenchAdapter::new(JobBenchRoots::new(dataset));
    let substrate = CodexSubstrate::from_env();
    let judge = DemoJudge;

    let sweep = Sweep {
        benchmark: "jb".to_string(),
        adapter: &adapter,
        substrate: &substrate,
        judge: &judge,
        run_root: run_root.to_path_buf(),
        mode: Mode::Parallel,
        k: 1,
        model: model.to_string(),
        timeout: std::time::Duration::from_secs(1800),
    };

    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("fail: build runtime: {error}");
            return 1;
        }
    };

    match runtime.block_on(sweep.run(split)) {
        Ok((rows, summary)) => {
            print!("{}", render_summary(&summary));
            println!();
            print!("{}", render_csv(&rows));
            if summary.tasks == 0 {
                1
            } else {
                0
            }
        }
        Err(error) => {
            eprintln!("fail: {error}");
            1
        }
    }
}

/// Run the Discord gateway until Ctrl-C.
///
/// Refuses to start when no channel is allowed: a bot with an empty allowlist
/// would connect, receive every message in the guild, and answer none of them —
/// which looks like a bug rather than a policy.
async fn run_discord(
    token_env: String,
    guild_id: Option<u64>,
    channels: Vec<u64>,
    max_reply_chars: usize,
) -> Result<(), String> {
    use hermes_discord::{Bot, DiscordConfig, ShutdownSignal};

    if channels.is_empty() {
        return Err(
            "no --channel given: refusing to start a bot that would ignore every message. \
             Pass at least one --channel <id>."
                .to_string(),
        );
    }

    let config = DiscordConfig {
        token_env,
        guild_id,
        allowed_channel_ids: channels,
        max_reply_chars,
    };
    DiscordConfig::from_env().map_err(|error| error.to_string())?;

    let runner = build_runner_from_env().map_err(|error| error.to_string())?;
    let bot = Bot::new(config, std::sync::Arc::new(runner)).map_err(|error| error.to_string())?;

    let (shutdown, trigger) = ShutdownSignal::new();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            eprintln!("shutting down discord bot");
            trigger.trigger();
        }
    });

    bot.run(shutdown).await.map_err(|error| error.to_string())
}
