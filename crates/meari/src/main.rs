//! Meari command-line entry point.

use std::io;
use std::process::ExitCode;

use meari::{Host, SystemHost};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> ExitCode {
    let filter = SystemHost.var_os("RUST_LOG").map_or_else(
        || EnvFilter::new("warn"),
        |value| EnvFilter::new(value.to_string_lossy()),
    );
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(io::stderr)
        .init();

    ExitCode::from(
        meari::run(
            std::env::args_os(),
            &SystemHost,
            &mut io::stdout(),
            &mut io::stderr(),
        )
        .await,
    )
}
