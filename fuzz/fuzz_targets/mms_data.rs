//! MMS values. What is read and written again has to read the same, except that
//! a number not a number compares unequal to itself.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_ber::{Reader, Writer};
use tase2_mms::data::Data;

fuzz_target!(|data: &[u8]| {
    let Ok(values) = Data::decode_list(Reader::new(data)) else {
        return;
    };
    let mut writer = Writer::new();
    for value in &values {
        let _ = value.unknown_types();
        value.encode(&mut writer);
    }
    let written = writer.into_bytes();
    let again = Data::decode_list(Reader::new(&written)).expect("our own encoding");
    let mut rewritten = Writer::new();
    for value in &again {
        value.encode(&mut rewritten);
    }
    assert_eq!(rewritten.into_bytes(), written);
});
