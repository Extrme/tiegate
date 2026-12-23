//! The Session decoder.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_osi::session::Spdu;

fuzz_target!(|data: &[u8]| {
    let _ = Spdu::decode(data);
});
