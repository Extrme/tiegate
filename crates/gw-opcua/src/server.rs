//! The server: encrypted endpoints only, users known by their certificate, and
//! client certificates that a person has trusted.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gw_core::config::Point;
use gw_core::image::Subscription;
use opcua::crypto::{ApplicationCertificateKind, CertificateStore, SecurityPolicy};
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{SimpleNodeManager, simple_node_manager};
use opcua::server::{ServerBuilder, ServerHandle, ServerUserToken};
use opcua::types::MessageSecurityMode;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::error;

use crate::nodes::{self, NAMESPACE};

/// Must differ from [`NAMESPACE`], which the library would else take over.
const APPLICATION: &str = "urn:tiegate:gateway";

/// How long the connections get to take leave when the server stops.
const CLOSING: Duration = Duration::from_secs(2);

const POLICIES: [SecurityPolicy; 2] = [
    SecurityPolicy::Basic256Sha256,
    SecurityPolicy::Aes256Sha256RsaPss,
];

#[derive(Debug, Clone)]
pub struct Settings {
    pub listen: SocketAddr,
    /// The name or address clients reach the server by.
    pub host: String,
    /// Where the certificate of the server lies, in `own` and `private`, and
    /// those of the clients, in `trusted` and `rejected`. What is not there
    /// yet is made at the start.
    pub pki: PathBuf,
    /// Certificates of the users who may log in, at least one.
    pub users: Vec<PathBuf>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no user certificate is configured, so nobody could log in")]
    NoUsers,
    #[error("{0} holds no certificate that can be read")]
    UserCertificate(PathBuf),
    #[error("cannot listen on {address}: {source}")]
    Listen {
        address: SocketAddr,
        source: std::io::Error,
    },
    #[error("the certificate and key of the server under {0} cannot be made or used")]
    Certificate(PathBuf),
    #[error("{0} cannot be the host: give a name or an IPv4 address")]
    Host(String),
    #[error("the server cannot be set up: {0}")]
    Build(String),
}

/// A running server. Dropping it ends it.
pub struct Server {
    handle: ServerHandle,
    address: SocketAddr,
    task: Option<JoinHandle<()>>,
    manager: Arc<SimpleNodeManager>,
    /// Of our namespace.
    index: u16,
    feed: Option<JoinHandle<()>>,
}

impl Server {
    /// Starts serving `points`. Each has no value and the status
    /// `Bad_WaitingForInitialData` until one arrives.
    pub async fn start(settings: Settings, points: &[Point]) -> Result<Self, Error> {
        // The library only logs what it cannot read, and would then run with
        // fewer users than configured.
        if settings.users.is_empty() {
            return Err(Error::NoUsers);
        }
        if let Some(path) = settings
            .users
            .iter()
            .find(|path| CertificateStore::read_cert(path).is_err())
        {
            return Err(Error::UserCertificate(path.clone()));
        }
        // No client of the library gets in by an IPv6 address.
        if settings.host.contains(':') {
            return Err(Error::Host(settings.host));
        }
        let listen_error = |source| Error::Listen {
            address: settings.listen,
            source,
        };
        let listener = TcpListener::bind(settings.listen)
            .await
            .map_err(listen_error)?;
        let address = listener.local_addr().map_err(listen_error)?;

        let namespace = NamespaceMetadata {
            namespace_uri: NAMESPACE.to_owned(),
            ..Default::default()
        };
        let url = format!("opc.tcp://{}:{}/", settings.host, address.port());
        let mut builder = ServerBuilder::new()
            .application_name("TieGate")
            .application_uri(APPLICATION)
            .product_uri(APPLICATION)
            .create_sample_keypair(true)
            .trust_client_certs(false)
            .pki_dir(&settings.pki)
            .host(settings.host.clone())
            .port(address.port())
            .discovery_urls(vec![url])
            .with_node_manager(simple_node_manager(namespace, "points"));
        let users: Vec<String> = (0..settings.users.len())
            .map(|number| format!("user{number}"))
            .collect();
        for (user, certificate) in users.iter().zip(&settings.users) {
            let token = ServerUserToken::x509(user.clone(), certificate);
            builder = builder.add_user_token(user.clone(), token);
        }
        let users: Vec<&str> = users.iter().map(String::as_str).collect();
        // Else a client that asks for every value gets samples (docs/opcua.md).
        builder.limits_mut().subscriptions.min_sampling_interval_ms = 0.0;
        for policy in POLICIES {
            let mode = MessageSecurityMode::SignAndEncrypt;
            builder = builder.add_endpoint(policy.to_str(), ("/", policy, mode, users.as_slice()));
        }
        let (server, handle) = builder.build().map_err(Error::Build)?;

        // As the server itself reads them: both there, and belonging together.
        let own = &handle.info().certificate_store;
        if own
            .read_own_key_pair(ApplicationCertificateKind::RSA)
            .is_err()
        {
            return Err(Error::Certificate(settings.pki));
        }
        let manager = handle
            .node_managers()
            .get_of_type::<SimpleNodeManager>()
            .ok_or_else(|| Error::Build("the node manager is missing".to_owned()))?;
        let index = handle
            .get_namespace_index(NAMESPACE)
            .ok_or_else(|| Error::Build("the namespace is missing".to_owned()))?;
        nodes::add(&mut manager.address_space().write(), index, points);

        let running = server.run_with(listener);
        let task = tokio::spawn(async move {
            if let Err(error) = running.await {
                error!(%error, "the OPC UA server has ended");
            }
        });
        Ok(Self {
            handle,
            address,
            task: Some(task),
            manager,
            index,
            feed: None,
        })
    }

    /// Where it listens.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Serves what `subscription` delivers from now on, until the next call or
    /// the end of the server.
    pub fn follow(&mut self, mut subscription: Subscription) {
        let manager = Arc::clone(&self.manager);
        let subscriptions = Arc::clone(self.handle.subscriptions());
        let index = self.index;
        let before = self.feed.take();
        if let Some(before) = &before {
            before.abort();
        }
        self.feed = Some(tokio::spawn(async move {
            // It may be writing still, and must not do so after the new one.
            if let Some(before) = before {
                let _ = before.await;
            }
            while let Some(states) = subscription.recv_all().await {
                let mut space = manager.address_space().write();
                nodes::publish(&mut space, &subscriptions, index, &states);
            }
            error!("the process image is gone: the values no longer follow it");
        }));
    }

    /// Ends the server. Once this returns, the port is free.
    pub async fn stop(mut self) {
        self.handle.cancel();
        if let Some(mut task) = self.task.take() {
            // The library waits for every connection to have sent what it has
            // to send, which a client that does not read can put off for ever.
            if timeout(CLOSING, &mut task).await.is_err() {
                task.abort();
                let _ = task.await;
            }
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.handle.cancel();
        for task in [&self.task, &self.feed].into_iter().flatten() {
            task.abort();
        }
    }
}
