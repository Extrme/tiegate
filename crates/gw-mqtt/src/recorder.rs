//! Puts every change of a partner's points into the buffer, whether the broker
//! is there or not. Nothing that happens to the broker holds this up.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use gw_core::image::{Availability, PointState, Subscription};
use gw_core::point::{PointId, Value};
use tokio::sync::watch;
use tokio::time::sleep;
use tracing::{error, warn};

use crate::buffer::{Buffer, BufferError, Discarded, Kind, Stored};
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
        let mut discards = Seldom::default();
        let mut given_up = Discarded::default();
        // What a subscription holds at first is every point.
        let mut states = self.waiting();
        loop {
            if let Some(discarded) = self.record(states).await {
                given_up.measured += discarded.measured;
                given_up.states += discarded.states;
            }
            if given_up != Discarded::default() && discards.now() {
                warn!(
                    partner = &*self.partner,
                    measured = given_up.measured,
                    states = given_up.states,
                    "the buffer is full: the oldest records are being discarded"
                );
                given_up = Discarded::default();
            }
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
            };
        }
        let waiting = self.waiting();
        self.record(waiting).await;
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
            let last_attempt = *self.stopped.borrow();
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
