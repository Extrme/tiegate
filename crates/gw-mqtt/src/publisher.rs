//! Publishes one partner: its points as the process image has them, and the
//! state of its connection. A hanging broker holds up nothing but this.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use gw_core::image::{Availability, PointState, ProcessImage, Subscription};
use gw_core::point::PointId;
use gw_core::status::{PartnerStatus, Status};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{error, warn};

use crate::encoding::{Encoding, Message};
use crate::link::{Closed, Delivery, Link, Receipt};

/// How many further changes of state points wait while the broker does not
/// take them.
const WAITING: usize = 10_000;
/// How many messages may be on their way without an answer of the broker.
const UNANSWERED: usize = 1_000;
/// How long the broker may take to confirm that the gateway is going.
const LEAVING: Duration = Duration::from_secs(5);
/// While the broker refuses messages, how often that is logged.
const LOG_INTERVAL: Duration = Duration::from_secs(10);

/// The number the next message gets, over all partners.
pub type Sequence = Arc<AtomicU64>;

/// A running publisher of one partner.
#[derive(Debug)]
pub struct Publisher {
    stop: watch::Sender<bool>,
    refused: Arc<AtomicU64>,
    task: JoinHandle<()>,
}

impl Publisher {
    /// Publishes the points of `status`'s partner among `points` over `link`,
    /// which was made with [`Encoding::offline`] of that partner as last will.
    ///
    /// On every connection, the state of the partner connection is sent first,
    /// then what changed while there was none, as history, then the latest of
    /// every point, so that the broker retains them; then every change.
    pub fn start(
        image: &Arc<ProcessImage>,
        points: impl IntoIterator<Item = PointId>,
        status: &PartnerStatus,
        link: impl Link,
        encoding: Arc<dyn Encoding>,
        sequence: Sequence,
    ) -> Self {
        let partner = status.partner().to_owned();
        let points: Vec<_> = points
            .into_iter()
            .filter(|point| point.partner() == partner)
            .collect();
        let (stop, stopped) = watch::channel(false);
        let refused = Arc::new(AtomicU64::new(0));
        let name = format!("mqtt {partner}");
        let worker = Worker {
            subscription: image.subscribe_partner(&name, &partner, WAITING),
            image: Arc::clone(image),
            points,
            status: status.clone(),
            encoding,
            sequence,
            refused: Arc::clone(&refused),
            stopped,
        };
        let task = tokio::spawn(worker.run(link));
        Self {
            stop,
            refused,
            task,
        }
    }

    /// How many messages the broker has refused.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// Says that the gateway is going and takes leave of the broker.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        if let Err(error) = self.task.await {
            error!(%error, "the MQTT publisher has failed");
        }
    }
}

struct Worker {
    image: Arc<ProcessImage>,
    subscription: Subscription,
    points: Vec<PointId>,
    status: PartnerStatus,
    encoding: Arc<dyn Encoding>,
    sequence: Sequence,
    refused: Arc<AtomicU64>,
    stopped: watch::Receiver<bool>,
}

/// What there is to send next.
enum Next {
    Status,
    /// A change that waited for a connection.
    Late(PointState),
    /// What a point is, for a new connection.
    Snapshot(PointState),
    Change(PointState),
}

/// Counts what the broker refuses.
async fn answers(
    mut receipts: mpsc::Receiver<Receipt>,
    partner: Arc<str>,
    refused: Arc<AtomicU64>,
) {
    let mut logged: Option<Instant> = None;
    while let Some(receipt) = receipts.recv().await {
        let Delivery::Refused(why) = receipt.await else {
            continue;
        };
        let count = refused.fetch_add(1, Ordering::Relaxed) + 1;
        if logged.is_none_or(|last| last.elapsed() >= LOG_INTERVAL) {
            logged = Some(Instant::now());
            error!(
                partner = &*partner,
                refused = count,
                why,
                "the broker refuses messages: they are lost"
            );
        }
    }
}

