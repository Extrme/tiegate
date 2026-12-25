//! Publishes one partner: the state of its connection, and its points by way of
//! the buffer. A hanging broker holds up nothing but this, and nothing is taken
//! out of the buffer before the broker has confirmed it.

use std::collections::VecDeque;
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use gw_core::image::{PointState, ProcessImage};
use gw_core::status::{PartnerStatus, Status};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tracing::{Instrument, error, warn};

use crate::buffer::{Buffer, BufferError, Discarded, Record};
use crate::encoding::{Encoding, Message};
use crate::link::{Closed, Delivery, Link, Receipt};
use crate::record;
use crate::recorder::{Latest, RETRY, Recorder, Seldom, access};
use crate::routes::Routes;

/// How many further changes of state points wait while the buffer does not
/// take them, unless the options say otherwise.
const WAITING: usize = 10_000;
/// How many records are read from the buffer at once.
const CHUNK: usize = 256;
/// How many messages may be on their way without an answer of the broker.
const UNANSWERED: usize = 1_000;
/// How long confirmed records are gathered before they are taken out of the
/// buffer, which waits for the disk.
const GATHER: Duration = Duration::from_millis(100);
/// How long the broker may take to confirm that the gateway is going.
const LEAVING: Duration = Duration::from_secs(5);
/// How far the replay may catch up after it was held up.
const CATCH_UP: Duration = Duration::from_millis(100);

/// What can be set about a publisher.
#[derive(Debug, Clone)]
pub struct Options {
    /// How many records that are late are sent in a second, at most. Live
    /// values are not limited and go first.
    pub replay_per_second: NonZeroU32,
    /// How many records that are late may wait for the broker's answer. What
    /// happens now is queued behind no more than these, which on a slow link
    /// also holds the replay below its rate. Brokers commonly take 20 messages
    /// at a time.
    pub replay_unanswered: NonZeroU16,
    /// How many changes of state points may wait for the buffer, beyond one
    /// per point; what goes past it is lost and counted.
    pub state_changes: usize,
    /// Which points are published, and where.
    pub routes: Arc<Routes>,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            replay_per_second: const { NonZeroU32::new(1_000).unwrap() },
            replay_unanswered: const { NonZeroU16::new(16).unwrap() },
            state_changes: WAITING,
            routes: Arc::default(),
        }
    }
}

/// A message on its way, the record it carries, if it carries one, and the
/// place it takes among the late ones.
type Sent = (Receipt, Option<u64>, Option<OwnedSemaphorePermit>);

/// A running publisher of one partner.
#[derive(Debug)]
pub struct Publisher {
    partner: Arc<str>,
    buffer: Arc<Buffer>,
    stop: watch::Sender<bool>,
    refused: Arc<AtomicU64>,
    recording: JoinHandle<()>,
    sending: JoinHandle<()>,
}

impl Publisher {
    /// Publishes the points of `status`'s partner in `image` over `link`, which
    /// was made with [`Encoding::offline`] of that partner as last will. All
    /// partners share one `buffer`.
    ///
    /// Every change goes into the buffer. On every connection, the state of
    /// the partner connection is sent first, then the latest of every point, so
    /// that the broker retains them; then every change from there on. Beside
    /// them what was in the buffer before the connection is sent as history,
    /// oldest first and no faster than `options` say.
    pub fn start(
        image: &Arc<ProcessImage>,
        status: &PartnerStatus,
        link: impl Link,
        encoding: Arc<dyn Encoding>,
        buffer: Arc<Buffer>,
        options: Options,
    ) -> Self {
        let partner: Arc<str> = status.partner().into();
        let (stop, stopped) = watch::channel(false);
        let (stored, watermark) = watch::channel(None);
        let latest = Arc::new(Latest::default());
        let refused = Arc::new(AtomicU64::new(0));
        let recorder = Recorder {
            partner: Arc::clone(&partner),
            buffer: Arc::clone(&buffer),
            subscription: image.subscribe_without(
                "mqtt",
                Some(&partner),
                options.state_changes,
                options.routes.off(),
            ),
            latest: Arc::clone(&latest),
            stored,
            stopped: stopped.clone(),
        };
        let worker = Worker {
            partner: Arc::clone(&partner),
            buffer: Arc::clone(&buffer),
            status: status.clone(),
            encoding,
            latest,
            stored: watermark,
            refused: Arc::clone(&refused),
            stopped,
            replay_every: Duration::from_secs(1) / options.replay_per_second.get(),
            late_places: Arc::new(Semaphore::new(options.replay_unanswered.get().into())),
            routes: options.routes,
            unwanted: 0,
            told_unwanted: Seldom::default(),
        };
        Self {
            partner,
            buffer,
            stop,
            refused,
            recording: tokio::spawn(recorder.run().in_current_span()),
            sending: tokio::spawn(worker.run(link).in_current_span()),
        }
    }

