//! GetNameList requests and answers. What parses and is built again has to
//! parse the same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_mms::name_list::{
    name_list_request, name_list_response, parse_name_list_request, parse_name_list_response,
};
use tase2_mms::pdu::Service;

fuzz_target!(|data: &[u8]| {
    let service = Service {
        number: 1,
        constructed: true,
        content: data.to_vec(),
    };
    if let Ok(request) = parse_name_list_request(&service) {
        let again = parse_name_list_request(&name_list_request(&request));
        assert_eq!(again.ok(), Some(request));
    }
    if let Ok(part) = parse_name_list_response(&service) {
        let again = parse_name_list_response(&name_list_response(&part));
        assert_eq!(again.ok(), Some(part));
    }
});
