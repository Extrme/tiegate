//! `tiegate-ui`: serves the configuration UI and keeps its users.
#![forbid(unsafe_code)]

use std::io::{BufRead, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand, ValueEnum};
use gw_ui::server::{self, App};
use gw_ui::settings::{FILE, Settings};
use gw_ui::users::{Role, Users};
use tokio::net::TcpListener;
use tracing::{info, warn};

#[derive(Parser)]
#[command(
    version,
    name = "tiegate-ui",
    about = "The web interface that configures the gateway"
)]
struct Arguments {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the pages
    Run(File),
    /// Keep the users who may sign in
    #[command(subcommand)]
    User(UserCommand),
}

#[derive(Args)]
struct File {
    /// The settings of the UI
    #[arg(long, default_value = FILE)]
    config: PathBuf,
}

#[derive(Subcommand)]
enum UserCommand {
    /// Add a user; the password is asked for
    Add {
        name: String,
        #[arg(long, value_enum)]
        role: NewRole,
        #[command(flatten)]
        file: File,
    },
    /// Give a user another password
    Password {
        name: String,
        #[command(flatten)]
        file: File,
    },
    /// Remove a user
    Remove {
        name: String,
        #[command(flatten)]
        file: File,
    },
    /// List the users and their roles
    List(File),
}

#[derive(Clone, Copy, ValueEnum)]
enum NewRole {
    /// Sees the configuration
    Viewer,
    /// Also changes and applies it
    Editor,
}

/// Asked twice from a person, one line of what is piped in.
fn password() -> Result<String, String> {
    let input = std::io::stdin();
    if input.is_terminal() {
        let ask = |prompt| rpassword::prompt_password(prompt).map_err(|error| error.to_string());
        let first = ask("Password: ")?;
        if ask("Once more: ")? != first {
            return Err("the two differ".to_owned());
        }
        Ok(first)
    } else {
        let mut line = String::new();
        input
            .lock()
            .read_line(&mut line)
            .map_err(|error| error.to_string())?;
        Ok(line.trim_end_matches(['\r', '\n']).to_owned())
    }
}

/// Changes the users file of the settings at `file`.
fn change(
    file: &Path,
    change: impl FnOnce(&mut Users) -> Result<(), String>,
) -> Result<(), String> {
    let settings = Settings::load(file)?;
    let mut users = Users::load(&settings.users)?;
    change(&mut users)?;
    users.save(&settings.users)
}

fn user(command: UserCommand) -> Result<(), String> {
    match command {
        UserCommand::Add { name, role, file } => {
            let role = match role {
                NewRole::Viewer => Role::Viewer,
                NewRole::Editor => Role::Editor,
            };
            let password = password()?;
            change(&file.config, |users| users.add(&name, &password, role))
        }
        UserCommand::Password { name, file } => {
            let password = password()?;
            change(&file.config, |users| users.set_password(&name, &password))
        }
        UserCommand::Remove { name, file } => change(&file.config, |users| users.remove(&name)),
        UserCommand::List(file) => {
            let settings = Settings::load(&file.config)?;
            for user in Users::load(&settings.users)?.users {
                println!("{}\t{}", user.name, user.role);
            }
            Ok(())
        }
    }
}

/// Resolves when the process is asked to end.
async fn asked_to_end() {
    let interrupted = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let terminated = async {
            match signal(SignalKind::terminate()) {
                Ok(mut signal) => {
                    signal.recv().await;
                }
                Err(_) => std::future::pending().await,
            }
        };
        tokio::select! {
            () = interrupted => {}
            () = terminated => {}
        }
    }
    #[cfg(not(unix))]
    interrupted.await;
}

async fn run(file: &Path) -> Result<(), String> {
    let settings = Settings::load(file)?;
    // Found now, not at the first sign-in.
    if Users::load(&settings.users)?.users.is_empty() {
        warn!("there are no users: add one with `tiegate-ui user add`");
    }
    let acceptor = server::tls(&settings)?;
    let listener = TcpListener::bind(settings.listen)
        .await
        .map_err(|error| format!("cannot listen at {}: {error}", settings.listen))?;
    let address = listener.local_addr().unwrap_or(settings.listen);
    let app = App::new(settings)?;
    info!(%address, "the configuration UI is served over HTTPS");
    tokio::select! {
        () = server::serve(listener, acceptor, app) => {}
        () = asked_to_end() => info!("ending"),
    }
    Ok(())
}

fn main() -> ExitCode {
    let done = match Arguments::parse().command {
        Command::User(command) => user(command),
        Command::Run(file) => {
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::INFO)
                .with_writer(std::io::stderr)
                .with_ansi(false)
                .init();
            tokio::runtime::Runtime::new()
                .map_err(|error| error.to_string())
                .and_then(|runtime| runtime.block_on(run(&file.config)))
        }
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("error: {reason}");
            ExitCode::FAILURE
        }
    }
}
