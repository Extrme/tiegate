//! A peer that sends arbitrary bytes. Covers the TPDU decoder, the connection
//! setup and the reassembly of messages.
//!
//! The first byte picks the role and how the rest is used. As raw bytes it
//! exercises the setup. As a list of TPDUs behind a valid setup it reaches an
//! open connection, which the fuzzer would rarely do on its own.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_osi::cotp::{CotpConfig, CotpConnection, Tpdu};

/// A connection request without selectors, for the called side.
const REQUEST: &[u8] = &[3, 0, 0, 11, 6, 0xe0, 0, 0, 0, 1, 0];
/// A connection confirm, for the caller.
const CONFIRM: &[u8] = &[3, 0, 0, 11, 6, 0xd0, 0, 1, 0, 1, 0];
/// Small, so that inputs can exceed it.
const MAX_TSDU: usize = 64;

/// Wraps every `length, bytes…` entry of `data` into its own TPKT frame.
fn frames(mut data: &[u8], stream: &mut Vec<u8>) {
    while let Some((&length, rest)) = data.split_first() {
        let (tpdu, after) = rest.split_at(usize::from(length).min(rest.len()));
        data = after;
        stream.extend_from_slice(&[3, 0]);
        stream.extend_from_slice(&(tpdu.len() as u16 + 4).to_be_bytes());
        stream.extend_from_slice(tpdu);
    }
}

fuzz_target!(|data: &[u8]| {
    let _ = Tpdu::decode(data);

    let Some((&mode, data)) = data.split_first() else {
        return;
    };
    let called = mode & 1 == 0;
    let stream = if mode & 2 == 0 {
        data.to_vec()
    } else {
        let mut stream = if called { REQUEST } else { CONFIRM }.to_vec();
        frames(data, &mut stream);
        stream
    };

    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let config = CotpConfig {
            max_tsdu: MAX_TSDU,
            ..CotpConfig::default()
        };
        // The peer's bytes come from the input; what we send is dropped.
        let stream = tokio::io::join(&stream[..], tokio::io::sink());
        let connection = if called {
            CotpConnection::accept(stream, &config).await
        } else {
            CotpConnection::connect(stream, &config).await
        };
        if let Ok(mut connection) = connection {
            while let Ok(Some(message)) = connection.recv().await {
                assert!(message.len() <= MAX_TSDU);
            }
        }
    });
});
