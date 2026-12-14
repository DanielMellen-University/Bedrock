//! Item 20: MVCC. A reader keeps seeing its snapshot while a writer commits
//! newer rows, and readers and writers never wait for each other.

use std::{
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use bedrock::{
    engine::{Database, QueryResult},
    mvcc::{MvccDatabase, Snapshot},
    types::Value,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-mvcc-it-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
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

fn rows(result: QueryResult) -> Vec<Vec<Value>> {
    result.rows
}

fn read(snapshot: &Snapshot, sql: &str) -> Vec<Vec<Value>> {
    rows(snapshot.query(sql).unwrap())
}

fn int(i: i64) -> Value {
    Value::Integer(i)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

fn accounts(temp: &TempDir) -> MvccDatabase {
    let db = MvccDatabase::create(temp.db()).unwrap();
    db.execute_sql(
        "CREATE TABLE accounts (id INTEGER PRIMARY KEY, owner TEXT, balance INTEGER); \
         INSERT INTO accounts VALUES (1, 'ada', 100), (2, 'bob', 50), (3, 'cy', 75)",
    )
    .unwrap();
    db
}

const ALL: &str = "SELECT id, owner, balance FROM accounts ORDER BY id";

#[test]
fn a_reader_keeps_its_snapshot_through_updates_deletes_and_inserts() {
    let temp = TempDir::new();
    let db = accounts(&temp);
    let reader = db.snapshot().unwrap();
    let before = read(&reader, ALL);
    assert_eq!(
        before,
        vec![
            vec![int(1), text("ada"), int(100)],
            vec![int(2), text("bob"), int(50)],
            vec![int(3), text("cy"), int(75)],
        ]
    );
    for sql in [
        "UPDATE accounts SET balance = balance - 30 WHERE id = 1",
        "UPDATE accounts SET balance = balance + 30 WHERE id = 2",
        "DELETE FROM accounts WHERE id = 3",
        "INSERT INTO accounts VALUES (4, 'dee', 10)",
        "UPDATE accounts SET owner = 'ADA' WHERE id = 1",
    ] {
        db.execute_sql(sql).unwrap();
        assert_eq!(read(&reader, ALL), before, "after {sql}");
        assert_eq!(
            read(&reader, "SELECT SUM(balance), COUNT(*) FROM accounts"),
            vec![vec![int(225), int(3)]]
        );
    }

    let fresh = db.snapshot().unwrap();
    assert!(fresh.timestamp() > reader.timestamp());
    assert_eq!(
        read(&fresh, ALL),
        vec![
            vec![int(1), text("ADA"), int(70)],
            vec![int(2), text("bob"), int(80)],
            vec![int(4), text("dee"), int(10)],
        ]
    );
    assert_eq!(read(&reader, ALL), before, "the old reader is unchanged");
}

#[test]
fn a_new_reader_sees_every_commit_before_it_and_none_after() {
    let temp = TempDir::new();
    let db = accounts(&temp);
    let mut readers = Vec::new();
    for round in 0..5 {
        readers.push((round, db.snapshot().unwrap()));
        db.execute_sql(&format!(
            "INSERT INTO accounts VALUES ({}, 'n{round}', {round})",
            10 + round
        ))
        .unwrap();
    }
    for (round, reader) in &readers {
        let count = read(reader, "SELECT COUNT(*) FROM accounts");
        assert_eq!(count, vec![vec![int(3 + round)]], "reader {round}");
    }
    assert_eq!(
        rows(db.query("SELECT COUNT(*) FROM accounts").unwrap()),
        vec![vec![int(8)]]
    );
}

#[test]
fn indexed_lookups_and_joins_read_the_snapshot_too() {
    let temp = TempDir::new();
    let db = accounts(&temp);
    db.execute_sql(
        "CREATE INDEX accounts_balance ON accounts (balance); \
         CREATE TABLE notes (account INTEGER, body TEXT); \
         INSERT INTO notes VALUES (1, 'first'), (2, 'second'), (3, 'third')",
    )
    .unwrap();
    let values: Vec<String> = (10..300)
        .map(|i| format!("({i}, 'user{i}', {})", i % 40))
        .collect();
    db.execute_sql(&format!(
        "INSERT INTO accounts VALUES {}",
        values.join(", ")
    ))
    .unwrap();
    let reader = db.snapshot().unwrap();
    let indexed = "SELECT id FROM accounts WHERE balance = 25 ORDER BY id";
    let scanned = "SELECT id FROM accounts WHERE balance + 0 = 25 ORDER BY id";
    let joined = "SELECT a.owner, n.body FROM accounts AS a \
                  INNER JOIN notes AS n ON n.account = a.id ORDER BY a.id";
    assert!(
        reader
            .explain(indexed)
            .unwrap()
            .starts_with("SEARCH accounts USING INDEX")
    );
    let before = (read(&reader, indexed), read(&reader, joined));
    assert_eq!(before.0, read(&reader, scanned));
    assert_eq!(before.0.len(), 7);

    db.execute_sql(
        "UPDATE accounts SET balance = 25 WHERE balance = 5; \
         DELETE FROM accounts WHERE balance = 25 AND id % 3 = 0; \
         UPDATE accounts SET owner = 'gone' WHERE id = 2; \
         DELETE FROM notes WHERE account = 1; \
         INSERT INTO notes VALUES (2, 'extra')",
    )
    .unwrap();
    db.execute_sql("DROP INDEX accounts_balance").unwrap();
    db.execute_sql("CREATE INDEX accounts_owner ON accounts (owner)")
        .unwrap();

    assert_eq!(read(&reader, indexed), before.0);
    assert_eq!(read(&reader, scanned), before.0);
    assert_eq!(read(&reader, joined), before.1);
    assert!(reader.catalog().index("accounts_owner").is_none());

    let fresh = db.snapshot().unwrap();
    assert_eq!(fresh.explain(indexed).unwrap(), "SCAN accounts");
    let now = read(&fresh, scanned);
    assert_eq!(
        now.len(),
        9,
        "14 rows now have balance 25 and 5 were deleted"
    );
    assert!(
        now.iter()
            .all(|row| matches!(row[0], Value::Integer(id) if id % 3 != 0))
    );
    assert_eq!(
        read(&fresh, joined),
        vec![
            vec![text("gone"), text("second")],
            vec![text("gone"), text("extra")],
            vec![text("cy"), text("third")],
        ]
    );
}

const PATIENCE: Duration = Duration::from_secs(20);

#[test]
fn a_reader_does_not_wait_for_an_open_write() {
    let temp = TempDir::new();
    let db = Arc::new(accounts(&temp));
    let (opened, wait_opened) = mpsc::channel();
    let (finish, wait_finish) = mpsc::channel::<()>();
    let writer = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            let mut tx = db.begin_write();
            tx.execute_sql("UPDATE accounts SET balance = 0").unwrap();
            opened.send(()).unwrap();
            wait_finish.recv().unwrap();
            tx.commit()
        })
    };
    wait_opened.recv_timeout(PATIENCE).unwrap();
    let (answer, wait_answer) = mpsc::channel();
    let reader = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            let snapshot = db.snapshot().unwrap();
            answer
                .send(read(&snapshot, "SELECT SUM(balance) FROM accounts"))
                .unwrap();
        })
    };
    let seen = wait_answer
        .recv_timeout(PATIENCE)
        .expect("the reader finished while the write was still open");
    assert_eq!(seen, vec![vec![int(225)]]);
    reader.join().unwrap();
    finish.send(()).unwrap();
    writer.join().unwrap();
    assert_eq!(
        rows(db.query("SELECT SUM(balance) FROM accounts").unwrap()),
        vec![vec![int(0)]]
    );
}

