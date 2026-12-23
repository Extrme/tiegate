//! The process image: the latest of every point, and the subscriptions that
//! follow it. Both outputs read from here.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use tokio::sync::Notify;
use tracing::warn;

use crate::point::{PointId, PointUpdate, Timestamp, Validity, Value};

/// While changes are being lost, how often that is logged.
const LOSS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Whether the last value of a point still stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Nothing has arrived yet.
    Waiting,
    /// The last value is the partner's current one.
    Current,
    /// The connection to the partner is lost.
    Disconnected,
    /// The partner does not have this point.
    NotAtPartner,
}

/// What the image knows about one point.
#[derive(Debug, Clone, PartialEq)]
pub struct PointState {
    pub point: PointId,
    pub availability: Availability,
    /// Since when the availability has been this one, by our clock.
    pub since: Timestamp,
    /// The last value received. It stays readable when it no longer stands.
    pub last: Option<PointUpdate>,
}

impl PointState {
    /// How far the value can be relied on: what the partner said about it, as
    /// long as it stands.
    pub fn validity(&self) -> Validity {
        match (self.availability, &self.last) {
            (Availability::Current, Some(update)) => update.quality.validity,
            _ => Validity::NotValid,
        }
    }
}

/// The values of one partner have to reach the image in the order they were
/// received, with [`disconnected`](Self::disconnected) and
/// [`connected`](Self::connected) in their places among them.
#[derive(Debug)]
pub struct ProcessImage {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    points: BTreeMap<PointId, PointState>,
    /// Partners whose connection is lost.
    down: BTreeSet<String>,
    subscribers: Vec<Weak<Queue>>,
}

/// What waits for one subscriber.
#[derive(Debug)]
struct Queue {
    /// Of the output, for the log.
    name: String,
    waiting: Mutex<Waiting>,
    ready: Notify,
    limit: usize,
}

/// The waiting changes in the order they happened; a value that replaces one
/// takes its place in line.
///
/// Each point may have one without counting against anything, so that its
/// latest state always arrives. Further ones are what the limit is on; they
/// are changes that must not be merged, such as those of state points. So
/// there are never more entries than points and the limit together.
#[derive(Debug, Default)]
struct Waiting {
    entries: BTreeMap<u64, PointState>,
    next: u64,
    points: HashMap<PointId, Pending>,
    /// Entries beyond the first of their point.
    further: usize,
    replaced: u64,
    lost: u64,
    loss_logged: Option<Instant>,
    closed: bool,
}

/// The entries of one point.
#[derive(Debug)]
struct Pending {
    newest: u64,
    entries: usize,
}

/// Whether `newer` may take the place of `older` with nothing lost that has to
/// arrive: it is a newer measured value, or says nothing new.
fn supersedes(older: &PointState, newer: &PointState) -> bool {
    if older.availability == Availability::Waiting {
        return true;
    }
    if older.availability != newer.availability {
        return false;
    }
    match (&older.last, &newer.last) {
        (Some(a), Some(b)) => match (a.value, b.value) {
            (Value::Real(_), Value::Real(_)) | (Value::Discrete(_), Value::Discrete(_)) => true,
            (Value::State(_), Value::State(_)) => {
                a.value == b.value && a.quality == b.quality && a.source_time == b.source_time
            }
            _ => false,
        },
        (None, None) => true,
        _ => false,
    }
}

impl Waiting {
    fn push(&mut self, state: &PointState, queue: &str, limit: usize) {
        let place = self.next;
        if let Some(pending) = self.points.get_mut(&state.point) {
            if let Some(newest) = self.entries.get_mut(&pending.newest) {
                if supersedes(newest, state) {
                    *newest = state.clone();
                    self.replaced += 1;
                    return;
                }
                if self.further >= limit {
                    *newest = state.clone();
                    self.lose(queue);
                    return;
                }
            }
            self.further += 1;
            pending.newest = place;
            pending.entries += 1;
        } else {
            let pending = Pending {
                newest: place,
                entries: 1,
            };
            self.points.insert(state.point.clone(), pending);
        }
        self.entries.insert(place, state.clone());
        self.next += 1;
    }

    /// Counts a change that had to be overwritten.
    fn lose(&mut self, queue: &str) {
        self.lost += 1;
        if self
            .loss_logged
            .is_none_or(|logged| logged.elapsed() >= LOSS_LOG_INTERVAL)
        {
            self.loss_logged = Some(Instant::now());
            warn!(
                output = queue,
                lost = self.lost,
                "too much waits for this output: state changes are being lost"
            );
        }
    }

    fn pop(&mut self) -> Option<PointState> {
        let (_, state) = self.entries.pop_first()?;
        if let Some(pending) = self.points.get_mut(&state.point) {
            pending.entries -= 1;
            if pending.entries == 0 {
                self.points.remove(&state.point);
            } else {
                self.further -= 1;
            }
        }
        Some(state)
    }
}

/// What overload has done to a subscription so far.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overload {
    /// Values a newer one took the place of before they were read, which is
    /// normal for measured values.
    pub replaced: u64,
    /// Changes that should have arrived and were overwritten: an alarm.
    pub lost: u64,
    /// How many entries wait right now.
    pub waiting: usize,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // What is behind these locks is whole after every step.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    /// Hands `states` to every subscriber, each getting all of them at once.
    fn publish(&mut self, states: &[PointState]) {
        if states.is_empty() {
            return;
        }
        self.subscribers.retain(|subscriber| {
            let Some(queue) = subscriber.upgrade() else {
                return false;
            };
            let mut waiting = lock(&queue.waiting);
            for state in states {
                waiting.push(state, &queue.name, queue.limit);
            }
            drop(waiting);
            queue.ready.notify_one();
            true
        });
    }
}

