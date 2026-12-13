//! Write-ahead log for Bedrock data pages.
//!
//! Every change to a data page is described by a record appended here before
//! the page itself is written to the database file. Records carry full
//! before and after images of the page, so a later recovery pass can redo
//! committed transactions and undo unfinished ones without interpreting page
//! contents.
//!
//! # File format
//!
//! All integers are little-endian. The file starts with a 32 byte header:
//! eight magic bytes, a `u32` format version, a `u32` page size, twelve
//! reserved zero bytes and a CRC-32 of the first 28 bytes.
//!
//! Records follow the header back to back. Each one is a frame:
//!
//! | Bytes | Field |
//! | --- | --- |
//! | 4 | CRC-32 of everything after this field |
//! | 4 | payload length |
//! | 8 | log sequence number (LSN) |
//! | n | payload |
//!
//! LSNs start at 1 and grow by one per record. The payload starts with a
//! one byte record kind and the transaction id, followed by the page number
//! and the two page images for page writes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

use crate::{
    pager::{PAGE_SIZE, Pager},
    recovery::{self, CheckpointReport},
};

const CRC_TABLE: [u32; 256] = crc_table();

const fn crc_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 == 1 {
                0xedb8_8320 ^ (crc >> 1)
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

/// CRC-32 (IEEE 802.3, the same checksum zlib and PNG use) of `bytes`.
pub fn crc32(bytes: &[u8]) -> u32 {
    !bytes.iter().fold(!0u32, |crc, &byte| {
        CRC_TABLE[((crc ^ u32::from(byte)) & 0xff) as usize] ^ (crc >> 8)
    })
}

/// Log sequence number. The first record has LSN 1; zero means no record.
pub type Lsn = u64;

const MAGIC: &[u8; 8] = b"BEDROCKW";

/// Log format version written by this crate.
pub const WAL_VERSION: u32 = 1;

/// Size in bytes of the log file header.
pub const HEADER_LEN: usize = 32;

const HEADER_CRC_AT: usize = HEADER_LEN - 4;

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// The fixed header at the start of every log file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Header {
    pub version: u32,
    pub page_size: u32,
}

impl Header {
    /// The header for logs written by this build.
    pub fn current() -> Self {
        Self {
            version: WAL_VERSION,
            page_size: PAGE_SIZE as u32,
        }
    }

    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut bytes = [0; HEADER_LEN];
        bytes[..8].copy_from_slice(MAGIC);
        bytes[8..12].copy_from_slice(&self.version.to_le_bytes());
        bytes[12..16].copy_from_slice(&self.page_size.to_le_bytes());
        let crc = crc32(&bytes[..HEADER_CRC_AT]);
        bytes[HEADER_CRC_AT..].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    /// Parse a header, rejecting any log this build cannot safely read.
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let Ok(bytes) = <&[u8; HEADER_LEN]>::try_from(bytes) else {
            return Err(invalid_data("log header has the wrong length"));
        };
        if &bytes[..8] != MAGIC {
            return Err(invalid_data("invalid log magic"));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("four bytes"));
        if version != WAL_VERSION {
            return Err(invalid_data("unsupported log version"));
        }
        let page_size = u32::from_le_bytes(bytes[12..16].try_into().expect("four bytes"));
        if page_size != PAGE_SIZE as u32 {
            return Err(invalid_data("unsupported log page size"));
        }
        let stored = u32::from_le_bytes(bytes[HEADER_CRC_AT..].try_into().expect("four bytes"));
        if stored != crc32(&bytes[..HEADER_CRC_AT]) {
            return Err(invalid_data("log header checksum mismatch"));
        }
        Ok(Self { version, page_size })
    }
}

/// Byte-addressable storage behind a log.
///
/// Files implement this trait. Tests can supply an in-memory log that
/// records which bytes were synced.
pub trait LogIo {
    /// Current length in bytes.
    fn size(&mut self) -> io::Result<u64>;
    /// Fill `buf` from `offset`; fail if the log is too short.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()>;
    /// Write `bytes` at `offset`, extending the log if needed.
    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()>;
    /// Cut the log to `len` bytes.
    fn set_len(&mut self, len: u64) -> io::Result<()>;
    /// Make every earlier write durable.
    fn sync(&mut self) -> io::Result<()>;
}

impl LogIo for File {
    fn size(&mut self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.read_exact(buf)
    }

    fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(bytes)
    }

    fn set_len(&mut self, len: u64) -> io::Result<()> {
        File::set_len(self, len)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.sync_all()
    }
}

/// One full data page.
pub type Page = [u8; PAGE_SIZE];

const KIND_BEGIN: u8 = 1;
const KIND_PAGE_WRITE: u8 = 2;
const KIND_COMMIT: u8 = 3;
const KIND_ABORT: u8 = 4;

const TX_LEN: usize = 8;
const PAGE_WRITE_LEN: usize = 1 + TX_LEN + 8 + 2 * PAGE_SIZE;

/// What a log record says happened.
///
/// A page write stores the whole page before and after the change. Redo
/// copies `after` back into the page, undo copies `before`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Record {
    Begin {
        tx_id: u64,
    },
    PageWrite {
        tx_id: u64,
        page_number: u64,
        before: Box<Page>,
        after: Box<Page>,
    },
    Commit {
        tx_id: u64,
    },
    Abort {
        tx_id: u64,
    },
}

