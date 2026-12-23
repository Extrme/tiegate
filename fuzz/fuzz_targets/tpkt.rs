//! Feeds arbitrary bytes to the TPKT codec, in arbitrary pieces.
#![no_main]

use bytes::BytesMut;
use libfuzzer_sys::fuzz_target;
use tase2_osi::tpkt::TpktCodec;
use tokio_util::codec::Decoder;

fuzz_target!(|data: &[u8]| {
    let Some((&step, data)) = data.split_first() else {
        return;
    };
    let mut codec = TpktCodec::default();
    let mut buffer = BytesMut::new();
    for chunk in data.chunks(usize::from(step).max(1)) {
        buffer.extend_from_slice(chunk);
        loop {
            match codec.decode(&mut buffer) {
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => return,
            }
        }
    }
    let _ = codec.decode_eof(&mut buffer);
});
