//! The TieGate gateway binary.
#![forbid(unsafe_code)]

mod run;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use gw_core::config::{self, Config};
use gw_core::feed;

#[derive(Parser)]
#[command(
    version,
    about = "Reads from a partner over TASE.2 and publishes over OPC UA and MQTT"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check the configuration without connecting to anything
    Check {
        #[arg(long, default_value = "gateway.toml")]
        config: PathBuf,
    },
    /// Run the gateway
    Run {
        #[arg(long, default_value = "gateway.toml")]
        config: PathBuf,
    },
}

/// The one way to a configuration, for checking and for starting alike: what
/// is rejected here is never run.
fn configuration(path: &Path) -> Option<Config> {
    let problems = match config::load(path) {
        Ok(config) => {
            for warning in config.warnings() {
                eprintln!("warning: {warning}");
            }
            // Whether certificate, key and authority of a partner can be used.
            let unusable = config.partners.iter().filter_map(|partner| {
                let error = feed::tls(partner).err()?;
                Some(format!("partner {}: {error}", partner.name))
            });
            let unusable: Vec<String> = unusable.collect();
            if unusable.is_empty() {
                return Some(config);
            }
            unusable
        }
        Err(problems) => problems.iter().map(ToString::to_string).collect(),
    };
    for problem in &problems {
        eprintln!("{problem}");
    }
    eprintln!("the configuration has {} problem(s)", problems.len());
    None
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    let (Command::Check { config: path } | Command::Run { config: path }) = &arguments.command;
    let Some(config) = configuration(path) else {
        return ExitCode::FAILURE;
    };
    match arguments.command {
        Command::Check { .. } => {
            println!(
                "the configuration is in order: {} partner(s), {} point(s)",
                config.partners.len(),
                config.points.len()
            );
            ExitCode::SUCCESS
        }
        Command::Run { .. } => {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();
            let done = tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|runtime| runtime.block_on(run::run(config)));
            match done {
                Ok(()) => ExitCode::SUCCESS,
                Err(reason) => {
                    eprintln!("error: {reason}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}
