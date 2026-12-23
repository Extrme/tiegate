//! The ACSE decoder.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_osi::acse::Apdu;

fuzz_target!(|data: &[u8]| {
    let _ = Apdu::decode(data);
});
