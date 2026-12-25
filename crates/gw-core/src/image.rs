//! The process image: the latest of every point, and the subscriptions that
//! follow it. Both outputs read from here.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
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
    /// The partner is connected and gives no usable value for this point.
    NoValue,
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
    /// The one partner it follows; `None` for all.
    partner: Option<String>,
    /// Points it does not follow.
    skip: Mutex<HashSet<PointId>>,
    waiting: Mutex<Waiting>,
    ready: Notify,
    limit: AtomicUsize,
}

/// The waiting changes in the order they happened; a value that replaces one
/// takes its place in line.
///
/// Each point may have one without counting against anything, so that its
/// latest state always arrives. Further ones are what the limit is on: the
/// changes of state points, which must not be merged. So there are never more
/// entries than points and the limit together.
#[derive(Debug, Default)]
struct Waiting {
    entries: BTreeMap<u64, PointState>,
    next: u64,
    points: HashMap<PointId, Pending>,
    /// Entries beyond the first of their point.
    further: usize,
    replaced: u64,
    lost: u64,
    /// The two by partner, for those it has happened to.
    by_partner: BTreeMap<String, Merged>,
    /// How much of `lost` the log has been told.
    reported: u64,
    loss_logged: Option<Instant>,
    closed: bool,
}

/// The entries of one point.
#[derive(Debug)]
struct Pending {
    newest: u64,
    entries: usize,
}

/// What becomes of a waiting state when one of the same point follows it.
enum Merge {
    /// The newer takes its place: a measured value, or the first of a point.
    Replace,
    /// The newer says nothing new and is dropped, so that the change keeps its
    /// cause and time of receipt.
    Drop,
    /// Both have to arrive.
    Keep,
}

fn merge(older: &PointState, newer: &PointState) -> Merge {
    // Without a value there is nothing that could be lost.
    let (Some(a), Some(b)) = (&older.last, &newer.last) else {
        return Merge::Replace;
    };
    // Also when the partner is lost or back: the newest says how it stands.
    if !matches!(b.value, Value::State(_)) {
        return Merge::Replace;
    }
    let same = older.availability == newer.availability
        && a.value == b.value
        && a.quality == b.quality
        && a.source_time == b.source_time;
    if same { Merge::Drop } else { Merge::Keep }
}

/// What has been merged away of one partner's points.
#[derive(Debug, Clone, Copy, Default)]
struct Merged {
    replaced: u64,
    lost: u64,
    /// How much of `lost` the log has been told.
    reported: u64,
}

fn counts<'a>(
    by_partner: &'a mut BTreeMap<String, Merged>,
    state: &PointState,
) -> Option<&'a mut Merged> {
    let partner = state.point.partner();
    // Looked up first: this happens often, and a name is made once.
    if !by_partner.contains_key(partner) {
        by_partner.insert(partner.to_owned(), Merged::default());
    }
    by_partner.get_mut(partner)
}

/// What overload has done to one output for one partner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Merging {
    pub output: String,
    pub partner: String,
    /// Values merged with a waiting one before they were read.
    pub replaced: u64,
    /// Changes that should have arrived and were overwritten.
    pub lost: u64,
}

