//! Publishes one partner: its points as the process image has them, and the
//! state of its connection. A hanging broker holds up nothing but this.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gw_core::image::{PointState, ProcessImage, Subscription};
use gw_core::point::PointId;
use gw_core::status::{PartnerStatus, Status};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tracing::{error, warn};

use crate::encoding::{Encoding, Message};
use crate::link::Link;

/// How many further changes of state points wait while the broker does not
/// take them.
const WAITING: usize = 10_000;
/// How long the broker may take to confirm that the gateway is going.
const LEAVING: Duration = Duration::from_secs(5);

/// The number the next message gets, over all partners.
pub type Sequence = Arc<AtomicU64>;

/// A running publisher of one partner.
#[derive(Debug)]
pub struct Publisher {
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl Publisher {
    /// Publishes the points of `status`'s partner among `points` over `link`,
    /// which was made with [`Encoding::offline`] of that partner as last will.
    ///
    /// On every connection, the state of the partner connection and the latest
    /// of every point are sent first, so that the broker retains them; then
    /// every change.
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
        let worker = Worker {
            subscription: image.subscribe(&format!("mqtt {partner}"), WAITING),
            image: Arc::clone(image),
            points,
            status: status.clone(),
            encoding,
            sequence,
            stopped,
        };
        let task = tokio::spawn(worker.run(link));
        Self { stop, task }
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
    stopped: watch::Receiver<bool>,
}

/// What there is to send next.
enum Next {
    Status,
    Point(PointState),
}

impl Worker {
    async fn run(mut self, link: impl Link) {
        let mut connection = link.connection();
        let mut statuses = self.status.follow();
        // The connection that has been told everything.
        let mut told = None;
        // What could not be sent when its connection ended.
        let mut held: Option<Next> = None;
        // The points still to be sent to a new connection.
        let mut snapshot = 0..0;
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
                snapshot = 0..self.points.len();
                statuses.mark_changed();
            }
            // The status goes first: a reader learns how far to trust the rest.
            let next = if statuses.has_changed().unwrap_or(false) {
                statuses.borrow_and_update();
                Next::Status
            } else if let Some(next) = held.take() {
                next
            } else if let Some(number) = snapshot.next() {
                match self.image.get(&self.points[number]) {
                    Some(state) => Next::Point(state),
                    None => continue,
                }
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
                        Some(state) if state.point.partner() == self.status.partner() => {
                            Next::Point(state)
                        }
                        Some(_) => continue,
                        None => break,
                    },
                }
            };
            let Some(message) = self.message(&next) else {
                continue;
            };
            tokio::select! {
                biased;
                _ = self.stopped.changed() => break,
                changed = connection.changed() => match changed {
                    Ok(()) => held = Some(next),
                    Err(_) => break,
                },
                sent = link.publish(message) => {
                    if sent.is_err() {
                        error!("the link to the broker is closed");
                        break;
                    }
                }
            }
        }
        self.leave(link).await;
    }

    /// Numbered when it is sent, so that the numbers grow on the way out.
    fn message(&self, next: &Next) -> Option<Message> {
        match next {
            Next::Status => {
                let status: Status = self.status.get();
                Some(self.encoding.status(self.status.partner(), &status))
            }
            Next::Point(state) => {
                let number = self.sequence.load(Ordering::Relaxed);
                let message = self.encoding.point(state, number, false)?;
                self.sequence.fetch_add(1, Ordering::Relaxed);
                Some(message)
            }
        }
    }

    /// A broker sends out no last will for who takes leave, so it has to be
    /// told.
    async fn leave(self, link: impl Link) {
        if link.connection().borrow().is_some() {
            let gone = self.encoding.offline(self.status.partner());
            let told = async {
                match link.publish(gone).await {
                    Ok(receipt) => receipt.await,
                    Err(_) => false,
                }
            };
            if timeout(LEAVING, told).await != Ok(true) {
                warn!("the broker did not confirm that the gateway is going");
            }
            link.close().await;
        }
        // Without a connection, dropping the link leaves it to the last will.
    }
}