impl Record {
    /// The transaction this record belongs to.
    pub fn tx_id(&self) -> u64 {
        match self {
            Self::Begin { tx_id }
            | Self::PageWrite { tx_id, .. }
            | Self::Commit { tx_id }
            | Self::Abort { tx_id } => *tx_id,
        }
    }

    /// Serialize the record without its frame.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(match self {
            Self::PageWrite { .. } => PAGE_WRITE_LEN,
            _ => 1 + TX_LEN,
        });
        match self {
            Self::Begin { tx_id } => {
                bytes.push(KIND_BEGIN);
                bytes.extend_from_slice(&tx_id.to_le_bytes());
            }
            Self::PageWrite {
                tx_id,
                page_number,
                before,
                after,
            } => {
                bytes.push(KIND_PAGE_WRITE);
                bytes.extend_from_slice(&tx_id.to_le_bytes());
                bytes.extend_from_slice(&page_number.to_le_bytes());
                bytes.extend_from_slice(&before[..]);
                bytes.extend_from_slice(&after[..]);
            }
            Self::Commit { tx_id } => {
                bytes.push(KIND_COMMIT);
                bytes.extend_from_slice(&tx_id.to_le_bytes());
            }
            Self::Abort { tx_id } => {
                bytes.push(KIND_ABORT);
                bytes.extend_from_slice(&tx_id.to_le_bytes());
            }
        }
        bytes
    }

    /// Parse a payload produced by [`Record::encode`].
    pub fn decode(bytes: &[u8]) -> io::Result<Self> {
        let Some((&kind, rest)) = bytes.split_first() else {
            return Err(invalid_data("empty log record"));
        };
        let expected = match kind {
            KIND_BEGIN | KIND_COMMIT | KIND_ABORT => 1 + TX_LEN,
            KIND_PAGE_WRITE => PAGE_WRITE_LEN,
            _ => return Err(invalid_data("unknown log record kind")),
        };
        if bytes.len() != expected {
            return Err(invalid_data("log record has the wrong length"));
        }
        let tx_id = u64::from_le_bytes(rest[..TX_LEN].try_into().expect("eight bytes"));
        Ok(match kind {
            KIND_BEGIN => Self::Begin { tx_id },
            KIND_COMMIT => Self::Commit { tx_id },
            KIND_ABORT => Self::Abort { tx_id },
            _ => {
                let page_number =
                    u64::from_le_bytes(rest[TX_LEN..TX_LEN + 8].try_into().expect("eight bytes"));
                let images = &rest[TX_LEN + 8..];
                let (before, after) = images.split_at(PAGE_SIZE);
                Self::PageWrite {
                    tx_id,
                    page_number,
                    before: Box::new(before.try_into().expect("one page")),
                    after: Box::new(after.try_into().expect("one page")),
                }
            }
        })
    }
}

const FRAME_HEADER_LEN: usize = 16;

/// A record together with the LSN it was logged under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    pub lsn: Lsn,
    pub record: Record,
}

fn encode_frame(lsn: Lsn, record: &Record) -> Vec<u8> {
    let payload = record.encode();
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&[0; 4]);
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&lsn.to_le_bytes());
    frame.extend_from_slice(&payload);
    let crc = crc32(&frame[4..]);
    frame[..4].copy_from_slice(&crc.to_le_bytes());
    frame
}

struct Scan {
    records: Vec<LogRecord>,
    /// Bytes of the scanned input that hold whole, valid frames.
    valid_len: usize,
}

/// Decode frames until the input ends or a torn final frame is found.
///
/// A final frame that is cut short, or whose checksum fails and which ends
/// exactly at the end of the input, is a write that never finished; scanning
/// stops before it. A bad frame with more data after it cannot be explained
/// by a torn write, so it is reported as corruption.
fn scan(bytes: &[u8]) -> io::Result<Scan> {
    let mut records = Vec::new();
    let mut pos = 0;
    while pos < bytes.len() {
        let rest = &bytes[pos..];
        if rest.len() < FRAME_HEADER_LEN {
            break;
        }
        let stored = u32::from_le_bytes(rest[..4].try_into().expect("four bytes"));
        let len = u32::from_le_bytes(rest[4..8].try_into().expect("four bytes")) as usize;
        if len == 0 || len > PAGE_WRITE_LEN {
            if rest.iter().all(|&b| b == 0) {
                break;
            }
            return Err(invalid_data("log record length is invalid"));
        }
        let total = FRAME_HEADER_LEN + len;
        if rest.len() < total {
            break;
        }
        if crc32(&rest[4..total]) != stored {
            if rest.len() == total {
                break;
            }
            return Err(invalid_data("log record checksum mismatch"));
        }
        let lsn = u64::from_le_bytes(rest[8..16].try_into().expect("eight bytes"));
        if lsn != records.len() as u64 + 1 {
            return Err(invalid_data("log sequence numbers are not consecutive"));
        }
        records.push(LogRecord {
            lsn,
            record: Record::decode(&rest[FRAME_HEADER_LEN..total])?,
        });
        pos += total;
    }
    Ok(Scan {
        records,
        valid_len: pos,
    })
}

