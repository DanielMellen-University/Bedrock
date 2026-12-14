//! Item 20: MVCC. A reader keeps seeing its snapshot while a writer commits
//! newer rows, and readers and writers never wait for each other.

use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    engine::QueryResult,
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
