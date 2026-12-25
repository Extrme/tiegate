//! A load run: the simulator plays a partner and changes values at a steady
//! rate, `gatewayd run` passes them on, and an OPC UA client and an MQTT reader
//! take them. Every change carries the time it was made as its source time, so
//! each output shows how long it was under way.

// Each test target uses its part.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::config;
use opcua::client::{Client, ClientBuilder, DataChangeCallback, IdentityToken, Session};
use opcua::crypto::{ApplicationCertificateKind, CertificateStore, SecurityPolicy, X509Data};
use opcua::types::{
    AttributeId, MessageSecurityMode, MonitoredItemCreateRequest, MonitoringMode,
    MonitoringParameters, NodeId, ReadValueId, TimestampsToReturn, Variant,
};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS, TlsConfiguration, Transport};
use tase2_client::point::{Flags, Number, PointData};
use tase2_mms::variable::ObjectName;
use tase2_sim::{Description, Simulator};
use tokio::task::JoinHandle;
use tokio::time::{Instant, interval, sleep, timeout};

const PARTNER: &str = "centre";
const DOMAIN: &str = "LoadDomain";
/// Of the changes, every how many is one of a state point; the same share of
/// the points are state points.
const EVERY_STATE: u64 = 10;
/// How long all points may take to show up at the outputs.
const START: Duration = Duration::from_secs(120);
/// The run is over when nothing has arrived for this long, beyond the time the
/// partner collects changes.
const QUIET: Duration = Duration::from_secs(3);

pub struct Load {
    pub points: usize,
    /// Changes in a second.
    pub rate: u64,
    pub seconds: u64,
    /// Needs Docker, for the broker.
    pub mqtt: bool,
    /// How long the partner collects changes before it reports them.
    pub buffer_time_s: u64,
}

pub struct Report {
    pub seconds: f64,
    pub measured: u64,
    pub states: u64,
    /// Changes the simulator itself gave up.
    pub lost_at_partner: u64,
    pub outputs: Vec<Output>,
}

pub struct Output {
    pub name: &'static str,
    pub measured: u64,
    pub states: u64,
    /// Points whose last value is not the one the partner holds.
    pub stale: usize,
    /// Changes received in a second, from the first change made to the last
    /// one received.
    pub rate: f64,
    pub median_ms: i64,
    pub p99_ms: i64,
    pub max_ms: i64,
}

impl Report {
    /// What must not happen in a run, for each case that did.
    pub fn failures(&self) -> Vec<String> {
        let mut failures = Vec::new();
        if self.lost_at_partner > 0 {
            let lost = self.lost_at_partner;
            failures.push(format!("the simulator gave up {lost} changes"));
        }
        for output in &self.outputs {
            let name = output.name;
            if output.measured + output.states == 0 {
                failures.push(format!("{name} received nothing"));
            }
            if output.states < self.states {
                let missing = self.states - output.states;
                failures.push(format!("{name} missed {missing} state changes"));
            }
            if output.stale > 0 {
                let stale = output.stale;
                failures.push(format!("{name} is behind for {stale} points"));
            }
        }
        failures
    }

    pub fn print(&self) {
        let changes = self.measured + self.states;
        println!(
            "generated: {changes} changes in {:.1} s ({:.0}/s): {} measured, {} of states",
            self.seconds,
            changes as f64 / self.seconds,
            self.measured,
            self.states
        );
        if self.lost_at_partner > 0 {
            println!("given up by the simulator: {}", self.lost_at_partner);
        }
        for output in &self.outputs {
            let received = output.measured + output.states;
            println!(
                "{}: {received} received ({:.0}/s), delay median {} ms, p99 {} ms, max {} ms; \
                 {} measured values replaced (by the partner within its buffer time or by \
                 the gateway), {} state changes missing, {} points behind",
                output.name,
                output.rate,
                output.median_ms,
                output.p99_ms,
                output.max_ms,
                self.measured.saturating_sub(output.measured),
                self.states.saturating_sub(output.states),
                output.stale,
            );
        }
    }
}

/// What the partner holds of each point that has changed during the run: the
/// time of the last change, in milliseconds, and its value.
type Held = HashMap<usize, (i64, f64)>;

