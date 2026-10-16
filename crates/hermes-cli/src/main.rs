use clap::{Parser, Subcommand};
use hermes_agent::{Agent, EchoProvider};
use hermes_config::HermesConfig;
use hermes_server::run;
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
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    match cli.command.unwrap_or(Command::Version) {
        Command::Chat { query } => {
            let response = Agent::new(EchoProvider).run_turn(query).await?;
            println!("{}", response.message.content);
        }
        Command::Serve {
            config,
            no_gateway,
            no_cron,
        } => {
            let mut config = HermesConfig::load(config.as_deref())?;
            if no_gateway {
                config.gateway_enabled = false;
            }
            if no_cron {
                config.cron_enabled = false;
            }
            eprintln!("hermes server listening on {}", config.bind);
            run(config).await?;
        }
        Command::Doctor { config } => {
            let config = HermesConfig::load(config.as_deref())?;
            config.validate()?;
            println!("ok: config and local server prerequisites are valid");
        }
        Command::Version => println!("hermes {}", VERSION),
    }
    Ok(())
}
