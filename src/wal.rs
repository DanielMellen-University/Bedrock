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
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
};

use crate::pager::PAGE_SIZE;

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
        if stored != crc32(&bytes[..HEADER_CRC_AT])
            || bytes[16..HEADER_CRC_AT].iter().any(|&b| b != 0)
        {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        path::PathBuf,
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
}
