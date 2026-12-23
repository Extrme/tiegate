//! Information reports. What parses and is built again has to be built the
//! same once more; values are compared as bytes, as they may hold numbers
//! that equal nothing, not even themselves.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_mms::pdu::Service;
use tase2_mms::report::{parse_report, report_service};

fuzz_target!(|data: &[u8]| {
    let service = Service {
        number: 0,
        constructed: true,
        content: data.to_vec(),
    };
    if let Ok(report) = parse_report(&service) {
        let built = report_service(&report);
        let again = parse_report(&built).expect("what we build parses");
        assert_eq!(report_service(&again), built);
    }
});
