//! The read-only command line tool of TieGate.
#![forbid(unsafe_code)]

use std::process::ExitCode;

use clap::Parser;
use tase2_cli::{Arguments, run};
use tokio::signal::ctrl_c;

/// Waits until we are asked to end: Ctrl-C, and on Unix also a kill or a lost
/// terminal.
async fn asked_to_end() {
    let interrupted = async {
        if ctrl_c().await.is_err() {
            // Without it the tool ends only with the process.
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let other = |kind| async move {
            match signal(kind) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! {
            () = interrupted => {}
            () = other(SignalKind::terminate()) => {}
            () = other(SignalKind::hangup()) => {}
        }
    }
    #[cfg(not(unix))]
    interrupted.await;
}

#[tokio::main]
async fn main() -> ExitCode {
    let arguments = Arguments::parse();
    // What the protocol layers have to say beside what the tool finds.
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .with_writer(std::io::stderr)
        .init();
    let mut out = std::io::stdout();
    let stop = async {
        asked_to_end().await;
        eprintln!("ending; Ctrl-C again to leave at once");
        tokio::spawn(async {
            if ctrl_c().await.is_ok() {
                eprintln!("left without cleaning up at the partner");
                std::process::exit(130);
            }
        });
    };
    match run(arguments, &mut out, stop).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("error: {failure}");
            ExitCode::FAILURE
        }
    }
}
