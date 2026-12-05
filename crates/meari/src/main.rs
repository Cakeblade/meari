//! Meari command-line entry point.

use std::io::{self, Write as _};
use std::process::ExitCode;

use meari::{EXIT_ERROR, SystemHost};

fn main() -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            drop(writeln!(
                io::stderr(),
                "error: could not create the Tokio runtime: {error}"
            ));
            return ExitCode::from(EXIT_ERROR);
        }
    };

    let code = runtime.block_on(meari::run(
        std::env::args_os(),
        &SystemHost,
        &mut io::stdout(),
        &mut io::stderr(),
    ));
    runtime.shutdown_background();
    ExitCode::from(code)
}
