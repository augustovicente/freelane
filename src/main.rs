use std::path::PathBuf;

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "lanemux",
    version,
    about = "A local OpenAI-compatible gateway with selectable cost modes"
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
        /// Path to lanemux.toml (defaults to ./lanemux.toml, then ~/.config).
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
            let path = lanemux::config::resolve_config_path(config)?;
            lanemux::server::serve(path).await?;
        }
    }

    Ok(())
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("lanemux=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
