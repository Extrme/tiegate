//! Keeps the connection to one partner: opens it, checks the partner and tries
//! again when it fails. A partner with the wrong table ID or version is left
//! alone until a person releases the connection.

use std::future::Future;
use std::io;
use std::time::Duration;

use tase2_mms::MmsError;
use tase2_mms::connection::{self, Connection, Options};
use tase2_mms::initiate::Limits;
use tase2_mms::link;
use tase2_mms::variable::ObjectName;
use tase2_osi::association::AssociationConfig;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tracing::{info, warn};

use crate::check::{CheckError, Checked, Expected, Refusal, check};

/// Events that may wait to be read before the session waits for its reader.
const EVENTS: usize = 64;

/// Opens the byte stream to the partner, however the two sides are set up.
pub trait Transport: Send + 'static {
    type Stream: AsyncRead + AsyncWrite + Unpin + Send + 'static;

    /// Connects, or waits for the partner to connect. Whatever limits the time
    /// of it belongs in here.
    fn open(&mut self) -> impl Future<Output = io::Result<Self::Stream>> + Send;
}

/// What a session needs to know of its partner.
#[derive(Debug, Clone)]
pub struct Settings {
    /// Our name of the partner, for logs.
    pub partner: String,
    pub expected: Expected,
    /// The points of the mapping.
    pub points: Vec<ObjectName>,
    pub association: AssociationConfig,
    pub limits: Limits,
    pub options: Options,
    /// For everything from the open stream to the end of the checks.
    pub setup_timeout: Duration,
    /// The wait after a failed attempt or a lost connection.
    pub retry: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Disconnected,
    Connecting,
    CheckingTable,
    Active,
    /// Refused for good until a person releases it.
    Locked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    State(State),
    Checked(Checked),
    /// Raised once, when the connection is locked.
    Alarm(Refusal),
    /// An attempt failed or a connection ended; it will be tried again.
    Failed(String),
}

/// A running session. Dropping it concludes the association and ends it.
#[derive(Debug)]
pub struct Session {
    pub events: mpsc::Receiver<Event>,
    release: mpsc::Sender<()>,
    pub task: JoinHandle<()>,
}

impl Session {
    /// Releases a locked connection, so that it is tried again. Without a lock
    /// it does nothing.
    pub fn release(&self) {
        // One that already waits is as good.
        let _ = self.release.try_send(());
    }
}

/// Nobody reads the events any more.
struct Stopped;

struct Driver<T> {
    transport: T,
    settings: Settings,
    events: mpsc::Sender<Event>,
    release: mpsc::Receiver<()>,
}