#[test]
fn the_writer_does_not_wait_for_an_open_snapshot() {
    let temp = TempDir::new();
    let db = Arc::new(accounts(&temp));
    let (holding, wait_holding) = mpsc::channel();
    let (check, wait_check) = mpsc::channel::<()>();
    let reader = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            let snapshot = db.snapshot().unwrap();
            let before = read(&snapshot, ALL);
            holding.send(()).unwrap();
            wait_check.recv().unwrap();
            assert_eq!(read(&snapshot, ALL), before);
        })
    };
    wait_holding.recv_timeout(PATIENCE).unwrap();
    let (done, wait_done) = mpsc::channel();
    let writer = {
        let db = Arc::clone(&db);
        thread::spawn(move || {
            for i in 0..50 {
                db.execute_sql(&format!("UPDATE accounts SET balance = {i}"))
                    .unwrap();
            }
            done.send(db.committed()).unwrap();
        })
    };
    let committed = wait_done
        .recv_timeout(PATIENCE)
        .expect("the writer committed while the snapshot was held");
    writer.join().unwrap();
    assert_eq!(db.open_snapshots(), 1);
    check.send(()).unwrap();
    reader.join().unwrap();
    assert_eq!(db.open_snapshots(), 0);
    assert_eq!(db.saved_versions(), 0);
    assert!(committed >= 50);
}

