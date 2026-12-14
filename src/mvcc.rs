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
//!
//! ```
//! # let dir = std::env::temp_dir().join(format!("bedrock-mvcc-doc-{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&dir);
//! # std::fs::create_dir(&dir).unwrap();
//! # let path = dir.join("doc.db");
//! use bedrock::mvcc::MvccDatabase;
//!
//! let db = MvccDatabase::create(&path).unwrap();
//! db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (2)").unwrap();
//! let reader = db.snapshot().unwrap();
//! db.execute_sql("INSERT INTO t VALUES (3); DELETE FROM t WHERE id = 1").unwrap();
//! assert_eq!(reader.query("SELECT id FROM t").unwrap().rows.len(), 2);
//! assert_eq!(db.query("SELECT id FROM t").unwrap().rows.len(), 2);
//! assert_eq!(db.query("SELECT id FROM t WHERE id = 3").unwrap().rows.len(), 1);
//! # drop(reader);
//! # drop(db);
//! # let _ = std::fs::remove_dir_all(&dir);
//! ```

use std::{
    collections::{BTreeMap, HashMap},
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use crate::{
    ast::Statement,
    catalog::Catalog,
    engine::{Database, EngineError, ExecResult, QueryResult, View},
    pager::{PAGE_SIZE, PageSource, page_offset},
    parser::parse_statement,
};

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

/// A database whose readers work from snapshots.
///
/// [`MvccDatabase::snapshot`] gives a [`Snapshot`] of the last commit. It
/// keeps reading that commit's rows for as long as it is held, while the
/// writer commits newer ones; neither waits for the other. Writes go one at
/// a time. Share it between threads with an [`Arc`].
pub struct MvccDatabase {
    path: PathBuf,
    store: Arc<VersionStore>,
    writer: Mutex<Database>,
}

impl MvccDatabase {
    /// Create a new database file, refusing to overwrite an existing path.
    pub fn create(path: impl AsRef<Path>) -> Result<MvccDatabase, EngineError> {
        MvccDatabase::wrap(path.as_ref(), Database::create(path.as_ref())?)
    }

    /// Open an existing database file.
    pub fn open(path: impl AsRef<Path>) -> Result<MvccDatabase, EngineError> {
        MvccDatabase::wrap(path.as_ref(), Database::open(path.as_ref())?)
    }

    /// Open the file at `path`, creating it first if it does not exist.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<MvccDatabase, EngineError> {
        MvccDatabase::wrap(path.as_ref(), Database::open_or_create(path.as_ref())?)
    }

    fn wrap(path: &Path, mut db: Database) -> Result<MvccDatabase, EngineError> {
        let store = Arc::new(VersionStore::new(Head {
            catalog: db.catalog().clone(),
            page_count: db.pager().page_count(),
        }));
        db.pager_mut().set_versions(Some(Arc::clone(&store)));
        Ok(MvccDatabase {
            path: path.to_path_buf(),
            store,
            writer: Mutex::new(db),
        })
    }

    /// A snapshot of the last commit. It never waits for the writer.
    pub fn snapshot(&self) -> Result<Snapshot, EngineError> {
        let file = File::open(&self.path)?;
        let (ts, head) = self.store.begin();
        Ok(Snapshot {
            store: Arc::clone(&self.store),
            ts,
            head,
            file: Mutex::new(file),
        })
    }

    /// Start the write transaction, waiting for the one before it to end.
    /// Snapshots never wait for it and never see its changes before
    /// [`WriteTransaction::commit`].
    pub fn begin_write(&self) -> WriteTransaction<'_> {
        let db = self
            .writer
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let start_pages = db.pager().page_count();
        WriteTransaction {
            db,
            store: &self.store,
            start_pages,
            finished: false,
        }
    }

    /// Run SQL text in one write transaction and commit it. If a statement
    /// fails, the whole transaction is rolled back.
    pub fn execute_sql(&self, sql: &str) -> Result<Vec<ExecResult>, EngineError> {
        let mut tx = self.begin_write();
        let results = tx.execute_sql(sql)?;
        tx.commit();
        Ok(results)
    }

    /// Run one `SELECT` on a fresh snapshot of the last commit.
    pub fn query(&self, sql: &str) -> Result<QueryResult, EngineError> {
        self.snapshot()?.query(sql)
    }

    /// The timestamp of the last commit.
    pub fn committed(&self) -> Timestamp {
        self.store.committed()
    }

    /// How many old page images open snapshots are holding in memory.
    pub fn saved_versions(&self) -> usize {
        self.store.saved_images()
    }

    /// How many snapshots are open.
    pub fn open_snapshots(&self) -> usize {
        self.store.open_snapshots()
    }

    /// Give back the plain database once no snapshot is open. With
    /// snapshots still open, the database is handed back unchanged as the
    /// error.
    pub fn into_inner(self) -> Result<Database, Box<MvccDatabase>> {
        if self.store.open_snapshots() > 0 {
            return Err(Box::new(self));
        }
        let mut db = self
            .writer
            .into_inner()
            .unwrap_or_else(|poison| poison.into_inner());
        db.pager_mut().set_versions(None);
        Ok(db)
    }
}