#[derive(Debug, thiserror::Error)]
enum Attempt {
    #[error("layer=TCP {0}")]
    Open(#[from] io::Error),
    #[error("the checks did not end in time")]
    Slow,
    #[error(transparent)]
    Check(#[from] CheckError),
}

impl From<MmsError> for Attempt {
    fn from(error: MmsError) -> Self {
        Attempt::Check(error.into())
    }
}

impl<T: Transport> Driver<T> {
    async fn tell(&mut self, event: Event) -> Result<(), Stopped> {
        self.events.send(event).await.map_err(|_| Stopped)
    }

    /// Runs `work` unless the reader goes away first.
    async fn unless_stopped<R>(
        events: &mpsc::Sender<Event>,
        work: impl Future<Output = R>,
    ) -> Result<R, Stopped> {
        tokio::select! {
            () = events.closed() => Err(Stopped),
            result = work => Ok(result),
        }
    }

    /// Connects and checks.
    async fn attempt(&mut self) -> Result<Result<(Connection, Checked), Attempt>, Stopped> {
        self.tell(Event::State(State::Connecting)).await?;
        let stream = match Self::unless_stopped(&self.events, self.transport.open()).await? {
            Ok(stream) => stream,
            Err(error) => return Ok(Err(error.into())),
        };
        let Self {
            settings, events, ..
        } = self;
        let setup = async {
            let link = link::connect(stream, &settings.association, &settings.limits).await?;
            let connection = connection::spawn(link, settings.options.clone());
            // A reader that is slow is not the partner's fault; this does not
            // wait for it.
            let _ = events.try_send(Event::State(State::CheckingTable));
            let checked = check(&connection.handle, &settings.expected, &settings.points).await;
            match checked {
                Ok(checked) => Ok((connection, checked)),
                Err(error) => {
                    // The reason counts, not how the goodbye went.
                    let _ = connection.handle.conclude().await;
                    Err(Attempt::from(error))
                }
            }
        };
        let setup = timeout(settings.setup_timeout, setup);
        let result = Self::unless_stopped(events, setup).await?;
        Ok(result.unwrap_or(Err(Attempt::Slow)))
    }

    /// Holds an open connection until it ends.
    async fn hold(&mut self, connection: Connection, checked: Checked) -> Result<(), Stopped> {
        let partner = self.settings.partner.clone();
        if !checked.missing.is_empty() {
            let count = checked.missing.len();
            warn!(%partner, count, "the partner lacks points of the mapping");
        }
        let blocks = checked.missing_blocks();
        if !blocks.is_empty() {
            warn!(%partner, ?blocks, "the partner does not list blocks the client needs");
        }
        self.tell(Event::Checked(checked)).await?;
        self.tell(Event::State(State::Active)).await?;
        let Connection {
            handle,
            mut reports,
            mut task,
        } = connection;
        let ended = loop {
            tokio::select! {
                () = self.events.closed() => {
                    let _ = handle.conclude().await;
                    return Err(Stopped);
                }
                // Reports are read once there are transfer sets.
                Some(_) = reports.recv() => {}
                ended = &mut task => break ended,
            }
        };
        let reason = match ended {
            Ok(Ok(())) => "the partner ended the association".to_owned(),
            Ok(Err(error)) => error.to_string(),
            Err(error) => error.to_string(),
        };
        info!(%partner, %reason, "the connection ended");
        self.tell(Event::Failed(reason)).await
    }

    /// Waits for a person.
    async fn locked(&mut self, refusal: Refusal) -> Result<(), Stopped> {
        warn!(partner = %self.settings.partner, %refusal, "the connection is locked");
        // A release from before the lock does not open it.
        while self.release.try_recv().is_ok() {}
        self.tell(Event::State(State::Locked)).await?;
        self.tell(Event::Alarm(refusal)).await?;
        let released = async {
            match self.release.recv().await {
                Some(()) => {}
                // Nobody can release it any more.
                None => std::future::pending().await,
            }
        };
        Self::unless_stopped(&self.events, released).await?;
        info!(partner = %self.settings.partner, "the lock was released");
        Ok(())
    }

    async fn run(mut self) -> Result<(), Stopped> {
        loop {
            match self.attempt().await? {
                Ok((connection, checked)) => self.hold(connection, checked).await?,
                Err(Attempt::Check(CheckError::Refused(refusal))) => {
                    self.locked(refusal).await?;
                    continue;
                }
                Err(error) => {
                    warn!(partner = %self.settings.partner, %error, "connecting failed");
                    self.tell(Event::Failed(error.to_string())).await?;
                }
            }
            self.tell(Event::State(State::Disconnected)).await?;
            Self::unless_stopped(&self.events, sleep(self.settings.retry)).await?;
        }
    }
}

/// Starts to keep the connection to a partner.
pub fn start<T: Transport>(transport: T, settings: Settings) -> Session {
    let (event_sender, events) = mpsc::channel(EVENTS);
    let (release, released) = mpsc::channel(1);
    let driver = Driver {
        transport,
        settings,
        events: event_sender,
        release: released,
    };
    let task = tokio::spawn(async move {
        let _ = driver.run().await;
    });
    Session {
        events,
        release,
        task,
    }
}
