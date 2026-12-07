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

    ///
    /// Show this month's spend per mode and provider, and how much is estimated.
    Spend {
        /// State database (defaults to the platform state directory).
        #[arg(long, value_name = "PATH")]
        db: Option<PathBuf>,

        /// Month in `YYYY-MM` form (defaults to the current UTC month).
        #[arg(long, value_name = "YYYY-MM")]
        month: Option<String>,

        /// Machine-readable output.
        #[arg(long)]
        json: bool,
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
        Command::Spend { db, month, json } => {
            let path = db.unwrap_or_else(lanemux::store::default_db_path);
            let period = month.unwrap_or_else(|| {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|elapsed| elapsed.as_millis() as i64)
                    .unwrap_or(0);
                lanemux::clock::month_period(now)
            });
            print_spend(&path, &period, json)?;
        }
    }

    Ok(())
}

fn print_spend(path: &std::path::Path, period: &str, json_output: bool) -> anyhow::Result<()> {
    if !path.exists() {
        anyhow::bail!(
            "no state database at {}; run `lanemux serve` first",
            path.display()
        );
    }

    let rows = lanemux::store::spend_report(path, period)
        .map_err(|error| anyhow::anyhow!("reading spend from {}: {error}", path.display()))?;
    let (modes, providers) = lanemux::store::rollup(&rows);

    if json_output {
        let modes = modes
            .iter()
            .map(|(mode, usd, estimated, requests)| {
                serde_json::json!({
                    "mode": mode,
                    "usd": usd,
                    "estimated_usd": estimated,
                    "requests": requests,
                })
            })
            .collect::<Vec<_>>();
        let providers = providers
            .iter()
            .map(|(provider, usd, estimated, requests)| {
                serde_json::json!({
                    "provider": provider,
                    "usd": usd,
                    "estimated_usd": estimated,
                    "requests": requests,
                })
            })
            .collect::<Vec<_>>();
        println!(
            "{}",
            serde_json::json!({
                "period": period,
                "by_mode": modes,
                "by_provider": providers,
            })
        );
        return Ok(());
    }

    if rows.is_empty() {
        println!("{period} (UTC): no spend recorded");
        return Ok(());
    }

    println!("{period} (UTC)");
    println!();
    println!(
        "{:<12} {:<20} {:>12} {:>12} {:>10}",
        "mode", "provider", "spend", "estimated", "requests"
    );
    for (mode, usd, estimated, requests) in &modes {
        println!(
            "{:<12} {:<20} {:>12} {:>12} {:>10}",
            mode,
            "(all providers)",
            money(*usd),
            money(*estimated),
            requests
        );
    }
    for (provider, usd, estimated, requests) in &providers {
        println!(
            "{:<12} {:<20} {:>12} {:>12} {:>10}",
            "(all modes)",
            provider,
            money(*usd),
            money(*estimated),
            requests
        );
    }

    let total: f64 = rows.iter().map(|row| row.usd).sum();
    let estimated: f64 = rows.iter().map(|row| row.estimated_usd).sum();
    let requests: u64 = rows.iter().map(|row| row.requests).sum();
    println!();
    println!(
        "total {total}, estimated {estimated} ({:.1}% guesswork), {requests} requests",
        if total > 0.0 {
            estimated / total * 100.0
        } else {
            0.0
        },
        total = money(total),
        estimated = money(estimated),
    );
    Ok(())
}

fn money(value: f64) -> String {
    format!("${value:.6}")
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("lanemux=info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}
