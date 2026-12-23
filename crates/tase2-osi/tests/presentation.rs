use proptest::prelude::*;
use tase2_ber::Oid;
use tase2_osi::OsiError;
use tase2_osi::presentation::{
    Accept, Connect, ContextProposal, Pdv, Reject, acse_abstract_syntax, ber_transfer_syntax,
    check_results, decode_abort, decode_data, encode_data, encode_user_abort, mms_abstract_syntax,
};

fn proposal(id: i64, abstract_syntax: Oid) -> ContextProposal {
    ContextProposal {
        id,
        abstract_syntax,
        transfer_syntaxes: vec![ber_transfer_syntax()],
    }
}

fn pdv(context: i64, data: &[u8]) -> Pdv {
    Pdv {
        context,
        data: data.to_vec(),
    }
}

/// A connect as MMS stacks send it, with the usual context numbers.
const CONNECT: &[u8] = &[
    0x31, 0x43, // set
    0xa0, 0x03, 0x80, 0x01, 0x01, // normal mode
    0xa2, 0x3c, // parameters
    0x81, 0x04, 0x00, 0x00, 0x00, 0x01, // calling selector
    0x82, 0x04, 0x00, 0x00, 0x00, 0x02, // called selector
    0xa4, 0x23, // context definition list
    0x30, 0x0f, 0x02, 0x01, 0x01, 0x06, 0x04, 0x52, 0x01, 0x00, 0x01, // ACSE
    0x30, 0x04, 0x06, 0x02, 0x51, 0x01, // BER
    0x30, 0x10, 0x02, 0x01, 0x03, 0x06, 0x05, 0x28, 0xca, 0x22, 0x02, 0x01, // MMS
    0x30, 0x04, 0x06, 0x02, 0x51, 0x01, // BER
    0x61, 0x09, 0x30, 0x07, 0x02, 0x01, 0x01, 0xa0, 0x02, 0x60, 0x00, // user data
];

fn connect() -> Connect {
    Connect {
        calling_selector: Some(vec![0, 0, 0, 1]),
        called_selector: Some(vec![0, 0, 0, 2]),
        contexts: vec![
            proposal(1, acse_abstract_syntax()),
            proposal(3, mms_abstract_syntax()),
        ],
        user_data: vec![pdv(1, &[0x60, 0x00])],
    }
}

#[test]
fn connect_bytes() {
    assert_eq!(connect().encode(), CONNECT);
    assert_eq!(Connect::decode(CONNECT).unwrap(), connect());
}

#[test]
fn accept_bytes() {
    let accept = Accept {
        responding_selector: Some(vec![0, 0, 0, 1]),
        results: vec![0, 0],
        user_data: vec![pdv(1, &[0x61, 0x00])],
    };
    let bytes: &[u8] = &[
        0x31, 0x2c, 0xa0, 0x03, 0x80, 0x01, 0x01, 0xa2, 0x25, 0x83, 0x04, 0x00, 0x00, 0x00, 0x01,
        0xa5, 0x12, 0x30, 0x07, 0x80, 0x01, 0x00, 0x81, 0x02, 0x51, 0x01, 0x30, 0x07, 0x80, 0x01,
        0x00, 0x81, 0x02, 0x51, 0x01, 0x61, 0x09, 0x30, 0x07, 0x02, 0x01, 0x01, 0xa0, 0x02, 0x61,
        0x00,
    ];
    assert_eq!(accept.encode(), bytes);
    assert_eq!(Accept::decode(bytes).unwrap(), accept);
}

