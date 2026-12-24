//! From the profile to a checked connection.

use std::io::{self, Write};

use gw_core::config::{self, Endpoint, Partner, Security};
use gw_core::feed;
use tase2_client::check::check;
use tase2_client::data_sets::Prefix;
use tase2_client::session::{Settings, Transport, associate};
use tase2_client::tls::{Stream, Tls};
use tase2_client::transport::{Dial, Listen};
use tase2_mms::connection::Connection;
use tokio::net::TcpListener;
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
    /// `None` where the profile switches TLS off.
    tls: Option<Tls>,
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
    if partner.security == Security::Plain {
        writeln!(
            out,
            "warning: without TLS, neither encrypted nor authenticated"
        )?;
    }
    let tls = feed::tls(partner).map_err(|error| Failure::Profile(error.to_string()))?;
    if let (Some(tls), Security::Tls { warn_before, .. }) = (&tls, &partner.security) {
        for warning in tls.warnings(*warn_before) {
            writeln!(out, "warning: {warning}")?;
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
        tls,
    })
}

/// How the profile says the partner is reached.
pub(crate) enum Reach {
    Dial(Dial),
    Listen(Listen),
}

impl Transport for Reach {
    type Stream = Stream;

    async fn open(&mut self) -> io::Result<Stream> {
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
            Endpoint::Connect(address) => Reach::Dial(Dial::new(
                address.clone(),
                self.connect_timeout,
                self.tls.clone(),
            )),
            Endpoint::Listen(address) => {
                let listener = TcpListener::bind(address).await;
                let listener = listener.map_err(Failure::Network)?;
                writeln!(out, "waiting for the partner on {address}")?;
                Reach::Listen(Listen::new(listener, self.tls.clone()))
            }
        })
    }

    /// Connects once and checks version and table ID, as the gateway does.
    /// Whether the partner has the points of the list is not asked here: a
    /// partner that lists no names can still be read.
    pub async fn connect(&self, out: &mut dyn Write) -> Result<Connection, Failure> {
        let mut reach = self.reach(out).await?;
        let stream = reach.open().await.map_err(Failure::Network)?;
        let settings = &self.settings;
        let called = reach.called_by_partner();
        let connecting = associate(stream, called, settings);
        let connection = within(settings, connecting).await??;
        let checking = check(&connection.handle, &settings.expected, &[]);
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
        Ok(connection)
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
