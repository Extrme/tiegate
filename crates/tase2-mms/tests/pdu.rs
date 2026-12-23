use proptest::prelude::*;
use tase2_ber::BitString;
use tase2_mms::identify::{self, Identity};
use tase2_mms::initiate::{Initiate, Limits, parameter, service};
use tase2_mms::partner;
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::{MmsError, RejectReason, ServiceError};

fn roundtrip(pdu: Pdu, bytes: &[u8]) {
    assert_eq!(pdu.encode(), bytes);
    assert_eq!(Pdu::decode(bytes).unwrap(), pdu);
}

#[test]
fn initiate_has_the_expected_bytes() {
    let expected = [
        0xa8, 0x26, // initiate request
        0x80, 0x03, 0x01, 0x00, 0x00, // up to 65536 bytes per message
        0x81, 0x01, 0x05, 0x82, 0x01, 0x05, // 5 outstanding each way
        0x83, 0x01, 0x0a, // 10 levels
        0xa4, 0x16, 0x80, 0x01, 0x01, // version 1
        0x81, 0x03, 0x05, 0xf1, 0x00, // parameters
        0x82, 0x0c, 0x03, 0x6e, 0x1c, 0, 0, 0, 0, 0, 0, 0, 0x01, 0x10, // services
    ];
    roundtrip(
        Pdu::InitiateRequest(Initiate::propose(&Limits::default())),
        &expected,
    );
}

#[test]
fn the_other_pdus_have_the_expected_bytes() {
    roundtrip(Pdu::ConcludeRequest, &[0x8b, 0x00]);
    roundtrip(Pdu::ConcludeResponse, &[0x8c, 0x00]);
    roundtrip(
        Pdu::ConfirmedRequest {
            invoke_id: 1,
            modifiers: false,
            service: identify::request(),
        },
        &[0xa0, 0x05, 0x02, 0x01, 0x01, 0x82, 0x00],
    );
    roundtrip(
        Pdu::ConfirmedResponse {
            invoke_id: 1,
            service: Identity {
                vendor: "A".into(),
                model: "B".into(),
                revision: "C".into(),
            }
            .response(),
        },
        &[
            0xa1, 0x0e, 0x02, 0x01, 0x01, 0xa2, 0x09, 0x80, 0x01, 0x41, 0x81, 0x01, 0x42, 0x82,
            0x01, 0x43,
        ],
    );
    roundtrip(
        Pdu::ConfirmedError {
            invoke_id: 200,
            error: ServiceError { class: 7, code: 3 },
        },
        &[
            0xa2, 0x0b, 0x80, 0x02, 0x00, 0xc8, 0xa2, 0x05, 0xa0, 0x03, 0x87, 0x01, 0x03,
        ],
    );
    roundtrip(
        Pdu::InitiateError(ServiceError { class: 8, code: 0 }),
        &[0xaa, 0x05, 0xa0, 0x03, 0x88, 0x01, 0x00],
    );
    roundtrip(
        Pdu::Reject {
            invoke_id: Some(7),
            reason: RejectReason::UNRECOGNIZED_SERVICE,
        },
        &[0xa4, 0x06, 0x80, 0x01, 0x07, 0x81, 0x01, 0x01],
    );
    roundtrip(Pdu::CancelRequest(7), &[0x85, 0x01, 0x07]);
}

#[test]
fn what_cannot_be_read_is_rejected_unless_it_is_a_reject() {
    let reject = |bytes: &[u8]| partner::invalid(bytes).map(|pdu| pdu.encode());
    // Nothing to tell a request by.
    let anonymous = Some(vec![0xa4, 0x03, 0x85, 0x01, 0x01]);
    assert_eq!(reject(&[0x01, 0x00]), anonymous);
    assert_eq!(reject(&[0xa0, 0x02, 0x82]), anonymous);
    assert_eq!(reject(&[0xa1, 0x03, 0x02, 0x01, 0x07]), anonymous);
    // A request whose service is missing still shows its invoke id.
    assert_eq!(
        reject(&[0xa0, 0x03, 0x02, 0x01, 0x07]),
        Some(vec![0xa4, 0x06, 0x80, 0x01, 0x07, 0x85, 0x01, 0x01])
    );
    // A damaged reject gets no answer.
    assert_eq!(reject(&[0xa4, 0x03, 0x80, 0x01, 0x07]), None);
    // Not even one whose damage hides where it ends.
    assert_eq!(reject(&[0xa4, 0x80, 0x80, 0x7f]), None);
    assert_eq!(reject(&[0xa4, 0x20, 0x80]), None);
}

