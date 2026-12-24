//! Asks an NTP server, as the simplest client of RFC 5905, how far our clock is
//! off. One question, one answer; the clock is not touched.

use std::io;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

use crate::point::Timestamp;

/// The length of a packet without extensions.
pub const PACKET: usize = 48;
/// Seconds from 1900, where NTP counts from, to 1970.
const EPOCH_1900: u64 = 2_208_988_800;
/// Version 4, mode "client".
const REQUEST: u8 = 0x23;
const MODE_SERVER: u8 = 4;
const LEAP_UNKNOWN: u8 = 3;

#[derive(Debug, thiserror::Error)]
pub enum NtpError {
    #[error("an answer of {0} bytes is no NTP answer")]
    Short(usize),
    #[error("the answer is not that of an NTP server")]
    NotAServer,
    #[error("the server is not synchronised itself")]
    NotSynchronised,
    #[error("the server refuses to answer")]
    Refused,
    #[error("the answer is not to our question")]
    NotOurs,
    #[error("no answer within {} s", .0.as_secs())]
    Silent(Duration),
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A time as NTP writes it: seconds since 1900 and their fraction, 32 bits
/// each. The seconds wrap in 2036; differences stay right.
fn stamp(time: Timestamp) -> u64 {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs().wrapping_add(EPOCH_1900);
    let fraction = (u64::from(since.subsec_nanos()) << 32) / 1_000_000_000;
    (seconds << 32) | fraction
}

/// A question asked at `sent`.
pub fn request(sent: Timestamp) -> [u8; PACKET] {
    let mut packet = [0; PACKET];
    packet[0] = REQUEST;
    packet[40..48].copy_from_slice(&stamp(sent).to_be_bytes());
    packet
}

fn field(packet: &[u8; PACKET], at: usize) -> u64 {
    let bytes = packet.iter().skip(at).take(8);
    bytes.fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

/// One answer of the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sample {
    /// How far our clock is ahead of the server's, in microseconds.
    pub offset_us: i64,
    /// How long question and answer were under way together. The offset is
    /// wrong by half of it at most, if one way was slower than the other.
    pub delay_us: u64,
}

/// Microseconds of a span in the units of NTP, 2^-32 s.
fn micros(span: i128) -> i128 {
    (span * 1_000_000) >> 32
}

/// What the answer says to the question asked at `sent`, which arrived at
/// `received`.
pub fn offset(reply: &[u8], sent: Timestamp, received: Timestamp) -> Result<Sample, NtpError> {
    let packet: &[u8; PACKET] = reply.first_chunk().ok_or(NtpError::Short(reply.len()))?;
    let [first, stratum, ..] = *packet;
    if first & 0x07 != MODE_SERVER {
        return Err(NtpError::NotAServer);
    }
    let (asked, arrived) = (stamp(sent), stamp(received));
    // What we sent as our time comes back: an answer to another question, or
    // one made up without seeing ours, does not have it.
    if field(packet, 24) != asked {
        return Err(NtpError::NotOurs);
    }
    // Stratum 0 is the "kiss of death": go away.
    if stratum == 0 {
        return Err(NtpError::Refused);
    }
    let (taken, answered) = (field(packet, 32), field(packet, 40));
    if first >> 6 == LEAP_UNKNOWN || stratum > 15 || answered == 0 {
        return Err(NtpError::NotSynchronised);
    }
    // Both ways there is the offset and the way; the way cancels out.
    let there = i128::from(taken.wrapping_sub(asked) as i64);
    let back = i128::from(answered.wrapping_sub(arrived) as i64);
    let server_ahead = (there + back) / 2;
    // The whole way less the time the server took over it.
    let whole = i128::from(arrived.wrapping_sub(asked) as i64);
    let held = i128::from(answered.wrapping_sub(taken) as i64);
    Ok(Sample {
        offset_us: i64::try_from(micros(-server_ahead)).unwrap_or(i64::MAX),
        delay_us: u64::try_from(micros(whole - held)).unwrap_or(0),
    })
}

/// Asks `server`, a host and port, and waits `wait` at most.
pub async fn ask(server: &str, wait: Duration) -> Result<Sample, NtpError> {
    let exchange = async {
        let address = lookup_host(server).await?.next();
        let address = address.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "the server's name has no address")
        })?;
        let ours = match address.is_ipv4() {
            true => "0.0.0.0:0",
            false => "[::]:0",
        };
        let socket = UdpSocket::bind(ours).await?;
        // From then on only the server is heard.
        socket.connect(address).await?;
        let sent = SystemTime::now();
        socket.send(&request(sent)).await?;
        // Extensions are cut off.
        let mut reply = [0; PACKET + 20];
        loop {
            let length = socket.recv(&mut reply).await?;
            let heard = reply.get(..length).unwrap_or_default();
            match offset(heard, sent, SystemTime::now()) {
                // Not the answer to our question: that may still come.
                Err(NtpError::Short(_) | NtpError::NotAServer | NtpError::NotOurs) => {}
                said => break said,
            }
        }
    };
    timeout(wait, exchange)
        .await
        .map_err(|_| NtpError::Silent(wait))?
}

#[cfg(test)]
pub(super) mod tests {
    use proptest::prelude::*;

    use super::*;

