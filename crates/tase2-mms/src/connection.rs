//! One task per association. It owns the connection; callers hand it requests
//! over a bounded channel, and each waits for the answer to its own.
//!
//! The task never has more requests open than the two sides agreed on. Further
//! callers wait. A request's time runs from when it goes out.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tase2_osi::OsiError;
use tase2_osi::association::{Association, Received};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use tracing::warn;

use crate::MmsError;
use crate::identify::{self, Identity};
use crate::initiate::Negotiated;
use crate::link::Link;
use crate::partner;
use crate::pdu::{Pdu, Service};

#[derive(Debug, Clone)]
pub struct Options {
    /// How long a request may wait for its answer.
    pub request_timeout: Duration,
    /// Identify is sent when nothing has arrived for this long.
    pub keepalive: Duration,
    /// What we say when the peer asks who we are.
    pub identity: Identity,
    /// Requests that may wait to go out before callers have to wait to hand
    /// theirs over.
    pub request_queue: usize,
    /// Unconfirmed messages that may wait to be read. Further ones are lost,
    /// and counted.
    pub report_queue: usize,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(10),
            keepalive: Duration::from_secs(30),
            identity: Identity {
                vendor: "TieGate".to_owned(),
                model: "TieGate".to_owned(),
                revision: env!("CARGO_PKG_VERSION").to_owned(),
            },
            request_queue: 32,
            report_queue: 256,
        }
    }
}

type Answer = oneshot::Sender<Result<Service, MmsError>>;
type Done = oneshot::Sender<Result<(), MmsError>>;

enum Command {
    Request { service: Service, answer: Answer },
    Conclude { done: Done },
}

/// The way to talk to the task of an association.
#[derive(Debug, Clone)]
pub struct Handle {
    commands: mpsc::Sender<Command>,
    lost_reports: Arc<AtomicU64>,
}

fn over() -> MmsError {
    MmsError::Ended("the connection is over".to_owned())
}

impl Handle {
    /// Sends a confirmed request and waits for the answer to it.
    pub async fn request(&self, service: Service) -> Result<Service, MmsError> {
        let (answer, received) = oneshot::channel();
        let command = Command::Request { service, answer };
        self.commands.send(command).await.map_err(|_| over())?;
        received.await.unwrap_or_else(|_| Err(over()))
    }

    /// Ends the MMS association and releases the one below, after the requests
    /// that are open have been answered or given up.
    pub async fn conclude(&self) -> Result<(), MmsError> {
        let (done, received) = oneshot::channel();
        let command = Command::Conclude { done };
        self.commands.send(command).await.map_err(|_| over())?;
        received.await.unwrap_or_else(|_| Err(over()))
    }

    /// Unconfirmed messages dropped because nobody read them in time.
    pub fn lost_reports(&self) -> u64 {
        self.lost_reports.load(Ordering::Relaxed)
    }
}

/// A running association.
#[derive(Debug)]
pub struct Connection {
    /// Dropping every handle concludes the association.
    pub handle: Handle,
    /// What the peer sends without being asked, such as information reports.
    pub reports: mpsc::Receiver<Service>,
    /// Ends with the association: `Ok` after it was concluded or released.
    pub task: JoinHandle<Result<(), MmsError>>,
}

/// Starts the task that serves `link`.
pub fn spawn<S>(link: Link<S>, options: Options) -> Connection
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (command_sender, commands) = mpsc::channel(options.request_queue.max(1));
    let (report_sender, reports) = mpsc::channel(options.report_queue.max(1));
    let lost_reports = Arc::new(AtomicU64::new(0));
    let actor = Actor {
        association: link.association,
        negotiated: link.negotiated,
        options,
        commands,
        reports: report_sender,
        lost_reports: Arc::clone(&lost_reports),
        pending: HashMap::new(),
        last_invoke_id: 0,
        heard: Instant::now(),
        closing: None,
    };
    Connection {
        handle: Handle {
            commands: command_sender,
            lost_reports,
        },
        reports,
        task: tokio::spawn(actor.run()),
    }
}

