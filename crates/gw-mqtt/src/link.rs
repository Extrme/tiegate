//! The connection to the broker. What publishes sees only the trait, so that
//! the library behind it can be replaced.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use rumqttc::{
    AsyncClient, Event, LastWill, MqttOptions, Packet, PublishNoticeError, PublishOptions, QoS,
    TlsConfiguration, Transport,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::crypto::aws_lc_rs;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ClientConfig, RootCertStore};
use tracing::{Instrument, info, warn};

use crate::encoding::Message;

/// What became of a message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Delivery {
    /// The broker has it.
    Confirmed,
    /// The broker does not take it, for the reason given.
    Refused(String),
    /// The connection ended before the broker said.
    Unknown,
}

/// Resolves once it is clear what became of a message.
pub type Receipt = Pin<Box<dyn Future<Output = Delivery> + Send>>;

/// The link takes no more messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the link to the broker is closed")]
pub struct Closed;

/// One connection to a broker. It only publishes: what goes over it has QoS 1.
pub trait Link: Send + Sync + 'static {
    /// `None` while the broker is not there, else the number of the
    /// connection, so that a new one can be told from the one before.
    fn connection(&self) -> watch::Receiver<Option<u64>>;

    /// Hands over a message. Waits while too many are on their way, which
    /// without a broker is for as long as there is none.
    fn publish(&self, message: Message) -> impl Future<Output = Result<Receipt, Closed>> + Send;

    /// Takes leave, so that the broker does not send out the last will.
    /// Dropping the link instead leaves it to the last will.
    fn close(self) -> impl Future<Output = ()> + Send;
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub host: String,
    pub port: u16,
    /// Each connection appends `-` and the name of its partner.
    pub client_id: String,
    /// The certificate authority that signed the broker's certificate, PEM.
    pub ca: PathBuf,
    /// The gateway's certificate and its key, PEM. All three are read when
    /// connecting starts.
    pub certificate: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path} cannot be read: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("the connection to the broker cannot be set up: {0}")]
    Build(String),
    #[error("{path} cannot be used: {why}")]
    Unusable { path: PathBuf, why: String },
}

/// How long the broker may be silent before either side gives the other up: it
/// sends out the last will after one and a half of this.
const KEEP_ALIVE: u16 = 10;
/// The longest wait before the next attempt to connect.
const LONGEST_WAIT: Duration = Duration::from_secs(30);
/// How long taking leave may take.
const LEAVING: Duration = Duration::from_secs(5);
/// How many messages wait to be written to the connection.
const QUEUE: usize = 100;

/// The link by way of `rumqttc-next`, over TLS with a client certificate.
#[derive(Debug)]
pub struct Rumqtt {
    client: AsyncClient,
    connection: watch::Receiver<Option<u64>>,
    /// The largest packet the broker takes, as it said on connecting.
    largest: Arc<AtomicU32>,
    leaving: Arc<AtomicBool>,
    task: JoinHandle<()>,
}

