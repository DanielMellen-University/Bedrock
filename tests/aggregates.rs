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

#[test]
fn group_by_one_column_matches_hand_computed_answers() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT region, COUNT(*), COUNT(qty), SUM(qty), AVG(qty), MIN(qty), MAX(qty) FROM sales GROUP BY region"
        ),
        [
            vec![NULL, int(1), int(1), int(4), real(4.0), int(4), int(4)],
            vec![text("east"), int(1), int(0), NULL, NULL, NULL, NULL],
            vec![
                text("north"),
                int(3),
                int(2),
                int(15),
                real(7.5),
                int(5),
                int(10)
            ],
            vec![
                text("south"),
                int(2),
                int(2),
                int(10),
                real(5.0),
                int(3),
                int(7)
            ],
        ]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT product, COUNT(*), SUM(qty), AVG(price) FROM sales GROUP BY product"
        ),
        [
            vec![text("apple"), int(3), int(17), real(1.5)],
            vec![text("fig"), int(1), NULL, NULL],
            vec![text("pear"), int(3), int(12), real(2.1666666666666665)],
        ]
    );
}

#[test]
fn group_by_several_columns_matches_hand_computed_answers() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT region, product, COUNT(*), SUM(qty) FROM sales GROUP BY region, product"
        ),
        [
            vec![NULL, text("pear"), int(1), int(4)],
            vec![text("east"), text("fig"), int(1), NULL],
            vec![text("north"), text("apple"), int(2), int(10)],
            vec![text("north"), text("pear"), int(1), int(5)],
            vec![text("south"), text("apple"), int(1), int(7)],
            vec![text("south"), text("pear"), int(1), int(3)],
        ]
    );
}

#[test]
fn null_keys_form_one_group_and_all_null_keys_one_group_total() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT k, COUNT(*), COUNT(v) FROM blanks GROUP BY k"
        ),
        [vec![NULL, int(3), int(0)]]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT COUNT(*) FROM sales WHERE region IS NULL GROUP BY region"
        ),
        [vec![int(1)]]
    );
}

#[test]
fn group_by_with_no_input_rows_gives_no_rows() {
    let (_temp, mut db) = sales();
    assert!(rows(&mut db, "SELECT v, COUNT(*) FROM empty GROUP BY v").is_empty());
    assert!(
        rows(
            &mut db,
            "SELECT region, SUM(qty) FROM sales WHERE id > 100 GROUP BY region"
        )
        .is_empty()
    );
    let result = db
        .query("SELECT v, COUNT(*) FROM empty GROUP BY v")
        .unwrap();
    assert_eq!(result.columns, ["v", "COUNT(*)"]);
}

#[test]
fn where_group_by_having_order_by_and_limit_work_together() {
    let (_temp, mut db) = sales();
    assert_eq!(
        rows(
            &mut db,
            "SELECT region, SUM(qty) AS total FROM sales WHERE region IS NOT NULL \
             GROUP BY region HAVING SUM(qty) >= 10 ORDER BY total DESC"
        ),
        [vec![text("north"), int(15)], vec![text("south"), int(10)],]
    );
    assert_eq!(
        rows(
            &mut db,
            "SELECT region, COUNT(*) AS n FROM sales GROUP BY region ORDER BY n DESC, region LIMIT 2"
        ),
        [vec![text("north"), int(3)], vec![text("south"), int(2)]]
    );
}
