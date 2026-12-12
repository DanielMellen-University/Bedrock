use std::{
    fs, io,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    pager::{PAGE_SIZE, Pager},
    recovery::{RecoveryReport, recover_files},
    wal::{HEADER_LEN, Page, Wal, WalPager},
};

const PAGES: u64 = 6;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        loop {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("bedrock-recovery-it-{}-{id}", std::process::id()));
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

    fn wal(&self) -> PathBuf {
        self.0.join("test.wal")
    }

    /// A database of blank pages with an empty log.
    fn create(&self) {
        let mut pager = Pager::create(self.db()).unwrap();
        for _ in 0..PAGES {
            pager.append_page(&blank()).unwrap();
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

    fn page(&self, number: u64) -> Box<Page> {
        let mut pager = Pager::open(self.db()).unwrap();
        let mut page = blank();
        pager.read_page(number, &mut page).unwrap();
        page
    }

    fn recover(&self) -> RecoveryReport {
        recover_files(self.db(), self.wal()).unwrap()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn blank() -> Box<Page> {
    Box::new([0; PAGE_SIZE])
}

fn page(seed: u8) -> Box<Page> {
    Box::new(std::array::from_fn(|i| {
        (i as u8).wrapping_mul(seed | 1).wrapping_add(seed)
    }))
}

/// Log a change to `number` and, when `write` is set, apply it to the database.
fn change(wp: &mut WalPager, tx_id: u64, number: u64, before: &Page, after: &Page, write: bool) {
    wp.log_page_write(tx_id, number, before, after).unwrap();
    if write {
        wp.write_page(number, after).unwrap();
    }
}

#[test]
fn committed_write_that_never_reached_the_database_is_redone() {
    let temp = TempDir::new();
    temp.create();
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    change(&mut wp, 1, 2, &blank(), &page(7), false);
    wp.commit(1).unwrap();
    drop(wp);
    assert_eq!(temp.page(2), blank());

    let report = temp.recover();
    assert_eq!(temp.page(2), page(7));
    assert_eq!(report.committed_txs, 1);
    assert_eq!(report.pages_redone, 1);
    assert_eq!(report.pages_undone, 0);
}

#[test]
fn flushed_write_of_an_unfinished_transaction_is_undone() {
    let temp = TempDir::new();
    temp.create();
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    change(&mut wp, 1, 3, &blank(), &page(8), true);
    wp.sync_log().unwrap();
    wp.sync_store().unwrap();
    drop(wp);
    assert_eq!(temp.page(3), page(8));

    let report = temp.recover();
    assert_eq!(temp.page(3), blank());
    assert_eq!(report.uncommitted_txs, 1);
    assert_eq!(report.committed_txs, 0);
    assert_eq!(report.pages_undone, 1);
}

#[test]
fn aborted_transaction_is_undone() {
    let temp = TempDir::new();
    temp.create();
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    change(&mut wp, 1, 0, &blank(), &page(3), true);
    change(&mut wp, 1, 1, &blank(), &page(4), true);
    wp.abort(1).unwrap();
    wp.sync_store().unwrap();
    drop(wp);
    assert_eq!(temp.page(0), page(3));

    let report = temp.recover();
    assert_eq!(temp.page(0), blank());
    assert_eq!(temp.page(1), blank());
    assert_eq!(report.aborted_txs, 1);
    assert_eq!(report.uncommitted_txs, 0);
    assert_eq!(report.pages_undone, 2);
}

/// Four transactions that overlap in time and share pages.
///
/// Transaction 1 commits. Transaction 2 is still running at the crash and has
/// flushed two pages, one of which transaction 1 committed first. Transaction 3
/// aborts, and transaction 4 commits over the page it touched.
fn run_mixed_workload(temp: &TempDir) {
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    wp.begin(2).unwrap();
    change(&mut wp, 1, 0, &blank(), &page(1), true);
    change(&mut wp, 2, 3, &blank(), &page(3), true);
    change(&mut wp, 1, 1, &blank(), &page(2), false);
    wp.commit(1).unwrap();
    change(&mut wp, 2, 1, &page(2), &page(4), true);
    wp.begin(3).unwrap();
    change(&mut wp, 3, 4, &blank(), &page(5), true);
    wp.abort(3).unwrap();
    wp.begin(4).unwrap();
    change(&mut wp, 4, 4, &page(5), &page(6), false);
    wp.commit(4).unwrap();
    wp.sync_store().unwrap();
}

fn assert_mixed_outcome(temp: &TempDir) {
    let expected = [page(1), page(2), blank(), blank(), page(6), blank()];
    for (number, want) in expected.iter().enumerate() {
        assert!(
            *temp.page(number as u64) == **want,
            "page {number} has the wrong contents"
        );
    }
}

#[test]
fn mixed_transactions_leave_only_committed_data() {
    let temp = TempDir::new();
    temp.create();
    run_mixed_workload(&temp);
    assert_eq!(temp.page(3), page(3));
    assert_eq!(temp.page(1), page(4));

    let report = temp.recover();
    assert_mixed_outcome(&temp);
    assert_eq!(report.committed_txs, 2);
    assert_eq!(report.uncommitted_txs, 1);
    assert_eq!(report.aborted_txs, 1);
    assert_eq!(report.next_tx_id, 5);
}

#[test]
fn recovering_again_gives_the_same_pages() {
    let temp = TempDir::new();
    temp.create();
    run_mixed_workload(&temp);

    let first = temp.recover();
    assert_mixed_outcome(&temp);
    let db_after_first = fs::read(temp.db()).unwrap();
    let second = temp.recover();
    let wal_after_second = fs::read(temp.wal()).unwrap();
    let third = temp.recover();

    assert_eq!(fs::read(temp.db()).unwrap(), db_after_first);
    assert_eq!(fs::read(temp.wal()).unwrap(), wal_after_second);
    assert_mixed_outcome(&temp);
    assert_eq!(second, third);
    assert_eq!(second.uncommitted_txs, 0);
    assert_eq!(
        second.aborted_txs,
        first.aborted_txs + first.uncommitted_txs
    );
    assert_eq!(second.pages_redone, first.pages_redone);
    assert_eq!(second.pages_undone, first.pages_undone);
}

#[test]
fn torn_commit_record_leaves_the_transaction_uncommitted() {
    const COMMIT_FRAME_LEN: u64 = 16 + 9;
    for cut in 1..COMMIT_FRAME_LEN {
        let temp = TempDir::new();
        temp.create();
        let mut wp = temp.open();
        wp.begin(1).unwrap();
        change(&mut wp, 1, 0, &blank(), &page(1), true);
        wp.commit(1).unwrap();
        wp.begin(2).unwrap();
        change(&mut wp, 2, 1, &blank(), &page(2), true);
        wp.commit(2).unwrap();
        wp.sync_store().unwrap();
        drop(wp);
        let len = fs::metadata(temp.wal()).unwrap().len();
        fs::OpenOptions::new()
            .write(true)
            .open(temp.wal())
            .unwrap()
            .set_len(len - cut)
            .unwrap();

        let report = temp.recover();
        assert_eq!(temp.page(0), page(1), "cut {cut}");
        assert_eq!(temp.page(1), blank(), "cut {cut}");
        assert_eq!(report.committed_txs, 1, "cut {cut}");
        assert_eq!(report.uncommitted_txs, 1, "cut {cut}");
        assert_eq!(
            report.discarded_tail_len,
            COMMIT_FRAME_LEN - cut,
            "cut {cut}"
        );
    }
}

#[test]
fn torn_page_write_record_is_dropped() {
    let temp = TempDir::new();
    temp.create();
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    change(&mut wp, 1, 0, &blank(), &page(1), true);
    wp.commit(1).unwrap();
    wp.begin(2).unwrap();
    change(&mut wp, 2, 1, &blank(), &page(2), false);
    wp.sync_log().unwrap();
    drop(wp);
    let len = fs::metadata(temp.wal()).unwrap().len();
    fs::OpenOptions::new()
        .write(true)
        .open(temp.wal())
        .unwrap()
        .set_len(len - 100)
        .unwrap();

    let report = temp.recover();
    assert_eq!(temp.page(0), page(1));
    assert_eq!(temp.page(1), blank());
    assert_eq!(report.committed_txs, 1);
    assert_eq!(report.uncommitted_txs, 1);
    assert_eq!(report.pages_undone, 0);
    assert!(report.discarded_tail_len > 0);
}

#[test]
fn damage_in_the_middle_of_the_log_is_invalid_data() {
    let temp = TempDir::new();
    temp.create();
    let mut wp = temp.open();
    wp.begin(1).unwrap();
    change(&mut wp, 1, 0, &blank(), &page(1), false);
    wp.commit(1).unwrap();
    drop(wp);
    let mut bytes = fs::read(temp.wal()).unwrap();
    bytes[HEADER_LEN + 20] ^= 0xff;
    fs::write(temp.wal(), &bytes).unwrap();
    let db_before = fs::read(temp.db()).unwrap();

    let error = recover_files(temp.db(), temp.wal()).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    assert_eq!(fs::read(temp.db()).unwrap(), db_before);
    assert_eq!(fs::read(temp.wal()).unwrap(), bytes);
}
