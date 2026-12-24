//! The values of TASE.2 points. What is read, written and read again has to be
//! the same point.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_ber::{Reader, Writer};
use tase2_client::point::{Layout, Number, PointKind, TimeForm, decode, encode};
use tase2_mms::data::Data;

fuzz_target!(|data: &[u8]| {
    let Ok(values) = Data::decode_list(Reader::new(data)) else {
        return;
    };
    for value in &values {
        for kind in [PointKind::Real, PointKind::Discrete, PointKind::State] {
            for discrete_time_first in [false, true] {
                let layout = Layout {
                    discrete_time_first,
                };
                let Ok(point) = decode(kind, value, layout) else {
                    continue;
                };
                // With milliseconds, which keeps every time.
                let mut writer = Writer::new();
                encode(&point, TimeForm::Milliseconds, layout).encode(&mut writer);
                let written = writer.into_bytes();
                let again = Data::decode_list(Reader::new(&written)).expect("our own encoding");
                let again = decode(kind, &again[0], layout).expect("our own point");
                match (point.value, again.value) {
                    (Number::Real(a), Number::Real(b)) => assert_eq!(a.to_bits(), b.to_bits()),
                    (a, b) => assert_eq!(a, b),
                }
                assert_eq!(again.flags, point.flags);
                assert_eq!(again.time, point.time);
                assert_eq!(again.counter, point.counter);
            }
        }
    }
});