/// What one output has delivered.
struct Tally {
    /// Points `0..states` are state points.
    states: usize,
    /// Points that have shown a value the partner holds.
    there: HashSet<usize>,
    /// The time of the first change that counts, in milliseconds.
    from: i64,
    /// Changes seen, by point and source time.
    seen: HashSet<(usize, i64)>,
    /// The newest of each point.
    newest: Held,
    state_changes: u64,
    delays: Vec<i64>,
    latest: Instant,
    /// The same, in milliseconds of the clock the changes are stamped with.
    latest_ms: i64,
}

impl Tally {
    fn new(states: usize) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            states,
            there: HashSet::new(),
            from: i64::MAX,
            seen: HashSet::new(),
            newest: Held::new(),
            state_changes: 0,
            delays: Vec::new(),
            latest: Instant::now(),
            latest_ms: 0,
        }))
    }

    fn take(&mut self, point: usize, source_ms: Option<i64>, value: Option<f64>, good: bool) {
        let now = milliseconds(SystemTime::now());
        if good {
            self.there.insert(point);
        }
        let Some(source) = source_ms.filter(|&source| good && source >= self.from) else {
            return;
        };
        if self.seen.insert((point, source)) {
            self.state_changes += u64::from(point < self.states);
            self.delays.push(now - source);
            self.latest = Instant::now();
            self.latest_ms = now;
            let newest = self.newest.entry(point).or_insert((source, f64::NAN));
            if source >= newest.0 {
                *newest = (source, value.unwrap_or(f64::NAN));
            }
        }
    }

    fn output(&mut self, name: &'static str, held: &Held) -> Output {
        self.delays.sort_unstable();
        let count = self.delays.len();
        let at = |share: usize| {
            let place = (count * share / 100).min(count.saturating_sub(1));
            self.delays.get(place).copied().unwrap_or(0)
        };
        Output {
            name,
            measured: count as u64 - self.state_changes,
            states: self.state_changes,
            stale: held
                .iter()
                .filter(|&(point, held)| self.newest.get(point) != Some(held))
                .count(),
            rate: count as f64 * 1000.0 / (self.latest_ms - self.from).max(1) as f64,
            median_ms: at(50),
            p99_ms: at(99),
            max_ms: at(100),
        }
    }
}

fn milliseconds(time: SystemTime) -> i64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

/// The gateway, ended with the run.
struct Gateway(Child);

impl Gateway {
    fn start(folder: &Path) -> Self {
        let log = File::create(folder.join("gateway.log")).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_gatewayd"))
            .args(["run", "--config"])
            .arg(folder.join("gateway.toml"))
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        Self(child)
    }

    /// Asks it to end and waits for it. Where a process cannot be asked, it is
    /// only killed.
    async fn end(mut self) {
        if !cfg!(unix) {
            return;
        }
        let asked = Command::new("kill").arg(self.0.id().to_string()).status();
        assert!(asked.unwrap().success());
        let ended = async {
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    break status;
                }
                sleep(Duration::from_millis(50)).await;
            }
        };
        let status = timeout(Duration::from_secs(30), ended).await;
        assert!(status.expect("the gateway ends when asked").success());
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

const BROKER_CONFIGURATION: &str = "\
listener 8883
cafile /mosquitto/config/ca.pem
certfile /mosquitto/config/broker.pem
keyfile /mosquitto/config/broker.key
require_certificate true
use_identity_as_username true
allow_anonymous false
acl_file /mosquitto/config/acl
persistence false
max_queued_messages 1000000
";

const BROKER_ACCESS: &str = "\
user gateway
topic write tase2/v1/#

user reader
topic read tase2/v1/#
";

/// A broker of the run's own, removed with it.
struct Broker {
    container: String,
    port: u16,
}

