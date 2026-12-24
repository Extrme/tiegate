//! What the publisher sends, and when, over a link of the test's own.
#![forbid(unsafe_code)]

mod common;

use std::sync::Arc;
use std::time::Duration;

use gw_core::image::ProcessImage;
use gw_core::status::{ConnectionState, PartnerStatus};
use gw_mqtt::{Closed, Json, Link, Message, Publisher, Receipt, Sequence};
use serde_json::Value as JsonValue;
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;

use common::*;

struct Fake {
    connection: watch::Receiver<Option<u64>>,
    sent: mpsc::UnboundedSender<Message>,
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
        self.sent.send(message).map_err(|_| Closed)?;
        Ok(Box::pin(async { true }))
    }

    async fn close(self) {}
}

struct Setup {
    image: Arc<ProcessImage>,
    status: PartnerStatus,
    connection: watch::Sender<Option<u64>>,
    sent: mpsc::UnboundedReceiver<Message>,
    publisher: Publisher,
}

/// A publisher of two points of the partner `centre`, not connected yet.
fn setup() -> Setup {
    let foreign = gw_core::point::PointId::new("other", "D", "x");
    let points = [point("a"), point("b"), foreign.clone()];
    let image = ProcessImage::new(points.clone());
    let status = PartnerStatus::new("centre");
    let (connection, receiver) = watch::channel(None);
    let (sender, sent) = mpsc::unbounded_channel();
    let link = Fake {
        connection: receiver,
        sent: sender,
    };
    let encoding = Arc::new(Json);
    let sequence = Sequence::default();
    let publisher = Publisher::start(&image, points, &status, link, encoding, sequence);
    Setup {
        image,
        status,
        connection,
        sent,
        publisher,
    }
}

impl Setup {
    /// The next message: its topic below `tase2/v1/`, and its payload.
    async fn next(&mut self) -> (String, JsonValue) {
        let message = timeout(Duration::from_secs(5), self.sent.recv())
            .await
            .expect("no message")
            .expect("the publisher is gone");
        let payload = checked(&message);
        let topic = message.topic.strip_prefix("tase2/v1/").unwrap();
        (topic.to_owned(), payload)
    }

    async fn nothing(&mut self) {
        let got = timeout(Duration::from_millis(100), self.sent.recv()).await;
        assert!(got.is_err(), "{got:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_new_connection_is_told_the_status_and_the_latest_of_every_point() {
    let mut setup = setup();
    setup.image.apply([update("a", 1.0), update("a", 2.0)]);
    setup.nothing().await;

    setup.connection.send_replace(Some(1));
    let (topic, payload) = setup.next().await;
    assert_eq!(
        (topic.as_str(), &payload["state"]),
        ("centre/$status", &"DISCONNECTED".into())
    );
    // `b` has no value yet, and `x` is another partner's.
    let (topic, payload) = setup.next().await;
    assert_eq!(
        (topic.as_str(), payload["v"].as_f64()),
        ("centre/D/a", Some(2.0))
    );
    // What waited since before the connection follows.
    let (topic, payload) = setup.next().await;
    assert_eq!(
        (topic.as_str(), payload["v"].as_f64()),
        ("centre/D/a", Some(2.0))
    );
    setup.nothing().await;

    setup
        .status
        .change(|status| status.state = ConnectionState::Active);
    let (_, payload) = setup.next().await;
    assert_eq!(payload["state"], "ACTIVE");
    setup.image.apply([update("b", 3.0)]);
    let (topic, payload) = setup.next().await;
    assert_eq!(
        (topic.as_str(), payload["v"].as_f64()),
        ("centre/D/b", Some(3.0))
    );

    // A new connection, maybe to a broker that has lost everything.
    setup.connection.send_replace(None);
    setup.image.apply([update("b", 4.0)]);
    setup.nothing().await;
    setup.connection.send_replace(Some(2));
    let (topic, _) = setup.next().await;
    assert_eq!(topic, "centre/$status");
    let mut latest = Vec::new();
    let mut numbers = Vec::new();
    for _ in 0..3 {
        let (topic, payload) = setup.next().await;
        latest.push((topic, payload["v"].as_f64().unwrap()));
        numbers.push(payload["seq"].as_u64().unwrap());
    }
    let expected = [
        ("centre/D/a", 2.0),
        ("centre/D/b", 4.0),
        ("centre/D/b", 4.0),
    ];
    assert_eq!(latest, expected.map(|(topic, v)| (topic.to_owned(), v)));
    assert!(numbers.is_sorted_by(|a, b| a < b), "{numbers:?}");
    setup.nothing().await;
}

#[tokio::test(start_paused = true)]
async fn a_lost_partner_reaches_the_broker_and_a_stopped_gateway_says_so() {
    let mut setup = setup();
    setup.connection.send_replace(Some(1));
    setup.next().await;
    setup.image.apply([update("a", 1.0)]);
    setup.next().await;
    setup.image.disconnected("centre");
    let (mut quality, mut waiting) = (Vec::new(), 2);
    while waiting > 0 {
        let (topic, payload) = setup.next().await;
        quality.push((topic, payload["q"].clone(), payload["av"].clone()));
        waiting -= 1;
    }
    assert!(
        quality
            .iter()
            .all(|(_, q, av)| q == "NOTVALID" && av == "DISCONNECTED"),
        "{quality:?}"
    );

    setup.publisher.stop().await;
    let message = setup.sent.recv().await.unwrap();
    assert_eq!(message.topic, "tase2/v1/centre/$status");
    assert_eq!(checked(&message), serde_json::json!({ "state": "OFFLINE" }));
}

#[tokio::test(start_paused = true)]
async fn a_broker_that_is_not_there_does_not_hold_up_the_end() {
    let setup = setup();
    setup.image.apply([update("a", 1.0)]);
    timeout(Duration::from_secs(1), setup.publisher.stop())
        .await
        .expect("stops at once");
}
