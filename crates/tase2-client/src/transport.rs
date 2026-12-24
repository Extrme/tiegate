//! The TCP connections to a partner: we dial, or we wait to be called. With TLS
//! on them unless the configuration says otherwise.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

pub use tase2_osi::capture::Ring;
use tase2_osi::capture::{Direction, Recording, Tap};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{Instant, sleep, timeout};
use tracing::{Instrument, debug, warn};

use crate::session::Transport;
use crate::tls::{Replaced, Stream, Tls};

/// How many callers may be proving themselves at once. For a new one, the
/// longest waiting of the address that has the most of them makes way, so that
/// whoever floods the port mostly pushes out their own.
const WAITING: usize = 64;

/// An address whose callers are turned away is warned about this often at most,
/// and no more than [`WARNED`] addresses in that time; anyone who reaches the
/// port can cause it.
const WARN_EVERY: Duration = Duration::from_secs(10);
const WARNED: usize = 16;

/// Connects to the partner.
#[derive(Debug)]
pub struct Dial {
    /// Host and port. With TLS the partner's certificate has to name the host.
    pub address: String,
    /// For the TCP connection; the TLS handshake has its own limit.
    pub timeout: Duration,
    /// `None` only where the configuration switches TLS off.
    pub tls: Option<Tls>,
    /// Of the stream last opened.
    replaced: Replaced,
}

impl Dial {
    pub fn new(address: String, timeout: Duration, tls: Option<Tls>) -> Self {
        Self {
            address,
            timeout,
            tls,
            replaced: Replaced::never(),
        }
    }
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
        let stream = match &self.tls {
            Some(tls) => tls.connect(stream, &self.address).await?,
            None => Stream::Plain(stream),
        };
        self.replaced = stream.replaced();
        Ok(stream)
    }

    fn replaced(&self) -> Replaced {
        self.replaced.clone()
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
                // One proved by certificates since replaced has to call again.
                let old = matches!(&call, Ok(stream) if stream.replaced().is_now());
                if !old {
                    return call;
                }
            }
            // A call put in since leaves a permit behind.
            self.came.notified().await;
        }
    }
}

/// A caller once it has proved itself: by sending something, with TLS after
/// showing a certificate we accept. `None` for one that hangs up first without
/// TLS.
async fn proves(stream: TcpStream, tls: Option<Tls>) -> Option<io::Result<Stream>> {
    // Refused by a caller already gone only.
    let _ = stream.set_nodelay(true);
    if let Some(tls) = tls {
        return Some(tls.accept_speaking(stream).await);
    }
    let mut first = [0];
    match stream.peek(&mut first).await {
        Ok(1..) => Some(Ok(Stream::Plain(stream))),
        _ => None,
    }
}

/// The callers proving themselves, oldest first; some may have done so or gone
/// by now.
#[derive(Default)]
struct Waiting(VecDeque<(SocketAddr, AbortHandle)>);

impl Waiting {
    /// Hangs a caller up if there is no room for another, and says which.
    fn make_room(&mut self) -> Option<SocketAddr> {
        self.0.retain(|(_, caller)| !caller.is_finished());
        if self.0.len() < WAITING {
            return None;
        }
        let mut callers: HashMap<IpAddr, usize> = HashMap::new();
        for (from, _) in &self.0 {
            *callers.entry(from.ip()).or_default() += 1;
        }
        let most = callers.values().copied().max()?;
        let has_most = |(from, _): &(SocketAddr, _)| callers.get(&from.ip()) == Some(&most);
        let at = self.0.iter().position(has_most)?;
        let (from, caller) = self.0.remove(at)?;
        caller.abort();
        Some(from)
    }
}

/// Says why callers are turned away, without letting them fill the log.
#[derive(Default)]
struct Refusals {
    /// The addresses warned about lately, oldest first.
    warned: VecDeque<(IpAddr, Instant)>,
    unsaid: u64,
}

impl Refusals {
    fn note(&mut self, from: SocketAddr, reason: &dyn fmt::Display) {
        self.warned.retain(|(_, at)| at.elapsed() < WARN_EVERY);
        let lately = self.warned.iter().any(|(ip, _)| *ip == from.ip());
        if lately || self.warned.len() >= WARNED {
            self.unsaid += 1;
            debug!(%from, %reason, "a caller was refused");
            return;
        }
        let others = std::mem::take(&mut self.unsaid);
        warn!(%from, %reason, others, "a caller was refused");
        self.warned.push_back((from.ip(), Instant::now()));
    }
}

/// Takes every call as it comes.
async fn answer(listener: TcpListener, latest: Arc<Latest>, tls: Option<Tls>) {
    let mut listening = JoinSet::new();
    let mut waiting = Waiting::default();
    let mut refusals = Refusals::default();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, from)) => {
                    if let Some(oldest) = waiting.make_room() {
                        refusals.note(oldest, &"too many callers at once");
                    }
                    let proving = proves(stream, tls.clone());
                    let handle = listening.spawn(async move { (from, proving.await) });
                    waiting.0.push_back((from, handle));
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
    /// Of the stream last opened.
    replaced: Replaced,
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
        let answer = answer(listener, Arc::clone(&latest), tls);
        answering.spawn(answer.in_current_span());
        Self {
            latest,
            replaced: Replaced::never(),
            _answering: answering,
        }
    }
}

impl Transport for Listen {
    type Stream = Stream;

    async fn open(&mut self) -> io::Result<Stream> {
        let stream = self.latest.take().await?;
        self.replaced = stream.replaced();
        Ok(stream)
    }

    fn called_by_partner(&self) -> bool {
        true
    }

    fn replaced(&self) -> Replaced {
        self.replaced.clone()
    }
}

/// Another transport, with what its streams carry kept in a [`Ring`]: above
/// TLS, so that it can be read.
#[derive(Debug)]
pub struct Recorded<T> {
    transport: T,
    /// `None` where nothing is to be kept.
    ring: Option<Ring>,
}

impl<T> Recorded<T> {
    pub fn new(transport: T, ring: Option<Ring>) -> Self {
        Self { transport, ring }
    }
}

impl<T: Transport> Transport for Recorded<T> {
    type Stream = Tap<T::Stream, Option<Recording>>;

    async fn open(&mut self) -> io::Result<Self::Stream> {
        let stream = self.transport.open().await?;
        let outgoing = match self.transport.called_by_partner() {
            true => Direction::FromResponder,
            false => Direction::FromInitiator,
        };
        let recording = self.ring.as_ref().map(Ring::connection);
        Ok(Tap::new(stream, recording, outgoing))
    }

    fn called_by_partner(&self) -> bool {
        self.transport.called_by_partner()
    }

    fn replaced(&self) -> Replaced {
        self.transport.replaced()
    }
}