impl ProcessImage {
    /// An image of the points given. Others are not taken in later, so its
    /// size is settled here.
    pub fn new(points: impl IntoIterator<Item = PointId>) -> Arc<Self> {
        let since = Timestamp::now();
        let points = points
            .into_iter()
            .map(|point| {
                let state = PointState {
                    point: point.clone(),
                    availability: Availability::Waiting,
                    since,
                    last: None,
                };
                (point, state)
            })
            .collect();
        Arc::new(Self {
            inner: Mutex::new(Inner {
                points,
                down: BTreeSet::new(),
                subscribers: Vec::new(),
            }),
        })
    }

    /// Takes in values in one step: who reads the image, or follows it, finds
    /// all of them or none. Returns how many were not taken in: for points the
    /// image does not have, or of a partner whose connection is lost.
    pub fn apply(&self, updates: impl IntoIterator<Item = PointUpdate>) -> usize {
        // Gathered first: the caller's iterator must not run under the lock.
        let updates: Vec<_> = updates.into_iter().collect();
        let mut inner = lock(&self.inner);
        let Inner { points, down, .. } = &mut *inner;
        let mut refused = 0;
        let mut changed = Vec::with_capacity(updates.len());
        for mut update in updates {
            if !update.quality.time_valid {
                update.source_time = None;
            }
            let state = points
                .get_mut(&update.point)
                .filter(|_| !down.contains(update.point.partner()));
            let Some(state) = state else {
                refused += 1;
                continue;
            };
            if state.availability != Availability::Current {
                state.availability = Availability::Current;
                state.since = update.received_at;
            }
            state.last = Some(update);
            changed.push(state.clone());
        }
        inner.publish(&changed);
        refused
    }

    /// The connection to `partner` is lost: none of its values stands any
    /// more, all from the same step on. Values of it are refused until
    /// [`connected`](Self::connected).
    pub fn disconnected(&self, partner: &str) {
        let since = Timestamp::now();
        let mut inner = lock(&self.inner);
        inner.down.insert(partner.to_owned());
        let mut changed = Vec::new();
        for state in inner.points.values_mut() {
            if state.point.partner() == partner && state.availability != Availability::Disconnected
            {
                state.availability = Availability::Disconnected;
                state.since = since;
                changed.push(state.clone());
            }
        }
        inner.publish(&changed);
    }

    /// The connection to `partner` is there again. Its points stay as they are
    /// until values arrive.
    pub fn connected(&self, partner: &str) {
        lock(&self.inner).down.remove(partner);
    }

    /// The partner turns out not to have `point`. Returns false if that was
    /// not taken in, for the same reasons as in [`apply`](Self::apply).
    pub fn not_at_partner(&self, point: &PointId) -> bool {
        let since = Timestamp::now();
        let mut inner = lock(&self.inner);
        if inner.down.contains(point.partner()) {
            return false;
        }
        let Some(state) = inner.points.get_mut(point) else {
            return false;
        };
        if state.availability != Availability::NotAtPartner {
            state.availability = Availability::NotAtPartner;
            state.since = since;
            let state = state.clone();
            inner.publish(&[state]);
        }
        true
    }

    pub fn get(&self, point: &PointId) -> Option<PointState> {
        lock(&self.inner).points.get(point).cloned()
    }

    pub fn len(&self) -> usize {
        lock(&self.inner).points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Follows the image for the output `name`: first every point as it is
    /// now, then every change from that moment on. Publishing never waits for
    /// a subscriber.
    ///
    /// While a change waits to be read, a newer measured value of the point
    /// takes its place. Changes of state points and of availability are each
    /// kept, `limit` of them beyond one per point; past that the latest is
    /// kept and the loss counted.
    pub fn subscribe(&self, name: &str, limit: usize) -> Subscription {
        let mut inner = lock(&self.inner);
        let mut waiting = Waiting::default();
        for state in inner.points.values() {
            waiting.push(state, name, limit);
        }
        let queue = Arc::new(Queue {
            name: name.to_owned(),
            waiting: Mutex::new(waiting),
            ready: Notify::new(),
            limit,
        });
        inner.subscribers.push(Arc::downgrade(&queue));
        Subscription { queue }
    }
}

impl Drop for ProcessImage {
    fn drop(&mut self) {
        for subscriber in &lock(&self.inner).subscribers {
            if let Some(queue) = subscriber.upgrade() {
                lock(&queue.waiting).closed = true;
                queue.ready.notify_one();
            }
        }
    }
}

#[derive(Debug)]
pub struct Subscription {
    queue: Arc<Queue>,
}

impl Subscription {
    /// The next state, if one waits.
    pub fn try_recv(&mut self) -> Option<PointState> {
        lock(&self.queue.waiting).pop()
    }

    /// The next state. `None` once the image is gone and nothing waits.
    pub async fn recv(&mut self) -> Option<PointState> {
        loop {
            if let Some(state) = self.try_recv() {
                return Some(state);
            }
            if lock(&self.queue.waiting).closed {
                // Something may have arrived in between.
                return self.try_recv();
            }
            // A notification sent since the checks above is kept.
            self.queue.ready.notified().await;
        }
    }

    pub fn overload(&self) -> Overload {
        let waiting = lock(&self.queue.waiting);
        Overload {
            replaced: waiting.replaced,
            lost: waiting.lost,
            waiting: waiting.entries.len(),
        }
    }
}