impl Broker {
    fn start(folder: &Path) -> Self {
        certificates(folder);
        std::fs::write(folder.join("mosquitto.conf"), BROKER_CONFIGURATION).unwrap();
        std::fs::write(folder.join("acl"), BROKER_ACCESS).unwrap();
        let container = format!("tiegate-load-{}", std::process::id());
        let volume = format!("{}:/mosquitto/config:ro", folder.display());
        docker(&[
            "run",
            "--detach",
            "--rm",
            "--name",
            &container,
            "--publish",
            "127.0.0.1::8883",
            "--volume",
            &volume,
            "eclipse-mosquitto:2",
        ]);
        let mut broker = Self { container, port: 0 };
        let published = docker(&["port", &broker.container, "8883"]);
        let port = published.lines().next().unwrap().rsplit(':').next();
        broker.port = port.unwrap().parse().unwrap();
        broker
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.container])
            .output();
    }
}

fn docker(arguments: &[&str]) -> String {
    let output = Command::new("docker").args(arguments).output();
    let output = output.expect("the broker needs Docker (or run without MQTT)");
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "docker {arguments:?}: {errors}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// The certificate authority, the broker and the two who connect to it.
fn certificates(folder: &Path) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.distinguished_name.push(DnType::CommonName, "load CA");
    let certificate = ca.self_signed(&ca_key).unwrap();
    std::fs::write(folder.join("ca.pem"), certificate.pem()).unwrap();
    let issuer = Issuer::new(ca, ca_key);
    for (name, host) in [
        ("broker", "127.0.0.1"),
        ("gateway", "gateway"),
        ("reader", "reader"),
    ] {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![host.to_owned()]).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        let certificate = params.signed_by(&key, &issuer).unwrap();
        std::fs::write(folder.join(format!("{name}.pem")), certificate.pem()).unwrap();
        std::fs::write(folder.join(format!("{name}.key")), key.serialize_pem()).unwrap();
    }
}

/// The certificate of the OPC UA user, as the gateway's configuration names it.
pub fn operator(folder: &Path) -> (PathBuf, PathBuf) {
    let data = X509Data {
        key_size: 2048,
        common_name: "operator".to_owned(),
        organization: "TieGate load".to_owned(),
        organizational_unit: String::new(),
        country: "DE".to_owned(),
        state: String::new(),
        alt_host_names: vec!["urn:tiegate:operator".to_owned()].into(),
        certificate_duration_days: 1,
    };
    let paths = (folder.join("operator.der"), folder.join("operator.pem"));
    CertificateStore::create_certificate_and_key(
        ApplicationCertificateKind::RSA,
        &data,
        true,
        &paths.0,
        &paths.1,
    )
    .unwrap();
    paths
}

fn point_name(point: usize, states: usize) -> String {
    match point < states {
        true => format!("state{point}"),
        false => format!("value{point}"),
    }
}

/// Writes the point list and the configuration of the gateway.
fn configure(
    folder: &Path,
    load: &Load,
    states: usize,
    partner: &str,
    opcua: SocketAddr,
    broker: Option<u16>,
) {
    let mut points = "partner,domain,name,type\n".to_owned();
    for point in 0..load.points {
        let kind = if point < states { "state" } else { "real" };
        let name = point_name(point, states);
        points.push_str(&format!("{PARTNER},{DOMAIN},{name},{kind}\n"));
    }
    std::fs::write(folder.join("points.csv"), points).unwrap();
    let mut text = format!(
        r#"points = "points.csv"

[[partner]]
name = "{PARTNER}"
tase2_version = "2000-08"
bilateral_table_id = "load-table"
domain = "{DOMAIN}"
connect = "{partner}"
insecure_without_tls = true

[partner.reports]
buffer_time_s = {}

[opcua]
listen = "{opcua}"
host = "127.0.0.1"
pki = "server"
users = ["operator.der"]
"#,
        load.buffer_time_s
    );
    if let Some(port) = broker {
        text.push_str(&format!(
            r#"
[mqtt]
host = "127.0.0.1"
port = {port}
ca = "ca.pem"
certificate = "gateway.pem"
key = "gateway.key"
"#
        ));
    }
    std::fs::write(folder.join("gateway.toml"), text).unwrap();
}

fn client(folder: &Path) -> Client {
    ClientBuilder::new()
        .application_name("load")
        .application_uri("urn:tiegate:load")
        .pki_dir(folder.join("client"))
        .create_sample_keypair(true)
        .trust_server_certs(true)
        .session_retry_limit(0)
        .client()
        .unwrap()
}