#[test]
fn a_cancel_is_answered_by_its_invoke_id_and_answers_to_one_are_not() {
    let identity = Identity {
        vendor: String::new(),
        model: String::new(),
        revision: String::new(),
    };
    assert_eq!(
        partner::answer(&Pdu::CancelRequest(7), &identity),
        Some(Pdu::Reject {
            invoke_id: Some(7),
            reason: RejectReason::NOTHING_TO_CANCEL,
        })
    );
    assert_eq!(partner::answer(&Pdu::Other(6), &identity), None);
    assert_eq!(partner::answer(&Pdu::Other(7), &identity), None);
}

#[test]
fn we_never_answer_with_more_than_was_proposed() {
    let ours = Limits::default();
    let mut request = Initiate::propose(&ours);
    // A peer that will ask us nothing, and knows no alternate access.
    request.max_outstanding_calling = 0;
    request.parameters.set(parameter::ALTERNATE_ACCESS, false);
    let (response, negotiated) = request.answer(&ours).unwrap();
    assert_eq!(response.max_outstanding_calling, 0);
    assert_eq!(negotiated.max_outstanding_peer, 0);
    assert_eq!(response.parameters, request.parameters);
    assert_eq!(negotiated.parameters, request.parameters);

    // The other way round, what the peer adds or leaves out is not used.
    let mut response = Initiate::propose(&ours);
    response.parameters.set(parameter::VARIABLE_LISTS, false);
    response.parameters.set(4, true);
    let agreed = Initiate::propose(&ours).agree(&response, &ours).unwrap();
    assert!(agreed.parameters.get(parameter::NAMED_VARIABLES));
    assert!(!agreed.parameters.get(parameter::VARIABLE_LISTS));
    assert!(!agreed.parameters.get(4));
}

#[test]
fn limits_beyond_what_we_work_with_are_brought_into_range() {
    let wide = Limits {
        max_message: 1 << 30,
        max_outstanding: u16::MAX,
        nesting: u8::MAX,
    };
    let proposal = Initiate::propose(&wide);
    assert_eq!(proposal.max_message, Some(65536));
    assert_eq!(proposal.max_outstanding_calling, 32767);
    assert_eq!(proposal.nesting, Some(127));
}

#[test]
fn a_request_with_modifiers_is_recognised() {
    let bytes = [0xa0, 0x07, 0x02, 0x01, 0x01, 0x30, 0x00, 0x82, 0x00];
    let pdu = Pdu::decode(&bytes).unwrap();
    assert!(matches!(
        pdu,
        Pdu::ConfirmedRequest {
            modifiers: true,
            ..
        }
    ));
}

fn us() -> Identity {
    Identity {
        vendor: "TieGate".into(),
        model: "gateway".into(),
        revision: "1".into(),
    }
}

#[test]
fn the_partner_gets_an_answer_to_every_request() {
    let request = |number, modifiers| Pdu::ConfirmedRequest {
        invoke_id: 9,
        modifiers,
        service: Service::primitive(number, Vec::new()),
    };
    let identified = partner::answer(&request(identify::SERVICE, false), &us()).unwrap();
    let Pdu::ConfirmedResponse { invoke_id, service } = identified else {
        panic!("{identified:?}");
    };
    assert_eq!(invoke_id, 9);
    assert_eq!(Identity::from_response(&service).unwrap(), us());

    for (pdu, invoke_id, reason) in [
        (
            request(4, false),
            Some(9),
            RejectReason::UNRECOGNIZED_SERVICE,
        ),
        (
            request(2, true),
            Some(9),
            RejectReason::UNRECOGNIZED_MODIFIER,
        ),
        (Pdu::Other(5), None, RejectReason::UNKNOWN_PDU_TYPE),
    ] {
        assert_eq!(
            partner::answer(&pdu, &us()),
            Some(Pdu::Reject { invoke_id, reason })
        );
    }
    assert_eq!(
        partner::answer(&Pdu::ConcludeRequest, &us()),
        Some(Pdu::ConcludeResponse)
    );
    assert_eq!(partner::answer(&Pdu::ConcludeResponse, &us()), None);
}