/// The one open write. Its statements change the file as they run, and
/// snapshots keep reading the saved images of every page it touched until
/// [`WriteTransaction::commit`] publishes them all at once.
/// [`WriteTransaction::rollback`] puts every page back instead, and dropping
/// an unfinished transaction rolls it back.
pub struct WriteTransaction<'a> {
    db: MutexGuard<'a, Database>,
    store: &'a VersionStore,
    start_pages: u64,
    finished: bool,
}

impl WriteTransaction<'_> {
    /// Run SQL text holding one or more statements. The first error stops
    /// the rest; statements before it stay part of the transaction.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<ExecResult>, EngineError> {
        self.db.execute_sql(sql)
    }

    /// Run one parsed statement.
    pub fn execute(&mut self, statement: &Statement) -> Result<ExecResult, EngineError> {
        self.db.execute(statement)
    }

    /// Run a `SELECT` that sees this transaction's own changes.
    pub fn query(&self, sql: &str) -> Result<QueryResult, EngineError> {
        self.db.query(sql)
    }

    /// Publish every change: snapshots taken from now on see them. Returns
    /// the commit's timestamp.
    pub fn commit(mut self) -> Timestamp {
        self.finished = true;
        self.store.commit(Head {
            catalog: self.db.catalog().clone(),
            page_count: self.db.pager().page_count(),
        })
    }

    /// Throw every change away: changed pages get their committed images
    /// back, appended pages are cut off and the catalog is read again.
    pub fn rollback(mut self) -> Result<(), EngineError> {
        self.finished = true;
        self.undo()
    }

    fn undo(&mut self) -> Result<(), EngineError> {
        self.db.pager_mut().rollback(self.start_pages)?;
        self.db.reload_catalog()
    }
}

impl Drop for WriteTransaction<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.undo();
        }
    }
}

/// A read-only view of one commit. Every query on it sees the same rows,
/// indexes and tables, whatever the writer commits meanwhile. Dropping it
/// lets the old page images it needed go.
pub struct Snapshot {
    store: Arc<VersionStore>,
    ts: Timestamp,
    head: Arc<Head>,
    file: Mutex<File>,
}

impl Snapshot {
    /// The commit this snapshot reads.
    pub fn timestamp(&self) -> Timestamp {
        self.ts
    }

    /// The table and index definitions as of this snapshot.
    pub fn catalog(&self) -> &Catalog {
        &self.head.catalog
    }

    fn view(&self) -> View<'_> {
        View {
            pages: self,
            catalog: &self.head.catalog,
        }
    }

    /// Run a single `SELECT` and return its rows as of this snapshot.
    pub fn query(&self, sql: &str) -> Result<QueryResult, EngineError> {
        match parse_statement(sql)? {
            Statement::Select(select) => self.view().select(&select),
            _ => Err(EngineError::Invalid(
                "a snapshot only runs SELECT statements".into(),
            )),
        }
    }

    /// Run one parsed `SELECT` as of this snapshot.
    pub fn execute_read(&self, statement: &Statement) -> Result<ExecResult, EngineError> {
        match statement {
            Statement::Select(select) => Ok(ExecResult::Rows(self.view().select(select)?)),
            _ => Err(EngineError::Invalid(
                "a snapshot only runs SELECT statements".into(),
            )),
        }
    }

    /// How a `SELECT` would read its tables in this snapshot. See
    /// [`Database::explain`].
    pub fn explain(&self, sql: &str) -> Result<String, EngineError> {
        self.view().explain(sql)
    }
}

impl PageSource for Snapshot {
    fn page_count(&self) -> u64 {
        self.head.page_count
    }

