//! One task per association. It owns the connection; callers hand it requests
//! over a bounded channel, and each waits for the answer to its own.
//!
//! The peer never holds more requests of ours than the two sides agreed on. A
//! request that was given up keeps its place until the late answer arrives, and
//! when every place is held that way the association ends. Further callers
//! wait. A request's time runs from when it is queued for sending.
//!
//! Sending never stops the task from receiving.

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
use tracing::{Instrument, warn};

use crate::MmsError;
use crate::identify::{self, Identity};
use crate::initiate::Negotiated;
use crate::link::Link;
use crate::name_list::NameListLimits;
use crate::partner;
use crate::pdu::{Pdu, Service};
use crate::report::{INFORMATION_REPORT, InformationReport, parse_report};

/// Longer settings mean the same as this, and do not overflow the clock.
const LONGEST: Duration = Duration::from_secs(30 * 24 * 3600);

/// How long closing the connection may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// While reports are being lost, how often that is logged.
const LOSS_LOG_INTERVAL: Duration = Duration::from_secs(10);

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
    /// Reports that may wait to be read. Further ones are lost, and counted.
    pub report_queue: usize,
    /// How far a list of names may go.
    pub name_list_limits: NameListLimits,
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
            name_list_limits: NameListLimits::default(),
        }
    }
}

type Answer = oneshot::Sender<Result<Service, MmsError>>;
type Done = oneshot::Sender<Result<(), MmsError>>;

struct Request {
    service: Service,
    answer: Answer,
}

/// The way to talk to the task of an association.
#[derive(Debug, Clone)]
pub struct Handle {
    requests: mpsc::Sender<Request>,
    /// Of its own, so that concluding does not wait behind queued requests.
    conclusions: mpsc::Sender<Done>,
    lost_reports: Arc<AtomicU64>,
    max_message: usize,
    name_list_limits: NameListLimits,
}

fn over() -> MmsError {
    MmsError::Ended("the connection is over".to_owned())
}

impl Handle {
    /// Sends a confirmed request and waits for the answer to it.
    pub async fn request(&self, service: Service) -> Result<Service, MmsError> {
        let asked = service.number;
        let (answer, received) = oneshot::channel();
        let request = Request { service, answer };
        self.requests.send(request).await.map_err(|_| over())?;
        let answered = received.await.unwrap_or_else(|_| Err(over()))?;
        // An answer to some other service must not pass for this one.
        if answered.number != asked {
            return Err(MmsError::Protocol(format!(
                "service {asked} was answered with service {}",
                answered.number
            )));
        }
        Ok(answered)
    }

    /// Ends the MMS association and releases the one below, after the requests
    /// that are open have been answered or given up. Requests that have not
    /// gone out yet fail.
    pub async fn conclude(&self) -> Result<(), MmsError> {
        let (done, received) = oneshot::channel();
        self.conclusions.send(done).await.map_err(|_| over())?;
        received.await.unwrap_or_else(|_| Err(over()))
    }

    /// The largest message the two sides agreed on.
    pub fn max_message(&self) -> usize {
        self.max_message
    }

    pub(crate) fn name_list_limits(&self) -> NameListLimits {
        self.name_list_limits
    }

    /// Reports that did not reach a reader.
    pub fn lost_reports(&self) -> u64 {
        self.lost_reports.load(Ordering::Relaxed)
    }
}

/// A running association.
#[derive(Debug)]
pub struct Connection {
    /// Dropping every handle concludes the association.
    pub handle: Handle,
    /// The information reports of the peer. One that finds no room here, or
    /// cannot be decoded, is counted in [`Handle::lost_reports`].
    pub reports: mpsc::Receiver<InformationReport>,
    /// Ends with the association: `Ok` after it was concluded or released.
    pub task: JoinHandle<Result<(), MmsError>>,
}

/// Starts the task that serves `link`.
pub fn spawn<S>(link: Link<S>, mut options: Options) -> Connection
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    options.request_timeout = options.request_timeout.min(LONGEST);
    options.keepalive = options.keepalive.min(LONGEST);
    let (request_sender, requests) = mpsc::channel(options.request_queue.max(1));
    let (conclusion_sender, conclusions) = mpsc::channel(1);
    let (report_sender, reports) = mpsc::channel(options.report_queue.max(1));
    let lost_reports = Arc::new(AtomicU64::new(0));
    let max_message = link.negotiated.max_message;
    let name_list_limits = options.name_list_limits;
    let actor = Actor {
        association: link.association,
        negotiated: link.negotiated,
        options,
        requests,
        conclusions,
        deserted: false,
        reports: report_sender,
        lost_reports: Arc::clone(&lost_reports),
        loss_logged: None,
        pending: HashMap::new(),
        last_invoke_id: 0,
        heard: Instant::now(),
        closing: None,
    };
    Connection {
        handle: Handle {
            requests: request_sender,
            conclusions: conclusion_sender,
            lost_reports,
            max_message,
            name_list_limits,
        },
        reports,
        // What it logs belongs to whoever opened the connection.
        task: tokio::spawn(actor.run().in_current_span()),
    }
}

