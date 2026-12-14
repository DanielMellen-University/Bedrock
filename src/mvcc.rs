//! Multi-version concurrency control: snapshot reads that never wait for the
//! writer, and a writer that never waits for readers.
//!
//! Bedrock keeps versions at page granularity. Every commit gets the next
//! commit timestamp. When the writer is about to overwrite a page that the
//! last commit could see, the page's current image is saved in a
//! [`VersionStore`] first. A snapshot remembers the timestamp it began at and
//! reads each page as it was then: from the oldest saved image that was
//! replaced after its timestamp, or from the file when no newer commit has
//! touched the page. Because table pages, index B-tree pages and the catalog
//! are all versioned the same way, a snapshot sees every row version, index
//! entry and table definition exactly as of its commit, and joins, indexed
//! lookups and aggregates all read one consistent state.
//!
//! Saved images live in memory only. An image is dropped as soon as no open
//! snapshot can read it, so with no snapshots open the store is empty.

use std::{
    collections::{BTreeMap, HashMap},
    io,
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use crate::{catalog::Catalog, pager::PAGE_SIZE};

/// One page image.
pub type Page = [u8; PAGE_SIZE];

/// A commit timestamp. Commit `n` is the `n`th commit since the database was
/// opened; timestamp 0 is the state the file was opened with.
pub type Timestamp = u64;

/// What a snapshot needs besides pages: the table definitions and how many
/// pages the file held at its commit.
#[derive(Debug, Clone, Default)]
pub struct Head {
    pub catalog: Catalog,
    pub page_count: u64,
}

#[derive(Debug)]
struct Inner {
    committed: Timestamp,
    head: Arc<Head>,
    /// Open snapshots by timestamp, with how many share each one.
    active: BTreeMap<Timestamp, usize>,
    /// Saved images of committed pages, by page number, each with the
    /// timestamp of the commit that replaced it, oldest first.
    images: HashMap<u64, Vec<(Timestamp, Box<Page>)>>,
    /// Images of pages the open write changed, as the last commit left them.
    pending: HashMap<u64, Box<Page>>,
}

impl Inner {
    /// The saved image a snapshot at `ts` reads for this page, if the file
    /// no longer holds what it saw: the oldest image replaced after `ts`,
    /// or else the image the open write saved.
    fn image_for(&self, number: u64, ts: Timestamp) -> Option<&Page> {
        if let Some(versions) = self.images.get(&number) {
            let first_newer = versions.partition_point(|(replaced, _)| *replaced <= ts);
            if let Some((_, image)) = versions.get(first_newer) {
                return Some(image);
            }
        }
        self.pending.get(&number).map(|image| &**image)
    }

    /// Drop every saved image no open snapshot reads. A snapshot at `ts`
    /// reads only the oldest image of a page replaced after `ts`, so that is
    /// the one image per page and snapshot that is kept. Images the open
    /// write saved are kept too, for rollback.
    fn collect(&mut self) {
        let active: Vec<Timestamp> = self.active.keys().copied().collect();
        self.images.retain(|_, versions| {
            let mut keep = vec![false; versions.len()];
            for &ts in &active {
                let first_newer = versions.partition_point(|(replaced, _)| *replaced <= ts);
                if let Some(slot) = keep.get_mut(first_newer) {
                    *slot = true;
                }
            }
            let mut kept = keep.into_iter();
            versions.retain(|_| kept.next().unwrap_or(false));
            !versions.is_empty()
        });
    }
}

/// The shared state of one database's versions: the last commit, the open
/// snapshots and the saved page images they need.
#[derive(Debug)]
pub struct VersionStore {
    inner: RwLock<Inner>,
}

impl VersionStore {
    /// A store whose last commit is the state described by `head`.
    pub fn new(head: Head) -> VersionStore {
        VersionStore {
            inner: RwLock::new(Inner {
                committed: 0,
                head: Arc::new(head),
                active: BTreeMap::new(),
                images: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The timestamp of the last commit.
    pub fn committed(&self) -> Timestamp {
        self.read().committed
    }

    /// Register a snapshot of the last commit and return its timestamp and
    /// head. Pair every call with [`VersionStore::end`].
    pub fn begin(&self) -> (Timestamp, Arc<Head>) {
        let mut inner = self.write();
        let ts = inner.committed;
        *inner.active.entry(ts).or_insert(0) += 1;
        (ts, Arc::clone(&inner.head))
    }

    /// Unregister a snapshot taken by [`VersionStore::begin`].
    pub fn end(&self, ts: Timestamp) {
        let mut inner = self.write();
        if let Some(count) = inner.active.get_mut(&ts) {
            *count -= 1;
            if *count == 0 {
                inner.active.remove(&ts);
                inner.collect();
            }
        }
    }

    /// The timestamp of the oldest open snapshot, if any is open.
    pub fn oldest_snapshot(&self) -> Option<Timestamp> {
        self.read().active.keys().next().copied()
    }

    /// How many snapshots are open.
    pub fn open_snapshots(&self) -> usize {
        self.read().active.values().sum()
    }

    /// Record a commit whose result is `head` and return its timestamp. The
    /// images the write saved become versions replaced at that timestamp.
    pub fn commit(&self, head: Head) -> Timestamp {
        let mut inner = self.write();
        inner.committed += 1;
        let ts = inner.committed;
        inner.head = Arc::new(head);
        for (number, image) in std::mem::take(&mut inner.pending) {
            inner.images.entry(number).or_default().push((ts, image));
        }
        inner.collect();
        ts
    }

    /// Overwrite a page while no snapshot reads it. `write` is told whether
    /// the page's current image still has to be saved; when it does, it
    /// reads that image before writing and hands it back with the write's
    /// result. Pages past the last commit's end are never saved, since no
    /// snapshot can read them.
    pub fn replace_page(
        &self,
        number: u64,
        write: impl FnOnce(bool) -> (Option<Box<Page>>, io::Result<()>),
    ) -> io::Result<()> {
        let mut inner = self.write();
        let save = number < inner.head.page_count && !inner.pending.contains_key(&number);
        let (old, result) = write(save);
        if save && let Some(old) = old {
            inner.pending.insert(number, old);
        }
        result
    }

    /// Read a page as a snapshot at `ts` sees it into `out`: from a saved
    /// image, or else through `read_file`, with no write in between.
    pub fn read_page(
        &self,
        number: u64,
        ts: Timestamp,
        out: &mut Page,
        read_file: impl FnOnce(&mut Page) -> io::Result<()>,
    ) -> io::Result<()> {
        let inner = self.read();
        match inner.image_for(number, ts) {
            Some(image) => {
                out.copy_from_slice(image);
                Ok(())
            }
            None => read_file(out),
        }
    }

    /// The head of the last commit.
    pub fn head(&self) -> Arc<Head> {
        Arc::clone(&self.read().head)
    }

    /// Undo the open write: hand every image it saved to `restore`, which
    /// writes them back, while no snapshot reads a page. The saved images
    /// are dropped even when `restore` fails.
    pub fn rollback(
        &self,
        restore: impl FnOnce(&BTreeMap<u64, &Page>) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut inner = self.write();
        let pending = std::mem::take(&mut inner.pending);
        let images: BTreeMap<u64, &Page> = pending
            .iter()
            .map(|(&number, image)| (number, &**image))
            .collect();
        restore(&images)
    }

    /// How many page images are saved, for every page and version.
    pub fn saved_images(&self) -> usize {
        let inner = self.read();
        inner.images.values().map(Vec::len).sum::<usize>() + inner.pending.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(page_count: u64) -> Head {
        Head {
            catalog: Catalog::new(),
            page_count,
        }
    }

    #[test]
    fn snapshots_take_the_last_commit_and_are_counted() {
        let store = VersionStore::new(head(1));
        let (first, seen) = store.begin();
        assert_eq!((first, seen.page_count), (0, 1));
        assert_eq!(store.commit(head(5)), 1);
        let (second, seen) = store.begin();
        assert_eq!((second, seen.page_count), (1, 5));
        let (again, _) = store.begin();
        assert_eq!(again, 1);
        assert_eq!(store.open_snapshots(), 3);
        assert_eq!(store.oldest_snapshot(), Some(0));
        store.end(first);
        assert_eq!(store.oldest_snapshot(), Some(1));
        store.end(second);
        store.end(again);
        assert_eq!(store.open_snapshots(), 0);
        assert_eq!(store.oldest_snapshot(), None);
        assert_eq!(store.committed(), 1);
    }

    /// A tiny "file" of pages with the store in front of it.
    struct Fake {
        store: VersionStore,
        file: std::sync::Mutex<Vec<Box<Page>>>,
    }

    impl Fake {
        fn new(pages: u8) -> Fake {
            Fake {
                store: VersionStore::new(head(u64::from(pages))),
                file: std::sync::Mutex::new((0..pages).map(|b| Box::new([b; PAGE_SIZE])).collect()),
            }
        }

        fn write(&self, number: u64, byte: u8) {
            self.store
                .replace_page(number, |save| {
                    let mut file = self.file.lock().unwrap();
                    let old = save.then(|| file[number as usize].clone());
                    *file[number as usize] = [byte; PAGE_SIZE];
                    (old, Ok(()))
                })
                .unwrap();
        }

        fn read(&self, number: u64, ts: Timestamp) -> u8 {
            let mut out = [0; PAGE_SIZE];
            self.store
                .read_page(number, ts, &mut out, |out| {
                    out.copy_from_slice(&*self.file.lock().unwrap()[number as usize]);
                    Ok(())
                })
                .unwrap();
            out[0]
        }
    }

    #[test]
    fn each_snapshot_reads_pages_as_of_its_commit() {
        let fake = Fake::new(3);
        let (t0, _) = fake.store.begin();
        fake.write(1, 10);
        fake.write(1, 11);
        assert_eq!(fake.read(1, t0), 1, "an open write is not visible");
        fake.store.commit(head(3));
        let (t1, _) = fake.store.begin();
        fake.write(1, 20);
        fake.write(2, 21);
        fake.store.commit(head(3));
        let (t2, _) = fake.store.begin();
        for (ts, page1, page2) in [(t0, 1, 2), (t1, 11, 2), (t2, 20, 21)] {
            assert_eq!(fake.read(0, ts), 0);
            assert_eq!(fake.read(1, ts), page1, "page 1 at {ts}");
            assert_eq!(fake.read(2, ts), page2, "page 2 at {ts}");
        }
        assert_eq!(fake.store.saved_images(), 3);
        fake.store.end(t0);
        assert_eq!(fake.store.saved_images(), 2, "t1 still reads two pages");
        fake.store.end(t1);
        fake.store.end(t2);
        assert_eq!(fake.store.saved_images(), 0);
    }

    #[test]
    fn collection_keeps_exactly_the_images_open_snapshots_read() {
        let fake = Fake::new(2);
        let mut seen = Vec::new();
        for round in 1..=6u8 {
            let snapshot = fake.store.begin().0;
            seen.push((snapshot, fake.read(1, snapshot)));
            fake.write(1, round * 10);
            fake.store.commit(head(2));
        }
        assert_eq!(fake.store.saved_images(), 6);
        // Close every other snapshot; each one left open still reads its page.
        for &(ts, _) in seen.iter().step_by(2) {
            fake.store.end(ts);
        }
        assert_eq!(fake.store.saved_images(), 3);
        for &(ts, byte) in seen.iter().skip(1).step_by(2) {
            assert_eq!(fake.read(1, ts), byte, "snapshot {ts}");
        }
        for &(ts, _) in seen.iter().skip(1).step_by(2) {
            fake.store.end(ts);
        }
        assert_eq!(fake.store.saved_images(), 0);
        assert_eq!(fake.read(1, fake.store.committed()), 60);
    }

    #[test]
    fn rollback_hands_back_the_images_the_write_saved() {
        let fake = Fake::new(3);
        let (ts, _) = fake.store.begin();
        fake.write(0, 40);
        fake.write(2, 42);
        fake.write(2, 43);
        fake.store
            .rollback(|images| {
                assert_eq!(images.keys().copied().collect::<Vec<_>>(), vec![0, 2]);
                let mut file = fake.file.lock().unwrap();
                for (&number, image) in images {
                    file[number as usize].copy_from_slice(&image[..]);
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(fake.store.saved_images(), 0);
        assert_eq!(fake.store.committed(), 0);
        for number in 0..3 {
            assert_eq!(fake.read(number, ts), number as u8);
        }
        fake.store.end(ts);
    }

    #[test]
    fn commits_with_no_open_snapshot_keep_nothing() {
        let fake = Fake::new(2);
        fake.write(0, 5);
        assert_eq!(fake.store.saved_images(), 1, "kept until the write ends");
        fake.store.commit(head(2));
        assert_eq!(fake.store.saved_images(), 0);
    }

    #[test]
    fn pages_past_the_last_commit_are_not_saved() {
        let fake = Fake::new(2);
        fake.file.lock().unwrap().push(Box::new([7; PAGE_SIZE]));
        fake.write(2, 8);
        assert_eq!(fake.store.saved_images(), 0);
        fake.write(1, 9);
        assert_eq!(fake.store.saved_images(), 1);
    }
}