/// An append-only log of [`Record`]s.
///
/// `append` only writes; a record is durable once [`Wal::sync`] returns
/// with a [`Wal::flushed_lsn`] at or above its LSN.
pub struct Wal<L: LogIo = File> {
    log: L,
    end: u64,
    last_lsn: Lsn,
    flushed_lsn: Lsn,
    discarded_tail_len: u64,
}

impl Wal {
    /// Create a new log file, refusing to overwrite an existing path.
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        Self::create_in(file)
    }

    /// Open an existing log file, dropping a torn final record if there is one.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Self::open_in(file)
    }
}

impl<L: LogIo> Wal<L> {
    /// Start a log in empty storage by writing and syncing the header.
    pub fn create_in(mut log: L) -> io::Result<Self> {
        if log.size()? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "log storage is not empty",
            ));
        }
        log.write_at(0, &Header::current().encode())?;
        log.sync()?;
        Ok(Self {
            log,
            end: HEADER_LEN as u64,
            last_lsn: 0,
            flushed_lsn: 0,
            discarded_tail_len: 0,
        })
    }

    /// Validate the header and every record, then position for appending.
    ///
    /// A torn final record is cut off and synced so new records follow the
    /// last whole one. Damage anywhere else fails with `InvalidData`.
    pub fn open_in(mut log: L) -> io::Result<Self> {
        let size = log.size()?;
        if size < HEADER_LEN as u64 {
            return Err(invalid_data("log is shorter than its header"));
        }
        let mut header = [0; HEADER_LEN];
        log.read_at(0, &mut header)?;
        Header::decode(&header)?;
        let found = scan(&read_body(&mut log, size)?)?;
        let end = HEADER_LEN as u64 + found.valid_len as u64;
        let discarded_tail_len = size - end;
        if discarded_tail_len > 0 {
            log.set_len(end)?;
        }
        log.sync()?;
        let last_lsn = found.records.len() as Lsn;
        Ok(Self {
            log,
            end,
            last_lsn,
            flushed_lsn: last_lsn,
            discarded_tail_len,
        })
    }

    /// Append one record and return its LSN. The record is not yet durable.
    pub fn append(&mut self, record: &Record) -> io::Result<Lsn> {
        let lsn = self.last_lsn + 1;
        let frame = encode_frame(lsn, record);
        if let Err(error) = self.log.write_at(self.end, &frame) {
            let _ = self.log.set_len(self.end);
            return Err(error);
        }
        self.end += frame.len() as u64;
        self.last_lsn = lsn;
        Ok(lsn)
    }

    /// Make every appended record durable.
    pub fn sync(&mut self) -> io::Result<()> {
        self.log.sync()?;
        self.flushed_lsn = self.last_lsn;
        Ok(())
    }

    /// LSN of the newest appended record, or zero for an empty log.
    pub fn last_lsn(&self) -> Lsn {
        self.last_lsn
    }

    /// Highest LSN known to be durable, or zero.
    pub fn flushed_lsn(&self) -> Lsn {
        self.flushed_lsn
    }

    /// Bytes of torn final record removed by the `open` that created this value.
    pub fn discarded_tail_len(&self) -> u64 {
        self.discarded_tail_len
    }

    /// Current size of the log in bytes, header included.
    pub fn byte_len(&self) -> u64 {
        self.end
    }

    /// Drop every record, keeping only the header, and sync.
    ///
    /// The next record gets LSN 1 again. Only call this once every page the
    /// log describes is durable in the database file, as a checkpoint does.
    pub fn reset(&mut self) -> io::Result<()> {
        self.log.set_len(HEADER_LEN as u64)?;
        self.log.sync()?;
        self.end = HEADER_LEN as u64;
        self.last_lsn = 0;
        self.flushed_lsn = 0;
        Ok(())
    }

    /// Read every record from the start of the log, checking each checksum.
    pub fn read_all(&mut self) -> io::Result<Vec<LogRecord>> {
        let body = read_body(&mut self.log, self.end)?;
        let found = scan(&body)?;
        if found.valid_len != body.len() {
            return Err(invalid_data("log changed since it was opened"));
        }
        Ok(found.records)
    }

    /// Give back the underlying storage.
    pub fn into_inner(self) -> L {
        self.log
    }
}

fn read_body<L: LogIo>(log: &mut L, size: u64) -> io::Result<Vec<u8>> {
    let mut body = vec![0; (size - HEADER_LEN as u64) as usize];
    log.read_at(HEADER_LEN as u64, &mut body)?;
    Ok(body)
}

