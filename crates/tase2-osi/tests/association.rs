use tase2_ber::Oid;
use tase2_osi::association::{Association, AssociationConfig, OsiAddress, Received};
use tase2_osi::{Layer, OsiError};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};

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
            detail: "aborted by the user".to_owned()
        }
    );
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
