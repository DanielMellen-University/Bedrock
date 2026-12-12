use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    engine::{Database, EngineError, ExecResult},
    types::Value,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-engine-test-{}-{id}", std::process::id()));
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

fn int(v: i64) -> Value {
    Value::Integer(v)
}

fn text(v: &str) -> Value {
    Value::Text(v.to_string())
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql).unwrap().rows
}

fn setup(db: &mut Database) {
    db.execute_sql(
        "CREATE TABLE staff (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL,
            team TEXT,
            salary REAL,
            age INTEGER
        );
        INSERT INTO staff VALUES
            (1, 'Ada', 'core', 120000, 36),
            (2, 'Grace', 'core', 135000.5, NULL),
            (3, 'Linus', NULL, 99000, 28),
            (4, 'Barbara', 'web', NULL, 51);",
    )
    .unwrap();
}

#[test]
fn execute_sql_returns_one_result_per_statement() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    let results = db
        .execute_sql("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (1), (2); SELECT x FROM t;")
        .unwrap();
    assert_eq!(results.len(), 3);
    assert_eq!(results[1], ExecResult::Inserted(2));
    match &results[2] {
        ExecResult::Rows(result) => assert_eq!(result.rows, vec![vec![int(1)], vec![int(2)]]),
        other => panic!("expected rows, got {other:?}"),
    }
}

#[test]
fn where_handles_comparisons_logic_and_nulls() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    setup(&mut db);
    let ids = |db: &mut Database, condition: &str| -> Vec<i64> {
        rows(db, &format!("SELECT id FROM staff WHERE {condition}"))
            .into_iter()
            .map(|row| match row[0] {
                Value::Integer(v) => v,
                ref other => panic!("unexpected {other:?}"),
            })
            .collect()
    };
    assert_eq!(ids(&mut db, "team = 'core'"), vec![1, 2]);
    assert_eq!(ids(&mut db, "team != 'core'"), vec![4]);
    assert_eq!(ids(&mut db, "team IS NULL"), vec![3]);
    assert_eq!(ids(&mut db, "age >= 36 AND salary < 125000"), vec![1]);
    assert_eq!(ids(&mut db, "age > 50 OR salary > 130000"), vec![2, 4]);
    assert_eq!(ids(&mut db, "NOT (age < 40)"), vec![4]);
    assert_eq!(ids(&mut db, "age IS NOT NULL AND salary IS NULL"), vec![4]);
    assert_eq!(ids(&mut db, "salary / 1000 > 100 + 10"), vec![1, 2]);
    assert_eq!(ids(&mut db, "-age < -30"), vec![1, 4]);
    assert_eq!(ids(&mut db, "age * 2 = 56"), vec![3]);
    assert_eq!(ids(&mut db, "age <= 28 OR age > 100"), vec![3]);
    assert!(ids(&mut db, "age = NULL").is_empty());
}

#[test]
fn projections_compute_named_columns() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    setup(&mut db);
    let result = db
        .query("SELECT name, salary * 1.1 AS raised, age + 1 FROM staff WHERE id IN (1, 4)")
        .unwrap();
    assert_eq!(result.columns, vec!["name", "raised", "age + 1"]);
    assert_eq!(
        result.rows,
        vec![
            vec![text("Ada"), Value::Real(120000.0 * 1.1), int(37)],
            vec![text("Barbara"), Value::Null, int(52)],
        ]
    );
}

