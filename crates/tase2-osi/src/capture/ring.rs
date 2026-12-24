//! The latest messages of a partner, kept in memory until somebody wants them
//! as a file.
//!
//! What is kept is whole TPKT packets, so that a capture that starts in the
//! middle of a connection still starts at the start of a packet. The first
//! packets of each connection are kept as long as any later one of it is:
//! an analyser needs them to know what the others carry.

use std::collections::VecDeque;
use std::io::{self, Write};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::SystemTime;

use bytes::{Bytes, BytesMut};

use super::{Direction, PcapWriter, Sink};

/// The first packets of a connection, which set up the association: how many,
/// and how large they may be together.
const SETUP_PACKETS: usize = 8;
const SETUP_BYTES: usize = 16 * 1024;
/// Connections that are remembered at most, however little they carried.
const CONNECTIONS: usize = 32;

#[derive(Debug, Clone)]
struct Packet {
    direction: Direction,
    time: SystemTime,
    data: Bytes,
}

/// What one direction of the newest connection has of a packet that is not
/// whole yet.
#[derive(Debug, Default)]
struct Partial {
    data: BytesMut,
    since: Option<SystemTime>,
    /// It does not speak TPKT: taken as it comes from here on.
    unframed: bool,
}

#[derive(Debug, Default)]
struct Connection {
    number: u32,
    setup: Vec<Packet>,
    later: VecDeque<Packet>,
    /// How many bytes of each direction were let go after `setup`.
    gone: [u64; 2],
    partial: [Partial; 2],
}

impl Connection {
    fn is_empty(&self) -> bool {
        self.setup.is_empty()
            && self.later.is_empty()
            && self.partial.iter().all(|partial| partial.data.is_empty())
    }

    fn bytes(&self) -> usize {
        let packets = self.setup.iter().chain(&self.later);
        let partial = self.partial.iter().map(|partial| partial.data.len());
        packets.map(|packet| packet.data.len()).chain(partial).sum()
    }

    /// Takes a whole packet and says how large it is.
    fn keep(&mut self, packet: Packet) -> usize {
        let length = packet.data.len();
        let setup: usize = self.setup.iter().map(|packet| packet.data.len()).sum();
        if self.later.is_empty()
            && self.gone == [0, 0]
            && self.setup.len() < SETUP_PACKETS
            && setup + length <= SETUP_BYTES
        {
            self.setup.push(packet);
        } else {
            self.later.push_back(packet);
        }
        length
    }
}

fn side(direction: Direction) -> usize {
    match direction {
        Direction::FromInitiator => 0,
        Direction::FromResponder => 1,
    }
}

#[derive(Debug, Default)]
struct Held {
    limit: usize,
    /// Bytes in all connections.
    bytes: usize,
    opened: u32,
    /// Oldest first.
    connections: VecDeque<Connection>,
    /// How often something was taken since the start.
    taken: u64,
}

impl Held {
    fn take(&mut self, number: u32, direction: Direction, data: &[u8], time: SystemTime) {
        // Only the newest connection is still written to.
        let Some(connection) = self.connections.back_mut() else {
            return;
        };
        if connection.number != number {
            return;
        }
        let Some(partial) = connection.partial.get_mut(side(direction)) else {
            return;
        };
        partial.since.get_or_insert(time);
        partial.data.extend_from_slice(data);
        self.bytes += data.len();
        // Counted before a packet is whole: one that never is, is what a fault
        // may be about.
        self.taken += 1;
        let mut packets = Vec::new();
        loop {
            let length = match partial.data.first_chunk::<4>() {
                _ if partial.unframed => partial.data.len(),
                Some(&[3, _, high, low]) if u16::from_be_bytes([high, low]) >= 4 => {
                    usize::from(u16::from_be_bytes([high, low]))
                }
                Some(_) => {
                    partial.unframed = true;
                    partial.data.len()
                }
                None => break,
            };
            if length == 0 || partial.data.len() < length {
                break;
            }
            packets.push(Packet {
                direction,
                time,
                data: partial.data.split_to(length).freeze(),
            });
        }
        if partial.data.is_empty() {
            partial.since = None;
        }
        for packet in packets {
            connection.keep(packet);
        }
        self.shrink();
    }