    /// An answer to `question` of a server that got and sent it at `at`.
    pub(crate) fn answer(question: &[u8], taken: Timestamp, sent: Timestamp) -> [u8; PACKET] {
        let mut reply = [0; PACKET];
        reply[0] = 0x24;
        reply[1] = 2;
        reply[24..32].copy_from_slice(&question[40..48]);
        reply[32..40].copy_from_slice(&stamp(taken).to_be_bytes());
        reply[40..48].copy_from_slice(&stamp(sent).to_be_bytes());
        reply
    }

    fn at(millis: u64) -> Timestamp {
        UNIX_EPOCH + Duration::from_millis(1_700_000_000_000 + millis)
    }

    #[test]
    fn a_question_and_an_answer_byte_for_byte() {
        let sent = UNIX_EPOCH + Duration::from_millis(1_500);
        let mut expected = [0; PACKET];
        expected[0] = 0x23;
        // 2 208 988 801 seconds since 1900, and a half.
        expected[40..48].copy_from_slice(&[0x83, 0xaa, 0x7e, 0x81, 0x80, 0, 0, 0]);
        assert_eq!(request(sent), expected);

        let mut reply = [0; PACKET];
        reply[..2].copy_from_slice(&[0x24, 1]);
        reply[24..32].copy_from_slice(&expected[40..48]);
        // The server is two seconds ahead and there is no way to it.
        reply[32..40].copy_from_slice(&[0x83, 0xaa, 0x7e, 0x83, 0x80, 0, 0, 0]);
        reply[40..48].copy_from_slice(&[0x83, 0xaa, 0x7e, 0x83, 0x80, 0, 0, 0]);
        let found = offset(&reply, sent, sent).unwrap();
        assert_eq!((found.offset_us, found.delay_us), (-2_000_000, 0));
        // The same answer half a second after the question.
        let late = sent + Duration::from_millis(500);
        let found = offset(&reply, sent, late).unwrap();
        assert_eq!((found.offset_us, found.delay_us), (-1_750_000, 500_000));
    }

    #[test]
    fn answers_that_cannot_be_used_are_refused() {
        let question = request(at(0));
        let good = answer(&question, at(5), at(5));
        let with = |at_byte: usize, value: u8| {
            let mut reply = good;
            reply[at_byte] = value;
            offset(&reply, at(0), at(10)).unwrap_err().to_string()
        };
        assert!(offset(&good, at(0), at(10)).is_ok());
        assert!(with(0, 0x23).contains("not that of"));
        assert!(with(0, 0xe4).contains("not synchronised"));
        assert!(with(1, 0).contains("refuses"));
        assert!(with(1, 16).contains("not synchronised"));
        assert!(with(31, good[31] ^ 1).contains("not to our question"));
        let mut silent = good;
        silent[40..48].fill(0);
        assert!(offset(&silent, at(0), at(10)).is_err());
        let short = offset(&good[..47], at(0), at(10));
        assert!(matches!(short, Err(NtpError::Short(47))));
    }

    #[test]
    fn the_seconds_may_wrap_between_us_and_the_server() {
        // 7 February 2036, where the count of NTP starts over.
        let wrap = UNIX_EPOCH + Duration::from_secs((1_u64 << 32) - EPOCH_1900);
        let ours = wrap - Duration::from_secs(1);
        let theirs = wrap + Duration::from_secs(1);
        let question = request(ours);
        let reply = answer(&question, theirs, theirs);
        assert_eq!(offset(&reply, ours, ours).unwrap().offset_us, -2_000_000);
    }

    proptest! {
        #[test]
        fn any_bytes_are_an_offset_or_an_error(reply in proptest::collection::vec(any::<u8>(), 0..80)) {
            let _ = offset(&reply, at(0), at(1));
        }

        /// Whatever the offset and the way, which is the same both ways.
        #[test]
        fn the_offset_comes_out(ahead in -10_000_000_i64..10_000_000, way in 0_u64..1_000) {
            let server = |millis: u64| at(millis.checked_add_signed(ahead).unwrap());
            let start = 20_000_000;
            let question = request(at(start));
            let reply = answer(&question, server(start + way), server(start + way));
            let found = offset(&reply, at(start), at(start + 2 * way)).unwrap();
            let apart = found.offset_us + ahead * 1_000;
            prop_assert!(apart.abs() <= 2, "{found:?} for {ahead}");
            prop_assert!(found.delay_us.abs_diff(2_000 * way) <= 2, "{found:?} for {way}");
        }
    }

    #[tokio::test]
    async fn a_server_is_asked_and_a_silent_one_is_given_up_on() {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let address = server.local_addr().unwrap().to_string();
        let answering = async {
            let mut question = [0; 128];
            let (length, from) = server.recv_from(&mut question).await.unwrap();
            assert_eq!(length, PACKET);
            let ahead = SystemTime::now() + Duration::from_secs(30);
            let reply = answer(&question, ahead, ahead);
            // Noise ahead of the answer does not end the question.
            server.send_to(&[0; PACKET], from).await.unwrap();
            server.send_to(&reply, from).await.unwrap();
        };
        let (found, ()) = tokio::join!(ask(&address, Duration::from_secs(10)), answering);
        let found = found.unwrap().offset_us;
        assert!((-31_000_000..-29_000_000).contains(&found), "{found}");

        let silent = ask(&address, Duration::from_millis(100)).await;
        assert!(matches!(silent, Err(NtpError::Silent(_))), "{silent:?}");
    }
}