#[test]
fn constraint_and_type_errors_leave_the_table_unchanged() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    setup(&mut db);
    let before = rows(&mut db, "SELECT * FROM staff");
    for sql in [
        "INSERT INTO staff VALUES (1, 'Dup', NULL, NULL, NULL)",
        "INSERT INTO staff (id) VALUES (9)",
        "INSERT INTO staff VALUES (9, 'Bad', 'x', 'lots', 1)",
        "INSERT INTO staff VALUES (9, 'Short')",
        "UPDATE staff SET id = 1 WHERE id = 2",
        "UPDATE staff SET name = NULL",
        "UPDATE staff SET age = 'old' WHERE id = 3",
        "DELETE FROM staff WHERE missing = 1",
        "INSERT INTO nowhere VALUES (1)",
    ] {
        assert!(db.execute_sql(sql).is_err(), "{sql}");
    }
    assert_eq!(rows(&mut db, "SELECT * FROM staff"), before);
    assert!(matches!(
        db.execute_sql("INSERT INTO staff VALUES (1, 'Dup', NULL, NULL, NULL)"),
        Err(EngineError::Constraint(_))
    ));
}

#[test]
fn update_and_delete_with_and_without_where() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    setup(&mut db);
    let run = |db: &mut Database, sql: &str| db.execute_sql(sql).unwrap().pop().unwrap();
    assert_eq!(
        run(&mut db, "UPDATE staff SET team = 'ops' WHERE team IS NULL"),
        ExecResult::Updated(1)
    );
    assert_eq!(
        run(&mut db, "UPDATE staff SET age = age + 1"),
        ExecResult::Updated(4)
    );
    assert_eq!(
        rows(&mut db, "SELECT team, age FROM staff WHERE id = 3"),
        vec![vec![text("ops"), int(29)]]
    );
    assert_eq!(
        rows(&mut db, "SELECT age FROM staff WHERE id = 2"),
        vec![vec![Value::Null]]
    );
    assert_eq!(
        run(&mut db, "DELETE FROM staff WHERE age > 40"),
        ExecResult::Deleted(1)
    );
    assert_eq!(run(&mut db, "DELETE FROM staff"), ExecResult::Deleted(3));
    assert!(rows(&mut db, "SELECT * FROM staff").is_empty());
}

#[test]
fn every_change_survives_close_and_reopen() {
    let temp = TempDir::new();
    {
        let mut db = Database::create(temp.db()).unwrap();
        setup(&mut db);
        db.execute_sql("CREATE TABLE log (n INTEGER, note TEXT)")
            .unwrap();
        for chunk in 0..10 {
            let values: Vec<String> = (0..100)
                .map(|i| format!("({}, 'entry number {}')", chunk * 100 + i, chunk * 100 + i))
                .collect();
            db.execute_sql(&format!("INSERT INTO log VALUES {}", values.join(", ")))
                .unwrap();
        }
    }
    {
        let mut db = Database::open(temp.db()).unwrap();
        db.execute_sql(
            "UPDATE staff SET salary = 1 WHERE id = 3;
             DELETE FROM staff WHERE id = 4;
             DELETE FROM log WHERE n % 2 = 1;
             UPDATE log SET note = 'kept' WHERE n < 10;",
        )
        .unwrap();
    }
    let mut db = Database::open(temp.db()).unwrap();
    assert_eq!(
        rows(&mut db, "SELECT id, salary FROM staff"),
        vec![
            vec![int(1), Value::Real(120000.0)],
            vec![int(2), Value::Real(135000.5)],
            vec![int(3), Value::Real(1.0)],
        ]
    );
    let log = rows(&mut db, "SELECT n, note FROM log");
    assert_eq!(log.len(), 500);
    assert_eq!(log[0], vec![int(0), text("kept")]);
    assert_eq!(log[5], vec![int(10), text("entry number 10")]);
    assert_eq!(log[499], vec![int(998), text("entry number 998")]);
}

#[test]
fn dropped_tables_can_be_created_again() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    setup(&mut db);
    db.execute_sql("DROP TABLE staff; CREATE TABLE staff (id INTEGER)")
        .unwrap();
    assert!(rows(&mut db, "SELECT * FROM staff").is_empty());
    db.execute_sql("INSERT INTO staff VALUES (7)").unwrap();
    drop(db);
    let mut db = Database::open(temp.db()).unwrap();
    assert_eq!(rows(&mut db, "SELECT * FROM staff"), vec![vec![int(7)]]);
}
