use proptest::prelude::*;
use tase2_ber::Oid;
use tase2_osi::acse::{
    Aare, Aarq, Apdu, Diagnostic, Naming, UserInformation, mms_application_context,
};

fn naming(arcs: &[u32], qualifier: i64) -> Naming {
    Naming {
        ap_title: Some(Oid::new(arcs).unwrap()),
        ae_qualifier: Some(qualifier),
    }
}

fn check(apdu: Apdu, bytes: &[u8]) {
    assert_eq!(apdu.encode(), bytes);
    assert_eq!(Apdu::decode(bytes).unwrap(), apdu);
}

#[test]
fn association_request_bytes() {
    let request = Apdu::Associate(Aarq {
        application_context: mms_application_context(),
        calling: naming(&[1, 1, 999, 1], 12),
        called: naming(&[1, 1, 999, 2], 13),
        user_information: Some(UserInformation {
            context: 3,
            data: vec![0xa8, 0x00],
        }),
    });
    check(
        request,
        &[
            0x60, 0x2e, // request
            0xa1, 0x07, 0x06, 0x05, 0x28, 0xca, 0x22, 0x02, 0x03, // application context
            0xa2, 0x06, 0x06, 0x04, 0x29, 0x87, 0x67, 0x02, // called AP title
            0xa3, 0x03, 0x02, 0x01, 0x0d, // called AE qualifier
            0xa6, 0x06, 0x06, 0x04, 0x29, 0x87, 0x67, 0x01, // calling AP title
            0xa7, 0x03, 0x02, 0x01, 0x0c, // calling AE qualifier
            0xbe, 0x09, 0x28, 0x07, 0x02, 0x01, 0x03, 0xa0, 0x02, 0xa8,
            0x00, // user information
        ],
    );
}

#[test]
fn response_release_and_abort_bytes() {
    check(
        Apdu::AssociateResult(Aare {
            application_context: mms_application_context(),
            result: 1,
            diagnostic: Diagnostic::CALLED_AP_TITLE_NOT_RECOGNIZED,
            responding: Naming::default(),
            user_information: None,
        }),
        &[
            0x61, 0x15, 0xa1, 0x07, 0x06, 0x05, 0x28, 0xca, 0x22, 0x02, 0x03, 0xa2, 0x03, 0x02,
            0x01, 0x01, 0xa3, 0x05, 0xa1, 0x03, 0x02, 0x01, 0x07,
        ],
    );
    check(
        Apdu::ReleaseRequest { reason: 0 },
        &[0x62, 0x03, 0x80, 0x01, 0x00],
    );
    check(
        Apdu::ReleaseResponse { reason: 0 },
        &[0x63, 0x03, 0x80, 0x01, 0x00],
    );
    check(Apdu::Abort { source: 0 }, &[0x64, 0x03, 0x80, 0x01, 0x00]);
}

#[test]
fn diagnostics_are_readable() {
    assert_eq!(
        Diagnostic::CALLED_AP_TITLE_NOT_RECOGNIZED.describe(),
        "called AP title not recognized"
    );
    assert_eq!(Diagnostic::Provider(2).describe(), "no common ACSE version");
}

#[test]
fn malformed_units_are_errors() {
    for message in [
        &[][..],
        &[0x60],
        &[0x60, 0x05, 0x00],
        // A request without an application context.
        &[0x60, 0x00],
        // A response without a result.
        &[
            0x61, 0x09, 0xa1, 0x07, 0x06, 0x05, 0x28, 0xca, 0x22, 0x02, 0x03,
        ],
        &[0x65, 0x00],
        &[0x64, 0x00, 0x00],
    ] {
        assert!(Apdu::decode(message).is_err(), "{message:02x?}");
    }
}

fn naming_strategy() -> impl Strategy<Value = Naming> {
    (
        proptest::option::of((0_u32..3, 0_u32..40, any::<u32>())),
        proptest::option::of(any::<i64>()),
    )
        .prop_map(|(arcs, ae_qualifier)| Naming {
            ap_title: arcs.map(|(a, b, c)| Oid::new(&[a, b, c]).unwrap()),
            ae_qualifier,
        })
}

fn information() -> impl Strategy<Value = Option<UserInformation>> {
    proptest::option::of(
        (any::<i64>(), proptest::collection::vec(any::<u8>(), 0..300))
            .prop_map(|(context, data)| UserInformation { context, data }),
    )
}

fn apdu() -> impl Strategy<Value = Apdu> {
    let diagnostic = prop_oneof![
        any::<i64>().prop_map(Diagnostic::User),
        any::<i64>().prop_map(Diagnostic::Provider),
    ];
    prop_oneof![
        (naming_strategy(), naming_strategy(), information()).prop_map(
            |(calling, called, user_information)| Apdu::Associate(Aarq {
                application_context: mms_application_context(),
                calling,
                called,
                user_information,
            })
        ),
        (any::<i64>(), diagnostic, naming_strategy(), information()).prop_map(
            |(result, diagnostic, responding, user_information)| Apdu::AssociateResult(Aare {
                application_context: mms_application_context(),
                result,
                diagnostic,
                responding,
                user_information,
            })
        ),
        any::<i64>().prop_map(|reason| Apdu::ReleaseRequest { reason }),
        any::<i64>().prop_map(|reason| Apdu::ReleaseResponse { reason }),
        any::<i64>().prop_map(|source| Apdu::Abort { source }),
    ]
}

proptest! {
    #[test]
    fn round_trip(apdu in apdu()) {
        prop_assert_eq!(Apdu::decode(&apdu.encode()).unwrap(), apdu);
    }

    #[test]
    fn random_bytes_never_panic(message in proptest::collection::vec(any::<u8>(), 0..200)) {
        let _ = Apdu::decode(&message);
    }
}
