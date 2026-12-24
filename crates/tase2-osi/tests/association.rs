use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tase2_ber::Oid;
use tase2_osi::acse::{Aare, Apdu, Diagnostic, Naming, UserInformation, mms_application_context};
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::cotp::{CotpConfig, CotpConnection};
use tase2_osi::presentation::{self, Pdv};
use tase2_osi::session::{SessionConnect, Spdu};
use tase2_osi::{Layer, OsiError};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, DuplexStream, ReadBuf};

// Stand-ins for the MMS initiate messages: any encoded value will do here.
const REQUEST: &[u8] = &[0xa8, 0x03, 0x80, 0x01, 0x01];
const RESPONSE: &[u8] = &[0xa9, 0x03, 0x80, 0x01, 0x02];

fn address(arc: u32, selector: u8) -> OsiAddress {
    OsiAddress {
        t_selector: vec![0, selector],
        s_selector: vec![0, selector],
        p_selector: vec![0, 0, 0, selector],
        ap_title: Some(Oid::new(&[1, 1, 999, arc]).unwrap()),
        ae_qualifier: Some(i64::from(selector)),
    }
}

/// The two ends of one bilateral table.
fn configs() -> (AssociationConfig, AssociationConfig) {
    let caller = AssociationConfig {
        local: address(1, 1),
        remote: address(2, 2),
        ..AssociationConfig::default()
    };
    let called = AssociationConfig {
        local: address(2, 2),
        remote: address(1, 1),
        ..AssociationConfig::default()
    };
    (caller, called)
}

type Pair = (Association<DuplexStream>, Association<DuplexStream>);

async fn establish(caller: AssociationConfig, called: AssociationConfig) -> Result<Pair, OsiError> {
    let (left, right) = tokio::io::duplex(1024);
    let answer = async {
        let incoming = Association::accept(right, &called).await?;
        assert_eq!(incoming.request(), REQUEST);
        incoming.accept(RESPONSE).await
    };
    let (caller, called) = tokio::join!(Association::connect(left, &caller, REQUEST), answer);
    let (caller, response) = caller?;
    assert_eq!(response, RESPONSE);
    Ok((caller, called?))
}

/// The errors both sides report for an association that does not come about.
async fn failure(caller: AssociationConfig, called: AssociationConfig) -> (OsiError, OsiError) {
    let (left, right) = tokio::io::duplex(1024);
    let (caller, called) = tokio::join!(
        Association::connect(left, &caller, REQUEST),
        Association::accept(right, &called)
    );
    (caller.unwrap_err(), called.unwrap_err())
}

fn assert_refused(error: &OsiError, layer: Layer, text: &str) {
    let OsiError::Refused { layer: got, reason } = error else {
        panic!("not a refusal: {error:?}");
    };
    assert_eq!(*got, layer, "{reason}");
    assert!(reason.contains(text), "{reason}");
}

async fn exchange_and_release(
    mut caller: Association<DuplexStream>,
    mut called: Association<DuplexStream>,
) {
    let message = vec![0x04, 0x01, 0x07];
    let (sent, received) = tokio::join!(caller.send(&message), called.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), Received::Data(message.clone()));
    let (sent, received) = tokio::join!(called.send(&message), caller.recv());
    sent.unwrap();
    assert_eq!(received.unwrap(), Received::Data(message));

    caller.release_request().await.unwrap();
    assert_eq!(called.recv().await.unwrap(), Received::ReleaseRequest);
    called.release_response().await.unwrap();
    assert_eq!(caller.recv().await.unwrap(), Received::ReleaseResponse);
    caller.close().await;
    assert!(matches!(called.recv().await, Err(OsiError::Closed)));
}

#[tokio::test]
async fn an_association_opens_carries_data_and_is_released() {
    let (caller, called) = configs();
    let (caller, called) = establish(caller, called).await.unwrap();
    exchange_and_release(caller, called).await;
}

#[tokio::test]
async fn the_context_numbers_of_the_peer_that_starts_are_used() {
    let (mut caller, called) = configs();
    caller.acse_context = 5;
    caller.mms_context = 7;
    let (caller, called) = establish(caller, called).await.unwrap();
    exchange_and_release(caller, called).await;
}

#[tokio::test]
async fn an_abort_reaches_the_peer() {
    let (caller, called) = configs();
    let (caller, mut called) = establish(caller, called).await.unwrap();
    let (_, received) = tokio::join!(caller.abort(), called.recv());
    assert_eq!(
        received.unwrap(),
        Received::Abort {
            detail: "aborted by the user (ACSE abort by the user)".to_owned()
        }
    );
}

