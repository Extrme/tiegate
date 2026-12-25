//! The parts of the running gateway, and how another configuration changes
//! them: only what differs is taken down and set up. Starting is changing from
//! a configuration with nothing in it.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use gw_core::clock::{self, Judge, Own};
use gw_core::config::{Change, Config, Endpoint, Mqtt, OpcUa, Partner, Plan, Point, Security};
use gw_core::feed::{self, Feed};
use gw_core::image::ProcessImage;
use gw_core::point::PointId;
use gw_core::status::PartnerStatus;
use gw_mqtt::{Buffer, Encoding, Json, Options, Publisher, Routes, Rumqtt};
use tase2_client::check::Refusal;
use tase2_client::session::{self, Event, Session, Settings, State, Transport};
use tase2_client::tls::Tls;
use tase2_client::transport::{Dial, Listen, Recorded, Ring};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout};
use tracing::{Instrument, error, info, info_span, warn};

use crate::captures::{self, Requests};
use crate::check;
use crate::metrics::{self, Reloads, Sources};
use crate::names::Names;

/// What ending a session takes beyond its waits for the partner.
const MARGIN: Duration = Duration::from_secs(5);
/// How long a warning about certificates is not repeated.
const SAY_AGAIN: Duration = Duration::from_secs(24 * 60 * 60);

/// A task that ends with its handle.
struct Task(JoinHandle<()>);

impl Task {
    fn spawn(task: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(tokio::spawn(task))
    }

    /// Once this returns, what the task held is free.
    async fn end(mut self) {
        self.0.abort();
        let _ = (&mut self.0).await;
    }
}

