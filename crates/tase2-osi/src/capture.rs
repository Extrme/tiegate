//! Records the bytes of a connection as a PCAP file that protocol analysers
//! can open. The IP and TCP headers are made up; only the payload is real.
//!
//! A capture holds everything the connection carried, so it is as sensitive as
//! the data itself.

mod ring;

use std::io::{self, Write};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub use ring::{Recording, Ring, Snapshot};

/// The largest gap that is put into the sequence numbers. They wrap, so an
/// analyser takes a jump of half their range or more for a step back.
const LARGEST_GAP: u64 = 1 << 20;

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
    initiator_port: u16,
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
            initiator_port: INITIATOR_PORT,
        })
    }

    /// What follows belongs to another TCP connection, the `number`th.
    pub fn connection(&mut self, number: u32) {
        let offset = number % u32::from(u16::MAX - INITIATOR_PORT);
        self.initiator_port = INITIATOR_PORT.saturating_add(offset as u16);
        self.sequence = [1, 1];
    }

    /// `bytes` were sent that are not in the file: an analyser says so instead
    /// of taking what follows for the continuation of what came before. It is
    /// not told how much when that is a lot.
    pub fn skip(&mut self, direction: Direction, bytes: u64) {
        let [first, second] = &mut self.sequence;
        let own = match direction {
            Direction::FromInitiator => first,
            Direction::FromResponder => second,
        };
        *own = own.wrapping_add(bytes.min(LARGEST_GAP) as u32);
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
        let initiator = (INITIATOR_ADDRESS, self.initiator_port);
        let responder = (RESPONDER_ADDRESS, RESPONDER_PORT);
        let [first, second] = &mut self.sequence;
        let (own, other, source, destination) = match direction {
            Direction::FromInitiator => (first, *second, initiator, responder),
            Direction::FromResponder => (second, *first, responder, initiator),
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

/// Where a [`Tap`] puts what goes through it.
pub trait Sink {
    fn take(&self, direction: Direction, data: &[u8], time: SystemTime);
}

/// A capture that cannot be written is dropped silently: it must never disturb
/// the connection.
impl<W: Write> Sink for Arc<Mutex<PcapWriter<W>>> {
    fn take(&self, direction: Direction, data: &[u8], time: SystemTime) {
        let mut capture = self.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = capture.record(direction, data, time);
    }
}

/// Nothing is recorded where there is none.
impl<C: Sink> Sink for Option<C> {
    fn take(&self, direction: Direction, data: &[u8], time: SystemTime) {
        if let Some(sink) = self {
            sink.take(direction, data, time);
        }
    }
}

/// A stream that records what goes through it.
#[derive(Debug)]
pub struct Tap<S, C> {
    stream: S,
    capture: C,
    /// The direction of what we write.
    outgoing: Direction,
}

impl<S, C: Sink> Tap<S, C> {
    /// `outgoing` says which end of the connection this stream is.
    pub fn new(stream: S, capture: C, outgoing: Direction) -> Self {
        Self {
            stream,
            capture,
            outgoing,
        }
    }

    fn record(&self, direction: Direction, data: &[u8]) {
        if !data.is_empty() {
            self.capture.take(direction, data, SystemTime::now());
        }
    }
}

impl<S: AsyncRead + Unpin, C: Sink + Unpin> AsyncRead for Tap<S, C> {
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

impl<S: AsyncWrite + Unpin, C: Sink + Unpin> AsyncWrite for Tap<S, C> {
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