    fn read_page(&self, number: u64, page: &mut Page) -> io::Result<()> {
        if number >= self.head.page_count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "page number is outside the snapshot",
            ));
        }
        self.store.read_page(number, self.ts, page, |out| {
            let mut file = self
                .file
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            file.seek(SeekFrom::Start(page_offset(number)?))?;
            file.read_exact(out)
        })
    }
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        self.store.end(self.ts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bedrock-mvcc-{}-{id}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn db(&self) -> PathBuf {
            self.0.join("test.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn snapshots_read_what_the_file_holds_and_reject_writes() {
        let temp = TempDir::new();
        let mut plain = Database::create(temp.db()).unwrap();
        plain
            .execute_sql(
                "CREATE TABLE t (id INTEGER, name TEXT); INSERT INTO t VALUES (1, 'a'), (2, 'b')",
            )
            .unwrap();
        drop(plain);
        let db = MvccDatabase::open(temp.db()).unwrap();
        let snapshot = db.snapshot().unwrap();
        assert_eq!(snapshot.timestamp(), 0);
        assert!(snapshot.catalog().table("t").is_some());
        let rows = snapshot
            .query("SELECT name FROM t WHERE id = 2")
            .unwrap()
            .rows;
        assert_eq!(rows, vec![vec![Value::Text("b".into())]]);
        assert_eq!(snapshot.explain("SELECT * FROM t").unwrap(), "SCAN t");
        assert!(matches!(
            snapshot.query("DELETE FROM t"),
            Err(EngineError::Invalid(_))
        ));
        assert_eq!(db.open_snapshots(), 1);
        drop(snapshot);
        assert_eq!(db.open_snapshots(), 0);
        assert_eq!(db.query("SELECT * FROM t").unwrap().rows.len(), 2);
        let held = db.snapshot().unwrap();
        let db = *db.into_inner().err().expect("a snapshot is open");
        drop(held);
        let mut plain = db.into_inner().ok().expect("no snapshot is open");
        plain.execute_sql("INSERT INTO t VALUES (3, 'c')").unwrap();
    }

    fn head(page_count: u64) -> Head {
        Head {
            catalog: Catalog::new(),
            page_count,
        }
    }

    fn names(rows: &QueryResult) -> Vec<String> {
        rows.rows
            .iter()
            .map(|row| match &row[0] {
                Value::Text(text) => text.clone(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_snapshot_keeps_its_rows_while_the_writer_commits() {
        let temp = TempDir::new();
        let db = MvccDatabase::create(temp.db()).unwrap();
        db.execute_sql("CREATE TABLE t (id INTEGER, name TEXT)")
            .unwrap();
        db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'c')")
            .unwrap();
        let old = db.snapshot().unwrap();
        let sql = "SELECT name FROM t ORDER BY id";
        db.execute_sql("UPDATE t SET name = 'B' WHERE id = 2; DELETE FROM t WHERE id = 3")
            .unwrap();
        let mut tx = db.begin_write();
        tx.execute_sql("INSERT INTO t VALUES (4, 'd')").unwrap();
        assert_eq!(names(&tx.query(sql).unwrap()), ["a", "B", "d"]);
        assert_eq!(names(&db.query(sql).unwrap()), ["a", "B"]);
        let ts = tx.commit();
        assert_eq!(ts, db.committed());
        assert_eq!(names(&old.query(sql).unwrap()), ["a", "b", "c"]);
        assert_eq!(names(&db.query(sql).unwrap()), ["a", "B", "d"]);
        assert!(db.saved_versions() > 0);
        drop(old);
        assert_eq!(db.saved_versions(), 0);
    }

    #[test]
    fn rollback_puts_rows_tables_and_pages_back() {
        let temp = TempDir::new();
        let db = MvccDatabase::create(temp.db()).unwrap();
        db.execute_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)")
            .unwrap();
        db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b')")
            .unwrap();
        let file_len = std::fs::metadata(temp.db()).unwrap().len();
        let sql = "SELECT name FROM t ORDER BY id";
        let snapshot = db.snapshot().unwrap();

        let mut tx = db.begin_write();
        tx.execute_sql(
            "UPDATE t SET name = 'z'; CREATE TABLE u (x INTEGER);              INSERT INTO u VALUES (1); CREATE INDEX t_name ON t (name)",
        )
        .unwrap();
        let values: Vec<String> = (10..400).map(|i| format!("({i}, 'row {i}')")).collect();
        tx.execute_sql(&format!("INSERT INTO t VALUES {}", values.join(", ")))
            .unwrap();
        tx.rollback().unwrap();
        assert_eq!(std::fs::metadata(temp.db()).unwrap().len(), file_len);
        assert_eq!(names(&db.query(sql).unwrap()), ["a", "b"]);
        assert!(db.snapshot().unwrap().catalog().table("u").is_none());

        // A failed statement rolls back the whole batch, and so does a drop.
        assert!(
            db.execute_sql("DELETE FROM t WHERE id = 1; INSERT INTO t VALUES (2, 'dup')")
                .is_err()
        );
        let mut tx = db.begin_write();
        tx.execute_sql("DELETE FROM t").unwrap();
        drop(tx);
        assert_eq!(names(&db.query(sql).unwrap()), ["a", "b"]);
        assert_eq!(names(&snapshot.query(sql).unwrap()), ["a", "b"]);
        assert_eq!(db.committed(), 2);

        db.execute_sql("INSERT INTO t VALUES (3, 'c')").unwrap();
        assert_eq!(names(&db.query(sql).unwrap()), ["a", "b", "c"]);
        drop(snapshot);
        let plain = db.into_inner().ok().unwrap();
        drop(plain);
        let reopened = Database::open(temp.db()).unwrap();
        assert_eq!(reopened.query(sql).unwrap().rows.len(), 3);
        assert!(reopened.catalog().index("t_name").is_none());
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
