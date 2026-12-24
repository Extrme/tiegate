//! The plain TCP connections to a partner: we dial, or we wait to be called.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::{sleep, timeout};

use crate::session::Transport;

/// How many callers may be silent at once; the one that has waited longest
/// makes way for a new one.
const SILENT: usize = 16;

/// Connects to the partner.
#[derive(Debug)]
pub struct Dial {
    /// Host and port.
    pub address: String,
    pub timeout: Duration,
}

impl Transport for Dial {
    type Stream = TcpStream;

    async fn open(&mut self) -> io::Result<TcpStream> {
        let connecting = TcpStream::connect(self.address.as_str());
        let Ok(stream) = timeout(self.timeout, connecting).await else {
            let seconds = self.timeout.as_secs();
            let reason = format!("{} did not answer within {seconds} s", self.address);
            return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
        };
        let stream = stream?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }
}

/// The last caller that has said something and has not been taken yet.
#[derive(Debug, Default)]
struct Latest {
    call: Mutex<Option<io::Result<TcpStream>>>,
    came: Notify,
}

impl Latest {
    /// A call that still waits here is hung up.
    fn put(&self, call: io::Result<TcpStream>) {
        *self.call.lock().unwrap_or_else(PoisonError::into_inner) = Some(call);
        self.came.notify_one();
    }

    async fn take(&self) -> io::Result<TcpStream> {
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

/// The caller once it has sent something; `None` for one that hangs up first.
async fn speaks(stream: TcpStream) -> Option<TcpStream> {
    let mut first = [0];
    match stream.peek(&mut first).await {
        Ok(1..) => Some(stream),
        _ => None,
    }
}

/// Takes every call as it comes.
async fn answer(listener: TcpListener, latest: Arc<Latest>) {
    let mut listening = JoinSet::new();
    // Oldest first; some may have spoken or gone by now.
    let mut silent: VecDeque<AbortHandle> = VecDeque::new();
    loop {
        tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => {
                    silent.retain(|caller| !caller.is_finished());
                    if silent.len() >= SILENT
                        && let Some(oldest) = silent.pop_front()
                    {
                        oldest.abort();
                    }
                    silent.push_back(listening.spawn(speaks(stream)));
                }
                Err(error) => {
                    latest.put(Err(error));
                    // Such as no file descriptor left: not at once again.
                    sleep(Duration::from_secs(1)).await;
                }
            },
            Some(spoke) = listening.join_next() => {
                if let Ok(Some(stream)) = spoke {
                    latest.put(Ok(stream));
                }
            }
        }
    }
}

/// Waits for the partner to connect and to ask for the association.
///
/// It listens all the time, not only while the session wants a connection, and
/// keeps the latest caller that has sent something. So a call the partner has
/// given up, or one that says nothing, is not in the way of a later one.
#[derive(Debug)]
pub struct Listen {
    latest: Arc<Latest>,
    /// Ends with this.
    _answering: JoinSet<()>,
}

impl Listen {
    /// The listener stays open for as long as this lives. Needs a Tokio
    /// runtime.
    pub fn new(listener: TcpListener) -> Self {
        let latest = Arc::new(Latest::default());
        let mut answering = JoinSet::new();
        answering.spawn(answer(listener, Arc::clone(&latest)));
        Self {
            latest,
            _answering: answering,
        }
    }
}

impl Transport for Listen {
    type Stream = TcpStream;

    async fn open(&mut self) -> io::Result<TcpStream> {
        let stream = self.latest.take().await?;
        stream.set_nodelay(true)?;
        Ok(stream)
    }

    fn called_by_partner(&self) -> bool {
        true
    }
}
