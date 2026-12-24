//! A disk in memory that can be made to fail, for tests of what the buffer does
//! then.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use redb::{BackendError, Builder, StorageBackend};

use super::Buffer;

/// Clones are the same disk.
#[derive(Debug, Clone, Default)]
pub(crate) struct Disk {
    content: Arc<Mutex<Vec<u8>>>,
    failing: Arc<AtomicBool>,
}

impl Disk {
    pub(crate) fn fail(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// A buffer on this disk, which keeps what was written when it is opened
    /// again.
    pub(crate) fn buffer(&self, limit: u64) -> Buffer {
        let disk = self.clone();
        let opener = move || Ok(Builder::new().create_with_backend(disk.clone())?);
        Buffer::with_opener("a test disk".to_owned(), limit, Box::new(opener)).unwrap()
    }

    fn check(&self) -> Result<(), BackendError> {
        if self.failing.load(Ordering::SeqCst) {
            Err(io::Error::from(io::ErrorKind::StorageFull).into())
        } else {
            Ok(())
        }
    }

    fn range(offset: u64, length: usize) -> Result<std::ops::Range<usize>, BackendError> {
        let start = usize::try_from(offset).map_err(|_| io::Error::other("too far"))?;
        Ok(start..start + length)
    }
}

impl StorageBackend for Disk {
    fn len(&self) -> Result<u64, BackendError> {
        self.check()?;
        Ok(self.content.lock().unwrap().len() as u64)
    }

    fn read(&self, offset: u64, out: &mut [u8]) -> Result<(), BackendError> {
        self.check()?;
        let content = self.content.lock().unwrap();
        let range = Self::range(offset, out.len())?;
        let found = content.get(range).ok_or(io::Error::other("past the end"))?;
        out.copy_from_slice(found);
        Ok(())
    }

    fn set_len(&self, len: u64) -> Result<(), BackendError> {
        self.check()?;
        let len = Self::range(len, 0)?.start;
        self.content.lock().unwrap().resize(len, 0);
        Ok(())
    }

    fn sync_data(&self) -> Result<(), BackendError> {
        self.check()
    }

    fn write(&self, offset: u64, data: &[u8]) -> Result<(), BackendError> {
        self.check()?;
        let mut content = self.content.lock().unwrap();
        let range = Self::range(offset, data.len())?;
        let target = content.get_mut(range);
        let target = target.ok_or(io::Error::other("past the end"))?;
        target.copy_from_slice(data);
        Ok(())
    }
}
