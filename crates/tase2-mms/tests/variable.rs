use proptest::prelude::*;
use tase2_ber::Reader;
use tase2_mms::connection::{self, Options};
use tase2_mms::data::Data;
use tase2_mms::initiate::Limits;
use tase2_mms::link::{self, Link};
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::variable::{
    DataAccessError, ObjectName, TypeSpec, VariableAttributes, Variables, parse_read_request,
    parse_read_response, parse_type_request, parse_type_response, parse_write_request,
    parse_write_response, read_request, read_response, type_request, type_response, write_request,
    write_response,
};
use tase2_mms::{MmsError, ServiceError};
use tase2_osi::association::{Association, AssociationConfig, Received};
use tokio::io::DuplexStream;

/// The bytes of a confirmed request with invoke id 1.
fn as_request(service: Service) -> Vec<u8> {
    Pdu::ConfirmedRequest {
        invoke_id: 1,
        modifiers: false,
        service,
    }
    .encode()
}

fn service_of(bytes: &[u8]) -> Service {
    match Pdu::decode(bytes).unwrap() {
        Pdu::ConfirmedRequest { service, .. } | Pdu::ConfirmedResponse { service, .. } => service,
        other => panic!("{other:?}"),
    }
}

fn name() -> ObjectName {
    ObjectName::domain("D", "V1")
}

#[test]
fn read_has_the_expected_bytes() {
    let request = [
        0xa0, 0x16, 0x02, 0x01, 0x01, // request 1
        0xa4, 0x11, 0xa1, 0x0f, // read, variable access specification
        0xa0, 0x0d, 0x30, 0x0b, 0xa0, 0x09, // a list of one name
        0xa1, 0x07, 0x1a, 0x01, b'D', 0x1a, 0x02, b'V', b'1',
    ];
    let variables = Variables::Each(vec![name()]);
    assert_eq!(as_request(read_request(&variables)), request);
    assert_eq!(
        parse_read_request(&service_of(&request)).unwrap(),
        variables
    );

    // A named list of the whole server.
    let list = Variables::List(ObjectName::Vmd("L".into()));
    let bytes = [
        0xa0, 0x0c, 0x02, 0x01, 0x01, 0xa4, 0x07, 0xa1, 0x05, 0xa1, 0x03, 0x80, 0x01, b'L',
    ];
    assert_eq!(as_request(read_request(&list)), bytes);

    // Two results: the first failed.
    let response = [
        0xa1, 0x0d, 0x02, 0x01, 0x01, 0xa4, 0x08, 0xa1, 0x06, 0x80, 0x01, 0x0a, 0x83, 0x01, 0xff,
    ];
    let results = vec![Err(DataAccessError::NON_EXISTENT), Ok(Data::Boolean(true))];
    assert_eq!(
        parse_read_response(&service_of(&response)).unwrap(),
        results
    );
    assert_eq!(
        Pdu::ConfirmedResponse {
            invoke_id: 1,
            service: read_response(&results)
        }
        .encode(),
        response
    );
}

#[test]
fn write_has_the_expected_bytes() {
    let request = [
        0xa0, 0x19, 0x02, 0x01, 0x01, 0xa5, 0x14, // write
        0xa0, 0x0d, 0x30, 0x0b, 0xa0, 0x09, // one name
        0xa1, 0x07, 0x1a, 0x01, b'D', 0x1a, 0x02, b'V', b'1', //
        0xa0, 0x03, 0x85, 0x01, 0x07, // one value
    ];
    let variables = Variables::Each(vec![name()]);
    let values = vec![Data::Integer(7)];
    assert_eq!(as_request(write_request(&variables, &values)), request);
    assert_eq!(
        parse_write_request(&service_of(&request)).unwrap(),
        (variables, values)
    );

    let response = [
        0xa1, 0x0a, 0x02, 0x01, 0x01, 0xa5, 0x05, 0x80, 0x01, 0x03, 0x81, 0x00,
    ];
    let results = vec![Err(DataAccessError::ACCESS_DENIED), Ok(())];
    assert_eq!(
        parse_write_response(&service_of(&response)).unwrap(),
        results
    );
    let written = Pdu::ConfirmedResponse {
        invoke_id: 1,
        service: write_response(&results),
    };
    assert_eq!(written.encode(), response);
}

