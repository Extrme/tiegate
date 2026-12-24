//! The read-only command line tool of TieGate.
#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use tase2_cli::{Arguments, run};

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let mut out = std::io::stdout();
    let stop = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // Without it the tool ends only with the process.
            std::future::pending::<()>().await;
        }
    };
    match run(arguments, &mut out, stop).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("error: {failure}");
            ExitCode::FAILURE
        }
    }
}
