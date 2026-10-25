use clap::{Parser, Subcommand};
use hermes_config::HermesConfig;
use hermes_server::{doctor_report, run, run_chat, ServerRuntimeConfig};
use std::path::PathBuf;

const VERSION: &str = env!("CARGO_PKG_VERSION");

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
    Version,
}

#[tokio::main]
async fn main() {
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
