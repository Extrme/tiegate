//! What the publisher sends, and when, over a link of the test's own.
#![forbid(unsafe_code)]

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gw_core::image::ProcessImage;
use gw_core::status::{ConnectionState, PartnerStatus};
use gw_mqtt::{Closed, Delivery, Json, Link, Message, Publisher, Receipt, Sequence};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, watch};
use tokio::time::{sleep, timeout};

use common::*;

/// How the broker behind the link behaves.
#[derive(Debug, Clone, Copy, Default)]
struct Broker {
    /// What it answers to the topics of points.
    refuses_points: bool,
    /// Whether it ever confirms that the gateway is going.
    silent_at_the_end: bool,
    /// How long it takes for each message.
    takes: Duration,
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
        self.sent.send(message).map_err(|_| Closed)?;
        if goodbye && self.broker.silent_at_the_end {
            return Ok(Box::pin(std::future::pending()));
        }
        let answer = if point && self.broker.refuses_points {
            Delivery::Refused("NotAuthorized".to_owned())
        } else {
            Delivery::Confirmed
        };
        Ok(Box::pin(async { answer }))
    }

    async fn close(self) {
        self.closed.store(true, Ordering::Relaxed);
    }
}

struct Setup {
    image: Arc<ProcessImage>,
    status: PartnerStatus,
    connection: watch::Sender<Option<u64>>,
    sent: mpsc::UnboundedReceiver<Message>,
    closed: Arc<AtomicBool>,
    publisher: Publisher,
}

/// A publisher of two points of the partner `centre`, not connected yet.
fn setup() -> Setup {
    setup_with(Broker::default())
}

fn setup_with(broker: Broker) -> Setup {
    let foreign = gw_core::point::PointId::new("other", "D", "x");
    let points = [point("a"), point("b"), foreign.clone()];
    let image = ProcessImage::new(points.clone());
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
    let encoding = Arc::new(Json);
    let sequence = Sequence::default();
    let publisher = Publisher::start(&image, points, &status, link, encoding, sequence);
    Setup {
        image,
        status,
        connection,
        sent,
        closed,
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

    async fn nothing(&mut self) {
        let got = timeout(Duration::from_millis(100), self.sent.recv()).await;
        assert!(got.is_err(), "{got:?}");
    }
}

fn briefs(seen: &[Seen]) -> Vec<(&str, Option<f64>, bool)> {
    seen.iter().map(Seen::brief).collect()
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_is_told_the_status_what_is_late_and_the_latest_of_every_point() {
    let mut setup = setup();
    setup.image.apply([update("a", 1.0), update("a", 2.0)]);
    setup.nothing().await;

    setup.connection.send_replace(Some(1));
    let status = setup.next().await;
    assert_eq!(
        (status.topic.as_str(), &status.payload["state"]),
        ("centre/$status", &"DISCONNECTED".into())
    );
    // `b` has no value yet, and `x` is another partner's.
    let seen = setup.take(3).await;
    let expected = [
        ("centre/D/a", Some(2.0), false),
        ("centre/D/a", Some(2.0), true),
        ("centre/D/b", None, true),
    ];
    assert_eq!(briefs(&seen), expected);
    assert_eq!(seen[2].payload["av"], "WAITING");
    setup.nothing().await;

    setup
        .status
        .change(|status| status.state = ConnectionState::Active);
    assert_eq!(setup.next().await.payload["state"], "ACTIVE");
    setup.image.apply([update("b", 3.0)]);
    assert_eq!(setup.next().await.brief(), ("centre/D/b", Some(3.0), true));

    // A new connection, maybe to a broker that has lost everything.
    setup.connection.send_replace(None);
    setup.image.apply([update("b", 4.0)]);
    setup.nothing().await;
    setup.connection.send_replace(Some(2));
    assert_eq!(setup.next().await.topic, "centre/$status");
    let seen = setup.take(3).await;
    let expected = [
        ("centre/D/b", Some(4.0), false),
        ("centre/D/a", Some(2.0), true),
        ("centre/D/b", Some(4.0), true),
    ];
    assert_eq!(briefs(&seen), expected);
    let numbers: Vec<_> = seen.iter().map(|s| s.payload["seq"].as_u64()).collect();
    assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
    setup.nothing().await;
}

#[tokio::test(start_paused = true)]
async fn old_state_changes_never_stand_in_place_of_newer_ones() {
    let mut setup = setup();
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.connection.send_replace(None);
    for bits in [1, 2, 1, 2] {
        setup.image.apply([switch("a", bits)]);
    }
    setup.image.disconnected("centre");

    setup.connection.send_replace(Some(2));
    assert_eq!(setup.next().await.topic, "centre/$status");
    let mut late = Vec::new();
    let mut retained = Vec::new();
    while let Ok(seen) = timeout(Duration::from_millis(100), setup.next()).await {
        match seen.retained {
            true => retained.push(seen),
            false => late.push(seen),
        }
    }
    let of_a: Vec<_> = late
        .iter()
        .filter(|seen| seen.topic == "centre/D/a")
        .map(|seen| seen.payload["v"].as_i64())
        .collect();
    assert_eq!(of_a, [1, 2, 1, 2, 2].map(Some));
    assert_eq!(retained.len(), 2, "{retained:?}");
    for seen in &retained {
        assert_eq!(seen.payload["av"], "DISCONNECTED", "{seen:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_lost_partner_reaches_the_broker_and_a_stopped_gateway_says_so() {
    let mut setup = setup();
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
    let mut setup = setup_with(Broker {
        silent_at_the_end: true,
        ..Broker::default()
    });
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.publisher.stop().await;
    // Taking leave would have told the broker to drop the last will.
    assert!(!setup.closed.load(Ordering::Relaxed));
}

#[tokio::test(start_paused = true)]
async fn what_the_broker_refuses_is_counted() {
    let mut setup = setup_with(Broker {
        refuses_points: true,
        ..Broker::default()
    });
    setup.connection.send_replace(Some(1));
    setup.take(3).await;
    setup.nothing().await;
    assert_eq!(setup.publisher.refused(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_status_that_keeps_changing_leaves_room_for_the_points() {
    let mut setup = setup_with(Broker {
        takes: Duration::from_millis(50),
        ..Broker::default()
    });
    let status = setup.status.clone();
    let changing = tokio::spawn(async move {
        loop {
            status.change(|status| status.errors.bad_messages += 1);
            sleep(Duration::from_millis(10)).await;
        }
    });
    setup.connection.send_replace(Some(1));
    setup.image.apply([update("a", 1.0)]);
    let seen = setup.take(10).await;
    let points = seen.iter().filter(|seen| seen.topic != "centre/$status");
    assert!(points.count() >= 3, "{:?}", briefs(&seen));
    changing.abort();
}

#[tokio::test(start_paused = true)]
async fn a_broker_that_is_not_there_does_not_hold_up_the_end() {
    let setup = setup();
    setup.image.apply([update("a", 1.0)]);
    timeout(Duration::from_secs(1), setup.publisher.stop())
        .await
        .expect("stops at once");
}
