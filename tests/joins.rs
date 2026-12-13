use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    engine::{Database, EngineError},
    eval::EvalError,
    types::Value,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-joins-test-{}-{id}", std::process::id()));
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

fn shop(temp: &TempDir) -> Database {
    let mut db = Database::create(temp.db()).unwrap();
    db.execute_sql(
        "CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT, city TEXT);
         INSERT INTO customers VALUES
             (1, 'Ada', 'Calgary'), (2, 'Bob', 'Edmonton'), (3, 'Cy', 'Calgary'), (4, 'Dee', NULL);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, customer_id INTEGER, total INTEGER);
         INSERT INTO orders VALUES
             (10, 1, 50), (11, 1, 30), (12, 2, 20), (13, NULL, 99), (14, 9, 5);
         CREATE TABLE items (order_id INTEGER, sku TEXT, qty INTEGER);
         INSERT INTO items VALUES (10, 'pen', 2), (10, 'ink', 1), (12, 'pad', 5), (13, 'pen', 1);
         CREATE TABLE employees (id INTEGER PRIMARY KEY, name TEXT, manager_id INTEGER);
         INSERT INTO employees VALUES (1, 'Root', NULL), (2, 'Ann', 1), (3, 'Ben', 1), (4, 'Cal', 2);",
    )
    .unwrap();
    db
}

/// A result cell written as text so expected rows read like a table.
fn cell(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Real(n) => n.to_string(),
        Value::Text(s) => s.clone(),
        Value::Blob(bytes) => format!("{bytes:?}"),
    }
}

fn rows(db: &Database, sql: &str) -> Vec<Vec<String>> {
    db.query(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"))
        .rows
        .iter()
        .map(|row| row.iter().map(cell).collect())
        .collect()
}

fn table(expected: &[&[&str]]) -> Vec<Vec<String>> {
    expected
        .iter()
        .map(|row| row.iter().map(|s| s.to_string()).collect())
        .collect()
}

#[test]
fn inner_join_keeps_only_matching_pairs() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let expected = table(&[&["Ada", "10"], &["Ada", "11"], &["Bob", "12"]]);
    for sql in [
        "SELECT c.name, o.id FROM customers c JOIN orders o ON o.customer_id = c.id ORDER BY o.id",
        "SELECT c.name, o.id FROM customers AS c INNER JOIN orders AS o ON c.id = o.customer_id ORDER BY o.id",
        "SELECT customers.name, orders.id FROM customers JOIN orders ON orders.customer_id = customers.id",
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn left_join_pads_customers_without_orders() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let expected = table(&[
        &["Ada", "10"],
        &["Ada", "11"],
        &["Bob", "12"],
        &["Cy", "NULL"],
        &["Dee", "NULL"],
    ]);
    for sql in [
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer_id = c.id",
        "SELECT c.name, o.id FROM customers c LEFT OUTER JOIN orders o ON o.customer_id = c.id ORDER BY c.id, o.id",
    ] {
        assert_eq!(rows(&db, sql), expected, "{sql}");
    }
}

#[test]
fn on_filters_during_the_join_and_where_filters_after() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let on = rows(
        &db,
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o
         ON o.customer_id = c.id AND o.total > 25",
    );
    assert_eq!(
        on,
        table(&[
            &["Ada", "10"],
            &["Ada", "11"],
            &["Bob", "NULL"],
            &["Cy", "NULL"],
            &["Dee", "NULL"],
        ])
    );
    let filtered = rows(
        &db,
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o
         ON o.customer_id = c.id WHERE o.total > 25",
    );
    assert_eq!(filtered, table(&[&["Ada", "10"], &["Ada", "11"]]));
    let missing = rows(
        &db,
        "SELECT c.name FROM customers c LEFT JOIN orders o
         ON o.customer_id = c.id WHERE o.id IS NULL",
    );
    assert_eq!(missing, table(&[&["Cy"], &["Dee"]]));
}