fn invalid_input(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

/// Where data pages finally live. [`Pager`] is the real implementation.
pub trait PageStore {
    /// Number of data pages.
    fn page_count(&self) -> u64;
    fn read_page(&mut self, number: u64, page: &mut Page) -> io::Result<()>;
    fn write_page(&mut self, number: u64, page: &Page) -> io::Result<()>;
    fn sync(&mut self) -> io::Result<()>;
}

impl PageStore for Pager {
    fn page_count(&self) -> u64 {
        Pager::page_count(self)
    }

    fn read_page(&mut self, number: u64, page: &mut Page) -> io::Result<()> {
        Pager::read_page(self, number, page)
    }

    fn write_page(&mut self, number: u64, page: &Page) -> io::Result<()> {
        Pager::write_page(self, number, page)
    }

    fn sync(&mut self) -> io::Result<()> {
        Pager::sync(self)
    }
}

/// A page store whose writes are guarded by a write-ahead log.
///
/// Transactions are announced with [`WalPager::begin`] and finished with
/// [`WalPager::commit`] or [`WalPager::abort`]. Finishing a transaction syncs the
/// log, so a returned commit is durable.
pub struct WalPager<S: PageStore = Pager, L: LogIo = File> {
    store: S,
    wal: Wal<L>,
    active: BTreeSet<u64>,
    /// Latest logged image of each page that has not reached the store yet.
    unwritten: BTreeMap<u64, (Lsn, Box<Page>)>,
    /// Log size in bytes at which finishing a transaction checkpoints.
    checkpoint_threshold: Option<u64>,
}

impl<S: PageStore, L: LogIo> WalPager<S, L> {
    pub fn new(store: S, wal: Wal<L>) -> Self {
        Self {
            store,
            wal,
            active: BTreeSet::new(),
            unwritten: BTreeMap::new(),
            checkpoint_threshold: None,
        }
    }

    /// Log the start of a transaction. Transaction ids must be unique.
    pub fn begin(&mut self, tx_id: u64) -> io::Result<Lsn> {
        if self.active.contains(&tx_id) {
            return Err(invalid_input("transaction is already active"));
        }
        let lsn = self.wal.append(&Record::Begin { tx_id })?;
        self.active.insert(tx_id);
        Ok(lsn)
    }

    /// Log a commit and sync the log before returning.
    pub fn commit(&mut self, tx_id: u64) -> io::Result<Lsn> {
        self.finish(Record::Commit { tx_id })
    }

    /// Log an abort and sync the log before returning.
    ///
    /// Undoing the transaction's page writes is left to recovery.
    pub fn abort(&mut self, tx_id: u64) -> io::Result<Lsn> {
        self.finish(Record::Abort { tx_id })
    }

    fn finish(&mut self, record: Record) -> io::Result<Lsn> {
        if !self.active.contains(&record.tx_id()) {
            return Err(invalid_input("transaction is not active"));
        }
        let lsn = self.wal.append(&record)?;
        self.active.remove(&record.tx_id());
        self.wal.sync()?;
        let due = self
            .checkpoint_threshold
            .is_some_and(|limit| self.wal.byte_len() >= limit);
        if due && self.active.is_empty() {
            self.checkpoint()?;
        }
        Ok(lsn)
    }

    /// Copy every logged change into the store, sync it and trim the log.
    ///
    /// Committed changes are written, including ones whose page was never
    /// passed to `WalPager::write_page`, and changes of aborted
    /// transactions are undone. Afterwards the store alone holds every
    /// committed change and the log is back to its header, with LSNs
    /// starting from 1 again.
    ///
    /// Fails with `InvalidInput` while any transaction is active, because its
    /// undo images live only in the log.
    pub fn checkpoint(&mut self) -> io::Result<CheckpointReport> {
        if !self.active.is_empty() {
            return Err(invalid_input("a transaction is still active"));
        }
        let report = recovery::checkpoint(&mut self.store, &mut self.wal)?;
        self.unwritten.clear();
        Ok(report)
    }

    /// Checkpoint automatically once the log reaches `bytes`.
    ///
    /// The check runs after each `commit` or `abort` that leaves no
    /// transaction active. `None`, the default, turns it off. When an
    /// automatic checkpoint fails, `commit` or `abort` returns its error, but
    /// the transaction itself has already finished and its record is durable.
    pub fn set_checkpoint_threshold(&mut self, bytes: Option<u64>) {
        self.checkpoint_threshold = bytes;
    }

    /// The log size that triggers an automatic checkpoint, if any.
    pub fn checkpoint_threshold(&self) -> Option<u64> {
        self.checkpoint_threshold
    }

    /// Append a page change to the log and return its LSN.
    ///
    /// The change is not durable yet and the page is not written. Call
    /// [`WalPager::write_page`] with the same `after` bytes to apply it.
    pub fn log_page_write(
        &mut self,
        tx_id: u64,
        page_number: u64,
        before: &Page,
        after: &Page,
    ) -> io::Result<Lsn> {
        if !self.active.contains(&tx_id) {
            return Err(invalid_input("transaction is not active"));
        }
        if page_number >= self.store.page_count() {
            return Err(invalid_input("page number is outside the database"));
        }
        let lsn = self.wal.append(&Record::PageWrite {
            tx_id,
            page_number,
            before: Box::new(*before),
            after: Box::new(*after),
        })?;
        self.unwritten.insert(page_number, (lsn, Box::new(*after)));
        Ok(lsn)
    }

    /// Write a logged page change to the store.
    ///
    /// The page must match the latest change logged for `page_number`
    /// and not have been written since; anything else is rejected without
    /// touching the store. If the change's log record is not durable yet,
    /// the log is synced first, so the store never receives a page whose
    /// record could be lost.
    pub fn write_page(&mut self, page_number: u64, page: &Page) -> io::Result<()> {
        let lsn = match self.unwritten.get(&page_number) {
            None => return Err(invalid_input("page change is not in the log")),
            Some((_, logged)) if **logged != *page => {
                return Err(invalid_input("page differs from its logged change"));
            }
            Some((lsn, _)) => *lsn,
        };
        if self.wal.flushed_lsn() < lsn {
            self.wal.sync()?;
        }
        self.store.write_page(page_number, page)?;
        self.unwritten.remove(&page_number);
        Ok(())
    }

    /// Sync the page store. Pages written earlier become durable.
    pub fn sync_store(&mut self) -> io::Result<()> {
        self.store.sync()
    }

    /// Sync the log without finishing a transaction.
    pub fn sync_log(&mut self) -> io::Result<()> {
        self.wal.sync()
    }

    /// Highest LSN that is durable in the log.
    pub fn flushed_lsn(&self) -> Lsn {
        self.wal.flushed_lsn()
    }

    pub fn wal(&mut self) -> &mut Wal<L> {
        &mut self.wal
    }

    pub fn store(&mut self) -> &mut S {
        &mut self.store
    }

    pub fn into_parts(self) -> (S, Wal<L>) {
        (self.store, self.wal)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::{Path, PathBuf},
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let path =
                    std::env::temp_dir().join(format!("bedrock-wal-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create test directory: {error}"),
                }
            }
        }

        fn log(&self) -> PathBuf {
            self.0.join("test.wal")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn crc32_matches_published_check_values() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b"a"), 0xe8b7_be43);
    }

    #[test]
    fn crc32_changes_when_any_bit_changes() {
        let data: Vec<u8> = (0..64).collect();
        let base = crc32(&data);
        for bit in 0..data.len() * 8 {
            let mut flipped = data.clone();
            flipped[bit / 8] ^= 1 << (bit % 8);
            assert_ne!(crc32(&flipped), base);
        }
    }

    #[test]
    fn header_round_trips_and_has_a_fixed_layout() {
        let bytes = Header::current().encode();
        assert_eq!(&bytes[..16], b"BEDROCKW\x01\x00\x00\x00\x00\x10\x00\x00");
        assert!(bytes[16..28].iter().all(|&b| b == 0));
        assert_eq!(Header::decode(&bytes).unwrap(), Header::current());
    }

    #[test]
    fn header_rejects_every_damaged_field() {
        let valid = Header::current().encode();
        for field in [0, 8, 12, 20, 28] {
            let mut invalid = valid;
            invalid[field] ^= 0x80;
            assert_eq!(
                Header::decode(&invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidData,
                "field at byte {field}"
            );
        }
        for len in [0, HEADER_LEN - 1, HEADER_LEN + 1] {
            let mut invalid = valid.to_vec();
            invalid.resize(len, 0);
            assert!(Header::decode(&invalid).is_err());
        }
    }

    #[test]
    fn file_log_io_reads_writes_truncates_and_syncs() {
        let temp = TempDir::new();
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(temp.log())
            .unwrap();
        assert_eq!(LogIo::size(&mut file).unwrap(), 0);
        file.write_at(0, b"hello world").unwrap();
        file.write_at(6, b"there").unwrap();
        file.sync().unwrap();
        let mut buf = [0; 11];
        file.read_at(0, &mut buf).unwrap();
        assert_eq!(&buf, b"hello there");
        LogIo::set_len(&mut file, 5).unwrap();
        assert_eq!(LogIo::size(&mut file).unwrap(), 5);
        assert!(file.read_at(0, &mut buf).is_err());
    }

    fn sample_page(seed: u8) -> Box<Page> {
        Box::new(std::array::from_fn(|i| {
            (i as u8).wrapping_mul(seed).wrapping_add(seed)
        }))
    }

    #[test]
    fn records_round_trip_through_their_payload_encoding() {
        let records = [
            Record::Begin { tx_id: 7 },
            Record::PageWrite {
                tx_id: 7,
                page_number: u64::MAX,
                before: sample_page(3),
                after: sample_page(5),
            },
            Record::Commit { tx_id: u64::MAX },
            Record::Abort { tx_id: 0 },
        ];
        for record in records {
            let bytes = record.encode();
            assert!(bytes.len() <= PAGE_WRITE_LEN);
            assert_eq!(Record::decode(&bytes).unwrap(), record);
        }
    }

    #[test]
    fn payload_layout_is_stable() {
        let bytes = Record::Commit { tx_id: 0x0102 }.encode();
        assert_eq!(bytes, [3, 2, 1, 0, 0, 0, 0, 0, 0]);
        let write = Record::PageWrite {
            tx_id: 1,
            page_number: 2,
            before: Box::new([0xaa; PAGE_SIZE]),
            after: Box::new([0xbb; PAGE_SIZE]),
        }
        .encode();
        assert_eq!(write.len(), 17 + 2 * PAGE_SIZE);
        assert_eq!(
            &write[..17],
            [2, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0]
        );
        assert!(write[17..17 + PAGE_SIZE].iter().all(|&b| b == 0xaa));
        assert!(write[17 + PAGE_SIZE..].iter().all(|&b| b == 0xbb));
    }

    #[test]
    fn decode_rejects_malformed_payloads() {
        let write = Record::PageWrite {
            tx_id: 1,
            page_number: 2,
            before: sample_page(1),
            after: sample_page(2),
        }
        .encode();
        let mut unknown_kind = write.clone();
        unknown_kind[0] = 9;
        for bad in [
            Vec::new(),
            vec![0],
            vec![1, 0, 0],
            Record::Begin { tx_id: 1 }.encode()[..8].to_vec(),
            write[..write.len() - 1].to_vec(),
            [write.clone(), vec![0]].concat(),
            unknown_kind,
        ] {
            assert_eq!(
                Record::decode(&bad).unwrap_err().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn tx_id_reads_every_variant() {
        assert_eq!(Record::Begin { tx_id: 1 }.tx_id(), 1);
        assert_eq!(Record::Commit { tx_id: 2 }.tx_id(), 2);
        assert_eq!(Record::Abort { tx_id: 3 }.tx_id(), 3);
        let write = Record::PageWrite {
            tx_id: 4,
            page_number: 0,
            before: sample_page(1),
            after: sample_page(1),
        };
        assert_eq!(write.tx_id(), 4);
    }

    fn commit_batch(wal: &mut Wal, tx_id: u64, seed: u8) -> Vec<LogRecord> {
        let records = [
            Record::Begin { tx_id },
            Record::PageWrite {
                tx_id,
                page_number: u64::from(seed),
                before: sample_page(seed),
                after: sample_page(seed.wrapping_add(1)),
            },
            Record::Commit { tx_id },
        ];
        records
            .into_iter()
            .map(|record| LogRecord {
                lsn: wal.append(&record).unwrap(),
                record,
            })
            .collect()
    }

    #[test]
    fn new_log_holds_only_its_header_and_reopens_empty() {
        let temp = TempDir::new();
        let path = temp.log();
        let mut wal = Wal::create(&path).unwrap();
        assert_eq!((wal.last_lsn(), wal.flushed_lsn()), (0, 0));
        assert!(wal.read_all().unwrap().is_empty());
        drop(wal);
        assert_eq!(fs::read(&path).unwrap(), Header::current().encode());
        let mut reopened = Wal::open(&path).unwrap();
        assert!(reopened.read_all().unwrap().is_empty());
        assert_eq!(reopened.discarded_tail_len(), 0);
        assert_eq!(
            Wal::create(&path).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn open_does_not_create_a_missing_file() {
        let temp = TempDir::new();
        assert_eq!(
            Wal::open(temp.log()).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!temp.log().exists());
    }

    #[test]
    fn records_keep_exact_bytes_and_lsns_across_reopen() {
        let temp = TempDir::new();
        let path = temp.log();
        let mut expected = Vec::new();
        {
            let mut wal = Wal::create(&path).unwrap();
            expected.extend(commit_batch(&mut wal, 1, 10));
            expected.extend(commit_batch(&mut wal, 2, 40));
            wal.sync().unwrap();
        }
        let lsns: Vec<Lsn> = expected.iter().map(|r| r.lsn).collect();
        assert_eq!(lsns, [1, 2, 3, 4, 5, 6]);
        let mut wal = Wal::open(&path).unwrap();
        assert_eq!(wal.read_all().unwrap(), expected);
        assert_eq!((wal.last_lsn(), wal.flushed_lsn()), (6, 6));
        assert_eq!(wal.append(&Record::Abort { tx_id: 3 }).unwrap(), 7);
        assert_eq!(wal.read_all().unwrap().len(), 7);
    }

    #[test]
    fn flushed_lsn_only_moves_on_sync() {
        let temp = TempDir::new();
        let mut wal = Wal::create(temp.log()).unwrap();
        wal.append(&Record::Begin { tx_id: 1 }).unwrap();
        wal.append(&Record::Abort { tx_id: 1 }).unwrap();
        assert_eq!((wal.last_lsn(), wal.flushed_lsn()), (2, 0));
        wal.sync().unwrap();
        assert_eq!((wal.last_lsn(), wal.flushed_lsn()), (2, 2));
    }

    #[test]
    fn reset_keeps_the_header_and_restarts_lsns() {
        let temp = TempDir::new();
        let mut wal = Wal::create(temp.log()).unwrap();
        commit_batch(&mut wal, 1, 3);
        wal.sync().unwrap();
        assert!(wal.byte_len() > HEADER_LEN as u64);
        wal.reset().unwrap();
        assert_eq!(wal.byte_len(), HEADER_LEN as u64);
        assert_eq!((wal.last_lsn(), wal.flushed_lsn()), (0, 0));
        assert_eq!(fs::metadata(temp.log()).unwrap().len(), HEADER_LEN as u64);
        assert!(wal.read_all().unwrap().is_empty());
        let lsn = wal.append(&Record::Begin { tx_id: 9 }).unwrap();
        assert_eq!(lsn, 1);
        wal.sync().unwrap();
        drop(wal);
        let mut reopened = Wal::open(temp.log()).unwrap();
        let records = reopened.read_all().unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record, Record::Begin { tx_id: 9 });
    }

    #[test]
    fn open_rejects_a_missing_or_damaged_header() {
        let temp = TempDir::new();
        let path = temp.log();
        drop(Wal::create(&path).unwrap());
        let valid = fs::read(&path).unwrap();
        for field in [0, 8, 12, 28] {
            let mut invalid = valid.clone();
            invalid[field] ^= 0x80;
            fs::write(&path, &invalid).unwrap();
            assert_eq!(
                Wal::open(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
        fs::write(&path, &valid[..HEADER_LEN - 1]).unwrap();
        assert_eq!(
            Wal::open(&path).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    fn two_batches(path: &Path) -> (Vec<LogRecord>, Vec<u8>, usize) {
        let mut wal = Wal::create(path).unwrap();
        let first = commit_batch(&mut wal, 1, 10);
        wal.sync().unwrap();
        let before_last = fs::read(path).unwrap().len();
        let last = LogRecord {
            lsn: wal.append(&Record::Abort { tx_id: 2 }).unwrap(),
            record: Record::Abort { tx_id: 2 },
        };
        wal.sync().unwrap();
        let mut all = first;
        all.push(last);
        (all, fs::read(path).unwrap(), before_last)
    }

    #[test]
    fn every_truncated_tail_is_dropped_and_the_log_keeps_working() {
        let temp = TempDir::new();
        let path = temp.log();
        let (all, bytes, before_last) = two_batches(&path);
        for cut in before_last..bytes.len() {
            fs::write(&path, &bytes[..cut]).unwrap();
            let mut wal = Wal::open(&path).unwrap();
            assert_eq!(wal.discarded_tail_len(), (cut - before_last) as u64);
            assert_eq!(wal.read_all().unwrap(), all[..3]);
            assert_eq!(fs::read(&path).unwrap().len(), before_last);
            assert_eq!(wal.append(&Record::Abort { tx_id: 2 }).unwrap(), 4);
            wal.sync().unwrap();
            drop(wal);
            assert_eq!(Wal::open(&path).unwrap().read_all().unwrap(), all);
        }
    }

    #[test]
    fn a_damaged_final_record_counts_as_a_torn_write() {
        let temp = TempDir::new();
        let path = temp.log();
        let (all, bytes, before_last) = two_batches(&path);
        for offset in [
            before_last,
            before_last + 5,
            before_last + 12,
            bytes.len() - 1,
        ] {
            let mut damaged = bytes.clone();
            damaged[offset] ^= 0x01;
            fs::write(&path, &damaged).unwrap();
            let mut wal = Wal::open(&path).unwrap();
            assert_eq!(wal.read_all().unwrap(), all[..3], "byte {offset}");
            assert_eq!(wal.discarded_tail_len(), (bytes.len() - before_last) as u64);
        }
    }

    #[test]
    fn zero_filled_tail_is_dropped() {
        let temp = TempDir::new();
        let path = temp.log();
        let (all, mut bytes, _) = two_batches(&path);
        bytes.extend_from_slice(&[0; 100]);
        fs::write(&path, &bytes).unwrap();
        let mut wal = Wal::open(&path).unwrap();
        assert_eq!(wal.read_all().unwrap(), all);
        assert_eq!(wal.discarded_tail_len(), 100);
    }

    #[test]
    fn damage_before_the_tail_is_reported_not_skipped() {
        let temp = TempDir::new();
        let path = temp.log();
        let (_, bytes, _) = two_batches(&path);
        for offset in [HEADER_LEN, HEADER_LEN + 4, HEADER_LEN + 8, HEADER_LEN + 20] {
            let mut damaged = bytes.clone();
            damaged[offset] ^= 0x40;
            fs::write(&path, &damaged).unwrap();
            assert_eq!(
                Wal::open(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData,
                "byte {offset}"
            );
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
    }

    #[test]
    fn skipped_lsns_are_corruption() {
        let temp = TempDir::new();
        let path = temp.log();
        let mut bytes = Header::current().encode().to_vec();
        bytes.extend(encode_frame(1, &Record::Begin { tx_id: 1 }));
        bytes.extend(encode_frame(3, &Record::Commit { tx_id: 1 }));
        bytes.extend(encode_frame(4, &Record::Begin { tx_id: 2 }));
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            Wal::open(&path).err().unwrap().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn read_all_notices_damage_done_after_open() {
        let temp = TempDir::new();
        let path = temp.log();
        let mut wal = Wal::create(&path).unwrap();
        commit_batch(&mut wal, 1, 10);
        wal.sync().unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[HEADER_LEN + 30] ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        assert_eq!(
            wal.read_all().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[test]
    fn transactions_log_begin_commit_and_abort_with_a_synced_log() {
        let temp = TempDir::new();
        let pager = Pager::create(temp.0.join("test.db")).unwrap();
        let mut db = WalPager::new(pager, Wal::create(temp.log()).unwrap());
        assert_eq!(db.begin(1).unwrap(), 1);
        assert_eq!(db.begin(2).unwrap(), 2);
        assert_eq!(db.flushed_lsn(), 0);
        assert_eq!(db.commit(1).unwrap(), 3);
        assert_eq!(db.flushed_lsn(), 3);
        assert_eq!(db.abort(2).unwrap(), 4);
        assert_eq!(db.flushed_lsn(), 4);
        let kinds: Vec<Record> = db
            .wal()
            .read_all()
            .unwrap()
            .into_iter()
            .map(|r| r.record)
            .collect();
        assert_eq!(
            kinds,
            [
                Record::Begin { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                Record::Commit { tx_id: 1 },
                Record::Abort { tx_id: 2 },
            ]
        );
    }

    #[test]
    fn transaction_ids_are_checked_without_logging_mistakes() {
        let temp = TempDir::new();
        let pager = Pager::create(temp.0.join("test.db")).unwrap();
        let mut db = WalPager::new(pager, Wal::create(temp.log()).unwrap());
        db.begin(1).unwrap();
        assert_eq!(db.begin(1).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert_eq!(
            db.commit(9).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(db.abort(9).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        db.commit(1).unwrap();
        assert_eq!(
            db.commit(1).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(db.wal().read_all().unwrap().len(), 2);
    }

    fn open_db(temp: &TempDir, pages: u8) -> WalPager {
        let mut pager = Pager::create(temp.0.join("test.db")).unwrap();
        for seed in 0..pages {
            pager.append_page(&sample_page(seed)).unwrap();
        }
        WalPager::new(pager, Wal::create(temp.log()).unwrap())
    }

    #[test]
    fn logged_page_write_reaches_the_file_after_its_record_is_durable() {
        let temp = TempDir::new();
        let mut db = open_db(&temp, 2);
        let before = *sample_page(1);
        let after = *sample_page(77);
        db.begin(1).unwrap();
        let lsn = db.log_page_write(1, 1, &before, &after).unwrap();
        assert_eq!(db.flushed_lsn(), 0);
        db.write_page(1, &after).unwrap();
        assert!(db.flushed_lsn() >= lsn);
        db.commit(1).unwrap();
        db.sync_store().unwrap();
        let (pager, mut wal) = db.into_parts();
        let mut page = [0; PAGE_SIZE];
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, after);
        assert_eq!(
            wal.read_all().unwrap()[1],
            LogRecord {
                lsn,
                record: Record::PageWrite {
                    tx_id: 1,
                    page_number: 1,
                    before: Box::new(before),
                    after: Box::new(after),
                },
            }
        );
    }

    #[test]
    fn unlogged_or_different_pages_are_rejected_and_the_file_is_untouched() {
        let temp = TempDir::new();
        let mut db = open_db(&temp, 2);
        let original = *sample_page(0);
        db.begin(1).unwrap();
        assert_eq!(
            db.write_page(0, &[9; PAGE_SIZE]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        db.log_page_write(1, 0, &original, &[5; PAGE_SIZE]).unwrap();
        assert_eq!(
            db.write_page(0, &[6; PAGE_SIZE]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(
            db.write_page(1, &[5; PAGE_SIZE]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        let mut page = [0; PAGE_SIZE];
        db.store().read_page(0, &mut page).unwrap();
        assert_eq!(page, original);
        db.write_page(0, &[5; PAGE_SIZE]).unwrap();
        assert_eq!(
            db.write_page(0, &[5; PAGE_SIZE]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput,
            "a page needs a fresh log record for every write"
        );
    }

    #[test]
    fn page_changes_need_an_active_transaction_and_a_real_page() {
        let temp = TempDir::new();
        let mut db = open_db(&temp, 1);
        let page = [1; PAGE_SIZE];
        assert!(db.log_page_write(1, 0, &page, &page).is_err());
        db.begin(1).unwrap();
        assert!(db.log_page_write(1, 1, &page, &page).is_err());
        assert!(db.log_page_write(1, u64::MAX, &page, &page).is_err());
        assert_eq!(db.wal().read_all().unwrap().len(), 1);
    }

    #[test]
    fn checkpoint_writes_logged_pages_and_trims_the_log() {
        let temp = TempDir::new();
        let mut wp = open_db(&temp, 2);
        wp.begin(1).unwrap();
        wp.log_page_write(1, 0, &[0; PAGE_SIZE], &sample_page(4))
            .unwrap();
        wp.commit(1).unwrap();
        assert!(wp.wal().byte_len() > HEADER_LEN as u64);
        let report = wp.checkpoint().unwrap();
        assert_eq!(report.pages_redone, 1);
        assert_eq!(report.log_bytes_after, HEADER_LEN as u64);
        assert_eq!(fs::metadata(temp.log()).unwrap().len(), HEADER_LEN as u64);
        let mut page = [0; PAGE_SIZE];
        wp.store().read_page(0, &mut page).unwrap();
        assert_eq!(page, *sample_page(4));
        let error = wp.write_page(0, &sample_page(4)).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    #[test]
    fn checkpoint_waits_for_active_transactions() {
        let temp = TempDir::new();
        let mut wp = open_db(&temp, 1);
        wp.begin(1).unwrap();
        let before = wp.wal().byte_len();
        let error = wp.checkpoint().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(wp.wal().byte_len(), before);
        wp.abort(1).unwrap();
        wp.checkpoint().unwrap();
        assert_eq!(wp.wal().byte_len(), HEADER_LEN as u64);
    }

    #[test]
    fn threshold_checkpoints_once_the_log_is_big_enough() {
        let temp = TempDir::new();
        let mut wp = open_db(&temp, 2);
        let limit = 3 * PAGE_WRITE_LEN as u64;
        wp.set_checkpoint_threshold(Some(limit));
        assert_eq!(wp.checkpoint_threshold(), Some(limit));
        let mut current = *sample_page(1);
        let mut checkpoints = 0;
        for tx_id in 1..=10 {
            let next = *sample_page(tx_id as u8 + 10);
            wp.begin(tx_id).unwrap();
            wp.log_page_write(tx_id, 1, &current, &next).unwrap();
            let size = wp.wal().byte_len();
            wp.commit(tx_id).unwrap();
            if wp.wal().byte_len() < size {
                checkpoints += 1;
            }
            assert!(wp.wal().byte_len() < limit);
            current = next;
        }
        assert!(checkpoints >= 2);
        wp.checkpoint().unwrap();
        let mut page = [0; PAGE_SIZE];
        wp.store().read_page(1, &mut page).unwrap();
        assert_eq!(page, current);
    }
}
