//! Uncached file storage for fixed-size database pages.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::{Arc, Mutex},
};

use crate::mvcc::VersionStore;

pub const PAGE_SIZE: usize = 4096;
const MAGIC: &[u8; 8] = b"BEDROCK\0";
const VERSION: u32 = 1;

/// Anything pages can be read from through a shared reference: the pager
/// itself, or a snapshot that sees the pages as they were at some commit.
pub trait PageSource {
    /// Number of data pages this source can read.
    fn page_count(&self) -> u64;

    /// Read an existing page by its zero-based number.
    fn read_page(&self, number: u64, page: &mut [u8; PAGE_SIZE]) -> io::Result<()>;
}

pub struct Pager {
    // Behind a mutex so pages can be read through a shared reference:
    // many readers may hold the pager at once, writes still need `&mut`.
    file: Mutex<File>,
    page_count: u64,
    // When set, every overwrite first saves the page's committed image here
    // so open snapshots keep reading it.
    versions: Option<Arc<VersionStore>>,
}

impl Pager {
    /// Create a new file, refusing to overwrite an existing path.
    pub fn create(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        let mut header = [0; PAGE_SIZE];
        header[..8].copy_from_slice(MAGIC);
        header[8..12].copy_from_slice(&VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&(PAGE_SIZE as u32).to_le_bytes());
        file.write_all(&header)?;
        Ok(Self {
            file: Mutex::new(file),
            page_count: 0,
            versions: None,
        })
    }

    /// Open an existing database file without creating or changing it.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut file = OpenOptions::new().read(true).write(true).open(path)?;
        let len = file.metadata()?.len();
        if len < PAGE_SIZE as u64 || !len.is_multiple_of(PAGE_SIZE as u64) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid database file length",
            ));
        }
        let mut header = [0; PAGE_SIZE];
        file.read_exact(&mut header)?;
        if &header[..8] != MAGIC {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid database magic",
            ));
        }
        if header[8..12] != VERSION.to_le_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported database version",
            ));
        }
        if header[12..16] != (PAGE_SIZE as u32).to_le_bytes() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported database page size",
            ));
        }
        Ok(Self {
            file: Mutex::new(file),
            page_count: len / PAGE_SIZE as u64 - 1,
            versions: None,
        })
    }

    /// Number of data pages; the file header does not have a page number.
    pub fn page_count(&self) -> u64 {
        self.page_count
    }

    /// Read an existing page by its zero-based number. Takes a shared
    /// reference so concurrent readers can read pages at the same time.
    pub fn read_page(&self, number: u64, page: &mut [u8; PAGE_SIZE]) -> io::Result<()> {
        let offset = self.existing_offset(number)?;
        let mut file = self
            .file
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(page)
    }

    /// Overwrite an existing page without extending the file. With a
    /// version store attached, the page's committed image is saved first.
    pub fn write_page(&mut self, number: u64, page: &[u8; PAGE_SIZE]) -> io::Result<()> {
        let offset = self.existing_offset(number)?;
        let file = self
            .file
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(versions) = &self.versions else {
            return write_at(file, offset, page);
        };
        versions.replace_page(number, |save| {
            let mut old = None;
            if save {
                let mut image = Box::new([0; PAGE_SIZE]);
                if let Err(error) = file
                    .seek(SeekFrom::Start(offset))
                    .and_then(|_| file.read_exact(&mut image[..]))
                {
                    return (None, Err(error));
                }
                old = Some(image);
            }
            (old, write_at(file, offset, page))
        })
    }

    /// Attach a version store, or detach it with `None`.
    pub fn set_versions(&mut self, versions: Option<Arc<VersionStore>>) {
        self.versions = versions;
    }

    /// Undo the open write of the attached version store: put back every
    /// page image it saved, drop pages from `page_count` on and sync. Does
    /// nothing without a store.
    pub fn rollback(&mut self, page_count: u64) -> io::Result<()> {
        let Some(versions) = self.versions.clone() else {
            return Ok(());
        };
        versions.rollback(|images| {
            for (&number, image) in images {
                let offset = self.existing_offset(number)?;
                write_at(
                    self.file
                        .get_mut()
                        .unwrap_or_else(|poison| poison.into_inner()),
                    offset,
                    image,
                )?;
            }
            self.truncate(page_count)?;
            self.sync()
        })
    }

    /// Append one full page and return its zero-based page number.
    pub fn append_page(&mut self, page: &[u8; PAGE_SIZE]) -> io::Result<u64> {
        let number = self.page_count;
        let offset = page_offset(number)?;
        let file = self
            .file
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner());
        file.seek(SeekFrom::Start(offset))?;
        file.write_all(page)?;
        self.page_count += 1;
        Ok(number)
    }

    /// Drop every page from `page_count` on, shrinking the file. Used to
    /// throw away pages a rolled back transaction appended. Asking for more
    /// pages than the file holds is an error.
    pub fn truncate(&mut self, page_count: u64) -> io::Result<()> {
        if page_count > self.page_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "cannot truncate to more pages than the file holds",
            ));
        }
        let len = page_offset(page_count)?;
        self.file
            .get_mut()
            .unwrap_or_else(|poison| poison.into_inner())
            .set_len(len)?;
        self.page_count = page_count;
        Ok(())
    }

    fn existing_offset(&self, number: u64) -> io::Result<u64> {
        if number >= self.page_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page number is outside the database",
            ));
        }
        page_offset(number)
    }

    /// Write pending file data and metadata to durable storage.
    pub fn sync(&self) -> io::Result<()> {
        self.file
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .sync_all()
    }
}

