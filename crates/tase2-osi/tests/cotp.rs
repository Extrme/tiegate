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

/// Sends `request` to a called side and returns its answer and its result.
async fn answer_to(request: &[u8]) -> (Vec<u8>, OsiError) {
    let (mut peer, stream) = tokio::io::duplex(1024);
    let (_, called) = configs();
    let length = u8::try_from(request.len() + 4).unwrap();
    peer.write_all(&[3, 0, 0, length]).await.unwrap();
    peer.write_all(request).await.unwrap();
    let error = CotpConnection::accept(stream, &called).await.unwrap_err();
    let mut answer = Vec::new();
    peer.read_to_end(&mut answer).await.unwrap();
    (answer, error)
}

#[tokio::test]
async fn a_refusal_carries_the_callers_reference() {
    // Calls the T selector 0909.
    let request = [0x0a, 0xe0, 0, 0, 0x12, 0x34, 0, 0xc2, 0x02, 9, 9];
    let (answer, _) = answer_to(&request).await;
    assert_eq!(answer, [3, 0, 0, 11, 6, 0x80, 0x12, 0x34, 0, 0, 3]);
}

#[tokio::test]
async fn an_invalid_request_is_answered() {
    // A TPDU size exponent that does not exist.
    let request = [0x09, 0xe0, 0, 0, 0x12, 0x34, 0, 0xc0, 0x01, 0x1f];
    let (answer, error) = answer_to(&request).await;
    assert_eq!(answer, [3, 0, 0, 11, 6, 0x80, 0x12, 0x34, 0, 0, 0]);
    assert!(matches!(error, OsiError::Protocol { .. }));
}

#[tokio::test]
async fn a_request_that_only_allows_class_4_is_refused() {
    let request = [0x06, 0xe0, 0, 0, 0x12, 0x34, 0x40];
    let (answer, _) = answer_to(&request).await;
    assert_eq!(answer, [3, 0, 0, 11, 6, 0x80, 0x12, 0x34, 0, 0, 130]);
}

#[tokio::test]
async fn a_size_that_is_no_power_of_two_is_rounded_down_on_both_sides() {
    for (caller_size, called_size) in [(8192, 1000), (1000, 8192)] {
        let (mut caller, mut called) = configs();
        caller.tpdu_size = caller_size;
        called.tpdu_size = called_size;
        let (left, right) = pair(caller, called).await;
        assert_eq!((left.tpdu_size(), right.tpdu_size()), (512, 512));
    }
}

#[tokio::test]
async fn nothing_is_received_after_an_oversized_message() {
    let (mut peer, stream) = tokio::io::duplex(1024);
    let (_, mut called) = configs();
    called.max_tsdu = 4;
    let accept = tokio::spawn(async move { CotpConnection::accept(stream, &called).await });
    peer.write_all(&[3, 0, 0, 22]).await.unwrap();
    peer.write_all(CONNECT_REQUEST).await.unwrap();
    let mut connection = accept.await.unwrap().unwrap();

    for segment in [
        &[3, 0, 0, 10, 2, 0xf0, 0x00, 1, 2, 3][..],
        &[3, 0, 0, 9, 2, 0xf0, 0x00, 4, 5],
        &[3, 0, 0, 8, 2, 0xf0, 0x80, 6],
    ] {
        peer.write_all(segment).await.unwrap();
    }
    assert!(matches!(
        connection.recv().await,
        Err(OsiError::TooLarge { .. })
    ));
    assert!(connection.recv().await.is_err());
}

#[tokio::test]
async fn nothing_is_sent_after_a_cancelled_send() {
    let (caller, called) = configs();
    let (mut left, _right) = pair(caller, called).await;
    // Nobody reads, so the small pipe fills up and the send cannot finish.
    let message = vec![0; 60_000];
    let wait = std::time::Duration::from_millis(20);
    assert!(
        tokio::time::timeout(wait, left.send(&message))
            .await
            .is_err()
    );
    assert!(left.send(b"next").await.is_err());
}

#[tokio::test]
async fn an_overlong_selector_of_our_own_is_an_error() {
    let (mut caller, _) = configs();
    caller.remote_tsap = vec![0; 33];
    let (stream, _peer) = tokio::io::duplex(1024);
    assert!(CotpConnection::connect(stream, &caller).await.is_err());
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
        alternative_classes in proptest::collection::vec(any::<u8>(), 0..=5),
    ) {
        let tpdu = Tpdu::ConnectConfirm(ConnectTpdu {
            destination_ref,
            source_ref,
            class_option: 0,
            tpdu_size: exponent.map(|e| 1 << e),
            calling_tsap: calling,
            called_tsap: called,
            alternative_classes,
        });
        let bytes = tpdu.encode();
        prop_assert_eq!(Tpdu::decode(&bytes).unwrap(), tpdu);
    }
}
