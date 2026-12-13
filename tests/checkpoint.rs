//! Checkpoints: logged changes are copied into the database file and the
//! log is trimmed, without losing or leaking data at any step.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs,
    io::{self, ErrorKind},
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    btree::BTree,
    buffer_pool::{PagerReader, Pages, ReadPages},
    index,
    pager::{PAGE_SIZE, Pager},
    recovery::{checkpoint_files, recover_files},
    table::RowId,
    types::Value,
    wal::{HEADER_LEN, Page, PageStore, Wal, WalPager},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("bedrock-checkpoint-it-{}-{id}", std::process::id()));
            match fs::create_dir(&path) {
                Ok(()) => return Self(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                Err(error) => panic!("cannot create test directory: {error}"),
            }
        }
    }

    fn db(&self) -> PathBuf {
        self.0.join("test.db")
    }

    fn wal(&self) -> PathBuf {
        self.0.join("test.wal")
    }

    fn create(&self, pages: u64) {
        let mut pager = Pager::create(self.db()).unwrap();
        for _ in 0..pages {
            pager.append_page(&[0; PAGE_SIZE]).unwrap();
        }
        pager.sync().unwrap();
        drop(Wal::create(self.wal()).unwrap());
    }

    fn open(&self) -> WalPager {
        WalPager::new(
            Pager::open(self.db()).unwrap(),
            Wal::open(self.wal()).unwrap(),
        )
    }

    fn wal_len(&self) -> u64 {
        fs::metadata(self.wal()).unwrap().len()
    }

    /// Every page of the database file, read without the log.
    fn pages(&self) -> Vec<Box<Page>> {
        let pager = Pager::open(self.db()).unwrap();
        (0..pager.page_count())
            .map(|number| {
                let mut page = Box::new([0; PAGE_SIZE]);
                pager.read_page(number, &mut page).unwrap();
                page
            })
            .collect()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn filled(seed: u8) -> Box<Page> {
    Box::new(std::array::from_fn(|i| {
        (i as u8).wrapping_mul(seed | 1).wrapping_add(seed)
    }))
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

// Raw page tests.

/// Log and write one page change in its own committed transaction.
fn commit_page(wp: &mut WalPager, tx_id: u64, number: u64, before: &Page, after: &Page) {
    wp.begin(tx_id).unwrap();
    wp.log_page_write(tx_id, number, before, after).unwrap();
    wp.write_page(number, after).unwrap();
    wp.commit(tx_id).unwrap();
}

#[test]
fn manual_checkpoint_shrinks_the_log_and_the_file_alone_holds_the_data() {
    let temp = TempDir::new();
    temp.create(4);
    let mut wp = temp.open();
    let mut expected: Vec<Box<Page>> = (0..4).map(|_| Box::new([0; PAGE_SIZE])).collect();
    for tx_id in 1..=12 {
        let number = tx_id % 4;
        let next = filled(tx_id as u8);
        commit_page(&mut wp, tx_id, number, &expected[number as usize], &next);
        expected[number as usize] = next;
    }
    // A committed change that was logged but never written to the file.
    wp.begin(13).unwrap();
    wp.log_page_write(13, 2, &expected[2], &filled(99)).unwrap();
    wp.commit(13).unwrap();
    expected[2] = filled(99);

    let before = temp.wal_len();
    let report = wp.checkpoint().unwrap();
    assert_eq!(report.log_bytes_before, before);
    assert_eq!(report.log_bytes_after, HEADER_LEN as u64);
    assert_eq!(temp.wal_len(), HEADER_LEN as u64);
    assert!(temp.wal_len() < before);
    drop(wp);

    fs::remove_file(temp.wal()).unwrap();
    assert_eq!(temp.pages(), expected);

    drop(Wal::create(temp.wal()).unwrap());
    let report = recover_files(temp.db(), temp.wal()).unwrap();
    assert_eq!(report.records_scanned, 0);
    assert_eq!(temp.pages(), expected);
}

#[test]
fn recovery_after_a_checkpoint_gives_the_same_data_as_before_it() {
    let temp = TempDir::new();
    temp.create(3);
    let mut wp = temp.open();
    commit_page(&mut wp, 1, 0, &[0; PAGE_SIZE], &filled(1));
    commit_page(&mut wp, 2, 1, &[0; PAGE_SIZE], &filled(2));
    wp.checkpoint().unwrap();
    commit_page(&mut wp, 3, 2, &[0; PAGE_SIZE], &filled(3));
    commit_page(&mut wp, 4, 0, &filled(1), &filled(4));
    let after_commits = temp.pages();
    let log_before = temp.wal_len();
    wp.checkpoint().unwrap();
    assert!(temp.wal_len() < log_before);
    assert_eq!(temp.pages(), after_commits);
    // New work after the checkpoint is logged from LSN 1 and recovers.
    wp.begin(5).unwrap();
    assert_eq!(wp.wal().last_lsn(), 1);
    wp.log_page_write(5, 1, &filled(2), &filled(5)).unwrap();
    wp.commit(5).unwrap();
    drop(wp);
    let report = recover_files(temp.db(), temp.wal()).unwrap();
    assert_eq!(report.committed_txs, 1);
    let pages = temp.pages();
    assert_eq!(pages[0], filled(4));
    assert_eq!(pages[1], filled(5));
    assert_eq!(pages[2], filled(3));
}

#[test]
fn checkpoint_files_recovers_then_trims() {
    let temp = TempDir::new();
    temp.create(2);
    let mut wp = temp.open();
    commit_page(&mut wp, 1, 0, &[0; PAGE_SIZE], &filled(7));
    wp.begin(2).unwrap();
    wp.log_page_write(2, 1, &[0; PAGE_SIZE], &filled(8))
        .unwrap();
    wp.write_page(1, &filled(8)).unwrap();
    // Transaction 2 never finishes: the process stops here.
    drop(wp);
    let (recovered, checkpointed) = checkpoint_files(temp.db(), temp.wal()).unwrap();
    assert_eq!(recovered.uncommitted_txs, 1);
    assert_eq!(checkpointed.log_bytes_after, HEADER_LEN as u64);
    assert_eq!(temp.wal_len(), HEADER_LEN as u64);
    assert_eq!(temp.pages(), vec![filled(7), Box::new([0; PAGE_SIZE])]);
}

/// A page store that fails part way through a checkpoint, the way a crash
/// would: after a set number of good writes, the next one lands only half a
/// page and every write after that is lost.
struct CrashingStore {
    pager: Pager,
    writes_left: usize,
}

impl PageStore for CrashingStore {
    fn page_count(&self) -> u64 {
        self.pager.page_count()
    }

    fn read_page(&mut self, number: u64, page: &mut Page) -> io::Result<()> {
        self.pager.read_page(number, page)
    }

    fn write_page(&mut self, number: u64, page: &Page) -> io::Result<()> {
        if self.writes_left == 0 {
            let mut torn = [0xee; PAGE_SIZE];
            torn[..PAGE_SIZE / 2].copy_from_slice(&page[..PAGE_SIZE / 2]);
            self.pager.write_page(number, &torn)?;
            return Err(io::Error::other("simulated crash"));
        }
        self.writes_left -= 1;
        self.pager.write_page(number, page)
    }

    fn sync(&mut self) -> io::Result<()> {
        self.pager.sync()
    }
}

/// Committed, aborted and logged-only changes over five pages, ending with no
/// transaction active. Returns the pages only the committed work should leave.
fn mixed_history(wp: &mut WalPager<CrashingStore>) -> Vec<Box<Page>> {
    let blank: Box<Page> = Box::new([0; PAGE_SIZE]);
    let log_and_write = |wp: &mut WalPager<CrashingStore>, tx, n, before: &Page, after: &Page| {
        wp.log_page_write(tx, n, before, after).unwrap();
        wp.write_page(n, after).unwrap();
    };
    wp.begin(1).unwrap();
    log_and_write(wp, 1, 0, &blank, &filled(10));
    log_and_write(wp, 1, 1, &blank, &filled(11));
    wp.commit(1).unwrap();
    // Aborted after its pages reached the file.
    wp.begin(2).unwrap();
    log_and_write(wp, 2, 1, &filled(11), &filled(20));
    log_and_write(wp, 2, 2, &blank, &filled(21));
    wp.abort(2).unwrap();
    // Committed but only logged.
    wp.begin(3).unwrap();
    wp.log_page_write(3, 3, &blank, &filled(30)).unwrap();
    wp.log_page_write(3, 0, &filled(10), &filled(31)).unwrap();
    wp.commit(3).unwrap();
    // Aborted before any page reached the file.
    wp.begin(4).unwrap();
    wp.log_page_write(4, 4, &blank, &filled(40)).unwrap();
    wp.abort(4).unwrap();
    vec![filled(31), filled(11), blank.clone(), filled(30), blank]
}

fn crashing(temp: &TempDir) -> WalPager<CrashingStore> {
    WalPager::new(
        CrashingStore {
            pager: Pager::open(temp.db()).unwrap(),
            writes_left: usize::MAX,
        },
        Wal::open(temp.wal()).unwrap(),
    )
}

#[test]
fn a_crash_at_any_write_of_a_checkpoint_still_recovers_cleanly() {
    let total_writes = {
        let temp = TempDir::new();
        temp.create(5);
        let mut wp = crashing(&temp);
        let expected = mixed_history(&mut wp);
        let report = wp.checkpoint().unwrap();
        drop(wp);
        assert_eq!(temp.pages(), expected);
        (report.pages_redone + report.pages_undone) as usize
    };
    assert!(total_writes >= 5);

    for crash_at in 0..total_writes {
        let temp = TempDir::new();
        temp.create(5);
        let mut wp = crashing(&temp);
        let expected = mixed_history(&mut wp);
        let log_len = temp.wal_len();
        wp.store().writes_left = crash_at;
        let error = wp.checkpoint().unwrap_err();
        assert_eq!(error.to_string(), "simulated crash");
        drop(wp);

        assert_eq!(temp.wal_len(), log_len, "crash at write {crash_at}");
        let report = recover_files(temp.db(), temp.wal()).unwrap();
        assert_eq!(report.committed_txs, 2);
        assert_eq!(report.aborted_txs, 2);
        assert_eq!(temp.pages(), expected, "crash at write {crash_at}");

        let (_, checkpointed) = checkpoint_files(temp.db(), temp.wal()).unwrap();
        assert_eq!(checkpointed.log_bytes_after, HEADER_LEN as u64);
        assert_eq!(temp.pages(), expected, "crash at write {crash_at}");
    }
}

#[test]
fn a_crash_after_the_file_sync_but_before_the_trim_recovers_the_same_data() {
    let temp = TempDir::new();
    temp.create(5);
    let mut wp = crashing(&temp);
    let expected = mixed_history(&mut wp);
    wp.sync_log().unwrap();
    let full_log = fs::read(temp.wal()).unwrap();
    wp.checkpoint().unwrap();
    drop(wp);
    // Put the untrimmed log back, as if the process died right before the trim.
    fs::write(temp.wal(), &full_log).unwrap();
    let report = recover_files(temp.db(), temp.wal()).unwrap();
    assert!(report.records_scanned > 0);
    assert_eq!(temp.pages(), expected);
}

#[test]
fn a_running_transaction_blocks_the_checkpoint_and_is_not_lost() {
    let temp = TempDir::new();
    temp.create(2);
    let mut wp = temp.open();
    commit_page(&mut wp, 1, 0, &[0; PAGE_SIZE], &filled(1));
    wp.begin(2).unwrap();
    wp.log_page_write(2, 1, &[0; PAGE_SIZE], &filled(2))
        .unwrap();
    wp.write_page(1, &filled(2)).unwrap();
    let log_len = temp.wal_len();
    assert_eq!(wp.checkpoint().unwrap_err().kind(), ErrorKind::InvalidInput);
    assert_eq!(temp.wal_len(), log_len);
    // The running transaction can still roll back through the log.
    drop(wp);
    let report = recover_files(temp.db(), temp.wal()).unwrap();
    assert_eq!(report.pages_undone, 1);
    assert_eq!(temp.pages(), vec![filled(1), Box::new([0; PAGE_SIZE])]);
}

// B-tree tests: a table tree keyed by row id and a secondary index tree on
// the row's name, changed through logged transactions.

/// Page access for one transaction. Pages are read from the file, edited in
/// memory, and logged and written when the transaction finishes.
struct Tx<'a> {
    wp: &'a mut WalPager,
    tx_id: u64,
    page_count: u64,
    /// Page number to its image at the start of the transaction and now.
    pages: BTreeMap<u64, (Box<Page>, Box<Page>)>,
}

impl<'a> Tx<'a> {
    fn begin(wp: &'a mut WalPager, tx_id: u64) -> Self {
        wp.begin(tx_id).unwrap();
        let page_count = wp.store().page_count();
        Self {
            wp,
            tx_id,
            page_count,
            pages: BTreeMap::new(),
        }
    }

    fn load(&mut self, number: u64) -> io::Result<&mut Page> {
        if number >= self.page_count {
            return Err(io::Error::new(ErrorKind::InvalidInput, "no such page"));
        }
        let Self { wp, pages, .. } = self;
        let entry = match pages.entry(number) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let mut page = Box::new([0; PAGE_SIZE]);
                wp.store().read_page(number, &mut page)?;
                entry.insert((page.clone(), page))
            }
        };
        Ok(&mut entry.1)
    }

    /// Log and write every changed page, then commit or abort.
    fn finish(self, commit: bool) {
        for (&number, (before, after)) in &self.pages {
            if before != after {
                self.wp
                    .log_page_write(self.tx_id, number, before, after)
                    .unwrap();
                self.wp.write_page(number, after).unwrap();
            }
        }
        if commit {
            self.wp.commit(self.tx_id).unwrap();
        } else {
            self.wp.abort(self.tx_id).unwrap();
        }
    }
}