impl PageSource for Pager {
    fn page_count(&self) -> u64 {
        Pager::page_count(self)
    }

    fn read_page(&self, number: u64, page: &mut [u8; PAGE_SIZE]) -> io::Result<()> {
        Pager::read_page(self, number, page)
    }
}

fn write_at(file: &mut File, offset: u64, page: &[u8; PAGE_SIZE]) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(page)
}

/// Where page `number` starts in the file.
pub(crate) fn page_offset(number: u64) -> io::Result<u64> {
    number
        .checked_add(2)
        .and_then(|end_page| end_page.checked_mul(PAGE_SIZE as u64))
        .map(|end| end - PAGE_SIZE as u64)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "page offset overflows"))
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
                    std::env::temp_dir().join(format!("bedrock-pager-{}-{id}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("cannot create test directory: {error}"),
                }
            }
        }

        fn db(&self) -> PathBuf {
            self.0.join("test.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn writes_save_committed_images_for_snapshots_and_roll_back() {
        use crate::mvcc::{Head, VersionStore};

        let temp = TempDir::new();
        let mut pager = Pager::create(temp.db()).unwrap();
        for byte in 0..3u8 {
            pager.append_page(&[byte; PAGE_SIZE]).unwrap();
        }
        let store = Arc::new(VersionStore::new(Head {
            catalog: crate::catalog::Catalog::new(),
            page_count: 3,
        }));
        pager.set_versions(Some(Arc::clone(&store)));
        let (ts, _) = store.begin();
        let as_of = |pager: &Pager, number: u64| {
            let mut page = [0; PAGE_SIZE];
            store
                .read_page(number, ts, &mut page, |out| pager.read_page(number, out))
                .unwrap();
            page[0]
        };
        pager.write_page(1, &[11; PAGE_SIZE]).unwrap();
        pager.write_page(1, &[12; PAGE_SIZE]).unwrap();
        let added = pager.append_page(&[13; PAGE_SIZE]).unwrap();
        pager.write_page(added, &[14; PAGE_SIZE]).unwrap();
        assert_eq!(store.saved_images(), 1, "only page 1 was committed");
        assert_eq!(as_of(&pager, 1), 1);
        let mut page = [0; PAGE_SIZE];
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page[0], 12, "the writer reads its own change");

        pager.rollback(3).unwrap();
        assert_eq!(pager.page_count(), 3);
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, [1; PAGE_SIZE]);
        assert_eq!(store.saved_images(), 0);
        store.end(ts);
    }

    #[test]
    fn truncate_drops_trailing_pages_and_survives_reopen() {
        let temp = TempDir::new();
        let mut pager = Pager::create(temp.db()).unwrap();
        for byte in 0..4u8 {
            pager.append_page(&[byte; PAGE_SIZE]).unwrap();
        }
        pager.truncate(2).unwrap();
        assert_eq!(pager.page_count(), 2);
        let mut page = [0; PAGE_SIZE];
        assert!(pager.read_page(2, &mut page).is_err());
        assert!(pager.truncate(3).is_err());
        assert_eq!(pager.append_page(&[9; PAGE_SIZE]).unwrap(), 2);
        pager.sync().unwrap();
        drop(pager);
        let pager = Pager::open(temp.db()).unwrap();
        assert_eq!(pager.page_count(), 3);
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, [1; PAGE_SIZE]);
        pager.read_page(2, &mut page).unwrap();
        assert_eq!(page, [9; PAGE_SIZE]);
    }

    #[test]
    fn page_bytes_survive_close_and_reopen() {
        let temp = TempDir::new();
        let path = temp.db();
        let first = std::array::from_fn(|i| (i as u8).wrapping_mul(29));
        let second = std::array::from_fn(|i| ((i / 16) as u8) ^ 0xa7);
        {
            let mut pager = Pager::create(&path).unwrap();
            let first_number = pager.append_page(&[0; PAGE_SIZE]).unwrap();
            assert_eq!(pager.append_page(&second).unwrap(), 1);
            pager.write_page(first_number, &first).unwrap();
            pager.sync().unwrap();
        }
        let mut reopened = Pager::open(&path).unwrap();
        assert_eq!(reopened.page_count(), 2);
        let mut output = [0; PAGE_SIZE];
        reopened.read_page(1, &mut output).unwrap();
        assert_eq!(output, second);
        reopened.read_page(0, &mut output).unwrap();
        assert_eq!(output, first);
        assert_eq!(reopened.append_page(&[0; PAGE_SIZE]).unwrap(), 2);
    }

    #[test]
    fn rejects_damaged_and_unsupported_files_on_open() {
        let temp = TempDir::new();
        let path = temp.db();
        drop(Pager::create(&path).unwrap());
        let valid = fs::read(&path).unwrap();
        for field in [0, 8, 12] {
            let mut invalid = valid.clone();
            invalid[field] ^= 0x80;
            fs::write(&path, &invalid).unwrap();
            assert_eq!(
                Pager::open(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
            assert_eq!(fs::read(&path).unwrap(), invalid);
        }
        for len in [0, PAGE_SIZE - 1, PAGE_SIZE + 1] {
            let mut invalid = valid.clone();
            invalid.resize(len, 0);
            fs::write(&path, invalid).unwrap();
            assert_eq!(
                Pager::open(&path).err().unwrap().kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn rejects_missing_pages_without_mutating_the_file_or_buffer() {
        let temp = TempDir::new();
        let path = temp.db();
        let mut pager = Pager::create(&path).unwrap();
        pager.append_page(&[0xe8; PAGE_SIZE]).unwrap();
        let before = fs::read(path).unwrap();
        let mut output = [0x39; PAGE_SIZE];
        for index in [1, u64::MAX] {
            assert_eq!(
                pager.read_page(index, &mut output).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            assert_eq!(
                pager.write_page(index, &[0; PAGE_SIZE]).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert_eq!(output, [0x39; PAGE_SIZE]);
        assert_eq!(pager.page_count(), 1);
        assert_eq!(fs::read(temp.db()).unwrap(), before);
        assert!(page_offset(u64::MAX / PAGE_SIZE as u64).is_err());
    }

    #[test]
    fn appends_sequential_pages_starting_at_zero() {
        let temp = TempDir::new();
        let mut pager = Pager::create(temp.db()).unwrap();
        assert_eq!(pager.append_page(&[3; PAGE_SIZE]).unwrap(), 0);
        assert_eq!(pager.append_page(&[7; PAGE_SIZE]).unwrap(), 1);
        assert_eq!(pager.page_count(), 2);
        let mut page = [0; PAGE_SIZE];
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, [7; PAGE_SIZE]);
    }

    #[test]
    fn overwrites_the_requested_page_without_touching_its_neighbor() {
        let temp = TempDir::new();
        let path = temp.db();
        let mut pager = Pager::create(&path).unwrap();
        pager
            .file
            .get_mut()
            .unwrap()
            .write_all(&[0x1a; PAGE_SIZE])
            .unwrap();
        pager
            .file
            .get_mut()
            .unwrap()
            .write_all(&[0xcb; PAGE_SIZE])
            .unwrap();
        drop(pager);
        let mut pager = Pager::open(&path).unwrap();
        pager.write_page(0, &[0xd8; PAGE_SIZE]).unwrap();
        let mut page = [0; PAGE_SIZE];
        pager.read_page(0, &mut page).unwrap();
        assert_eq!(page, [0xd8; PAGE_SIZE]);
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, [0xcb; PAGE_SIZE]);
        assert_eq!(fs::metadata(path).unwrap().len(), (PAGE_SIZE * 3) as u64);
    }

    #[test]
    fn reads_numbered_data_pages_after_the_header() {
        let temp = TempDir::new();
        let path = temp.db();
        let mut pager = Pager::create(&path).unwrap();
        pager
            .file
            .get_mut()
            .unwrap()
            .write_all(&[0x1a; PAGE_SIZE])
            .unwrap();
        pager
            .file
            .get_mut()
            .unwrap()
            .write_all(&[0xcb; PAGE_SIZE])
            .unwrap();
        drop(pager);
        let pager = Pager::open(path).unwrap();
        let mut page = [0; PAGE_SIZE];
        pager.read_page(1, &mut page).unwrap();
        assert_eq!(page, [0xcb; PAGE_SIZE]);
        pager.read_page(0, &mut page).unwrap();
        assert_eq!(page, [0x1a; PAGE_SIZE]);
    }

    #[test]
    fn open_accepts_an_existing_header_but_does_not_create_a_file() {
        let temp = TempDir::new();
        let path = temp.db();
        assert_eq!(
            Pager::open(&path).err().unwrap().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!path.exists());
        drop(Pager::create(&path).unwrap());
        assert_eq!(Pager::open(&path).unwrap().page_count(), 0);
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len((PAGE_SIZE * 4) as u64).unwrap();
        assert_eq!(Pager::open(&path).unwrap().page_count(), 3);
    }

    #[test]
    fn create_writes_the_header_and_will_not_overwrite() {
        let temp = TempDir::new();
        let path = temp.db();
        let pager = Pager::create(&path).unwrap();
        pager.sync().unwrap();
        assert_eq!(
            Pager::create(&path).err().unwrap().kind(),
            io::ErrorKind::AlreadyExists
        );
        let bytes = fs::read(path).unwrap();
        assert_eq!(bytes.len(), PAGE_SIZE);
        assert_eq!(&bytes[..16], b"BEDROCK\0\x01\x00\x00\x00\x00\x10\x00\x00");
        assert!(bytes[16..].iter().all(|&b| b == 0));
    }
}
