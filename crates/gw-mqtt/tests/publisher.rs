//! What the publisher sends, and when, over a link of the test's own.
#![forbid(unsafe_code)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gw_core::config::{Point, PointKind};
use gw_core::image::ProcessImage;
use gw_core::point::PointId;
use gw_core::status::{ConnectionState, PartnerStatus};
use gw_mqtt::{Buffer, Closed, Delivery, Json, Link, Message, Options, Publisher, Receipt, Routes};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep, timeout};

use common::*;

/// How the broker behind the link behaves.
#[derive(Debug, Clone, Copy, Default)]
struct Broker {
    /// What it answers to the topics of points.
    refuses_points: bool,
    /// The end of the topics it refuses.
    refuses: Option<&'static str>,
    /// Whether the connection ends before it confirms a point.
    loses_points: bool,
    /// Whether it ever confirms that the gateway is going.
    silent_at_the_end: bool,
    /// How long it takes for each message.
    takes: Duration,
    /// Whether it never answers for a late message.
    silent_on_late: bool,
}

struct Fake {
    broker: Broker,
    connection: watch::Receiver<Option<u64>>,
    sent: mpsc::UnboundedSender<Message>,
    closed: Arc<AtomicBool>,
}

impl Link for Fake {
    fn connection(&self) -> watch::Receiver<Option<u64>> {
        self.connection.clone()
    }

    async fn publish(&self, message: Message) -> Result<Receipt, Closed> {
        // As the real one: nothing gets through without a connection.
        let mut connection = self.connection();
        while connection.borrow_and_update().is_none() {
            connection.changed().await.map_err(|_| Closed)?;
        }
        sleep(self.broker.takes).await;
        let point = !message.topic.ends_with("/$status");
        let goodbye = String::from_utf8_lossy(&message.payload).contains("OFFLINE");
        let refused = self
            .broker
            .refuses
            .is_some_and(|end| message.topic.ends_with(end));
        let late = point && !message.retain;
        self.sent.send(message).map_err(|_| Closed)?;
        if goodbye && self.broker.silent_at_the_end || late && self.broker.silent_on_late {
            return Ok(Box::pin(std::future::pending()));
        }
        let answer = if refused || point && self.broker.refuses_points {
            Delivery::Refused("NotAuthorized".to_owned())
        } else if point && self.broker.loses_points {
            Delivery::Unknown
        } else {
            Delivery::Confirmed
        };
        Ok(Box::pin(async { answer }))
    }

