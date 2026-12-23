//! Reads every value the BER reader accepts and calls every accessor on it.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_ber::{Reader, Tag};

fn walk(mut reader: Reader<'_>) {
    while !reader.is_empty() {
        let _ = (reader.peek_tag(), reader.remaining());
        let Ok(value) = reader.read() else {
            return;
        };
        let _ = (
            value.value(),
            value.raw(),
            value.as_bool(),
            value.as_null(),
            value.as_i64(),
            value.as_u64(),
            value.as_i32(),
            value.as_u32(),
            value.as_bit_string(),
            value.as_oid(),
            value.as_str(),
            value.as_bytes(),
        );
        if let Ok(children) = value.children() {
            walk(children);
        }
    }
    let _ = reader.finish();
}

fuzz_target!(|data: &[u8]| {
    walk(Reader::new(data));
    let _ = Reader::new(data).expect(Tag::SEQUENCE);
    let _ = Reader::new(data).optional(Tag::INTEGER);
});
