//! Where the journal lives.
//!
//! A [`Medium`] hands the store a byte-addressable journal built on the same
//! [`LogIo`] trait Bedrock's write-ahead log uses, and can swap the whole
//! journal for new contents in one step. [`FileMedium`] keeps it in a file.
//! [`MemMedium`] keeps it in memory and can simulate a crash, which is how
//! the recovery paths are tested.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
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
    fail_writes: bool,
    fail_syncs: bool,
    fail_replace: bool,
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

    /// What would be left after a crash right now: the bytes at the last sync.
    pub fn durable_bytes(&self) -> Vec<u8> {
        lock(&self.disk).durable.clone()
    }

    /// Simulates a crash and restart. Everything written since the last
    /// sync is lost.
    pub fn crash(&self) {
        self.crash_torn(0);
    }

    /// Simulates a crash where the disk got `kept` bytes of the unsynced
    /// tail onto the platter before power went out, so the journal ends in a
    /// partly written record.
    pub fn crash_torn(&self, kept: usize) {
        let mut disk = lock(&self.disk);
        let synced = disk.durable.len();
        let tail = disk.current.get(synced..).unwrap_or(&[]);
        let keep = kept.min(tail.len());
        let mut bytes = disk.durable.clone();
        bytes.extend_from_slice(&disk.current[synced..synced + keep]);
        disk.current = bytes;
    }

    /// Makes every write fail after it has stored half of its bytes.
    pub fn set_fail_writes(&self, fail: bool) {
        lock(&self.disk).fail_writes = fail;
    }

    /// Makes every sync fail.
    pub fn set_fail_syncs(&self, fail: bool) {
        lock(&self.disk).fail_syncs = fail;
    }

    /// Makes replacing the journal fail, leaving the old bytes in place.
    pub fn set_fail_replace(&self, fail: bool) {
        lock(&self.disk).fail_replace = fail;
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
        if disk.fail_writes {
            let half = bytes.len() / 2;
            disk.current[start..start + half].copy_from_slice(&bytes[..half]);
            disk.current.truncate(start + half);
            return Err(io::Error::other("injected write failure"));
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
        if disk.fail_syncs {
            return Err(io::Error::other("injected sync failure"));
        }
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
        if lock(&self.disk).fail_replace {
            return Err(io::Error::other("injected replace failure"));
        }
        self.set_bytes(contents.to_vec());
        self.open_journal()
    }
}

/// A journal in one file, `raftlog`, inside a directory.
///
/// Replacing the journal writes `raftlog.tmp`, syncs it, renames it over the
/// journal and syncs the directory, so a crash leaves one whole file. A
/// leftover `raftlog.tmp` from a crash is deleted on open.
#[derive(Debug, Clone)]
pub struct FileMedium {
    dir: PathBuf,
}

const JOURNAL_FILE: &str = "raftlog";
const TEMP_FILE: &str = "raftlog.tmp";

impl FileMedium {
    /// Uses `dir`, creating it when missing.
    pub fn new(dir: impl Into<PathBuf>) -> io::Result<Self> {
        let dir = dir.into();
        fs::create_dir_all(&dir)?;
        Ok(FileMedium { dir })
    }

    /// The directory holding the journal.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the journal file.
    pub fn journal_path(&self) -> PathBuf {
        self.dir.join(JOURNAL_FILE)
    }

    fn open_file(&self) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.journal_path())
    }
}

impl Medium for FileMedium {
    type Io = File;

    fn open_journal(&mut self) -> io::Result<File> {
        match fs::remove_file(self.dir.join(TEMP_FILE)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        self.open_file()
    }

    fn replace_journal(&mut self, contents: &[u8]) -> io::Result<File> {
        let temp = self.dir.join(TEMP_FILE);
        let mut file = File::create(&temp)?;
        file.write_all(contents)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, self.journal_path())?;
        File::open(&self.dir)?.sync_all()?;
        self.open_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("bedrock-raftlog-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            TempDir(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_file_medium_creates_its_directory_and_journal() {
        let temp = TempDir::new("create");
        let mut medium = FileMedium::new(temp.0.join("nested")).unwrap();
        let mut io = medium.open_journal().unwrap();
        io.write_at(0, b"abc").unwrap();
        io.sync().unwrap();
        assert_eq!(fs::read(medium.journal_path()).unwrap(), b"abc");
    }

    #[test]
    fn replacing_a_file_journal_leaves_only_the_new_file() {
        let temp = TempDir::new("replace");
        let mut medium = FileMedium::new(&temp.0).unwrap();
        medium
            .open_journal()
            .unwrap()
            .write_at(0, b"old old")
            .unwrap();
        let mut io = medium.replace_journal(b"new").unwrap();
        assert_eq!(io.size().unwrap(), 3);
        assert_eq!(fs::read(medium.journal_path()).unwrap(), b"new");
        assert!(!temp.0.join("raftlog.tmp").exists());
    }

    #[test]
    fn a_leftover_temp_file_is_removed_on_open() {
        let temp = TempDir::new("leftover");
        let mut medium = FileMedium::new(&temp.0).unwrap();
        fs::write(temp.0.join("raftlog.tmp"), b"half written").unwrap();
        medium.open_journal().unwrap();
        assert!(!temp.0.join("raftlog.tmp").exists());
    }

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
    fn a_crash_loses_what_was_not_synced() {
        let mut medium = MemMedium::new();
        let mut io = medium.open_journal().unwrap();
        io.write_at(0, b"kept").unwrap();
        io.sync().unwrap();
        io.write_at(4, b" lost").unwrap();
        assert_eq!(medium.durable_bytes(), b"kept");
        medium.crash();
        assert_eq!(medium.bytes(), b"kept");
    }

    #[test]
    fn a_torn_crash_keeps_part_of_the_unsynced_tail() {
        let mut medium = MemMedium::new();
        let mut io = medium.open_journal().unwrap();
        io.write_at(0, b"kept").unwrap();
        io.sync().unwrap();
        io.write_at(4, b" lost").unwrap();
        medium.crash_torn(2);
        assert_eq!(medium.bytes(), b"kept l");
        medium.crash_torn(100);
        assert_eq!(medium.bytes(), b"kept l");
    }

    #[test]
    fn injected_failures_leave_a_half_write_or_nothing() {
        let mut medium = MemMedium::new();
        let mut io = medium.open_journal().unwrap();
        io.write_at(0, b"abcd").unwrap();
        medium.set_fail_writes(true);
        assert!(io.write_at(4, b"efgh").is_err());
        assert_eq!(medium.bytes(), b"abcdef");
        medium.set_fail_writes(false);
        medium.set_fail_syncs(true);
        assert!(io.sync().is_err());
        assert_eq!(medium.durable_bytes(), b"");
        medium.set_fail_replace(true);
        assert!(medium.replace_journal(b"new").is_err());
        assert_eq!(medium.bytes(), b"abcdef");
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
