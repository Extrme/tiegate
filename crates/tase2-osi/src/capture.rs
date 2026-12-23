//! Records the bytes of a connection as a PCAP file that protocol analysers
//! can open. The IP and TCP headers are made up; only the payload is real.
//!
//! A capture holds everything the connection carried, so it is as sensitive as
//! the data itself.

use std::io::{self, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

/// Link type "raw IP": a packet starts with its IP header.
const LINKTYPE_RAW: u32 = 101;
const IP_HEADER: usize = 20;
const TCP_HEADER: usize = 20;
/// Largest payload of one packet.
const MAX_SEGMENT: usize = 0xffff - IP_HEADER - TCP_HEADER;
/// The port of ISO transport over TCP, so that analysers know what follows.
const RESPONDER_PORT: u16 = 102;
const INITIATOR_PORT: u16 = 49152;
const INITIATOR_ADDRESS: [u8; 4] = [192, 0, 2, 1];
const RESPONDER_ADDRESS: [u8; 4] = [192, 0, 2, 2];
/// TCP flags "push" and "acknowledge".
const FLAGS: u8 = 0x18;

/// Who sent the bytes, seen from who opened the TCP connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    FromInitiator,
    FromResponder,
}

#[derive(Debug)]
pub struct PcapWriter<W> {
    out: W,
    /// Next TCP sequence number of initiator and responder.
    sequence: [u32; 2],
}

impl<W: Write> PcapWriter<W> {
    pub fn new(mut out: W) -> io::Result<Self> {
        out.write_all(&0xa1b2_c3d4_u32.to_le_bytes())?;
        out.write_all(&2_u16.to_le_bytes())?;
        out.write_all(&4_u16.to_le_bytes())?;
        out.write_all(&[0; 8])?;
        out.write_all(&0xffff_u32.to_le_bytes())?;
        out.write_all(&LINKTYPE_RAW.to_le_bytes())?;
        Ok(Self {
            out,
            sequence: [1, 1],
        })
    }

    /// What has been written so far.
    pub fn get_ref(&self) -> &W {
        &self.out
    }

    pub fn record(
        &mut self,
        direction: Direction,
        data: &[u8],
        time: SystemTime,
    ) -> io::Result<()> {
        for segment in data.chunks(MAX_SEGMENT) {
            self.packet(direction, segment, time)?;
        }
        self.out.flush()
    }

    fn packet(&mut self, direction: Direction, payload: &[u8], time: SystemTime) -> io::Result<()> {
        let [first, second] = &mut self.sequence;
        let (own, other, source, destination) = match direction {
            Direction::FromInitiator => (
                first,
                *second,
                (INITIATOR_ADDRESS, INITIATOR_PORT),
                (RESPONDER_ADDRESS, RESPONDER_PORT),
            ),
            Direction::FromResponder => (
                second,
                *first,
                (RESPONDER_ADDRESS, RESPONDER_PORT),
                (INITIATOR_ADDRESS, INITIATOR_PORT),
            ),
        };
        let total = IP_HEADER
            .saturating_add(TCP_HEADER)
            .saturating_add(payload.len());
        // `record` keeps the payload below the limit, so this fits.
        let total = u16::try_from(total).unwrap_or(u16::MAX);

        let mut packet = Vec::with_capacity(usize::from(total));
        packet.extend_from_slice(&[0x45, 0]);
        packet.extend_from_slice(&total.to_be_bytes());
        // Identification, "do not fragment", time to live, protocol TCP.
        packet.extend_from_slice(&[0, 0, 0x40, 0, 64, 6, 0, 0]);
        packet.extend_from_slice(&source.0);
        packet.extend_from_slice(&destination.0);
        let checksum = ip_checksum(&packet).to_be_bytes();
        if let Some(field) = packet.get_mut(10..12) {
            field.copy_from_slice(&checksum);
        }
        packet.extend_from_slice(&source.1.to_be_bytes());
        packet.extend_from_slice(&destination.1.to_be_bytes());
        packet.extend_from_slice(&own.to_be_bytes());
        packet.extend_from_slice(&other.to_be_bytes());
        // Header length, flags, window. The checksum stays empty.
        packet.extend_from_slice(&[0x50, FLAGS, 0xff, 0xff, 0, 0, 0, 0]);
        packet.extend_from_slice(payload);
        *own = own.wrapping_add(payload.len() as u32);

        let since_epoch = time.duration_since(UNIX_EPOCH).unwrap_or_default();
        let length = u32::from(total).to_le_bytes();
        self.out
            .write_all(&(since_epoch.as_secs() as u32).to_le_bytes())?;
        self.out
            .write_all(&since_epoch.subsec_micros().to_le_bytes())?;
        self.out.write_all(&length)?;
        self.out.write_all(&length)?;
        self.out.write_all(&packet)
    }
}

fn ip_checksum(header: &[u8]) -> u16 {
    let mut sum = header.chunks(2).fold(0_u32, |sum, pair| {
        let high = pair.first().copied().unwrap_or(0);
        let low = pair.get(1).copied().unwrap_or(0);
        sum.wrapping_add(u32::from(u16::from_be_bytes([high, low])))
    });
    while sum > 0xffff {
        sum = (sum & 0xffff).wrapping_add(sum >> 16);
    }
    !(sum as u16)
}

/// A stream that records what goes through it.
///
/// A capture that cannot be written is dropped silently: it must never disturb
/// the connection.
#[derive(Debug)]
pub struct Tap<S, W> {
    stream: S,
    capture: Arc<Mutex<PcapWriter<W>>>,
    /// The direction of what we write.
    outgoing: Direction,
}

impl<S, W: Write> Tap<S, W> {
    /// `outgoing` says which end of the connection this stream is.
    pub fn new(stream: S, capture: Arc<Mutex<PcapWriter<W>>>, outgoing: Direction) -> Self {
        Self {
            stream,
            capture,
            outgoing,
        }
    }

    fn record(&self, direction: Direction, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        if let Ok(mut capture) = self.capture.lock() {
            let _ = capture.record(direction, data, SystemTime::now());
        }
    }
}

impl<S: AsyncRead + Unpin, W: Write> AsyncRead for Tap<S, W> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.stream).poll_read(context, buffer);
        if matches!(result, Poll::Ready(Ok(()))) {
            let incoming = match self.outgoing {
                Direction::FromInitiator => Direction::FromResponder,
                Direction::FromResponder => Direction::FromInitiator,
            };
            self.record(incoming, buffer.filled().get(before..).unwrap_or_default());
        }
        result
    }
}

impl<S: AsyncWrite + Unpin, W: Write> AsyncWrite for Tap<S, W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(context, data);
        if let Poll::Ready(Ok(written)) = result {
            self.record(self.outgoing, data.get(..written).unwrap_or_default());
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}
