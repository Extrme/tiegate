use proptest::prelude::*;
use tase2_osi::cotp::{ConnectTpdu, CotpConfig, CotpConnection, Tpdu};
use tase2_osi::{Layer, OsiError};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

/// A connection request as other stacks send it: size 8192, T selectors 0000
/// (calling) and 0001 (called).
const CONNECT_REQUEST: &[u8] = &[
    0x11, 0xe0, 0x00, 0x00, 0x00, 0x01, 0x00, 0xc0, 0x01, 0x0d, 0xc1, 0x02, 0x00, 0x00, 0xc2, 0x02,
    0x00, 0x01,
];

fn request() -> ConnectTpdu {
    ConnectTpdu {
        source_ref: 1,
        tpdu_size: Some(8192),
        calling_tsap: Some(vec![0, 0]),
        called_tsap: Some(vec![0, 1]),
        ..ConnectTpdu::default()
    }
}

#[test]
fn connect_request_bytes() {
    let tpdu = Tpdu::ConnectRequest(request());
    assert_eq!(tpdu.encode(), CONNECT_REQUEST);
    assert_eq!(Tpdu::decode(CONNECT_REQUEST).unwrap(), tpdu);
}

#[test]
fn data_bytes() {
    let tpdu = Tpdu::Data {
        last: true,
        data: &[0xaa],
    };
    assert_eq!(tpdu.encode(), [0x02, 0xf0, 0x80, 0xaa]);
    assert_eq!(Tpdu::decode(&[0x02, 0xf0, 0x80, 0xaa]).unwrap(), tpdu);
}

#[test]
fn malformed_units_are_errors() {
    for packet in [
        &[][..],
        &[0x05, 0xf0, 0x80],
        &[0x00],
        &[0x03, 0xf0, 0x80, 0x00],
        &[0x02, 0x42, 0x00],
        &[0x05, 0xe0, 0x00, 0x00, 0x00, 0x01],
        &[0x09, 0xe0, 0, 0, 0, 1, 0, 0xc0, 0x05, 0x0d],
        &[0x09, 0xe0, 0, 0, 0, 1, 0, 0xc0, 0x01, 0x1f],
        &[0x07, 0xe0, 0, 0, 0, 1, 0, 0xc0],
    ] {
        assert!(Tpdu::decode(packet).is_err(), "{packet:02x?}");
    }
}

fn configs() -> (CotpConfig, CotpConfig) {
    let caller = CotpConfig {
        local_tsap: vec![0x00, 0x07],
        remote_tsap: vec![0x00, 0x01],
        ..CotpConfig::default()
    };
    let called = CotpConfig {
        local_tsap: vec![0x00, 0x01],
        remote_tsap: vec![0x00, 0x07],
        ..CotpConfig::default()
    };
    (caller, called)
}

async fn pair(
    caller: CotpConfig,
    called: CotpConfig,
) -> (CotpConnection<DuplexStream>, CotpConnection<DuplexStream>) {
    let (left, right) = tokio::io::duplex(1024);
    let (caller, called) = tokio::join!(
        CotpConnection::connect(left, &caller),
        CotpConnection::accept(right, &called)
    );
    (caller.unwrap(), called.unwrap())
}

#[tokio::test]
async fn a_message_larger_than_one_packet_arrives_whole_in_both_directions() {
    let (mut caller, mut called) = configs();
    caller.tpdu_size = 256;
    called.tpdu_size = 1024;
    let (mut left, mut right) = pair(caller, called).await;
    assert_eq!(left.tpdu_size(), 256);
    assert_eq!(right.tpdu_size(), 256);

    let message: Vec<u8> = (0..20_000_u32).map(|i| i as u8).collect();
    let (sent, received) = tokio::join!(left.send(&message), right.recv());
    sent.unwrap();
    assert_eq!(&received.unwrap().unwrap()[..], &message[..]);

    let (sent, received) = tokio::join!(right.send(b"answer"), left.recv());
    sent.unwrap();
    assert_eq!(&received.unwrap().unwrap()[..], b"answer");

    left.close().await;
    assert!(right.recv().await.unwrap().is_none());
}

#[tokio::test]
async fn an_oversized_message_is_refused() {
    let (caller, mut called) = configs();
    called.max_tsdu = 1000;
    let (mut left, mut right) = pair(caller, called).await;
    let message = vec![0; 1001];
    let (_, received) = tokio::join!(left.send(&message), right.recv());
    assert!(matches!(
        received,
        Err(OsiError::TooLarge { limit: 1000, .. })
    ));
}

#[tokio::test]
async fn a_wrong_called_selector_is_refused_on_both_sides() {
    let (mut caller, called) = configs();
    caller.remote_tsap = vec![9, 9];
    let (left, right) = tokio::io::duplex(1024);
    let (caller, called) = tokio::join!(
        CotpConnection::connect(left, &caller),
        CotpConnection::accept(right, &called)
    );
    assert!(matches!(
        caller,
        Err(OsiError::Refused {
            layer: Layer::Cotp,
            ..
        })
    ));
    assert!(matches!(called, Err(OsiError::Refused { .. })));
}

#[tokio::test]
async fn a_confirmation_without_a_size_means_the_smallest() {
    let (mut peer, stream) = tokio::io::duplex(1024);
    let (caller, _) = configs();
    let connect = tokio::spawn(async move { CotpConnection::connect(stream, &caller).await });
    let mut received = [0; 22];
    peer.read_exact(&mut received).await.unwrap();
    peer.write_all(&[3, 0, 0, 11, 6, 0xd0, 0, 1, 0, 2, 0])
        .await
        .unwrap();
    assert_eq!(connect.await.unwrap().unwrap().tpdu_size(), 128);
}

#[tokio::test]
async fn a_message_split_over_segments_survives_a_cancelled_receive() {
    let (mut peer, stream) = tokio::io::duplex(1024);
    let (_, called) = configs();
    let accept = tokio::spawn(async move { CotpConnection::accept(stream, &called).await });
    peer.write_all(&[3, 0, 0, 22]).await.unwrap();
    peer.write_all(CONNECT_REQUEST).await.unwrap();
    let mut connection = accept.await.unwrap().unwrap();

    peer.write_all(&[3, 0, 0, 8, 2, 0xf0, 0x00, 0x11])
        .await
        .unwrap();
    let first = tokio::time::timeout(std::time::Duration::from_millis(20), connection.recv()).await;
    assert!(first.is_err(), "the message is not complete yet");
    peer.write_all(&[3, 0, 0, 8, 2, 0xf0, 0x80, 0x22])
        .await
        .unwrap();
    assert_eq!(&connection.recv().await.unwrap().unwrap()[..], [0x11, 0x22]);
}

proptest! {
    #[test]
    fn random_bytes_never_panic(packet in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = Tpdu::decode(&packet);
    }

    #[test]
    fn connect_round_trip(
        destination_ref in any::<u16>(),
        source_ref in any::<u16>(),
        exponent in proptest::option::of(7_u32..=13),
        calling in proptest::option::of(proptest::collection::vec(any::<u8>(), 0..=32)),
        called in proptest::option::of(proptest::collection::vec(any::<u8>(), 0..=32)),
    ) {
        let tpdu = Tpdu::ConnectConfirm(ConnectTpdu {
            destination_ref,
            source_ref,
            class_option: 0,
            tpdu_size: exponent.map(|e| 1 << e),
            calling_tsap: calling,
            called_tsap: called,
        });
        let bytes = tpdu.encode();
        prop_assert_eq!(Tpdu::decode(&bytes).unwrap(), tpdu);
    }
}
