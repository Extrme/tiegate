//! The TCP connections to a partner: we dial, or we wait to be called. With TLS
//! on them unless the configuration says otherwise.

use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};
use tracing::{debug, warn};

use crate::session::Transport;
use crate::tls::{Stream, Tls};

/// How many callers may be silent at once; the one that has waited longest
/// makes way for a new one.
const SILENT: usize = 16;

/// Refused callers are warned about this often at most; anyone who reaches the
/// port can cause one.
const WARN_EVERY: Duration = Duration::from_secs(10);

/// Connects to the partner.
#[derive(Debug)]
pub struct Dial {
    /// Host and port. With TLS the partner's certificate has to name the host.
    pub address: String,
    /// For the TCP connection; the TLS handshake has its own limit.
    pub timeout: Duration,
    /// `None` only where the configuration switches TLS off.
    pub tls: Option<Tls>,
}

impl Transport for Dial {
    type Stream = Stream;

    async fn open(&mut self) -> io::Result<Stream> {
        let connecting = TcpStream::connect(self.address.as_str());
        let Ok(stream) = timeout(self.timeout, connecting).await else {
            let seconds = self.timeout.as_secs();
            let reason = format!("{} did not answer within {seconds} s", self.address);
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
        };
        let stream = stream?;
        stream.set_nodelay(true)?;
        match &self.tls {
            Some(tls) => tls.connect(stream, &self.address).await,
            None => Ok(Stream::Plain(stream)),
        }
    }
}

/// The last caller that has proved itself and has not been taken yet.
#[derive(Debug, Default)]
struct Latest {
    call: Mutex<Option<io::Result<Stream>>>,
    came: Notify,
}

impl Latest {
    /// A call that still waits here is hung up.
    fn put(&self, call: io::Result<Stream>) {
        *self.call.lock().unwrap_or_else(PoisonError::into_inner) = Some(call);
        self.came.notify_one();
    }

    async fn take(&self) -> io::Result<Stream> {
        loop {
            let call = self.call.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(call) = { call }.take() {
                return call;
            }
            // A call put in since leaves a permit behind.
            self.came.notified().await;
        }
    }
}

/// A caller once it has proved itself: with TLS by a certificate we accept,
/// without it by sending something. `None` for one that hangs up first without
/// TLS.
async fn proves(stream: TcpStream, tls: Option<Tls>) -> Option<io::Result<Stream>> {
    // Refused by a caller already gone only.
    let _ = stream.set_nodelay(true);
    if let Some(tls) = tls {
        return Some(tls.accept(stream).await);
    }
    let mut first = [0];
    match stream.peek(&mut first).await {
        Ok(1..) => Some(Ok(Stream::Plain(stream))),
        _ => None,
    }
}

/// Says why callers are turned away, without letting them fill the log.
#[derive(Default)]
struct Refusals {
    last: Option<Instant>,
    unsaid: u64,
}

impl Refusals {
    fn note(&mut self, from: SocketAddr, error: &io::Error) {
        if self.last.is_some_and(|last| last.elapsed() < WARN_EVERY) {
            self.unsaid += 1;
            debug!(%from, %error, "a caller was refused");
            return;
        }
        let others = std::mem::take(&mut self.unsaid);
        warn!(%from, %error, others, "a caller was refused");
        self.last = Some(Instant::now());
    }
}

/// Takes every call as it comes.
async fn answer(listener: TcpListener, latest: Arc<Latest>, tls: Option<Tls>) {
    let mut listening = JoinSet::new();
    // Oldest first; some may have proved themselves or gone by now.
    let mut waiting: VecDeque<AbortHandle> = VecDeque::new();
    let mut refusals = Refusals::default();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, from)) => {
                    waiting.retain(|caller| !caller.is_finished());
                    if waiting.len() >= SILENT
                        && let Some(oldest) = waiting.pop_front()
                    {
                        oldest.abort();
                    }
                    let proving = proves(stream, tls.clone());
                    waiting.push_back(listening.spawn(async move { (from, proving.await) }));
                }
                Err(error) => {
                    latest.put(Err(error));
                    // Such as no file descriptor left: not at once again.
                    sleep(Duration::from_secs(1)).await;
                }
            },
            Some(proved) = listening.join_next() => {
                match proved {
                    Ok((_, Some(Ok(stream)))) => latest.put(Ok(stream)),
                    Ok((from, Some(Err(error)))) => refusals.note(from, &error),
                    _ => {}
                }
            }
        }
    }
}

/// Waits for the partner to connect and to ask for the association.
///
/// It listens all the time, not only while the session wants a connection, and
/// keeps the latest caller that has proved itself. So a call the partner has
/// given up, or one that says nothing, is not in the way of a later one.
#[derive(Debug)]
pub struct Listen {
    latest: Arc<Latest>,
    /// Ends with this.
    _answering: JoinSet<()>,
}

impl Listen {
    /// The listener stays open for as long as this lives. Without `tls`, only
    /// where the configuration switches it off, anyone who reaches the port can
    /// call. Needs a Tokio runtime.
    pub fn new(listener: TcpListener, tls: Option<Tls>) -> Self {
        let latest = Arc::new(Latest::default());
        let mut answering = JoinSet::new();
        answering.spawn(answer(listener, Arc::clone(&latest), tls));
        Self {
            latest,
            _answering: answering,
        }
    }
}

impl Transport for Listen {
    type Stream = Stream;

    async fn open(&mut self) -> io::Result<Stream> {
        self.latest.take().await
    }

    fn called_by_partner(&self) -> bool {
        true
    }
}
