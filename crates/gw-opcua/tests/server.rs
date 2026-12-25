#![forbid(unsafe_code)]

mod common;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use gw_core::config::{Point, PointKind};
use gw_core::point::PointId;
use gw_opcua::{Error, NAMESPACE, Server, Settings, identifier};
use opcua::client::{Client, Session};
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, DataTypeId, DataValue, Identifier,
    LocalizedText, MessageSecurityMode, NodeClass, NodeId, QualifiedName, ReadValueId,
    ReferenceTypeId, StatusCode, TimestampsToReturn, Variant, WriteValue,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use common::*;

fn point(partner: &str, domain: &str, name: &str, kind: PointKind) -> Point {
    Point::new(PointId::new(partner, domain, name), kind)
}

fn points() -> Vec<Point> {
    vec![
        point("north", "D1", "frequency", PointKind::Real),
        point("north", "D1", "tap", PointKind::Discrete),
        point("north", "", "breaker", PointKind::State),
        point("south", "D1", "a/b%c", PointKind::Real),
    ]
}

fn settings(folder: &Path, listen: SocketAddr) -> Settings {
    Settings {
        listen,
        host: "127.0.0.1".to_owned(),
        pki: folder.join("server"),
        users: vec![folder.join("operator.der")],
    }
}

async fn start(folder: &Path, listen: &str, points: &[Point]) -> Server {
    let listen = listen.parse().unwrap();
    Server::start(settings(folder, listen), points)
        .await
        .unwrap()
}

/// A client the server trusts and its session.
async fn session(folder: &Path, server: &Server, retries: i32) -> (Client, Arc<Session>) {
    let url = format!("opc.tcp://{}/", server.address());
    let mut client = client(folder, "trusted", retries);
    let policy = SecurityPolicy::Basic256Sha256;
    let mode = MessageSecurityMode::SignAndEncrypt;
    // The first attempt leaves the certificate with the server.
    let mut once = common::client(folder, "trusted", 0);
    let refused = connect(&mut once, &url, policy, mode, user(folder, "operator")).await;
    assert!(refused.is_none());
    assert_eq!(trust_rejected(&folder.join("server")), 1);
    let session = connect(&mut client, &url, policy, mode, user(folder, "operator"))
        .await
        .expect("the client is trusted now");
    (client, session)
}

/// The index the server gives our namespace.
async fn index(session: &Session) -> u16 {
    let namespaces = NodeId::new(0, 2255_u32);
    let read = ReadValueId::new_value(namespaces);
    let values = session
        .read(&[read], TimestampsToReturn::Neither, 0.0)
        .await
        .unwrap();
    let Some(Variant::Array(array)) = &values[0].value else {
        panic!("no namespaces")
    };
    let found = array
        .values
        .iter()
        .position(|uri| matches!(uri, Variant::String(uri) if uri.as_ref() == NAMESPACE));
    u16::try_from(found.expect("our namespace")).unwrap()
}