/// Who waits for the answer to a request.
enum Waiting {
    Caller(Answer),
    /// Our own sign of life.
    Keepalive,
    /// Nobody any more. The request keeps its place until the answer arrives.
    Nobody {
        since: Instant,
    },
}

/// A request the peer holds.
struct Pending {
    sent: Instant,
    deadline: Instant,
    waiting: Waiting,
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

fn failed(why: &str) -> End {
    End::Failed(MmsError::Ended(why.to_owned()))
}

struct Actor<S> {
    association: Association<S>,
    negotiated: Negotiated,
    options: Options,
    requests: mpsc::Receiver<Request>,
    conclusions: mpsc::Receiver<Done>,
    /// Every handle is gone.
    deserted: bool,
    reports: mpsc::Sender<InformationReport>,
    lost_reports: Arc<AtomicU64>,
    /// When the last loss was logged.
    loss_logged: Option<Instant>,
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
            if let Waiting::Caller(answer) = pending.waiting {
                let _ = answer.send(Err(ended()));
            }
        }
        self.fail_queued(&reason);
        self.requests.close();
        self.fail_queued(&reason);
        let mut waiting = self.closing.take().map_or(Vec::new(), |c| c.waiting);
        self.conclusions.close();
        while let Ok(done) = self.conclusions.try_recv() {
            waiting.push(done);
        }
        for done in waiting {
            let _ = done.send(if result.is_ok() { Ok(()) } else { Err(ended()) });
        }

