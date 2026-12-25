//! The TieGate gateway binary.
#![forbid(unsafe_code)]

mod captures;
mod metrics;
mod run;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use gw_core::config::{self, Config, Security};
use gw_core::feed;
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
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum LogFormat {
    /// One line of text for people
    Text,
    /// One JSON object per line for programs
    Json,
}

/// The one way to a configuration, for checking and for starting alike: what
/// is rejected here is never run. What there is to say is plain text, or goes
/// into the log where that is to be read by programs.
fn configuration(path: &Path, format: LogFormat, checking: bool) -> Option<Config> {
    let warning = |text: &str| match format {
        LogFormat::Text => eprintln!("warning: {text}"),
        LogFormat::Json => warn!("{text}"),
    };
    let problem = |text: &str| match format {
        LogFormat::Text => eprintln!("{text}"),
        LogFormat::Json => error!("{text}"),
    };
    // Set by systemd for a service that may write only there.
    let loaded = match std::env::var_os("STATE_DIRECTORY") {
        Some(state) => config::load_writing_to(path, Path::new(&state)),
        None => config::load(path),
    };
    let problems = match loaded {
        Ok(config) => {
            for text in config.warnings() {
                warning(&text);
            }
            if checking {
                for remark in &config.remarks {
                    warning(&remark.to_string());
                }
            }
            // Whether the certificate files of a partner can be used.
            let mut unusable = Vec::new();
            for partner in &config.partners {
                let name = &partner.name;
                match (feed::tls(partner), &partner.security) {
                    (Err(error), _) => unusable.push(format!("partner {name}: {error}")),
                    (Ok(Some(tls)), Security::Tls { warn_before, .. }) => {
                        for text in tls.warnings(*warn_before) {
                            match format {
                                LogFormat::Text => warning(&format!("partner {name}: {text}")),
                                LogFormat::Json => warn!(partner = %name, "{text}"),
                            }
                        }
                    }
                    _ => {}
                }
            }
            if let Some(opcua) = &config.opcua
                && let Err(error) = gw_opcua::check_user_certificates(&opcua.users)
            {
                unusable.push(format!("opcua: {error}"));
            }
            if unusable.is_empty() {
                return Some(config);
            }
            unusable
        }
        Err(problems) => problems.iter().map(ToString::to_string).collect(),
    };
    for text in &problems {
        problem(text);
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
            let Some(config) = configuration(&path, LogFormat::Text, true) else {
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
        } => {
            log(log_format);
            let Some(config) = configuration(&path, log_format, false) else {
                return ExitCode::from(BAD_CONFIGURATION);
            };
            let done = tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|runtime| {
                    let done = runtime.block_on(run::run(config));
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
    }
}
