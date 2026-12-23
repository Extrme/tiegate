//! What `async-opcua` does, as far as the gateway depends on it. A new version
//! is taken only if these still pass; docs/opcua.md sums them up.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use opcua::client::{Client, ClientBuilder, DataChangeCallback, IdentityToken, Session};
use opcua::crypto::{CertificateStore, SecurityPolicy, X509Data};
use opcua::nodes::Variable;
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{SimpleNodeManager, simple_node_manager};
use opcua::server::{ServerBuilder, ServerHandle, ServerUserToken};
use opcua::types::{
    AttributeId, DataValue, DateTime, MessageSecurityMode, MonitoredItemCreateRequest,
    MonitoringMode, MonitoringParameters, NodeId, ReadValueId, StatusCode, TimestampsToReturn,
    Variant, WriteValue,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::timeout;

/// Not the application URI: the library keeps that one as a namespace of its
/// own, and nodes in it can be neither followed nor written.
const NAMESPACE: &str = "urn:tiegate:check:points";
const APPLICATION: &str = "urn:tiegate:check";
const OPERATOR: &str = "operator";
const POLICIES: [SecurityPolicy; 2] = [
    SecurityPolicy::Basic256Sha256,
    SecurityPolicy::Aes256Sha256RsaPss,
];

struct Server {
    handle: ServerHandle,
    manager: Arc<SimpleNodeManager>,
    index: u16,
    url: String,
    /// Certificates of this test, the server's in `server`.
    folder: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.cancel();
    }
}

/// A certificate with its key, as `name.der` and `name.pem`.
fn certificate(folder: &Path, name: &str) -> (PathBuf, PathBuf) {
    let data = X509Data {
        key_size: 2048,
        common_name: name.to_owned(),
        organization: "TieGate check".to_owned(),
        organizational_unit: String::new(),
        country: "DE".to_owned(),
        state: String::new(),
        alt_host_names: vec![format!("urn:tiegate:{name}"), "127.0.0.1".to_owned()].into(),
        certificate_duration_days: 1,
    };
    let paths = (
        folder.join(format!("{name}.der")),
        folder.join(format!("{name}.pem")),
    );
    CertificateStore::create_certificate_and_key(
        opcua::crypto::ApplicationCertificateKind::RSA,
        &data,
        true,
        &paths.0,
        &paths.1,
    )
    .unwrap();
    paths
}

/// A server with secured endpoints only and one user, known by certificate.
async fn start(test: &str) -> Server {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let (operator, _) = certificate(&folder, OPERATOR);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("opc.tcp://127.0.0.1:{port}/");
    let namespace = NamespaceMetadata {
        namespace_uri: NAMESPACE.to_owned(),
        ..Default::default()
    };
    let mut builder = ServerBuilder::new()
        .application_name("check")
        .application_uri(APPLICATION)
        .product_uri(APPLICATION)
        .create_sample_keypair(true)
        .pki_dir(folder.join("server"))
        .host("127.0.0.1")
        .port(port)
        .discovery_urls(vec![url.clone()])
        .add_user_token(OPERATOR, ServerUserToken::x509(OPERATOR, &operator))
        .with_node_manager(simple_node_manager(namespace, "check"));
    for policy in POLICIES {
        let users = [OPERATOR];
        builder = builder.add_endpoint(
            policy.to_str(),
            (
                "/",
                policy,
                MessageSecurityMode::SignAndEncrypt,
                &users as &[&str],
            ),
        );
    }
    let (server, handle) = builder.build().unwrap();
    tokio::spawn(server.run_with(listener));

    let manager = handle
        .node_managers()
        .get_of_type::<SimpleNodeManager>()
        .unwrap();
    let index = handle.get_namespace_index(NAMESPACE).unwrap();
    Server {
        handle,
        manager,
        index,
        url,
        folder,
    }
}

impl Server {
    /// Adds read-only variables, all below the Objects folder.
    fn add(&self, names: impl Iterator<Item = String>) -> Vec<NodeId> {
        let ids: Vec<_> = names
            .map(|name| NodeId::new(self.index, name.as_str()))
            .collect();
        let variables = ids
            .iter()
            .map(|id| {
                let name = id.identifier.to_string();
                Variable::new(id, name.as_str(), name.as_str(), 0_i32)
            })
            .collect();
        self.manager
            .address_space()
            .write()
            .add_variables(variables, &NodeId::objects_folder_id());
        ids
    }

    fn set(&self, values: Vec<(&NodeId, DataValue)>) {
        let values = values.into_iter().map(|(id, value)| (id, None, value));
        self.manager
            .set_values(self.handle.subscriptions(), values)
            .unwrap();
    }

