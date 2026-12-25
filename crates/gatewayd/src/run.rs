//! `run`: connects the partners to the process image and the image to the
//! outputs, until asked to end. A part that ends before that ends the whole
//! process with an error, so that whatever watches over it starts it anew.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Arc;
use std::time::Duration;

use gw_core::clock::{self, Judge, Own};
use gw_core::config::{Config, Endpoint, Mqtt, OpcUa, Partner, Security};
use gw_core::feed::{self, Feed};
use gw_core::image::ProcessImage;
use gw_core::status::PartnerStatus;
use gw_mqtt::{Buffer, Encoding, Json, Options, Publisher, Routes, Rumqtt};
use tase2_client::session::{self, Event, Session, State};
use tase2_client::tls::Tls;
use tase2_client::transport::{Dial, Listen, Recorded, Ring};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};
use tracing::{Instrument, error, info, info_span, warn};

use crate::captures::{self, Requests};
use crate::metrics::{self, Sources};

/// What ending a session takes beyond its waits for the partner.
const MARGIN: Duration = Duration::from_secs(5);
/// How often the outputs are asked whether they still work.
const LOOK: Duration = Duration::from_secs(1);
/// How long a warning about certificates is not repeated.
const SAY_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// How the stream to a partner is opened.
enum Way {
    Dial(Dial),
    Listen(Listen),
}

/// The certificates of a partner and how their files are watched.
struct Watched {
    tls: Tls,
    every: Duration,
    warn_before: Duration,
}

/// Takes certificate files that were replaced, and warns ahead of what ends.
/// The connection made with the replaced ones is rebuilt by its session.
async fn watch_certificates(partner: String, watched: Watched) {
    let mut look = interval(watched.every);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut said = Said::default();
    loop {
        look.tick().await;
        let complaint = match watched.tls.reload() {
            Ok(true) => {
                info!(%partner, "new certificate files were taken");
                None
            }
            Ok(false) => None,
            Err(error) => Some(format!("the new certificate files are not used: {error}")),
        };
        let warnings = watched.tls.warnings(watched.warn_before);
        for warning in said.news(complaint.into_iter().chain(warnings).collect()) {
            warn!(%partner, "{warning}");
        }
    }
}

/// What was said lately, so that it is not said at every look. What was put
/// right in between is said anew when it comes back.
#[derive(Default)]
struct Said(HashMap<String, Instant>);

impl Said {
    /// Those of `wrong_now` that are to be said.
    fn news(&mut self, wrong_now: Vec<String>) -> Vec<String> {
        self.0
            .retain(|said, at| wrong_now.contains(said) && at.elapsed() < SAY_AGAIN);
        let new = wrong_now.into_iter().filter(|wrong| {
            let entry = self.0.entry(wrong.clone());
            let new = matches!(entry, Entry::Vacant(_));
            entry.or_insert_with(Instant::now);
            new
        });
        new.collect()
    }
}

/// Finds what is wrong with a partner before anything is started.
async fn way(partner: &Partner) -> Result<(Way, Option<Watched>), String> {
    let name = &partner.name;
    let tls = feed::tls(partner).map_err(|error| format!("partner {name}: {error}"))?;
    let watched = match (&tls, &partner.security) {
        (
            Some(tls),
            Security::Tls {
                warn_before,
                reload_every,
                ..
            },
        ) => Some(Watched {
            tls: tls.clone(),
            every: *reload_every,
            warn_before: *warn_before,
        }),
        _ => None,
    };
    let way = match &partner.endpoint {
        Endpoint::Connect(address) => Way::Dial(Dial::new(
            address.clone(),
            partner.limits.connect_timeout,
            tls,
        )),
        Endpoint::Listen(address) => {
            let listener = TcpListener::bind(address)
                .await
                .map_err(|error| format!("partner {name}: cannot listen at {address}: {error}"))?;
            // What it says of callers is said of this partner.
            let _partner = info_span!("partner", partner = %name).entered();
            Way::Listen(Listen::new(listener, tls))
        }
    };
    Ok((way, watched))
}