/// `None` if the gateway does not listen yet, or does not know the client.
async fn connect(client: &mut Client, url: &str, user: IdentityToken) -> Option<Arc<Session>> {
    let endpoint = (
        url,
        SecurityPolicy::Basic256Sha256.to_str(),
        MessageSecurityMode::SignAndEncrypt,
    );
    let connecting = client.connect_to_matching_endpoint(endpoint, user);
    let limit = Duration::from_secs(10);
    let (session, events) = timeout(limit, connecting).await.ok()?.ok()?;
    let running = events.spawn();
    let connected = timeout(limit, session.wait_for_connection()).await;
    if connected == Ok(true) && !running.is_finished() {
        Some(session)
    } else {
        running.abort();
        None
    }
}

/// Connects as a client that a person lets in after its first attempt.
pub async fn session(
    folder: &Path,
    url: &str,
    user: &(PathBuf, PathBuf),
) -> (Client, Arc<Session>) {
    let trying = async {
        loop {
            let mut client = client(folder);
            let user = IdentityToken::new_x509_path(&user.0, &user.1).unwrap();
            if let Some(session) = connect(&mut client, url, user).await {
                break (client, session);
            }
            let rejected = std::fs::read_dir(folder.join("server/rejected"));
            for entry in rejected.into_iter().flatten().flatten() {
                let trusted = folder.join("server/trusted").join(entry.file_name());
                std::fs::rename(entry.path(), trusted).unwrap();
            }
            sleep(Duration::from_millis(200)).await;
        }
    };
    timeout(START, trying)
        .await
        .expect("no session with the gateway: see gateway.log")
}

/// The index the server gives its namespace.
pub async fn namespace(session: &Session) -> u16 {
    let read = ReadValueId::new_value(NodeId::new(0, 2255_u32));
    let values = session
        .read(&[read], TimestampsToReturn::Neither, 0.0)
        .await
        .unwrap();
    let Some(Variant::Array(array)) = &values[0].value else {
        panic!("no namespaces")
    };
    let ours =
        |uri: &Variant| matches!(uri, Variant::String(uri) if uri.as_ref() == gw_opcua::NAMESPACE);
    u16::try_from(array.values.iter().position(ours).expect("our namespace")).unwrap()
}

/// Follows every point, asking for every value.
async fn follow(session: &Session, load: &Load, states: usize, tally: &Arc<Mutex<Tally>>) {
    let index = namespace(session).await;
    let nodes: HashMap<NodeId, usize> = (0..load.points)
        .map(|point| {
            let name = point_name(point, states);
            let id = gw_core::point::PointId::new(PARTNER, DOMAIN, &name);
            (
                NodeId::new(index, gw_opcua::identifier(&id).as_str()),
                point,
            )
        })
        .collect();
    let nodes = Arc::new(nodes);
    let ids: Vec<_> = nodes.keys().cloned().collect();
    for chunk in ids.chunks(1000) {
        let (nodes, tally) = (Arc::clone(&nodes), Arc::clone(tally));
        let callback = DataChangeCallback::new(move |value, item| {
            let Some(&point) = nodes.get(&item.item_to_monitor().node_id) else {
                return;
            };
            let source = value.source_timestamp;
            let source = source.map(|time| time.as_chrono().timestamp_millis());
            let good = value.status.is_none_or(|status| status.is_good());
            let number = value.value.as_ref().and_then(|value| match value {
                Variant::Float(value) => Some(f64::from(*value)),
                Variant::Byte(value) => Some(f64::from(*value)),
                Variant::Int32(value) => Some(f64::from(*value)),
                _ => None,
            });
            tally.lock().unwrap().take(point, source, number, good);
        });
        let publishing = Duration::from_millis(100);
        let subscription = session
            .create_subscription(publishing, 100, 20, 0, 0, true, callback)
            .await
            .unwrap();
        let items = chunk
            .iter()
            .map(|node| MonitoredItemCreateRequest {
                item_to_monitor: ReadValueId {
                    node_id: node.clone(),
                    attribute_id: AttributeId::Value as u32,
                    ..Default::default()
                },
                monitoring_mode: MonitoringMode::Reporting,
                requested_parameters: MonitoringParameters {
                    sampling_interval: 0.0,
                    queue_size: 100,
                    discard_oldest: true,
                    ..Default::default()
                },
            })
            .collect();
        let created = session
            .create_monitored_items(subscription, TimestampsToReturn::Both, items)
            .await
            .unwrap();
        assert!(created.iter().all(|c| c.result.status_code.is_good()));
    }
}