impl ReadPages for Tx<'_> {
    fn read_page(&mut self, number: u64) -> io::Result<&Page> {
        Ok(self.load(number)?)
    }

    fn page_count(&self) -> u64 {
        self.page_count
    }
}

impl Pages for Tx<'_> {
    fn edit_page(&mut self, number: u64) -> io::Result<&mut Page> {
        self.load(number)
    }

    fn append_page(&mut self, page: &Page) -> io::Result<u64> {
        // The new page is added blank and its contents go through the log.
        let number = self.wp.store().append_page(&[0; PAGE_SIZE])?;
        self.page_count += 1;
        self.pages
            .insert(number, (Box::new([0; PAGE_SIZE]), Box::new(*page)));
        Ok(number)
    }
}

type Rows = BTreeMap<u64, String>;

fn row_value(name: &str, id: u64) -> Vec<u8> {
    let mut value = name.as_bytes().to_vec();
    value.resize(60 + (id % 7) as usize * 40, b'.');
    value
}

fn index_key(name: &str, id: u64) -> Vec<u8> {
    index::key(
        &[0],
        &[Value::Text(name.to_string())],
        RowId { page: id, slot: 0 },
    )
}

struct Trees {
    table: BTree,
    index: BTree,
}

impl Trees {
    fn create(wp: &mut WalPager, tx_id: u64) -> Self {
        let mut tx = Tx::begin(wp, tx_id);
        let table = BTree::create(&mut tx).unwrap();
        let index = BTree::create(&mut tx).unwrap();
        tx.finish(true);
        Self { table, index }
    }

