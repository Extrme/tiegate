//! The server: encrypted endpoints only, users known by their certificate, and
//! client certificates that a person has trusted.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gw_core::config::Point;
use gw_core::image::Subscription;
use gw_core::status::PartnerStatus;
use opcua::crypto::{ApplicationCertificateKind, CertificateStore, SecurityPolicy, X509};
use opcua::server::diagnostics::NamespaceMetadata;
use opcua::server::node_manager::memory::{SimpleNodeManager, simple_node_manager};
use opcua::server::{ServerBuilder, ServerHandle};
use opcua::types::{DateTime, MessageSecurityMode};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{error, warn};

use crate::diagnostics;
use crate::nodes::{self, NAMESPACE};
use crate::users::Users;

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
    #[error("{0} has a key of a length that is not accepted: RSA of 2048 to 4096 bits is")]
    UserKey(PathBuf),
    #[error("the folder {0} cannot be made")]
    Folder(PathBuf),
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

/// The library holds the keys of clients to a length, those of users not.
fn read_users(paths: &[PathBuf]) -> Result<Vec<X509>, Error> {
    let users = paths.iter().map(|path| {
        let read = CertificateStore::read_cert(path);
        read.map_err(|_| Error::UserCertificate(path.clone()))
    });
    users.collect()
}

/// Whether the server would start with these certificates of users, for a
/// check of the configuration that starts nothing.
pub fn check_user_certificates(paths: &[PathBuf]) -> Result<(), Error> {
    check_users(paths, &read_users(paths)?)
}

fn check_users(paths: &[PathBuf], users: &[X509]) -> Result<(), Error> {
    let now = DateTime::now().as_chrono();
    for (path, user) in paths.iter().zip(users) {
        let strong = user.key_length().is_ok_and(|bits| {
            POLICIES
                .iter()
                .all(|policy| policy.is_valid_keylength(bits))
        });
        if !strong {
            return Err(Error::UserKey(path.clone()));
        }
        if user.is_time_valid(&now).is_err() {
            warn!(
                certificate = %path.display(),
                "this user certificate is outside of its time: it cannot log in"
            );
        }
    }
    Ok(())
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
    /// The tasks that keep the status nodes of each partner.
    status_feeds: HashMap<String, JoinHandle<()>>,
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
        let users = read_users(&settings.users)?;
        check_users(&settings.users, &users)?;
        // The library makes these only when it first has something to put
        // there. A person who approves a client moves a file into `trusted`,
        // which would else become that file.
        for folder in ["trusted", "rejected"] {
            let folder = settings.pki.join(folder);
            std::fs::create_dir_all(&folder).map_err(|_| Error::Folder(folder))?;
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
        builder = builder.with_authenticator(Arc::new(Users(users)));
        // Else a client that asks for every value gets samples (docs/opcua.md).
        builder.limits_mut().subscriptions.min_sampling_interval_ms = 0.0;
        for policy in POLICIES {
            let mode = MessageSecurityMode::SignAndEncrypt;
            // The users are the authenticator's business, not the library's.
            let none: [&str; 0] = [];
            builder = builder.add_endpoint(policy.to_str(), ("/", policy, mode, &none[..]));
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
            status_feeds: HashMap::new(),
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

    /// Shows the status of a partner's connection from now on, in nodes under
    /// `partner/%status`.
    pub fn diagnostics(&mut self, status: &PartnerStatus) {
        let partner = status.partner().to_owned();
        let mut changes = status.follow();
        let index = self.index;
        let mut shown = changes.borrow_and_update().clone();
        let space = self.manager.address_space();
        {
            let mut space = space.write();
            diagnostics::add(&mut space, index, &partner);
            // All of it: the nodes may be there from an earlier call.
            let subscriptions = self.handle.subscriptions();
            diagnostics::publish(&mut space, subscriptions, index, &partner, None, &shown);
        }
        let manager = Arc::clone(&self.manager);
        let subscriptions = Arc::clone(self.handle.subscriptions());
        let name = partner.clone();
        let before = self.status_feeds.remove(&partner);
        if let Some(before) = &before {
            before.abort();
        }
        let feed = tokio::spawn(async move {
            // It may be writing still: once it has ended, ours is written again.
            if let Some(before) = before {
                let _ = before.await;
                let mut space = manager.address_space().write();
                diagnostics::publish(&mut space, &subscriptions, index, &name, None, &shown);
            }
            while changes.changed().await.is_ok() {
                let status = changes.borrow_and_update().clone();
                let mut space = manager.address_space().write();
                let before = Some(&shown);
                diagnostics::publish(&mut space, &subscriptions, index, &name, before, &status);
                shown = status;
            }
            error!(
                partner = name,
                "nobody keeps the status of this partner any more"
            );
            let mut space = manager.address_space().write();
            diagnostics::abandoned(&mut space, &subscriptions, index, &name, &shown);
        });
        self.status_feeds.insert(partner, feed);
    }

    /// Whether it serves and follows the image; a task of it that has ended
    /// before [`Server::stop`] has failed.
    pub fn is_running(&self) -> bool {
        let tasks = [&self.task, &self.feed].into_iter().flatten();
        let mut all = tasks.chain(self.status_feeds.values());
        all.all(|task| !task.is_finished())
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
        let tasks = [&self.task, &self.feed].into_iter().flatten();
        for task in tasks.chain(self.status_feeds.values()) {
            task.abort();
        }
    }
}
