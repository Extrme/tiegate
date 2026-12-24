//! `tase2-cli` checks a partner without the gateway: what it is, what it holds
//! and what it reports. It has no command that writes a point or controls a
//! device. Only `watch` writes to the partner at all: its own data sets and
//! transfer sets, which it removes and stops when it ends.
#![forbid(unsafe_code)]

mod connect;
mod list;
mod read;
mod show;
mod watch;

use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
use tase2_client::check::CheckError;
use tase2_mms::MmsError;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Checks a TASE.2 partner. It only reads.",
    after_help = "Every command opens an association of its own. Partners often allow one per \
                  bilateral table: stop the gateway's connection to this partner first."
)]
pub struct Arguments {
    /// A TOML file like the gateway's; it need not name a point list
    #[arg(long)]
    pub profile: PathBuf,
    /// Which partner, if the profile has several
    #[arg(long)]
    pub partner: Option<String>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// What the partner is and which points and data sets it has
    List,
    /// Read one point
    Read {
        /// NAME in the partner's domain, DOMAIN/NAME, or /NAME for one of the
        /// whole server
        point: String,
        /// What the point is; taken from the point list if it is there
        #[arg(long)]
        kind: Option<Kind>,
    },
    /// Show what the partner reports on the points of the list, until Ctrl-C.
    /// Only one at a time per partner domain: a second one would replace the
    /// data sets of the first.
    Watch,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Kind {
    Real,
    Discrete,
    State,
}

/// Why the tool gave up.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    #[error("{0}")]
    Profile(String),
    #[error("layer=TCP {0}")]
    Network(std::io::Error),
    #[error("cannot write the output: {0}")]
    Output(#[from] std::io::Error),
    #[error(transparent)]
    Mms(#[from] MmsError),
    #[error(transparent)]
    Check(#[from] CheckError),
    #[error("{0}")]
    Partner(String),
}

/// Does what `arguments` ask and writes what is found to `out`. `watch` goes on
/// until `stop` is done.
pub async fn run(
    arguments: Arguments,
    out: &mut dyn Write,
    stop: impl Future<Output = ()>,
) -> Result<(), Failure> {
    let target = connect::target(&arguments, out)?;
    match arguments.command {
        Command::List => list::list(target, out).await,
        Command::Read { point, kind } => read::read(target, &point, kind, out).await,
        Command::Watch => watch::watch(target, out, stop).await,
    }
}
