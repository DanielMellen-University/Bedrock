//! Uncached file storage for fixed-size database pages.

use std::{
    fs::{File, OpenOptions},
    io::{self, Write},
    path::Path,
};

pub const PAGE_SIZE: usize = 4096;
const MAGIC: &[u8; 8] = b"BEDROCK\0";
const VERSION: u32 = 1;

pub struct Pager {
    file: File,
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
        Ok(Self { file })
    }

    /// Write pending file data and metadata to durable storage.
    pub fn sync(&self) -> io::Result<()> {
        self.file.sync_all()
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
