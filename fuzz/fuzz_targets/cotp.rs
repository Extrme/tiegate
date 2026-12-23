//! A peer that sends arbitrary bytes, from the connection setup on. Covers the
//! TPDU decoder and the reassembly of messages.
#![no_main]

use libfuzzer_sys::fuzz_target;
use tase2_osi::cotp::{CotpConfig, CotpConnection, Tpdu};

fuzz_target!(|data: &[u8]| {
    let _ = Tpdu::decode(data);

    let Some((&role, data)) = data.split_first() else {
        return;
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let config = CotpConfig {
            max_tsdu: 4096,
            ..CotpConfig::default()
        };
        // The peer's bytes come from the input; what we send is dropped.
        let stream = tokio::io::join(data, tokio::io::sink());
        let connection = if role & 1 == 0 {
            CotpConnection::accept(stream, &config).await
        } else {
            CotpConnection::connect(stream, &config).await
        };
        if let Ok(mut connection) = connection {
            while let Ok(Some(message)) = connection.recv().await {
                assert!(message.len() <= 4096);
            }
        }
    });
});
