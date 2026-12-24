//! `tase2-sim`: a partner for the gateway to talk to, from the gateway's own
//! configuration. Values are changed by lines on standard input:
//!
//! ```text
//! set DOMAIN/NAME VALUE      or  set NAME VALUE for a point of the whole server
//! quality DOMAIN/NAME valid|held|suspect|notvalid
//! cut                        ends every connection
//! wait SECONDS
//! ```
//!
//! So a file of such lines, piped in, is a script.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::Parser;
use gw_core::config::{self, Config, Endpoint, Security};
use tase2_client::point::{Flags, Number, PointKind, Validity};
use tase2_client::tls::{Material, Tls};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::signal::ctrl_c;
use tokio::time::sleep;

#[derive(Parser)]
#[command(version, about = "A simulated TASE.2 partner, for tests only")]
struct Arguments {
    /// The gateway's configuration, with its point list
    #[arg(long)]
    config: PathBuf,
    /// Which partner to play, if the file holds several
    #[arg(long)]
    partner: Option<String>,
    /// Accept connections here, instead of where the gateway connects to
    #[arg(long, conflicts_with = "call")]
    listen: Option<String>,
    /// Connect to the gateway here, instead of where it listens
    #[arg(long)]
    call: Option<String>,
    /// The simulator's certificate, for a partner that uses TLS
    #[arg(long)]
    certificate: Option<PathBuf>,
    /// The key of that certificate
    #[arg(long)]
    key: Option<PathBuf>,
    /// The authority that signs the gateway's certificate
    #[arg(long)]
    ca: Option<PathBuf>,
}

fn load(arguments: &Arguments) -> Result<(Config, String), String> {
    let config = config::load(&arguments.config).map_err(|problems| {
        let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
        problems.join("\n")
    })?;
    let partner = match (&arguments.partner, config.partners.as_slice()) {
        (Some(name), _) => name.clone(),
        (None, [only]) => only.name.clone(),
        (None, _) => return Err("name the partner with --partner".to_owned()),
    };
    Ok((config, partner))
}

/// A point as written on a line: `DOMAIN/NAME`, or `NAME` alone.
fn point(written: &str) -> ObjectName {
    match written.split_once('/') {
        Some((domain, name)) if !domain.is_empty() => ObjectName::domain(domain, name),
        Some((_, name)) => ObjectName::Vmd(name.to_owned()),
        None => ObjectName::Vmd(written.to_owned()),
    }
}

fn number(kind: PointKind, written: &str) -> Option<Number> {
    Some(match kind {
        PointKind::Real => Number::Real(written.parse().ok()?),
        PointKind::Discrete => Number::Discrete(written.parse().ok()?),
        PointKind::State => Number::State(written.parse().ok()?),
    })
}

/// Does what one line says.
async fn follow(simulator: &Simulator, line: &str) -> Result<(), &'static str> {
    let words: Vec<&str> = line.split_whitespace().collect();
    match words.as_slice() {
        [] => Ok(()),
        ["set", at, value] => {
            let at = point(at);
            let kind = simulator.kind(&at).ok_or("there is no such point")?;
            let value = number(kind, value).ok_or("that is no value of the point")?;
            let set = simulator.set(&at, value);
            set.then_some(()).ok_or("that is no value of the point")
        }
        ["quality", at, validity] => {
            let at = point(at);
            let mut data = simulator.data(&at).ok_or("there is no such point")?;
            let validity = match *validity {
                "valid" => Validity::Valid,
                "held" => Validity::Held,
                "suspect" => Validity::Suspect,
                "notvalid" => Validity::NotValid,
                _ => return Err("that is no validity"),
            };
            data.flags = Some(Flags {
                validity,
                ..data.flags.unwrap_or_default()
            });
            simulator.set_data(&at, data);
            Ok(())
        }
        ["cut"] => {
            simulator.cut();
            Ok(())
        }
        ["wait", seconds] => {
            let seconds = seconds
                .parse()
                .map_err(|_| "that is no number of seconds")?;
            sleep(Duration::from_secs(seconds)).await;
            Ok(())
        }
        _ => Err("not understood"),
    }
}

async fn run(arguments: Arguments) -> Result<(), String> {
    let (config, name) = load(&arguments)?;
    let partner = config.partners.iter().find(|p| p.name == name);
    let partner = partner.ok_or_else(|| format!("there is no partner {name}"))?;
    let endpoint = partner.endpoint.clone();
    let (description, association) = Description::from_config(&config, &name)
        .ok_or_else(|| format!("there is no partner {name}"))?;
    let mut simulator = Simulator::new(description, association);
    // The simulator's own files: those in the configuration are the gateway's.
    let files = (&arguments.certificate, &arguments.key, &arguments.ca);
    match (&partner.security, files) {
        (Security::Tls { .. }, (Some(certificate), Some(key), Some(ca))) => {
            let material = Material {
                certificate: certificate.clone(),
                key: key.clone(),
                ca: ca.clone(),
                crl: None,
                partner_name: None,
            };
            let handshake = partner.limits.connect_timeout;
            let tls = Tls::load(material, handshake).map_err(|error| error.to_string())?;
            simulator = simulator.with_tls(tls);
        }
        (Security::Tls { .. }, _) => {
            let reason = "uses TLS: name the simulator's --certificate, --key and --ca";
            return Err(format!("partner {name} {reason}"));
        }
        (Security::Plain, (None, None, None)) => {}
        (Security::Plain, _) => {
            return Err(format!("partner {name} is configured without TLS"));
        }
    }
    let listen = match (&arguments.listen, &arguments.call, &endpoint) {
        (Some(address), ..) => Some(address.clone()),
        (None, None, Endpoint::Connect(address)) => Some(address.clone()),
        _ => None,
    };
    if let Some(address) = listen {
        let local = simulator.listen(&address).await;
        let local = local.map_err(|error| format!("cannot listen at {address}: {error}"))?;
        eprintln!("partner {name} listens at {local}");
    } else {
        let address = match (arguments.call, endpoint) {
            (Some(address), _) => address,
            // Where the gateway listens on every address, it is here too.
            (None, Endpoint::Listen(mut address)) => {
                if address.ip().is_unspecified() {
                    address.set_ip(std::net::Ipv4Addr::LOCALHOST.into());
                }
                address.to_string()
            }
            (None, Endpoint::Connect(address)) => address,
        };
        eprintln!("partner {name} calls {address}");
        simulator.call(address);
    }
    let script = async {
        let mut lines = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            if let Err(reason) = follow(&simulator, &line).await {
                eprintln!("{line:?}: {reason}");
            }
        }
        // The partner stays when the script has ended.
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = script => {}
        _ = ctrl_c() => {}
    }
    Ok(())
}

fn main() -> ExitCode {
    let arguments = Arguments::parse();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(std::io::stderr)
        .init();
    let done = tokio::runtime::Runtime::new()
        .map_err(|error| error.to_string())
        .and_then(|runtime| {
            let done = runtime.block_on(run(arguments));
            // A read of standard input that is still waiting cannot be ended.
            runtime.shutdown_background();
            done
        });
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("error: {reason}");
            ExitCode::FAILURE
        }
    }
}