/// What lies below `node`, as identifiers with their node class.
async fn children(session: &Session, node: NodeId) -> Vec<(String, NodeClass)> {
    let browse = BrowseDescription {
        node_id: node,
        browse_direction: BrowseDirection::Forward,
        reference_type_id: ReferenceTypeId::Organizes.into(),
        include_subtypes: true,
        node_class_mask: 0,
        result_mask: 0x3f,
    };
    let results = session.browse(&[browse], 0, None).await.unwrap();
    let mut found: Vec<_> = results[0]
        .references
        .clone()
        .unwrap_or_default()
        .into_iter()
        .filter(|reference| reference.node_id.node_id.namespace != 0)
        .map(|reference| {
            let Identifier::String(id) = &reference.node_id.node_id.identifier else {
                panic!("{}", reference.node_id.node_id)
            };
            (id.as_ref().to_owned(), reference.node_class)
        })
        .collect();
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

async fn read(session: &Session, node: &NodeId, attribute: AttributeId) -> DataValue {
    let read = ReadValueId {
        node_id: node.clone(),
        attribute_id: attribute as u32,
        ..Default::default()
    };
    let mut values = session
        .read(&[read], TimestampsToReturn::Both, 0.0)
        .await
        .unwrap();
    values.remove(0)
}

#[test]
fn a_name_cannot_pass_for_a_level_of_the_path() {
    let ids: HashSet<_> = [
        ("a", "b/c", "d"),
        ("a", "b", "c/d"),
        ("a", "b%2Fc", "d"),
        ("a", "", "b/c/d"),
    ]
    .map(|(partner, domain, name)| identifier(&PointId::new(partner, domain, name)))
    .into();
    assert_eq!(ids.len(), 4);
    let plain = PointId::new("north", "", "breaker");
    assert_eq!(identifier(&plain), "north//breaker");
}

#[tokio::test(flavor = "multi_thread")]
async fn partners_domains_and_points_form_the_address_space() {
    let folder = folder("space");
    certificate(&folder, "operator");
    let server = start(&folder, "127.0.0.1:0", &points()).await;
    let (_client, session) = session(&folder, &server, 0).await;
    let index = index(&session).await;
    let node = |id: &str| NodeId::new(index, id);

    let objects = NodeId::objects_folder_id();
    let folders = |ids: &[&str]| {
        ids.iter()
            .map(|id| ((*id).to_owned(), NodeClass::Object))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        children(&session, objects).await,
        folders(&["north", "south"])
    );
    assert_eq!(
        children(&session, node("north")).await,
        [
            ("north//breaker".to_owned(), NodeClass::Variable),
            ("north/D1".to_owned(), NodeClass::Object),
        ]
    );
    assert_eq!(
        children(&session, node("south/D1")).await,
        [("south/D1/a%2Fb%25c".to_owned(), NodeClass::Variable)]
    );

    let kinds = [
        ("north/D1/frequency", DataTypeId::Float),
        ("north/D1/tap", DataTypeId::Int32),
        ("north//breaker", DataTypeId::Byte),
    ];
    for (id, kind) in kinds {
        let data_type = read(&session, &node(id), AttributeId::DataType).await;
        let expected = Variant::NodeId(Box::new(kind.into()));
        assert_eq!(data_type.value, Some(expected), "{id}");
        let value = read(&session, &node(id), AttributeId::Value).await;
        assert_eq!(value.status, Some(StatusCode::BadWaitingForInitialData));
        let empty = matches!(value.value, None | Some(Variant::Empty));
        assert!(empty && value.source_timestamp.is_none(), "{id}: {value:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_point_list_says_which_points_appear_and_under_which_name() {
    let folder = folder("mapped");
    certificate(&folder, "operator");
    let mut points = points();
    points[0].mapping.opcua_name = Some("Grid frequency".to_owned());
    // The only point of its partner: its folder is not made either.
    points[3].mapping.opcua = false;
    let server = start(&folder, "127.0.0.1:0", &points).await;
    let (_client, session) = session(&folder, &server, 0).await;
    let index = index(&session).await;

    let found = children(&session, NodeId::objects_folder_id()).await;
    assert_eq!(found, [("north".to_owned(), NodeClass::Object)]);
    // The NodeId and the name it is browsed by stay.
    let node = NodeId::new(index, "north/D1/frequency");
    let shown = read(&session, &node, AttributeId::DisplayName).await;
    let shown_as = LocalizedText::from("Grid frequency");
    assert_eq!(
        shown.value,
        Some(Variant::LocalizedText(Box::new(shown_as)))
    );
    let browsed = read(&session, &node, AttributeId::BrowseName).await;
    let browsed_as = QualifiedName::new(index, "frequency");
    assert_eq!(
        browsed.value,
        Some(Variant::QualifiedName(Box::new(browsed_as)))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_can_be_written() {
    let folder = folder("read-only");
    certificate(&folder, "operator");
    let server = start(&folder, "127.0.0.1:0", &points()).await;
    let (_client, session) = session(&folder, &server, 0).await;
    let index = index(&session).await;
    let writes = [
        (
            "north/D1/tap",
            AttributeId::Value,
            DataValue::new_now(5_i32),
        ),
        (
            "north//breaker",
            AttributeId::Value,
            DataValue::new_now(1_u8),
        ),
        (
            "north/D1/tap",
            AttributeId::DisplayName,
            DataValue::new_now(LocalizedText::from("other")),
        ),
        (
            "north",
            AttributeId::DisplayName,
            DataValue::new_now(LocalizedText::from("other")),
        ),
    ]
    .map(|(id, attribute, value)| WriteValue {
        node_id: NodeId::new(index, id),
        attribute_id: attribute as u32,
        index_range: Default::default(),
        value,
    });
    let results = session.write(&writes).await.unwrap();
    assert_eq!(results, [StatusCode::BadNotWritable; 4]);
}

#[tokio::test(flavor = "multi_thread")]
async fn subscriptions_keep_working_after_a_restart_with_another_point_list() {
    let folder = folder("restart");
    certificate(&folder, "operator");
    let before = points();
    let server = start(&folder, "127.0.0.1:0", &before).await;
    let address = server.address();
    let (_client, session) = session(&folder, &server, -1).await;
    let index_before = index(&session).await;
    let nodes: Vec<_> = before
        .iter()
        .map(|point| NodeId::new(index_before, identifier(&point.id)))
        .collect();
    let mut values = follow(&session, &nodes, 1, 0.0).await;
    for _ in &nodes {
        next(&mut values).await;
    }

    // Another order, a point more and one less.
    let mut after = points();
    after.reverse();
    let gone = after.remove(2);
    after.insert(0, point("east", "D9", "new", PointKind::Real));
    server.stop().await;
    let server = start(&folder, &address.to_string(), &after).await;

    // The items of the points still there are reported anew, without the
    // client's program doing anything.
    let gone = NodeId::new(index_before, identifier(&gone.id));
    let mut again = HashSet::new();
    while again.len() < nodes.len() - 1 {
        let (node, value) = next(&mut values).await;
        assert_eq!(value.status, Some(StatusCode::BadWaitingForInitialData));
        assert_ne!(node, gone);
        again.insert(node);
    }
    assert_eq!(index(&session).await, index_before);
    // Each NodeId still stands for the point it did.
    for (point, node) in before.iter().zip(&nodes) {
        let name = read(&session, node, AttributeId::BrowseName).await;
        if *node == gone {
            assert_eq!(name.status, Some(StatusCode::BadNodeIdUnknown));
            continue;
        }
        let Some(Variant::QualifiedName(name)) = name.value else {
            panic!("{node} has no name")
        };
        assert_eq!(name.name.as_ref(), point.id.name(), "{node}");
    }
    server.stop().await;
}

#[tokio::test]
async fn a_server_nobody_could_use_does_not_start() {
    let folder = folder("unusable");
    let listen = "127.0.0.1:0".parse().unwrap();
    let mut without = settings(&folder, listen);
    without.users = Vec::new();
    let refused = Server::start(without, &points()).await;
    assert!(matches!(refused, Err(Error::NoUsers)));
    // A certificate that is not there.
    let refused = Server::start(settings(&folder, listen), &points()).await;
    assert!(matches!(refused, Err(Error::UserCertificate(_))));

    certificate(&folder, "operator");
    let mut by_address = settings(&folder, listen);
    by_address.host = "::1".to_owned();
    let refused = Server::start(by_address, &points()).await;
    assert!(matches!(refused, Err(Error::Host(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_without_its_own_key_does_not_start() {
    let folder = folder("key");
    certificate(&folder, "operator");
    start(&folder, "127.0.0.1:0", &points()).await.stop().await;
    let key = folder.join("server/private/private.pem");
    let listen = "127.0.0.1:0".parse().unwrap();

    // Somebody else's key.
    std::fs::copy(folder.join("operator.pem"), &key).unwrap();
    let refused = Server::start(settings(&folder, listen), &points()).await;
    assert!(matches!(refused, Err(Error::Certificate(_))));

    std::fs::remove_file(&key).unwrap();
    let refused = Server::start(settings(&folder, listen), &points()).await;
    assert!(matches!(refused, Err(Error::Certificate(_))));
}

/// A string as OPC UA puts it on the wire.
fn text(to: &mut Vec<u8>, text: &str) {
    to.extend(u32::try_from(text.len()).unwrap().to_le_bytes());
    to.extend(text.as_bytes());
}

/// The header of a request, saying nothing in particular.
fn request_header(to: &mut Vec<u8>) {
    to.extend([0, 0]); // No authentication token.
    to.extend(0_i64.to_le_bytes()); // Time.
    to.extend(1_u32.to_le_bytes()); // Handle.
    to.extend(0_u32.to_le_bytes()); // Diagnostics.
    to.extend((-1_i32).to_le_bytes()); // No audit entry.
    to.extend(0_u32.to_le_bytes()); // Timeout.
    to.extend([0, 0, 0]); // Nothing further.
}

fn message(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len()).unwrap() + 8;
    [kind.as_slice(), &size.to_le_bytes(), body].concat()
}

/// A client that opens the channel everybody may open, to ask for the
/// endpoints, asks a great many times and reads none of the answers.
async fn stalled_stranger(address: SocketAddr) -> TcpStream {
    let url = format!("opc.tcp://{address}/");
    let mut stream = TcpStream::connect(address).await.unwrap();
    let mut hello = Vec::new();
    for number in [0_u32, 65_535, 65_535, 0, 0] {
        hello.extend(number.to_le_bytes());
    }
    text(&mut hello, &url);
    stream.write_all(&message(b"HELF", &hello)).await.unwrap();
    let mut answer = [0_u8; 4096];
    assert!(stream.read(&mut answer).await.unwrap() > 0);

    let mut open = 0_u32.to_le_bytes().to_vec();
    text(&mut open, "http://opcfoundation.org/UA/SecurityPolicy#None");
    open.extend([-1_i32, -1].map(i32::to_le_bytes).concat()); // No certificates.
    open.extend([1_u32, 1].map(u32::to_le_bytes).concat()); // Numbers.
    open.extend([1, 0, 0xbe, 1]); // OpenSecureChannelRequest.
    request_header(&mut open);
    for number in [0_u32, 0, 1] {
        open.extend(number.to_le_bytes()); // Version, issue, unsecured.
    }
    open.extend((-1_i32).to_le_bytes()); // No nonce.
    open.extend(3_600_000_u32.to_le_bytes());
    stream.write_all(&message(b"OPNF", &open)).await.unwrap();
    assert!(stream.read(&mut answer).await.unwrap() > 12);
    let channel: [u8; 4] = answer[8..12].try_into().unwrap();

    for number in 2..20_000_u32 {
        let mut request = channel.to_vec();
        request.extend([1, number, number].map(u32::to_le_bytes).concat());
        request.extend([1, 0, 0xac, 1]); // GetEndpointsRequest.
        request_header(&mut request);
        text(&mut request, &url);
        request.extend([-1_i32, -1].map(i32::to_le_bytes).concat());
        let request = message(b"MSGF", &request);
        let writing = stream.write_all(&request);
        if !matches!(timeout(Duration::from_secs(5), writing).await, Ok(Ok(()))) {
            break;
        }
    }
    stream
}

#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_does_not_read_cannot_keep_the_server_from_stopping() {
    let folder = folder("stalled");
    certificate(&folder, "operator");
    let server = start(&folder, "127.0.0.1:0", &points()).await;
    let address = server.address();
    let _stranger = stalled_stranger(address).await;

    timeout(Duration::from_secs(20), server.stop())
        .await
        .expect("the server stops");
    start(&folder, &address.to_string(), &points())
        .await
        .stop()
        .await;
}