impl Drop for Task {
    fn drop(&mut self) {
        self.0.abort();
    }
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
pub(crate) struct Said(HashMap<String, Instant>);

impl Said {
    /// Those of `wrong_now` that are to be said.
    pub(crate) fn news(&mut self, wrong_now: Vec<String>) -> Vec<String> {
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

/// A session and what feeds the image from it.
struct Following {
    end: watch::Sender<bool>,
    /// Returns why the connection was locked, if it was at the end.
    task: JoinHandle<Option<Refusal>>,
}

impl Following {
    async fn end(self) -> Option<Refusal> {
        let _ = self.end.send(true);
        match self.task.await {
            Ok(locked) => locked,
            Err(error) => {
                error!(%error, "a partner has failed");
                None
            }
        }
    }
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
    names: Arc<Names>,
) -> Option<Refusal> {
    let mut release = release_requests();
    let mut deadline = None;
    let (mut refusal, mut locked) = (None, false);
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
                match &event {
                    Event::State(State::Locked) => {
                        locked = true;
                        warn!(partner, "locked until a person releases it (SIGHUP)");
                    }
                    Event::State(State::Connecting) => locked = false,
                    Event::Alarm(why) => refusal = Some(why.clone()),
                    Event::Checked(checked) => names.note(&partner, checked),
                    _ => {}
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
    refusal.filter(|_| locked)
}

/// A person releases a locked connection with SIGHUP.
pub(crate) struct Release {
    #[cfg(unix)]
    signal: Option<tokio::signal::unix::Signal>,
}

pub(crate) fn release_requests() -> Release {
    Release {
        #[cfg(unix)]
        signal: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok(),
    }
}

impl Release {
    pub(crate) async fn next(&mut self) {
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

/// What the start of a session to a partner takes.
struct Opening {
    watched: Option<Watched>,
    tls: Option<Tls>,
    /// Where the partner is waited for, once it is bound.
    listener: Option<TcpListener>,
}

/// The certificates of a partner; nothing is connected or bound.
fn opening(partner: &Partner) -> Result<Opening, String> {
    let name = &partner.name;
    let tls = feed::tls(partner).map_err(|error| format!("partner {name}: {error}"))?;
    Ok(opening_with(partner, tls))
}

/// As [`opening`], with certificates that are loaded already.
fn opening_with(partner: &Partner, tls: Option<Tls>) -> Opening {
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
    Opening {
        watched,
        tls,
        listener: None,
    }
}

async fn bind(of: &str, address: SocketAddr) -> Result<TcpListener, String> {
    TcpListener::bind(address)
        .await
        .map_err(|error| format!("{of}: cannot listen at {address}: {error}"))
}

fn start<T: Transport>(transport: T, settings: Settings, locked: Option<Refusal>) -> Session {
    match locked {
        Some(refusal) => session::start_locked(transport, settings, refusal),
        None => session::start(transport, settings),
    }
}

/// One partner: what it shows and what runs for it.
struct Connection {
    status: PartnerStatus,
    tls: Option<Tls>,
    /// `None` only while it is set up anew.
    following: Option<Following>,
    certificates: Option<Task>,
    capture: Option<Task>,
    publisher: Option<Publisher>,
}

/// What was made for another configuration before anything that runs is
/// touched.
#[derive(Default)]
struct Ready {
    openings: BTreeMap<String, Opening>,
    metrics: Option<TcpListener>,
    buffer: Option<Arc<Buffer>>,
    server: Option<gw_opcua::Server>,
}

/// The connections that were ended: why each that was locked is.
struct Ended(Vec<(Partner, Option<Refusal>)>);

impl Ended {
    /// Why the partner `name`, one of those ended, was locked, if it was.
    fn lock_of(&self, name: &str) -> Option<Refusal> {
        let own = self.0.iter().find(|(was, _)| was.name == name);
        own.and_then(|(_, locked)| locked.clone())
    }
}

/// The partners of `new` that start locked. A reload releases nothing: a
/// partner that was locked stays so, also one that had been taken out in
/// between, and one that now has another name at the same address. `gone`
/// holds the locked partners that are not configured.
fn locks(
    gone: &mut Vec<(Partner, Refusal)>,
    ended: &Ended,
    new: &Config,
    set_up: &HashSet<String>,
) -> BTreeMap<String, Refusal> {
    let configured = |name: &str| new.partners.iter().any(|partner| partner.name == name);
    for (was, locked) in &ended.0 {
        if let Some(refusal) = locked
            && !configured(&was.name)
        {
            gone.retain(|(other, _)| other.name != was.name);
            gone.push((was.clone(), refusal.clone()));
        }
    }
    let mut locks = BTreeMap::new();
    for partner in &new.partners {
        if !set_up.contains(&partner.name) {
            continue;
        }
        // One that goes on under its name is as it was, whatever another one
        // at its address is.
        let locked = if ended.0.iter().any(|(was, _)| was.name == partner.name) {
            ended.lock_of(&partner.name)
        } else {
            let own = gone.iter().position(|(was, _)| was.name == partner.name);
            let renamed = || {
                gone.iter()
                    .position(|(was, _)| was.endpoint == partner.endpoint && !configured(&was.name))
            };
            own.or_else(renamed).map(|place| gone.remove(place).1)
        };
        if let Some(refusal) = locked {
            locks.insert(partner.name.clone(), refusal);
        }
    }
    locks
}

/// What taking another configuration has done.
pub(crate) struct Applied {
    pub(crate) plan: Plan,
    /// The partners that were set up anew and stay locked.
    pub(crate) locked: Vec<String>,
}

/// Why another configuration was not taken.
pub(crate) enum Failure {
    /// The gateway runs on as before.
    Kept(String),
    /// What runs is neither the old nor the new: the process has to end.
    Broken(String),
}

/// A configuration with nothing in it, which starting changes from.
fn nothing() -> Config {
    Config {
        partners: Vec::new(),
        points: Vec::new(),
        state_change_limit: 0,
        opcua: None,
        mqtt: None,
        metrics: None,
        capture: None,
        clock: None,
        remarks: Vec::new(),
    }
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

async fn serve_opcua(settings: &OpcUa, points: &[Point]) -> Result<gw_opcua::Server, String> {
    let settings = gw_opcua::Settings {
        listen: settings.listen,
        host: settings.host.clone(),
        pki: settings.pki.clone(),
        users: settings.users.clone(),
    };
    let server = gw_opcua::Server::start(settings, points).await;
    let server = server.map_err(|error| format!("OPC UA: {error}"))?;
    info!(address = %server.address(), "OPC UA server listens");
    Ok(server)
}

/// Has the server follow the image, but for the points that are not in it.
fn follow_image(
    server: &mut gw_opcua::Server,
    image: &Arc<ProcessImage>,
    points: &[Point],
    limit: usize,
) {
    let without = points.iter().filter(|point| !point.mapping.opcua);
    let without = without.map(|point| point.id.clone()).collect();
    server.follow(image.subscribe_without("opcua", None, limit, without));
}

fn link(settings: &Mqtt, partner: &str) -> Result<Rumqtt, String> {
    let link = check::link_settings(settings);
    Rumqtt::connect(&link, partner, Json.offline(partner)).map_err(|error| format!("MQTT: {error}"))
}

fn options(settings: &Mqtt, state_changes: usize, routes: &Arc<Routes>) -> Options {
    Options {
        replay_per_second: settings.replay_per_second,
        replay_unanswered: settings.replay_unanswered,
        state_changes,
        routes: Arc::clone(routes),
    }
}

fn publish(
    settings: &Mqtt,
    state_changes: usize,
    buffer: &Arc<Buffer>,
    image: &Arc<ProcessImage>,
    status: &PartnerStatus,
    routes: &Arc<Routes>,
) -> Result<Publisher, String> {
    let link = link(settings, status.partner())?;
    let options = options(settings, state_changes, routes);
    let encoding = Arc::new(Json);
    let buffer = Arc::clone(buffer);
    Ok(Publisher::start(
        image, status, link, encoding, buffer, options,
    ))
}

/// Ends them all at once: each may wait for its broker.
async fn stop_publishers(publishers: impl IntoIterator<Item = Publisher>) {
    let mut leaving = JoinSet::new();
    for publisher in publishers {
        leaving.spawn(publisher.stop());
    }
    leaving.join_all().await;
}

/// Clears what the broker retains of partners that are no longer configured.
struct Retiring {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Retiring {
    async fn end(self) {
        let _ = self.stop.send(true);
        if let Err(error) = self.task.await {
            error!(%error, "clearing what the broker retains has failed");
        }
    }
}

/// The running gateway.
pub(crate) struct Gateway {
    /// What runs.
    config: Config,
    image: Arc<ProcessImage>,
    partners: BTreeMap<String, Connection>,
    buffer: Option<Arc<Buffer>>,
    server: Option<gw_opcua::Server>,
    retiring: BTreeMap<String, Retiring>,
    clock: Option<(Task, watch::Receiver<Own>)>,
    metrics: Option<Task>,
    sources: watch::Sender<Arc<Sources>>,
    /// Removes old captures, or takes the requests for captures there are not.
    captures: Option<Task>,
    reloads: Arc<Reloads>,
    /// Which points are published, and where; who clears old topics follows.
    routes: watch::Sender<Arc<Routes>>,
    /// Locked partners that are not configured any more.
    locked_gone: Vec<(Partner, Refusal)>,
    /// Set once the process is asked to end.
    stopping: watch::Receiver<bool>,
    /// What the partners list.
    names: Arc<Names>,
}

impl Gateway {
    /// Sets up everything of `config`; what cannot be set up ends the start.
    pub(crate) async fn start(
        config: Config,
        reloads: Arc<Reloads>,
        stopping: watch::Receiver<bool>,
    ) -> Result<Self, String> {
        let image = ProcessImage::new([]);
        let sources = watch::Sender::new(Arc::new(Sources {
            partners: Vec::new(),
            image: Arc::clone(&image),
            buffer: None,
            outputs: Vec::new(),
            certificates: Vec::new(),
            clock: None,
            reloads: Arc::clone(&reloads),
        }));
        let mut gateway = Self {
            config: nothing(),
            image,
            partners: BTreeMap::new(),
            buffer: None,
            server: None,
            retiring: BTreeMap::new(),
            clock: None,
            metrics: None,
            sources,
            captures: None,
            reloads,
            routes: watch::Sender::default(),
            locked_gone: Vec::new(),
            stopping,
            names: Arc::default(),
        };
        match gateway.apply(config).await {
            Ok(_) => {
                info!(
                    partners = gateway.partners.len(),
                    points = gateway.config.points.len(),
                    "running"
                );
                Ok(gateway)
            }
            Err(Failure::Kept(reason) | Failure::Broken(reason)) => Err(reason),
        }
    }

    /// The configuration that runs.
    pub(crate) fn config(&self) -> &Config {
        &self.config
    }

    pub(crate) fn names(&self) -> &Names {
        &self.names
    }

    /// A person has released the locked connections, also those of partners
    /// that are not configured just now.
    pub(crate) fn released(&mut self) {
        self.locked_gone.clear();
    }

    /// What has ended that must not, if anything has.
    pub(crate) fn failed(&self) -> Option<String> {
        for (name, connection) in &self.partners {
            let following = connection.following.as_ref();
            if following.is_some_and(|following| following.task.is_finished()) {
                return Some(format!("partner {name}: its session has ended"));
            }
            let publisher = connection.publisher.as_ref();
            if publisher.is_some_and(|publisher| !publisher.is_running()) {
                return Some("an MQTT publisher has failed".to_owned());
            }
        }
        let server = self.server.as_ref();
        server
            .is_some_and(|server| !server.is_running())
            .then(|| "the OPC UA server has failed".to_owned())
    }

    /// Changes what runs into what `new` says, and returns what that took.
    pub(crate) async fn apply(&mut self, new: Config) -> Result<Applied, Failure> {
        let plan = Plan::between(&self.config, &new);
        if plan.is_empty() {
            self.config = new;
            let locked = Vec::new();
            return Ok(Applied { plan, locked });
        }
        if *self.stopping.borrow() && !self.partners.is_empty() {
            return Err(Failure::Kept("the gateway is ending".to_owned()));
        }
        let mut ready = self.prepare(&plan, &new).await.map_err(Failure::Kept)?;
        let ended = self.disconnect(&plan).await;
        if let Err(reason) = self.take_ports(&plan, &new, &mut ready).await {
            drop(ready);
            return Err(match self.go_back(ended).await {
                Ok(missing) => {
                    let all: Vec<_> = std::iter::once(reason).chain(missing).collect();
                    Failure::Kept(all.join("; "))
                }
                Err(back) => Failure::Broken(format!("{reason}; going back: {back}")),
            });
        }
        let set_up = set_up_anew(&plan);
        let locks = locks(&mut self.locked_gone, &ended, &new, &set_up);
        let locked = locks.keys().cloned().collect();
        self.commit(&plan, new, ready, locks)
            .await
            .map_err(Failure::Broken)?;
        Ok(Applied { plan, locked })
    }

    /// Whether a partner, the OPC UA server or the metrics listen at `port`
    /// now.
    fn holds(&self, port: u16) -> bool {
        let partners = self.config.partners.iter();
        let listens = partners.filter_map(|partner| match partner.endpoint {
            Endpoint::Listen(address) => Some(address.port()),
            Endpoint::Connect(_) => None,
        });
        let opcua = self.config.opcua.iter().map(|opcua| opcua.listen.port());
        let metrics = self.config.metrics.iter().map(SocketAddr::port);
        listens.chain(opcua).chain(metrics).any(|held| held == port)
    }

    /// What can be made while everything runs on. A port that is held now is
    /// left for [`Gateway::take_ports`].
    async fn prepare(&self, plan: &Plan, new: &Config) -> Result<Ready, String> {
        let mut ready = Ready::default();
        let set_up = set_up_anew(plan);
        for partner in &new.partners {
            if !set_up.contains(&partner.name) {
                continue;
            }
            let mut opening = opening(partner)?;
            if let Endpoint::Listen(address) = partner.endpoint
                && !self.holds(address.port())
            {
                let of = format!("partner {}", partner.name);
                opening.listener = Some(bind(&of, address).await?);
            }
            ready.openings.insert(partner.name.clone(), opening);
        }
        if let Some(capture) = &new.capture
            && plan.capture != Change::Kept
        {
            captures::prepare(capture)?;
        }
        if let Some(address) = new.metrics
            && plan.metrics != Change::Kept
            && !self.holds(address.port())
        {
            ready.metrics = Some(bind("metrics", address).await?);
        }
        if let Some(mqtt) = &new.mqtt {
            // They are read again when connecting starts.
            Rumqtt::check(&check::link_settings(mqtt)).map_err(|error| format!("MQTT: {error}"))?;
            if self.buffer.is_none() || plan.buffer_moved {
                let buffer = Buffer::open(&mqtt.buffer, mqtt.buffer_limit);
                ready.buffer = Some(Arc::new(buffer.map_err(|error| error.to_string())?));
            }
        }
        if let Some(opcua) = &new.opcua
            && plan.opcua != Change::Kept
            && !self.holds(opcua.listen.port())
        {
            ready.server = Some(serve_opcua(opcua, &new.points).await?);
        }
        Ok(ready)
    }

    /// Ends the sessions of the partners that go or are set up anew.
    async fn disconnect(&mut self, plan: &Plan) -> Ended {
        let mut ending = JoinSet::new();
        for partner in &self.config.partners {
            let name = &partner.name;
            if !plan.partners_removed.contains(name) && !plan.partners_rebuilt.contains(name) {
                continue;
            }
            let Some(connection) = self.partners.get_mut(name) else {
                continue;
            };
            connection.certificates = None;
            connection.capture = None;
            if let Some(following) = connection.following.take() {
                let partner = partner.clone();
                ending.spawn(async move { (partner, following.end().await) });
            }
        }
        let others: Vec<_> = self
            .partners
            .values()
            .filter_map(|connection| Some(connection.following.as_ref()?.end.clone()))
            .collect();
        let mut stopping = self.stopping.clone();
        let ended = ending.join_all();
        tokio::pin!(ended);
        let asked = async move {
            // Nobody to tell is no reason to end.
            if stopping.wait_for(|&stop| stop).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let ended = tokio::select! {
            ended = &mut ended => ended,
            () = asked => {
                // Ending takes as long as the slowest, not twice that.
                for end in others {
                    let _ = end.send(true);
                }
                ended.await
            }
        };
        Ended(ended)
    }

    /// Takes what is to listen at a port that was held until now.
    async fn take_ports(
        &mut self,
        plan: &Plan,
        new: &Config,
        ready: &mut Ready,
    ) -> Result<(), String> {
        if plan.opcua != Change::Kept
            && let Some(server) = self.server.take()
        {
            server.stop().await;
        }
        if plan.metrics != Change::Kept
            && let Some(metrics) = self.metrics.take()
        {
            metrics.end().await;
        }
        for partner in &new.partners {
            if let Some(opening) = ready.openings.get_mut(&partner.name)
                && let Endpoint::Listen(address) = partner.endpoint
                && opening.listener.is_none()
            {
                let of = format!("partner {}", partner.name);
                opening.listener = Some(bind(&of, address).await?);
            }
        }
        if let Some(address) = new.metrics
            && plan.metrics != Change::Kept
            && ready.metrics.is_none()
        {
            ready.metrics = Some(bind("metrics", address).await?);
        }
        if let Some(opcua) = &new.opcua
            && plan.opcua != Change::Kept
            && ready.server.is_none()
        {
            ready.server = Some(serve_opcua(opcua, &new.points).await?);
        }
        Ok(())
    }

    /// Sets up again what [`Gateway::disconnect`] and
    /// [`Gateway::take_ports`] have taken down. What an output of the old
    /// configuration can no longer be set up with, a file that is gone say, is
    /// returned: the partners run without it until another reload.
    async fn go_back(&mut self, ended: Ended) -> Result<Vec<String>, String> {
        let config = self.config.clone();
        let mut missing = Vec::new();
        if let Some(opcua) = &config.opcua
            && self.server.is_none()
        {
            match serve_opcua(opcua, &config.points).await {
                Ok(mut server) => {
                    let limit = config.state_change_limit;
                    follow_image(&mut server, &self.image, &config.points, limit);
                    for connection in self.partners.values() {
                        server.diagnostics(&connection.status);
                    }
                    self.server = Some(server);
                }
                Err(error) => {
                    // The next reload starts it.
                    self.config.opcua = None;
                    missing.push(format!("it could not be started again: {error}"));
                }
            }
        }
        for (partner, _) in &ended.0 {
            if *self.stopping.borrow() {
                break;
            }
            let name = &partner.name;
            // The certificates as they are loaded: the files may have changed.
            let connection = self.partners.get(name);
            let tls = connection.and_then(|connection| connection.tls.clone());
            let mut opening = opening_with(partner, tls);
            if let Endpoint::Listen(address) = partner.endpoint {
                let of = format!("partner {name}");
                opening.listener = Some(bind(&of, address).await?);
            }
            self.connect(&config, partner, opening, ended.lock_of(name))?;
        }
        if let Some(address) = config.metrics
            && self.metrics.is_none()
        {
            match bind("metrics", address).await {
                Ok(listener) => self.serve_metrics(listener),
                Err(error) => {
                    self.config.metrics = None;
                    missing.push(format!("they could not be served again: {error}"));
                }
            }
        }
        self.tell_metrics();
        Ok(missing)
    }

    /// Takes over `new`, for which everything that could fail is done.
    async fn commit(
        &mut self,
        plan: &Plan,
        new: Config,
        mut ready: Ready,
        mut locks: BTreeMap<String, Refusal>,
    ) -> Result<(), String> {
        let limit = new.state_change_limit;
        let routes = Arc::new(Routes::new(&new.points));
        let before = Routes::new(&self.config.points);

        // The partners that are gone, once their last news are stored.
        let mut gone = Vec::new();
        for name in &plan.partners_removed {
            if let Some(connection) = self.partners.remove(name) {
                gone.extend(connection.publisher);
            }
        }
        stop_publishers(gone).await;
        self.routes.send_replace(Arc::clone(&routes));
        // What waits for the broker of a partner that is gone is not sent any
        // more, and would be taken for news of one of the same name later.
        if new.mqtt.is_some()
            && !plan.buffer_moved
            && let Some(buffer) = &self.buffer
        {
            for name in &plan.partners_removed {
                match buffer.drop_partner(name) {
                    Ok(0) => {}
                    Ok(records) => warn!(
                        partner = %name,
                        records,
                        "the partner is gone: what waited for the broker is dropped"
                    ),
                    Err(error) => warn!(partner = %name, %error, "the buffer cannot be emptied"),
                }
            }
        }
        if new.mqtt.is_none() || plan.buffer_moved || plan.mqtt == Change::Rebuilt {
            // They are cleared by the settings in use.
            for (_, retiring) in std::mem::take(&mut self.retiring) {
                retiring.end().await;
            }
        }
        if new.mqtt.is_none() || plan.buffer_moved {
            let publishers = self.partners.values_mut();
            stop_publishers(publishers.filter_map(|each| each.publisher.take())).await;
            self.buffer = None;
        }
        let opened = ready.buffer.is_some();
        if let Some(buffer) = ready.buffer.take() {
            self.buffer = Some(buffer);
        }
        // Before the image has new points: what is not to be published must
        // not be recorded.
        for connection in self.partners.values_mut() {
            let Some(publisher) = &mut connection.publisher else {
                continue;
            };
            publisher.reroute(Arc::clone(&routes));
            if let Some(mqtt) = &new.mqtt
                && plan.mqtt == Change::Rebuilt
            {
                // Two links of one name would put each other off.
                publisher.unlink().await;
                let partner = connection.status.partner();
                let _partner = info_span!("mqtt", partner).entered();
                let link = link(mqtt, partner)?;
                publisher.link(link, &options(mqtt, limit, &routes));
            }
        }

        // A point of another type starts without a value.
        let kinds: HashMap<&PointId, _> = self
            .config
            .points
            .iter()
            .map(|point| (&point.id, point.kind))
            .collect();
        let retyped: Vec<PointId> = new
            .points
            .iter()
            .filter(|point| kinds.get(&point.id).is_some_and(|kind| *kind != point.kind))
            .map(|point| point.id.clone())
            .collect();
        let removed: Vec<PointId> = plan
            .points_removed
            .iter()
            .chain(&retyped)
            .cloned()
            .collect();
        self.image.remove(&removed);
        self.image
            .add(plan.points_added.iter().chain(&retyped).cloned());
        self.image.set_limit(limit);
        if let (Some(mqtt), Some(buffer)) = (&new.mqtt, &self.buffer) {
            buffer.set_limit(mqtt.buffer_limit);
        }

        for partner in &new.partners {
            let name = &partner.name;
            self.partners
                .entry(name.clone())
                .or_insert_with(|| Connection {
                    status: PartnerStatus::new(name),
                    tls: None,
                    following: None,
                    certificates: None,
                    capture: None,
                    publisher: None,
                });
        }

        // OPC UA.
        let started = ready.server.is_some();
        if let Some(mut server) = ready.server.take() {
            follow_image(&mut server, &self.image, &new.points, limit);
            self.server = Some(server);
        } else if let Some(server) = &mut self.server {
            let fresh = server.update(&new.points);
            for name in &plan.partners_removed {
                server.forget(name).await;
            }
            self.image.refresh("opcua", &fresh);
        }
        if let Some(server) = &mut self.server {
            for (name, connection) in &self.partners {
                if started || plan.partners_added.contains(name) {
                    server.diagnostics(&connection.status);
                }
            }
        }

        // MQTT. Before the sessions bring anything.
        if let (Some(mqtt), Some(buffer)) = (&new.mqtt, self.buffer.clone()) {
            let published: Vec<PointId> = new
                .points
                .iter()
                .filter(|point| routes.publishes(&point.id) && !before.publishes(&point.id))
                .map(|point| point.id.clone())
                .collect();
            self.image.refresh("mqtt", &published);
            for (name, connection) in &mut self.partners {
                if connection.publisher.is_some() {
                    continue;
                }
                // One that comes back is not cleared any more.
                if let Some(retiring) = self.retiring.remove(name) {
                    retiring.end().await;
                }
                let _partner = info_span!("mqtt", partner = %name).entered();
                let status = &connection.status;
                let publisher = publish(mqtt, limit, &buffer, &self.image, status, &routes)?;
                connection.publisher = Some(publisher);
            }
            let mut unconfigured: BTreeSet<String> =
                plan.partners_removed.iter().cloned().collect();
            // Also those that were taken out while the gateway did not run, or
            // whose clearing was not finished.
            if opened || plan.mqtt == Change::Rebuilt {
                match buffer.partners_with_topics() {
                    Ok(noted) => unconfigured.extend(noted),
                    Err(error) => warn!(%error, "what is retained for old partners is not cleared"),
                }
            }
            unconfigured.retain(|name| {
                !self.partners.contains_key(name) && !self.retiring.contains_key(name)
            });
            for name in unconfigured {
                let _partner = info_span!("mqtt", partner = %name).entered();
                let link = link(mqtt, &name)?;
                let (stop, stopped) = watch::channel(false);
                let clearing = gw_mqtt::retire(
                    name.clone(),
                    link,
                    Arc::clone(&buffer),
                    self.routes.subscribe(),
                    stopped,
                );
                let task = tokio::spawn(clearing.in_current_span());
                self.retiring.insert(name, Retiring { stop, task });
            }
        }

        self.config = new;
        let new = self.config.clone();
        // One that is asked to end does not start sessions to end them again.
        let ending = *self.stopping.borrow() && !plan.partners_rebuilt.is_empty();
        for partner in &new.partners {
            if let Some(opening) = ready.openings.remove(&partner.name)
                && !ending
            {
                let locked = locks.remove(&partner.name);
                self.connect(&new, partner, opening, locked)?;
            }
        }

        if plan.clock != Change::Kept {
            self.clock = new.clock.clone().map(|settings| {
                let (told, own) = watch::channel(Own::default());
                (Task::spawn(clock::watch_own(settings, told)), own)
            });
        }
        if plan.capture != Change::Kept || self.captures.is_none() {
            self.captures = Some(match &new.capture {
                Some(capture) => {
                    let directory = capture.directory.display();
                    info!(%directory, "captures are written there, on a fault and on SIGUSR1");
                    Task::spawn(captures::expiry(Arc::new(capture.clone())))
                }
                None => Task::spawn(captures::refuse(Requests::new())),
            });
        }
        self.tell_metrics();
        if let Some(listener) = ready.metrics.take() {
            self.serve_metrics(listener);
        }
        Ok(())
    }

    /// Starts the session to `partner`, which has its place in `partners`.
    fn connect(
        &mut self,
        config: &Config,
        partner: &Partner,
        opening: Opening,
        locked: Option<Refusal>,
    ) -> Result<(), String> {
        let name = &partner.name;
        let connection = self
            .partners
            .get_mut(name)
            .ok_or_else(|| format!("partner {name}: there is no place for it"))?;
        connection.tls = opening.tls.clone();
        connection.certificates = opening.watched.map(|watched| {
            let watch = watch_certificates(name.clone(), watched);
            Task::spawn(watch.instrument(info_span!("certificates", partner = %name)))
        });
        let settings = feed::settings(partner, &config.points);
        let ring = config
            .capture
            .as_ref()
            .map(|capture| Ring::new(capture.buffer));
        if let (Some(capture), Some(ring)) = (&config.capture, &ring) {
            let capture = Arc::new(capture.clone());
            let status = &connection.status;
            let writing = captures::watch(capture, status, ring.clone(), Requests::new());
            let span = info_span!("capture", partner = %name);
            connection.capture = Some(Task::spawn(writing.instrument(span)));
        }
        let span = info_span!("partner", partner = %name);
        let session = match &partner.endpoint {
            Endpoint::Connect(address) => {
                let limit = partner.limits.connect_timeout;
                let dial = Dial::new(address.clone(), limit, opening.tls);
                start(Recorded::new(dial, ring), settings, locked)
            }
            Endpoint::Listen(_) => {
                let listener = opening
                    .listener
                    .ok_or_else(|| format!("partner {name}: nothing listens for it"))?;
                // What it says of callers is said of this partner.
                let listen = span.in_scope(|| Listen::new(listener, opening.tls));
                start(Recorded::new(listen, ring), settings, locked)
            }
        };
        let judge = Judge::new(partner.limits.time_tolerance, partner.reports.buffer_time);
        let status = connection.status.clone();
        let feed = Feed::new(&config.points, Arc::clone(&self.image), status).judging(judge);
        // It stops the reports, removes the data sets and says goodbye.
        let patience = partner.limits.setup_timeout * 3 + MARGIN;
        let (end, ending) = watch::channel(false);
        let names = Arc::clone(&self.names);
        let following = follow(session, feed, ending, name.clone(), patience, names);
        connection.following = Some(Following {
            end,
            task: tokio::spawn(following.instrument(span)),
        });
        Ok(())
    }

    fn serve_metrics(&mut self, listener: TcpListener) {
        let address = listener.local_addr().ok();
        if let Some(address) = address {
            info!(%address, "metrics are served");
        }
        let serving = metrics::serve(listener, self.sources.subscribe());
        self.metrics = Some(Task::spawn(serving));
    }

    /// Where the figures come from, as things are now.
    fn tell_metrics(&self) {
        let partners = self.partners.values().map(|connection| metrics::Partner {
            status: connection.status.clone(),
            tls: connection.tls.clone(),
            refused: connection.publisher.as_ref().map(Publisher::refusals),
        });
        let outputs = [
            self.server.is_some().then_some("opcua"),
            self.buffer.is_some().then_some("mqtt"),
        ];
        self.sources.send_replace(Arc::new(Sources {
            partners: partners.collect(),
            image: Arc::clone(&self.image),
            buffer: self.buffer.clone(),
            outputs: outputs.into_iter().flatten().collect(),
            certificates: output_certificates(&self.config),
            clock: self.clock.as_ref().map(|(_, own)| own.clone()),
            reloads: Arc::clone(&self.reloads),
        }));
    }

    /// Ends what watches the gateway: figures of outputs that are going would
    /// be taken for true.
    pub(crate) async fn stop_watching(&mut self) {
        if let Some(metrics) = self.metrics.take() {
            metrics.end().await;
        }
        self.captures = None;
        self.clock = None;
        for connection in self.partners.values_mut() {
            connection.certificates = None;
            connection.capture = None;
        }
    }

    /// Ends the gateway: the partners first, so that what they reported until
    /// then reaches the outputs. What the broker has not taken by the end
    /// stays in the buffer.
    pub(crate) async fn stop(mut self) {
        let mut ending = JoinSet::new();
        for connection in self.partners.values_mut() {
            if let Some(following) = connection.following.take() {
                ending.spawn(following.end());
            }
        }
        ending.join_all().await;
        let publishers = self.partners.into_values();
        stop_publishers(publishers.filter_map(|each| each.publisher)).await;
        for retiring in self.retiring.into_values() {
            retiring.end().await;
        }
        if let Some(server) = self.server {
            server.stop().await;
        }
    }
}

/// The names of the partners whose session is started.
fn set_up_anew(plan: &Plan) -> HashSet<String> {
    let added = plan.partners_added.iter();
    added.chain(&plan.partners_rebuilt).cloned().collect()
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::path::Path;

    use gw_core::config::{self, Config, Texts};
    use tase2_client::check::Refusal;

    use super::{Ended, Said, locks};

    /// A configuration of partners, as name and port of the invented address
    /// they are called at.
    fn partners(all: &[(&str, u16)]) -> Config {
        let mut text = "points = \"points.csv\"\n".to_owned();
        let mut points = "partner,domain,name,type\n".to_owned();
        for (name, port) in all {
            text.push_str(&format!(
                "[[partner]]\nname = \"{name}\"\ntase2_version = \"2000-08\"\n\
                 bilateral_table_id = \"T\"\ndomain = \"D\"\nconnect = \"192.0.2.1:{port}\"\n\
                 insecure_without_tls = true\ndata_set_prefix = \"TG_{name}_\"\n"
            ));
            points.push_str(&format!("{name},D,a,state\n"));
        }
        let texts = Texts {
            config: text,
            points: Some(points.into_bytes()),
        };
        config::load_texts(Path::new("gateway.toml"), &texts, None).unwrap()
    }

    /// The names that start locked when `old` partners become `new`, those in
    /// `locked` being locked now.
    fn reload(
        gone: &mut Vec<(config::Partner, Refusal)>,
        old: &Config,
        locked: &[&str],
        new: &Config,
    ) -> Vec<String> {
        let refusal = Refusal::WrongTable {
            found: "X".to_owned(),
        };
        let ended = old.partners.iter().map(|partner| {
            let is = locked.contains(&partner.name.as_str());
            (partner.clone(), is.then(|| refusal.clone()))
        });
        let ended = Ended(ended.collect());
        let set_up: HashSet<String> = new.partners.iter().map(|p| p.name.clone()).collect();
        locks(gone, &ended, new, &set_up).into_keys().collect()
    }

    #[test]
    fn a_partner_at_the_address_of_a_locked_one_is_not_locked_with_it() {
        let both = partners(&[("north", 1), ("south", 1)]);
        let mut gone = Vec::new();
        assert_eq!(reload(&mut gone, &both, &["south"], &both), ["south"]);
    }

    #[test]
    fn a_locked_partner_stays_locked_when_renamed_or_taken_out_for_a_while() {
        let north = partners(&[("north", 1)]);
        let renamed = partners(&[("upper", 1)]);
        let other = partners(&[("south", 2)]);
        let mut gone = Vec::new();
        assert_eq!(reload(&mut gone, &north, &["north"], &renamed), ["upper"]);
        assert!(reload(&mut gone, &north, &["north"], &other).is_empty());
        // Nothing of it is ended when it comes back.
        let nothing = partners(&[("south", 2)]);
        assert_eq!(reload(&mut gone, &nothing, &[], &north), ["north"]);
        assert!(gone.is_empty());
    }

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