/// Feeds the image from the session until it ends; told to end, it asks the
/// session to stop and takes in what it still tells.
async fn follow(
    mut session: Session,
    mut feed: Feed,
    mut ending: watch::Receiver<bool>,
    partner: String,
    // How long the session may take to stop.
    patience: Duration,
) {
    let mut release = release_requests();
    let mut deadline = None;
    loop {
        let out_of_time = async {
            match deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            event = session.events.recv() => {
                let Some(event) = event else { break };
                if event == Event::State(State::Locked) {
                    warn!(partner, "locked until a person releases it (SIGHUP)");
                }
                feed.take(event);
            }
            () = release.next() => session.release(),
            _ = ending.changed(), if deadline.is_none() => {
                deadline = Some(Instant::now() + patience);
                session.stop();
            }
            () = out_of_time => {
                warn!(partner, "the session did not stop in time");
                break;
            }
        }
    }
    // Nothing of the partner stands from here on.
    drop(feed);
    let Session { events, task, .. } = session;
    drop(events);
    match timeout(MARGIN, task).await {
        Ok(Ok(Some(left))) => warn!(partner, %left, "not all was taken back from the partner"),
        Ok(Ok(None)) => {}
        Ok(Err(error)) => error!(partner, %error, "the session failed"),
        Err(_) => warn!(partner, "the session did not end in time"),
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

/// The certificate files of the outputs, for the metrics.
fn output_certificates(config: &Config) -> Vec<metrics::Certificate> {
    let certificate = |output, of, file| metrics::Certificate { output, of, file };
    let mut files = Vec::new();
    if let Some(opcua) = &config.opcua {
        // Where the server keeps the one it made or was given.
        let own = opcua.pki.join("own/cert.der");
        files.push(certificate("opcua", "own", own));
    }
    if let Some(mqtt) = &config.mqtt {
        files.push(certificate("mqtt", "own", mqtt.certificate.clone()));
        files.push(certificate("mqtt", "authority", mqtt.ca.clone()));
    }
    files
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
    let without = config.points.iter().filter(|point| !point.mapping.opcua);
    let without = without.map(|point| point.id.clone()).collect();
    let limit = config.state_change_limit;
    server.follow(image.subscribe_without("opcua", None, limit, without));
    info!(address = %server.address(), "OPC UA server listens");
    Ok(server)
}

fn publish(
    settings: &Mqtt,
    state_changes: usize,
    buffer: &Arc<Buffer>,
    image: &Arc<ProcessImage>,
    status: &PartnerStatus,
    routes: &Arc<Routes>,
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
        state_changes,
        routes: Arc::clone(routes),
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
    // Listened for from here on: a signal nobody listens for ends the process.
    let _signals = (release_requests(), Requests::new());
    let mut ways = Vec::new();
    // Ends with this function, as does serving the metrics.
    let mut watching = JoinSet::new();
    let mut certificates = Vec::new();
    for partner in &config.partners {
        let (way, watched) = way(partner).await?;
        ways.push(way);
        certificates.push(watched.as_ref().map(|watched| watched.tls.clone()));
        if let Some(watched) = watched {
            let watch = watch_certificates(partner.name.clone(), watched);
            let span = info_span!("certificates", partner = %partner.name);
            watching.spawn(watch.instrument(span));
        }
    }
    let clock = config.clock.clone().map(|settings| {
        let (told, own) = watch::channel(Own::default());
        watching.spawn(clock::watch_own(settings, told));
        own
    });
    if clock.is_none() {
        warn!("the gateway's own clock is not checked: there is no [clock] in the configuration");
    }
    // Before anything is started: what cannot be set up ends the start.
    if let Some(capture) = &config.capture {
        captures::prepare(capture)?;
    }
    let metrics = match config.metrics {
        Some(address) => {
            let listener = TcpListener::bind(address)
                .await
                .map_err(|error| format!("metrics: cannot listen at {address}: {error}"))?;
            let address = listener.local_addr().unwrap_or(address);
            info!(%address, "metrics are served");
            Some(listener)
        }
        None => None,
    };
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
    let routes = Arc::new(Routes::new(&config.points));
    for status in &statuses {
        if let Some(server) = &mut server {
            server.diagnostics(status);
        }
        if let (Some(mqtt), Some(buffer)) = (&config.mqtt, &buffer) {
            let limit = config.state_change_limit;
            let _partner = info_span!("mqtt", partner = status.partner()).entered();
            publishers.push(publish(mqtt, limit, buffer, &image, status, &routes)?);
        }
    }
    if let Some(listener) = metrics {
        let partners = statuses.iter().zip(certificates).enumerate();
        let sources = Sources {
            partners: partners
                .map(|(place, (status, tls))| metrics::Partner {
                    status: status.clone(),
                    tls,
                    refused: publishers.get(place).map(Publisher::refusals),
                })
                .collect(),
            image: Arc::clone(&image),
            buffer: buffer.clone(),
            outputs: [
                server.is_some().then_some("opcua"),
                buffer.is_some().then_some("mqtt"),
            ]
            .into_iter()
            .flatten()
            .collect(),
            certificates: output_certificates(&config),
            clock,
        };
        watching.spawn(metrics::serve(listener, sources));
    }

    let capture = config.capture.clone().map(Arc::new);
    match &capture {
        Some(capture) => {
            let directory = capture.directory.display();
            info!(%directory, "captures are written there, on a fault and on SIGUSR1");
            watching.spawn(captures::expiry(Arc::clone(capture)));
        }
        None => {
            watching.spawn(captures::refuse(Requests::new()));
        }
    }
    let (end, ending) = watch::channel(false);
    let mut partners = JoinSet::new();
    for ((partner, status), way) in config.partners.iter().zip(statuses).zip(ways) {
        let settings = feed::settings(partner, &config.points);
        let ring = capture.as_ref().map(|capture| Ring::new(capture.buffer));
        if let (Some(capture), Some(ring)) = (&capture, &ring) {
            let ring = ring.clone();
            let writing = captures::watch(Arc::clone(capture), &status, ring, Requests::new());
            watching.spawn(writing.instrument(info_span!("capture", partner = %partner.name)));
        }
        let session = match way {
            Way::Dial(dial) => session::start(Recorded::new(dial, ring), settings),
            Way::Listen(listen) => session::start(Recorded::new(listen, ring), settings),
        };
        let judge = Judge::new(partner.limits.time_tolerance, partner.reports.buffer_time);
        let feed = Feed::new(&config.points, Arc::clone(&image), status).judging(judge);
        let name = partner.name.clone();
        // It stops the reports, removes the data sets and says goodbye.
        let patience = partner.limits.setup_timeout * 3 + MARGIN;
        let ending = ending.clone();
        let span = info_span!("partner", partner = %name);
        let following = async move {
            follow(session, feed, ending, name.clone(), patience).await;
            name
        };
        partners.spawn(following.instrument(span));
    }
    info!(
        partners = partners.len(),
        points = config.points.len(),
        "running"
    );

    let asked = asked_to_end();
    tokio::pin!(asked);
    let mut look = interval(LOOK);
    look.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let failed = loop {
        tokio::select! {
            () = &mut asked => break None,
            Some(ended) = partners.join_next() => break Some(match ended {
                Ok(name) => format!("partner {name}: its session has ended"),
                Err(error) => format!("a partner has failed: {error}"),
            }),
            _ = look.tick() => {
                if server.as_ref().is_some_and(|server| !server.is_running()) {
                    break Some("the OPC UA server has failed".to_owned());
                }
                if !publishers.iter().all(Publisher::is_running) {
                    break Some("an MQTT publisher has failed".to_owned());
                }
            }
        }
    };
    info!("ending");
    // Figures of outputs that are going would be taken for true.
    watching.shutdown().await;
    // Asked a second time, it does not wait for anybody.
    tokio::spawn(async {
        asked_to_end().await;
        warn!("asked again: ending at once");
        std::process::exit(1);
    });

    // The partners first, so that what they reported until then reaches the
    // outputs. What the broker has not taken by the end stays in the buffer.
    let _ = end.send(true);
    while let Some(ended) = partners.join_next().await {
        if let Err(error) = ended {
            error!(%error, "a partner has failed");
        }
    }
    let mut leaving = JoinSet::new();
    for publisher in publishers {
        leaving.spawn(publisher.stop());
    }
    leaving.join_all().await;
    if let Some(server) = server {
        server.stop().await;
    }
    failed.map_or(Ok(()), Err)
}

#[cfg(test)]
mod tests {
    use super::Said;

    #[test]
    fn what_stays_wrong_is_said_once_and_what_comes_back_again() {
        let mut said = Said::default();
        let wrong = |all: &[&str]| all.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(said.news(wrong(&["key", "list"])), ["key", "list"]);
        assert_eq!(said.news(wrong(&["key", "list"])), [""; 0]);
        assert_eq!(said.news(wrong(&["list"])), [""; 0]);
        assert_eq!(said.news(wrong(&["key", "list"])), ["key"]);
    }
}
