//! Against a real broker, Mosquitto in a container, over TLS with client
//! certificates. Needs Docker, so it is not run by default:
//!
//! ```sh
//! cargo test -p gw-mqtt --test broker -- --ignored
//! ```
#![forbid(unsafe_code)]

mod common;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use gw_core::image::ProcessImage;
use gw_core::status::{ConnectionState, PartnerStatus};
use gw_mqtt::{Buffer, Encoding, Json, Link, Message, Options, Publisher, Rumqtt, Settings};
use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Packet, QoS, TlsConfiguration, Transport,
};
use tokio::time::timeout;

use common::*;

/// Where the process that plays the gateway finds what it needs.
const CHILD: &str = "TIEGATE_TEST_GATEWAY";

const CONFIGURATION: &str = "\
listener 8883
cafile /mosquitto/config/ca.pem
certfile /mosquitto/config/broker.pem
keyfile /mosquitto/config/broker.key
require_certificate true
use_identity_as_username true
allow_anonymous false
acl_file /mosquitto/config/acl
persistence false
";

/// The gateway writes its own topics and reads nothing.
const ACCESS: &str = "\
user gateway
topic write tase2/v1/#

user reader
topic read tase2/v1/#
";

/// The certificate authority, the broker and the two who connect to it.
fn certificates(folder: &Path) {
    let ca_key = KeyPair::generate().unwrap();
    let mut ca = CertificateParams::new(Vec::new()).unwrap();
    ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    ca.distinguished_name.push(DnType::CommonName, "test CA");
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

fn docker(arguments: &[&str]) -> String {
    let output = Command::new("docker").args(arguments).output().unwrap();
    let errors = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "docker {arguments:?}: {errors}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A broker of the test's own, removed when the test ends.
struct Broker {
    container: String,
    port: u16,
    folder: PathBuf,
}

/// An empty folder of the test's own, with certificates.
fn folder(test: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    certificates(&folder);
    folder
}

impl Broker {
    fn start(test: &str) -> Self {
        Self::start_with(test, CONFIGURATION, ACCESS)
    }

    fn start_with(test: &str, configuration: &str, access: &str) -> Self {
        let folder = folder(test);
        std::fs::write(folder.join("mosquitto.conf"), configuration).unwrap();
        std::fs::write(folder.join("acl"), access).unwrap();
        let container = format!("tiegate-test-{test}-{}", std::process::id());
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
        // Set before anything can fail, so that the container goes again.
        let mut broker = Self {
            container,
            port: 0,
            folder,
        };
        let published = docker(&["port", &broker.container, "8883"]);
        let port = published.lines().next().unwrap().rsplit(':').next();
        broker.port = port.unwrap().parse().unwrap();
        broker
    }

    fn settings(&self, name: &str) -> Settings {
        settings(&self.folder, self.port, name)
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = Command::new("docker")
            .args(["rm", "--force", &self.container])
            .output();
    }
}

fn settings(folder: &Path, port: u16, name: &str) -> Settings {
    Settings {
        host: "127.0.0.1".to_owned(),
        port,
        client_id: name.to_owned(),
        ca: folder.join("ca.pem"),
        certificate: folder.join(format!("{name}.pem")),
        key: folder.join(format!("{name}.key")),
    }
}

/// Publishes the two points of the partner `centre`.
fn gateway(settings: &Settings) -> (Arc<ProcessImage>, PartnerStatus, Publisher) {
    gateway_of(settings, &["a", "b"])
}

fn gateway_of(
    settings: &Settings,
    names: &[&str],
) -> (Arc<ProcessImage>, PartnerStatus, Publisher) {
    let points: Vec<_> = names.iter().map(|name| point(name)).collect();
    let image = ProcessImage::new(points.clone());
    let status = PartnerStatus::new("centre");
    let will = Json.offline("centre");
    let link = Rumqtt::connect(settings, "centre", will).unwrap();
    // Beside the certificates.
    let buffer = settings.ca.with_file_name("buffer.redb");
    let buffer = Buffer::open(&buffer, 1_000_000).unwrap();
    let publisher = Publisher::start(
        &image,
        &status,
        link,
        Arc::new(Json),
        Arc::new(buffer),
        Options::default(),
    );
    (image, status, publisher)
}

/// A subscriber that knows the latest it got of each topic.
struct Reader {
    client: AsyncClient,
    events: EventLoop,
    latest: BTreeMap<String, serde_json::Value>,
    /// What came as history, in the order it came.
    late: Vec<serde_json::Value>,
}

impl Reader {
    async fn new(broker: &Broker) -> Self {
        let settings = broker.settings("reader");
        let read = |path: &PathBuf| std::fs::read(path).unwrap();
        let tls = TlsConfiguration::Simple {
            ca: read(&settings.ca),
            alpn: None,
            client_auth: Some((read(&settings.certificate), read(&settings.key))),
        };
        let mut options = MqttOptions::new("reader", ("127.0.0.1", broker.port));
        options.set_transport(Transport::Tls(tls));
        let (client, mut events) = AsyncClient::builder(options).try_build().unwrap();
        client
            .subscribe("tase2/v1/#", QoS::AtLeastOnce)
            .await
            .unwrap();
        // So that nothing published from here on can pass it by.
        let subscribed = async {
            loop {
                match events.poll().await {
                    Ok(Event::Incoming(Packet::SubAck(_))) => break,
                    Ok(_) => {}
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        };
        timeout(Duration::from_secs(30), subscribed).await.unwrap();
        Self {
            client,
            events,
            latest: BTreeMap::new(),
            late: Vec::new(),
        }
    }

    /// Reads on until `done` holds of what is latest.
    async fn until(&mut self, done: impl Fn(&BTreeMap<String, serde_json::Value>) -> bool) {
        self.read_until(|reader| done(&reader.latest)).await;
    }

    /// Reads on until `done` holds of what has arrived.
    async fn read_until(&mut self, done: impl Fn(&Self) -> bool) {
        let reading = async {
            while !done(self) {
                match self.events.poll().await {
                    Ok(Event::Incoming(Packet::Publish(publish))) => {
                        let message = Message {
                            topic: String::from_utf8(publish.topic.to_vec()).unwrap(),
                            payload: publish.payload.to_vec(),
                            retain: publish.retain,
                        };
                        let payload = checked(&message);
                        // As a reader should: what is late changes nothing
                        // about how things are now.
                        if payload["hist"] == true {
                            self.late.push(payload);
                        } else {
                            self.latest.insert(message.topic, payload);
                        }
                    }
                    Ok(_) => {}
                    // The broker may still be starting.
                    Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        };
        let in_time = timeout(Duration::from_secs(30), reading).await.is_ok();
        assert!(in_time, "still only {:?}", self.latest);
    }
}

const STATUS: &str = "tase2/v1/centre/$status";

fn state_is(state: &'static str) -> impl Fn(&BTreeMap<String, serde_json::Value>) -> bool {
    move |latest| latest.get(STATUS).is_some_and(|got| got["state"] == state)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker"]
async fn a_new_subscriber_gets_the_latest_of_every_point() {
    let broker = Broker::start("latest");
    let (image, status, publisher) = gateway(&broker.settings("gateway"));
    status.change(|status| status.state = ConnectionState::Active);
    image.apply([update("a", 1.0), update("b", 2.0)]);
    image.apply([update("a", 3.0)]);

    // Someone who was there all along sees it arrive.
    let both = |latest: &BTreeMap<String, serde_json::Value>| {
        latest
            .get("tase2/v1/centre/D/a")
            .is_some_and(|a| a["v"] == 3.0)
            && latest
                .get("tase2/v1/centre/D/b")
                .is_some_and(|b| b["v"] == 2.0)
    };
    let mut first = Reader::new(&broker).await;
    first.until(both).await;
    drop(first);
    // And someone who comes later gets it retained.
    let mut later = Reader::new(&broker).await;
    later
        .until(|latest| both(latest) && state_is("ACTIVE")(latest))
        .await;

    publisher.stop().await;
    later.until(state_is("OFFLINE")).await;
    drop(later.client);
}

/// Not a test of its own: the process that the next one kills.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by killing_the_gateway_sets_the_status_offline"]
async fn a_gateway_to_be_killed() {
    let Ok(given) = std::env::var(CHILD) else {
        return;
    };
    let (port, folder) = given.split_once(' ').unwrap();
    let settings = settings(Path::new(folder), port.parse().unwrap(), "gateway");
    let (_image, status, _publisher) = gateway(&settings);
    status.change(|status| status.state = ConnectionState::Active);
    tokio::time::sleep(Duration::from_secs(120)).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker"]
async fn killing_the_gateway_sets_the_status_offline() {
    let broker = Broker::start("killed");
    let mut reader = Reader::new(&broker).await;
    let mut gateway = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "a_gateway_to_be_killed", "--ignored"])
        .env(
            CHILD,
            format!("{} {}", broker.port, broker.folder.display()),
        )
        .spawn()
        .unwrap();
    reader.until(state_is("ACTIVE")).await;

    gateway.kill().unwrap();
    gateway.wait().unwrap();
    reader.until(state_is("OFFLINE")).await;
    drop(reader);
    // It is retained: whoever comes now learns it too.
    Reader::new(&broker).await.until(state_is("OFFLINE")).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker"]
async fn what_happened_without_a_broker_arrives_after_a_restart() {
    let broker = Broker::start("outage");
    // Nothing listens here.
    let nowhere = settings(&broker.folder, 1, "gateway");
    let (image, _status, publisher) = gateway(&nowhere);
    for bits in [1, 2, 3] {
        image.apply([switch("a", bits)]);
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    publisher.stop().await;

    let mut reader = Reader::new(&broker).await;
    let (_image, _status, publisher) = gateway(&broker.settings("gateway"));
    reader.read_until(|reader| reader.late.len() >= 3).await;
    publisher.stop().await;
    reader.until(state_is("OFFLINE")).await;
    let values: Vec<_> = reader.late.iter().map(|late| late["v"].as_i64()).collect();
    assert_eq!(values, [1, 2, 3].map(Some));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker"]
async fn what_the_broker_does_not_take_is_counted_and_holds_up_nothing() {
    let configuration = format!("{CONFIGURATION}max_packet_size 500\n");
    // The gateway may write its status and two of its three points. The name
    // alone takes the third over the limit, however long its payload is.
    let long = "n".repeat(500);
    let access = format!(
        "user gateway\ntopic write tase2/v1/centre/$status\n\
         topic write tase2/v1/centre/D/a\ntopic write tase2/v1/centre/D/{long}\n\n\
         user reader\ntopic read tase2/v1/#\n"
    );
    let broker = Broker::start_with("refused", &configuration, &access);
    let names = [long.as_str(), "b", "a"];
    let (image, status, publisher) = gateway_of(&broker.settings("gateway"), &names);
    status.change(|status| status.state = ConnectionState::Active);
    image.apply([update("a", 1.0), update("b", 2.0), update(&long, 3.0)]);

    let mut reader = Reader::new(&broker).await;
    reader
        .until(|latest| latest.contains_key("tase2/v1/centre/D/a") && state_is("ACTIVE")(latest))
        .await;
    image.apply([update("a", 4.0)]);
    reader
        .until(|latest| latest["tase2/v1/centre/D/a"]["v"] == 4.0)
        .await;
    assert_eq!(reader.latest.len(), 2, "{:?}", reader.latest.keys());
    // Both the point it may not write and the one that is too large.
    let both = async {
        while publisher.refused() < 2 {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    timeout(Duration::from_secs(10), both).await.unwrap();
    publisher.stop().await;
    reader.until(state_is("OFFLINE")).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs Docker"]
async fn a_broker_that_is_not_the_one_named_gets_nothing() {
    let broker = Broker::start("impostor");
    let right = broker.settings("gateway");
    // Signed by an authority the gateway does not know.
    let strangers = folder("strangers");
    let unknown = Settings {
        ca: strangers.join("ca.pem"),
        ..right.clone()
    };
    // Its certificate is for the address, not for this name.
    let misnamed = Settings {
        host: "localhost".to_owned(),
        ..right.clone()
    };
    let connections: Vec<_> = [right, unknown, misnamed]
        .iter()
        .map(|settings| Rumqtt::connect(settings, "centre", Json.offline("centre")).unwrap())
        .collect();
    let mut states: Vec<_> = connections.iter().map(Link::connection).collect();
    timeout(Duration::from_secs(30), states[0].wait_for(Option::is_some))
        .await
        .expect("the right settings connect")
        .unwrap();
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert_eq!(*states[1].borrow(), None);
    assert_eq!(*states[2].borrow(), None);
}
