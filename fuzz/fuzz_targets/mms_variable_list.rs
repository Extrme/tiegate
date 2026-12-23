//! Requests and answers about named variable lists. What parses and is built
//! again has to parse the same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_mms::pdu::Service;
use tase2_mms::variable_list::{
    attributes_request, attributes_response, define_request, delete_request, delete_response,
    parse_attributes_request, parse_attributes_response, parse_define_request,
    parse_delete_request, parse_delete_response,
};

fuzz_target!(|data: &[u8]| {
    let service = Service {
        number: 11,
        constructed: true,
        content: data.to_vec(),
    };
    if let Ok((name, members)) = parse_define_request(&service) {
        let again = parse_define_request(&define_request(&name, &members));
        assert_eq!(again.ok(), Some((name, members)));
    }
    if let Ok(name) = parse_attributes_request(&service) {
        let again = parse_attributes_request(&attributes_request(&name));
        assert_eq!(again.ok(), Some(name));
    }
    if let Ok(attributes) = parse_attributes_response(&service) {
        let again = parse_attributes_response(&attributes_response(&attributes));
        assert_eq!(again.ok(), Some(attributes));
    }
    if let Ok(names) = parse_delete_request(&service) {
        let again = parse_delete_request(&delete_request(&names));
        assert_eq!(again.ok(), Some(names));
    }
    if let Ok(count) = parse_delete_response(&service) {
        let again = parse_delete_response(&delete_response(count));
        assert_eq!(again.ok(), Some(count));
    }
});
