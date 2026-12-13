use anyhow::Result;
use clap::Parser;
use corpeti_daemon::run_daemon;
use std::path::PathBuf;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(name = "corpeti-castd", about = "Ultra-low-latency Miracast background daemon")]
struct Args {
    /// Custom Unix domain socket path
    #[arg(long)]
    socket: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();
    let args = Args::parse();
    run_daemon(args.socket).await
}
