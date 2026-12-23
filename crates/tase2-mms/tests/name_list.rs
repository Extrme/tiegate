use proptest::prelude::*;
use tase2_mms::MmsError;
use tase2_mms::connection::{self, Options};
use tase2_mms::initiate::Limits;
use tase2_mms::link;
use tase2_mms::name_list::{
    NameClass, NameListPart, NameListRequest, Scope, name_list_request, name_list_response,
    parse_name_list_request, parse_name_list_response,
};
use tase2_mms::pdu::{Pdu, Service};
use tase2_osi::association::{Association, AssociationConfig, Received};

#[test]
fn the_messages_have_the_expected_bytes() {
    let request = NameListRequest {
        class: NameClass::Variables,
        scope: Scope::Domain("D".into()),
        continue_after: Some("b".into()),
    };
    let service = name_list_request(&request);
    assert_eq!(service.number, 1);
    assert_eq!(
        service.content,
        [
            0xa0, 0x03, 0x80, 0x01, 0x00, // named variables
            0xa1, 0x03, 0x81, 0x01, b'D', // of domain D
            0x82, 0x01, b'b', // after b
        ]
    );
    assert_eq!(parse_name_list_request(&service).unwrap(), request);

    let domains = NameListRequest {
        class: NameClass::Domains,
        scope: Scope::Vmd,
        continue_after: None,
    };
    assert_eq!(
        name_list_request(&domains).content,
        [0xa0, 0x03, 0x80, 0x01, 0x09, 0xa1, 0x02, 0x80, 0x00]
    );

    let part = NameListPart {
        names: vec!["a".into(), "b".into()],
        more_follows: false,
    };
    let service = name_list_response(&part);
    assert_eq!(
        service.content,
        [
            0xa0, 0x06, 0x1a, 0x01, b'a', 0x1a, 0x01, b'b', 0x81, 0x01, 0x00
        ]
    );
    assert_eq!(parse_name_list_response(&service).unwrap(), part);

    // Without the last field, more follows.
    let open = Service {
        number: 1,
        constructed: true,
        content: vec![0xa0, 0x00],
    };
    assert!(parse_name_list_response(&open).unwrap().more_follows);
}

/// Asks a scripted peer for a list; it answers each request with what `parts`
/// makes of it.
async fn list_from(
    mut parts: impl FnMut(NameListRequest) -> NameListPart + Send + 'static,
) -> Result<Vec<String>, MmsError> {
    let (left, right) = tokio::io::duplex(1 << 20);
    let config = AssociationConfig::default();
    let limits = Limits::default();
    let answer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        link::accept(incoming, &limits).await.unwrap()
    };
    let (ours, mut peer) = tokio::join!(link::connect(left, &config, &limits), answer);
    let connection = connection::spawn(ours.unwrap(), Options::default());
    tokio::spawn(async move {
        while let Ok(Received::Data(message)) = peer.association.recv().await {
            let Ok(Pdu::ConfirmedRequest {
                invoke_id, service, ..
            }) = Pdu::decode(&message)
            else {
                break;
            };
            let part = parts(parse_name_list_request(&service).unwrap());
            let service = name_list_response(&part);
            let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
            peer.association.send(&answer).await.unwrap();
        }
    });
    connection
        .handle
        .name_list(NameClass::Variables, Scope::Vmd)
        .await
}

#[tokio::test]
async fn a_list_in_parts_is_read_completely_and_in_order() {
    let all: Vec<String> = (0..10).map(|number| format!("v{number}")).collect();
    let peers = all.clone();
    let names = list_from(move |request| {
        let start = request.continue_after.map_or(0, |after| {
            peers.iter().position(|name| *name == after).unwrap() + 1
        });
        let end = (start + 3).min(peers.len());
        NameListPart {
            names: peers[start..end].to_vec(),
            more_follows: end < peers.len(),
        }
    })
    .await
    .unwrap();
    assert_eq!(names, all);
}

#[tokio::test]
async fn a_peer_that_repeats_itself_does_not_keep_us_asking() {
    let mut asked = 0;
    let result = list_from(move |_| {
        asked += 1;
        assert!(asked < 10, "still asking");
        NameListPart {
            names: vec!["same".into()],
            more_follows: true,
        }
    })
    .await;
    assert!(matches!(result, Err(MmsError::Protocol(_))), "{result:?}");

    let empty = list_from(|_| NameListPart {
        names: Vec::new(),
        more_follows: true,
    })
    .await;
    assert!(matches!(empty, Err(MmsError::Protocol(_))), "{empty:?}");
}

#[tokio::test]
async fn a_list_without_an_end_is_not_believed() {
    let mut next = 0_u64;
    let result = list_from(move |_| {
        let names = (next..next + 5000).map(|n| n.to_string()).collect();
        next += 5000;
        NameListPart {
            names,
            more_follows: true,
        }
    })
    .await;
    assert!(matches!(result, Err(MmsError::Protocol(_))), "{result:?}");
}

fn request() -> impl Strategy<Value = NameListRequest> {
    let class = prop_oneof![
        Just(NameClass::Variables),
        Just(NameClass::VariableLists),
        Just(NameClass::Domains),
    ];
    let scope = prop_oneof![
        Just(Scope::Vmd),
        ".{0,20}".prop_map(Scope::Domain),
        Just(Scope::Association),
    ];
    (class, scope, proptest::option::of(".{0,20}")).prop_map(|(class, scope, continue_after)| {
        NameListRequest {
            class,
            scope,
            continue_after,
        }
    })
}

proptest! {
    #[test]
    fn messages_survive_a_round_trip(
        request in request(),
        names in proptest::collection::vec(".{0,32}", 0..30),
        more_follows in any::<bool>(),
    ) {
        prop_assert_eq!(parse_name_list_request(&name_list_request(&request)).unwrap(), request);
        let part = NameListPart { names, more_follows };
        prop_assert_eq!(parse_name_list_response(&name_list_response(&part)).unwrap(), part);
    }
}
