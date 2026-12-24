//! What the tests need to play an OPC UA client.
#![allow(dead_code)] // Each test file uses its part.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use opcua::client::{Client, ClientBuilder, DataChangeCallback, IdentityToken, Session};
use opcua::crypto::{ApplicationCertificateKind, CertificateStore, SecurityPolicy, X509Data};
use opcua::types::{
    AttributeId, DataValue, MessageSecurityMode, MonitoredItemCreateRequest, MonitoringMode,
    MonitoringParameters, NodeId, ReadValueId, TimestampsToReturn,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

/// An empty folder for one test.
pub fn folder(test: &str) -> PathBuf {
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join(test);
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    folder
}

/// A certificate with its key, as `name.der` and `name.pem`.
pub fn certificate(folder: &Path, name: &str) -> (PathBuf, PathBuf) {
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
        ApplicationCertificateKind::RSA,
        &data,
        true,
        &paths.0,
        &paths.1,
    )
    .unwrap();
    paths
}

/// The user whose certificate is `name` in `folder`.
pub fn user(folder: &Path, name: &str) -> IdentityToken {
    IdentityToken::new_x509_path(
        folder.join(format!("{name}.der")),
        folder.join(format!("{name}.pem")),
    )
    .unwrap()
}

/// A client with its own certificate below `folder`.
pub fn client(folder: &Path, name: &str, retries: i32) -> Client {
    ClientBuilder::new()
        .application_name(name)
        .application_uri(format!("urn:tiegate:{name}"))
        .pki_dir(folder.join(name))
        .create_sample_keypair(true)
        .trust_server_certs(true)
        .session_retry_limit(retries)
        .session_retry_initial(Duration::from_millis(200))
        .session_retry_max(Duration::from_secs(1))
        .client()
        .unwrap()
}

/// `None` if the server does not let the client in.
pub async fn connect(
    client: &mut Client,
    url: &str,
    policy: SecurityPolicy,
    mode: MessageSecurityMode,
    user: IdentityToken,
) -> Option<Arc<Session>> {
    let connecting = client.connect_to_matching_endpoint((url, policy.to_str(), mode), user);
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

/// Lets clients in as a person would: moves what the server with the folder
/// `pki` has rejected to the trusted certificates. Returns how many.
pub fn trust_rejected(pki: &Path) -> usize {
    let mut moved = 0;
    for entry in std::fs::read_dir(pki.join("rejected")).unwrap() {
        let entry = entry.unwrap();
        // The server has made the folder: a person moves the file into it.
        std::fs::rename(entry.path(), pki.join("trusted").join(entry.file_name())).unwrap();
        moved += 1;
    }
    moved
}

pub type Values = mpsc::UnboundedReceiver<(NodeId, DataValue)>;

/// Follows `nodes`, one subscription for each thousand, asking for samples
/// every `sampling` milliseconds or, with 0, for every value.
pub async fn follow(session: &Session, nodes: &[NodeId], queue: u32, sampling: f64) -> Values {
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
                    sampling_interval: sampling,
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

pub async fn next(receiver: &mut Values) -> (NodeId, DataValue) {
    timeout(Duration::from_secs(20), receiver.recv())
        .await
        .expect("no value arrived")
        .unwrap()
}
