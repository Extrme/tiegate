//! The process image: the latest of every point, and the subscriptions that
//! follow it. Both outputs read from here.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use tokio::sync::Notify;

use crate::point::{PointId, PointUpdate, Validity};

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

#[derive(Debug)]
pub struct ProcessImage {
    inner: Mutex<Inner>,
}

#[derive(Debug)]
struct Inner {
    points: BTreeMap<PointId, PointState>,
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
    lost: u64,
    closed: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // What is behind these locks is whole after every step.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Inner {
    fn publish(&mut self, state: &PointState) {
        self.subscribers.retain(|subscriber| {
            let Some(queue) = subscriber.upgrade() else {
                return false;
            };
            let mut waiting = lock(&queue.waiting);
            if waiting.later.len() < queue.capacity {
                waiting.later.push_back(state.clone());
            } else {
                waiting.lost += 1;
            }
            drop(waiting);
            queue.ready.notify_one();
            true
        });
    }

    fn set(&mut self, point: &PointId, availability: Availability) -> bool {
        let Some(state) = self.points.get_mut(point) else {
            return false;
        };
        if state.availability != availability {
            state.availability = availability;
            let state = state.clone();
            self.publish(&state);
        }
        true
    }
}

impl ProcessImage {
    /// An image of the points given. Others are not taken in later, so its
    /// size is settled here.
    pub fn new(points: impl IntoIterator<Item = PointId>) -> Arc<Self> {
        let points = points
            .into_iter()
            .map(|point| {
                let state = PointState {
                    point: point.clone(),
                    availability: Availability::Waiting,
                    last: None,
                };
                (point, state)
            })
            .collect();
        Arc::new(Self {
            inner: Mutex::new(Inner {
                points,
                subscribers: Vec::new(),
            }),
        })
    }

    /// Takes in values, all in one step: nobody sees only a part of them.
    /// Returns how many were for points the image does not have.
    pub fn apply(&self, updates: impl IntoIterator<Item = PointUpdate>) -> usize {
        let mut inner = lock(&self.inner);
        let mut unknown = 0;
        for mut update in updates {
            if !update.quality.time_valid {
                update.source_time = None;
            }
            let Some(state) = inner.points.get_mut(&update.point) else {
                unknown += 1;
                continue;
            };
            state.availability = Availability::Current;
            state.last = Some(update);
            let state = state.clone();
            inner.publish(&state);
        }
        unknown
    }

    /// The connection to `partner` is lost: none of its values stands any
    /// more, all from the same step on.
    pub fn disconnected(&self, partner: &str) {
        let mut inner = lock(&self.inner);
        let points: Vec<_> = inner
            .points
            .keys()
            .filter(|point| point.partner() == partner)
            .cloned()
            .collect();
        for point in points {
            inner.set(&point, Availability::Disconnected);
        }
    }

    /// The partner turns out not to have `point`. Returns false if the image
    /// does not have it either.
    pub fn not_at_partner(&self, point: &PointId) -> bool {
        lock(&self.inner).set(point, Availability::NotAtPartner)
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
    /// from that moment on. `capacity` is how many changes may wait; what goes
    /// beyond is lost and counted.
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
        let mut waiting = lock(&self.queue.waiting);
        let first = waiting.first.pop_front();
        first.or_else(|| waiting.later.pop_front())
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

    /// Changes that found no room.
    pub fn lost(&self) -> u64 {
        lock(&self.queue.waiting).lost
    }
}
