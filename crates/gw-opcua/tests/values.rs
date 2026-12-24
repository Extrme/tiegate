#![forbid(unsafe_code)]

mod common;

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use gw_core::config::{Point, PointKind};
use gw_core::image::ProcessImage;
use gw_core::point::{Cause, Origin, PointId, PointUpdate, Quality, State, Validity, Value};
use gw_opcua::{NAMESPACE, Server, Settings, identifier};
use opcua::client::{Client, Session};
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    DataValue, DateTime, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn,
    Variant,
};
use tokio::time::timeout;

use common::*;

struct Gateway {
    server: Server,
    image: Arc<ProcessImage>,
    session: Arc<Session>,
    index: u16,
    _client: Client,
}

/// A server that follows an image of `points`, and a client it trusts.
async fn gateway(test: &str, points: &[Point]) -> Gateway {
    let folder = folder(test);
    certificate(&folder, "operator");
    let settings = Settings {
        listen: "127.0.0.1:0".parse().unwrap(),
        host: "127.0.0.1".to_owned(),
        pki: folder.join("server"),
        users: vec![folder.join("operator.der")],
    };
    let mut server = Server::start(settings, points).await.unwrap();
    let image = ProcessImage::new(points.iter().map(|point| point.id.clone()));
    server.follow(image.subscribe("opcua", 1_000));

    let url = format!("opc.tcp://{}/", server.address());
    let mut client = client(&folder, "client", 0);
    let policy = SecurityPolicy::Basic256Sha256;
    let mode = MessageSecurityMode::SignAndEncrypt;
    let refused = connect(&mut client, &url, policy, mode, user(&folder, "operator")).await;
    assert!(refused.is_none());
    assert_eq!(trust_rejected(&folder.join("server")), 1);
    let session = connect(&mut client, &url, policy, mode, user(&folder, "operator"))
        .await
        .expect("the client is trusted now");
    let read = ReadValueId::new_value(NodeId::new(0, 2255_u32));
    let namespaces = session
        .read(&[read], TimestampsToReturn::Neither, 0.0)
        .await
        .unwrap();
    let Some(Variant::Array(array)) = &namespaces[0].value else {
        panic!("no namespaces")
    };
    let index = array
        .values
        .iter()
        .position(|uri| matches!(uri, Variant::String(uri) if uri.as_ref() == NAMESPACE))
        .unwrap();
    Gateway {
        server,
        image,
        session,
        index: u16::try_from(index).unwrap(),
        _client: client,
    }
}

impl Gateway {
    fn node(&self, point: &PointId) -> NodeId {
        NodeId::new(self.index, identifier(point))
    }

    fn quality_node(&self, point: &PointId) -> NodeId {
        NodeId::new(self.index, format!("{}/Quality", identifier(point)))
    }

    async fn read(&self, node: NodeId) -> DataValue {
        let read = ReadValueId::new_value(node);
        let mut values = self
            .session
            .read(&[read], TimestampsToReturn::Both, 0.0)
            .await
            .unwrap();
        values.remove(0)
    }