/// Reads every topic of the points from the broker, until the task is aborted.
async fn read(folder: &Path, port: u16, states: usize, tally: Arc<Mutex<Tally>>) -> JoinHandle<()> {
    let file = |name: &str| std::fs::read(folder.join(name)).unwrap();
    let tls = TlsConfiguration::Simple {
        ca: file("ca.pem"),
        alpn: None,
        client_auth: Some((file("reader.pem"), file("reader.key"))),
    };
    let mut options = MqttOptions::new("reader", ("127.0.0.1", port));
    options.set_transport(Transport::Tls(tls));
    let (client, mut events) = AsyncClient::builder(options).try_build().unwrap();
    client
        .subscribe("tase2/v1/#", QoS::AtLeastOnce)
        .await
        .unwrap();
    let subscribed = async {
        loop {
            match events.poll().await {
                Ok(Event::Incoming(Packet::SubAck(_))) => break,
                Ok(_) => {}
                // The broker may still be starting.
                Err(_) => sleep(Duration::from_millis(100)).await,
            }
        }
    };
    timeout(START, subscribed).await.expect("no broker");
    tokio::spawn(async move {
        // Held, so that the connection stays.
        let _client = client;
        loop {
            let publish = match events.poll().await {
                Ok(Event::Incoming(Packet::Publish(publish))) => publish,
                Ok(_) => continue,
                Err(error) => panic!("the reader lost the broker: {error}"),
            };
            let topic = String::from_utf8_lossy(&publish.topic);
            let name = topic.rsplit('/').next().unwrap_or_default();
            let number = name.trim_start_matches(|c: char| c.is_ascii_alphabetic());
            let Ok(point) = number.parse::<usize>() else {
                continue; // The status of the partner.
            };
            if point_name(point, states) != name {
                continue;
            }
            let payload: serde_json::Value = serde_json::from_slice(&publish.payload).unwrap();
            let source = payload["ts"].as_str();
            let source = source.and_then(|ts| ts.parse::<jiff::Timestamp>().ok());
            let source = source.map(jiff::Timestamp::as_millisecond);
            let good = payload["av"] == "CURRENT";
            let number = payload["v"].as_f64();
            tally.lock().unwrap().take(point, source, number, good);
        }
    })
}

/// Changes values at the rate of the load; returns how many measured values
/// and states have changed, and what the partner then holds of the points.
async fn generate(simulator: &Simulator, load: &Load, states: usize) -> (u64, u64, Held) {
    let measured_points = (load.points - states) as u64;
    // Picks are spread as chance would spread them, the same in every run.
    let mut seed = 1_u64;
    let mut pick = move |among: u64| {
        seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        usize::try_from((seed >> 33) % among).unwrap()
    };
    let mut held = Held::new();
    let mut switched = vec![false; states];
    let (mut measured, mut switches) = (0_u64, 0_u64);
    let started = Instant::now();
    let changes = load.rate * load.seconds;
    let mut tick = interval(Duration::from_millis(10));
    while measured + switches < changes {
        tick.tick().await;
        let due = (started.elapsed().as_secs_f64() * load.rate as f64) as u64;
        let due = due.min(changes);
        while measured + switches < due {
            let change = measured + switches;
            let (point, value) = if change % EVERY_STATE == EVERY_STATE - 1 {
                let point = pick(states as u64);
                switched[point] = !switched[point];
                switches += 1;
                (point, Number::State(if switched[point] { 2 } else { 1 }))
            } else {
                measured += 1;
                let value = Number::Real(measured as f32);
                (states + pick(measured_points), value)
            };
            // No two changes of a point have the same time, which is how they
            // are told apart at the outputs.
            let before = held.get(&point).map_or(0, |held| held.0);
            let now = milliseconds(SystemTime::now()).max(before + 1);
            let number = match value {
                Number::Real(value) => f64::from(value),
                Number::Discrete(value) => f64::from(value),
                Number::State(value) => f64::from(value),
            };
            held.insert(point, (now, number));
            let time = UNIX_EPOCH + Duration::from_millis(now.unsigned_abs());
            let data = PointData {
                value,
                flags: Some(Flags::default()),
                time: Some(time),
                counter: None,
            };
            let name = ObjectName::domain(DOMAIN, point_name(point, states).as_str());
            assert!(simulator.set_data(&name, data));
        }
    }
    (measured, switches, held)
}

