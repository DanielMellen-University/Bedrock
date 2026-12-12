//! Item 14: many readers run together, writers go one at a time, and no
//! reader ever sees a half-applied write.

use std::{
    fs,
    path::PathBuf,
    sync::{
        Arc, Barrier,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
};

use bedrock::{shared::SharedDatabase, types::Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("bedrock-shared-{}-{id}", std::process::id()));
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

#[test]
fn readers_run_together_and_shut_out_the_writer() {
    let temp = TempDir::new();
    let db = Arc::new(SharedDatabase::create(temp.db()).unwrap());
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)")
        .unwrap();

    // Two read guards held at the same time: the second reader only gets in
    // while the first still holds its guard, and the writer cannot.
    let held = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let first = {
        let (db, held, release) = (Arc::clone(&db), Arc::clone(&held), Arc::clone(&release));
        thread::spawn(move || {
            let guard = db.read();
            held.wait();
            release.wait();
            guard.query("SELECT id FROM t").unwrap().rows.len()
        })
    };
    held.wait();
    assert_eq!(db.query("SELECT id FROM t").unwrap().rows.len(), 1);
    assert!(db.try_write().is_none(), "writer got in during a read");
    release.wait();
    assert_eq!(first.join().unwrap(), 1);
    assert!(
        db.try_write().is_some(),
        "writer still shut out after reads"
    );
}

#[test]
fn many_readers_during_writes_see_no_torn_reads() {
    let temp = TempDir::new();
    let db = Arc::new(SharedDatabase::create(temp.db()).unwrap());
    db.execute_sql("CREATE TABLE pairs (a INTEGER, b INTEGER)")
        .unwrap();

    // The writer inserts batches where every row has a = b. A torn read
    // would show a row with a != b, or a count that is not a whole batch.
    const BATCHES: i64 = 40;
    const BATCH: i64 = 10;
    let done = Arc::new(AtomicBool::new(false));
    let writer = {
        let (db, done) = (Arc::clone(&db), Arc::clone(&done));
        thread::spawn(move || {
            for batch in 0..BATCHES {
                let values: Vec<String> = (0..BATCH)
                    .map(|i| {
                        let n = batch * BATCH + i;
                        format!("({n}, {n})")
                    })
                    .collect();
                db.execute_sql(&format!("INSERT INTO pairs VALUES {}", values.join(", ")))
                    .unwrap();
            }
            done.store(true, Ordering::Relaxed);
        })
    };

    let readers: Vec<_> = (0..8)
        .map(|_| {
            let (db, done) = (Arc::clone(&db), Arc::clone(&done));
            thread::spawn(move || {
                let mut last_count = 0;
                let mut reads = 0;
                while !done.load(Ordering::Relaxed) {
                    let result = db.query("SELECT a, b FROM pairs").unwrap();
                    assert_eq!(
                        result.rows.len() % BATCH as usize,
                        0,
                        "reader saw a partial batch"
                    );
                    assert!(result.rows.len() >= last_count, "row count went backwards");
                    last_count = result.rows.len();
                    for row in &result.rows {
                        assert_eq!(row[0], row[1], "torn row: {row:?}");
                    }
                    reads += 1;
                }
                reads
            })
        })
        .collect();

    writer.join().unwrap();
    let total_reads: usize = readers.into_iter().map(|r| r.join().unwrap()).sum();
    assert!(total_reads > 0);
    let result = db.query("SELECT COUNT(*) FROM pairs").unwrap();
    assert_eq!(
        result.rows[0][0],
        Value::Integer(BATCHES * BATCH),
        "every batch landed"
    );
}

#[test]
fn execute_sql_mixes_reads_and_writes() {
    let temp = TempDir::new();
    let db = SharedDatabase::create(temp.db()).unwrap();
    let results = db
        .execute_sql(
            "CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (2); \
             SELECT id FROM t ORDER BY id; UPDATE t SET id = id + 10; \
             SELECT id FROM t ORDER BY id",
        )
        .unwrap();
    assert_eq!(results.len(), 5);
    assert_eq!(
        db.query("SELECT id FROM t ORDER BY id").unwrap().rows.len(),
        2
    );
    assert!(db.execute_sql("SELECT * FROM missing").is_err());
    assert!(db.query("INSERT INTO t VALUES (3)").is_err());
}
