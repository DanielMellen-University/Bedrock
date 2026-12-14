//! Bounded cache for Bedrock data pages.

use std::{
    collections::{BTreeMap, VecDeque},
    io,
    num::NonZeroUsize,
};

use crate::pager::{PAGE_SIZE, PageSource, Pager};

pub type Page = [u8; PAGE_SIZE];

/// Successfully observed cache hits and physical pager operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub hits: u64,
    pub disk_reads: u64,
    pub disk_writes: u64,
}

struct Frame {
    page: Box<Page>,
    dirty: bool,
}

pub struct BufferPool {
    pager: Pager,
    capacity: NonZeroUsize,
    pages: BTreeMap<u64, Frame>,
    order: VecDeque<u64>,
    stats: CacheStats,
}

impl BufferPool {
    /// Take exclusive ownership of a pager and select a nonzero cache capacity.
    pub fn new(pager: Pager, capacity: NonZeroUsize) -> Self {
        Self {
            pager,
            capacity,
            pages: BTreeMap::new(),
            order: VecDeque::new(),
            stats: CacheStats::default(),
        }
    }

    /// Return counters since this pool was created.
    pub fn stats(&self) -> CacheStats {
        self.stats
    }

    /// Read a data page, loading the bytes from the pager only on a cache miss.
    pub fn read_page(&mut self, number: u64) -> io::Result<&Page> {
        self.load(number)?;
        Ok(&self.pages[&number].page)
    }

    /// Borrow a page mutably and mark it dirty for write-back.
    pub fn edit_page(&mut self, number: u64) -> io::Result<&mut Page> {
        self.load(number)?;
        let frame = self
            .pages
            .get_mut(&number)
            .expect("requested page is cached");
        frame.dirty = true;
        Ok(&mut frame.page)
    }

    /// Write dirty pages and sync the file, including prior evictions.
    ///
    /// If writing or syncing fails, resident dirty pages stay dirty for retry.
    pub fn flush(&mut self) -> io::Result<()> {
        for (&number, frame) in &self.pages {
            if frame.dirty {
                self.pager.write_page(number, &frame.page)?;
                self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
            }
        }
        self.pager.sync()?;
        for frame in self.pages.values_mut() {
            frame.dirty = false;
        }
        Ok(())
    }

    /// Number of data pages allocated in the backing file.
    pub fn page_count(&self) -> u64 {
        self.pager.page_count()
    }

    /// Allocate a page and write its initial bytes without evicting a frame.
    pub fn append_page(&mut self, page: &Page) -> io::Result<u64> {
        let number = self.pager.append_page(page)?;
        self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
        Ok(number)
    }

    fn load(&mut self, number: u64) -> io::Result<()> {
        if self.pages.contains_key(&number) {
            let old = self
                .order
                .iter()
                .position(|entry| *entry == number)
                .expect("cached page has an order entry");
            self.order.remove(old);
            self.order.push_back(number);
            self.stats.hits = self.stats.hits.saturating_add(1);
            return Ok(());
        }
        let mut page = Box::new([0; PAGE_SIZE]);
        self.pager.read_page(number, &mut page)?;
        self.stats.disk_reads = self.stats.disk_reads.saturating_add(1);
        if self.pages.len() == self.capacity.get() {
            let oldest = *self.order.front().expect("cached page has an order entry");
            let victim = &self.pages[&oldest];
            if victim.dirty {
                self.pager.write_page(oldest, &victim.page)?;
                self.stats.disk_writes = self.stats.disk_writes.saturating_add(1);
            }
            self.order.pop_front();
            self.pages.remove(&oldest);
        }
        self.pages.insert(number, Frame { page, dirty: false });
        self.order.push_back(number);
        Ok(())
    }
}

/// Pages that can be read by number, such as the pages of a B-tree.
pub trait ReadPages {
    fn read_page(&mut self, number: u64) -> io::Result<&Page>;
    fn page_count(&self) -> u64;
}

/// Pages that can also be changed and added to.
pub trait Pages: ReadPages {
    fn edit_page(&mut self, number: u64) -> io::Result<&mut Page>;
    fn append_page(&mut self, page: &Page) -> io::Result<u64>;
}

