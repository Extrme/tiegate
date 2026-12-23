//! The process image: the latest of every point, and the subscriptions that
//! follow it. Both outputs read from here.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::Notify;

use crate::point::{PointId, PointUpdate, Timestamp, Validity};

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
    waiting: Mutex<Waiting>,
    ready: Notify,
    capacity: usize,
}

#[derive(Debug, Default)]
struct Waiting {
    /// The image as it was at the start of the subscription.
    first: VecDeque<PointState>,
    later: VecDeque<PointState>,
    /// Where changes go once `later` is full: the latest of each point, so
    /// that no subscriber is left with an outdated one. Never more entries
    /// than there are points.
    overflow: BTreeMap<PointId, PointState>,
    /// The points of `overflow`, in the order they got there.
    order: VecDeque<PointId>,
    lost: u64,
    closed: bool,
}

impl Waiting {
    fn push(&mut self, state: &PointState, capacity: usize) {
        if let Some(older) = self.overflow.get_mut(&state.point) {
            *older = state.clone();
            self.lost += 1;
        } else if self.overflow.is_empty() && self.later.len() < capacity {
            // While anything is in the overflow, nothing may get ahead of it.
            self.later.push_back(state.clone());
        } else {
            self.order.push_back(state.point.clone());
            self.overflow.insert(state.point.clone(), state.clone());
        }
    }

    fn pop(&mut self) -> Option<PointState> {
        if let Some(state) = self.first.pop_front() {
            return Some(state);
        }
        if let Some(state) = self.later.pop_front() {
            return Some(state);
        }
        let point = self.order.pop_front()?;
        self.overflow.remove(&point)
    }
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
                waiting.push(state, queue.capacity);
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

    /// Follows the image: first every point as it is now, then every change
    /// from that moment on. `capacity` is how many changes may wait one by
    /// one. Beyond it only the latest of each point is kept, and what that
    /// overwrites is counted.
    pub fn subscribe(&self, capacity: usize) -> Subscription {
        let mut inner = lock(&self.inner);
        let queue = Arc::new(Queue {
            waiting: Mutex::new(Waiting {
                first: inner.points.values().cloned().collect(),
                ..Waiting::default()
            }),
            ready: Notify::new(),
            capacity,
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

    /// Changes a later one has overwritten before they were read.
    pub fn lost(&self) -> u64 {
        lock(&self.queue.waiting).lost
    }
}