    fn client(&self, name: &str) -> Client {
        ClientBuilder::new()
            .application_name(name)
            .application_uri(format!("urn:tiegate:{name}"))
            .pki_dir(self.folder.join(name))
            .create_sample_keypair(true)
            .trust_server_certs(true)
            .session_retry_limit(0)
            .client()
            .unwrap()
    }

    fn operator(&self) -> IdentityToken {
        IdentityToken::new_x509_path(
            self.folder.join(format!("{OPERATOR}.der")),
            self.folder.join(format!("{OPERATOR}.pem")),
        )
        .unwrap()
    }

    /// `None` if the server does not let the client in.
    async fn connect(
        &self,
        client: &mut Client,
        policy: SecurityPolicy,
        mode: MessageSecurityMode,
        user: IdentityToken,
    ) -> Option<Arc<Session>> {
        let endpoint = (self.url.as_str(), policy.to_str(), mode);
        let connecting = client.connect_to_matching_endpoint(endpoint, user);
        let (session, events) = timeout(Duration::from_secs(20), connecting)
            .await
            .ok()?
            .ok()?;
        let running = events.spawn();
        let connected = timeout(Duration::from_secs(20), session.wait_for_connection()).await;
        if connected == Ok(true) && !running.is_finished() {
            Some(session)
        } else {
            running.abort();
            None
        }
    }

    /// Lets the client in as a person would: by moving its certificate from
    /// the rejected to the trusted ones.
    fn trust_rejected(&self) -> usize {
        let pki = self.folder.join("server");
        let mut moved = 0;
        for entry in std::fs::read_dir(pki.join("rejected")).unwrap() {
            let entry = entry.unwrap();
            std::fs::create_dir_all(pki.join("trusted")).unwrap();
            std::fs::rename(entry.path(), pki.join("trusted").join(entry.file_name())).unwrap();
            moved += 1;
        }
        moved
    }

    /// A connected client with a certificate the server trusts.
    async fn session(&self) -> (Client, Arc<Session>) {
        let mut client = self.client("trusted");
        let encrypt = MessageSecurityMode::SignAndEncrypt;
        let policy = POLICIES[0];
        let refused = self
            .connect(&mut client, policy, encrypt, self.operator())
            .await;
        assert!(refused.is_none());
        assert_eq!(self.trust_rejected(), 1);
        let session = self
            .connect(&mut client, policy, encrypt, self.operator())
            .await
            .expect("the client is trusted now");
        (client, session)
    }
}

/// Follows `nodes`, one subscription for each thousand.
async fn follow(
    session: &Session,
    nodes: &[NodeId],
    queue: u32,
) -> mpsc::UnboundedReceiver<(NodeId, DataValue)> {
    let (sender, receiver) = mpsc::unbounded_channel();
    for nodes in nodes.chunks(1000) {
        let sender = sender.clone();
        let callback = DataChangeCallback::new(move |value, item| {
            let node = item.item_to_monitor().node_id.clone();
            let _ = sender.send((node, value));
        });
        let interval = Duration::from_millis(100);
        let subscription = session
            .create_subscription(interval, 100, 20, 0, 0, true, callback)
            .await
            .unwrap();
        let items = nodes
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
                    queue_size: queue,
                    discard_oldest: true,
                    ..Default::default()
                },
            })
            .collect();
        let created = session
            .create_monitored_items(subscription, TimestampsToReturn::Both, items)
            .await
            .unwrap();
        let refused = created.iter().find(|c| !c.result.status_code.is_good());
        assert_eq!(refused.map(|c| c.result.status_code), None);
    }
    receiver
}

async fn next(receiver: &mut mpsc::UnboundedReceiver<(NodeId, DataValue)>) -> DataValue {
    timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("no value arrived")
        .unwrap()
        .1
}

fn value(number: i32, status: StatusCode, source_time: Option<DateTime>) -> DataValue {
    DataValue {
        value: Some(Variant::Int32(number)),
        status: Some(status),
        source_timestamp: source_time,
        source_picoseconds: None,
        server_timestamp: Some(DateTime::now()),
        server_picoseconds: None,
    }
}