    fn put(&self, tx: &mut Tx, rows: &mut Rows, id: u64, name: String) {
        if let Some(old) = rows.get(&id) {
            self.index.delete(tx, &index_key(old, id)).unwrap().unwrap();
        }
        self.table
            .insert(tx, &id.to_be_bytes(), &row_value(&name, id))
            .unwrap();
        self.index.insert(tx, &index_key(&name, id), b"").unwrap();
        rows.insert(id, name);
    }

    fn remove(&self, tx: &mut Tx, rows: &mut Rows, id: u64) {
        let name = rows.remove(&id).unwrap();
        self.table.delete(tx, &id.to_be_bytes()).unwrap().unwrap();
        self.index
            .delete(tx, &index_key(&name, id))
            .unwrap()
            .unwrap();
    }

    /// Check both trees in the database file against the expected rows.
    fn verify(&self, pager: &Pager, rows: &Rows) {
        let mut reader = PagerReader::new(pager);
        let table = BTree::open(&mut reader, self.table.root()).unwrap();
        let index = BTree::open(&mut reader, self.index.root()).unwrap();
        table.check(&mut reader).unwrap();
        index.check(&mut reader).unwrap();
        let want_table: Vec<_> = rows
            .iter()
            .map(|(id, name)| (id.to_be_bytes().to_vec(), row_value(name, *id)))
            .collect();
        assert_eq!(table.entries(&mut reader).unwrap(), want_table);
        let mut want_index: Vec<_> = rows
            .iter()
            .map(|(id, name)| (index_key(name, *id), Vec::new()))
            .collect();
        want_index.sort();
        assert_eq!(index.entries(&mut reader).unwrap(), want_index);
    }
}

