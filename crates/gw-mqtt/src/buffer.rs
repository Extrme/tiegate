//! What waits to reach the broker, on disk: each record with its number, until
//! the broker has confirmed it. The numbers are unique over all partners. Each
//! partner has its own room. When the limit is reached, what the broker has
//! refused goes first, then measured values, then states.
//!
//! After a failed access to the file the database answers nothing more, so it
//! is closed and opened again with the next call.

use std::fs::OpenOptions;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{PoisonError, RwLock};

use redb::{
    Builder, Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition,
    TableError,
};

const COUNTS: TableDefinition<&str, u64> = TableDefinition::new("counts");

/// The topics each partner has, or has had and not yet cleared, a retained
/// message on.
const TOPICS: TableDefinition<(&str, &str), ()> = TableDefinition::new("topics");

/// The number the next record gets.
const NEXT: &str = "next";

/// What a record counts towards the limit, beyond its bytes: its number.
const NUMBER: u64 = 8;

/// How much of the file is kept in memory, however large it grows.
const CACHE: usize = 16 * 1024 * 1024;

/// What a refused record was, kept in front of its bytes.
const MEASURED: u8 = 0;
const STATE: u8 = 1;

/// The names of the tables and counts of one partner.
struct Names {
    measured: String,
    states: String,
    refused: String,
    bytes: String,
    discarded_measured: String,
    discarded_states: String,
}

impl Names {
    fn of(partner: &str) -> Self {
        // The partner comes last: its name cannot pass for another's.
        let name = |what| format!("{what}/{partner}");
        Self {
            measured: name("measured"),
            states: name("states"),
            refused: name("refused"),
            bytes: name("bytes"),
            discarded_measured: name("discarded measured"),
            discarded_states: name("discarded states"),
        }
    }
}

fn table(name: &str) -> TableDefinition<'_, u64, &'static [u8]> {
    TableDefinition::new(name)
}

/// Which of two kinds a record is, for what is discarded first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Measured,
    State,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub number: u64,
    pub data: Vec<u8>,
}

/// How many records were given up for good to stay within the limit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Discarded {
    pub measured: u64,
    pub states: u64,
}

/// What [`Buffer::store`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    /// The number of the first record; the others follow it.
    pub first: u64,
    /// What had to go to make room.
    pub discarded: Discarded,
}

#[derive(Debug, thiserror::Error)]
#[error("the buffer {path} cannot be used: {source}")]
pub struct BufferError {
    path: String,
    source: Box<redb::Error>,
}

/// Opens the database, or makes it.
type Opener = Box<dyn Fn() -> Result<Database, redb::Error> + Send + Sync>;

/// The buffer of the gateway, one file for all partners. Every call that
/// changes it has the change on disk when it returns, and blocks for that.
pub struct Buffer {
    /// `None` after a failed access, until it is opened again.
    database: RwLock<Option<Database>>,
    opener: Opener,
    path: String,
    limit: AtomicU64,
    /// Accesses that have failed.
    errors: AtomicU64,
    /// The last change did not get to the disk.
    failing: AtomicBool,
}

impl std::fmt::Debug for Buffer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Buffer")
            .field("path", &self.path)
            .field("limit", &self.limit())
            .finish_non_exhaustive()
    }
}

/// A file it makes is for the gateway's user alone: it holds the partners'
/// data.
fn open_file(path: &Path) -> Result<Database, redb::Error> {
    // Made here first, to settle who may read it; the database takes an empty
    // file for a new one.
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)?;
    Ok(Builder::new().set_cache_size(CACHE).create(path)?)
}

impl Buffer {
    /// Opens the buffer at `path`, or makes it. It holds at most `limit` bytes
    /// of records for each partner; the file is larger than that.
    pub fn open(path: &Path, limit: u64) -> Result<Self, BufferError> {
        let name = path.display().to_string();
        let path = path.to_owned();
        Self::with_opener(name, limit, Box::new(move || open_file(&path)))
    }