#[test]
fn joins_chain_across_three_tables() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let inner = rows(
        &db,
        "SELECT c.name, o.id, i.sku FROM customers c
         JOIN orders o ON o.customer_id = c.id
         JOIN items i ON i.order_id = o.id
         ORDER BY o.id, i.sku",
    );
    assert_eq!(
        inner,
        table(&[
            &["Ada", "10", "ink"],
            &["Ada", "10", "pen"],
            &["Bob", "12", "pad"]
        ])
    );
    let mixed = rows(
        &db,
        "SELECT c.name, o.id, i.sku FROM customers c
         JOIN orders o ON o.customer_id = c.id
         LEFT JOIN items i ON i.order_id = o.id
         ORDER BY o.id, i.sku",
    );
    assert_eq!(
        mixed,
        table(&[
            &["Ada", "10", "ink"],
            &["Ada", "10", "pen"],
            &["Ada", "11", "NULL"],
            &["Bob", "12", "pad"],
        ])
    );
    let outer = rows(
        &db,
        "SELECT c.name, o.id, i.sku FROM customers c
         LEFT JOIN orders o ON o.customer_id = c.id
         LEFT JOIN items i ON i.order_id = o.id",
    );
    assert_eq!(
        outer,
        table(&[
            &["Ada", "10", "pen"],
            &["Ada", "10", "ink"],
            &["Ada", "11", "NULL"],
            &["Bob", "12", "pad"],
            &["Cy", "NULL", "NULL"],
            &["Dee", "NULL", "NULL"],
        ])
    );
}

#[test]
fn a_table_joins_itself_under_two_aliases() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let managers = rows(
        &db,
        "SELECT e.name, m.name FROM employees e LEFT JOIN employees m
         ON e.manager_id = m.id ORDER BY e.id",
    );
    assert_eq!(
        managers,
        table(&[
            &["Root", "NULL"],
            &["Ann", "Root"],
            &["Ben", "Root"],
            &["Cal", "Ann"],
        ])
    );
    let reports = rows(
        &db,
        "SELECT m.name, COUNT(*) FROM employees e JOIN employees m
         ON e.manager_id = m.id GROUP BY m.name ORDER BY COUNT(*) DESC",
    );
    assert_eq!(reports, table(&[&["Root", "2"], &["Ann", "1"]]));
}

#[test]
fn column_names_resolve_or_are_reported() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let unique = rows(
        &db,
        "SELECT name, total FROM customers JOIN orders ON customer_id = customers.id ORDER BY total",
    );
    assert_eq!(
        unique,
        table(&[&["Bob", "20"], &["Ada", "30"], &["Ada", "50"]])
    );
    for sql in [
        "SELECT id FROM customers c JOIN orders o ON o.customer_id = c.id",
        "SELECT c.name FROM customers c JOIN orders o ON id = 1",
        "SELECT c.name FROM customers c JOIN orders o ON o.customer_id = c.id WHERE id > 1",
        "SELECT c.name FROM customers c JOIN orders o ON o.customer_id = c.id ORDER BY id",
    ] {
        assert!(
            matches!(
                db.query(sql),
                Err(EngineError::Eval(EvalError::AmbiguousColumn(_)))
            ),
            "{sql}"
        );
    }
    for sql in [
        "SELECT customers.name FROM customers c JOIN orders o ON o.customer_id = c.id",
        "SELECT c.name FROM customers c JOIN orders o ON o.customer_id = i.order_id JOIN items i ON 1 = 1",
        "SELECT x.* FROM customers c JOIN orders o ON o.customer_id = c.id",
    ] {
        assert!(
            matches!(
                db.query(sql),
                Err(EngineError::Eval(EvalError::NoSuchColumn(_)))
            ),
            "{sql}"
        );
    }
    for sql in [
        "SELECT * FROM customers JOIN customers ON 1 = 1",
        "SELECT * FROM customers c JOIN orders C ON 1 = 1",
        "SELECT 1 JOIN customers ON 1 = 1",
    ] {
        assert!(
            matches!(db.query(sql), Err(EngineError::Invalid(_))),
            "{sql}"
        );
    }
    assert!(matches!(
        db.query("SELECT * FROM customers c JOIN missing m ON 1 = 1"),
        Err(EngineError::Catalog(_))
    ));
}

