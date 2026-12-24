//! What an operator's client sees of a partner connection.
#![forbid(unsafe_code)]

mod common;

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use gw_core::status::{ConnectionState, PartnerStatus};
use gw_opcua::{NAMESPACE, Server, Settings};
use opcua::client::Session;
use opcua::crypto::SecurityPolicy;
use opcua::types::{
    DataValue, DateTime, MessageSecurityMode, NodeId, ReadValueId, StatusCode, TimestampsToReturn,
    Variant,
};

use common::*;

async fn read(session: &Arc<Session>, node: NodeId) -> DataValue {
    let read = ReadValueId::new_value(node);
    let mut values = session
        .read(&[read], TimestampsToReturn::Both, 0.0)
        .await
        .unwrap();
    values.remove(0)
}

fn text(value: &DataValue) -> String {
    let Some(Variant::String(text)) = &value.value else {
        panic!("{value:?} is not text")
    };
    text.as_ref().to_owned()
}

#[tokio::test(flavor = "multi_thread")]
async fn the_state_of_a_partner_connection_is_seen_as_it_changes() {
    let folder = folder("diagnostics");
    certificate(&folder, "operator");
    let settings = Settings {
        listen: "127.0.0.1:0".parse().unwrap(),
        host: "127.0.0.1".to_owned(),
        pki: folder.join("server"),
        users: vec![folder.join("operator.der")],
    };
    let mut server = Server::start(settings, &[]).await.unwrap();
    let status = PartnerStatus::new("centre");
    status.change(|status| status.state = ConnectionState::Connecting);
    server.diagnostics(&status);

    let url = format!("opc.tcp://{}/", server.address());
    let mut client = client(&folder, "client", 0);
    let policy = SecurityPolicy::Basic256Sha256;
    let mode = MessageSecurityMode::SignAndEncrypt;
    connect(&mut client, &url, policy, mode, user(&folder, "operator")).await;
    trust_rejected(&folder.join("server"));
    let session = connect(&mut client, &url, policy, mode, user(&folder, "operator"))
        .await
        .expect("the client is trusted now");
    let namespaces = read(&session, NodeId::new(0, 2255_u32)).await;
    let Some(Variant::Array(array)) = &namespaces.value else {
        panic!("no namespaces")
    };
    let index = array
        .values
        .iter()
        .position(|uri| matches!(uri, Variant::String(uri) if uri.as_ref() == NAMESPACE))
        .unwrap();
    let index = u16::try_from(index).unwrap();
    let node = |name: &str| NodeId::new(index, format!("centre/%status/{name}"));

    // As it was when the nodes were made.
    let got = read(&session, node("State")).await;
    assert_eq!(text(&got), "CONNECTING");
    let got = read(&session, node("TableId")).await;
    assert_eq!(got.status, Some(StatusCode::BadWaitingForInitialData));

    // The values of the state as a client follows them, as most clients do:
    // sampled.
    let state = node("State");
    let mut states = follow(&session, std::slice::from_ref(&state), 10, 100.0).await;
    let mut expect = async |expected: &str| {
        let (_, got) = next(&mut states).await;
        assert_eq!(text(&got), expected);
    };
    expect("CONNECTING").await;

    let report = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    status.change(|status| {
        status.state = ConnectionState::Active;
        status.table_id = Some("BT-7".to_owned());
        status.last_report = Some(report);
    });
    expect("ACTIVE").await;
    let got = read(&session, node("TableId")).await;
    assert_eq!(text(&got), "BT-7");
    let got = read(&session, node("LastReport")).await;
    let time = DateTime::ymd_hms(2023, 11, 14, 22, 13, 20);
    assert_eq!(got.value, Some(Variant::from(time)));

    // A disconnect, a reconnect and a locked connection.
    status.change(|status| {
        status.state = ConnectionState::Disconnected;
        status.errors.lost_connections += 1;
    });
    expect("DISCONNECTED").await;
    let got = read(&session, node("LostConnections")).await;
    assert_eq!(got.value, Some(Variant::UInt64(1)));
    status.change(|status| status.state = ConnectionState::Active);
    expect("ACTIVE").await;
    status.change(|status| {
        status.state = ConnectionState::Locked;
        status.table_id = Some("BT-8".to_owned());
        status.errors.failed_connects += 1;
    });
    expect("LOCKED").await;
    let got = read(&session, node("TableId")).await;
    assert_eq!(text(&got), "BT-8");
    let got = read(&session, node("FailedConnects")).await;
    assert_eq!(got.value, Some(Variant::UInt64(1)));
    let got = read(&session, node("BadMessages")).await;
    assert_eq!(got.value, Some(Variant::UInt64(0)));
    let got = read(&session, node("TimeImplausible")).await;
    assert_eq!(got.value, Some(Variant::Boolean(false)));
    status.change(|status| status.time_implausible = true);
    let raised = async {
        loop {
            let got = read(&session, node("TimeImplausible")).await;
            if got.value == Some(Variant::Boolean(true)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(Duration::from_secs(10), raised)
        .await
        .expect("the alarm is shown");

    // Back to what it was at the start, and then twice within one sampling
    // interval: without a source time nothing is held back.
    status.change(|status| status.state = ConnectionState::Connecting);
    expect("CONNECTING").await;
    for state in [ConnectionState::Sync, ConnectionState::Active] {
        status.change(|status| status.state = state);
        expect(state.name()).await;
    }
    let got = read(&session, state.clone()).await;
    assert_eq!(got.source_timestamp, None);

    // The client of the partner is made anew: what the old one says no longer
    // counts.
    let anew = PartnerStatus::new("centre");
    anew.change(|status| status.state = ConnectionState::Locked);
    status.change(|status| status.state = ConnectionState::Sync);
    server.diagnostics(&anew);
    tokio::time::sleep(Duration::from_millis(500)).await;
    status.change(|status| status.state = ConnectionState::Active);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = read(&session, state.clone()).await;
    assert_eq!(text(&got), "LOCKED");

    // Nobody keeps the status any more: it must not look as if all were well.
    anew.change(|status| status.state = ConnectionState::Active);
    drop(anew);
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = read(&session, state).await;
    assert_eq!(text(&got), "ACTIVE");
    assert_eq!(got.status, Some(StatusCode::BadNoCommunication));
    server.stop().await;
}
