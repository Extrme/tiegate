use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::pdu::Pdu;
use tase2_mms::{MmsError, ServiceError};
use tase2_osi::acse::Diagnostic;
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::DuplexStream;

async fn open(
    caller: Limits,
    called: Limits,
) -> (
    Result<Link<DuplexStream>, MmsError>,
    Result<Link<DuplexStream>, MmsError>,
) {
    let (left, right) = tokio::io::duplex(1024);
    let config = AssociationConfig::default();
    let answer = async {
        let incoming = Association::accept(right, &config).await?;
        link::accept(incoming, &called).await
    };
    tokio::join!(link::connect(left, &config, &caller), answer)
}

#[tokio::test]
async fn both_sides_agree_on_the_same_limits() {
    let small = Limits {
        max_message: 4000,
        max_outstanding: 3,
        nesting: 6,
    };
    let (caller, called) = open(Limits::default(), small).await;
    let (mut caller, mut called) = (caller.unwrap(), called.unwrap());
    assert_eq!(caller.negotiated, called.negotiated);
    assert_eq!(caller.negotiated.max_message, 4000);
    assert_eq!(caller.negotiated.max_outstanding, 3);

    let conclude = Pdu::ConcludeRequest.encode();
    let (sent, received) = tokio::join!(
        caller.association.send(&conclude),
        called.association.recv()
    );
    sent.unwrap();
    assert_eq!(received.unwrap(), Received::Data(conclude));
}

#[tokio::test]
async fn limits_we_cannot_work_with_refuse_the_association() {
    let tiny = Limits {
        max_message: 500,
        ..Limits::default()
    };
    let (caller, called) = open(tiny, Limits::default()).await;
    let caller = caller.unwrap_err();
    assert!(
        matches!(
            caller,
            MmsError::Refused(ServiceError {
                class: ServiceError::INITIATE,
                ..
            })
        ),
        "{caller}"
    );
    assert!(matches!(called, Err(MmsError::Protocol(_))));
}

#[tokio::test]
async fn an_accept_without_an_initiate_response_is_aborted() {
    let (left, right) = tokio::io::duplex(1024);
    let config = AssociationConfig::default();
    let peer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        let mut association = incoming
            .accept(&Pdu::ConcludeResponse.encode())
            .await
            .unwrap();
        association.recv().await.unwrap()
    };
    let limits = Limits::default();
    let (caller, seen) = tokio::join!(link::connect(left, &config, &limits), peer);
    assert!(matches!(caller, Err(MmsError::Protocol(_))));
    assert!(matches!(seen, Received::Abort { .. }), "{seen:?}");
}

#[tokio::test]
async fn a_refusal_by_the_layers_below_stays_readable() {
    let (left, right) = tokio::io::duplex(1024);
    let config = AssociationConfig::default();
    let peer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        incoming.refuse(Diagnostic::User(7), None).await.unwrap();
    };
    let limits = Limits::default();
    let (caller, ()) = tokio::join!(link::connect(left, &config, &limits), peer);
    let text = caller.unwrap_err().to_string();
    assert!(text.contains("called AP title"), "{text}");
}