/// Waits until `done` holds of every tally.
async fn all(tallies: &[(&'static str, Arc<Mutex<Tally>>)], done: impl Fn(&Tally) -> bool) {
    while !tallies
        .iter()
        .all(|(_, tally)| done(&tally.lock().unwrap()))
    {
        sleep(Duration::from_millis(100)).await;
    }
}

/// One run in `folder`, which is emptied first and keeps the gateway's log.
pub async fn run(load: &Load, folder: &Path) -> Report {
    let states = (load.points / EVERY_STATE as usize).max(1);
    assert!(load.points > states, "at least two points are needed");
    let _ = std::fs::remove_dir_all(folder);
    std::fs::create_dir_all(folder).unwrap();
    let user = operator(folder);
    let broker = load.mqtt.then(|| Broker::start(folder));
    let port = broker.as_ref().map(|broker| broker.port);
    let free = TcpListener::bind("127.0.0.1:0").unwrap();
    let opcua = free.local_addr().unwrap();
    drop(free);

    // The simulator is made from the configuration, and listens before the
    // configuration can say where.
    configure(folder, load, states, "127.0.0.1:1", opcua, port);
    let config = config::load(&folder.join("gateway.toml")).unwrap_or_else(|p| panic!("{p:?}"));
    let (description, association) = Description::from_config(&config, PARTNER).unwrap();
    let simulator = Simulator::new(description, association);
    let address = simulator.listen("127.0.0.1:0").await.unwrap();
    configure(folder, load, states, &address.to_string(), opcua, port);

    let mut tallies = vec![("OPC UA", Tally::new(states))];
    let mut reader = None;
    if let Some(broker) = &broker {
        let tally = Tally::new(states);
        reader = Some(read(folder, broker.port, states, Arc::clone(&tally)).await);
        tallies.push(("MQTT", tally));
    }
    let gateway = Gateway::start(folder);
    let url = format!("opc.tcp://{opcua}/");
    let (_client, session) = session(folder, &url, &user).await;
    follow(&session, load, states, &tallies[0].1).await;
    let there = all(&tallies, |tally| tally.there.len() == load.points);
    timeout(START, there)
        .await
        .expect("not every point arrived: see gateway.log");

    let from = milliseconds(SystemTime::now());
    for (_, tally) in &tallies {
        tally.lock().unwrap().from = from;
    }
    let started = Instant::now();
    let (measured, switches, held) = generate(&simulator, load, states).await;
    let seconds = started.elapsed().as_secs_f64();
    let end = Instant::now();
    let still = QUIET + Duration::from_secs(load.buffer_time_s);
    let quiet = all(&tallies, |tally| {
        end.elapsed() >= still && tally.latest.elapsed() >= still
    });
    let _ = timeout(still + Duration::from_secs(60), quiet).await;

    let outputs = tallies
        .iter()
        .map(|(name, tally)| tally.lock().unwrap().output(name, &held))
        .collect();
    let _ = session.disconnect().await;
    gateway.end().await;
    // Before the broker goes, which it would take for a failure.
    if let Some(reader) = reader {
        reader.abort();
        let _ = reader.await;
    }
    Report {
        seconds,
        measured,
        states: switches,
        lost_at_partner: simulator.lost_changes(),
        outputs,
    }
}