#[test]
fn null_keys_never_match_each_other() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    db.execute_sql(
        "CREATE TABLE a (k INTEGER, tag TEXT);
         CREATE TABLE b (k INTEGER, tag TEXT);
         INSERT INTO a VALUES (1, 'a1'), (NULL, 'a2'), (NULL, 'a3');
         INSERT INTO b VALUES (NULL, 'b1'), (1, 'b2'), (1, 'b3');",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT a.tag, b.tag FROM a JOIN b ON a.k = b.k"),
        table(&[&["a1", "b2"], &["a1", "b3"]])
    );
    assert_eq!(
        rows(&db, "SELECT a.tag, b.tag FROM a LEFT JOIN b ON a.k = b.k"),
        table(&[
            &["a1", "b2"],
            &["a1", "b3"],
            &["a2", "NULL"],
            &["a3", "NULL"],
        ])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT COUNT(*) FROM a JOIN b ON a.k = b.k OR (a.k IS NULL AND b.k IS NULL)"
        ),
        table(&[&["4"]])
    );
}

#[test]
fn joins_feed_group_by_having_order_by_and_limit() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let per_customer = rows(
        &db,
        "SELECT c.name, COUNT(o.id), SUM(o.total) FROM customers c
         LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.name ORDER BY c.name",
    );
    assert_eq!(
        per_customer,
        table(&[
            &["Ada", "2", "80"],
            &["Bob", "1", "20"],
            &["Cy", "0", "NULL"],
            &["Dee", "0", "NULL"],
        ])
    );
    let per_city = rows(
        &db,
        "SELECT c.city, COUNT(*), COUNT(o.id) FROM customers c
         LEFT JOIN orders o ON o.customer_id = c.id GROUP BY c.city ORDER BY c.city",
    );
    assert_eq!(
        per_city,
        table(&[
            &["NULL", "1", "0"],
            &["Calgary", "3", "2"],
            &["Edmonton", "1", "1"],
        ])
    );
    let base = "SELECT c.name AS who, SUM(o.total) AS spent FROM customers c
         JOIN orders o ON o.customer_id = c.id GROUP BY c.name HAVING COUNT(o.id) > 0
         ORDER BY spent DESC";
    assert_eq!(rows(&db, base), table(&[&["Ada", "80"], &["Bob", "20"]]));
    assert_eq!(
        rows(&db, &format!("{base} LIMIT 1")),
        table(&[&["Ada", "80"]])
    );
    assert_eq!(
        rows(&db, &format!("{base} LIMIT 1 OFFSET 1")),
        table(&[&["Bob", "20"]])
    );
    let pages = rows(
        &db,
        "SELECT o.id FROM customers c LEFT JOIN orders o ON o.customer_id = c.id
         ORDER BY o.total DESC LIMIT 2 OFFSET 1",
    );
    assert_eq!(pages, table(&[&["11"], &["12"]]));
}

#[test]
fn stars_expand_every_joined_column() {
    let temp = TempDir::new();
    let db = shop(&temp);
    let all = db
        .query("SELECT * FROM customers c JOIN orders o ON o.customer_id = c.id WHERE o.id = 12")
        .unwrap();
    assert_eq!(
        all.columns,
        ["id", "name", "city", "id", "customer_id", "total"]
    );
    assert_eq!(
        all.rows
            .iter()
            .map(|r| r.iter().map(cell).collect::<Vec<_>>())
            .collect::<Vec<_>>(),
        table(&[&["2", "Bob", "Edmonton", "12", "2", "20"]])
    );
    let right = db
        .query("SELECT o.*, c.name FROM customers c JOIN orders o ON o.customer_id = c.id WHERE o.id = 10")
        .unwrap();
    assert_eq!(right.columns, ["id", "customer_id", "total", "name"]);
    assert_eq!(
        rows(
            &db,
            "SELECT c.* FROM customers c LEFT JOIN orders o ON o.customer_id = c.id WHERE o.id IS NULL"
        ),
        table(&[&["3", "Cy", "Calgary"], &["4", "Dee", "NULL"]])
    );
}

#[test]
fn cross_join_pairs_every_row() {
    let temp = TempDir::new();
    let db = shop(&temp);
    assert_eq!(
        rows(&db, "SELECT COUNT(*) FROM customers CROSS JOIN orders"),
        table(&[&["20"]])
    );
}