/// One random transaction of inserts, updates and deletes. Returns the rows
/// it leaves if it commits.
fn random_tx(trees: &Trees, tx: &mut Tx, start: &Rows, next_id: &mut u64, rng: &mut Rng) -> Rows {
    let mut rows = start.clone();
    for _ in 0..1 + rng.below(12) {
        let name = format!("name-{:02}", rng.below(40));
        let roll = rng.below(10);
        if rows.is_empty() || roll < 5 {
            *next_id += 1;
            trees.put(tx, &mut rows, *next_id, name);
        } else {
            let ids: Vec<u64> = rows.keys().copied().collect();
            let id = ids[rng.below(ids.len() as u64) as usize];
            if roll < 8 {
                trees.put(tx, &mut rows, id, name);
            } else {
                trees.remove(tx, &mut rows, id);
            }
        }
    }
    rows
}

#[test]
fn commit_and_checkpoint_cycles_keep_tables_and_indexes_identical() {
    let temp = TempDir::new();
    temp.create(0);
    let mut wp = temp.open();
    let mut tx_id = 1;
    let trees = Trees::create(&mut wp, tx_id);
    let mut rows = Rows::new();
    let mut next_id = 0;
    let mut rng = Rng(0x5eed_cafe);
    let mut rollbacks = 0;
    let mut checkpoints = 0;

    for round in 1..=60 {
        tx_id += 1;
        let mut tx = Tx::begin(&mut wp, tx_id);
        let changed = random_tx(&trees, &mut tx, &rows, &mut next_id, &mut rng);
        let commit = rng.below(4) != 0;
        tx.finish(commit);
        if commit {
            rows = changed;
        } else {
            // The aborted pages reached the file and the checkpoint undoes them.
            rollbacks += 1;
            wp.checkpoint().unwrap();
            checkpoints += 1;
        }
        trees.verify(wp.store(), &rows);

        if round % 5 == 0 {
            let before = temp.pages();
            let log_len = temp.wal_len();
            let report = wp.checkpoint().unwrap();
            checkpoints += 1;
            assert!(temp.wal_len() <= log_len);
            assert_eq!(report.log_bytes_after, HEADER_LEN as u64);
            assert_eq!(temp.pages(), before, "checkpoint changed committed pages");
            trees.verify(wp.store(), &rows);
        }

        if round % 12 == 0 {
            drop(wp);
            recover_files(temp.db(), temp.wal()).unwrap();
            wp = temp.open();
            trees.verify(wp.store(), &rows);
        }
    }
    assert!(rollbacks > 5 && checkpoints > 15);
    assert!(rows.len() > 20);

    wp.checkpoint().unwrap();
    drop(wp);
    fs::remove_file(temp.wal()).unwrap();
    let pager = Pager::open(temp.db()).unwrap();
    trees.verify(&pager, &rows);
}

#[test]
fn automatic_checkpoints_keep_the_log_small_with_the_same_data() {
    let temp = TempDir::new();
    temp.create(0);
    let mut wp = temp.open();
    let limit = 256 * 1024;
    wp.set_checkpoint_threshold(Some(limit));
    let trees = Trees::create(&mut wp, 1);
    let mut rows = Rows::new();
    let mut next_id = 0;
    let mut rng = Rng(42);
    let mut automatic = 0;
    for tx_id in 2..=80 {
        let mut tx = Tx::begin(&mut wp, tx_id);
        rows = random_tx(&trees, &mut tx, &rows, &mut next_id, &mut rng);
        tx.finish(true);
        let after = temp.wal_len();
        if after == HEADER_LEN as u64 {
            automatic += 1;
        }
        assert!(after < limit);
        trees.verify(wp.store(), &rows);
    }
    assert!(automatic >= 2, "only {automatic} automatic checkpoints");
    drop(wp);
    let report = recover_files(temp.db(), temp.wal()).unwrap();
    assert_eq!(report.pages_undone, 0);
    let pager = Pager::open(temp.db()).unwrap();
    trees.verify(&pager, &rows);
}
