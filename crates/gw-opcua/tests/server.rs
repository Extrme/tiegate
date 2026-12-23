#![forbid(unsafe_code)]

mod common;

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use gw_core::config::{Point, PointKind};
use gw_core::point::PointId;
use gw_opcua::{Error, NAMESPACE, Server, Settings, identifier};
use opcua::client::{Client, Session};
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    AttributeId, BrowseDescription, BrowseDirection, DataTypeId, DataValue, Identifier,
    LocalizedText, MessageSecurityMode, NodeClass, NodeId, ReadValueId, ReferenceTypeId,
    StatusCode, TimestampsToReturn, Variant, WriteValue,
};

use common::*;

fn point(partner: &str, domain: &str, name: &str, kind: PointKind) -> Point {
    Point {
        id: PointId::new(partner, domain, name),
        kind,
    }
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
    let mut values = follow(&session, &nodes, 1).await;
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
}