#[test]
fn the_type_query_has_the_expected_bytes() {
    let request = [
        0xa0, 0x0e, 0x02, 0x01, 0x01, 0xa6, 0x09, 0xa0, 0x07, 0xa1, 0x05, 0x1a, 0x01, b'D', 0x1a,
        0x00,
    ];
    let asked = ObjectName::domain("D", "");
    assert_eq!(as_request(type_request(&asked)), request);
    assert_eq!(parse_type_request(&service_of(&request)).unwrap(), asked);

    // A structure of a float and a two-bit state.
    let response = [
        0xa1, 0x27, 0x02, 0x01, 0x01, 0xa6, 0x22, //
        0x80, 0x01, 0x00, // not deletable
        0xa2, 0x1d, 0xa2, 0x1b, 0xa1, 0x19, // type: a structure with components
        0x30, 0x0d, 0x80, 0x01, b'v', 0xa1, 0x08, // "v"
        0xa7, 0x06, 0x02, 0x01, 0x20, 0x02, 0x01, 0x08, // float 32/8
        0x30, 0x08, 0x80, 0x01, b'q', 0xa1, 0x03, 0x84, 0x01, 0x02, // "q", 2 bits
    ];
    let attributes = VariableAttributes {
        deletable: false,
        type_spec: TypeSpec::Structure(vec![
            (
                Some("v".into()),
                TypeSpec::Float {
                    width: 32,
                    exponent: 8,
                },
            ),
            (Some("q".into()), TypeSpec::BitString(2)),
        ]),
    };
    let written = Pdu::ConfirmedResponse {
        invoke_id: 1,
        service: type_response(&attributes),
    }
    .encode();
    assert_eq!(written, response);
    assert_eq!(
        parse_type_response(&service_of(&response)).unwrap(),
        attributes
    );
}

/// The same value with every constructed length left open, as some peers send
/// it.
fn open_lengths(bytes: &[u8]) -> Vec<u8> {
    let mut open = Vec::new();
    let mut reader = Reader::with_max_depth(bytes, 64);
    while !reader.is_empty() {
        let value = reader.read().unwrap();
        if value.tag.constructed {
            // All tags here fit in one byte.
            open.push(value.raw()[0]);
            open.push(0x80);
            open.extend(open_lengths(value.value()));
            open.extend([0, 0]);
        } else {
            open.extend_from_slice(value.raw());
        }
    }
    open
}

#[tokio::test]
async fn a_deep_type_with_open_lengths_arrives() {
    let (connection, mut peer) = open(65536).await;
    let attributes = VariableAttributes {
        deletable: false,
        type_spec: nested(8),
    };
    let service = type_response(&attributes);
    let answering = tokio::spawn(async move {
        let Received::Data(message) = peer.association.recv().await.unwrap() else {
            panic!("no request");
        };
        let Pdu::ConfirmedRequest { invoke_id, .. } = Pdu::decode(&message).unwrap() else {
            panic!("no request");
        };
        let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
        peer.association.send(&open_lengths(&answer)).await.unwrap();
        peer
    });
    let answer = connection.handle.variable_type(&name()).await.unwrap();
    assert_eq!(answer, attributes);
    drop(answering.await.unwrap());
}

/// A peer that gives at most `most` variables per request, and never the one
/// called "big".
async fn read_from_a_limited_peer(
    most: usize,
    names: &[ObjectName],
) -> (Result<Vec<Result<Data, DataAccessError>>, MmsError>, usize) {
    let (connection, mut peer) = open(65536).await;
    let answering = tokio::spawn(async move {
        let mut requests = 0;
        while let Ok(Received::Data(message)) = peer.association.recv().await {
            let Ok(Pdu::ConfirmedRequest {
                invoke_id, service, ..
            }) = Pdu::decode(&message)
            else {
                break;
            };
            requests += 1;
            let Variables::Each(asked) = parse_read_request(&service).unwrap() else {
                panic!("not by name");
            };
            let big = ObjectName::domain("D", "big");
            let answer = if asked.len() > most || asked.contains(&big) {
                let error = ServiceError { class: 3, code: 0 };
                Pdu::ConfirmedError { invoke_id, error }
            } else {
                let results: Vec<_> = asked
                    .iter()
                    .map(|name| Ok(Data::VisibleString(name.to_string())))
                    .collect();
                let service = read_response(&results);
                Pdu::ConfirmedResponse { invoke_id, service }
            };
            peer.association.send(&answer.encode()).await.unwrap();
        }
        requests
    });
    let results = connection.handle.read(names).await;
    drop(connection.handle);
    (results, answering.await.unwrap())
}

