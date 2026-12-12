use std::{
    cmp::Ordering,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
};

use bedrock::{engine::Database, types::Value};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "bedrock-order-limit-test-{}-{id}",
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

/// One row of generated data, kept in plain Rust types so the expected
/// order comes from the standard library rather than from Bedrock.
#[derive(Clone, Debug)]
struct Item {
    id: i64,
    n: Option<i64>,
    r: Option<f64>,
    t: Option<String>,
    b: Option<Vec<u8>>,
}

impl Item {
    fn values(&self) -> Vec<Value> {
        vec![
            Value::Integer(self.id),
            self.n.map_or(Value::Null, Value::Integer),
            self.r.map_or(Value::Null, Value::Real),
            self.t.clone().map_or(Value::Null, Value::Text),
            self.b.clone().map_or(Value::Null, Value::Blob),
        ]
    }
}

#[derive(Clone, Copy, Debug)]
enum Col {
    Id,
    N,
    R,
    T,
    B,
}

impl Col {
    fn name(self) -> &'static str {
        match self {
            Col::Id => "id",
            Col::N => "n",
            Col::R => "r",
            Col::T => "t",
            Col::B => "b",
        }
    }

    /// Compare with the standard library: `None` sorts before `Some`.
    fn compare(self, a: &Item, b: &Item) -> Ordering {
        match self {
            Col::Id => a.id.cmp(&b.id),
            Col::N => a.n.cmp(&b.n),
            Col::R => a.r.partial_cmp(&b.r).unwrap(),
            Col::T => a.t.cmp(&b.t),
            Col::B => a.b.cmp(&b.b),
        }
    }
}

/// A small deterministic generator, so the data is the same on every run.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, below: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (self.0 >> 33) % below
    }

    fn maybe<T>(&mut self, make: impl FnOnce(&mut Self) -> T) -> Option<T> {
        if self.next(5) == 0 {
            None
        } else {
            Some(make(self))
        }
    }
}

fn dataset(count: i64) -> Vec<Item> {
    const WORDS: [&str; 6] = ["apple", "Apple", "banana", "cherry", "date", ""];
    let mut rng = Lcg(42);
    (1..=count)
        .map(|id| Item {
            id,
            n: rng.maybe(|g| g.next(8) as i64 - 3),
            r: rng.maybe(|g| g.next(9) as f64 / 4.0 - 1.0),
            t: rng.maybe(|g| WORDS[g.next(6) as usize].to_string()),
            b: rng.maybe(|g| (0..g.next(3)).map(|_| g.next(4) as u8).collect()),
        })
        .collect()
}

fn sql_literal(item: &Item) -> String {
    let n = item.n.map_or("NULL".to_string(), |v| v.to_string());
    let r = item.r.map_or("NULL".to_string(), |v| format!("{v:.2}"));
    let t = item
        .t
        .as_ref()
        .map_or("NULL".to_string(), |v| format!("'{v}'"));
    let b = item.b.as_ref().map_or("NULL".to_string(), |v| {
        let hex: String = v.iter().map(|byte| format!("{byte:02x}")).collect();
        format!("x'{hex}'")
    });
    format!("({}, {n}, {r}, {t}, {b})", item.id)
}

fn load(db: &mut Database, items: &[Item]) {
    db.execute_sql("CREATE TABLE data (id INTEGER PRIMARY KEY, n INTEGER, r REAL, t TEXT, b BLOB)")
        .unwrap();
    let tuples: Vec<String> = items.iter().map(sql_literal).collect();
    db.execute_sql(&format!("INSERT INTO data VALUES {}", tuples.join(", ")))
        .unwrap();
}

fn reference_sort(items: &[Item], keys: &[(Col, bool)]) -> Vec<Item> {
    let mut sorted = items.to_vec();
    sorted.sort_by(|a, b| {
        for (col, descending) in keys {
            let order = col.compare(a, b);
            let order = if *descending { order.reverse() } else { order };
            if order != Ordering::Equal {
                return order;
            }
        }
        Ordering::Equal
    });
    sorted
}

fn order_clause(keys: &[(Col, bool)]) -> String {
    let terms: Vec<String> = keys
        .iter()
        .map(|(col, descending)| {
            format!("{}{}", col.name(), if *descending { " DESC" } else { "" })
        })
        .collect();
    format!("ORDER BY {}", terms.join(", "))
}

#[test]
fn sorted_output_matches_a_reference_sort() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    let items = dataset(240);
    load(&mut db, &items);

    let orders: Vec<Vec<(Col, bool)>> = vec![
        vec![(Col::N, false)],
        vec![(Col::N, true)],
        vec![(Col::R, false)],
        vec![(Col::R, true)],
        vec![(Col::T, false)],
        vec![(Col::T, true)],
        vec![(Col::B, false)],
        vec![(Col::B, true)],
        vec![(Col::Id, true)],
        vec![(Col::N, false), (Col::T, true)],
        vec![(Col::T, false), (Col::R, false), (Col::B, true)],
        vec![
            (Col::B, true),
            (Col::N, true),
            (Col::R, true),
            (Col::T, true),
        ],
    ];
    // (limit, offset)
    let windows: [(Option<usize>, Option<usize>); 8] = [
        (None, None),
        (Some(0), None),
        (Some(1), None),
        (Some(25), None),
        (Some(1000), None),
        (Some(10), Some(30)),
        (Some(500), Some(200)),
        (None, Some(235)),
    ];

    for keys in &orders {
        let sorted = reference_sort(&items, keys);
        for (limit, offset) in windows {
            let mut sql = format!("SELECT id, n, r, t, b FROM data {}", order_clause(keys));
            if let Some(limit) = limit {
                sql.push_str(&format!(" LIMIT {limit}"));
            }
            if let Some(offset) = offset {
                sql.push_str(&format!(" OFFSET {offset}"));
            }
            let expected: Vec<Vec<Value>> = sorted
                .iter()
                .skip(offset.unwrap_or(0))
                .take(limit.unwrap_or(usize::MAX))
                .map(Item::values)
                .collect();
            let actual = db.query(&sql).unwrap().rows;
            assert_eq!(actual, expected, "{sql}");
        }
    }
}

