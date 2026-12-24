//! `run`: connects the partners to the process image and the image to the
//! outputs, until asked to end.

use std::sync::Arc;
use std::time::Duration;

use gw_core::config::{Config, Endpoint, Mqtt, OpcUa, Partner, Security};
use gw_core::feed::{self, Feed};
use gw_core::image::ProcessImage;
use gw_core::status::PartnerStatus;
use gw_mqtt::{Buffer, Encoding, Json, Options, Publisher, Rumqtt};
use tase2_client::session::{self, Session};
use tase2_client::transport::{Dial, Listen};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{error, info, warn};

/// How long a partner may take to be told that we are going.
const LEAVING: Duration = Duration::from_secs(20);

/// One partner as it runs.
struct Connected {
    status: PartnerStatus,
    task: JoinHandle<()>,
}

/// Opens the transport the configuration asks for and starts the session.
async fn start(partner: &Partner, config: &Config) -> Result<Session, String> {
    let name = &partner.name;
    if partner.security != Security::Plain {
        return Err(format!(
            "partner {name}: TASE.2 over TLS is not built yet (T-59)"
        ));
    }
    let settings = feed::settings(partner, &config.points);
    Ok(match &partner.endpoint {
        Endpoint::Connect(address) => {
            let dial = Dial {
                address: address.clone(),
                timeout: partner.limits.connect_timeout,
            };
            session::start(dial, settings)
        }
        Endpoint::Listen(address) => {
            let listener = TcpListener::bind(address)
                .await
                .map_err(|error| format!("partner {name}: cannot listen at {address}: {error}"))?;
            session::start(Listen::new(listener), settings)
        }
    })
}

/// Feeds the image from the session until told to end, and then ends the
/// session properly.
async fn follow(mut session: Session, mut feed: Feed, mut ending: watch::Receiver<bool>) {
    let mut release = release_requests();
    loop {
        tokio::select! {
            event = session.events.recv() => match event {
                Some(event) => feed.take(event),
                None => break,
            },
            () = release.next() => session.release(),
            _ = ending.changed() => break,
        }
    }
    // Without a reader the session stops the reports and concludes.
    let Session { events, task, .. } = session;
    drop(events);
    match timeout(LEAVING, task).await {
        Ok(Ok(Some(left))) => warn!(%left, "not all was taken back from the partner"),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => error!(%error, "the session failed"),
        Err(_) => warn!("the partner was not told in time that we are going"),
    }
}

/// A person releases a locked connection with SIGHUP.
struct Release {
    #[cfg(unix)]
    signal: Option<tokio::signal::unix::Signal>,
}

fn release_requests() -> Release {
    Release {
        #[cfg(unix)]
        signal: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok(),
    }
}

impl Release {
    async fn next(&mut self) {
        #[cfg(unix)]
        if let Some(signal) = &mut self.signal
            && signal.recv().await.is_some()
        {
            info!("asked to release locked connections");
            return;
        }
        std::future::pending().await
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

async fn serve_opcua(
    settings: &OpcUa,
    config: &Config,
    image: &Arc<ProcessImage>,
) -> Result<gw_opcua::Server, String> {
    let settings = gw_opcua::Settings {
        listen: settings.listen,
        host: settings.host.clone(),
        pki: settings.pki.clone(),
        users: settings.users.clone(),
    };
    let server = gw_opcua::Server::start(settings, &config.points).await;
    let mut server = server.map_err(|error| format!("OPC UA: {error}"))?;
    server.follow(image.subscribe("opcua", config.state_change_limit));
    info!(address = %server.address(), "OPC UA server listens");
    Ok(server)
}

fn publish(
    settings: &Mqtt,
    buffer: &Arc<Buffer>,
    image: &Arc<ProcessImage>,
    status: &PartnerStatus,
) -> Result<Publisher, String> {
    let link = gw_mqtt::Settings {
        host: settings.host.clone(),
        port: settings.port,
        client_id: settings.client_id.clone(),
        ca: settings.ca.clone(),
        certificate: settings.certificate.clone(),
        key: settings.key.clone(),
    };
    let partner = status.partner();
    let link = Rumqtt::connect(&link, partner, Json.offline(partner))
        .map_err(|error| format!("MQTT: {error}"))?;
    let options = Options {
        replay_per_second: settings.replay_per_second,
        replay_unanswered: settings.replay_unanswered,
    };
    let encoding = Arc::new(Json);
    let buffer = Arc::clone(buffer);
    Ok(Publisher::start(
        image, status, link, encoding, buffer, options,
    ))
}

pub(crate) async fn run(config: Config) -> Result<(), String> {
    if config.opcua.is_none() && config.mqtt.is_none() {
        warn!("neither [opcua] nor [mqtt] is configured: values are only received");
    }
    let ids = config.points.iter().map(|point| point.id.clone());
    let image = ProcessImage::new(ids);
    let buffer = match &config.mqtt {
        Some(mqtt) => {
            let buffer = Buffer::open(&mqtt.buffer, mqtt.buffer_limit);
            Some(Arc::new(buffer.map_err(|error| error.to_string())?))
        }
        None => None,
    };
    let mut server = match &config.opcua {
        Some(opcua) => Some(serve_opcua(opcua, &config, &image).await?),
        None => None,
    };

    // The outputs follow before the partners bring anything.
    let statuses: Vec<PartnerStatus> = config
        .partners
        .iter()
        .map(|partner| PartnerStatus::new(&partner.name))
        .collect();
    let mut publishers = Vec::new();
    for status in &statuses {
        if let Some(server) = &mut server {
            server.diagnostics(status);
        }
        if let (Some(mqtt), Some(buffer)) = (&config.mqtt, &buffer) {
            publishers.push(publish(mqtt, buffer, &image, status)?);
        }
    }

    let (end, ending) = watch::channel(false);
    let mut partners = Vec::new();
    for (partner, status) in config.partners.iter().zip(statuses) {
        let session = start(partner, &config).await?;
        let feed = Feed::new(&config.points, Arc::clone(&image), status.clone());
        let task = tokio::spawn(follow(session, feed, ending.clone()));
        partners.push(Connected { status, task });
    }
    info!(
        partners = partners.len(),
        points = config.points.len(),
        "running"
    );

    asked_to_end().await;
    info!("ending");
    let _ = end.send(true);
    for partner in partners {
        if let Err(error) = partner.task.await {
            error!(partner = partner.status.partner(), %error, "failed");
        }
    }
    // The outputs see that the partners are gone, then they end.
    for publisher in publishers {
        publisher.stop().await;
    }
    if let Some(server) = server {
        server.stop().await;
    }
    Ok(())
}
