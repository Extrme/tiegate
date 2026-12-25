//! Puts every change of a partner's points into the buffer, whether the broker
//! is there or not. Nothing that happens to the broker holds this up.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gw_core::image::{Availability, PointState, Subscription};
use gw_core::point::{PointId, Value};
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{error, warn};

use crate::buffer::{Buffer, BufferError, Discarded, Kind, Record, Stored};
use crate::record;

/// While records are being discarded or refused, or the buffer fails, how often
/// that is logged.
const LOG_INTERVAL: Duration = Duration::from_secs(10);
/// The wait before a failed access to the buffer is tried again.
pub(crate) const RETRY: Duration = Duration::from_secs(1);
/// How long changes are gathered between two writes, each of which waits for
/// the disk.
const GATHER: Duration = Duration::from_millis(50);

/// What the points are, as far as it has been recorded.
#[derive(Debug, Default, Clone)]
pub(crate) struct Picture {
    /// The newest state of each point, with its number.
    pub(crate) points: BTreeMap<PointId, (u64, PointState)>,
    /// Records from this number on are newer than all of them.
    pub(crate) next: u64,
}

impl Picture {
    /// The points whose newest number is in `numbers` and not among `read`,
    /// which is in the order of its numbers.
    pub(crate) fn unread(
        &self,
        numbers: Range<u64>,
        read: &[Record],
    ) -> VecDeque<(u64, PointState)> {
        let missing = |number: &u64| {
            numbers.contains(number)
                && read
                    .binary_search_by_key(number, |held| held.number)
                    .is_err()
        };
        let points = self.points.values();
        points
            .filter(|(number, _)| missing(number))
            .cloned()
            .collect()
    }
}

#[derive(Debug, Default)]
pub(crate) struct Latest(Mutex<Picture>);

impl Latest {
    pub(crate) fn lock(&self) -> MutexGuard<'_, Picture> {
        // Whole after every step.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn kind(state: &PointState) -> Kind {
    match state.last.as_ref().map(|update| update.value) {
        Some(Value::Real(_) | Value::Discrete(_)) => Kind::Measured,
        // Without a value all there is to tell is a change of the state.
        Some(Value::State(_)) | None => Kind::State,
    }
}

/// Tells of an event at once and then at most every [`LOG_INTERVAL`].
#[derive(Default)]
pub(crate) struct Seldom(Option<Instant>);

impl Seldom {
    pub(crate) fn now(&mut self) -> bool {
        let due = self.0.is_none_or(|last| last.elapsed() >= LOG_INTERVAL);
        if due {
            self.0 = Some(Instant::now());
        }
        due
    }
}

/// What has been discarded and not yet been told of. The first discarded state
/// change is told at once; then each kind at most every [`LOG_INTERVAL`].
#[derive(Default)]
struct Losses {
    untold: Discarded,
    measured: Seldom,
    states: Seldom,
}

impl Losses {
    fn add(&mut self, discarded: Option<Discarded>) {
        let discarded = discarded.unwrap_or_default();
        self.untold.measured += discarded.measured;
        self.untold.states += discarded.states;
    }

    fn waiting(&self) -> bool {
        self.untold != Discarded::default()
    }

    /// Logs what is due, or `all` of it.
    fn tell(&mut self, partner: &str, all: bool) {
        let due_states = self.untold.states > 0 && self.states.now();
        let due_measured = self.untold.measured > 0 && self.measured.now();
        if self.waiting() && (all || due_states || due_measured) {
            warn!(
                partner,
                measured = self.untold.measured,
                states = self.untold.states,
                "the buffer is full: the oldest records are being discarded"
            );
            self.untold = Discarded::default();
        }
    }
}

/// Runs `work` on the buffer where it may wait for the disk.
pub(crate) async fn access<T: Send + 'static>(
    buffer: &Arc<Buffer>,
    work: impl FnOnce(&Buffer) -> Result<T, BufferError> + Send + 'static,
) -> Result<T, String> {
    let buffer = Arc::clone(buffer);
    match tokio::task::spawn_blocking(move || work(&buffer)).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) struct Recorder {
    pub(crate) partner: Arc<str>,
    pub(crate) buffer: Arc<Buffer>,
    pub(crate) subscription: Subscription,
    pub(crate) latest: Arc<Latest>,
    /// Told the number after that of the newest record; `None` until the
    /// picture has every point.
    pub(crate) stored: watch::Sender<Option<u64>>,
    pub(crate) stopped: watch::Receiver<bool>,
}

impl Recorder {
    /// Runs until stopped, and then stores what still waits.
    pub(crate) async fn run(mut self) {
        let mut losses = Losses::default();
        // What a subscription holds at first is every point.
        let mut states = self.waiting();
        // Also with nothing to record: the sender waits to hear where the
        // buffer stands, for the status and for what is in it from before.
        let mut first = true;
        loop {
            if std::mem::take(&mut first) || !states.is_empty() {
                losses.add(self.record(states).await);
            }
            losses.tell(&self.partner, false);
            states = tokio::select! {
                biased;
                _ = self.stopped.wait_for(|stop| *stop) => break,
                states = async {
                    sleep(GATHER).await;
                    self.subscription.recv_all().await
                } => match states {
                    Some(states) => states,
                    None => break,
                },
                // What is left to tell must not wait for the next change.
                () = sleep(LOG_INTERVAL), if losses.waiting() => Vec::new(),
            };
        }
        let waiting = self.waiting();
        losses.add(self.record(waiting).await);
        losses.tell(&self.partner, true);
    }