        if result.is_ok() {
            let _ = timeout(CLOSE_TIMEOUT, self.association.close()).await;
        } else {
            self.association.abort().await;
        }
        result
    }

    /// Fails the requests that have not gone out.
    fn fail_queued(&mut self, why: &str) {
        while let Ok(request) = self.requests.try_recv() {
            let _ = request.answer.send(Err(MmsError::Ended(why.to_owned())));
        }
    }

    async fn serve(&mut self) -> Result<std::convert::Infallible, End> {
        loop {
            let now = Instant::now();
            self.expire(now)?;
            self.conclude_if_drained()?;
            if self.keepalive_due().is_some_and(|due| due <= now) {
                self.send_request(identify::request(), Waiting::Keepalive)?;
            }

            let accepting = self.closing.is_none() && self.has_room();
            let wake = self.next_deadline(now);
            tokio::select! {
                request = self.requests.recv(), if accepting => match request {
                    // A caller that has given up is not worth a request.
                    Some(request) if request.answer.is_closed() => {}
                    Some(Request { service, answer }) => {
                        self.send_request(service, Waiting::Caller(answer))?;
                    }
                    // Nobody is left to ask anything.
                    None => self.start_closing(None),
                },
                done = self.conclusions.recv(), if !self.deserted => {
                    self.deserted = done.is_none();
                    self.start_closing(done);
                }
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
        let asking = self
            .pending
            .values()
            .any(|p| matches!(p.waiting, Waiting::Keepalive));
        (self.closing.is_none() && !asking && self.has_room())
            .then(|| self.heard + self.options.keepalive)
    }

    /// By when the association ends if no late answer frees a place.
    fn stuck_deadline(&self) -> Option<Instant> {
        if self.has_room() {
            return None;
        }
        let mut latest = None;
        for pending in self.pending.values() {
            let Waiting::Nobody { since } = pending.waiting else {
                return None;
            };
            latest = latest.max(Some(since));
        }
        latest.map(|since| since + self.options.request_timeout)
    }

    fn next_deadline(&self, now: Instant) -> Instant {
        self.pending
            .values()
            .filter(|p| !matches!(p.waiting, Waiting::Nobody { .. }))
            .map(|pending| pending.deadline)
            .chain(self.closing.as_ref().and_then(|c| c.deadline))
            .chain(self.keepalive_due())
            .chain(self.stuck_deadline())
            .min()
            // Nothing to wait for; look again some time.
            .unwrap_or(now + LONGEST)
    }

    /// Gives up what has waited too long.
    fn expire(&mut self, now: Instant) -> Result<(), End> {
        let heard = self.heard;
        let mut silent = false;
        for pending in self.pending.values_mut() {
            if pending.deadline > now || matches!(pending.waiting, Waiting::Nobody { .. }) {
                continue;
            }
            match std::mem::replace(&mut pending.waiting, Waiting::Nobody { since: now }) {
                Waiting::Caller(answer) => {
                    let _ = answer.send(Err(MmsError::Timeout));
                }
                // Anything heard since we asked is a sign of life too.
                Waiting::Keepalive => silent |= heard <= pending.sent,
                Waiting::Nobody { .. } => {}
            }
        }
        if silent {
            return Err(failed("no sign of life from the peer"));
        }
        if self
            .stuck_deadline()
            .is_some_and(|deadline| deadline <= now)
        {
            return Err(failed("the peer leaves every request unanswered"));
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

    /// Starts to conclude, or has `done` wait for the end already under way.
    fn start_closing(&mut self, done: Option<Done>) {
        match &mut self.closing {
            Some(closing) => closing.waiting.extend(done),
            None => {
                self.closing = Some(Closing {
                    stage: Stage::Draining,
                    deadline: None,
                    waiting: done.into_iter().collect(),
                });
                self.fail_queued("the association is being concluded");
            }
        }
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

    fn conclude_if_drained(&mut self) -> Result<(), End> {
        // Requests that were given up are not waited for.
        let drained = self
            .pending
            .values()
            .all(|p| matches!(p.waiting, Waiting::Nobody { .. }));
        if self.stage() == Some(Stage::Draining) && drained {
            self.send(&Pdu::ConcludeRequest)?;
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

    fn send(&mut self, pdu: &Pdu) -> Result<(), End> {
        self.queue(&pdu.encode())
    }

    /// Lines a message up. It goes out while we wait to receive.
    fn queue(&mut self, message: &[u8]) -> Result<(), End> {
        self.association.queue(message)?;
        // Room for everything we may have open and a few answers more. A peer
        // that asks and never reads must not fill our memory.
        let places = usize::from(self.negotiated.max_outstanding) + 4;
        if self.association.unsent() > places.saturating_mul(self.negotiated.max_message) {
            return Err(failed("the peer does not take our messages"));
        }
        Ok(())
    }

    fn send_request(&mut self, service: Service, waiting: Waiting) -> Result<(), End> {
        let invoke_id = self.next_invoke_id();
        let message = Pdu::ConfirmedRequest {
            invoke_id,
            modifiers: false,
            service,
        }
        .encode();
        if message.len() > self.negotiated.max_message {
            if let Waiting::Caller(answer) = waiting {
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
            waiting,
        };
        // Recorded first: if queueing fails, this caller hears of it too.
        self.pending.insert(invoke_id, pending);
        self.queue(&message)
    }

    /// Hands an answer to whoever waits for it.
    fn deliver(&mut self, invoke_id: u32, result: Result<Service, MmsError>) {
        match self.pending.remove(&invoke_id) {
            Some(Pending {
                waiting: Waiting::Caller(answer),
                ..
            }) => {
                let _ = answer.send(result);
            }
            Some(_) => {}
            None => warn!(invoke_id, "an answer to nothing we asked"),
        }
    }

    /// Counts a report that reaches nobody. A flood of them must not become a
    /// flood of log lines, which would hold up this task.
    fn lose_report(&mut self) {
        let lost = self.lost_reports.fetch_add(1, Ordering::Relaxed) + 1;
        if self
            .loss_logged
            .is_none_or(|logged| logged.elapsed() >= LOSS_LOG_INTERVAL)
        {
            self.loss_logged = Some(Instant::now());
            warn!(lost, "reports are being lost");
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
        // With our release out, nothing more can be sent or asked for.
        let releasing = self.stage() == Some(Stage::Releasing);

        let pdu = match Pdu::decode(&message) {
            Ok(pdu) => pdu,
            Err(error) => {
                warn!(%error, "a message we cannot read");
                if Pdu::is_unconfirmed(&message) {
                    self.lose_report();
                }
                if let Some(invoke_id) = Pdu::answered_id(&message) {
                    self.deliver(invoke_id, Err(error));
                }
                if let Some(reject) = partner::invalid(&message)
                    && !releasing
                {
                    self.send(&reject)?;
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
            // Decoded here, so that one that cannot be is counted too.
            Pdu::Unconfirmed(service) if service.number == INFORMATION_REPORT => {
                match parse_report(&service) {
                    Ok(report) => match self.reports.try_send(report) {
                        Ok(()) => {}
                        Err(TrySendError::Full(_) | TrySendError::Closed(_)) => self.lose_report(),
                    },
                    Err(error) => {
                        warn!(%error, "a report we cannot decode");
                        self.lose_report();
                    }
                }
            }
            Pdu::Unconfirmed(service) => {
                warn!(
                    service = service.number,
                    "an unconfirmed service we do not use"
                );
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
                if waiting.is_empty() || self.deserted {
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
            request if releasing => warn!(?request, "a request after the conclude"),
            request => {
                if let Some(answer) = partner::answer(&request, &self.options.identity) {
                    self.send(&answer)?;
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