impl ReadPages for BufferPool {
    fn read_page(&mut self, number: u64) -> io::Result<&Page> {
        BufferPool::read_page(self, number)
    }

    fn page_count(&self) -> u64 {
        BufferPool::page_count(self)
    }
}

impl Pages for BufferPool {
    fn edit_page(&mut self, number: u64) -> io::Result<&mut Page> {
        BufferPool::edit_page(self, number)
    }

    fn append_page(&mut self, page: &Page) -> io::Result<u64> {
        BufferPool::append_page(self, page)
    }
}

/// Reads pages from a shared page source and keeps each one after its first
/// read.
///
/// This lets many readers walk a tree at once, each with its own reader, while
/// the pager (or a snapshot of it) stays behind a shared reference.
pub struct PagerReader<'a> {
    pager: &'a dyn PageSource,
    pages: BTreeMap<u64, Box<Page>>,
}

impl<'a> PagerReader<'a> {
    pub fn new(pager: &'a dyn PageSource) -> Self {
        Self {
            pager,
            pages: BTreeMap::new(),
        }
    }
}

impl ReadPages for PagerReader<'_> {
    fn read_page(&mut self, number: u64) -> io::Result<&Page> {
        if !self.pages.contains_key(&number) {
            let mut page = Box::new([0; PAGE_SIZE]);
            self.pager.read_page(number, &mut page)?;
            self.pages.insert(number, page);
        }
        Ok(&self.pages[&number])
    }

    fn page_count(&self) -> u64 {
        self.pager.page_count()
    }
}

/// Holds changed pages in memory over a borrowed pager until [`flush`].
///
/// Nothing is evicted, so it suits one statement's worth of changes. Dropping
/// it without a flush throws the changes away.
///
/// [`flush`]: PagerWriter::flush
pub struct PagerWriter<'a> {
    pager: &'a mut Pager,
    pages: BTreeMap<u64, Frame>,
}

impl<'a> PagerWriter<'a> {
    pub fn new(pager: &'a mut Pager) -> Self {
        Self {
            pager,
            pages: BTreeMap::new(),
        }
    }

    /// Write every changed page and sync the file.
    pub fn flush(&mut self) -> io::Result<()> {
        for (&number, frame) in &mut self.pages {
            if frame.dirty {
                self.pager.write_page(number, &frame.page)?;
                frame.dirty = false;
            }
        }
        self.pager.sync()
    }

    fn load(&mut self, number: u64) -> io::Result<&mut Frame> {
        if !self.pages.contains_key(&number) {
            let mut page = Box::new([0; PAGE_SIZE]);
            self.pager.read_page(number, &mut page)?;
            self.pages.insert(number, Frame { page, dirty: false });
        }
        Ok(self.pages.get_mut(&number).expect("page was just loaded"))
    }
}

impl ReadPages for PagerWriter<'_> {
    fn read_page(&mut self, number: u64) -> io::Result<&Page> {
        Ok(&self.load(number)?.page)
    }

    fn page_count(&self) -> u64 {
        self.pager.page_count()
    }
}