fn first_column(db: &mut Database, sql: &str) -> Vec<i64> {
    db.query(sql)
        .unwrap()
        .rows
        .iter()
        .map(|row| match row[0] {
            Value::Integer(n) => n,
            ref other => panic!("expected an integer, got {other:?}"),
        })
        .collect()
}

fn ids(items: &[Item]) -> Vec<i64> {
    items.iter().map(|item| item.id).collect()
}

#[test]
fn where_then_order_then_limit_matches_the_reference() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    let items = dataset(240);
    load(&mut db, &items);

    let kept: Vec<Item> = items
        .iter()
        .filter(|item| item.n.is_some_and(|n| n >= 0) && item.t.is_some())
        .cloned()
        .collect();
    let sorted = reference_sort(&kept, &[(Col::T, true), (Col::N, false)]);
    let expected: Vec<i64> = ids(&sorted).into_iter().skip(3).take(20).collect();
    assert_eq!(
        first_column(
            &mut db,
            "SELECT id FROM data WHERE n >= 0 AND t IS NOT NULL \
             ORDER BY t DESC, n LIMIT 20 OFFSET 3"
        ),
        expected
    );
}

#[test]
fn aliases_expressions_and_positions_match_the_reference() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    let items = dataset(120);
    load(&mut db, &items);

    let mut by_double: Vec<&Item> = items.iter().filter(|item| item.n.is_some()).collect();
    by_double.sort_by_key(|item| (-item.n.unwrap() * 2, item.id));
    let expected: Vec<i64> = by_double.iter().map(|item| item.id).collect();

    let sql = "SELECT id, n * 2 AS double FROM data WHERE n IS NOT NULL";
    assert_eq!(
        first_column(&mut db, &format!("{sql} ORDER BY double DESC, id")),
        expected
    );
    assert_eq!(
        first_column(&mut db, &format!("{sql} ORDER BY n * 2 DESC, 1")),
        expected
    );
    assert_eq!(
        first_column(&mut db, &format!("{sql} ORDER BY 2 DESC, id ASC")),
        expected
    );
}

#[test]
fn limit_edges_with_and_without_order_by() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    let items = dataset(30);
    load(&mut db, &items);

    let all = ids(&items);
    assert!(first_column(&mut db, "SELECT id FROM data LIMIT 0").is_empty());
    assert!(first_column(&mut db, "SELECT id FROM data ORDER BY n LIMIT 0").is_empty());
    assert_eq!(first_column(&mut db, "SELECT id FROM data LIMIT 1000"), all);
    assert_eq!(
        first_column(&mut db, "SELECT id FROM data LIMIT 5"),
        all[..5]
    );
    assert_eq!(
        first_column(&mut db, "SELECT id FROM data ORDER BY id DESC LIMIT 1000").len(),
        30
    );
    assert!(first_column(&mut db, "SELECT id FROM data LIMIT 5 OFFSET 30").is_empty());
    assert!(
        first_column(
            &mut db,
            "SELECT id FROM data WHERE id > 99 ORDER BY n LIMIT 3"
        )
        .is_empty()
    );
}

#[test]
fn sorted_rows_survive_close_and_reopen_and_feed_insert_select() {
    let temp = TempDir::new();
    let items = dataset(60);
    {
        let mut db = Database::create(temp.db()).unwrap();
        load(&mut db, &items);
        db.execute_sql("CREATE TABLE top (id INTEGER, t TEXT)")
            .unwrap();
        db.execute_sql("INSERT INTO top SELECT id, t FROM data ORDER BY t DESC, id LIMIT 10")
            .unwrap();
    }
    let mut db = Database::open(temp.db()).unwrap();
    let sorted = reference_sort(&items, &[(Col::T, true), (Col::Id, false)]);
    let expected: Vec<i64> = ids(&sorted).into_iter().take(10).collect();
    assert_eq!(first_column(&mut db, "SELECT id FROM top"), expected);
    assert_eq!(
        first_column(&mut db, "SELECT id FROM top ORDER BY id LIMIT 3").len(),
        3
    );
}

#[test]
fn bad_limits_and_unknown_order_columns_are_errors() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.db()).unwrap();
    load(&mut db, &dataset(5));
    for sql in [
        "SELECT id FROM data LIMIT -1",
        "SELECT id FROM data LIMIT 2.5",
        "SELECT id FROM data LIMIT NULL",
        "SELECT id FROM data OFFSET -3",
        "SELECT id FROM data ORDER BY missing",
        "SELECT id FROM data ORDER BY 9",
        "SELECT id FROM data ORDER BY 0",
    ] {
        assert!(db.query(sql).is_err(), "{sql}");
    }
}