impl Worker {
    async fn run(mut self, link: impl Link) {
        let mut connection = link.connection();
        let mut statuses = self.status.follow();
        let (receipts, unanswered) = mpsc::channel(UNANSWERED);
        let answering = tokio::spawn(answers(
            unanswered,
            self.status.partner().into(),
            Arc::clone(&self.refused),
        ));
        // The connection that has been told everything.
        let mut told = None;
        // Changes that could not be sent when their connection ended.
        let mut held = VecDeque::new();
        // How many of the waiting changes are older than the connection.
        let mut late = 0;
        // The points still to be sent to a new connection.
        let mut snapshot = 0..0;
        // So that the status, however often it changes, leaves room for the
        // points.
        let mut after_status = false;
        loop {
            if *self.stopped.borrow() {
                break;
            }
            let current = *connection.borrow_and_update();
            if current.is_none() {
                // The changes wait in the subscription.
                tokio::select! {
                    _ = self.stopped.changed() => break,
                    changed = connection.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => break,
                    },
                }
            }
            if told != current {
                told = current;
                late = self.subscription.overload().waiting;
                snapshot = 0..self.points.len();
                statuses.mark_changed();
                // The status goes first: a reader learns how far to trust the
                // rest.
                after_status = false;
            }
            let status_waits = statuses.has_changed().unwrap_or(false);
            let next = if status_waits && !after_status {
                statuses.borrow_and_update();
                Next::Status
            } else if let Some(state) = held.pop_front() {
                Next::Late(state)
            } else if late > 0 {
                late -= 1;
                match self.subscription.try_recv() {
                    // Nothing happened to a point that still waits.
                    Some(state) if state.availability != Availability::Waiting => Next::Late(state),
                    _ => continue,
                }
            } else if let Some(number) = snapshot.next() {
                let point = &self.points[number];
                // What waits for the point is newer, and will say it all.
                match self.image.get(point) {
                    Some(state) if !self.subscription.waits_for(point) => Next::Snapshot(state),
                    _ => continue,
                }
            } else if let Some(state) = self.subscription.try_recv() {
                Next::Change(state)
            } else if status_waits {
                statuses.borrow_and_update();
                Next::Status
            } else {
                // In this order: a change of the connection is seen first.
                tokio::select! {
                    biased;
                    _ = self.stopped.changed() => break,
                    changed = connection.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => break,
                    },
                    Ok(()) = statuses.changed() => {
                        statuses.borrow_and_update();
                        Next::Status
                    }
                    state = self.subscription.recv() => match state {
                        Some(state) => Next::Change(state),
                        None => break,
                    },
                }
            };
            after_status = matches!(next, Next::Status);
            let message = self.message(&next);
            let send = async {
                let receipt = link.publish(message).await?;
                receipts.send(receipt).await.map_err(|_| Closed)
            };
            tokio::select! {
                biased;
                _ = self.stopped.changed() => break,
                changed = connection.changed() => match changed {
                    // What a new connection is told anyway is not kept.
                    Ok(()) => match next {
                        Next::Late(state) | Next::Change(state) => held.push_back(state),
                        Next::Status | Next::Snapshot(_) => {}
                    },
                    Err(_) => break,
                },
                sent = send => {
                    if sent.is_err() {
                        error!("the link to the broker is closed");
                        break;
                    }
                }
            }
        }
        self.leave(link).await;
        drop(receipts);
        // With the link gone, every answer is in or never will be.
        let _ = timeout(LEAVING, answering).await;
    }

    fn message(&self, next: &Next) -> Message {
        let (state, history) = match next {
            Next::Status => {
                let status: Status = self.status.get();
                return self.encoding.status(self.status.partner(), &status);
            }
            Next::Late(state) => (state, true),
            Next::Snapshot(state) | Next::Change(state) => (state, false),
        };
        // Numbered when it is sent, so that the numbers grow on the way out.
        let number = self.sequence.fetch_add(1, Ordering::Relaxed);
        self.encoding.point(state, number, history)
    }

    /// A broker sends out no last will for who takes leave, so it has to be
    /// told. Unless it confirms that it was, the connection is just dropped,
    /// and the last will says it.
    async fn leave(&self, link: impl Link) {
        if link.connection().borrow().is_none() {
            return;
        }
        let gone = self.encoding.offline(self.status.partner());
        let told = async {
            match link.publish(gone).await {
                Ok(receipt) => receipt.await,
                Err(_) => Delivery::Unknown,
            }
        };
        if timeout(LEAVING, told).await == Ok(Delivery::Confirmed) {
            link.close().await;
        } else {
            warn!("the broker did not confirm that the gateway is going");
        }
    }
}