#[tokio::test]
async fn a_refused_read_is_asked_again_in_smaller_parts() {
    let mut names: Vec<_> = (0..20)
        .map(|number| ObjectName::domain("D", format!("v{number}")))
        .collect();
    names[7] = ObjectName::domain("D", "big");
    let (results, _) = read_from_a_limited_peer(3, &names).await;
    let results = results.unwrap();
    assert_eq!(results.len(), 20);
    for (name, result) in names.iter().zip(results) {
        let expected = if *name == names[7] {
            Err(DataAccessError::REFUSED)
        } else {
            Ok(Data::VisibleString(name.to_string()))
        };
        assert_eq!(result, expected, "{name}");
    }

    // A peer that gives nothing is not asked for each variable in turn.
    let many: Vec<_> = (0..500)
        .map(|number| ObjectName::domain("D", format!("v{number}")))
        .collect();
    let (results, requests) = read_from_a_limited_peer(0, &many).await;
    assert!(matches!(results, Err(MmsError::Service(_))), "{results:?}");
    assert!(requests < 20, "{requests}");
}

#[tokio::test]
async fn an_answer_of_another_service_is_not_taken() {
    let (connection, mut peer) = open(65536).await;
    let answering = tokio::spawn(async move {
        let Received::Data(message) = peer.association.recv().await.unwrap() else {
            panic!("no request");
        };
        let Pdu::ConfirmedRequest { invoke_id, .. } = Pdu::decode(&message).unwrap() else {
            panic!("no request");
        };
        // What would read as a successful write, but of another service.
        let mut service = write_response(&[Ok(())]);
        service.number = 13;
        let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
        peer.association.send(&answer).await.unwrap();
        peer
    });
    let written = connection.handle.write(&name(), Data::Boolean(true)).await;
    assert!(matches!(written, Err(MmsError::Protocol(_))), "{written:?}");
    drop(answering.await.unwrap());
}

/// A type nested `depth` structures deep.
fn nested(depth: usize) -> TypeSpec {
    (0..depth).fold(TypeSpec::Boolean, |inner, _| {
        TypeSpec::Structure(vec![(None, inner)])
    })
}

#[test]
fn types_nest_as_deep_as_data_may() {
    for depth in [5, 10] {
        let attributes = VariableAttributes {
            deletable: true,
            type_spec: nested(depth),
        };
        assert_eq!(
            parse_type_response(&type_response(&attributes)).unwrap(),
            attributes
        );
    }
    // And not without end.
    let attributes = VariableAttributes {
        deletable: true,
        type_spec: nested(100),
    };
    assert!(parse_type_response(&type_response(&attributes)).is_err());
}

fn object_name() -> impl Strategy<Value = ObjectName> {
    let text = "[A-Za-z0-9_$]{0,32}";
    prop_oneof![
        text.prop_map(ObjectName::Vmd),
        (text, text).prop_map(|(domain, item)| ObjectName::Domain { domain, item }),
        text.prop_map(ObjectName::Association),
    ]
}

fn variables() -> impl Strategy<Value = Variables> {
    prop_oneof![
        proptest::collection::vec(object_name(), 0..6).prop_map(Variables::Each),
        object_name().prop_map(Variables::List),
    ]
}

fn type_spec() -> impl Strategy<Value = TypeSpec> {
    let leaf = prop_oneof![
        object_name().prop_map(TypeSpec::Named),
        Just(TypeSpec::Boolean),
        any::<i32>().prop_map(TypeSpec::BitString),
        any::<u8>().prop_map(TypeSpec::Integer),
        any::<u8>().prop_map(TypeSpec::Unsigned),
        (any::<u8>(), any::<u8>())
            .prop_map(|(width, exponent)| TypeSpec::Float { width, exponent }),
        any::<i32>().prop_map(TypeSpec::OctetString),
        any::<i32>().prop_map(TypeSpec::VisibleString),
        Just(TypeSpec::GeneralizedTime),
        any::<bool>().prop_map(TypeSpec::BinaryTime),
        any::<i32>().prop_map(TypeSpec::MmsString),
    ];
    leaf.prop_recursive(4, 30, 4, |inner| {
        prop_oneof![
            (any::<u32>(), inner.clone()).prop_map(|(count, element)| TypeSpec::Array {
                count,
                element: Box::new(element),
            }),
            proptest::collection::vec((proptest::option::of("[a-z]{0,8}"), inner), 0..4)
                .prop_map(TypeSpec::Structure),
        ]
    })
}

