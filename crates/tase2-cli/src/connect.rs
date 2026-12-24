//! From the profile to a checked connection.

use std::io::{self, Write};

use gw_core::config::{self, Endpoint, Partner, Security};
use gw_core::feed;
use tase2_client::check::{Checked, check};
use tase2_client::data_sets::Prefix;
use tase2_client::session::{Settings, Transport, associate};
use tase2_client::transport::{Dial, Listen};
use tase2_mms::connection::Connection;
use tase2_mms::variable::ObjectName;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

use crate::{Arguments, Failure, show};

/// Our data sets, apart from the gateway's, so that neither removes the other's.
const PREFIX: &str = "tiegate_cli_";

/// The partner to be checked, as the profile describes it.
pub(crate) struct Target {
    pub settings: Settings,
    pub endpoint: Endpoint,
    pub points: Vec<config::Point>,
    connect_timeout: std::time::Duration,
}

/// Picks the partner by name, or the only one there is.
fn pick<'a>(partners: &'a [Partner], wanted: Option<&str>) -> Result<&'a Partner, Failure> {
    let names = || {
        let names: Vec<_> = partners.iter().map(|p| p.name.as_str()).collect();
        names.join(", ")
    };
    let found = match (wanted, partners) {
        (Some(wanted), _) => partners.iter().find(|p| p.name == wanted),
        (None, [only]) => Some(only),
        (None, _) => None,
    };
    found.ok_or_else(|| {
        let what = match wanted {
            Some(wanted) => format!("the profile has no partner {wanted}"),
            None => "the profile has several partners, choose one with --partner".to_owned(),
        };
        Failure::Profile(format!("{what}; it has: {}", names()))
    })
}

pub(crate) fn target(arguments: &Arguments, out: &mut dyn Write) -> Result<Target, Failure> {
    let config = config::load_profile(&arguments.profile).map_err(|problems| {
        let problems: Vec<_> = problems.iter().map(ToString::to_string).collect();
        Failure::Profile(problems.join("\n"))
    })?;
    let partner = pick(&config.partners, arguments.partner.as_deref())?;
    match partner.security {
        Security::Plain => writeln!(
            out,
            "warning: without TLS, neither encrypted nor authenticated"
        )?,
        Security::Tls { .. } => {
            let reason = "TLS is not built yet; only a partner with insecure_without_tls = true \
                          can be reached";
            return Err(Failure::Profile(reason.to_owned()));
        }
    }
    let mut settings = feed::settings(partner, &config.points);
    if let Some(prefix) = Prefix::new(PREFIX) {
        settings.prefix = prefix;
    }
    settings.remove_data_sets = true;
    let points = config.points.iter();
    let points = points.filter(|point| point.id.partner() == partner.name);
    Ok(Target {
        settings,
        endpoint: partner.endpoint.clone(),
        points: points.cloned().collect(),
        connect_timeout: partner.limits.connect_timeout,
    })
}

/// How the profile says the partner is reached.
pub(crate) enum Reach {
    Dial(Dial),
    Listen(Listen),
}

impl Transport for Reach {
    type Stream = TcpStream;

    async fn open(&mut self) -> io::Result<TcpStream> {
        match self {
            Reach::Dial(dial) => dial.open().await,
            Reach::Listen(listen) => listen.open().await,
        }
    }

    fn called_by_partner(&self) -> bool {
        matches!(self, Reach::Listen(_))
    }
}

impl Target {
    pub async fn reach(&self, out: &mut dyn Write) -> Result<Reach, Failure> {
        Ok(match &self.endpoint {
            Endpoint::Connect(address) => Reach::Dial(Dial {
                address: address.clone(),
                timeout: self.connect_timeout,
            }),
            Endpoint::Listen(address) => {
                let listener = TcpListener::bind(address).await?;
                writeln!(out, "waiting for the partner on {address}")?;
                Reach::Listen(Listen::new(listener))
            }
        })
    }

    /// Connects once and checks version and table ID, as the gateway does.
    pub async fn connect(&self, out: &mut dyn Write) -> Result<(Connection, Checked), Failure> {
        let mut reach = self.reach(out).await?;
        let stream = reach.open().await?;
        let settings = &self.settings;
        let called = reach.called_by_partner();
        let connecting = associate(stream, called, settings);
        let connection = within(settings, connecting).await??;
        let names: Vec<ObjectName> = settings.points.iter().map(|p| p.name.clone()).collect();
        let checking = check(&connection.handle, &settings.expected, &names);
        let checked = within(settings, checking).await??;
        let partner = &settings.partner;
        let (major, minor) = settings.expected.version.numbers();
        let table = show::text(&checked.table_id);
        writeln!(
            out,
            "{partner}: TASE.2 {major}-{minor:02}, bilateral table \"{table}\""
        )?;
        match checked.features {
            Some(features) => writeln!(out, "supported blocks: {features}")?,
            None => writeln!(out, "supported blocks: not told")?,
        }
        for block in checked.missing_blocks() {
            writeln!(out, "warning: block {block} is needed and not listed")?;
        }
        for name in &checked.missing {
            writeln!(out, "warning: the partner lacks {}", show::name(name))?;
        }
        Ok((connection, checked))
    }

    /// Says goodbye; how it goes does not matter.
    pub async fn leave(&self, connection: Connection) {
        let _ = within(&self.settings, connection.handle.conclude()).await;
        connection.task.abort();
    }
}

/// Limits `work` by the setup time of the partner.
pub(crate) async fn within<T>(
    settings: &Settings,
    work: impl Future<Output = T>,
) -> Result<T, Failure> {
    let limit = settings.setup_timeout;
    timeout(limit, work).await.map_err(|_| {
        let seconds = limit.as_secs();
        Failure::Partner(format!("the partner did not answer within {seconds} s"))
    })
}
