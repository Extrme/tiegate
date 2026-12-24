//! Feeds arbitrary bytes to the decoder of NTP answers.
#![no_main]

use std::time::{Duration, UNIX_EPOCH};

use gw_core::clock::ntp;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let sent = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let _ = ntp::offset(data, sent, sent);
    // With our question in its place the rest is looked at too.
    if data.len() >= ntp::PACKET {
        let mut reply = data.to_vec();
        reply[24..32].copy_from_slice(&ntp::request(sent)[40..48]);
        let _ = ntp::offset(&reply, sent, sent);
    }
});