#[test]
fn data_reject_and_abort_bytes() {
    let data = [
        0x61, 0x09, 0x30, 0x07, 0x02, 0x01, 0x03, 0xa0, 0x02, 0xa0, 0x00,
    ];
    assert_eq!(encode_data(&[pdv(3, &[0xa0, 0x00])]), data);
    assert_eq!(decode_data(&data).unwrap(), [pdv(3, &[0xa0, 0x00])]);

    let reject = Reject {
        provider_reason: Some(3),
        ..Reject::default()
    };
    assert_eq!(reject.encode(), [0x30, 0x03, 0x8a, 0x01, 0x03]);
    assert_eq!(Reject::decode(&reject.encode()).unwrap(), reject);

    let abort = encode_user_abort(&[pdv(1, &[0x64, 0x00])]);
    assert_eq!(
        abort,
        [
            0xa0, 0x0b, 0x61, 0x09, 0x30, 0x07, 0x02, 0x01, 0x01, 0xa0, 0x02, 0x64, 0x00
        ]
    );
    assert_eq!(decode_abort(&abort).unwrap(), [pdv(1, &[0x64, 0x00])]);
    // An abort by the provider carries nothing for us.
    assert!(
        decode_abort(&[0x30, 0x03, 0x80, 0x01, 0x00])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_named_transfer_syntax_and_the_octet_aligned_form_are_read() {
    let data = [
        0x61, 0x0d, 0x30, 0x0b, 0x06, 0x02, 0x51, 0x01, 0x02, 0x01, 0x03, 0x81, 0x02, 0xa0, 0x00,
    ];
    assert_eq!(decode_data(&data).unwrap(), [pdv(3, &[0xa0, 0x00])]);
}

#[test]
fn other_context_numbers_are_taken_as_they_come() {
    let mut other = connect();
    other.contexts[0].id = 7;
    other.contexts[1].id = 9;
    other.user_data[0].context = 7;
    assert_eq!(Connect::decode(&other.encode()).unwrap(), other);
}

#[test]
fn a_rejected_context_is_named() {
    let proposed = connect().contexts;
    assert!(check_results(&proposed, &[0, 0]).is_ok());
    for (results, name) in [(&[0, 2][..], "MMS"), (&[2, 0], "ACSE")] {
        let Err(OsiError::Refused { reason, .. }) = check_results(&proposed, results) else {
            panic!("{results:?} was accepted");
        };
        assert!(reason.contains(name), "{reason}");
    }
    // A missing answer is not a rejection.
    assert!(matches!(
        check_results(&proposed, &[0]),
        Err(OsiError::Protocol { .. })
    ));
}

#[test]
fn what_was_not_offered_or_is_missing_is_an_error() {
    // An accept that selects another transfer syntax for its one context.
    let other_syntax = [
        0x31, 0x10, 0xa2, 0x0e, 0xa5, 0x0c, 0x30, 0x0a, 0x80, 0x01, 0x00, 0x81, 0x02, 0x51, 0x02,
        0x61, 0x00,
    ];
    assert!(Accept::decode(&other_syntax).is_err());
    // Data that names another transfer syntax.
    let data = [
        0x61, 0x0d, 0x30, 0x0b, 0x06, 0x02, 0x51, 0x02, 0x02, 0x01, 0x03, 0xa0, 0x02, 0xa0, 0x00,
    ];
    assert!(decode_data(&data).is_err());
    // No parameters at all, and a mode other than normal mode.
    assert!(Accept::decode(&[0x31, 0x00]).is_err());
    let other_mode = [0x31, 0x07, 0xa0, 0x03, 0x80, 0x01, 0x00, 0xa2, 0x00];
    assert!(Connect::decode(&other_mode).is_err());
    // One number for two contexts.
    let twice = Connect {
        contexts: vec![
            proposal(1, acse_abstract_syntax()),
            proposal(1, mms_abstract_syntax()),
        ],
        ..Connect::default()
    };
    assert!(Connect::decode(&twice.encode()).is_err());
}

#[test]
fn malformed_units_are_errors() {
    let mut long_selector = vec![0x31, 0x15, 0xa2, 0x13, 0x81, 17];
    long_selector.extend_from_slice(&[0; 17]);
    for message in [
        &[][..],
        &[0x31],
        &[0x31, 0x05, 0x00],
        &[0x04, 0x00],
        &long_selector,
    ] {
        assert!(Connect::decode(message).is_err(), "{message:02x?}");
    }
    assert!(decode_data(&[0x61, 0x05, 0x30, 0x03, 0x02, 0x01, 0x03]).is_err());
    assert!(decode_data(&[0x61, 0x00, 0x00]).is_err());
}

#[test]
fn too_many_contexts_are_an_error() {
    let many = Connect {
        contexts: (0..17)
            .map(|id| proposal(id, mms_abstract_syntax()))
            .collect(),
        ..Connect::default()
    };
    assert!(Connect::decode(&many.encode()).is_err());
}

fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..max)
}

fn pdvs() -> impl Strategy<Value = Vec<Pdv>> {
    proptest::collection::vec(
        (any::<i64>(), bytes(300)).prop_map(|(context, data)| Pdv { context, data }),
        0..4,
    )
}

fn contexts() -> impl Strategy<Value = Vec<ContextProposal>> {
    let syntax = prop_oneof![Just(acse_abstract_syntax()), Just(mms_abstract_syntax())];
    proptest::collection::vec(
        (any::<i64>(), syntax).prop_map(|(id, syntax)| proposal(id, syntax)),
        0..4,
    )
}

fn results() -> impl Strategy<Value = Vec<i64>> {
    proptest::collection::vec(0_i64..3, 0..4)
}

proptest! {
    #[test]
    fn connect_round_trip(
        calling_selector in proptest::option::of(bytes(17)),
        called_selector in proptest::option::of(bytes(17)),
        contexts in contexts(),
        user_data in pdvs(),
    ) {
        let connect = Connect { calling_selector, called_selector, contexts, user_data };
        prop_assert_eq!(Connect::decode(&connect.encode()).unwrap(), connect);
    }

    #[test]
    fn accept_round_trip(
        responding_selector in proptest::option::of(bytes(17)),
        results in results(),
        user_data in pdvs(),
    ) {
        let accept = Accept { responding_selector, results, user_data };
        prop_assert_eq!(Accept::decode(&accept.encode()).unwrap(), accept);
    }

    #[test]
    fn reject_data_and_abort_round_trips(
        provider_reason in proptest::option::of(any::<i64>()),
        results in results(),
        user_data in pdvs(),
    ) {
        let reject = Reject { provider_reason, results, user_data: user_data.clone() };
        prop_assert_eq!(Reject::decode(&reject.encode()).unwrap(), reject);
        prop_assert_eq!(&decode_data(&encode_data(&user_data)).unwrap(), &user_data);
        prop_assert_eq!(&decode_abort(&encode_user_abort(&user_data)).unwrap(), &user_data);
    }

    #[test]
    fn random_bytes_never_panic(message in bytes(200)) {
        let _ = Connect::decode(&message);
        let _ = Accept::decode(&message);
        let _ = Reject::decode(&message);
        let _ = decode_data(&message);
        let _ = decode_abort(&message);
    }
}