    fn with_opener(path: String, limit: u64, opener: Opener) -> Result<Self, BufferError> {
        let buffer = Self {
            database: RwLock::new(None),
            opener,
            path,
            limit: AtomicU64::new(limit),
            errors: AtomicU64::new(0),
            failing: AtomicBool::new(false),
        };
        buffer.change(|database| {
            let transaction = database.begin_write()?;
            transaction.open_table(COUNTS)?;
            transaction.open_table(TOPICS)?;
            transaction.commit()?;
            Ok(())
        })?;
        Ok(buffer)
    }

    fn error(&self, source: impl Into<redb::Error>) -> BufferError {
        BufferError {
            path: self.path.clone(),
            source: Box::new(source.into()),
        }
    }

    /// Runs `run` on the database, which is opened first if need be.
    fn with<T>(
        &self,
        run: impl FnOnce(&Database) -> Result<T, redb::Error>,
    ) -> Result<T, BufferError> {
        let result = self.access(run);
        if result.is_err() {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        result
    }

    /// [`with`](Self::with), for what changes the buffer.
    fn change<T>(
        &self,
        run: impl FnOnce(&Database) -> Result<T, redb::Error>,
    ) -> Result<T, BufferError> {
        let result = self.with(run);
        self.failing.store(result.is_err(), Ordering::Relaxed);
        result
    }

    /// Whether the last change got to the disk.
    pub fn writable(&self) -> bool {
        !self.failing.load(Ordering::Relaxed)
    }

    /// How many accesses have failed since it was opened.
    pub fn errors(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }

    fn access<T>(
        &self,
        run: impl FnOnce(&Database) -> Result<T, redb::Error>,
    ) -> Result<T, BufferError> {
        let result = loop {
            let held = self.database.read().unwrap_or_else(PoisonError::into_inner);
            if let Some(database) = held.as_ref() {
                break run(database);
            }
            drop(held);
            let mut held = self
                .database
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            if held.is_none() {
                *held = Some((self.opener)().map_err(|error| self.error(error))?);
            }
        };
        if matches!(result, Err(redb::Error::Io(_) | redb::Error::PreviousIo)) {
            *self
                .database
                .write()
                .unwrap_or_else(PoisonError::into_inner) = None;
        }
        result.map_err(|error| self.error(error))
    }

    /// Puts `records` of `partner` in, numbers them in their order, and
    /// discards down to the limit: the oldest refused records, then the oldest
    /// measured values, then the oldest states.
    pub fn store(&self, partner: &str, records: &[(Kind, Vec<u8>)]) -> Result<Stored, BufferError> {
        let names = Names::of(partner);
        self.change(|database| {
            let transaction = database.begin_write()?;
            let stored = {
                let mut counts = transaction.open_table(COUNTS)?;
                let mut measured = transaction.open_table(table(&names.measured))?;
                let mut states = transaction.open_table(table(&names.states))?;
                let mut refused = transaction.open_table(table(&names.refused))?;
                let count = |counts: &redb::Table<'_, &str, u64>, name: &str| {
                    counts.get(name).map(|count| count.map_or(0, |c| c.value()))
                };
                let first = count(&counts, NEXT)?;
                let mut bytes = count(&counts, &names.bytes)?;
                let mut number = first;
                for (kind, data) in records {
                    let table = match kind {
                        Kind::Measured => &mut measured,
                        Kind::State => &mut states,
                    };
                    table.insert(number, data.as_slice())?;
                    bytes += data.len() as u64 + NUMBER;
                    number += 1;
                }
                let mut discarded = Discarded::default();
                let limit = self.limit();
                while bytes > limit {
                    let set_aside = refused.pop_first()?.map(|(_, held)| {
                        let held = held.value();
                        let state = held.first() == Some(&STATE);
                        (held.len().saturating_sub(1), state)
                    });
                    let (gone, state) = if let Some(gone) = set_aside {
                        gone
                    } else if let Some((_, data)) = measured.pop_first()? {
                        (data.value().len(), false)
                    } else if let Some((_, data)) = states.pop_first()? {
                        (data.value().len(), true)
                    } else {
                        break;
                    };
                    let counted = match state {
                        true => &mut discarded.states,
                        false => &mut discarded.measured,
                    };
                    bytes = bytes.saturating_sub(gone as u64 + NUMBER);
                    *counted += 1;
                }
                counts.insert(NEXT, number)?;
                counts.insert(names.bytes.as_str(), bytes)?;
                for (name, more) in [
                    (&names.discarded_measured, discarded.measured),
                    (&names.discarded_states, discarded.states),
                ] {
                    let total = count(&counts, name)? + more;
                    counts.insert(name.as_str(), total)?;
                }
                Stored { first, discarded }
            };
            transaction.commit()?;
            Ok(stored)
        })
    }

