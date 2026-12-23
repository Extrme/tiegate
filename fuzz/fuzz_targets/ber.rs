//! Reads every value the BER reader accepts, in every form it can take.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_ber::Reader;

fn walk(mut reader: Reader<'_>) {
    while let Ok(value) = reader.read() {
        let _ = (
            value.as_bool(),
            value.as_null(),
            value.as_i64(),
            value.as_u64(),
            value.as_bit_string(),
            value.as_oid(),
            value.as_str(),
        );
        if let Ok(children) = value.children() {
            walk(children);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    walk(Reader::new(data));
});