#[test]
fn the_smaller_limits_win() {
    let ours = Limits::default();
    let proposal = Initiate::propose(&ours);
    let mut answer = Initiate::propose(&Limits {
        max_message: 8000,
        max_outstanding: 2,
        nesting: 4,
    });
    let agreed = proposal.agree(&answer, &ours).unwrap();
    assert_eq!(agreed.max_message, 8000);
    assert_eq!(agreed.max_outstanding, 2);
    assert_eq!(agreed.nesting, 4);
    assert!(agreed.peer_services.get(service::READ));

    // A peer cannot raise our limits.
    answer.max_message = Some(1_000_000);
    answer.max_outstanding_calling = 1000;
    let agreed = proposal.agree(&answer, &ours).unwrap();
    assert_eq!(agreed.max_message, ours.max_message);
    assert_eq!(agreed.max_outstanding, ours.max_outstanding);
}

#[test]
fn limits_that_make_work_impossible_are_refused() {
    let ours = Limits::default();
    let proposal = Initiate::propose(&ours);
    let change = |change: fn(&mut Initiate)| {
        let mut answer = proposal.clone();
        change(&mut answer);
        proposal.agree(&answer, &ours)
    };
    for result in [
        change(|a| a.max_message = Some(100)),
        change(|a| a.max_message = Some(-1)),
        change(|a| a.max_outstanding_calling = 0),
        change(|a| a.version = 2),
    ] {
        assert!(matches!(result, Err(MmsError::Protocol(_))), "{result:?}");
    }

    let mut request = proposal.clone();
    request.max_outstanding_called = 0;
    assert!(request.answer(&ours).is_err());
}

#[test]
fn damaged_pdus_are_errors() {
    for bytes in [
        &[][..],
        &[0xa0],
        &[0xa0, 0x05, 0x02, 0x01],
        &[0x30, 0x00],
        &[0x8b, 0x00, 0x00],
        &[0x8b, 0x01, 0x00],
        &[0xa0, 0x03, 0x02, 0x01, 0x01],
        &[0xa8, 0x00],
        // A reject reason and an error class that are no context tags.
        &[0xa4, 0x03, 0x40, 0x01, 0x82],
        &[0xaa, 0x05, 0xa0, 0x03, 0x48, 0x01, 0x00],
    ] {
        assert!(Pdu::decode(bytes).is_err(), "{bytes:02x?}");
    }
}

fn bit_string() -> impl Strategy<Value = BitString<'static>> {
    proptest::collection::vec(any::<bool>(), 0..100).prop_map(|values| {
        let mut bits = BitString::zeros(values.len());
        for (index, value) in values.iter().enumerate() {
            bits.set(index, *value);
        }
        bits
    })
}

fn initiate() -> impl Strategy<Value = Initiate> {
    (
        any::<Option<i64>>(),
        any::<(u16, u16, u16)>(),
        any::<Option<u8>>(),
        bit_string(),
        bit_string(),
    )
        .prop_map(
            |(max_message, (calling, called, version), nesting, parameters, services)| Initiate {
                max_message,
                max_outstanding_calling: calling,
                max_outstanding_called: called,
                nesting,
                version,
                parameters,
                services,
            },
        )
}

fn service_of() -> impl Strategy<Value = Service> {
    (
        0_u32..200,
        any::<bool>(),
        proptest::collection::vec(any::<u8>(), 0..40),
    )
        .prop_map(|(number, constructed, content)| Service {
            number,
            constructed,
            content,
        })
}

fn pdu() -> impl Strategy<Value = Pdu> {
    let error = (0_u32..13, any::<i64>()).prop_map(|(class, code)| ServiceError { class, code });
    prop_oneof![
        (any::<u32>(), service_of()).prop_map(|(invoke_id, service)| Pdu::ConfirmedRequest {
            invoke_id,
            modifiers: false,
            service
        }),
        (any::<u32>(), service_of())
            .prop_map(|(invoke_id, service)| Pdu::ConfirmedResponse { invoke_id, service }),
        (any::<u32>(), error.clone())
            .prop_map(|(invoke_id, error)| Pdu::ConfirmedError { invoke_id, error }),
        service_of().prop_map(Pdu::Unconfirmed),
        (any::<Option<u32>>(), 1_u32..12, any::<i64>()).prop_map(|(invoke_id, kind, code)| {
            Pdu::Reject {
                invoke_id,
                reason: RejectReason { kind, code },
            }
        }),
        initiate().prop_map(Pdu::InitiateRequest),
        initiate().prop_map(Pdu::InitiateResponse),
        error.clone().prop_map(Pdu::InitiateError),
        error.prop_map(Pdu::ConcludeError),
    ]
}

proptest! {
    #[test]
    fn every_pdu_survives_a_round_trip(pdu in pdu()) {
        prop_assert_eq!(Pdu::decode(&pdu.encode()).unwrap(), pdu);
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = Pdu::decode(&bytes);
    }
}