    /// `count` numbers that no record will get, from the one returned on.
    pub fn reserve(&self, count: u64) -> Result<u64, BufferError> {
        self.change(|database| {
            let transaction = database.begin_write()?;
            let first = {
                let mut counts = transaction.open_table(COUNTS)?;
                let first = counts.get(NEXT)?.map_or(0, |next| next.value());
                counts.insert(NEXT, first + count)?;
                first
            };
            transaction.commit()?;
            Ok(first)
        })
    }

    /// Sets aside what the broker has refused: it is read as before, and is
    /// the first to be discarded.
    pub fn refuse(&self, partner: &str, numbers: &[u64]) -> Result<(), BufferError> {
        let names = Names::of(partner);
        self.change(|database| {
            let transaction = database.begin_write()?;
            {
                let mut measured = transaction.open_table(table(&names.measured))?;
                let mut states = transaction.open_table(table(&names.states))?;
                let mut refused = transaction.open_table(table(&names.refused))?;
                for &number in numbers {
                    let held = |kind, data: &[u8]| [&[kind], data].concat();
                    let moved = match measured.remove(number)? {
                        Some(data) => Some(held(MEASURED, data.value())),
                        None => states.remove(number)?.map(|data| held(STATE, data.value())),
                    };
                    if let Some(moved) = moved {
                        refused.insert(number, moved.as_slice())?;
                    }
                }
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// Takes out what the broker has, or what cannot be read.
    pub fn remove(&self, partner: &str, numbers: &[u64]) -> Result<(), BufferError> {
        let names = Names::of(partner);
        self.change(|database| {
            let transaction = database.begin_write()?;
            {
                let mut counts = transaction.open_table(COUNTS)?;
                let mut measured = transaction.open_table(table(&names.measured))?;
                let mut states = transaction.open_table(table(&names.states))?;
                let mut refused = transaction.open_table(table(&names.refused))?;
                let held = counts.get(names.bytes.as_str())?;
                let mut bytes = held.map_or(0, |held| held.value());
                for &number in numbers {
                    let mut gone = measured.remove(number)?.map(|data| data.value().len());
                    if gone.is_none() {
                        gone = states.remove(number)?.map(|data| data.value().len());
                    }
                    if gone.is_none() {
                        let held = refused.remove(number)?;
                        gone = held.map(|held| held.value().len().saturating_sub(1));
                    }
                    if let Some(gone) = gone {
                        bytes = bytes.saturating_sub(gone as u64 + NUMBER);
                    }
                }
                counts.insert(names.bytes.as_str(), bytes)?;
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// Up to `count` records of `partner` from the number `from` on, oldest
    /// first.
    pub fn read(&self, partner: &str, from: u64, count: usize) -> Result<Vec<Record>, BufferError> {
        let names = Names::of(partner);
        self.with(|database| {
            let transaction = database.begin_read()?;
            let mut records = Vec::new();
            // A refused record has its kind in front.
            let tables = [
                (&names.measured, 0),
                (&names.states, 0),
                (&names.refused, 1),
            ];
            for (name, skip) in tables {
                let table = match transaction.open_table(table(name)) {
                    Ok(table) => table,
                    // Nothing has been stored for this partner yet.
                    Err(TableError::TableDoesNotExist(_)) => continue,
                    Err(error) => return Err(error.into()),
                };
                for entry in table.range(from..)?.take(count) {
                    let (number, data) = entry?;
                    records.push(Record {
                        number: number.value(),
                        data: data.value().get(skip..).unwrap_or_default().to_vec(),
                    });
                }
            }
            records.sort_unstable_by_key(|record| record.number);
            records.truncate(count);
            Ok(records)
        })
    }

    /// How many bytes of the limit the records of `partner` take.
    pub fn used(&self, partner: &str) -> Result<u64, BufferError> {
        let names = Names::of(partner);
        self.with(|database| {
            let transaction = database.begin_read()?;
            let counts = transaction.open_table(COUNTS)?;
            let used = counts.get(names.bytes.as_str())?;
            Ok(used.map_or(0, |used| used.value()))
        })
    }

    /// The most the records of one partner may take.
    pub fn limit(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }

    /// Changes the limit. What is past a lower one goes when the partner's
    /// next record is stored.
    pub fn set_limit(&self, limit: u64) {
        self.limit.store(limit, Ordering::Relaxed);
    }

    /// Gives up every record of `partner`, which is gone, and says how many
    /// there were. The counts of what was discarded and the topics stay.
    pub fn drop_partner(&self, partner: &str) -> Result<u64, BufferError> {
        let names = Names::of(partner);
        self.change(|database| {
            let transaction = database.begin_write()?;
            let mut records = 0;
            for name in [&names.measured, &names.states, &names.refused] {
                records += transaction.open_table(table(name))?.len()?;
                transaction.delete_table(table(name))?;
            }
            transaction
                .open_table(COUNTS)?
                .insert(names.bytes.as_str(), 0)?;
            transaction.commit()?;
            Ok(records)
        })
    }

    /// Notes that `partner` is about to have retained messages on `topics`, and
    /// gives all that are noted of it.
    pub fn note_topics(
        &self,
        partner: &str,
        topics: &[String],
    ) -> Result<Vec<String>, BufferError> {
        self.change(|database| {
            let transaction = database.begin_write()?;
            let noted = {
                let mut table = transaction.open_table(TOPICS)?;
                for topic in topics {
                    table.insert((partner, topic.as_str()), ())?;
                }
                let mut noted = Vec::new();
                for entry in table.range((partner, "")..)? {
                    let (key, _) = entry?;
                    let (of, topic) = key.value();
                    if of != partner {
                        break;
                    }
                    noted.push(topic.to_owned());
                }
                noted
            };
            transaction.commit()?;
            Ok(noted)
        })
    }

    /// Takes back the note of `topics`: nothing of `partner` is retained there
    /// any more.
    pub fn forget_topics(&self, partner: &str, topics: &[String]) -> Result<(), BufferError> {
        self.change(|database| {
            let transaction = database.begin_write()?;
            {
                let mut table = transaction.open_table(TOPICS)?;
                for topic in topics {
                    table.remove((partner, topic.as_str()))?;
                }
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// The partners that have topics noted.
    pub fn partners_with_topics(&self) -> Result<Vec<String>, BufferError> {
        self.with(|database| {
            let transaction = database.begin_read()?;
            let table = transaction.open_table(TOPICS)?;
            let mut partners: Vec<String> = Vec::new();
            for entry in table.iter()? {
                let (key, _) = entry?;
                let (partner, _) = key.value();
                if partners.last().is_none_or(|last| last != partner) {
                    partners.push(partner.to_owned());
                }
            }
            Ok(partners)
        })
    }

    /// What has been discarded of `partner` since the buffer was made.
    pub fn discarded(&self, partner: &str) -> Result<Discarded, BufferError> {
        let names = Names::of(partner);
        self.with(|database| {
            let transaction = database.begin_read()?;
            let counts = transaction.open_table(COUNTS)?;
            let count = |name: &str| counts.get(name).map(|count| count.map_or(0, |c| c.value()));
            Ok(Discarded {
                measured: count(&names.discarded_measured)?,
                states: count(&names.discarded_states)?,
            })
        })
    }
}

#[cfg(test)]
pub(crate) mod faulty;

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::faulty::Disk;
    use super::*;

    fn path(name: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("tiegate-buffer-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(name);
        let _ = std::fs::remove_file(&path);
        path
    }

    fn open(name: &str, limit: u64) -> Buffer {
        Buffer::open(&path(name), limit).unwrap()
    }

    fn record(kind: Kind, byte: u8) -> (Kind, Vec<u8>) {
        (kind, vec![byte; 2])
    }

    fn bytes(buffer: &Buffer, partner: &str) -> Vec<u8> {
        let records = buffer.read(partner, 0, 100).unwrap();
        records.into_iter().map(|record| record.data[0]).collect()
    }

    #[test]
    fn what_a_partner_takes_of_the_limit_is_told() {
        let buffer = Buffer::open(&path("used"), 1_000).unwrap();
        assert_eq!(buffer.used("a").unwrap(), 0);
        assert_eq!(buffer.limit(), 1_000);
        let numbers = buffer.store("a", &[record(Kind::State, 0)]).unwrap().first;
        let one = buffer.used("a").unwrap();
        assert!(one > 0);
        assert_eq!(buffer.used("b").unwrap(), 0);
        buffer.remove("a", &[numbers]).unwrap();
        assert_eq!(buffer.used("a").unwrap(), 0);
    }

    #[test]
    fn records_are_numbered_over_all_partners_and_read_oldest_first() {
        let buffer = open("order", 1_000);
        assert_eq!(buffer.read("a", 0, 10).unwrap(), []);
        let first = buffer
            .store("a", &[record(Kind::State, 0), record(Kind::Measured, 1)])
            .unwrap();
        let other = buffer.store("b", &[record(Kind::State, 9)]).unwrap();
        let second = buffer.store("a", &[record(Kind::State, 2)]).unwrap();
        assert_eq!((first.first, other.first, second.first), (0, 2, 3));
        assert_eq!(bytes(&buffer, "a"), [0, 1, 2]);
        assert_eq!(bytes(&buffer, "b"), [9]);
        let records = buffer.read("a", 1, 1).unwrap();
        assert_eq!(
            records,
            [Record {
                number: 1,
                data: vec![1; 2]
            }]
        );
        buffer.remove("a", &[1, 2, 7]).unwrap();
        assert_eq!(bytes(&buffer, "a"), [0, 2]);
        assert_eq!(bytes(&buffer, "b"), [9]);
    }

    #[test]
    fn the_oldest_measured_values_go_first_then_the_oldest_states() {
        // Room for four records of ten bytes.
        let buffer = open("limit", 40);
        let store = |records: &[(Kind, Vec<u8>)]| {
            let stored = buffer.store("a", records).unwrap();
            (stored.discarded.measured, stored.discarded.states)
        };
        store(&[
            record(Kind::State, 0),
            record(Kind::Measured, 1),
            record(Kind::State, 2),
            record(Kind::Measured, 3),
        ]);
        assert_eq!(store(&[record(Kind::State, 4)]), (1, 0));
        assert_eq!(bytes(&buffer, "a"), [0, 2, 3, 4]);
        let two = [record(Kind::State, 5), record(Kind::State, 6)];
        assert_eq!(store(&two), (1, 1));
        assert_eq!(bytes(&buffer, "a"), [2, 4, 5, 6]);
        // A measured value goes before any state does, even the one just in.
        assert_eq!(store(&[record(Kind::Measured, 7)]), (1, 0));
        assert_eq!(bytes(&buffer, "a"), [2, 4, 5, 6]);
        let total = Discarded {
            measured: 3,
            states: 1,
        };
        assert_eq!(buffer.discarded("a").unwrap(), total);
        // Another partner has its own room and its own count.
        buffer.store("b", &[record(Kind::State, 8)]).unwrap();
        assert_eq!(bytes(&buffer, "b"), [8]);
        assert_eq!(buffer.discarded("b").unwrap(), Discarded::default());
    }

    #[test]
    fn what_was_stored_is_there_after_opening_again() {
        let path = path("again");
        let buffer = Buffer::open(&path, 1_000).unwrap();
        let records = [record(Kind::State, 1), record(Kind::Measured, 2)];
        buffer.store("a", &records).unwrap();
        buffer.remove("a", &[1]).unwrap();
        drop(buffer);
        let buffer = Buffer::open(&path, 1_000).unwrap();
        assert_eq!(bytes(&buffer, "a"), [1]);
        // Numbers are not used again, even for what has gone or was never
        // stored.
        assert_eq!(buffer.reserve(3).unwrap(), 2);
        let stored = buffer.store("a", &[record(Kind::State, 3)]).unwrap();
        assert_eq!(stored.first, 5);
    }

    #[test]
    fn what_the_broker_refuses_is_read_as_before_and_goes_first() {
        // Room for four records of ten bytes.
        let buffer = open("refused", 40);
        let records = [
            record(Kind::State, 0),
            record(Kind::Measured, 1),
            record(Kind::State, 2),
            record(Kind::State, 3),
        ];
        buffer.store("a", &records).unwrap();
        buffer.refuse("a", &[0, 2, 9]).unwrap();
        buffer.refuse("a", &[0]).unwrap();
        assert_eq!(bytes(&buffer, "a"), [0, 1, 2, 3]);
        assert_eq!(buffer.read("a", 2, 1).unwrap()[0].data, [2, 2]);
        let store = |byte| {
            let stored = buffer.store("a", &[record(Kind::Measured, byte)]).unwrap();
            (stored.discarded.measured, stored.discarded.states)
        };
        // The refused states go before the measured values do.
        assert_eq!(store(4), (0, 1));
        assert_eq!(store(5), (0, 1));
        assert_eq!(bytes(&buffer, "a"), [1, 3, 4, 5]);
        assert_eq!(store(6), (1, 0));
        assert_eq!(bytes(&buffer, "a"), [3, 4, 5, 6]);
    }

    #[test]
    fn what_is_taken_out_makes_room_again() {
        let buffer = open("room", 40);
        let two = [record(Kind::State, 0), record(Kind::Measured, 1)];
        for round in 0..10 {
            let stored = buffer.store("a", &two).unwrap();
            assert_eq!(stored.discarded, Discarded::default(), "{round}");
            buffer.refuse("a", &[stored.first]).unwrap();
            buffer
                .remove("a", &[stored.first, stored.first + 1])
                .unwrap();
        }
        assert_eq!(buffer.read("a", 0, 10).unwrap(), []);
    }

    #[test]
    fn a_failed_access_is_over_when_the_disk_is_well_again() {
        let disk = Disk::default();
        let buffer = disk.buffer(1_000);
        buffer.store("a", &[record(Kind::State, 1)]).unwrap();
        assert!(buffer.writable());
        assert_eq!(buffer.errors(), 0);
        disk.fail(true);
        for _ in 0..3 {
            assert!(buffer.store("a", &[record(Kind::State, 2)]).is_err());
        }
        assert!(!buffer.writable());
        assert_eq!(buffer.errors(), 3);
        disk.fail(false);
        buffer.store("a", &[record(Kind::State, 3)]).unwrap();
        assert!(buffer.writable());
        assert_eq!(bytes(&buffer, "a"), [1, 3]);
    }

    #[test]
    fn a_file_that_is_no_buffer_is_refused() {
        let path = path("junk");
        std::fs::write(&path, vec![7; 10_000]).unwrap();
        assert!(Buffer::open(&path, 1_000).is_err());
    }
}
