//! Random bytes for what nobody may guess.

use std::fmt::Write;

use tokio_rustls::rustls::crypto::aws_lc_rs;

/// `N` random bytes.
///
/// # Panics
///
/// If the system gives none: then nothing that depends on them may go on.
#[allow(clippy::expect_used)]
pub fn bytes<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    let source = aws_lc_rs::default_provider().secure_random;
    source.fill(&mut bytes).expect("no random bytes");
    bytes
}

/// A token of 256 bits, in hexadecimal.
pub fn token() -> String {
    let mut text = String::with_capacity(64);
    for byte in bytes::<32>() {
        // Writing into a string cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    text
}
