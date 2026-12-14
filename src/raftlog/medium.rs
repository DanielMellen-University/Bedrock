//! Where the journal lives.
//!
//! A [`Medium`] hands the store a byte-addressable journal built on the same
//! [`LogIo`] trait Bedrock's write-ahead log uses, and can swap the whole
//! journal for new contents in one step. [`FileMedium`] keeps it in a file.
//! [`MemMedium`] keeps it in memory and can simulate a crash, which is how
//! the recovery paths are tested.

use std::io;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::wal::LogIo;

/// The place a [`super::RaftStore`] keeps its journal.
pub trait Medium {
    /// The handle the store reads and writes the journal through.
    type Io: LogIo;

    /// Opens the journal, creating an empty one when there is none yet.
    fn open_journal(&mut self) -> io::Result<Self::Io>;

    /// Replaces the journal with `contents`, durably. After a crash the
    /// journal holds either the old bytes or the new ones, never a mix.
    fn replace_journal(&mut self, contents: &[u8]) -> io::Result<Self::Io>;
}

#[derive(Default)]
struct MemDisk {
    /// What reads see right now.
    current: Vec<u8>,
    /// What survives a crash: the contents at the last sync.
    durable: Vec<u8>,
}

/// A journal held in memory.
///
/// Clones share the same journal, so a test can drop a store, call
/// [`MemMedium::crash`] and open a new store on a clone of the medium.
#[derive(Clone, Default)]
pub struct MemMedium {
    disk: Arc<Mutex<MemDisk>>,
}

/// The handle a [`MemMedium`] gives out.
pub struct MemIo {
    disk: Arc<Mutex<MemDisk>>,
}

fn lock(disk: &Mutex<MemDisk>) -> MutexGuard<'_, MemDisk> {
    disk.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl MemMedium {
    /// Makes an empty medium.
    pub fn new() -> Self {
        Self::default()
    }

    /// The journal bytes as reads see them now.
    pub fn bytes(&self) -> Vec<u8> {
        lock(&self.disk).current.clone()
    }

    /// Replaces the journal bytes, as if another process had written them.
    pub fn set_bytes(&self, bytes: Vec<u8>) {
        let mut disk = lock(&self.disk);
        disk.durable = bytes.clone();
        disk.current = bytes;
    }
}

impl LogIo for MemIo {
    fn size(&mut self) -> io::Result<u64> {
        Ok(lock(&self.disk).current.len() as u64)
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let disk = lock(&self.disk);
        let start = offset as usize;
        let end = start + buf.len();
        let bytes = disk
            .current
            .get(start..end)
            .ok_or_else(|| io::Error::from(io::ErrorKind::UnexpectedEof))?;
        buf.copy_from_slice(bytes);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        let mut disk = lock(&self.disk);
        let start = offset as usize;
        if disk.current.len() < start + bytes.len() {
            disk.current.resize(start + bytes.len(), 0);
        }
        disk.current[start..start + bytes.len()].copy_from_slice(bytes);
        Ok(())
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        lock(&self.disk).current.resize(len as usize, 0);
        Ok(())
    }

    fn sync(&mut self) -> io::Result<()> {
        let mut disk = lock(&self.disk);
        disk.durable = disk.current.clone();
        Ok(())
    }
}

impl Medium for MemMedium {
    type Io = MemIo;

    fn open_journal(&mut self) -> io::Result<MemIo> {
        Ok(MemIo {
            disk: Arc::clone(&self.disk),
        })
    }

    fn replace_journal(&mut self, contents: &[u8]) -> io::Result<MemIo> {
        self.set_bytes(contents.to_vec());
        self.open_journal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_medium_opens_empty() {
        let mut medium = MemMedium::new();
        let mut io = medium.open_journal().unwrap();
        assert_eq!(io.size().unwrap(), 0);
    }

    #[test]
    fn writes_read_back_and_extend_the_journal() {
        let mut medium = MemMedium::new();
        let mut io = medium.open_journal().unwrap();
        io.write_at(0, b"hello").unwrap();
        io.write_at(5, b" world").unwrap();
        let mut buf = [0; 11];
        io.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello world");
        assert!(io.read_at(8, &mut [0; 8]).is_err());
        io.set_len(5).unwrap();
        assert_eq!(medium.bytes(), b"hello");
    }

    #[test]
    fn clones_share_one_journal() {
        let mut first = MemMedium::new();
        let second = first.clone();
        first.open_journal().unwrap().write_at(0, b"x").unwrap();
        assert_eq!(second.bytes(), b"x");
    }

    #[test]
    fn replacing_the_journal_swaps_the_contents() {
        let mut medium = MemMedium::new();
        medium
            .open_journal()
            .unwrap()
            .write_at(0, b"old old")
            .unwrap();
        let mut io = medium.replace_journal(b"new").unwrap();
        assert_eq!(io.size().unwrap(), 3);
        assert_eq!(medium.bytes(), b"new");
    }
}