impl Rumqtt {
    /// Whether the certificate files of `settings` can be used, as far as
    /// that shows without connecting.
    pub fn check(settings: &Settings) -> Result<(), Error> {
        let read = |path: &PathBuf| {
            let failed = |source| Error::Read {
                path: path.clone(),
                source,
            };
            // Nothing that is not a file: a pipe would be waited for.
            if !std::fs::metadata(path).map_err(failed)?.is_file() {
                return Err(failed(std::io::ErrorKind::InvalidInput.into()));
            }
            std::fs::read(path).map_err(failed)
        };
        let unusable = |path: &PathBuf, why: &dyn std::fmt::Display| Error::Unusable {
            path: path.clone(),
            why: why.to_string(),
        };
        let certificates = |path: &PathBuf| {
            let found = CertificateDer::pem_slice_iter(&read(path)?)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|error| unusable(path, &error))?;
            match found.is_empty() {
                true => Err(unusable(path, &"it holds no certificate")),
                false => Ok(found),
            }
        };
        let mut roots = RootCertStore::empty();
        for certificate in certificates(&settings.ca)? {
            roots
                .add(certificate)
                .map_err(|error| unusable(&settings.ca, &error))?;
        }
        let chain = certificates(&settings.certificate)?;
        let key = PrivateKeyDer::from_pem_slice(&read(&settings.key)?)
            .map_err(|error| unusable(&settings.key, &error))?;
        ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|error| Error::Build(error.to_string()))?
            .with_root_certificates(roots)
            .with_client_auth_cert(chain, key)
            .map_err(|error| unusable(&settings.certificate, &error))?;
        Ok(())
    }

    /// Starts to connect for `partner`, and goes on connecting until closed.
    /// The broker sends out `last_will`, retained, if the connection ends
    /// without leave.
    pub fn connect(settings: &Settings, partner: &str, last_will: Message) -> Result<Self, Error> {
        let read = |path: &PathBuf| {
            std::fs::read(path).map_err(|source| Error::Read {
                path: path.clone(),
                source,
            })
        };
        let tls = TlsConfiguration::Simple {
            ca: read(&settings.ca)?,
            alpn: None,
            client_auth: Some((read(&settings.certificate)?, read(&settings.key)?)),
        };
        let name = format!("{}-{partner}", settings.client_id);
        let broker = (settings.host.as_str(), settings.port);
        let mut options = MqttOptions::new(name.as_str(), broker);
        options
            .set_transport(Transport::Tls(tls))
            .set_keep_alive(KEEP_ALIVE)
            .set_last_will(LastWill::new(
                last_will.topic,
                last_will.payload,
                QoS::AtLeastOnce,
                true,
                None,
            ));
        let (client, mut events) = AsyncClient::builder(options)
            .capacity(QUEUE)
            .try_build()
            .map_err(|error| Error::Build(error.to_string()))?;

        let (changes, connection) = watch::channel(None);
        let largest = Arc::new(AtomicU32::new(u32::MAX));
        let leaving = Arc::new(AtomicBool::new(false));
        let (limit, left) = (Arc::clone(&largest), Arc::clone(&leaving));
        let polling = async move {
            let mut connections = 0;
            let mut wait = Duration::from_secs(1);
            let mut complained = false;
            loop {
                match events.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(ack))) => {
                        info!(client = name, "connected to the broker");
                        let size = ack.properties.and_then(|p| p.max_packet_size);
                        limit.store(size.unwrap_or(u32::MAX), Ordering::Relaxed);
                        connections += 1;
                        wait = Duration::from_secs(1);
                        complained = false;
                        changes.send_replace(Some(connections));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        changes.send_replace(None);
                        // The end that was asked for.
                        if left.load(Ordering::Relaxed) {
                            break;
                        }
                        // Once for each outage, not for each attempt.
                        if !complained {
                            warn!(client = name, %error, "no connection to the broker");
                            complained = true;
                        }
                        sleep(wait).await;
                        wait = (wait * 2).min(LONGEST_WAIT);
                    }
                }
            }
        };
        let task = tokio::spawn(polling.in_current_span());
        Ok(Self {
            client,
            connection,
            largest,
            leaving,
            task,
        })
    }
}

impl Drop for Rumqtt {
    /// Without leave: the broker sends out the last will.
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The size of the packet that carries `message` with QoS 1.
fn packet_size(message: &Message) -> u64 {
    // The topic with its length, the packet number, an empty list of
    // properties and the payload.
    let rest = (2 + message.topic.len() + 2 + 1 + message.payload.len()) as u64;
    // One byte for the kind, then the length in groups of seven bits.
    let mut size = 1 + rest + 1;
    let mut left = rest >> 7;
    while left > 0 {
        size += 1;
        left >>= 7;
    }
    size
}

impl Link for Rumqtt {
    fn connection(&self) -> watch::Receiver<Option<u64>> {
        self.connection.clone()
    }

    async fn publish(&self, message: Message) -> Result<Receipt, Closed> {
        // The library ends the connection over a packet that is too large for
        // the broker, so that one is not handed over.
        if packet_size(&message) > self.largest.load(Ordering::Relaxed).into() {
            let why = format!("{} is larger than the broker takes", message.topic);
            return Ok(Box::pin(async { Delivery::Refused(why) }));
        }
        let mut options = PublishOptions::at_least_once();
        if message.retain {
            options = options.retained();
        }
        let notice = self
            .client
            .publish_tracked(message.topic, message.payload, options)
            .await
            .map_err(|_| Closed)?;
        Ok(Box::pin(async move {
            match notice.wait_completion_async().await {
                Ok(()) => Delivery::Confirmed,
                Err(PublishNoticeError::V5PubAck(reason)) => {
                    Delivery::Refused(format!("{reason:?}"))
                }
                Err(error @ PublishNoticeError::RetainNotSupported) => {
                    Delivery::Refused(error.to_string())
                }
                Err(_) => Delivery::Unknown,
            }
        }))
    }

    async fn close(mut self) {
        self.leaving.store(true, Ordering::Relaxed);
        let leave = async {
            if self.client.disconnect().await.is_ok() {
                // The task goes on until what was queued is written.
                while self.connection.borrow_and_update().is_some() {
                    if self.connection.changed().await.is_err() {
                        break;
                    }
                }
            }
        };
        let _ = timeout(LEAVING, leave).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_size_of_a_packet_counts_all_of_it() {
        let size = |topic: usize, payload: usize| {
            packet_size(&Message {
                topic: "t".repeat(topic),
                payload: vec![0; payload],
                retain: true,
            })
        };
        // 2 + 1 + 2 + 1 + 1 after a header of two bytes.
        assert_eq!(size(1, 1), 9);
        // The length takes a second byte from 128 on.
        assert_eq!(size(2, 120), 129);
        assert_eq!(size(2, 121), 131);
        assert_eq!(size(200, 221), 429);
    }
}
