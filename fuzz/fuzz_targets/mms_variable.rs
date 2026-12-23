//! The requests and answers of read, write and the type query. What parses and
//! is built again has to parse the same.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_mms::pdu::{Pdu, Service};
use tase2_mms::variable::{
    parse_read_request, parse_read_response, parse_type_request, parse_type_response,
    parse_write_request, parse_write_response, read_request, read_response, type_request,
    type_response, write_request, write_response,
};

fuzz_target!(|data: &[u8]| {
    // The first byte says whether the service carries its parameters inside.
    let Some((&first, content)) = data.split_first() else {
        return;
    };
    let service = Service {
        number: 4,
        constructed: first & 1 == 0,
        content: content.to_vec(),
    };
    // Also as it arrives, inside a PDU.
    if let Ok(Pdu::ConfirmedResponse { service, .. }) = Pdu::decode(content) {
        let _ = parse_read_response(&service);
        let _ = parse_type_response(&service);
    }

    // Values are compared as bytes: a number that is not a number never equals
    // itself.
    if let Ok(results) = parse_read_response(&service) {
        let built = read_response(&results);
        let again = parse_read_response(&built).expect("our own answer");
        assert_eq!(read_response(&again), built);
    }
    if let Ok((variables, values)) = parse_write_request(&service) {
        let built = write_request(&variables, &values);
        let (variables, values) = parse_write_request(&built).expect("our own request");
        assert_eq!(write_request(&variables, &values), built);
    }
    if let Ok(variables) = parse_read_request(&service) {
        let again = parse_read_request(&read_request(&variables));
        assert_eq!(again.ok(), Some(variables));
    }
    if let Ok(results) = parse_write_response(&service) {
        let again = parse_write_response(&write_response(&results));
        assert_eq!(again.ok(), Some(results));
    }
    if let Ok(name) = parse_type_request(&service) {
        assert_eq!(parse_type_request(&type_request(&name)).ok(), Some(name));
    }
    if let Ok(attributes) = parse_type_response(&service) {
        // Types we have no use for are written empty.
        let built = type_response(&attributes);
        if let Ok(again) = parse_type_response(&built) {
            assert_eq!(type_response(&again), built);
        }
    }
});
