use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "freelane",
    version,
    about = "A local OpenAI-compatible router that always answers with a free model"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    ///
    /// Run the local OpenAI-compatible gateway in the foreground.
    Serve {
        /// Path to freelane.toml (defaults to ./freelane.toml, then ~/.config).
        #[arg(long, short, value_name = "PATH")]
        config: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    init_tracing();
    let cli = Cli::parse();

    match cli.command {
        Command::Serve { config } => {
            let path = freelane::config::resolve_config_path(config)?;
            freelane::server::serve(path).await?;
        }
    }

    Ok(())
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("freelane=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
