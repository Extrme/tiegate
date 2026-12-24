//! What waits to reach the broker, on disk: each record with its number, until
//! the broker has confirmed it. The numbers are unique over all partners. Each
//! partner has its own room, with measured values and states kept apart, so
//! that when the limit is reached the measured values go first.

use std::fs::OpenOptions;
use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable, TableDefinition, TableError};

const COUNTS: TableDefinition<&str, u64> = TableDefinition::new("counts");

/// The number the next record gets.
const NEXT: &str = "next";

/// What a record counts towards the limit, beyond its bytes: its number.
const NUMBER: u64 = 8;

/// The names of the tables and counts of one partner.
struct Names {
    measured: String,
    states: String,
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

/// The buffer of the gateway, one file for all partners. Every call that
/// changes it has the change on disk when it returns, and blocks for that.
#[derive(Debug)]
pub struct Buffer {
    database: Database,
    path: String,
    limit: u64,
}

impl Buffer {
    /// Opens the buffer at `path`, or makes it. It holds at most `limit` bytes
    /// of records for each partner; the file is larger than that. A file it
    /// makes is for the gateway's user alone: it holds the partners' data.
    pub fn open(path: &Path, limit: u64) -> Result<Self, BufferError> {
        let name = path.display().to_string();
        // Made here first, to settle who may read it; the database takes an
        // empty file for a new one.
        let mut options = OpenOptions::new();
        options.write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options.open(path).map_err(|error| BufferError {
            path: name.clone(),
            source: Box::new(redb::Error::Io(error)),
        })?;
        let database = Database::create(path).map_err(|error| BufferError {
            path: name.clone(),
            source: Box::new(error.into()),
        })?;
        let buffer = Self {
            database,
            path: name,
            limit,
        };
        let check = || -> Result<(), redb::Error> {
            let transaction = buffer.database.begin_write()?;
            transaction.open_table(COUNTS)?;
            transaction.commit()?;
            Ok(())
        };
        check().map_err(|error| buffer.error(error))?;
        Ok(buffer)
    }

    fn error(&self, source: impl Into<redb::Error>) -> BufferError {
        BufferError {
            path: self.path.clone(),
            source: Box::new(source.into()),
        }
    }

    /// Puts `records` of `partner` in, numbers them in their order, and
    /// discards its oldest measured values, then its oldest states, down to the
    /// limit.
    pub fn store(&self, partner: &str, records: &[(Kind, Vec<u8>)]) -> Result<Stored, BufferError> {
        let names = Names::of(partner);
        let run = || -> Result<Stored, redb::Error> {
            let transaction = self.database.begin_write()?;
            let stored = {
                let mut counts = transaction.open_table(COUNTS)?;
                let mut measured = transaction.open_table(table(&names.measured))?;
                let mut states = transaction.open_table(table(&names.states))?;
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
                while bytes > self.limit {
                    let (gone, counted) = match measured.pop_first()? {
                        Some((_, data)) => (data.value().len(), &mut discarded.measured),
                        None => match states.pop_first()? {
                            Some((_, data)) => (data.value().len(), &mut discarded.states),
                            None => break,
                        },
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
        };
        run().map_err(|error| self.error(error))
    }

    /// `count` numbers that no record will get, from the one returned on.
    pub fn reserve(&self, count: u64) -> Result<u64, BufferError> {
        let run = || -> Result<u64, redb::Error> {
            let transaction = self.database.begin_write()?;
            let first = {
                let mut counts = transaction.open_table(COUNTS)?;
                let first = counts.get(NEXT)?.map_or(0, |next| next.value());
                counts.insert(NEXT, first + count)?;
                first
            };
            transaction.commit()?;
            Ok(first)
        };
        run().map_err(|error| self.error(error))
    }

    /// Takes out what the broker has, or what cannot be read.
    pub fn remove(&self, partner: &str, numbers: &[u64]) -> Result<(), BufferError> {
        let names = Names::of(partner);
        let run = || -> Result<(), redb::Error> {
            let transaction = self.database.begin_write()?;
            {
                let mut counts = transaction.open_table(COUNTS)?;
                let mut measured = transaction.open_table(table(&names.measured))?;
                let mut states = transaction.open_table(table(&names.states))?;
                let held = counts.get(names.bytes.as_str())?;
                let mut bytes = held.map_or(0, |held| held.value());
                for number in numbers {
                    let gone = match measured.remove(number)? {
                        Some(data) => Some(data.value().len()),
                        None => states.remove(number)?.map(|data| data.value().len()),
                    };
                    if let Some(gone) = gone {
                        bytes = bytes.saturating_sub(gone as u64 + NUMBER);
                    }
                }
                counts.insert(names.bytes.as_str(), bytes)?;
            }
            transaction.commit()?;
            Ok(())
        };
        run().map_err(|error| self.error(error))
    }

    /// Up to `count` records of `partner` from the number `from` on, oldest
    /// first.
    pub fn read(&self, partner: &str, from: u64, count: usize) -> Result<Vec<Record>, BufferError> {
        let names = Names::of(partner);
        let run = || -> Result<Vec<Record>, redb::Error> {
            let transaction = self.database.begin_read()?;
            let mut records = Vec::new();
            for name in [&names.measured, &names.states] {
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
                        data: data.value().to_vec(),
                    });
                }
            }
            records.sort_unstable_by_key(|record| record.number);
            records.truncate(count);
            Ok(records)
        };
        run().map_err(|error| self.error(error))
    }

    /// What has been discarded of `partner` since the buffer was made.
    pub fn discarded(&self, partner: &str) -> Result<Discarded, BufferError> {
        let names = Names::of(partner);
        let run = || -> Result<Discarded, redb::Error> {
            let transaction = self.database.begin_read()?;
            let counts = transaction.open_table(COUNTS)?;
            let count = |name: &str| counts.get(name).map(|count| count.map_or(0, |c| c.value()));
            Ok(Discarded {
                measured: count(&names.discarded_measured)?,
                states: count(&names.discarded_states)?,
            })
        };
        run().map_err(|error| self.error(error))
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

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
    fn a_file_that_is_no_buffer_is_refused() {
        let path = path("junk");
        std::fs::write(&path, vec![7; 10_000]).unwrap();
        assert!(Buffer::open(&path, 1_000).is_err());
    }
}
