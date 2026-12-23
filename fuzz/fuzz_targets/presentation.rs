//! Every Presentation decoder.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_osi::presentation::{Accept, Connect, Reject, decode_abort, decode_data};

fuzz_target!(|data: &[u8]| {
    let _ = Connect::decode(data);
    let _ = Accept::decode(data);
    let _ = Reject::decode(data);
    let _ = decode_data(data);
    let _ = decode_abort(data);
});
