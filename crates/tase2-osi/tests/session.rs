use proptest::prelude::*;
use tase2_osi::OsiError;
use tase2_osi::session::{SessionConnect, Spdu, abort_reason, refusal_reason};

fn check(spdu: Spdu, bytes: &[u8]) {
    assert_eq!(spdu.encode().unwrap(), bytes);
    assert_eq!(Spdu::decode(bytes).unwrap(), spdu);
}

#[test]
fn connect_bytes() {
    let connect = Spdu::Connect(SessionConnect {
        calling_selector: Some(vec![0, 1]),
        called_selector: Some(vec![0, 2]),
        user_data: vec![0xaa, 0xbb],
        ..SessionConnect::default()
    });
    check(
        connect,
        &[
            0x0d, 0x18, // connect
            0x05, 0x06, 0x13, 0x01, 0x00, 0x16, 0x01, 0x02, // options, version 2
            0x14, 0x02, 0x00, 0x02, // duplex
            0x33, 0x02, 0x00, 0x01, // calling selector
            0x34, 0x02, 0x00, 0x02, // called selector
            0xc1, 0x02, 0xaa, 0xbb, // user data
        ],
    );
}

#[test]
fn data_bytes() {
    check(
        Spdu::Data(vec![0x61, 0x00]),
        &[0x01, 0x00, 0x01, 0x00, 0x61, 0x00],
    );
}

#[test]
fn release_abort_and_refuse_bytes() {
    let user_data = vec![0xaa];
    check(
        Spdu::Finish {
            user_data: user_data.clone(),
        },
        &[0x09, 0x06, 0x11, 0x01, 0x01, 0xc1, 0x01, 0xaa],
    );
    check(
        Spdu::Disconnect {
            user_data: user_data.clone(),
        },
        &[0x0a, 0x03, 0xc1, 0x01, 0xaa],
    );
    check(
        Spdu::Abort {
            flags: 3,
            user_data,
        },
        &[0x19, 0x06, 0x11, 0x01, 0x03, 0xc1, 0x01, 0xaa],
    );
    check(
        Spdu::Refuse {
            reason: Some(129),
            user_data: Vec::new(),
        },
        &[
            0x0c, 0x09, 0x11, 0x01, 0x01, 0x16, 0x01, 0x02, 0x32, 0x01, 0x81,
        ],
    );
    check(
        Spdu::Refuse {
            reason: Some(2),
            user_data: vec![0xaa],
        },
        &[
            0x0c, 0x0e, 0x11, 0x01, 0x01, 0x14, 0x02, 0x00, 0x02, 0x16, 0x01, 0x02, 0x32, 0x02,
            0x02, 0xaa,
        ],
    );
    check(Spdu::AbortAccept, &[0x1a, 0x00]);
}

#[test]
fn reasons_are_readable() {
    assert_eq!(refusal_reason(Some(129)), "session selector unknown");
    assert_eq!(refusal_reason(None), "refused without a reason");
    assert_eq!(abort_reason(0x11), "implementation restriction");
    assert_eq!(abort_reason(3), "aborted by the user");
    assert_eq!(abort_reason(5), "protocol error");
}

#[test]
fn what_we_cannot_work_with_is_named() {
    let unsupported = |bytes: &[u8]| {
        let Spdu::Connect(connect) = Spdu::decode(bytes).unwrap() else {
            panic!("not a connect");
        };
        connect.unsupported()
    };
    // Version 2 and no statement about duplex, as some stacks send it.
    assert_eq!(
        unsupported(&[0x0d, 0x05, 0x05, 0x03, 0x16, 0x01, 0x02]),
        None
    );
    // Only version 1, and no version at all.
    assert_eq!(
        unsupported(&[0x0d, 0x05, 0x05, 0x03, 0x16, 0x01, 0x01]),
        Some(132)
    );
    assert_eq!(unsupported(&[0x0d, 0x00]), Some(132));
    // Half duplex.
    let half = [
        0x0d, 0x09, 0x05, 0x03, 0x16, 0x01, 0x02, 0x14, 0x02, 0x00, 0x01,
    ];
    assert_eq!(unsupported(&half), Some(134));
}

