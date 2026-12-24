//! The connection to the broker. What publishes sees only the trait, so that
//! the library behind it can be replaced.

use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;

use rumqttc::{
    AsyncClient, Event, LastWill, MqttOptions, Packet, PublishOptions, QoS, TlsConfiguration,
    Transport,
};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::encoding::Message;

/// Resolves once the broker has a message, to `true`, or once it is clear that
/// this attempt will not tell, to `false`.
pub type Receipt = Pin<Box<dyn Future<Output = bool> + Send>>;

/// The link takes no more messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the link to the broker is closed")]
pub struct Closed;

/// One connection to a broker. It only publishes: what goes over it has QoS 1
/// and is retained.
pub trait Link: Send + Sync + 'static {
    /// `None` while the broker is not there, else the number of the
    /// connection, so that a new one can be told from the one before.
    fn connection(&self) -> watch::Receiver<Option<u64>>;

    /// Hands over a message. Waits while too many are on their way, which
    /// without a broker is for as long as there is none.
    fn publish(&self, message: Message) -> impl Future<Output = Result<Receipt, Closed>> + Send;

    /// Takes leave, so that the broker does not send out the last will.
    fn close(self) -> impl Future<Output = ()> + Send;
}

#[derive(Debug, Clone)]
pub struct Settings {
    pub host: String,
    pub port: u16,
    /// Each connection appends the name of its partner.
    pub client_id: String,
    /// The certificate authority that signed the broker's certificate, PEM.
    pub ca: PathBuf,
    /// The gateway's certificate and its key, PEM.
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
    task: JoinHandle<()>,
}

impl Rumqtt {
    /// Starts to connect, and goes on connecting until closed. The broker sends
    /// out `last_will`, retained, if the connection ends without leave.
    pub fn connect(
        settings: &Settings,
        client_id: &str,
        last_will: Message,
    ) -> Result<Self, Error> {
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
        let mut options = MqttOptions::new(client_id, (settings.host.as_str(), settings.port));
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
        let name = client_id.to_owned();
        let task = tokio::spawn(async move {
            let mut connections = 0;
            let mut wait = Duration::from_secs(1);
            let mut complained = false;
            loop {
                match events.poll().await {
                    Ok(Event::Incoming(Packet::ConnAck(_))) => {
                        info!(client = name, "connected to the broker");
                        connections += 1;
                        wait = Duration::from_secs(1);
                        complained = false;
                        changes.send_replace(Some(connections));
                    }
                    Ok(_) => {}
                    Err(error) => {
                        changes.send_replace(None);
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
        });
        Ok(Self {
            client,
            connection,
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

impl Link for Rumqtt {
    fn connection(&self) -> watch::Receiver<Option<u64>> {
        self.connection.clone()
    }

    async fn publish(&self, message: Message) -> Result<Receipt, Closed> {
        let options = PublishOptions::at_least_once().retained();
        let notice = self
            .client
            .publish_tracked(message.topic, message.payload, options)
            .await
            .map_err(|_| Closed)?;
        Ok(Box::pin(async move {
            notice.wait_completion_async().await.is_ok()
        }))
    }

    async fn close(mut self) {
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