    /// Whether both of its tasks still work; one that has ended before
    /// [`Publisher::stop`] has failed.
    pub fn is_running(&self) -> bool {
        !self.recording.is_finished() && !self.sending.is_finished()
    }

    /// How many messages the broker has refused.
    pub fn refused(&self) -> u64 {
        self.refused.load(Ordering::Relaxed)
    }

    /// The count behind [`refused`](Self::refused), for whoever watches it
    /// without holding the publisher.
    pub fn refusals(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.refused)
    }

    /// How many records of this partner have been given up to stay within the
    /// buffer's limit, since the buffer was made.
    pub fn discarded(&self) -> Result<Discarded, BufferError> {
        self.buffer.discarded(&self.partner)
    }

    /// Stores what still waits, says that the gateway is going and takes leave
    /// of the broker.
    pub async fn stop(self) {
        let _ = self.stop.send(true);
        for task in [self.recording, self.sending] {
            if let Err(error) = task.await {
                error!(partner = %self.partner, %error, "the MQTT publisher has failed");
            }
        }
    }
}

/// Takes what the broker has confirmed out of the buffer, and counts what it
/// refuses. A record that is refused stays, for the next connection, but is
/// set aside to be discarded before any other.
async fn answers(
    mut receipts: mpsc::Receiver<Sent>,
    buffer: Arc<Buffer>,
    partner: Arc<str>,
    refused: Arc<AtomicU64>,
) {
    let mut waiting: VecDeque<Sent> = VecDeque::new();
    // The numbers of the records the broker has answered for.
    let mut confirmed = Vec::new();
    let mut set_aside = Vec::new();
    let mut due = Instant::now();
    let mut refusals = Seldom::default();
    let mut failures = Seldom::default();
    let mut open = true;
    while open || !waiting.is_empty() || !confirmed.is_empty() || !set_aside.is_empty() {
        let room = waiting.len() < UNANSWERED;
        let gathered = !confirmed.is_empty() || !set_aside.is_empty();
        let answer = async {
            match waiting.front_mut() {
                Some((receipt, _, _)) => receipt.await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            sent = receipts.recv(), if open && room => match sent {
                Some(sent) => waiting.push_back(sent),
                None => open = false,
            },
            delivery = answer => {
                let record = waiting.pop_front().and_then(|(_, record, _)| record);
                if !gathered {
                    due = Instant::now() + GATHER;
                }
                match delivery {
                    Delivery::Confirmed => confirmed.extend(record),
                    Delivery::Refused(why) => {
                        set_aside.extend(record);
                        let count = refused.fetch_add(1, Ordering::Relaxed) + 1;
                        if refusals.now() {
                            error!(
                                partner = &*partner,
                                refused = count,
                                why,
                                "the broker refuses messages"
                            );
                        }
                    }
                    Delivery::Unknown => {}
                }
            },
            _ = sleep_until(due), if gathered => {
                let gone = std::mem::take(&mut confirmed);
                let kept = std::mem::take(&mut set_aside);
                let name = Arc::clone(&partner);
                let changed = access(&buffer, move |buffer| {
                    if !gone.is_empty() {
                        buffer.remove(&name, &gone)?;
                    }
                    if !kept.is_empty() {
                        buffer.refuse(&name, &kept)?;
                    }
                    Ok(())
                });
                // What stays is sent again, with the same number.
                if let Err(problem) = changed.await
                    && failures.now()
                {
                    error!(partner = &*partner, problem, "the buffer cannot be emptied");
                }
            },
        }
    }
}

struct Worker {
    partner: Arc<str>,
    buffer: Arc<Buffer>,
    status: PartnerStatus,
    encoding: Arc<dyn Encoding>,
    latest: Arc<Latest>,
    stored: watch::Receiver<Option<u64>>,
    refused: Arc<AtomicU64>,
    stopped: watch::Receiver<bool>,
    /// The time between two records of the replay.
    replay_every: Duration,
    /// One for each record of the replay that may be without an answer.
    late_places: Arc<Semaphore>,
    routes: Arc<Routes>,
    /// Records dropped because their point is no longer published.
    unwanted: u64,
    told_unwanted: Seldom,
}

/// What there is to send next.
enum Next {
    Status,
    /// What a point is, for a new connection.
    Snapshot(u64, PointState),
    /// A record of the buffer; late if it was there before the connection.
    Buffered(u64, PointState, bool),
}

/// A place in the buffer: what has been read and not yet sent, and where to
/// read on.
#[derive(Default)]
struct Cursor {
    from: u64,
    read: VecDeque<Record>,
}

/// Where a connection has got to.
#[derive(Default)]
struct Position {
    /// The points still to be told.
    snapshot: VecDeque<(u64, PointState)>,
    /// Records before this number are late.
    since: u64,
    /// In the records that are newer than the connection.
    live: Cursor,
    /// Points whose newer record was discarded before it could be sent. They
    /// are told as they now are, after what was read with them.
    lost: VecDeque<(u64, PointState)>,
    /// In those that are late.
    late: Cursor,
    /// Whether all that are late have been read.
    replayed: bool,
}

impl Worker {
    async fn run(mut self, link: impl Link) {
        let mut connection = link.connection();
        let mut statuses = self.status.follow();
        let (receipts, sent) = mpsc::channel(UNANSWERED);
        let answering = answers(
            sent,
            Arc::clone(&self.buffer),
            Arc::clone(&self.partner),
            Arc::clone(&self.refused),
        );
        let answering = tokio::spawn(answering.in_current_span());
        // The connection that has been told everything.
        let mut told = None;
        let mut position = Position::default();
        // So that the status, however often it changes, leaves room for the
        // points.
        let mut after_status = false;
        let mut failures = Seldom::default();
        // When the replay may send its next record.
        let mut replay_at = Instant::now();
        loop {
            if *self.stopped.borrow() {
                break;
            }
            let current = *connection.borrow_and_update();
            // Without a broker, or before the picture has every point, there is
            // nothing to do but wait.
            if current.is_none() || self.stored.borrow().is_none() {
                tokio::select! {
                    _ = self.stopped.changed() => break,
                    changed = connection.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => break,
                    },
                    changed = self.stored.changed() => match changed {
                        Ok(()) => continue,
                        Err(_) => break,
                    },
                }
            }
            if told != current {
                told = current;
                let picture = self.latest.lock().clone();
                position = Position {
                    snapshot: picture.points.into_values().collect(),
                    since: picture.next,
                    live: Cursor {
                        from: picture.next,
                        ..Cursor::default()
                    },
                    ..Position::default()
                };
                replay_at = Instant::now();
                statuses.mark_changed();
                // The status goes first: a reader learns how far to trust the
                // rest.
                after_status = false;
            }
            let status_waits = statuses.has_changed().unwrap_or(false);
            let watermark = self.stored.borrow_and_update().unwrap_or_default();
            let replay_open = !position.replayed && self.late_places.available_permits() > 0;
            let replay_due = replay_open && Instant::now() >= replay_at;
            // In this order: the latest of every point, what happens now, and
            // beside that what is late.
            let next = if status_waits && !after_status {
                statuses.borrow_and_update();
                Next::Status
            } else if let Some((number, state)) = position.snapshot.pop_front() {
                Next::Snapshot(number, state)
            } else if let Some(held) = position.live.read.pop_front() {
                match self.buffered(held, false).await {
                    Some(next) => next,
                    None => continue,
                }
            } else if let Some((number, state)) = position.lost.pop_front() {
                Next::Snapshot(number, state)
            } else if position.live.from < watermark {
                let from = position.live.from;
                match self.read(from, &mut failures).await {
                    Some(records) => {
                        let next = records.last().map_or(watermark, |last| last.number + 1);
                        position.lost = self.latest.lock().unread(from..next, &records);
                        position.live.from = next;
                        position.live.read = records.into();
                    }
                    // The status needs no buffer and keeps going out.
                    None => after_status = false,
                }
                continue;
            } else if replay_due && let Some(held) = position.late.read.pop_front() {
                let catch_up = Instant::now().checked_sub(CATCH_UP);
                replay_at = catch_up.map_or(replay_at, |from| replay_at.max(from));
                replay_at += self.replay_every;
                match self.buffered(held, true).await {
                    Some(next) => next,
                    None => continue,
                }
            } else if replay_due {
                let from = position.late.from;
                match self.read(from, &mut failures).await {
                    Some(records) => {
                        let since = position.since;
                        let older = records.into_iter().take_while(|held| held.number < since);
                        position.late.read = older.collect();
                        match position.late.read.back() {
                            Some(last) => position.late.from = last.number + 1,
                            None => position.replayed = true,
                        }
                    }
                    None => after_status = false,
                }
                continue;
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
                    changed = self.stored.changed() => match changed {
                        Ok(()) => continue,
                        // The recorder has ended: the image is gone.
                        Err(_) => break,
                    },
                    _ = sleep_until(replay_at), if replay_open => continue,
                    // A place for the next late record becomes free.
                    _ = self.late_places.acquire(), if !position.replayed && !replay_open => continue,
                }
            };
            after_status = matches!(next, Next::Status);
            let (message, record) = self.message(&next);
            let late = matches!(next, Next::Buffered(_, _, true));
            let place = late.then(|| Arc::clone(&self.late_places).try_acquire_owned());
            let place = place.and_then(Result::ok);
            let send = async {
                let receipt = link.publish(message).await?;
                let sent = (receipt, record, place);
                receipts.send(sent).await.map_err(|_| Closed)
            };
            tokio::select! {
                biased;
                _ = self.stopped.changed() => break,
                changed = connection.changed() => match changed {
                    // The next connection starts over, from what is still in
                    // the buffer.
                    Ok(()) => {}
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

    /// The message, and the record that goes with it. A point is numbered with
    /// its state, so that one sent again is known by its number.
    fn message(&self, next: &Next) -> (Message, Option<u64>) {
        match next {
            Next::Status => {
                let status: Status = self.status.get();
                (self.encoding.status(&self.partner, &status), None)
            }
            Next::Snapshot(number, state) => (self.point(state, *number, false), None),
            Next::Buffered(number, state, late) => {
                (self.point(state, *number, *late), Some(*number))
            }
        }
    }

    /// The message of a point, on the topic the point list gives it.
    fn point(&self, state: &PointState, number: u64, late: bool) -> Message {
        let mut message = self.encoding.point(state, number, late);
        if let Some(topic) = self.routes.own_topic(&state.point) {
            topic.clone_into(&mut message.topic);
        }
        message
    }

    /// The records from `from` on; `None`, after a wait, if the buffer fails.
    async fn read(&self, from: u64, failures: &mut Seldom) -> Option<Vec<Record>> {
        let partner = Arc::clone(&self.partner);
        let read = access(&self.buffer, move |buffer| {
            buffer.read(&partner, from, CHUNK)
        });
        match read.await {
            Ok(records) => Some(records),
            Err(problem) => {
                if failures.now() {
                    error!(
                        partner = &*self.partner,
                        problem, "the buffer cannot be read"
                    );
                }
                sleep(RETRY).await;
                None
            }
        }
    }

    /// What a record says. One that cannot be read, or is of a point that is
    /// no longer published, is taken out of the buffer.
    async fn buffered(&mut self, held: Record, late: bool) -> Option<Next> {
        let number = held.number;
        match record::read(&held.data) {
            Some(state) if self.routes.publishes(&state.point) => {
                return Some(Next::Buffered(number, state, late));
            }
            // Switched off in the point list since it was recorded.
            Some(_) => {
                self.unwanted += 1;
                if self.told_unwanted.now() {
                    warn!(
                        partner = &*self.partner,
                        records = self.unwanted,
                        "records of points that are no longer published are dropped"
                    );
                }
            }
            None => error!(
                partner = &*self.partner,
                number, "a record in the buffer cannot be read and is dropped"
            ),
        }
        let partner = Arc::clone(&self.partner);
        let removed = access(&self.buffer, move |buffer| {
            buffer.remove(&partner, &[number])
        });
        if let Err(problem) = removed.await {
            error!(
                partner = &*self.partner,
                problem, "the buffer cannot be emptied"
            );
        }
        None
    }

    /// A broker sends out no last will for who takes leave, so it has to be
    /// told. Unless it confirms that it was, the connection is just dropped,
    /// and the last will says it.
    async fn leave(&self, link: impl Link) {
        if link.connection().borrow().is_none() {
            return;
        }
        let gone = self.encoding.offline(&self.partner);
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