#[test]
fn what_other_stacks_leave_out_is_accepted() {
    // A finish without the transport disconnect parameter.
    assert_eq!(
        Spdu::decode(&[0x09, 0x03, 0xc1, 0x01, 0xaa]).unwrap(),
        Spdu::Finish {
            user_data: vec![0xaa]
        }
    );
    // A refusal without a reason.
    assert_eq!(
        Spdu::decode(&[0x0c, 0x00]).unwrap(),
        Spdu::Refuse {
            reason: None,
            user_data: Vec::new()
        }
    );
}

#[test]
fn what_we_would_not_read_is_not_sent() {
    let long_selector = SessionConnect {
        called_selector: Some(vec![0; 17]),
        ..SessionConnect::default()
    };
    assert!(Spdu::Connect(long_selector).encode().is_err());
    let too_much = SessionConnect {
        user_data: vec![0; 10_241],
        ..SessionConnect::default()
    };
    assert!(Spdu::Connect(too_much).encode().is_err());
}

#[test]
fn long_user_data_uses_the_long_length_form() {
    let connect = SessionConnect {
        user_data: vec![7; 600],
        ..SessionConnect::default()
    };
    // Only a connect switches to the parameter for longer user data.
    for (spdu, code) in [
        (Spdu::Connect(connect.clone()), 0xc2),
        (Spdu::Accept(connect), 0xc1),
    ] {
        let bytes = spdu.encode().unwrap();
        assert_eq!(bytes[1], 0xff);
        assert!(bytes.windows(4).any(|w| w == [code, 0xff, 0x02, 0x58]));
        assert_eq!(Spdu::decode(&bytes).unwrap(), spdu);
    }
}

#[test]
fn user_data_beyond_a_length_indicator_is_an_error() {
    let spdu = Spdu::Finish {
        user_data: vec![0; 0x1_0000],
    };
    assert!(matches!(spdu.encode(), Err(OsiError::TooLarge { .. })));
}

#[test]
fn malformed_units_are_errors() {
    let mut long_selector = vec![0x0d, 0x13, 0x33, 17];
    long_selector.extend_from_slice(&[0; 17]);
    for message in [
        &[][..],
        &[0x0d],
        &[0x0d, 0x05, 0x00],
        &[0x0d, 0xff, 0x00],
        &[0x0d, 0x00, 0x00],
        &[0x0d, 0x02, 0xc1, 0x05],
        &[0x42, 0x00],
        // An accept with only the first part of the user data.
        &[0x0e, 0x06, 0x19, 0x01, 0x01, 0xc1, 0x01, 0xaa],
        // A connect whose user data does not fit into one SPDU.
        &[0x0d, 0x03, 0x3c, 0x01, 0x01],
        &long_selector,
    ] {
        assert!(Spdu::decode(message).is_err(), "{message:02x?}");
    }
}

fn bytes(max: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..max)
}

fn connect() -> impl Strategy<Value = SessionConnect> {
    (
        proptest::option::of(bytes(17)),
        proptest::option::of(bytes(17)),
        bytes(1000),
        any::<u8>(),
        any::<u16>(),
    )
        .prop_map(
            |(calling_selector, called_selector, user_data, versions, requirements)| {
                SessionConnect {
                    calling_selector,
                    called_selector,
                    user_data,
                    versions,
                    requirements,
                }
            },
        )
}

fn spdu() -> impl Strategy<Value = Spdu> {
    prop_oneof![
        connect().prop_map(Spdu::Connect),
        connect().prop_map(Spdu::Accept),
        (any::<u8>(), bytes(600)).prop_map(|(reason, user_data)| Spdu::Refuse {
            reason: Some(reason),
            user_data,
        }),
        bytes(1000).prop_map(Spdu::Data),
        bytes(600).prop_map(|user_data| Spdu::Finish { user_data }),
        bytes(600).prop_map(|user_data| Spdu::Disconnect { user_data }),
        (any::<u8>(), bytes(600)).prop_map(|(flags, user_data)| Spdu::Abort { flags, user_data }),
        Just(Spdu::AbortAccept),
    ]
}

proptest! {
    #[test]
    fn round_trip(spdu in spdu()) {
        prop_assert_eq!(Spdu::decode(&spdu.encode().unwrap()).unwrap(), spdu);
    }

    #[test]
    fn random_bytes_never_panic(message in bytes(200)) {
        let _ = Spdu::decode(&message);
    }
}