    /// The value of `point` once it has the status `expected`.
    async fn read_once(&self, point: &PointId, expected: StatusCode) -> DataValue {
        let reading = async {
            loop {
                let value = self.read(self.node(point)).await;
                if value.status.unwrap_or(StatusCode::Good) == expected {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        timeout(Duration::from_secs(10), reading)
            .await
            .unwrap_or_else(|_| panic!("{point} never read as {expected}"))
    }
}

fn point(partner: &str, name: &str, kind: PointKind) -> Point {
    Point {
        id: PointId::new(partner, "D", name),
        kind,
    }
}

/// 2023-11-14T22:13:20.25Z.
fn then() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(1_700_000_000_250)
}

fn then_opcua() -> DateTime {
    DateTime::ymd_hms_nano(2023, 11, 14, 22, 13, 20, 250_000_000)
}

fn update(point: &PointId, value: Value, validity: Validity, origin: Origin) -> PointUpdate {
    PointUpdate {
        point: point.clone(),
        value,
        quality: Quality {
            validity,
            origin,
            normal_value: false,
            time_valid: true,
        },
        source_time: Some(then()),
        received_at: SystemTime::now(),
        cause: Cause::Change,
    }
}

fn switch(point: &PointId, bits: u8) -> PointUpdate {
    let value = Value::State(State::new(bits).unwrap());
    update(point, value, Validity::Valid, Origin::Telemetered)
}

fn words(value: &DataValue) -> String {
    let Some(Variant::String(words)) = &value.value else {
        panic!("{value:?} is not text")
    };
    words.as_ref().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn every_row_of_the_mapping_is_read_with_value_status_and_time() {
    use Origin::{Calculated, Entered, Estimated, Telemetered};
    use Validity::{Held, NotValid, Suspect, Valid};
    let rows = [
        (Valid, Telemetered, StatusCode::Good),
        (Valid, Calculated, StatusCode::Good),
        (Valid, Entered, StatusCode::GoodLocalOverride),
        (Valid, Estimated, StatusCode::Uncertain),
        (Held, Telemetered, StatusCode::UncertainLastUsableValue),
        (Suspect, Entered, StatusCode::Uncertain),
        (NotValid, Calculated, StatusCode::Bad),
    ];
    let mut points: Vec<_> = (0..rows.len())
        .map(|row| point("a", &format!("p{row}"), PointKind::Real))
        .collect();
    points.push(point("a", "tap", PointKind::Discrete));
    points.push(point("a", "breaker", PointKind::State));
    points.push(point("lost", "p", PointKind::Real));
    points.push(point("a", "missing", PointKind::Real));
    let gateway = gateway("rows", &points).await;
    let id = |number: usize| &points[number].id;

    let updates = rows.iter().enumerate().map(|(row, (validity, origin, _))| {
        let value = Value::Real(row as f32 + 0.5);
        update(id(row), value, *validity, *origin)
    });
    gateway.image.apply(updates);
    for (row, (_, _, status)) in rows.into_iter().enumerate() {
        let got = gateway.read_once(id(row), status).await;
        assert_eq!(
            got.value,
            Some(Variant::Float(row as f32 + 0.5)),
            "{status}"
        );
        assert_eq!(got.source_timestamp, Some(then_opcua()), "{status}");
    }
    let quality = gateway.read(gateway.quality_node(id(5))).await;
    assert_eq!(words(&quality), "SUSPECT, ENTERED");

    let (tap, breaker, lost, missing) = (id(7), id(8), id(9), id(10));
    let discrete = update(tap, Value::Discrete(-3), Valid, Telemetered);
    let mut unsure_time = switch(breaker, 2);
    unsure_time.quality.time_valid = false;
    unsure_time.quality.normal_value = true;
    let kept = update(lost, Value::Real(7.0), Valid, Telemetered);
    gateway.image.apply([discrete, unsure_time, kept]);
    let got = gateway.read_once(tap, StatusCode::Good).await;
    assert_eq!(got.value, Some(Variant::Int32(-3)));
    // The partner does not vouch for its time: none is given.
    let got = gateway.read_once(breaker, StatusCode::Good).await;
    assert_eq!(
        (got.value, got.source_timestamp),
        (Some(Variant::Byte(2)), None)
    );
    let quality = gateway.read(gateway.quality_node(breaker)).await;
    assert_eq!(
        words(&quality),
        "VALID, TELEMETERED, NORMAL_VALUE, TIME_INVALID"
    );

    gateway.read_once(lost, StatusCode::Good).await;
    gateway.image.disconnected("lost");
    let got = gateway
        .read_once(lost, StatusCode::BadNoCommunication)
        .await;
    assert_eq!(got.value, Some(Variant::Float(7.0)));
    // The time of the loss, not the partner's.
    assert!(got.source_timestamp.unwrap() > then_opcua(), "{got:?}");
    assert!(gateway.image.not_at_partner(missing));
    let got = gateway
        .read_once(missing, StatusCode::BadConfigurationError)
        .await;
    assert!(matches!(got.value, None | Some(Variant::Empty)), "{got:?}");
    assert!(got.source_timestamp.unwrap() > then_opcua(), "{got:?}");
    gateway.server.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn every_change_of_a_state_point_reaches_a_client_that_asks_for_all() {
    let points = [point("a", "breaker", PointKind::State)];
    let gateway = gateway("changes", &points).await;
    let id = &points[0].id;
    let node = gateway.node(id);
    let mut values = follow(&gateway.session, std::slice::from_ref(&node), 10, 0.0).await;
    next(&mut values).await;

    // In one step and with one source time, which tells them apart least.
    gateway
        .image
        .apply([1, 2, 1, 2, 3].map(|bits| switch(id, bits)));
    // Equal ones are dropped by the image, not these.
    for expected in [1, 2, 1, 2, 3] {
        let (_, got) = next(&mut values).await;
        assert_eq!(got.value, Some(Variant::Byte(expected)));
    }
}

/// Everything that arrives until a second passes without anything.
async fn until_quiet(values: &mut Values) -> Vec<(NodeId, DataValue)> {
    let mut received = Vec::new();
    while let Ok(Some(value)) = timeout(Duration::from_secs(1), values.recv()).await {
        received.push(value);
    }
    received
}

fn last_of(received: &[(NodeId, DataValue)], node: &NodeId) -> DataValue {
    let found = received.iter().rev().find(|(of, _)| of == node);
    found
        .unwrap_or_else(|| panic!("nothing of {node}"))
        .1
        .clone()
}

/// The sampling intervals clients ask for: the publishing interval, none, and
/// one of their own.
const SAMPLING: [f64; 3] = [-1.0, 0.0, 250.0];

#[tokio::test(flavor = "multi_thread")]
async fn a_subscriber_ends_on_what_the_nodes_read() {
    let points = [point("a", "breaker", PointKind::State)];
    let gateway = gateway("subscribers", &points).await;
    let id = &points[0].id;
    let (node, quality) = (gateway.node(id), gateway.quality_node(id));
    let nodes = [node.clone(), quality.clone()];
    for sampling in SAMPLING {
        gateway.image.connected("a");
        gateway.image.apply([switch(id, 1)]);
        gateway.read_once(id, StatusCode::Good).await;
        let mut values = follow(&gateway.session, &nodes, 10, sampling).await;
        until_quiet(&mut values).await;

        // A change, and the partner is lost before it has been sent out.
        gateway.image.apply([switch(id, 2)]);
        tokio::time::sleep(Duration::from_millis(5)).await;
        gateway.image.disconnected("a");
        let received = until_quiet(&mut values).await;
        let got = last_of(&received, &node);
        assert_eq!(
            got.status,
            Some(StatusCode::BadNoCommunication),
            "{sampling}"
        );
        assert_eq!(got.value, Some(Variant::Byte(2)), "{sampling}");
        // When we lost it, not when the partner measured it.
        let lost = got.source_timestamp.expect("the time of the loss");
        assert!(lost > then_opcua(), "{sampling}: {lost}");
        let got = last_of(&received, &quality);
        assert_eq!(
            got.status,
            Some(StatusCode::BadNoCommunication),
            "{sampling}"
        );
        assert_eq!(words(&got), "VALID, TELEMETERED");

        // Back again, with a time older than that of the loss.
        gateway.image.connected("a");
        gateway.image.apply([switch(id, 3)]);
        let received = until_quiet(&mut values).await;
        let got = last_of(&received, &node);
        assert_eq!(got.status.unwrap_or(StatusCode::Good), StatusCode::Good);
        assert_eq!(
            (got.value, got.source_timestamp),
            (Some(Variant::Byte(3)), Some(then_opcua())),
            "{sampling}"
        );
        let got = last_of(&received, &quality);
        assert_eq!(got.status.unwrap_or(StatusCode::Good), StatusCode::Good);
    }
}

/// A fault of the library that we cannot mend from outside (docs/opcua.md). A
/// version that has it mended fails here.
#[tokio::test(flavor = "multi_thread")]
async fn the_publishing_interval_as_sampling_can_end_on_an_old_value() {
    let points = [point("a", "breaker", PointKind::State)];
    let gateway = gateway("returns", &points).await;
    let id = &points[0].id;
    let node = gateway.node(id);
    gateway.image.apply([switch(id, 1)]);
    gateway.read_once(id, StatusCode::Good).await;
    let nodes = std::slice::from_ref(&node);
    let mut values = follow(&gateway.session, nodes, 10, -1.0).await;
    until_quiet(&mut values).await;

    // There and back within one publishing interval.
    gateway.image.apply([switch(id, 2), switch(id, 1)]);
    let received = until_quiet(&mut values).await;
    let got = last_of(&received, &node);
    assert_eq!(got.value, Some(Variant::Byte(2)));
    let got = gateway.read(node).await;
    assert_eq!(got.value, Some(Variant::Byte(1)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_partner_clock_ahead_holds_nothing_back() {
    let points = [point("a", "breaker", PointKind::State)];
    let gateway = gateway("ahead", &points).await;
    let id = &points[0].id;
    let node = gateway.node(id);
    let nodes = std::slice::from_ref(&node);
    // With samples of its own, which the library takes by the source time.
    let mut sampled = follow(&gateway.session, nodes, 10, 250.0).await;
    next(&mut sampled).await;

    let ahead = |bits, seconds| {
        let mut update = switch(id, bits);
        update.source_time = Some(SystemTime::now() + Duration::from_secs(seconds));
        update
    };
    for bits in [1, 2] {
        gateway.image.apply([ahead(bits, 3_600)]);
        let (_, got) = next(&mut sampled).await;
        assert_eq!(got.value, Some(Variant::Byte(bits)));
        assert_eq!(got.source_timestamp, None);
    }
    let quality = gateway.read(gateway.quality_node(id)).await;
    assert_eq!(words(&quality), "VALID, TELEMETERED, TIME_AHEAD");
    gateway.image.disconnected("a");
    let (_, got) = next(&mut sampled).await;
    assert_eq!(got.status, Some(StatusCode::BadNoCommunication));
}
