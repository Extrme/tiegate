use std::time::Duration;

use proptest::prelude::*;
use tase2_mms::connection::{self, Options};
use tase2_mms::data::Data;
use tase2_mms::initiate::Limits;
use tase2_mms::link;
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::report::{InformationReport, parse_report, report_service};
use tase2_mms::variable::{DataAccessError, ObjectName, Variables, read_response};
use tase2_osi::association::{Association, AssociationConfig, Received};

fn decode(bytes: &[u8]) -> InformationReport {
    let Pdu::Unconfirmed(service) = Pdu::decode(bytes).unwrap() else {
        panic!("not unconfirmed");
    };
    parse_report(&service).unwrap()
}

fn encode(report: &InformationReport) -> Vec<u8> {
    Pdu::Unconfirmed(report_service(report)).encode()
}

#[test]
fn a_report_of_a_named_list_is_decoded() {
    let bytes = [
        0xa3, 0x17, 0xa0, 0x15, // unconfirmed, information report
        0xa1, 0x0b, 0xa1, 0x09, 0x1a, 0x01, b'D', 0x1a, 0x04, b's', b'e', b't', b'1', // list
        0xa0, 0x06, // results
        0x85, 0x01, 0x05, // 5
        0x80, 0x01, 0x0a, // does not exist
    ];
    let expected = InformationReport {
        variables: Variables::List(ObjectName::domain("D", "set1")),
        results: vec![Ok(Data::Integer(5)), Err(DataAccessError::NON_EXISTENT)],
    };
    assert_eq!(decode(&bytes), expected);
    assert_eq!(encode(&expected), bytes);
}

#[test]
fn a_report_of_variables_one_by_one_is_decoded() {
    let bytes = [
        0xa3, 0x1d, 0xa0, 0x1b, // unconfirmed, information report
        0xa0, 0x12, // variables
        0x30, 0x07, 0xa0, 0x05, 0x80, 0x03, b'o', b'n', b'e', // one
        0x30, 0x07, 0xa0, 0x05, 0x80, 0x03, b't', b'w', b'o', // two
        0xa0, 0x05, // results
        0x83, 0x01, 0xff, // true
        0x8a, 0x00, // an empty string
    ];
    let expected = InformationReport {
        variables: Variables::Each(vec![
            ObjectName::Vmd("one".into()),
            ObjectName::Vmd("two".into()),
        ]),
        results: vec![
            Ok(Data::Boolean(true)),
            Ok(Data::VisibleString(String::new())),
        ],
    };
    assert_eq!(decode(&bytes), expected);
    assert_eq!(encode(&expected), bytes);
}

#[test]
fn what_is_no_whole_report_is_refused() {
    let report = InformationReport {
        variables: Variables::Each(vec![ObjectName::Vmd("one".into())]),
        results: Vec::new(),
    };
    assert!(parse_report(&report_service(&report)).is_err());
    let other = Service {
        number: 1,
        ..report_service(&report)
    };
    assert!(parse_report(&other).is_err());
}

#[tokio::test]
async fn a_flood_of_reports_does_not_hold_up_a_read() {
    const REPORTS: u64 = 20_000;
    const QUEUE: usize = 16;
    let (left, right) = tokio::io::duplex(1 << 16);
    let config = AssociationConfig::default();
    let limits = Limits::default();
    let answer = async {
        let incoming = Association::accept(right, &config).await.unwrap();
        link::accept(incoming, &limits).await.unwrap()
    };
    let (ours, mut peer) = tokio::join!(link::connect(left, &config, &limits), answer);
    let options = Options {
        report_queue: QUEUE,
        request_timeout: Duration::from_secs(30),
        ..Options::default()
    };
    let mut connection = connection::spawn(ours.unwrap(), options);
    let flooding = tokio::spawn(async move {
        let Received::Data(message) = peer.association.recv().await.unwrap() else {
            panic!("no request");
        };
        let Pdu::ConfirmedRequest { invoke_id, .. } = Pdu::decode(&message).unwrap() else {
            panic!("no request");
        };
        let report = encode(&InformationReport {
            variables: Variables::List(ObjectName::domain("D", "set1")),
            results: vec![Ok(Data::Integer(1))],
        });
        for _ in 0..REPORTS {
            peer.association.send(&report).await.unwrap();
        }
        let service = read_response(&[Ok(Data::Integer(7))]);
        let answer = Pdu::ConfirmedResponse { invoke_id, service }.encode();
        peer.association.send(&answer).await.unwrap();
        peer
    });

    // Nobody reads the reports meanwhile.
    let names = [ObjectName::domain("D", "v")];
    let read = connection.handle.read(&names).await.unwrap();
    assert_eq!(read, [Ok(Data::Integer(7))]);
    assert_eq!(connection.handle.lost_reports(), REPORTS - QUEUE as u64);
    for _ in 0..QUEUE {
        let service = connection.reports.try_recv().unwrap();
        assert_eq!(parse_report(&service).unwrap().results.len(), 1);
    }
    assert!(connection.reports.try_recv().is_err());
    drop(flooding.await.unwrap());
}

fn object_name() -> impl Strategy<Value = ObjectName> {
    let text = "[A-Za-z0-9_$]{0,32}";
    prop_oneof![
        text.prop_map(ObjectName::Vmd),
        (text, text).prop_map(|(domain, item)| ObjectName::Domain { domain, item }),
    ]
}

fn result() -> impl Strategy<Value = Result<Data, DataAccessError>> {
    let simple = prop_oneof![
        any::<bool>().prop_map(Data::Boolean),
        any::<i64>().prop_map(Data::Integer),
        any::<u64>().prop_map(Data::Unsigned),
        "[ -~]{0,16}".prop_map(Data::VisibleString),
    ];
    prop_oneof![
        proptest::collection::vec(simple.clone(), 0..4).prop_map(|v| Ok(Data::Structure(v))),
        simple.prop_map(Ok),
        (0..12_i64).prop_map(|code| Err(DataAccessError(code))),
    ]
}

proptest! {
    #[test]
    fn reports_survive_a_round_trip(
        list in object_name(),
        each in proptest::collection::vec((object_name(), result()), 0..10),
        results in proptest::collection::vec(result(), 0..10),
    ) {
        let named = InformationReport { variables: Variables::List(list), results };
        prop_assert_eq!(&decode(&encode(&named)), &named);
        let (names, results) = each.into_iter().unzip();
        let one_by_one = InformationReport { variables: Variables::Each(names), results };
        prop_assert_eq!(&decode(&encode(&one_by_one)), &one_by_one);
    }
}
