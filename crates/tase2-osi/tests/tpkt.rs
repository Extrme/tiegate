use bytes::{Bytes, BytesMut};
use proptest::prelude::*;
use tase2_osi::tpkt::{MAX_FRAME_LEN, TpktCodec, TpktError};
use tokio_util::codec::{Decoder, Encoder};

fn encode(payload: &[u8]) -> BytesMut {
    let mut out = BytesMut::new();
    TpktCodec::default().encode(payload, &mut out).unwrap();
    out
}

/// Feeds `chunks` one after the other, as TCP reads would deliver them.
fn decode_all(chunks: &[&[u8]]) -> Result<Vec<Bytes>, TpktError> {
    let mut codec = TpktCodec::default();
    let mut buffer = BytesMut::new();
    let mut frames = Vec::new();
    for chunk in chunks {
        buffer.extend_from_slice(chunk);
        while let Some(frame) = codec.decode(&mut buffer)? {
            frames.push(frame);
        }
    }
    assert!(codec.decode_eof(&mut buffer)?.is_none());
    Ok(frames)
}

#[test]
fn a_frame_has_a_four_byte_header() {
    assert_eq!(&encode(&[0xaa, 0xbb])[..], [3, 0, 0, 6, 0xaa, 0xbb]);
}

#[test]
fn one_frame_split_over_several_reads() {
    let frames = decode_all(&[&[3], &[0, 0], &[7, 1], &[2], &[3]]).unwrap();
    assert_eq!(frames, [Bytes::from_static(&[1, 2, 3])]);
}

#[test]
fn several_frames_in_one_read() {
    let mut wire = encode(&[1]);
    wire.extend_from_slice(&encode(&[]));
    wire.extend_from_slice(&encode(&[2, 3]));
    let frames = decode_all(&[&wire]).unwrap();
    assert_eq!(
        frames,
        [
            Bytes::from_static(&[1]),
            Bytes::new(),
            Bytes::from_static(&[2, 3])
        ]
    );
}

#[test]
fn a_length_smaller_than_the_header_is_an_error() {
    assert!(matches!(
        decode_all(&[&[3, 0, 0, 3, 9]]),
        Err(TpktError::TooShort(3))
    ));
}

#[test]
fn a_wrong_version_is_an_error() {
    assert!(matches!(
        decode_all(&[&[0x16, 3, 1, 0]]),
        Err(TpktError::Version(0x16))
    ));
}

#[test]
fn a_connection_closed_inside_a_frame_is_an_error() {
    let mut buffer = BytesMut::from(&[3, 0, 0, 9, 1][..]);
    let mut codec = TpktCodec::default();
    assert!(codec.decode(&mut buffer).unwrap().is_none());
    assert!(matches!(
        codec.decode_eof(&mut buffer),
        Err(TpktError::Truncated)
    ));
}

#[test]
fn only_the_announced_length_is_reserved() {
    for announced in [100_usize, 1024, 40_000] {
        let [high, low] = (announced as u16).to_be_bytes();
        let mut buffer = BytesMut::from(&[3, 0, high, low][..]);
        assert!(TpktCodec::default().decode(&mut buffer).unwrap().is_none());
        assert!(buffer.capacity() >= announced);
        assert!(buffer.capacity() <= announced, "{}", buffer.capacity());
    }
}

#[test]
fn a_frame_above_the_limit_is_refused_without_reserving_memory() {
    let mut buffer = BytesMut::from(&[3, 0, 0xff, 0xff][..]);
    let result = TpktCodec::new(1024).decode(&mut buffer);
    assert!(matches!(result, Err(TpktError::TooLong { .. })));
    assert!(buffer.capacity() < 1024);
}

#[test]
fn a_payload_that_does_not_fit_is_not_sent() {
    let payload = vec![0; MAX_FRAME_LEN - 3];
    let mut out = BytesMut::new();
    let result = TpktCodec::default().encode(&payload[..], &mut out);
    assert!(matches!(result, Err(TpktError::TooLong { .. })));
    assert!(out.is_empty());
}

proptest! {
    #[test]
    fn round_trip_over_any_split(
        payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..200), 0..8),
        step in 1_usize..64,
    ) {
        let mut wire = BytesMut::new();
        for payload in &payloads {
            wire.extend_from_slice(&encode(payload));
        }
        let chunks: Vec<&[u8]> = wire.chunks(step).collect();
        let frames = decode_all(&chunks).unwrap();
        prop_assert_eq!(frames.len(), payloads.len());
        for (frame, payload) in frames.iter().zip(&payloads) {
            prop_assert_eq!(&frame[..], &payload[..]);
        }
    }

    #[test]
    fn random_bytes_never_panic(input in proptest::collection::vec(any::<u8>(), 0..300)) {
        let mut buffer = BytesMut::from(&input[..]);
        let mut codec = TpktCodec::default();
        while let Ok(Some(_)) = codec.decode(&mut buffer) {}
    }
}

#[test]
fn a_reused_buffer_is_not_grown_past_the_announced_frame() {
    // An 8 KiB buffer whose earlier frame is still held, as in a running
    // connection: rounding up or reclaiming would overshoot here.
    for announced in [9_000_usize, 8_193, 100] {
        let mut codec = TpktCodec::default();
        let mut buffer = BytesMut::with_capacity(8192);
        buffer.extend_from_slice(&encode(&vec![0; 8000]));
        let held = codec.decode(&mut buffer).unwrap().unwrap();
        let [high, low] = (announced as u16).to_be_bytes();
        buffer.extend_from_slice(&[3, 0, high, low]);
        let before = buffer.capacity();
        assert!(codec.decode(&mut buffer).unwrap().is_none());
        assert!(
            buffer.capacity() == announced || buffer.capacity() == before,
            "announced {announced}, capacity {}",
            buffer.capacity()
        );
        assert_eq!(held.len(), 8000);
    }
}