#[test]
fn empty_tables_join_to_nothing_or_to_padding() {
    let temp = TempDir::new();
    let mut db = shop(&temp);
    db.execute_sql("CREATE TABLE empty (id INTEGER, note TEXT)")
        .unwrap();
    assert!(rows(&db, "SELECT * FROM customers c JOIN empty e ON e.id = c.id").is_empty());
    assert!(
        rows(
            &db,
            "SELECT * FROM empty e LEFT JOIN customers c ON e.id = c.id"
        )
        .is_empty()
    );
    assert_eq!(
        rows(
            &db,
            "SELECT c.name, e.note FROM customers c LEFT JOIN empty e ON e.id = c.id"
        ),
        table(&[
            &["Ada", "NULL"],
            &["Bob", "NULL"],
            &["Cy", "NULL"],
            &["Dee", "NULL"],
        ])
    );
    assert_eq!(
        rows(
            &db,
            "SELECT COUNT(*), COUNT(e.id) FROM customers c LEFT JOIN empty e ON 1 = 1"
        ),
        table(&[&["4", "0"]])
    );
}

#[test]
fn insert_select_reads_a_join() {
    let temp = TempDir::new();
    let mut db = shop(&temp);
    db.execute_sql(
        "CREATE TABLE spend (name TEXT, total INTEGER);
         INSERT INTO spend SELECT c.name, o.total FROM customers c
             JOIN orders o ON o.customer_id = c.id ORDER BY o.total",
    )
    .unwrap();
    assert_eq!(
        rows(&db, "SELECT * FROM spend"),
        table(&[&["Bob", "20"], &["Ada", "30"], &["Ada", "50"]])
    );
}

#[test]
fn explain_lists_each_joined_table() {
    let temp = TempDir::new();
    let mut db = shop(&temp);
    let sql = "SELECT * FROM customers c LEFT JOIN orders o ON o.customer_id = c.id
               JOIN items ON items.order_id = o.id WHERE c.city = 'Calgary'";
    assert_eq!(
        db.explain(sql).unwrap(),
        "SCAN customers AS c\nLEFT JOIN SCAN orders AS o\nINNER JOIN SCAN items"
    );
    let before = rows(&db, sql);
    db.execute_sql("CREATE INDEX customers_city ON customers (city)")
        .unwrap();
    assert_eq!(
        db.explain(sql).unwrap(),
        "SEARCH customers AS c USING INDEX customers_city (city = ?)\n\
         LEFT JOIN SCAN orders AS o\nINNER JOIN SCAN items"
    );
    assert_eq!(rows(&db, sql), before);
    assert_eq!(
        db.explain("SELECT * FROM customers WHERE city = 'Calgary'")
            .unwrap(),
        "SEARCH customers USING INDEX customers_city (city = ?)"
    );
    assert_eq!(
        db.explain("SELECT * FROM customers c CROSS JOIN orders WHERE orders.total = 5")
            .unwrap(),
        "SCAN customers AS c\nCROSS JOIN SCAN orders"
    );
    for sql in [
        "SELECT * FROM customers c JOIN orders o ON o.nope = c.id",
        "SELECT * FROM customers c JOIN orders o ON o.customer_id = c.id WHERE id = 1",
    ] {
        assert!(db.explain(sql).is_err(), "{sql}");
    }
}

#[test]
fn an_index_on_the_first_table_keeps_left_join_results() {
    let temp = TempDir::new();
    let mut db = shop(&temp);
    let queries = [
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer_id = c.id
         WHERE c.city = 'Calgary' ORDER BY c.id, o.id",
        "SELECT c.name, o.id FROM customers c LEFT JOIN orders o ON o.customer_id = c.id
         AND c.city = 'Calgary' ORDER BY c.id, o.id",
        "SELECT c.name FROM customers c JOIN orders o ON o.customer_id = c.id
         WHERE city >= 'C' AND o.total > 25 ORDER BY o.id",
    ];
    let scanned: Vec<_> = queries.iter().map(|sql| rows(&db, sql)).collect();
    db.execute_sql("CREATE INDEX customers_city ON customers (city)")
        .unwrap();
    for (sql, expected) in queries.iter().zip(&scanned) {
        assert_eq!(&rows(&db, sql), expected, "{sql}");
    }
    assert_eq!(
        scanned[1],
        table(&[
            &["Ada", "10"],
            &["Ada", "11"],
            &["Bob", "NULL"],
            &["Cy", "NULL"],
            &["Dee", "NULL"],
        ])
    );
}

/// A small deterministic generator so failures replay.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, bound: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % bound
    }

    /// A join key from 0 to 5, or `None` for `NULL`.
    fn key(&mut self) -> Option<i64> {
        match self.next(7) {
            6 => None,
            n => Some(n as i64),
        }
    }
}