    /// Lets the oldest go until the limit holds: packets first, a connection
    /// with its setup when nothing later of it is left.
    fn shrink(&mut self) {
        while self.bytes > self.limit || self.connections.len() > CONNECTIONS {
            let newest = self.connections.len() == 1;
            let Some(oldest) = self.connections.front_mut() else {
                return;
            };
            if let Some(packet) = oldest.later.pop_front() {
                if let Some(gone) = oldest.gone.get_mut(side(packet.direction)) {
                    *gone += packet.data.len() as u64;
                }
                self.bytes -= packet.data.len();
            } else if newest {
                // The setup of the connection that is on, and what is not whole
                // yet: bounded by themselves.
                return;
            } else {
                self.bytes -= oldest.bytes();
                self.connections.pop_front();
            }
        }
    }
}

/// The latest messages of one partner, over all its connections. Clones are the
/// same ring.
#[derive(Debug, Clone)]
pub struct Ring(Arc<Mutex<Held>>);

impl Ring {
    /// Keeps about `limit` bytes: the setup of the newest connection is kept
    /// even if that is more.
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Mutex::new(Held {
            limit,
            ..Held::default()
        })))
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        // What is behind the lock is whole after every step.
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// For the next connection; what the one before still records is dropped.
    pub fn connection(&self) -> Recording {
        let mut held = self.held();
        held.opened = held.opened.wrapping_add(1);
        // One that carried nothing is not worth a place.
        if held.connections.back().is_some_and(Connection::is_empty) {
            held.connections.pop_back();
        }
        let number = held.opened;
        held.connections.push_back(Connection {
            number,
            ..Connection::default()
        });
        held.shrink();
        Recording {
            ring: self.clone(),
            number,
        }
    }

    /// How often something was taken since the start: whether there is
    /// anything new, whole packet or not.
    pub fn taken(&self) -> u64 {
        self.held().taken
    }

    /// What is held now, to be written without holding up the connection.
    pub fn snapshot(&self) -> Snapshot {
        let held = self.held();
        let connections = held.connections.iter().filter(|one| !one.is_empty());
        let connections = connections.map(|one| {
            let mut unfinished: Vec<Packet> = [Direction::FromInitiator, Direction::FromResponder]
                .into_iter()
                .zip(&one.partial)
                .filter(|(_, partial)| !partial.data.is_empty())
                .filter_map(|(direction, partial)| {
                    Some(Packet {
                        direction,
                        time: partial.since?,
                        data: Bytes::copy_from_slice(&partial.data),
                    })
                })
                .collect();
            unfinished.sort_by_key(|packet| packet.time);
            Kept {
                number: one.number,
                setup: one.setup.clone(),
                gone: one.gone,
                later: one.later.iter().cloned().chain(unfinished).collect(),
            }
        });
        Snapshot(connections.collect())
    }
}

/// The part of a [`Ring`] that one connection writes to.
#[derive(Debug, Clone)]
pub struct Recording {
    ring: Ring,
    number: u32,
}

impl Sink for Recording {
    fn take(&self, direction: Direction, data: &[u8], time: SystemTime) {
        self.ring.held().take(self.number, direction, data, time);
    }
}

#[derive(Debug)]
struct Kept {
    number: u32,
    setup: Vec<Packet>,
    gone: [u64; 2],
    later: Vec<Packet>,
}

/// What a [`Ring`] held at one moment.
#[derive(Debug)]
pub struct Snapshot(Vec<Kept>);

impl Snapshot {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Writes it as a PCAP file.
    pub fn write(&self, out: impl Write) -> io::Result<()> {
        let mut writer = PcapWriter::new(out)?;
        for connection in &self.0 {
            writer.connection(connection.number);
            for packet in &connection.setup {
                writer.record(packet.direction, &packet.data, packet.time)?;
            }
            let [initiator, responder] = connection.gone;
            writer.skip(Direction::FromInitiator, initiator);
            writer.skip(Direction::FromResponder, responder);
            for packet in &connection.later {
                writer.record(packet.direction, &packet.data, packet.time)?;
            }
        }
        Ok(())
    }
}