#[test]
fn concurrent_readers_never_see_half_a_transfer() {
    let temp = TempDir::new();
    let db = Arc::new(accounts(&temp));
    let values: Vec<String> = (10..200).map(|i| format!("({i}, 'u{i}', 100)")).collect();
    db.execute_sql(&format!(
        "INSERT INTO accounts VALUES {}",
        values.join(", ")
    ))
    .unwrap();
    let total = 225 + 190 * 100;
    let stop = Arc::new(AtomicBool::new(false));
    let readers: Vec<_> = (0..4)
        .map(|_| {
            let db = Arc::clone(&db);
            let stop = Arc::clone(&stop);
            thread::spawn(move || {
                let mut snapshots = 0;
                while !stop.load(Ordering::Relaxed) || snapshots < 5 {
                    let snapshot = db.snapshot().unwrap();
                    let sum = "SELECT SUM(balance), COUNT(*) FROM accounts";
                    let first = read(&snapshot, sum);
                    assert_eq!(first, vec![vec![int(total), int(193)]]);
                    let rows = read(&snapshot, ALL);
                    thread::yield_now();
                    assert_eq!(read(&snapshot, ALL), rows, "repeated reads match");
                    snapshots += 1;
                }
                snapshots
            })
        })
        .collect();
    for i in 0..150i64 {
        let from = 10 + i % 190;
        let to = 10 + (i * 7 + 3) % 190;
        let mut tx = db.begin_write();
        tx.execute_sql(&format!(
            "UPDATE accounts SET balance = balance - 5 WHERE id = {from}"
        ))
        .unwrap();
        tx.execute_sql(&format!(
            "UPDATE accounts SET balance = balance + 5 WHERE id = {to}"
        ))
        .unwrap();
        tx.commit();
    }
    stop.store(true, Ordering::Relaxed);
    for reader in readers {
        assert!(reader.join().unwrap() >= 5);
    }
    assert_eq!(db.saved_versions(), 0);
}

/// A small seeded generator so failures repeat.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> i64 {
        (self.next() % n) as i64
    }
}

#[test]
fn collection_never_drops_a_version_an_open_snapshot_reads() {
    for seed in 1..=6u64 {
        let temp = TempDir::new();
        let db = MvccDatabase::create(temp.db()).unwrap();
        db.execute_sql(
            "CREATE TABLE t (id INTEGER, tag TEXT, n INTEGER); CREATE INDEX t_tag ON t (tag)",
        )
        .unwrap();
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let queries = [
            "SELECT id, tag, n FROM t ORDER BY id, tag, n",
            "SELECT tag, COUNT(*), SUM(n) FROM t GROUP BY tag ORDER BY tag",
            "SELECT id FROM t WHERE tag = 'k3' ORDER BY id, n",
        ];
        let mut open: Vec<(Snapshot, Vec<Vec<Vec<Value>>>)> = Vec::new();
        for step in 0..120 {
            let sql = match rng.below(4) {
                0 | 1 => {
                    let values: Vec<String> = (0..1 + rng.below(30))
                        .map(|_| format!("({}, 'k{}', {})", rng.below(500), rng.below(8), step))
                        .collect();
                    format!("INSERT INTO t VALUES {}", values.join(", "))
                }
                2 => format!(
                    "UPDATE t SET n = n + 1, tag = 'k{}' WHERE id % 7 = {}",
                    rng.below(8),
                    rng.below(7)
                ),
                _ => format!("DELETE FROM t WHERE id % 11 = {}", rng.below(11)),
            };
            db.execute_sql(&sql).unwrap();
            if rng.below(3) == 0 {
                let snapshot = db.snapshot().unwrap();
                let seen = queries.iter().map(|q| read(&snapshot, q)).collect();
                open.push((snapshot, seen));
            }
            if !open.is_empty() && rng.below(4) == 0 {
                let at = rng.below(open.len() as u64) as usize;
                open.swap_remove(at);
            }
            for (snapshot, seen) in &open {
                for (query, expected) in queries.iter().zip(seen) {
                    assert_eq!(
                        &read(snapshot, query),
                        expected,
                        "seed {seed} step {step} snapshot {} {query}",
                        snapshot.timestamp()
                    );
                }
            }
        }
        assert!(db.saved_versions() > 0 || open.is_empty());
        open.clear();
        assert_eq!(db.saved_versions(), 0, "seed {seed}");
    }
}