    fn waiting(&mut self) -> Vec<PointState> {
        std::iter::from_fn(|| self.subscription.try_recv()).collect()
    }

    /// Writes `states`, trying again while the buffer fails; once stopped, one
    /// attempt is all. A point that waits for its first value has nothing to
    /// be buffered: it only gets a number.
    async fn record(&mut self, states: Vec<PointState>) -> Option<Discarded> {
        let waiting = |state: &PointState| state.availability == Availability::Waiting;
        let reserved = states.iter().filter(|state| waiting(state)).count() as u64;
        let records: Arc<Vec<_>> = Arc::new(
            states
                .iter()
                .filter(|state| !waiting(state))
                .map(|state| (kind(state), record::write(state)))
                .collect(),
        );
        let mut failures = Seldom::default();
        let mut first_reserved = None;
        let stored: Stored = loop {
            let partner = Arc::clone(&self.partner);
            let records = Arc::clone(&records);
            let written = async {
                if reserved > 0 && first_reserved.is_none() {
                    let first = access(&self.buffer, move |buffer| buffer.reserve(reserved));
                    first_reserved = Some(first.await?);
                }
                access(&self.buffer, move |buffer| buffer.store(&partner, &records)).await
            };
            let problem = match written.await {
                Ok(stored) => break stored,
                Err(problem) => problem,
            };
            // Stopped, also by a publisher that is simply gone.
            let last_attempt = *self.stopped.borrow() || self.stopped.has_changed().is_err();
            if failures.now() || last_attempt {
                error!(
                    partner = &*self.partner,
                    changes = states.len(),
                    problem,
                    "changes cannot be stored for the broker"
                );
            }
            if last_attempt {
                return None;
            }
            tokio::select! {
                _ = sleep(RETRY) => {}
                _ = self.stopped.wait_for(|stop| *stop) => {}
            }
        };
        let mut reserved_numbers = first_reserved.unwrap_or_default()..;
        let mut record_numbers = stored.first..;
        let mut picture = self.latest.lock();
        // Without a state to record, what the buffer holds is still older than
        // what comes.
        picture.next = picture.next.max(stored.first);
        for state in states {
            let numbers = match waiting(&state) {
                true => &mut reserved_numbers,
                false => &mut record_numbers,
            };
            let number = numbers.next().unwrap_or_default();
            picture.next = picture.next.max(number + 1);
            picture.points.insert(state.point.clone(), (number, state));
        }
        let next = picture.next;
        drop(picture);
        self.stored.send_replace(Some(next));
        Some(stored.discarded)
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use gw_core::image::ProcessImage;
    use gw_core::point::{Cause, Origin, PointUpdate, Quality, State, Validity};
    use tokio::time::timeout;

    use super::*;
    use crate::buffer::faulty::Disk;

    fn switch(bits: u8) -> PointUpdate {
        PointUpdate {
            point: PointId::new("centre", "D", "a"),
            value: Value::State(State::new(bits).unwrap()),
            quality: Quality {
                validity: Validity::Valid,
                origin: Origin::Telemetered,
                normal_value: false,
                time_valid: true,
            },
            source_time: Some(SystemTime::UNIX_EPOCH),
            received_at: SystemTime::UNIX_EPOCH,
            cause: Cause::Change,
        }
    }

    /// A recorder of one point on a disk of the test's own.
    fn recorder(
        disk: &Disk,
    ) -> (
        Arc<ProcessImage>,
        Arc<Buffer>,
        watch::Sender<bool>,
        Recorder,
    ) {
        let image = ProcessImage::new([switch(0).point]);
        let buffer = Arc::new(disk.buffer(100_000));
        let (stop, stopped) = watch::channel(false);
        let recorder = Recorder {
            partner: "centre".into(),
            buffer: Arc::clone(&buffer),
            subscription: image.subscribe_partner("test", "centre", 100),
            latest: Arc::default(),
            stored: watch::channel(None).0,
            stopped,
        };
        (image, buffer, stop, recorder)
    }

    #[tokio::test(start_paused = true)]
    async fn changes_are_stored_once_the_disk_is_well_again() {
        let disk = Disk::default();
        let (image, buffer, stop, recorder) = recorder(&disk);
        let running = tokio::spawn(recorder.run());
        sleep(Duration::from_secs(1)).await;
        disk.fail(true);
        image.apply([switch(1)]);
        sleep(Duration::from_secs(5)).await;
        disk.fail(false);
        image.apply([switch(2)]);
        sleep(Duration::from_secs(5)).await;
        stop.send(true).unwrap();
        running.await.unwrap();
        assert_eq!(buffer.read("centre", 0, 10).unwrap().len(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_recorder_nobody_holds_any_more_ends_though_the_disk_fails() {
        let disk = Disk::default();
        let (image, _buffer, stop, recorder) = recorder(&disk);
        disk.fail(true);
        image.apply([switch(1)]);
        drop(stop);
        timeout(Duration::from_secs(60), recorder.run())
            .await
            .expect("the recorder ends");
    }
}
