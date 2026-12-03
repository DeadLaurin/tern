//! Thin entry point for the `tern` binary.

use clap::Parser;

#[tokio::main]
async fn main() {
    init_tracing();
    let cli = tern_cli::cli::Cli::parse();
    let code = tern_cli::run(cli).await;
    std::process::exit(code);
}

/// Initializes a stderr logger when `TERN_LOG` is set (for example `TERN_LOG=debug`).
fn init_tracing() {
    let filter = std::env::var(tracing_subscriber::EnvFilter::DEFAULT_ENV)
        .or_else(|_| std::env::var("TERN_LOG"))
        .unwrap_or_default();
    if filter.trim().is_empty() {
        return;
    }
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();
    tracing::debug!("tern {} starting", env!("CARGO_PKG_VERSION"));
}