impl Waiting {
    fn push(&mut self, state: &PointState, limit: usize) {
        let place = self.next;
        if let Some(pending) = self.points.get_mut(&state.point) {
            if let Some(newest) = self.entries.get_mut(&pending.newest) {
                match merge(newest, state) {
                    Merge::Replace => {
                        *newest = state.clone();
                        self.replaced += 1;
                        if let Some(counts) = counts(&mut self.by_partner, state) {
                            counts.replaced += 1;
                        }
                        return;
                    }
                    Merge::Drop => {
                        self.replaced += 1;
                        if let Some(counts) = counts(&mut self.by_partner, state) {
                            counts.replaced += 1;
                        }
                        return;
                    }
                    Merge::Keep if self.further >= limit => {
                        *newest = state.clone();
                        self.lost += 1;
                        if let Some(counts) = counts(&mut self.by_partner, state) {
                            counts.lost += 1;
                        }
                        return;
                    }
                    Merge::Keep => {}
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

    /// What to log now of the losses, if the log is due: at once for the
    /// first, then every [`LOSS_LOG_INTERVAL`], and when the queue has been
    /// read empty. For each partner that has lost since it was last told, how
    /// much it has lost in all.
    fn alarm(&mut self) -> Option<Vec<(String, u64)>> {
        let due = self.lost > self.reported
            && (self.entries.is_empty()
                || self
                    .loss_logged
                    .is_none_or(|logged| logged.elapsed() >= LOSS_LOG_INTERVAL));
        due.then(|| {
            self.reported = self.lost;
            self.loss_logged = Some(Instant::now());
            let more = self.by_partner.iter_mut();
            let more = more.filter(|(_, counts)| counts.lost > counts.reported);
            more.map(|(partner, counts)| {
                counts.reported = counts.lost;
                (partner.clone(), counts.lost)
            })
            .collect()
        })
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
    /// Values merged with a waiting one before they were read, which is normal
    /// for measured values.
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

/// Losses to be logged once no lock is held: a log that is slow to take them
/// must not hold up the partners or the other outputs.
#[must_use]
struct Alarm {
    queue: Arc<Queue>,
    lost: Vec<(String, u64)>,
}

impl Alarm {
    fn log(self) {
        for (partner, lost) in &self.lost {
            // Not as part of whatever happens to be going on: the one that
            // publishes need not be the one that lost.
            warn!(
                parent: None,
                output = self.queue.name,
                %partner,
                lost,
                "too much waits for this output: state changes are being lost"
            );
        }
    }
}

impl Inner {
    /// Hands `states` to every subscriber, each getting all of them at once.
    fn publish(&mut self, states: &[PointState]) -> Vec<Alarm> {
        let mut alarms = Vec::new();
        if states.is_empty() {
            return alarms;
        }
        self.subscribers.retain(|subscriber| {
            let Some(queue) = subscriber.upgrade() else {
                return false;
            };
            let mut waiting = lock(&queue.waiting);
            let limit = queue.limit.load(Ordering::Relaxed);
            for state in states.iter().filter(|state| queue.follows(&state.point)) {
                waiting.push(state, limit);
            }
            let lost = waiting.alarm();
            drop(waiting);
            queue.ready.notify_one();
            alarms.extend(lost.map(|lost| Alarm {
                queue: Arc::clone(&queue),
                lost,
            }));
            true
        });
        alarms
    }
}

impl ProcessImage {
    /// An image of the points given. Others are taken in only by
    /// [`add`](Self::add), when the configuration is read anew.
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

    /// Takes in points that a reload has added. Those of a partner whose
    /// connection is lost read as such, the others as waiting.
    pub fn add(&self, points: impl IntoIterator<Item = PointId>) {
        let points: Vec<_> = points.into_iter().collect();
        let since = Timestamp::now();
        let mut inner = lock(&self.inner);
        let Inner {
            points: held, down, ..
        } = &mut *inner;
        let mut added = Vec::new();
        for point in points {
            if held.contains_key(&point) {
                continue;
            }
            let availability = match down.contains(point.partner()) {
                true => Availability::Disconnected,
                false => Availability::Waiting,
            };
            let state = PointState {
                point: point.clone(),
                availability,
                since,
                last: None,
            };
            held.insert(point, state.clone());
            added.push(state);
        }
        let alarms = inner.publish(&added);
        drop(inner);
        alarms.into_iter().for_each(Alarm::log);
    }

    /// Lets go of points that a reload has removed. What of them waits for a
    /// subscriber still reaches it.
    pub fn remove(&self, points: &[PointId]) {
        let mut inner = lock(&self.inner);
        for point in points {
            inner.points.remove(point);
        }
    }

    /// Tells the output `name` once more how `points` stand, in order with
    /// what happens: for points it has newly taken on.
    pub fn refresh(&self, name: &str, points: &[PointId]) {
        let inner = lock(&self.inner);
        for queue in inner.subscribers.iter().filter_map(Weak::upgrade) {
            if queue.name != name {
                continue;
            }
            let limit = queue.limit.load(Ordering::Relaxed);
            let mut waiting = lock(&queue.waiting);
            let states = points.iter().filter_map(|point| inner.points.get(point));
            for state in states.filter(|state| queue.follows(&state.point)) {
                waiting.push(state, limit);
            }
            drop(waiting);
            queue.ready.notify_one();
        }
    }

    /// Sets the limit of every subscription there is.
    pub fn set_limit(&self, limit: usize) {
        let inner = lock(&self.inner);
        for queue in inner.subscribers.iter().filter_map(Weak::upgrade) {
            queue.limit.store(limit, Ordering::Relaxed);
        }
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
        let alarms = inner.publish(&changed);
        drop(inner);
        alarms.into_iter().for_each(Alarm::log);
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
        let alarms = inner.publish(&changed);
        drop(inner);
        alarms.into_iter().for_each(Alarm::log);
    }

    /// The connection to `partner` is there again. Its points stay as they are
    /// until values arrive.
    pub fn connected(&self, partner: &str) {
        lock(&self.inner).down.remove(partner);
    }

    /// The partner turns out not to have `point`. Returns false if that was
    /// not taken in, for the same reasons as in [`apply`](Self::apply).
    pub fn not_at_partner(&self, point: &PointId) -> bool {
        self.withdraw(point, Availability::NotAtPartner)
    }

    /// The partner gives no usable value for `point`: the last one no longer
    /// stands until another arrives. Returns false like
    /// [`not_at_partner`](Self::not_at_partner).
    pub fn no_value(&self, point: &PointId) -> bool {
        self.withdraw(point, Availability::NoValue)
    }

    fn withdraw(&self, point: &PointId, availability: Availability) -> bool {
        let since = Timestamp::now();
        let mut inner = lock(&self.inner);
        if inner.down.contains(point.partner()) {
            return false;
        }
        let Some(state) = inner.points.get_mut(point) else {
            return false;
        };
        if state.availability != availability {
            state.availability = availability;
            state.since = since;
            let state = state.clone();
            let alarms = inner.publish(&[state]);
            drop(inner);
            alarms.into_iter().for_each(Alarm::log);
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

    /// What overload has done so far to the outputs that still follow, by
    /// partner. Only partners it has happened to are listed.
    pub fn merged(&self) -> Vec<Merging> {
        let queues: Vec<_> = {
            let inner = lock(&self.inner);
            inner.subscribers.iter().filter_map(Weak::upgrade).collect()
        };
        let mut merged = Vec::new();
        for queue in queues {
            let waiting = lock(&queue.waiting);
            merged.extend(waiting.by_partner.iter().map(|(partner, counts)| Merging {
                output: queue.name.clone(),
                partner: partner.clone(),
                replaced: counts.replaced,
                lost: counts.lost,
            }));
        }
        merged
    }

    /// Follows the image for the output `name`: first every point as it is
    /// now, then every change from that moment on. Publishing never waits for
    /// a subscriber.
    ///
    /// While a change of a measured point waits to be read, what follows takes
    /// its place, also when the partner is lost or back. The changes of a
    /// state point, those of availability included, are each kept, `limit` of
    /// them beyond one per point over all points; past that the latest is kept
    /// and the loss counted.
    pub fn subscribe(&self, name: &str, limit: usize) -> Subscription {
        self.follow(name, None, limit, HashSet::new())
    }

    /// As [`subscribe`](Self::subscribe), for the points of `partner` only:
    /// what happens to other partners takes none of its room.
    pub fn subscribe_partner(&self, name: &str, partner: &str, limit: usize) -> Subscription {
        self.follow(name, Some(partner.to_owned()), limit, HashSet::new())
    }

    /// As [`subscribe`](Self::subscribe), or
    /// [`subscribe_partner`](Self::subscribe_partner) with a `partner`, without
    /// the points in `skip`: nothing of them waits, counts against the limit or
    /// is lost.
    pub fn subscribe_without(
        &self,
        name: &str,
        partner: Option<&str>,
        limit: usize,
        skip: HashSet<PointId>,
    ) -> Subscription {
        self.follow(name, partner.map(str::to_owned), limit, skip)
    }

    fn follow(
        &self,
        name: &str,
        partner: Option<String>,
        limit: usize,
        skip: HashSet<PointId>,
    ) -> Subscription {
        let mut inner = lock(&self.inner);
        let queue = Arc::new(Queue {
            name: name.to_owned(),
            partner,
            skip: Mutex::new(skip),
            waiting: Mutex::default(),
            ready: Notify::new(),
            limit: AtomicUsize::new(limit),
        });
        let mut waiting = lock(&queue.waiting);
        let states = inner.points.values();
        for state in states.filter(|state| queue.follows(&state.point)) {
            waiting.push(state, limit);
        }
        drop(waiting);
        inner.subscribers.push(Arc::downgrade(&queue));
        Subscription { queue }
    }
}

impl Queue {
    fn follows(&self, point: &PointId) -> bool {
        self.partner
            .as_deref()
            .is_none_or(|partner| point.partner() == partner)
            && !lock(&self.skip).contains(point)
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

/// Changes which points a [`Subscription`] does not follow, while somebody
/// else reads it.
#[derive(Debug, Clone)]
pub struct Filter {
    queue: Arc<Queue>,
}

impl Filter {
    /// The points not to follow from now on. What of them waits already is
    /// still delivered.
    pub fn skip(&self, points: HashSet<PointId>) {
        *lock(&self.queue.skip) = points;
    }
}

impl Subscription {
    pub fn filter(&self) -> Filter {
        Filter {
            queue: Arc::clone(&self.queue),
        }
    }

    /// Whether a state of `point` waits to be read.
    pub fn waits_for(&self, point: &PointId) -> bool {
        lock(&self.queue.waiting).points.contains_key(point)
    }

    /// The next state, if one waits.
    pub fn try_recv(&mut self) -> Option<PointState> {
        let mut waiting = lock(&self.queue.waiting);
        let state = waiting.pop();
        let lost = waiting.alarm();
        drop(waiting);
        if let Some(lost) = lost {
            let queue = Arc::clone(&self.queue);
            Alarm { queue, lost }.log();
        }
        state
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

    /// Everything that waits, taken in one step, so that what the image
    /// published in one step is in it completely or not at all. Waits until
    /// there is something; `None` once the image is gone and nothing waits.
    pub async fn recv_all(&mut self) -> Option<Vec<PointState>> {
        loop {
            // Read before taking: what was published before the image went is
            // then in the taking.
            let closed = lock(&self.queue.waiting).closed;
            let states = self.take();
            if !states.is_empty() {
                return Some(states);
            }
            if closed {
                return None;
            }
            self.queue.ready.notified().await;
        }
    }

    fn take(&mut self) -> Vec<PointState> {
        let mut waiting = lock(&self.queue.waiting);
        let states = std::iter::from_fn(|| waiting.pop()).collect();
        let lost = waiting.alarm();
        drop(waiting);
        if let Some(lost) = lost {
            let queue = Arc::clone(&self.queue);
            Alarm { queue, lost }.log();
        }
        states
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