#[test]
fn table_changes_after_a_snapshot_are_invisible_to_it() {
    let temp = TempDir::new();
    let db = accounts(&temp);
    let reader = db.snapshot().unwrap();
    db.execute_sql(
        "CREATE TABLE later (x INTEGER); INSERT INTO later VALUES (1); DROP TABLE accounts",
    )
    .unwrap();
    assert_eq!(
        read(&reader, "SELECT COUNT(*) FROM accounts"),
        vec![vec![int(3)]]
    );
    assert!(reader.query("SELECT * FROM later").is_err());
    let fresh = db.snapshot().unwrap();
    assert!(fresh.query("SELECT * FROM accounts").is_err());
    assert_eq!(read(&fresh, "SELECT x FROM later"), vec![vec![int(1)]]);
}

#[test]
fn snapshots_move_between_threads() {
    fn shareable<T: Send + Sync + 'static>() {}
    shareable::<MvccDatabase>();
    shareable::<Snapshot>();
    let temp = TempDir::new();
    let db = accounts(&temp);
    let snapshot = db.snapshot().unwrap();
    db.execute_sql("DELETE FROM accounts").unwrap();
    let count = thread::spawn(move || read(&snapshot, "SELECT COUNT(*) FROM accounts"))
        .join()
        .unwrap();
    assert_eq!(count, vec![vec![int(3)]]);
}

const WORKER_DIR_ENV: &str = "BEDROCK_MVCC_WORKER_DIR";
const ROWS: i64 = 20;

/// What the table holds after `k` commits of the worker.
fn after_commits(k: i64) -> Vec<Vec<Value>> {
    (k..ROWS)
        .chain(101..=100 + k)
        .map(|id| vec![int(id), int(k)])
        .collect()
}

/// The child process: commits one transaction at a time, holding a snapshot
/// from before each one so old row versions stay in memory, and waits for
/// a line on stdin before the next commit.
fn mvcc_work(dir: &Path) {
    let db = MvccDatabase::create(dir.join("test.db")).unwrap();
    let values: Vec<String> = (0..ROWS).map(|id| format!("({id}, 0)")).collect();
    db.execute_sql(&format!(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, n INTEGER); CREATE INDEX t_n ON t (n); \
         INSERT INTO t VALUES {}",
        values.join(", ")
    ))
    .unwrap();
    let mut held = Vec::new();
    let mut stdin = std::io::stdin().lock();
    for k in 1..ROWS {
        held.push(db.snapshot().unwrap());
        db.execute_sql(&format!(
            "UPDATE t SET n = {k}; DELETE FROM t WHERE id = {}; INSERT INTO t VALUES ({}, {k})",
            k - 1,
            100 + k
        ))
        .unwrap();
        for (age, snapshot) in held.iter().enumerate() {
            let seen = rows(snapshot.query("SELECT id, n FROM t ORDER BY id").unwrap());
            assert_eq!(seen, after_commits(age as i64));
        }
        println!("commit {k} {}", db.saved_versions());
        let mut line = String::new();
        stdin.read_line(&mut line).unwrap();
    }
}

/// Entry point for the child process. Does nothing in a normal test run.
#[test]
fn mvcc_crash_worker() {
    if let Ok(dir) = std::env::var(WORKER_DIR_ENV) {
        mvcc_work(Path::new(&dir));
    }
}

#[test]
fn a_crash_with_old_versions_in_memory_reopens_at_the_last_commit() {
    for kill_after in [1, 7, ROWS - 1] {
        let temp = TempDir::new();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "mvcc_crash_worker",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(WORKER_DIR_ENV, &temp.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let mut acked = 0;
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            let Some((_, rest)) = line.split_once("commit ") else {
                continue;
            };
            let (k, versions) = rest.split_once(' ').unwrap();
            acked = k.parse().unwrap();
            assert!(
                versions.parse::<usize>().unwrap() > 0,
                "old versions are held"
            );
            if acked == kill_after {
                child.kill().unwrap();
                break;
            }
            writeln!(input, "go").unwrap();
        }
        child.wait().unwrap();
        assert_eq!(acked, kill_after, "the worker stopped early");

        let reopened = Database::open(temp.db()).unwrap();
        let want = after_commits(kill_after);
        let scan = "SELECT id, n FROM t ORDER BY id";
        assert_eq!(rows(reopened.query(scan).unwrap()), want);
        let indexed = format!("SELECT id, n FROM t WHERE n = {kill_after} ORDER BY id");
        assert!(reopened.explain(&indexed).unwrap().starts_with("SEARCH"));
        assert_eq!(rows(reopened.query(&indexed).unwrap()), want);
        drop(reopened);

        let db = MvccDatabase::open(temp.db()).unwrap();
        assert_eq!(db.saved_versions(), 0);
        let snapshot = db.snapshot().unwrap();
        db.execute_sql("DELETE FROM t").unwrap();
        assert_eq!(rows(snapshot.query(scan).unwrap()), want);
    }
}