/// A request that waits for its answer.
struct Pending {
    sent: Instant,
    deadline: Instant,
    /// `None` for our own sign of life.
    answer: Option<Answer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    /// We want to conclude, and wait for open requests first.
    Draining,
    /// Our conclude is out.
    Concluding,
    /// Concluded; our release is out.
    Releasing,
    /// The peer concluded; its release is expected.
    PeerConcluded,
}

struct Closing {
    stage: Stage,
    /// By when the peer has to take the next step.
    deadline: Option<Instant>,
    waiting: Vec<Done>,
}

/// Why the task stops.
enum End {
    Released,
    PeerAborted(String),
    Failed(MmsError),
}

impl From<MmsError> for End {
    fn from(error: MmsError) -> Self {
        End::Failed(error)
    }
}

impl From<OsiError> for End {
    fn from(error: OsiError) -> Self {
        End::Failed(error.into())
    }
}

struct Actor<S> {
    association: Association<S>,
    negotiated: Negotiated,
    options: Options,
    commands: mpsc::Receiver<Command>,
    reports: mpsc::Sender<Service>,
    lost_reports: Arc<AtomicU64>,
    pending: HashMap<u32, Pending>,
    last_invoke_id: u32,
    /// When the peer last said anything.
    heard: Instant,
    closing: Option<Closing>,
}

impl<S> Actor<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    async fn run(mut self) -> Result<(), MmsError> {
        let end = match self.serve().await {
            Ok(never) => match never {},
            Err(end) => end,
        };
        let result = match end {
            End::Released => Ok(()),
            End::PeerAborted(detail) => Err(MmsError::Ended(format!("the peer aborted: {detail}"))),
            End::Failed(error) => Err(error),
        };

        // Everyone who waits learns of it now.
        let reason = match &result {
            Ok(()) => "the association was released".to_owned(),
            Err(error) => error.to_string(),
        };
        let ended = || MmsError::Ended(reason.clone());
        for (_, pending) in self.pending.drain() {
            if let Some(answer) = pending.answer {
                let _ = answer.send(Err(ended()));
            }
        }
        let mut waiting = self.closing.take().map_or(Vec::new(), |c| c.waiting);
        self.commands.close();
        while let Ok(command) = self.commands.try_recv() {
            match command {
                Command::Request { answer, .. } => {
                    let _ = answer.send(Err(ended()));
                }
                Command::Conclude { done } => waiting.push(done),
            }
        }
        for done in waiting {
            let _ = done.send(if result.is_ok() { Ok(()) } else { Err(ended()) });
        }

