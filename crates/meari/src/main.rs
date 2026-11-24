//! Meari headless core binary: background sync daemon, local web/API server, and CLI.

use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "meari",
    version,
    about = "Cross-platform serverless cloud folder sync backed by S3/R2"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Start the background sync daemon and 127.0.0.1 control server.
    Daemon,
    /// Trigger a manual one-shot sync for a vault (M2).
    Sync {
        /// Vault identifier to synchronize.
        vault_id: String,
    },
    /// Show daemon and vault synchronization status.
    Status,
    /// Inspect a raw manifest envelope file and print human-readable metadata.
    InspectManifest {
        /// Path to a local manifest binary file.
        path: std::path::PathBuf,
    },
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Daemon => {
            tracing::info!("meari daemon command is scaffolded (implemented in M3/M4)");
        }
        Command::Sync { vault_id } => {
            tracing::info!(%vault_id, "meari sync command is scaffolded (implemented in M2)");
        }
        Command::Status => {
            tracing::info!("meari status command is scaffolded (implemented in M2/M4)");
        }
        Command::InspectManifest { path } => {
            tracing::info!(path = %path.display(), "manifest inspection is scaffolded (implemented in M2)");
        }
    }
}
