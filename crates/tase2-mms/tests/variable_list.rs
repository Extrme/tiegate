use proptest::prelude::*;
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::variable::ObjectName;
use tase2_mms::variable_list::{
    DeleteCount, ListAttributes, attributes_request, attributes_response, define_request,
    define_response, delete_request, delete_response, parse_attributes_request,
    parse_attributes_response, parse_define_request, parse_delete_request, parse_delete_response,
};

fn request(service: Service) -> Vec<u8> {
    Pdu::ConfirmedRequest {
        invoke_id: 1,
        modifiers: false,
        service,
    }
    .encode()
}

fn response(service: Service) -> Vec<u8> {
    Pdu::ConfirmedResponse {
        invoke_id: 1,
        service,
    }
    .encode()
}

fn name() -> ObjectName {
    ObjectName::domain("D", "L")
}

fn member() -> ObjectName {
    ObjectName::Vmd("v".into())
}

#[test]
fn definition_has_the_expected_bytes() {
    let service = define_request(&name(), &[member()]);
    assert_eq!(
        request(service.clone()),
        [
            0xa0, 0x16, 0x02, 0x01, 0x01, 0xab, 0x11, // define
            0xa1, 0x06, 0x1a, 0x01, b'D', 0x1a, 0x01, b'L', // the list
            0xa0, 0x07, 0x30, 0x05, 0xa0, 0x03, 0x80, 0x01, b'v', // its member
        ]
    );
    assert_eq!(
        parse_define_request(&service).unwrap(),
        (name(), vec![member()])
    );
    assert_eq!(
        response(define_response()),
        [0xa1, 0x05, 0x02, 0x01, 0x01, 0x8b, 0x00]
    );
}

#[test]
fn attributes_have_the_expected_bytes() {
    let service = attributes_request(&name());
    assert_eq!(
        request(service.clone()),
        [
            0xa0, 0x0d, 0x02, 0x01, 0x01, 0xac, 0x08, 0xa1, 0x06, 0x1a, 0x01, b'D', 0x1a, 0x01,
            b'L',
        ]
    );
    assert_eq!(parse_attributes_request(&service).unwrap(), name());

    let attributes = ListAttributes {
        deletable: true,
        members: vec![member()],
    };
    let service = attributes_response(&attributes);
    assert_eq!(
        response(service.clone()),
        [
            0xa1, 0x11, 0x02, 0x01, 0x01, 0xac, 0x0c, 0x80, 0x01, 0xff, // deletable
            0xa1, 0x07, 0x30, 0x05, 0xa0, 0x03, 0x80, 0x01, b'v',
        ]
    );
    assert_eq!(parse_attributes_response(&service).unwrap(), attributes);
}

#[test]
fn deletion_has_the_expected_bytes() {
    let service = delete_request(&[name()]);
    assert_eq!(
        request(service.clone()),
        [
            0xa0, 0x0f, 0x02, 0x01, 0x01, 0xad, 0x0a, // delete
            0xa1, 0x08, 0xa1, 0x06, 0x1a, 0x01, b'D', 0x1a, 0x01, b'L',
        ]
    );
    assert_eq!(parse_delete_request(&service).unwrap(), [name()]);

    let count = DeleteCount {
        matched: 1,
        deleted: 0,
    };
    let service = delete_response(count);
    assert_eq!(
        response(service.clone()),
        [
            0xa1, 0x0b, 0x02, 0x01, 0x01, 0xad, 0x06, 0x80, 0x01, 0x01, 0x81, 0x01, 0x00
        ]
    );
    assert_eq!(parse_delete_response(&service).unwrap(), count);

    // A request for a whole scope is not understood.
    let everything = Service {
        number: 13,
        constructed: true,
        content: vec![0x80, 0x01, 0x03],
    };
    assert!(parse_delete_request(&everything).is_err());
}

fn object_name() -> impl Strategy<Value = ObjectName> {
    let text = "[A-Za-z0-9_$]{0,32}";
    prop_oneof![
        text.prop_map(ObjectName::Vmd),
        (text, text).prop_map(|(domain, item)| ObjectName::Domain { domain, item }),
        text.prop_map(ObjectName::Association),
    ]
}

proptest! {
    #[test]
    fn messages_survive_a_round_trip(
        name in object_name(),
        members in proptest::collection::vec(object_name(), 0..20),
        deletable in any::<bool>(),
        matched in any::<u32>(),
        deleted in any::<u32>(),
    ) {
        prop_assert_eq!(
            parse_define_request(&define_request(&name, &members)).unwrap(),
            (name.clone(), members.clone())
        );
        prop_assert_eq!(&parse_attributes_request(&attributes_request(&name)).unwrap(), &name);
        prop_assert_eq!(&parse_delete_request(&delete_request(&members)).unwrap(), &members);
        let attributes = ListAttributes { deletable, members };
        prop_assert_eq!(
            parse_attributes_response(&attributes_response(&attributes)).unwrap(),
            attributes
        );
        let count = DeleteCount { matched, deleted };
        prop_assert_eq!(parse_delete_response(&delete_response(count)).unwrap(), count);
    }
}