/// A called side that answers the connect with whatever `answer` builds, then
/// returns the next thing the caller sends.
async fn answered_by(answer: Spdu) -> (Result<Vec<u8>, OsiError>, Option<Spdu>) {
    let (left, right) = tokio::io::duplex(4096);
    let (caller, called) = configs();
    let peer = async {
        let mut cotp = CotpConnection::accept(
            right,
            &CotpConfig {
                local_tsap: called.local.t_selector.clone(),
                ..CotpConfig::default()
            },
        )
        .await
        .unwrap();
        cotp.recv().await.unwrap();
        cotp.send(&answer.encode().unwrap()).await.unwrap();
        let next = cotp.recv().await.unwrap();
        next.map(|message| Spdu::decode(&message).unwrap())
    };
    let connect = async {
        Association::connect(left, &caller, REQUEST)
            .await
            .map(|(_, response)| response)
    };
    tokio::join!(connect, peer)
}

/// A session accept around an ACSE response of the called side.
fn accept_with(results: Vec<i64>, change: impl FnOnce(&mut Aare)) -> Spdu {
    let (_, called) = configs();
    let mut response = Aare {
        application_context: mms_application_context(),
        result: 0,
        diagnostic: Diagnostic::NONE,
        responding: Naming {
            ap_title: called.local.ap_title,
            ae_qualifier: called.local.ae_qualifier,
        },
        user_information: Some(UserInformation {
            context: 3,
            data: RESPONSE.to_vec(),
        }),
    };
    change(&mut response);
    let accept = presentation::Accept {
        responding_selector: None,
        results,
        user_data: vec![Pdv {
            context: 1,
            data: Apdu::AssociateResult(response).encode(),
        }],
    };
    Spdu::Accept(SessionConnect {
        user_data: accept.encode(),
        ..SessionConnect::default()
    })
}

fn is_abort(spdu: Option<Spdu>, flags_wanted: u8) -> bool {
    matches!(spdu, Some(Spdu::Abort { flags, .. }) if flags == flags_wanted)
}

#[tokio::test]
async fn a_responder_with_other_names_is_not_taken() {
    let (result, sent) = answered_by(accept_with(vec![0, 0], |response| {
        response.responding.ap_title = Some(Oid::new(&[1, 1, 999, 77]).unwrap());
    }))
    .await;
    assert_refused(&result.unwrap_err(), Layer::Acse, "1.1.999.77");
    assert!(is_abort(sent, 3));

    // Names are optional in a response.
    let (result, _) = answered_by(accept_with(vec![0, 0], |response| {
        response.responding = Naming::default();
    }))
    .await;
    assert_eq!(result.unwrap(), RESPONSE);
}

#[tokio::test]
async fn an_accept_that_does_not_fit_the_request_is_aborted() {
    let (result, sent) = answered_by(accept_with(vec![0, 2], |_| {})).await;
    assert_refused(&result.unwrap_err(), Layer::Presentation, "MMS context");
    assert!(is_abort(sent, 3));

    let (result, sent) = answered_by(accept_with(vec![0, 0], |response| {
        response.application_context = Oid::new(&[1, 2, 3]).unwrap();
    }))
    .await;
    assert!(matches!(result, Err(OsiError::Protocol { .. })));
    assert!(is_abort(sent, 5));
}