#[derive(Clone, Copy)]
struct Rec {
    id: i64,
    key: Option<i64>,
    num: i64,
}

fn sql_key(key: Option<i64>) -> String {
    key.map_or("NULL".to_string(), |k| k.to_string())
}

fn fill(db: &mut Database, name: &str, recs: &[Rec]) {
    db.execute_sql(&format!(
        "CREATE TABLE {name} (id INTEGER, k INTEGER, n INTEGER)"
    ))
    .unwrap();
    for rec in recs {
        db.execute_sql(&format!(
            "INSERT INTO {name} VALUES ({}, {}, {})",
            rec.id,
            sql_key(rec.key),
            rec.num
        ))
        .unwrap();
    }
}

fn generate(rng: &mut Lcg, base: i64) -> Vec<Rec> {
    let count = rng.next(30) as i64;
    (0..count)
        .map(|i| Rec {
            id: base + i,
            key: rng.key(),
            num: rng.next(100) as i64,
        })
        .collect()
}

fn keys_match(a: Option<i64>, b: Option<i64>) -> bool {
    matches!((a, b), (Some(a), Some(b)) if a == b)
}

/// `a JOIN b ON a.k = b.k AND b.n > 30` then `LEFT JOIN c ON c.k = b.k`, with
/// `WHERE a.n < 70`, as id triples. `left_first` makes the first join a
/// `LEFT JOIN` too.
fn reference(a: &[Rec], b: &[Rec], c: &[Rec], left_first: bool) -> Vec<Vec<String>> {
    let id = |rec: Option<&Rec>| rec.map_or("NULL".to_string(), |r| r.id.to_string());
    let mut out = Vec::new();
    for x in a {
        let matches: Vec<&Rec> = b
            .iter()
            .filter(|y| keys_match(x.key, y.key) && y.num > 30)
            .collect();
        let firsts: Vec<Option<&Rec>> = if matches.is_empty() && left_first {
            vec![None]
        } else {
            matches.into_iter().map(Some).collect()
        };
        for y in firsts {
            let thirds: Vec<&Rec> = c
                .iter()
                .filter(|z| y.is_some_and(|y| keys_match(z.key, y.key)))
                .collect();
            let thirds: Vec<Option<&Rec>> = if thirds.is_empty() {
                vec![None]
            } else {
                thirds.into_iter().map(Some).collect()
            };
            for z in thirds {
                if x.num < 70 {
                    out.push(vec![x.id.to_string(), id(y), id(z)]);
                }
            }
        }
    }
    out
}

#[test]
fn random_joins_match_a_reference_join() {
    let mut rng = Lcg(0x5eed);
    let mut total = 0;
    for round in 0..12 {
        let temp = TempDir::new();
        let mut db = Database::create(temp.db()).unwrap();
        let a = generate(&mut rng, 0);
        let b = generate(&mut rng, 100);
        let c = generate(&mut rng, 200);
        fill(&mut db, "a", &a);
        fill(&mut db, "b", &b);
        fill(&mut db, "c", &c);
        if round % 2 == 1 {
            db.execute_sql("CREATE INDEX a_n ON a (n)").unwrap();
        }
        for left_first in [false, true] {
            let kind = if left_first { "LEFT JOIN" } else { "JOIN" };
            let sql = format!(
                "SELECT a.id, b.id, c.id FROM a {kind} b ON a.k = b.k AND b.n > 30
                 LEFT JOIN c ON c.k = b.k WHERE a.n < 70"
            );
            let mut expected = reference(&a, &b, &c, left_first);
            let mut found = rows(&db, &sql);
            if round % 2 == 0 {
                assert_eq!(found, expected, "round {round}: {sql}");
            }
            found.sort();
            expected.sort();
            assert_eq!(found, expected, "round {round}: {sql}");
            total += expected.len();
            let counted = rows(
                &db,
                &sql.replace("a.id, b.id, c.id", "COUNT(*), COUNT(c.id)"),
            );
            let with_c = expected.iter().filter(|row| row[2] != "NULL").count();
            assert_eq!(
                counted,
                [vec![expected.len().to_string(), with_c.to_string()]],
                "round {round}"
            );
        }
    }
    assert!(total > 200, "the random tables joined only {total} rows");
}