    async fn close(self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

/// Lets the publisher do all it has to.
async fn settle() {
    sleep(Duration::from_millis(500)).await;
}

/// A buffer file of the test's own, empty.
fn file(test: &str) -> PathBuf {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{test}.redb"));
    let _ = std::fs::remove_file(&path);
    path
}

struct Setup {
    image: Arc<ProcessImage>,
    status: PartnerStatus,
    connection: watch::Sender<Option<u64>>,
    sent: mpsc::UnboundedReceiver<Message>,
    closed: Arc<AtomicBool>,
    buffer: Arc<Buffer>,
    publisher: Publisher,
}

/// A publisher of two points of the partner `centre`, not connected yet.
async fn setup(test: &str) -> Setup {
    setup_with(&file(test), 1_000_000, Broker::default()).await
}

async fn setup_with(path: &Path, limit: u64, broker: Broker) -> Setup {
    setup_replaying(path, limit, broker, Options::default()).await
}

async fn setup_replaying(path: &Path, limit: u64, broker: Broker, options: Options) -> Setup {
    let foreign = PointId::new("other", "D", "x");
    let image = ProcessImage::new([point("a"), point("b"), foreign]);
    let status = PartnerStatus::new("centre");
    let (connection, receiver) = watch::channel(None);
    let (sender, sent) = mpsc::unbounded_channel();
    let closed = Arc::new(AtomicBool::new(false));
    let link = Fake {
        broker,
        connection: receiver,
        sent: sender,
        closed: Arc::clone(&closed),
    };
    let buffer = Arc::new(Buffer::open(path, limit).unwrap());
    let encoding = Arc::new(Json);
    let records = Arc::clone(&buffer);
    let publisher = Publisher::start(&image, &status, link, encoding, records, options);
    // Every point is taken in before the test goes on.
    settle().await;
    Setup {
        image,
        status,
        connection,
        sent,
        closed,
        buffer,
        publisher,
    }
}

/// A message as a test looks at it.
#[derive(Debug)]
struct Seen {
    /// Below `tase2/v1/`.
    topic: String,
    retained: bool,
    payload: JsonValue,
}

impl Seen {
    /// Topic, value, and whether it is retained.
    fn brief(&self) -> (&str, Option<f64>, bool) {
        (&self.topic, self.payload["v"].as_f64(), self.retained)
    }

    fn number(&self) -> u64 {
        self.payload["seq"].as_u64().unwrap()
    }
}

impl Setup {
    async fn next(&mut self) -> Seen {
        let message = timeout(Duration::from_secs(5), self.sent.recv())
            .await
            .expect("no message")
            .expect("the publisher is gone");
        let payload = checked(&message);
        let topic = message.topic.strip_prefix("tase2/v1/").unwrap();
        // What is retained is what is not late.
        assert_eq!(payload["hist"] == true, !message.retain, "{payload}");
        Seen {
            topic: topic.to_owned(),
            retained: message.retain,
            payload,
        }
    }

    async fn take(&mut self, count: usize) -> Vec<Seen> {
        let mut seen = Vec::new();
        for _ in 0..count {
            seen.push(self.next().await);
        }
        seen
    }

    /// Everything until the publisher has nothing more to say.
    async fn rest(&mut self) -> Vec<Seen> {
        let mut seen = Vec::new();
        while let Ok(next) = timeout(Duration::from_secs(1), self.next()).await {
            seen.push(next);
        }
        seen
    }

    async fn nothing(&mut self) {
        let got = timeout(Duration::from_millis(500), self.sent.recv()).await;
        assert!(got.is_err(), "{got:?}");
    }

    /// How many records still wait for the broker.
    fn waiting(&self) -> usize {
        self.buffer.read("centre", 0, usize::MAX).unwrap().len()
    }
}

fn briefs(seen: &[Seen]) -> Vec<(&str, Option<f64>, bool)> {
    seen.iter().map(Seen::brief).collect()
}

/// The values of `a` among the messages that are late.
fn late_values_of_a(seen: &[Seen]) -> Vec<i64> {
    seen.iter()
        .filter(|seen| !seen.retained && seen.topic == "centre/D/a")
        .map(|seen| seen.payload["v"].as_i64().unwrap())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_is_told_the_status_the_latest_and_then_what_it_has_missed() {
    let mut setup = setup("new-connection").await;
    setup.image.apply([update("a", 1.0)]);
    settle().await;
    setup.image.apply([update("a", 2.0)]);
    settle().await;
    setup.nothing().await;
    assert_eq!(setup.waiting(), 2);

    setup.connection.send_replace(Some(1));
    let status = setup.next().await;
    assert_eq!(
        (status.topic.as_str(), &status.payload["state"]),
        ("centre/$status", &"DISCONNECTED".into())
    );
    // `b` has no value yet, and `x` is another partner's.
    let seen = setup.take(4).await;
    let expected = [
        ("centre/D/a", Some(2.0), true),
        ("centre/D/b", None, true),
        ("centre/D/a", Some(1.0), false),
        ("centre/D/a", Some(2.0), false),
    ];
    assert_eq!(briefs(&seen), expected);
    assert_eq!(seen[1].payload["av"], "WAITING");
    // The same state has the same number.
    assert_eq!(seen[0].number(), seen[3].number());
    setup.nothing().await;
    assert_eq!(setup.waiting(), 0);

    setup
        .status
        .change(|status| status.state = ConnectionState::Active);
    assert_eq!(setup.next().await.payload["state"], "ACTIVE");
    setup.image.apply([update("b", 3.0)]);
    assert_eq!(setup.next().await.brief(), ("centre/D/b", Some(3.0), true));
    settle().await;

    // A new connection, maybe to a broker that has lost everything.
    setup.connection.send_replace(None);
    setup.image.apply([update("b", 4.0)]);
    setup.nothing().await;
    setup.connection.send_replace(Some(2));
    assert_eq!(setup.next().await.topic, "centre/$status");
    let seen = setup.take(3).await;
    let expected = [
        ("centre/D/a", Some(2.0), true),
        ("centre/D/b", Some(4.0), true),
        ("centre/D/b", Some(4.0), false),
    ];
    assert_eq!(briefs(&seen), expected);
    setup.nothing().await;
}

#[tokio::test(start_paused = true)]
async fn old_state_changes_never_stand_in_place_of_newer_ones() {
    let mut setup = setup("state-changes").await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.connection.send_replace(None);
    for bits in [1, 2, 1, 2] {
        setup.image.apply([switch("a", bits)]);
    }
    setup.image.disconnected("centre");
    settle().await;

    setup.connection.send_replace(Some(2));
    assert_eq!(setup.next().await.topic, "centre/$status");
    let seen = setup.rest().await;
    assert_eq!(late_values_of_a(&seen), [1, 2, 1, 2, 2]);
    let retained: Vec<_> = seen.iter().filter(|seen| seen.retained).collect();
    assert_eq!(retained.len(), 2, "{retained:?}");
    for seen in retained {
        assert_eq!(seen.payload["av"], "DISCONNECTED", "{seen:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn what_happens_now_goes_ahead_of_the_replay_which_is_limited() {
    let options = Options {
        replay_per_second: NonZeroU32::new(10).unwrap(),
        ..Options::default()
    };
    let path = file("replay");
    let mut setup = setup_replaying(&path, 1_000_000, Broker::default(), options).await;
    for number in 0..100_u8 {
        setup.image.apply([switch("a", number % 4)]);
    }
    settle().await;
    setup.connection.send_replace(Some(1));
    // Status, the two points and the first of the replay.
    let seen = setup.take(4).await;
    assert!(!seen[3].retained, "{seen:?}");

    setup.image.apply([switch("b", 1)]);
    let started = Instant::now();
    let mut late = 0;
    loop {
        let next = setup.next().await;
        if next.retained {
            assert_eq!(next.brief(), ("centre/D/b", Some(1.0), true));
            break;
        }
        late += 1;
    }
    // It did not wait for the replay, which takes ten seconds.
    assert!(late <= 2, "{late}");
    assert!(started.elapsed() < Duration::from_millis(500));

    let started = Instant::now();
    let rest = setup.rest().await;
    assert_eq!(late + rest.len(), 99);
    assert!(rest.iter().all(|seen| !seen.retained), "{rest:?}");
    let took = started.elapsed() - Duration::from_secs(1);
    assert!(
        took > Duration::from_secs(9) && took < Duration::from_secs(11),
        "{took:?}"
    );
    assert_eq!(setup.waiting(), 0);
}

/// The last retained value of each point.
fn retained(seen: &[Seen]) -> BTreeMap<&str, Option<f64>> {
    seen.iter()
        .filter(|seen| seen.retained && seen.topic != "centre/$status")
        .map(|seen| (seen.topic.as_str(), seen.payload["v"].as_f64()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_value_the_full_buffer_gives_up_at_once_still_reaches_the_broker() {
    let mut setup = setup_with(&file("given-up"), 30_000, Broker::default()).await;
    for bits in (0..400_u32).map(|n| (n % 4) as u8) {
        setup.image.apply([switch("a", bits)]);
    }
    settle().await;
    assert!(setup.publisher.discarded().unwrap().states > 0);
    setup.connection.send_replace(Some(1));
    // Nothing of the backlog is confirmed and out of the way yet, so the only
    // measured value is the first to go.
    setup.image.apply([update("b", 7.0)]);
    let seen = setup.rest().await;
    assert!(setup.publisher.discarded().unwrap().measured > 0);
    assert_eq!(retained(&seen)["centre/D/b"], Some(7.0));
}

#[tokio::test(start_paused = true)]
async fn what_happens_while_the_latest_is_told_comes_after_it() {
    let broker = Broker {
        takes: Duration::from_millis(200),
        ..Broker::default()
    };
    let mut setup = setup_with(&file("meanwhile"), 1_000_000, broker).await;
    setup.connection.send_replace(Some(1));
    sleep(Duration::from_millis(10)).await;
    setup.image.apply([update("a", 1.0), update("b", 2.0)]);
    let seen = setup.rest().await;
    let expected = BTreeMap::from([("centre/D/a", Some(1.0)), ("centre/D/b", Some(2.0))]);
    assert_eq!(retained(&seen), expected, "{:?}", briefs(&seen));
}

#[tokio::test(start_paused = true)]
async fn only_a_few_late_records_wait_for_the_broker() {
    let broker = Broker {
        silent_on_late: true,
        ..Broker::default()
    };
    let mut setup = setup_with(&file("few-late"), 1_000_000, broker).await;
    for number in 0..100_u8 {
        setup.image.apply([switch("a", number % 4)]);
    }
    settle().await;
    setup.connection.send_replace(Some(1));
    let seen = setup.rest().await;
    let late = seen
        .iter()
        .filter(|seen| !seen.retained && seen.topic != "centre/$status");
    assert_eq!(late.count(), 16);
    // What happens now still goes.
    setup.image.apply([switch("b", 1)]);
    assert_eq!(setup.next().await.brief(), ("centre/D/b", Some(1.0), true));
}

#[tokio::test(start_paused = true)]
async fn what_is_sent_twice_is_known_by_its_number() {
    let broker = Broker {
        loses_points: true,
        ..Broker::default()
    };
    let mut setup = setup_with(&file("twice"), 1_000_000, broker).await;
    setup.image.apply([switch("a", 1), switch("b", 2)]);
    settle().await;
    setup.image.apply([switch("a", 3)]);
    settle().await;
    let mut seen = Vec::new();
    for connection in 1..=3 {
        setup.connection.send_replace(Some(connection));
        seen.extend(setup.rest().await);
    }
    // Three connections tell the same three states, and nothing else.
    let mut states = BTreeMap::new();
    for seen in seen.iter().filter(|seen| seen.topic != "centre/$status") {
        let state = (seen.topic.clone(), seen.payload["v"].as_i64());
        assert_eq!(
            *states.entry(seen.number()).or_insert(state.clone()),
            state,
            "one number for two states"
        );
    }
    assert_eq!(states.len(), 3, "{states:?}");
}

#[tokio::test(start_paused = true)]
async fn an_outage_with_a_restart_loses_no_state_change() {
    let path = file("restart");
    let mut before = setup_with(&path, 1_000_000, Broker::default()).await;
    for bits in [1, 2, 3, 0] {
        before.image.apply([switch("a", bits)]);
    }
    settle().await;
    // The last one is not even written yet when the gateway stops.
    before.image.apply([switch("a", 1)]);
    before.publisher.stop().await;
    assert!(before.sent.try_recv().is_err());
    drop(before.buffer);

    let mut after = setup_with(&path, 1_000_000, Broker::default()).await;
    after.image.apply([switch("a", 2)]);
    settle().await;
    after.connection.send_replace(Some(1));
    after.next().await;
    let seen = after.rest().await;
    assert_eq!(late_values_of_a(&seen), [1, 2, 3, 0, 1, 2]);
    // The latest is from this run, and each state has a number of its own.
    let retained = seen.iter().find(|seen| seen.retained).unwrap();
    assert_eq!(retained.brief(), ("centre/D/a", Some(2.0), true));
    let numbers: BTreeSet<_> = seen
        .iter()
        .filter(|seen| !seen.retained)
        .map(Seen::number)
        .collect();
    assert_eq!(numbers.len(), 6, "{seen:?}");
    assert_eq!(after.waiting(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_record_stays_until_the_broker_confirms_it() {
    let broker = Broker {
        loses_points: true,
        ..Broker::default()
    };
    let mut setup = setup_with(&file("unconfirmed"), 1_000_000, broker).await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.image.apply([switch("a", 1)]);
    let first = setup.next().await;
    settle().await;
    assert_eq!(setup.waiting(), 1);

    setup.connection.send_replace(Some(2));
    let seen = setup.take(4).await;
    let again = seen
        .iter()
        .find(|seen| !seen.retained && seen.topic != "centre/$status");
    assert_eq!(again.unwrap().number(), first.number());
    settle().await;
    assert_eq!(setup.waiting(), 1);
}

#[tokio::test(start_paused = true)]
async fn when_the_buffer_is_full_measured_values_go_first() {
    let mut setup = setup_with(&file("full"), 3_000, Broker::default()).await;
    for bits in [1, 2, 3] {
        setup.image.apply([switch("b", bits)]);
    }
    settle().await;
    for value in 0..30_u8 {
        setup.image.apply([update("a", value.into())]);
        settle().await;
    }
    let discarded = setup.publisher.discarded().unwrap();
    assert!(
        discarded.measured > 0 && discarded.states == 0,
        "{discarded:?}"
    );

    setup.connection.send_replace(Some(1));
    setup.next().await;
    let seen = setup.rest().await;
    let late = |topic| {
        seen.iter()
            .filter(move |seen| !seen.retained && seen.topic == topic)
            .map(|seen| seen.payload["v"].as_f64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(late("centre/D/b"), [1.0, 2.0, 3.0]);
    let values = late("centre/D/a");
    assert_eq!(values.len() as u64, 30 - discarded.measured);
    assert_eq!(values.last(), Some(&29.0));
}

#[tokio::test(start_paused = true)]
async fn a_lost_partner_reaches_the_broker_and_a_stopped_gateway_says_so() {
    let mut setup = setup("lost-partner").await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.image.apply([update("a", 1.0)]);
    setup.next().await;
    setup.image.disconnected("centre");
    for seen in setup.take(2).await {
        assert_eq!(
            (&seen.payload["q"], &seen.payload["av"]),
            (&"NOTVALID".into(), &"DISCONNECTED".into())
        );
    }

    setup.publisher.stop().await;
    let message = setup.sent.recv().await.unwrap();
    assert_eq!(message.topic, "tase2/v1/centre/$status");
    assert_eq!(checked(&message), serde_json::json!({ "state": "OFFLINE" }));
    assert!(setup.closed.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn an_unconfirmed_goodbye_is_left_to_the_last_will() {
    let broker = Broker {
        silent_at_the_end: true,
        ..Broker::default()
    };
    let mut setup = setup_with(&file("goodbye"), 1_000_000, broker).await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.publisher.stop().await;
    // Taking leave would have told the broker to drop the last will.
    assert!(!setup.closed.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn what_the_broker_refuses_is_counted_and_stays() {
    let broker = Broker {
        refuses_points: true,
        ..Broker::default()
    };
    let mut setup = setup_with(&file("refused"), 1_000_000, broker).await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.image.apply([switch("a", 1)]);
    setup.next().await;
    setup.nothing().await;
    assert_eq!(setup.publisher.refused(), 3);
    assert_eq!(setup.waiting(), 1);
}

#[tokio::test(start_paused = true)]
async fn what_the_broker_refuses_does_not_crowd_out_what_it_takes() {
    let broker = Broker {
        refuses: Some("/b"),
        ..Broker::default()
    };
    // Room for about a dozen records.
    let mut setup = setup_with(&file("crowded"), 3_000, broker).await;
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    for bits in (0..40_u8).map(|n| n % 4) {
        setup.image.apply([switch("b", bits)]);
        settle().await;
    }
    setup.rest().await;
    let discarded = setup.publisher.discarded().unwrap();
    assert!(discarded.states > 0, "{discarded:?}");

    for value in 0..10_u8 {
        setup.image.apply([update("a", value.into())]);
        settle().await;
    }
    let seen = setup.rest().await;
    let values: Vec<_> = seen.iter().map(Seen::brief).collect();
    let expected: Vec<_> = (0..10)
        .map(|value| ("centre/D/a", Some(f64::from(value)), true))
        .collect();
    assert_eq!(values, expected);
    assert_eq!(setup.publisher.discarded().unwrap().measured, 0);
}

#[tokio::test(start_paused = true)]
async fn a_backlog_longer_than_one_read_arrives_whole() {
    let mut setup = setup("long-backlog").await;
    let changes: Vec<u8> = (0..700_u32).map(|n| (n % 3) as u8 + 1).collect();
    for &bits in &changes {
        setup.image.apply([switch("a", bits)]);
    }
    settle().await;
    setup.connection.send_replace(Some(1));
    setup.next().await;
    let seen = setup.rest().await;
    let expected: Vec<_> = changes.iter().map(|&bits| i64::from(bits)).collect();
    assert_eq!(late_values_of_a(&seen), expected);
    assert_eq!(setup.waiting(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_status_that_keeps_changing_leaves_room_for_the_points() {
    let broker = Broker {
        takes: Duration::from_millis(50),
        ..Broker::default()
    };
    let mut setup = setup_with(&file("busy-status"), 1_000_000, broker).await;
    setup.image.apply([update("a", 1.0)]);
    settle().await;
    let status = setup.status.clone();
    let changing = tokio::spawn(async move {
        loop {
            status.change(|status| status.errors.bad_messages += 1);
            sleep(Duration::from_millis(10)).await;
        }
    });
    setup.connection.send_replace(Some(1));
    let seen = setup.take(10).await;
    let points = seen.iter().filter(|seen| seen.topic != "centre/$status");
    assert_eq!(points.count(), 3, "{:?}", briefs(&seen));
    changing.abort();
}

#[tokio::test(start_paused = true)]
async fn a_broker_that_is_not_there_does_not_hold_up_the_end() {
    let setup = setup("no-broker").await;
    setup.image.apply([update("a", 1.0)]);
    timeout(Duration::from_secs(1), setup.publisher.stop())
        .await
        .expect("stops at once");
}

#[tokio::test]
async fn the_point_list_says_which_points_are_published_and_where() {
    let mut off = Point::new(point("a"), PointKind::Real);
    off.mapping.mqtt = false;
    let mut moved = Point::new(point("b"), PointKind::Real);
    moved.mapping.mqtt_topic = Some("plant/b".to_owned());
    let options = Options {
        routes: Arc::new(Routes::new(&[off, moved])),
        ..Options::default()
    };
    let path = file("routes");
    let mut setup = setup_replaying(&path, 1_000_000, Broker::default(), options).await;
    setup.image.apply([update("a", 1.0), update("b", 2.0)]);
    settle().await;
    setup.connection.send_replace(Some(1));
    let status = setup.sent.recv().await.unwrap();
    assert!(status.topic.ends_with("$status"));
    // The latest, then what was stored before the connection: of b only.
    let mut topics = Vec::new();
    while let Ok(Some(message)) = timeout(Duration::from_secs(1), setup.sent.recv()).await {
        topics.push(message.topic);
    }
    assert!(!topics.is_empty());
    assert!(topics.iter().all(|topic| topic == "plant/b"), "{topics:?}");
    setup.publisher.stop().await;
}

/// Records `a` and `b` without a broker, then starts again with `off` switched
/// off and connects: what is sent, and what stays in the buffer.
async fn restarted_without(test: &str, off: &[&str]) -> (Vec<String>, u64) {
    let path = file(test);
    let first = setup_with(&path, 1_000_000, Broker::default()).await;
    first.image.apply([update("a", 1.0), update("b", 2.0)]);
    settle().await;
    first.publisher.stop().await;
    drop(first.buffer);
    drop(first.sent);

    let points: Vec<_> = ["a", "b"]
        .iter()
        .map(|name| {
            let mut listed = Point::new(point(name), PointKind::Real);
            listed.mapping.mqtt = !off.contains(name);
            listed
        })
        .collect();
    let options = Options {
        routes: Arc::new(Routes::new(&points)),
        ..Options::default()
    };
    let mut setup = setup_replaying(&path, 1_000_000, Broker::default(), options).await;
    setup.connection.send_replace(Some(1));
    let mut topics = Vec::new();
    while let Ok(Some(message)) = timeout(Duration::from_secs(1), setup.sent.recv()).await {
        topics.push(message.topic);
    }
    let held = setup.buffer.used("centre").unwrap();
    setup.publisher.stop().await;
    (topics, held)
}

#[tokio::test]
async fn what_waits_of_a_point_that_was_switched_off_is_dropped() {
    let (topics, held) = restarted_without("dropped-one", &["a"]).await;
    assert!(
        topics.iter().any(|topic| topic.ends_with("/b")),
        "{topics:?}"
    );
    assert!(
        !topics.iter().any(|topic| topic.ends_with("/a")),
        "{topics:?}"
    );
    assert_eq!(held, 0);
}

#[tokio::test]
async fn with_every_point_switched_off_the_status_still_goes_out_and_the_buffer_empties() {
    let (topics, held) = restarted_without("dropped-all", &["a", "b"]).await;
    assert_eq!(topics, ["tase2/v1/centre/$status"]);
    assert_eq!(held, 0);
}

/// Every message there is to be had, as it goes over the link.
async fn raw(sent: &mut mpsc::UnboundedReceiver<Message>) -> Vec<Message> {
    let mut messages = Vec::new();
    while let Ok(Some(message)) = timeout(Duration::from_secs(1), sent.recv()).await {
        messages.push(message);
    }
    messages
}

/// The topics that were cleared of what a broker retains.
fn cleared(messages: &[Message]) -> BTreeSet<&str> {
    let empty = messages
        .iter()
        .filter(|message| message.payload.is_empty() && message.retain);
    empty.map(|message| message.topic.as_str()).collect()
}

fn listed(name: &str) -> Point {
    Point::new(point(name), PointKind::Real)
}

/// As [`setup`], with a point list that says which points there are.
async fn with_list(test: &str) -> Setup {
    let options = Options {
        routes: Arc::new(Routes::new(&[listed("a"), listed("b")])),
        ..Options::default()
    };
    setup_replaying(&file(test), 1_000_000, Broker::default(), options).await
}

#[tokio::test]
async fn another_point_list_moves_points_and_clears_the_topics_left() {
    let mut setup = with_list("reroute").await;
    setup.connection.send_replace(Some(1));
    setup.image.apply([update("a", 1.0), update("b", 2.0)]);
    let before: Vec<_> = raw(&mut setup.sent).await;
    let topic_of = |name: &str| {
        let end = format!("/{name}");
        let message = before.iter().find(|message| message.topic.ends_with(&end));
        message.expect(name).topic.clone()
    };
    let (a, b) = (topic_of("a"), topic_of("b"));

    let mut moved = listed("a");
    moved.mapping.mqtt_topic = Some("plant/a".to_owned());
    let mut off = listed("b");
    off.mapping.mqtt = false;
    setup
        .publisher
        .reroute(Arc::new(Routes::new(&[moved, off])));
    let messages = raw(&mut setup.sent).await;
    assert_eq!(cleared(&messages), BTreeSet::from([a.as_str(), b.as_str()]));
    let told = messages
        .iter()
        .any(|message| message.topic == "plant/a" && message.retain && !message.payload.is_empty());
    assert!(told, "{messages:?}");

    // What is switched off is not published any more.
    setup.image.apply([update("a", 3.0), update("b", 4.0)]);
    let topics: BTreeSet<_> = raw(&mut setup.sent)
        .await
        .into_iter()
        .map(|message| message.topic)
        .collect();
    assert_eq!(topics, BTreeSet::from(["plant/a".to_owned()]));
    setup.publisher.stop().await;
}

#[tokio::test]
async fn what_is_retained_of_a_partner_that_is_gone_is_cleared() {
    let mut setup = with_list("retire").await;
    setup.connection.send_replace(Some(1));
    setup.image.apply([update("a", 1.0), update("b", 2.0)]);
    let published: BTreeSet<_> = raw(&mut setup.sent)
        .await
        .into_iter()
        .map(|message| message.topic)
        .collect();
    assert_eq!(published.len(), 3, "{published:?}");
    setup.publisher.stop().await;

    let (connection, receiver) = watch::channel(Some(1));
    let (sender, mut sent) = mpsc::unbounded_channel();
    let link = Fake {
        broker: Broker::default(),
        connection: receiver,
        sent: sender,
        closed: Arc::new(AtomicBool::new(false)),
    };
    let (_stop, stopped) = watch::channel(false);
    let (_routes, routes) = watch::channel(Arc::new(Routes::new(&[])));
    let buffer = Arc::clone(&setup.buffer);
    let clearing = gw_mqtt::retire("centre".to_owned(), link, buffer, routes, stopped);
    timeout(Duration::from_secs(5), clearing)
        .await
        .expect("it ends once all is cleared");
    drop(connection);
    let messages = raw(&mut sent).await;
    let expected: BTreeSet<_> = published.iter().map(String::as_str).collect();
    assert_eq!(cleared(&messages), expected);
    assert_eq!(
        setup.buffer.partners_with_topics().unwrap(),
        Vec::<String>::new()
    );
}