/// Every status the gateway needs, a source time as given or left empty, and
/// changes in quick succession that all arrive.
#[tokio::test(flavor = "multi_thread")]
async fn values_arrive_with_status_and_source_time() {
    let server = start("values").await;
    let nodes = server.add(std::iter::once("v".to_owned()));
    let (_client, session) = server.session().await;
    let mut received = follow(&session, &nodes, 10).await;
    next(&mut received).await;

    let time = DateTime::ymd_hms_nano(2026, 12, 22, 13, 54, 7, 123_000_000);
    let sent = [
        (StatusCode::Good, Some(time)),
        (StatusCode::GoodLocalOverride, None),
        (StatusCode::Uncertain, Some(time)),
        (StatusCode::UncertainLastUsableValue, None),
        (StatusCode::Bad, Some(time)),
        (StatusCode::BadNoCommunication, None),
        (StatusCode::BadConfigurationError, None),
    ];
    for (number, (status, source_time)) in (1..).zip(sent) {
        server.set(vec![(&nodes[0], value(number, status, source_time))]);
    }
    for (number, (status, source_time)) in (1..).zip(sent) {
        let got = next(&mut received).await;
        assert_eq!(got.status.unwrap_or(StatusCode::Good), status);
        assert_eq!(got.source_timestamp, source_time, "{status}");
        assert_eq!(got.value, Some(Variant::Int32(number)), "{status}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_write_is_refused() {
    let server = start("write").await;
    let nodes = server.add(std::iter::once("v".to_owned()));
    let (_client, session) = server.session().await;
    let write = WriteValue {
        node_id: nodes[0].clone(),
        attribute_id: AttributeId::Value as u32,
        index_range: Default::default(),
        value: DataValue::new_now(5_i32),
    };
    let results = session.write(&[write]).await.unwrap();
    assert_eq!(results, [StatusCode::BadNotWritable]);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_known_clients_and_users_get_in() {
    let server = start("security").await;
    let encrypt = MessageSecurityMode::SignAndEncrypt;
    // Trusted from here on; both policies work with the user's certificate.
    let (mut client, _session) = server.session().await;
    for policy in POLICIES {
        let session = server
            .connect(&mut client, policy, encrypt, server.operator())
            .await;
        assert!(session.is_some(), "{policy}");
    }
    let refused = [
        (POLICIES[0], encrypt, IdentityToken::Anonymous),
        (
            SecurityPolicy::None,
            MessageSecurityMode::None,
            server.operator(),
        ),
        (POLICIES[0], MessageSecurityMode::Sign, server.operator()),
    ];
    for (policy, mode, user) in refused {
        let session = server.connect(&mut client, policy, mode, user).await;
        assert!(session.is_none(), "{policy} {mode:?}");
    }

    // A user certificate nobody has named.
    certificate(&server.folder, "stranger");
    let stranger = IdentityToken::new_x509_path(
        server.folder.join("stranger.der"),
        server.folder.join("stranger.pem"),
    )
    .unwrap();
    let session = server
        .connect(&mut client, POLICIES[0], encrypt, stranger)
        .await;
    assert!(session.is_none());
}

/// Resident memory of this process in kilobytes, on Linux.
fn resident() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmRSS:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// The load target of the gateway: 5,000 points and 500 changes a second for a
/// minute, each to arrive within 2 s. Server and client share the process.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "takes a minute; run with --release"]
async fn the_load_target_is_met() {
    let server = start("load").await;
    let nodes = server.add((0..5_000).map(|n| format!("p{n}")));
    let (_client, session) = server.session().await;
    let before = resident();
    let mut received = follow(&session, &nodes, 1).await;
    for _ in &nodes {
        next(&mut received).await;
    }

    let latencies = tokio::spawn(async move {
        let mut latencies = Vec::new();
        while latencies.len() < 30_000 {
            let value = next(&mut received).await;
            let sent = value.source_timestamp.unwrap();
            latencies.push((DateTime::now().ticks() - sent.ticks()) / 10_000);
        }
        latencies
    });
    let mut every = tokio::time::interval(Duration::from_millis(100));
    // Every point once in ten seconds, each time with a new value: a new source
    // time alone is not reported.
    for (tick, batch) in (0..600).zip(nodes.chunks(50).cycle()) {
        every.tick().await;
        let now = DateTime::now();
        let number = tick / 100 + 1;
        let values = batch
            .iter()
            .map(|node| (node, value(number, StatusCode::Good, Some(now))))
            .collect();
        server.set(values);
    }
    let mut latencies = latencies.await.unwrap();
    latencies.sort_unstable();
    let at = |share: usize| latencies[(latencies.len() - 1) * share / 100];
    println!(
        "latency in ms: median {}, 99 % {}, most {}; resident {before:?} then {:?} kB",
        at(50),
        at(99),
        at(100),
        resident()
    );
    assert!(at(100) < 2_000);
}