        if result.is_ok() {
            self.association.close().await;
        } else {
            self.association.abort().await;
        }
        result
    }

    async fn serve(&mut self) -> Result<std::convert::Infallible, End> {
        loop {
            let now = Instant::now();
            self.expire(now)?;
            self.conclude_if_drained().await?;
            if self.keepalive_due().is_some_and(|due| due <= now) {
                self.send_request(identify::request(), None).await?;
            }

            let accepting = self.closing.is_none() && self.has_room();
            let wake = self.next_deadline(now);
            tokio::select! {
                command = self.commands.recv(), if accepting => match command {
                    Some(Command::Request { service, answer }) => {
                        // A caller that has given up is not worth a request.
                        if !answer.is_closed() {
                            self.send_request(service, Some(answer)).await?;
                        }
                    }
                    Some(Command::Conclude { done }) => self.start_closing(Some(done)),
                    // Nobody is left to ask anything.
                    None => self.start_closing(None),
                },
                received = self.association.recv() => self.received(received).await?,
                () = sleep_until(wake) => {}
            }
        }
    }

    fn has_room(&self) -> bool {
        self.pending.len() < usize::from(self.negotiated.max_outstanding)
    }

    /// When to ask for a sign of life, if that is possible at all right now.
    fn keepalive_due(&self) -> Option<Instant> {
        let asking = self.pending.values().any(|p| p.answer.is_none());
        (self.closing.is_none() && !asking && self.has_room())
            .then(|| self.heard + self.options.keepalive)
    }

    fn next_deadline(&self, now: Instant) -> Instant {
        self.pending
            .values()
            .map(|pending| pending.deadline)
            .chain(self.closing.as_ref().and_then(|c| c.deadline))
            .chain(self.keepalive_due())
            .min()
            // Nothing to wait for; look again some time.
            .unwrap_or(now + Duration::from_secs(3600))
    }

    /// Gives up what has waited too long.
    fn expire(&mut self, now: Instant) -> Result<(), End> {
        let due: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, pending)| pending.deadline <= now)
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let Some(pending) = self.pending.remove(&id) else {
                continue;
            };
            match pending.answer {
                Some(answer) => {
                    let _ = answer.send(Err(MmsError::Timeout));
                }
                // Anything heard since we asked is a sign of life too.
                None if self.heard > pending.sent => {}
                None => {
                    return Err(End::Failed(MmsError::Ended(
                        "no sign of life from the peer".to_owned(),
                    )));
                }
            }
        }
        if self
            .closing
            .as_ref()
            .and_then(|c| c.deadline)
            .is_some_and(|deadline| deadline <= now)
        {
            return Err(End::Failed(MmsError::Timeout));
        }
        Ok(())
    }

    fn start_closing(&mut self, done: Option<Done>) {
        self.closing = Some(Closing {
            stage: Stage::Draining,
            deadline: None,
            waiting: done.into_iter().collect(),
        });
    }

    /// Moves on to `stage`, in which the peer has the next step.
    fn expect(&mut self, stage: Stage) {
        let deadline = Some(Instant::now() + self.options.request_timeout);
        match &mut self.closing {
            Some(closing) => {
                closing.stage = stage;
                closing.deadline = deadline;
            }
            None => {
                self.closing = Some(Closing {
                    stage,
                    deadline,
                    waiting: Vec::new(),
                });
            }
        }
    }

    fn stage(&self) -> Option<Stage> {
        self.closing.as_ref().map(|c| c.stage)
    }

    async fn conclude_if_drained(&mut self) -> Result<(), End> {
        // Requests that come in while we drain stay queued, so this ends.
        let drained = self.pending.values().all(|p| p.answer.is_none());
        if self.stage() == Some(Stage::Draining) && drained {
            self.send(&Pdu::ConcludeRequest).await?;
            self.expect(Stage::Concluding);
        }
        Ok(())
    }

    fn next_invoke_id(&mut self) -> u32 {
        // At most a handful of ids are taken, so this finds one.
        loop {
            self.last_invoke_id = self.last_invoke_id.wrapping_add(1);
            if !self.pending.contains_key(&self.last_invoke_id) {
                return self.last_invoke_id;
            }
        }
    }

    async fn send(&mut self, pdu: &Pdu) -> Result<(), End> {
        self.send_bytes(&pdu.encode()).await
    }

    /// A peer that stops reading must not hold us here forever.
    async fn send_bytes(&mut self, message: &[u8]) -> Result<(), End> {
        timeout(self.options.request_timeout, self.association.send(message))
            .await
            .map_err(|_| MmsError::Timeout)??;
        Ok(())
    }

    async fn send_request(&mut self, service: Service, answer: Option<Answer>) -> Result<(), End> {
        let invoke_id = self.next_invoke_id();
        let message = Pdu::ConfirmedRequest {
            invoke_id,
            modifiers: false,
            service,
        }
        .encode();
        if message.len() > self.negotiated.max_message {
            if let Some(answer) = answer {
                let _ = answer.send(Err(MmsError::Protocol(format!(
                    "a request of {} bytes is more than the {} agreed",
                    message.len(),
                    self.negotiated.max_message
                ))));
            }
            return Ok(());
        }
        let sent = Instant::now();
        let pending = Pending {
            sent,
            deadline: sent + self.options.request_timeout,
            answer,
        };
        // Recorded first: if sending fails, this caller hears of it too.
        self.pending.insert(invoke_id, pending);
        self.send_bytes(&message).await
    }

    /// Hands an answer to whoever waits for it.
    fn deliver(&mut self, invoke_id: u32, result: Result<Service, MmsError>) {
        match self.pending.remove(&invoke_id) {
            Some(pending) => {
                if let Some(answer) = pending.answer {
                    let _ = answer.send(result);
                }
            }
            // Never asked, or given up already.
            None => warn!(invoke_id, "an answer nobody waits for"),
        }
    }

    async fn received(&mut self, received: Result<Received, OsiError>) -> Result<(), End> {
        let concluded = matches!(self.stage(), Some(Stage::Releasing | Stage::PeerConcluded));
        let message = match received {
            Ok(Received::Data(message)) => message,
            Ok(Received::ReleaseRequest) => {
                timeout(
                    self.options.request_timeout,
                    self.association.release_response(),
                )
                .await
                .map_err(|_| MmsError::Timeout)??;
                return Err(End::Released);
            }
            Ok(Received::ReleaseResponse) if self.stage() == Some(Stage::Releasing) => {
                return Err(End::Released);
            }
            Ok(Received::ReleaseResponse) => {
                return Err(End::Failed(MmsError::Protocol(
                    "a release we did not ask for was confirmed".to_owned(),
                )));
            }
            Ok(Received::Abort { detail }) => return Err(End::PeerAborted(detail)),
            // Some close the connection instead of releasing.
            Err(OsiError::Closed) if concluded => return Err(End::Released),
            Err(error) => return Err(error.into()),
        };
        self.heard = Instant::now();

        let pdu = match Pdu::decode(&message) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "a message we cannot read");
                if let Some(reject) = partner::invalid(&message) {
                    self.send(&reject).await?;
                }
                return Ok(());
            }
        };
        match pdu {
            Pdu::ConfirmedResponse { invoke_id, service } => self.deliver(invoke_id, Ok(service)),
            Pdu::ConfirmedError { invoke_id, error } => {
                self.deliver(invoke_id, Err(MmsError::Service(error)));
            }
            // Kinds 2 and 3 reject what we sent as an answer: the id is theirs.
            Pdu::Reject {
                invoke_id: Some(invoke_id),
                reason,
            } if !matches!(reason.kind, 2 | 3) => {
                self.deliver(invoke_id, Err(MmsError::Rejected(reason)));
            }
            Pdu::Reject { reason, .. } => warn!(%reason, "the peer rejected a message of ours"),
            Pdu::Unconfirmed(service) => {
                if let Err(TrySendError::Full(_)) = self.reports.try_send(service) {
                    let lost = self.lost_reports.fetch_add(1, Ordering::Relaxed) + 1;
                    warn!(lost, "a report was lost: nobody read the ones before");
                }
            }
            Pdu::ConcludeResponse if self.stage() == Some(Stage::Concluding) => {
                timeout(
                    self.options.request_timeout,
                    self.association.release_request(),
                )
                .await
                .map_err(|_| MmsError::Timeout)??;
                self.expect(Stage::Releasing);
            }
            Pdu::ConcludeError(error) if self.stage() == Some(Stage::Concluding) => {
                let waiting = self.closing.take().map_or(Vec::new(), |c| c.waiting);
                if waiting.is_empty() {
                    // Nobody is left to go on with the association.
                    return Err(End::Failed(MmsError::Service(error)));
                }
                for done in waiting {
                    let _ = done.send(Err(MmsError::Service(error)));
                }
            }
            Pdu::ConcludeResponse
            | Pdu::ConcludeError(_)
            | Pdu::InitiateResponse(_)
            | Pdu::InitiateError(_) => warn!("a message that does not fit here"),
            request => {
                if let Some(answer) = partner::answer(&request, &self.options.identity) {
                    self.send(&answer).await?;
                }
                if request == Pdu::ConcludeRequest
                    && matches!(self.stage(), None | Some(Stage::Draining))
                {
                    self.expect(Stage::PeerConcluded);
                }
            }
        }
        Ok(())
    }
}