#[tokio::test]
async fn a_rejection_keeps_the_mms_answer() {
    let (result, _) = answered_by(accept_with(vec![0, 0], |response| {
        response.result = 1;
    }))
    .await;
    let Err(OsiError::Rejected { response, .. }) = result else {
        panic!("{result:?}");
    };
    assert_eq!(response, RESPONSE);

    let (caller, called) = configs();
    let (left, right) = tokio::io::duplex(1024);
    let refuse = async {
        let incoming = Association::accept(right, &called).await.unwrap();
        incoming
            .refuse(Diagnostic::User(1), Some(RESPONSE))
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(Association::connect(left, &caller, REQUEST), refuse);
    let Err(OsiError::Rejected { response, .. }) = result else {
        panic!("{result:?}");
    };
    assert_eq!(response, RESPONSE);
}

#[tokio::test]
async fn the_accepting_side_can_release_too() {
    let (caller, called) = configs();
    let (mut caller, mut called) = establish(caller, called).await.unwrap();
    called.release_request().await.unwrap();
    assert!(called.send(&[0x04, 0x00]).await.is_err());
    assert_eq!(caller.recv().await.unwrap(), Received::ReleaseRequest);
    caller.release_response().await.unwrap();
    assert!(caller.send(&[0x04, 0x00]).await.is_err());
    assert_eq!(called.recv().await.unwrap(), Received::ReleaseResponse);
}

#[tokio::test]
async fn a_release_without_user_data_is_taken_as_normal() {
    let (mut peer, stream) = tokio::io::duplex(4096);
    let (_, called) = configs();
    let (caller, _) = configs();
    let (left, mut right) = tokio::io::duplex(4096);
    // Record what a caller sends to set up, and play it to a fresh called side.
    let record = async {
        let mut seen = Vec::new();
        let mut buffer = [0; 1024];
        // The connection request.
        let n = right.read(&mut buffer).await.unwrap();
        seen.extend_from_slice(&buffer[..n]);
        right
            .write_all(&[3, 0, 0, 14, 9, 0xd0, 0, 1, 0, 1, 0, 0xc0, 1, 0x0d])
            .await
            .unwrap();
        let n = right.read(&mut buffer).await.unwrap();
        seen.extend_from_slice(&buffer[..n]);
        drop(right);
        seen
    };
    let (_, seen) = tokio::join!(Association::connect(left, &caller, REQUEST), record);
    peer.write_all(&seen).await.unwrap();
    let incoming = Association::accept(stream, &called).await.unwrap();
    let mut association = incoming.accept(RESPONSE).await.unwrap();
    // A finish with no parameters at all.
    peer.write_all(&[3, 0, 0, 9, 2, 0xf0, 0x80, 0x09, 0x00])
        .await
        .unwrap();
    assert_eq!(association.recv().await.unwrap(), Received::ReleaseRequest);
}

#[tokio::test]
async fn a_wrong_ap_title_is_named_on_both_sides() {
    let (mut caller, called) = configs();
    caller.remote.ap_title = Some(Oid::new(&[1, 1, 999, 9]).unwrap());
    let (caller, called) = failure(caller, called).await;
    for error in [caller, called] {
        assert_refused(&error, Layer::Acse, "called AP title not recognized");
    }
}

#[tokio::test]
async fn a_wrong_caller_is_refused() {
    let (caller, mut called) = configs();
    called.remote.ae_qualifier = Some(99);
    let (caller, _) = failure(caller, called).await;
    assert_refused(&caller, Layer::Acse, "calling AE qualifier not recognized");
}

#[tokio::test]
async fn names_that_are_not_configured_are_not_checked() {
    let (caller, mut called) = configs();
    called.local.ap_title = None;
    called.local.ae_qualifier = None;
    called.remote.ap_title = None;
    called.remote.ae_qualifier = None;
    assert!(establish(caller, called).await.is_ok());
}

#[tokio::test]
async fn an_unknown_selector_is_refused_on_its_layer() {
    let (mut caller, called) = configs();
    caller.remote.s_selector = vec![9];
    let (caller, _) = failure(caller, called).await;
    assert_refused(&caller, Layer::Session, "session selector unknown");

    let (mut caller, called) = configs();
    caller.remote.p_selector = vec![9];
    let (caller, _) = failure(caller, called).await;
    assert_refused(&caller, Layer::Presentation, "address unknown");

    let (mut caller, called) = configs();
    caller.remote.t_selector = vec![9];
    let (caller, _) = failure(caller, called).await;
    assert_refused(&caller, Layer::Cotp, "address unknown");
}

#[tokio::test]
async fn every_refusal_names_the_setting_and_the_value_sent() {
    type Change = fn(&mut AssociationConfig);
    let changes: [(Change, &str, &str); 5] = [
        (
            |c| c.remote.t_selector = vec![9],
            "remote.t_selector=09",
            "it sent 09, local.t_selector=0002",
        ),
        (
            |c| c.remote.s_selector = vec![9],
            "remote.s_selector=09",
            "it sent 09, local.s_selector=0002",
        ),
        (
            |c| c.remote.p_selector = vec![9],
            "remote.p_selector=09",
            "it sent 09, local.p_selector=00000002",
        ),
        (
            |c| c.remote.ap_title = Some(Oid::new(&[1, 1, 999, 9]).unwrap()),
            "remote.ap_title=1.1.999.9",
            "it sent 1.1.999.9, local.ap_title=1.1.999.2",
        ),
        (
            |c| c.local.ae_qualifier = None,
            "local.ae_qualifier=none",
            "it sent none we can read, remote.ae_qualifier=1",
        ),
    ];
    for (change, ours, theirs) in changes {
        let (mut caller, called) = configs();
        change(&mut caller);
        let (caller, called) = failure(caller, called).await;
        let caller = caller.to_string();
        let called = called.to_string();
        assert!(caller.contains(ours), "{caller}");
        assert!(called.contains(theirs), "{called}");
    }
}

#[tokio::test]
async fn an_abort_as_the_answer_names_what_was_not_confirmed() {
    let abort = Spdu::Abort {
        flags: 0x03,
        user_data: Vec::new(),
    };
    let (result, _) = answered_by(abort).await;
    let error = result.unwrap_err();
    assert!(matches!(error, OsiError::Aborted { .. }), "{error:?}");
    let text = error.to_string();
    for setting in [
        "remote.s_selector=0002",
        "remote.p_selector=00000002",
        "remote.ap_title=1.1.999.2",
        "local.ae_qualifier=1",
    ] {
        assert!(text.contains(setting), "{text}");
    }
}

#[tokio::test]
async fn a_close_during_the_setup_names_what_was_not_confirmed() {
    let (caller, called) = configs();

    // Closed before the connection confirm: only the T selector was used.
    let (left, mut right) = tokio::io::duplex(1024);
    let peer = async {
        assert!(right.read(&mut [0; 64]).await.unwrap() > 0);
        drop(right);
    };
    let (result, ()) = tokio::join!(Association::connect(left, &caller, REQUEST), peer);
    let text = result.unwrap_err().to_string();
    assert!(text.contains("remote.t_selector=0002"), "{text}");
    assert!(!text.contains("s_selector"), "{text}");

    // Closed after it: everything above the transport layer.
    let (left, right) = tokio::io::duplex(4096);
    let peer = async {
        let config = CotpConfig {
            local_tsap: called.local.t_selector.clone(),
            ..CotpConfig::default()
        };
        let mut cotp = CotpConnection::accept(right, &config).await.unwrap();
        cotp.recv().await.unwrap();
    };
    let (result, ()) = tokio::join!(Association::connect(left, &caller, REQUEST), peer);
    let text = result.unwrap_err().to_string();
    assert!(text.contains("remote.p_selector=00000002"), "{text}");
    assert!(!text.contains("t_selector"), "{text}");
}

/// A stream that takes what is sent and cannot read what comes back, as TLS
/// after an alert.
struct Alerted;

impl AsyncRead for Alerted {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let alert = io::Error::new(io::ErrorKind::InvalidData, "TLS: UnknownCA");
        Poll::Ready(Err(alert))
    }
}

