use std::{
    collections::BTreeSet,
    fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use bedrock::{
    pager::{PAGE_SIZE, Pager},
    recovery::{RecoveryReport, recover_files},
    wal::{HEADER_LEN, Page, Record, Wal, WalPager},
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

// Crash test. A child process runs a fixed, seeded series of transactions
// against a database and is killed part way through. The parent then
// recovers the files and checks them against what the series says each
// committed transaction wrote.

const WORKER_DIR_ENV: &str = "BEDROCK_CRASH_WORKER_DIR";
const WORKER_SEED_ENV: &str = "BEDROCK_CRASH_WORKER_SEED";
const TX_COUNT: u64 = 20;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Flush {
    Never,
    Now,
    AfterCommit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum End {
    Commit,
    Abort,
    Open,
}

struct TxPlan {
    id: u64,
    writes: Vec<(u64, Flush)>,
    end: End,
}

/// The transactions a worker with this seed runs, in order. The last one is
/// never finished.
fn plan(seed: u64) -> Vec<TxPlan> {
    let mut rng = Rng(seed);
    (1..=TX_COUNT)
        .map(|id| {
            let mut pages = Vec::new();
            for _ in 0..1 + rng.below(3) {
                let number = rng.below(PAGES);
                if !pages.contains(&number) {
                    pages.push(number);
                }
            }
            let writes = pages
                .into_iter()
                .map(|number| {
                    let flush = match rng.below(3) {
                        0 => Flush::Never,
                        1 => Flush::Now,
                        _ => Flush::AfterCommit,
                    };
                    (number, flush)
                })
                .collect();
            let end = match rng.below(10) {
                _ if id == TX_COUNT => End::Open,
                0..=6 => End::Commit,
                _ => End::Abort,
            };
            TxPlan { id, writes, end }
        })
        .collect()
}

/// What transaction `tx_id` writes to page `number`.
fn tx_page(tx_id: u64, number: u64) -> Box<Page> {
    let mut page: Box<Page> = Box::new(std::array::from_fn(|i| {
        (tx_id.wrapping_mul(131) + number.wrapping_mul(31) + i as u64 * 7) as u8
    }));
    page[..8].copy_from_slice(&tx_id.to_le_bytes());
    page[8..16].copy_from_slice(&number.to_le_bytes());
    page
}

/// The database after exactly the transactions in `committed`.
fn expected_pages(plan: &[TxPlan], committed: &BTreeSet<u64>) -> Vec<Box<Page>> {
    let mut pages: Vec<Box<Page>> = (0..PAGES).map(|_| blank()).collect();
    for tx in plan.iter().filter(|tx| committed.contains(&tx.id)) {
        for &(number, _) in &tx.writes {
            pages[number as usize] = tx_page(tx.id, number);
        }
    }
    pages
}

/// Number of progress lines a worker prints when nothing stops it.
fn event_count(plan: &[TxPlan]) -> u64 {
    plan.iter()
        .map(|tx| {
            let deferred = match tx.end {
                End::Commit => tx
                    .writes
                    .iter()
                    .filter(|w| w.1 == Flush::AfterCommit)
                    .count(),
                _ => 0,
            };
            (2 + tx.writes.len() + deferred) as u64
        })
        .sum()
}

fn event(kind: &str, tx_id: u64, rng: &mut Rng) {
    println!("ev {kind} {tx_id}");
    std::thread::sleep(Duration::from_micros(rng.below(400)));
}

fn work(dir: &Path, seed: u64) {
    let mut wp = WalPager::new(
        Pager::open(dir.join("test.db")).unwrap(),
        Wal::open(dir.join("test.wal")).unwrap(),
    );
    let mut rng = Rng(seed ^ 0x5eed);
    let mut current: Vec<Box<Page>> = (0..PAGES).map(|_| blank()).collect();
    for tx in plan(seed) {
        wp.begin(tx.id).unwrap();
        event("b", tx.id, &mut rng);
        for &(number, flush) in &tx.writes {
            let after = tx_page(tx.id, number);
            let before = std::mem::replace(&mut current[number as usize], after.clone());
            change(&mut wp, tx.id, number, &before, &after, flush == Flush::Now);
            event("w", tx.id, &mut rng);
        }
        match tx.end {
            End::Commit => {
                wp.commit(tx.id).unwrap();
                event("c", tx.id, &mut rng);
                for &(number, flush) in &tx.writes {
                    if flush == Flush::AfterCommit {
                        wp.write_page(number, &tx_page(tx.id, number)).unwrap();
                        event("f", tx.id, &mut rng);
                    }
                }
            }
            End::Abort => {
                wp.abort(tx.id).unwrap();
                event("a", tx.id, &mut rng);
            }
            End::Open => event("o", tx.id, &mut rng),
        }
        if tx.id % 4 == 0 {
            wp.sync_store().unwrap();
        }
    }
}

/// Entry point for the child process. Does nothing in a normal test run.
#[test]
fn crash_worker() {
    let (Ok(dir), Ok(seed)) = (
        std::env::var(WORKER_DIR_ENV),
        std::env::var(WORKER_SEED_ENV),
    ) else {
        return;
    };
    work(Path::new(&dir), seed.parse().unwrap());
}

/// Run a worker and return the transactions it reported committed.
///
/// With `kill_after`, the worker is killed once it has printed that many
/// progress lines.
fn run_worker(temp: &TempDir, seed: u64, kill_after: Option<u64>) -> BTreeSet<u64> {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_worker", "--nocapture", "--test-threads=1"])
        .env(WORKER_DIR_ENV, &temp.0)
        .env(WORKER_SEED_ENV, seed.to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut acked = BTreeSet::new();
    let mut seen = 0;
    let mut killed = false;
    if kill_after == Some(0) {
        child.kill().unwrap();
        killed = true;
    }
    while let Some(Ok(line)) = lines.next() {
        let Some(rest) = line.strip_prefix("ev ") else {
            continue;
        };
        seen += 1;
        if let Some(id) = rest.strip_prefix("c ") {
            acked.insert(id.parse().unwrap());
        }
        if !killed && Some(seen) == kill_after {
            child.kill().unwrap();
            killed = true;
        }
    }
    let status = child.wait().unwrap();
    if !killed {
        assert!(status.success(), "worker failed");
    }
    acked
}

/// Recover the files a worker left behind and check them against the plan.
fn check_after_crash(temp: &TempDir, plan: &[TxPlan], acked: &BTreeSet<u64>) {
    let logged: BTreeSet<u64> = Wal::open(temp.wal())
        .unwrap()
        .read_all()
        .unwrap()
        .iter()
        .filter_map(|log| match log.record {
            Record::Commit { tx_id } => Some(tx_id),
            _ => None,
        })
        .collect();
    assert!(
        acked.is_subset(&logged),
        "a reported commit is missing from the log"
    );
    let unreported: Vec<u64> = logged.difference(acked).copied().collect();
    assert!(
        unreported.len() <= 1,
        "more than one commit the worker never reported"
    );
    for id in &unreported {
        let tx = plan.iter().find(|tx| tx.id == *id).unwrap();
        assert!(tx.end == End::Commit);
    }

    let first = temp.recover();
    assert_eq!(first.committed_txs, logged.len() as u64);
    let expected = expected_pages(plan, &logged);
    for (number, want) in expected.iter().enumerate() {
        assert!(
            *temp.page(number as u64) == **want,
            "page {number} does not hold exactly the committed data"
        );
    }

    let second = temp.recover();
    assert_eq!(second.pages_redone, first.pages_redone);
    assert_eq!(second.pages_undone, first.pages_undone);
    for (number, want) in expected.iter().enumerate() {
        assert!(
            *temp.page(number as u64) == **want,
            "page {number} changed on second recovery"
        );
    }
}

#[test]
fn worker_that_runs_to_the_end_recovers_to_its_committed_data() {
    let temp = TempDir::new();
    temp.create();
    let acked = run_worker(&temp, 99, None);
    let plan = plan(99);
    let expected_commits: BTreeSet<u64> = plan
        .iter()
        .filter(|tx| tx.end == End::Commit)
        .map(|tx| tx.id)
        .collect();
    assert_eq!(acked, expected_commits);
    check_after_crash(&temp, &plan, &acked);
}

#[test]
fn killing_the_writer_at_any_point_never_loses_or_leaks_data() {
    const RUNS: u64 = 16;
    let mut commits_seen = 0;
    for run in 0..RUNS {
        let seed = run + 1;
        let plan = plan(seed);
        let total = event_count(&plan);
        let mut rng = Rng(seed.wrapping_mul(7919));
        let kill_after = run * total / RUNS + rng.below(total / RUNS + 1);

        let temp = TempDir::new();
        temp.create();
        let acked = run_worker(&temp, seed, Some(kill_after));
        commits_seen += acked.len();
        check_after_crash(&temp, &plan, &acked);
    }
    assert!(commits_seen > 0, "no run got far enough to commit anything");
}

#[test]
fn recovery_of_an_empty_log_changes_nothing() {
    let temp = TempDir::new();
    temp.create();
    let db_before = fs::read(temp.db()).unwrap();
    let report = temp.recover();
    assert_eq!(report.records_scanned, 0);
    assert_eq!(report.next_tx_id, 1);
    assert_eq!(fs::read(temp.db()).unwrap(), db_before);
}

#[test]
fn new_work_after_recovery_survives_the_next_crash() {
    let temp = TempDir::new();
    temp.create();
    run_mixed_workload(&temp);
    let report = temp.recover();

    let mut wp = temp.open();
    let tx_id = report.next_tx_id;
    wp.begin(tx_id).unwrap();
    change(&mut wp, tx_id, 3, &blank(), &page(9), false);
    change(&mut wp, tx_id, 4, &page(6), &page(10), true);
    wp.commit(tx_id).unwrap();
    drop(wp);

    temp.recover();
    assert_eq!(temp.page(3), page(9));
    assert_eq!(temp.page(4), page(10));
    assert_eq!(temp.page(0), page(1));
    assert_eq!(temp.page(1), page(2));
}
