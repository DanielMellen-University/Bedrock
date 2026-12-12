use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{engine::Database, types::Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "bedrock-aggregates-test-{}-{id}",
            std::process::id()
        ));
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

fn int(n: i64) -> Value {
    Value::Integer(n)
}

fn real(n: f64) -> Value {
    Value::Real(n)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

const NULL: Value = Value::Null;

/// Seven sales rows with `NULL`s in every column but `id` and `product`.
///
/// | id | region | product | qty  | price |
/// |----|--------|---------|------|-------|
/// | 1  | north  | apple   | 10   | 1.5   |
/// | 2  | north  | pear    | 5    | 2.0   |
/// | 3  | north  | apple   | NULL | 1.5   |
/// | 4  | south  | apple   | 7    | NULL  |
/// | 5  | south  | pear    | 3    | 2.5   |
/// | 6  | NULL   | pear    | 4    | 2.0   |
/// | 7  | east   | fig     | NULL | NULL  |
fn sales() -> (TempDir, Database) {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    db.execute_sql(
        "CREATE TABLE sales (id INTEGER PRIMARY KEY, region TEXT, product TEXT, qty INTEGER, price REAL);
         INSERT INTO sales VALUES
            (1, 'north', 'apple', 10, 1.5),
            (2, 'north', 'pear', 5, 2.0),
            (3, 'north', 'apple', NULL, 1.5),
            (4, 'south', 'apple', 7, NULL),
            (5, 'south', 'pear', 3, 2.5),
            (6, NULL, 'pear', 4, 2.0),
            (7, 'east', 'fig', NULL, NULL);
         CREATE TABLE empty (id INTEGER, v INTEGER);
         CREATE TABLE blanks (id INTEGER, v INTEGER, k TEXT);
         INSERT INTO blanks VALUES (1, NULL, NULL), (2, NULL, NULL), (3, NULL, NULL);",
    )
    .unwrap();
    (temp, db)
}

fn rows(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
    db.query(sql).unwrap().rows
}

#[test]
fn whole_table_aggregates_match_hand_computed_answers() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), COUNT(qty), SUM(qty), AVG(qty), MIN(qty), MAX(qty) FROM sales"
        ),
        [vec![int(7), int(5), int(29), real(5.8), int(3), int(10)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(price), SUM(price), AVG(price), MIN(price), MAX(price) FROM sales"
        ),
        [vec![int(5), real(9.5), real(1.9), real(1.5), real(2.5)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(region), MIN(region), MAX(region), MIN(product), MAX(product) FROM sales"
        ),
        [vec![
            int(6),
            text("east"),
            text("south"),
            text("apple"),
            text("pear")
        ]]
    );
}

#[test]
fn aggregates_ignore_rows_with_nulls_in_the_argument_only() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT SUM(qty * price), COUNT(qty * price) FROM sales"
        ),
        [vec![real(40.5), int(4)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), SUM(qty) FROM sales WHERE region = 'north'"
        ),
        [vec![int(3), int(15)]]
    );
}

#[test]
fn distinct_aggregates_fold_each_value_once() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(DISTINCT region), COUNT(DISTINCT product), COUNT(DISTINCT qty), SUM(DISTINCT price), COUNT(region) FROM sales"
        ),
        [vec![int(3), int(3), int(5), real(6.0), int(6)]]
    );
}

#[test]
fn an_empty_table_or_empty_filter_gives_one_row() {
    let (_temp, mut db) = sales();
    let expected = vec![int(0), int(0), NULL, NULL, NULL, NULL];
    let columns = "COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v)";
    assert_eq!(
        rows(&mut db, &format!("SELECT {columns} FROM empty")),
        vec![expected.clone()]
    );
    assert_eq!(
        rows(&mut db, &format!("SELECT {columns} FROM empty WHERE v > 1")),
        [expected]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), SUM(qty), MAX(region) FROM sales WHERE id > 100"
        ),
        [vec![int(0), NULL, NULL]]
    );
}

#[test]
fn a_column_of_only_nulls_counts_rows_but_not_values() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*), COUNT(v), SUM(v), AVG(v), MIN(v), MAX(v) FROM blanks"
        ),
        [vec![int(3), int(0), NULL, NULL, NULL, NULL]]
    );
}