impl AsyncWrite for Alerted {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Ok(bytes.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn what_the_stream_cannot_read_is_not_blamed_on_a_setting() {
    let (caller, _) = configs();
    let result = Association::connect(Alerted, &caller, REQUEST).await;
    let text = result.err().expect("no association").to_string();
    assert!(text.contains("TLS: UnknownCA"), "{text}");
    assert!(!text.contains("t_selector"), "{text}");
}

#[tokio::test]
async fn a_congested_peer_is_not_blamed_on_a_setting() {
    let (caller, _) = configs();
    let (left, mut right) = tokio::io::duplex(1024);
    let peer = async {
        assert!(right.read(&mut [0; 64]).await.unwrap() > 0);
        // A disconnect request with reason 1.
        right
            .write_all(&[3, 0, 0, 11, 6, 0x80, 0, 1, 0, 0, 1])
            .await
            .unwrap();
    };
    let (result, ()) = tokio::join!(Association::connect(left, &caller, REQUEST), peer);
    assert_refused(&result.unwrap_err(), Layer::Cotp, "no setting to change");
}

#[tokio::test]
async fn a_session_refusal_without_detail_does_not_blame_the_s_selector() {
    let (result, _) = answered_by(Spdu::Refuse {
        reason: Some(2),
        user_data: Vec::new(),
    })
    .await;
    let error = result.unwrap_err();
    assert_refused(&error, Layer::Session, "remote.p_selector=00000002");
    assert!(!error.to_string().contains("s_selector"), "{error}");
}

#[tokio::test]
async fn a_provider_reason_wins_over_a_result_list_that_does_not_fit() {
    let reject = presentation::Reject {
        results: vec![0],
        provider_reason: Some(3),
        ..presentation::Reject::default()
    };
    let (result, _) = answered_by(Spdu::Refuse {
        reason: Some(2),
        user_data: reject.encode(),
    })
    .await;
    assert_refused(&result.unwrap_err(), Layer::Presentation, "address unknown");
}

#[tokio::test]
async fn a_setup_that_cannot_be_read_is_aborted() {
    let (mut peer, stream) = tokio::io::duplex(1024);
    let (_, called) = configs();
    // A COTP connection request, then data that is no connect.
    let request = [
        0x11, 0xe0, 0, 0, 0, 1, 0, 0xc0, 0x01, 0x0a, 0xc1, 0x02, 0, 1, 0xc2, 0x02, 0, 2,
    ];
    peer.write_all(&[3, 0, 0, 22]).await.unwrap();
    peer.write_all(&request).await.unwrap();
    peer.write_all(&[3, 0, 0, 9, 2, 0xf0, 0x80, 0x42, 0x00])
        .await
        .unwrap();
    assert!(Association::accept(stream, &called).await.is_err());
    let mut answer = Vec::new();
    peer.read_to_end(&mut answer).await.unwrap();
    // The connection confirm, then an abort for a protocol error.
    assert!(
        answer.ends_with(&[2, 0xf0, 0x80, 0x19, 0x03, 0x11, 0x01, 0x05]),
        "{answer:02x?}"
    );
}
