use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::pdu::{Pdu, Service};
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

/// A message of exactly `length` bytes.
fn message(length: usize) -> Vec<u8> {
    let report = |content| Pdu::Unconfirmed(Service::primitive(0, vec![0x55; content])).encode();
    // Both lengths stay in the form of this first try.
    let content = length - (report(length - 16).len() - (length - 16));
    let message = report(content);
    assert_eq!(message.len(), length);
    message
}

#[tokio::test]
async fn messages_of_the_agreed_size_arrive_in_both_directions() {
    for size in [4000, 65536] {
        let limits = Limits {
            max_message: size,
            ..Limits::default()
        };
        let (caller, called) = open(limits, limits).await;
        let (mut caller, mut called) = (caller.unwrap(), called.unwrap());
        assert_eq!(caller.negotiated.max_message, size);
        let full = message(size);
        for (from, to) in [(0, 1), (1, 0)] {
            let mut ends = [&mut caller.association, &mut called.association];
            let [first, second] = &mut ends;
            let (sender, receiver) = if from < to {
                (first, second)
            } else {
                (second, first)
            };
            let (sent, received) = tokio::join!(sender.send(&full), receiver.recv());
            sent.unwrap();
            assert_eq!(received.unwrap(), Received::Data(full.clone()));
        }
    }
}

#[tokio::test]
async fn we_do_not_promise_more_than_the_association_can_receive() {
    let (left, right) = tokio::io::duplex(1024);
    let caller_config = AssociationConfig::default();
    let called_config = AssociationConfig {
        max_message: 8000,
        ..AssociationConfig::default()
    };
    let limits = Limits::default();
    let answer = async {
        let incoming = Association::accept(right, &called_config).await?;
        link::accept(incoming, &limits).await
    };
    let (caller, called) = tokio::join!(link::connect(left, &caller_config, &limits), answer);
    assert_eq!(called.unwrap().negotiated.max_message, 8000);
    assert_eq!(caller.unwrap().negotiated.max_message, 8000);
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