impl Pages for PagerWriter<'_> {
    fn edit_page(&mut self, number: u64) -> io::Result<&mut Page> {
        let frame = self.load(number)?;
        frame.dirty = true;
        Ok(&mut frame.page)
    }

    fn append_page(&mut self, page: &Page) -> io::Result<u64> {
        self.pager.append_page(page)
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

    struct Fixture {
        dir: PathBuf,
        path: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let id = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir =
                    std::env::temp_dir().join(format!("bedrock-cache-{}-{id}", std::process::id()));
                match fs::create_dir(&dir) {
                    Ok(()) => {
                        return Self {
                            path: dir.join("cache.db"),
                            dir,
                        };
                    }
                    Err(err) if err.kind() == io::ErrorKind::AlreadyExists => (),
                    Err(err) => panic!("{err}"),
                }
            }
        }

        fn pool(&self, capacity: usize) -> BufferPool {
            let mut pager = Pager::create(&self.path).unwrap();
            for content in [1, 2, 3] {
                pager.append_page(&[content; PAGE_SIZE]).unwrap();
            }
            BufferPool::new(pager, NonZeroUsize::new(capacity).unwrap())
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn flush_persists_both_evicted_and_resident_dirty_pages() {
        let fixture = Fixture::new();
        let a = std::array::from_fn(|i| (i as u8).wrapping_mul(23));
        let b = std::array::from_fn(|i| ((i / 16) as u8) ^ 0x9a);
        {
            let mut pool = fixture.pool(1);
            *pool.edit_page(2).unwrap() = a;
            *pool.edit_page(0).unwrap() = b; // evicts page 2
            pool.flush().unwrap(); // writes page 0 and syncs both writes
        }
        let file = Pager::open(&fixture.path).unwrap();
        let mut bytes = [0; PAGE_SIZE];
        file.read_page(2, &mut bytes).unwrap();
        assert_eq!(bytes, a);
        file.read_page(0, &mut bytes).unwrap();
        assert_eq!(bytes, b);
        file.read_page(1, &mut bytes).unwrap();
        assert_eq!(bytes, [2; PAGE_SIZE]);
    }

    #[test]
    fn invalid_page_does_not_evict_or_write_a_dirty_frame() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(1);
        pool.edit_page(0).unwrap()[0] = 99;
        assert_eq!(
            pool.read_page(u64::MAX).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
        assert_eq!(pool.stats().disk_writes, 0);
        assert_eq!(pool.read_page(0).unwrap()[0], 99);
        assert!(pool.pages[&0].dirty);
    }

    #[test]
    fn append_assigns_a_new_page_without_evicting_cached_pages() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(1);
        pool.read_page(0).unwrap();
        assert_eq!(pool.append_page(&[19; PAGE_SIZE]).unwrap(), 3);
        assert_eq!(pool.page_count(), 4);
        assert!(pool.pages.contains_key(&0));
        assert_eq!(pool.read_page(3).unwrap(), &[19; PAGE_SIZE]);
    }

    #[test]
    fn flush_writes_only_dirty_resident_pages() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(2);
        pool.edit_page(0).unwrap()[3] = 73;
        pool.read_page(1).unwrap();
        pool.flush().unwrap();
        assert_eq!(pool.stats().disk_writes, 1);
        pool.flush().unwrap();
        assert_eq!(pool.stats().disk_writes, 1);
    }

    #[test]
    fn dirty_victim_is_written_back_before_eviction() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(1);
        pool.edit_page(0).unwrap()[0] = 95;
        assert_eq!(pool.stats().disk_writes, 0);
        pool.read_page(1).unwrap();
        assert_eq!(pool.stats().disk_writes, 1);
        assert_eq!(pool.read_page(0).unwrap()[0], 95);
    }

    #[test]
    fn repeated_reads_do_not_hit_the_pager() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(2);
        for _ in 0..5 {
            assert_eq!(pool.read_page(0).unwrap()[0], 1);
        }
        assert_eq!(
            pool.stats(),
            CacheStats {
                hits: 4,
                disk_reads: 1,
                disk_writes: 0
            }
        );
    }

    #[test]
    fn a_cache_hit_refreshes_eviction_order() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(2);
        pool.read_page(0).unwrap();
        pool.read_page(1).unwrap();
        pool.read_page(0).unwrap();
        pool.read_page(2).unwrap();
        assert!(pool.pages.contains_key(&0));
        assert!(!pool.pages.contains_key(&1));
        assert!(pool.pages.contains_key(&2));
    }

    #[test]
    fn reads_bytes_and_respects_the_capacity() {
        let fixture = Fixture::new();
        let mut pool = fixture.pool(1);
        assert_eq!(pool.read_page(0).unwrap(), &[1; PAGE_SIZE]);
        assert_eq!(pool.read_page(1).unwrap(), &[2; PAGE_SIZE]);
        assert_eq!(pool.pages.len(), 1);
        assert!(!pool.pages.contains_key(&0));
    }
}