fn result() -> impl Strategy<Value = Result<Data, DataAccessError>> {
    prop_oneof![
        any::<i64>().prop_map(|number| Ok(Data::Integer(number))),
        any::<i64>().prop_map(|code| Err(DataAccessError(code))),
    ]
}

proptest! {
    #[test]
    fn requests_and_responses_survive_a_round_trip(
        asked in variables(),
        results in proptest::collection::vec(result(), 0..10),
        written in proptest::collection::vec(any::<i64>().prop_map(DataAccessError), 0..10),
        type_spec in type_spec(),
        deletable in any::<bool>(),
    ) {
        prop_assert_eq!(parse_read_request(&read_request(&asked)).unwrap(), asked.clone());
        prop_assert_eq!(&parse_read_response(&read_response(&results)).unwrap(), &results);

        let values: Vec<Data> = results.iter().filter_map(|r| r.clone().ok()).collect();
        let request = write_request(&asked, &values);
        prop_assert_eq!(parse_write_request(&request).unwrap(), (asked, values));
        let answers: Vec<_> = written.into_iter().map(Err).chain([Ok(())]).collect();
        prop_assert_eq!(&parse_write_response(&write_response(&answers)).unwrap(), &answers);

        let attributes = VariableAttributes { deletable, type_spec };
        prop_assert_eq!(
            parse_type_response(&type_response(&attributes)).unwrap(),
            attributes
        );
    }
}

/// Our connection, and a peer that answers reads with the item of each name
/// and records how large the requests were.
async fn open(max_message: usize) -> (connection::Connection, Link<DuplexStream>) {
    let (left, right) = tokio::io::duplex(1 << 20);
    let config = AssociationConfig::default();
    let limits = Limits {
        max_message,
        ..Limits::default()
    };
    let answer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        link::accept(incoming, &limits).await.unwrap()
    };
    let ours = Limits::default();
    let (ours, peer) = tokio::join!(link::connect(left, &config, &ours), answer);
    (connection::spawn(ours.unwrap(), Options::default()), peer)
}

#[tokio::test]
async fn a_long_read_is_split_to_the_agreed_size_and_keeps_its_order() {
    let (connection, mut peer) = open(1024).await;
    let names: Vec<_> = (0..100)
        .map(|number| ObjectName::domain("domain", format!("point{number:03}")))
        .collect();
    let answering = tokio::spawn(async move {
        let mut requests = 0;
        while let Ok(Received::Data(message)) = peer.association.recv().await {
            assert!(message.len() <= 1024, "{} bytes", message.len());
            let Pdu::ConfirmedRequest {
                invoke_id, service, ..
            } = Pdu::decode(&message).unwrap()
            else {
                break;
            };
            let Variables::Each(asked) = parse_read_request(&service).unwrap() else {
                panic!("not by name");
            };
            let results: Vec<_> = asked
                .iter()
                .map(|name| Ok(Data::VisibleString(name.to_string())))
                .collect();
            let service = read_response(&results);
            let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
            peer.association.send(&answer).await.unwrap();
            requests += 1;
        }
        requests
    });

    let results = connection.handle.read(&names).await.unwrap();
    let expected: Vec<_> = names
        .iter()
        .map(|name| Ok(Data::VisibleString(name.to_string())))
        .collect();
    assert_eq!(results, expected);

    // Too much to be written together is not split.
    let values: Vec<_> = names
        .iter()
        .map(|name| (name.clone(), Data::Integer(1)))
        .collect();
    assert!(connection.handle.write_together(&values).await.is_err());

    drop(connection.handle);
    assert!(answering.await.unwrap() >= 3);
}

#[tokio::test]
async fn an_answer_with_too_few_results_is_not_trusted() {
    let (connection, mut peer) = open(65536).await;
    let answering = tokio::spawn(async move {
        let Received::Data(message) = peer.association.recv().await.unwrap() else {
            panic!("no request");
        };
        let Pdu::ConfirmedRequest { invoke_id, .. } = Pdu::decode(&message).unwrap() else {
            panic!("no request");
        };
        let service = read_response(&[Ok(Data::Boolean(true))]);
        let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
        peer.association.send(&answer).await.unwrap();
        peer
    });
    let two = [name(), name()];
    assert!(connection.handle.read(&two).await.is_err());
    drop(answering.await.unwrap());
}
