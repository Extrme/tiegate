//! The TieGate gateway binary.
#![forbid(unsafe_code)]

mod captures;
mod check;
mod clients;
mod gateway;
mod metrics;
mod names;
mod reload;
mod run;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use gw_core::config::{self, Config};
use gw_core::exchange::{self, Files};
use tracing::{error, warn};

/// How long, at the end, writing to disk may still take.
const LAST_WRITES: std::time::Duration = std::time::Duration::from_secs(5);
/// The exit status of `run` for a configuration that cannot be started, as
/// `EX_CONFIG` of BSD: the service is not started over for it.
const BAD_CONFIGURATION: u8 = 78;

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
        /// How the log on standard error is written
        #[arg(long, value_enum, default_value = "text")]
        log_format: LogFormat,
        /// The folder through which another configuration can be asked for
        /// while the gateway runs
        #[arg(long)]
        exchange: Option<PathBuf>,
    },
    /// Have the running gateway take over its configuration files as they are
    /// now
    Reload {
        /// The folder the gateway was started with
        #[arg(long, default_value = exchange::FOLDER)]
        exchange: PathBuf,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    /// One line of text for people
    Text,
    /// One JSON object per line for programs
    Json,
}

/// Reads and judges the configuration, and says what there is to say: as
/// plain text, or in the log where that is to be read by programs.
fn configuration(path: &Path, format: LogFormat, checking: bool) -> Option<(Config, Files)> {
    let warning = |partner: Option<&str>, text: &str| match (format, partner) {
        (LogFormat::Text, Some(partner)) => eprintln!("warning: partner {partner}: {text}"),
        (LogFormat::Text, None) => eprintln!("warning: {text}"),
        (LogFormat::Json, Some(partner)) => warn!(partner, "{text}"),
        (LogFormat::Json, None) => warn!("{text}"),
    };
    let problem = |text: &str| match format {
        LogFormat::Text => eprintln!("{text}"),
        LogFormat::Json => error!("{text}"),
    };
    let judged = config::read_texts(path).and_then(|texts| {
        let judged = check::judge(path, &texts)?;
        Ok((judged, check::files_of(&texts)))
    });
    let problems = match judged {
        Ok((judged, files)) => {
            for (partner, text) in &judged.warnings {
                warning(partner.as_deref(), text);
            }
            if checking {
                for remark in &judged.config.remarks {
                    warning(None, &remark.to_string());
                }
            }
            return Some((judged.config, files));
        }
        Err(problems) => problems,
    };
    for each in &problems {
        problem(&each.to_string());
    }
    problem(&format!(
        "the configuration has {} problem(s)",
        problems.len()
    ));
    None
}

/// The log of the running gateway.
fn log(format: LogFormat) {
    let logs = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .with_ansi(false);
    match format {
        LogFormat::Text => logs.init(),
        LogFormat::Json => logs.json().init(),
    }
}

fn main() -> ExitCode {
    match Arguments::parse().command {
        Command::Check { config: path } => {
            let Some((config, _)) = configuration(&path, LogFormat::Text, true) else {
                return ExitCode::FAILURE;
            };
            println!(
                "the configuration is in order: {} partner(s), {} point(s)",
                config.partners.len(),
                config.points.len()
            );
            ExitCode::SUCCESS
        }
        Command::Run {
            config: path,
            log_format,
            exchange,
        } => {
            log(log_format);
            let Some((config, files)) = configuration(&path, log_format, false) else {
                return ExitCode::from(BAD_CONFIGURATION);
            };
            let start = run::Start {
                config,
                files,
                path,
                exchange,
            };
            let done = tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    let done = runtime.block_on(run::run(start));
                    // A disk that hangs does not keep the process from ending.
                    runtime.shutdown_timeout(LAST_WRITES);
                    done
                });
            match done {
                Ok(()) => ExitCode::SUCCESS,
                Err(reason) => {
                    match log_format {
                        LogFormat::Text => eprintln!("error: {reason}"),
                        LogFormat::Json => error!("{reason}"),
                    }
                    ExitCode::FAILURE
                }
            }
        }
        Command::Reload { exchange } => match tokio::runtime::Runtime::new() {
            Ok(runtime) => runtime.block_on(reload::ask(&exchange)),
            Err(error) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
        },
    }
}
