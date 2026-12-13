use std::{
    cmp::Ordering,
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering as AtomicOrdering},
};

use bedrock::{
    engine::{Database, EngineError},
    pager::{PAGE_SIZE, Pager},
    table,
    types::Value,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, AtomicOrdering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-index-test-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A small fixed-seed generator so every run sees the same data.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: u64) -> i64 {
        (self.next() % n) as i64
    }
}

fn compare_rows(a: &[Value], b: &[Value]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(x, y)| x.compare(y))
        .find(|order| order.is_ne())
        .unwrap_or(a.len().cmp(&b.len()))
}

fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by(|a, b| compare_rows(a, b));
    rows
}

fn run(db: &mut Database, sql: &str) {
    db.execute_sql(sql)
        .unwrap_or_else(|error| panic!("{sql}: {error}"));
}

const SCHEMA: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, grp INTEGER, name TEXT, score REAL, tag BLOB, note TEXT)";

const INDEXES: [&str; 4] = [
    "CREATE INDEX t_grp ON t (grp)",
    "CREATE INDEX t_name_score ON t (name, score)",
    "CREATE INDEX t_score ON t (score)",
    "CREATE INDEX t_tag ON t (tag)",
];

fn row_sql(rng: &mut Lcg, id: i64) -> String {
    let grp = match rng.below(10) {
        0 => "NULL".to_string(),
        _ => (rng.below(40) - 20).to_string(),
    };
    let name = match rng.below(8) {
        0 => "NULL".to_string(),
        n => format!("'n{}'", rng.below(12) + n),
    };
    let score = match rng.below(9) {
        0 => "NULL".to_string(),
        _ => format!("{}.{}", rng.below(20) - 10, rng.below(4) * 25),
    };
    let tag = match rng.below(5) {
        0 => "NULL".to_string(),
        n => format!("X'{:02x}{:02x}'", n, rng.below(3)),
    };
    format!("({id}, {grp}, {name}, {score}, {tag}, 'row {id}')")
}

/// The same rows in two files: one with indexes and one without.
fn twin_databases(temp: &TempDir, rows: i64) -> (Database, Database) {
    let mut indexed = Database::create(temp.path("indexed.db")).unwrap();
    let mut plain = Database::create(temp.path("plain.db")).unwrap();
    let mut rng = Lcg(7);
    let values: Vec<String> = (0..rows).map(|id| row_sql(&mut rng, id)).collect();
    for db in [&mut indexed, &mut plain] {
        run(db, SCHEMA);
        for chunk in values.chunks(100) {
            run(db, &format!("INSERT INTO t VALUES {}", chunk.join(", ")));
        }
    }
    for sql in INDEXES {
        run(&mut indexed, sql);
    }
    (indexed, plain)
}

fn random_clause(rng: &mut Lcg) -> String {
    let mut parts = Vec::new();
    let count = 1 + rng.below(3);
    for _ in 0..count {
        let part = match rng.below(14) {
            0 => format!("grp = {}", rng.below(40) - 20),
            1 => format!("grp > {}", rng.below(40) - 20),
            2 => format!("grp <= {}", rng.below(40) - 20),
            3 => {
                let low = rng.below(40) - 20;
                format!("grp BETWEEN {low} AND {}", low + rng.below(10))
            }
            4 => "grp IS NULL".to_string(),
            5 => format!("name = 'n{}'", rng.below(20)),
            6 => format!(
                "name = 'n{}' AND score >= {}",
                rng.below(20),
                rng.below(20) - 10
            ),
            7 => format!("name < 'n{}'", rng.below(20)),
            8 => format!("score = {}.{}", rng.below(20) - 10, rng.below(4) * 25),
            9 => format!("score > {}", rng.below(20) - 10),
            10 => format!("{} >= score", rng.below(20) - 10),
            11 => format!("tag = X'{:02x}{:02x}'", rng.below(5), rng.below(3)),
            12 => format!("id % {} = 0", rng.below(5) + 2),
            _ => format!("grp = {} OR name IS NULL", rng.below(40) - 20),
        };
        parts.push(part);
    }
    parts.join(" AND ")
}

fn assert_same(indexed: &Database, plain: &Database, sql: &str) -> bool {
    let fast = indexed.query(sql).unwrap();
    let slow = plain.query(sql).unwrap();
    assert_eq!(fast.columns, slow.columns, "{sql}");
    assert_eq!(sorted(fast.rows), sorted(slow.rows), "{sql}");
    assert!(plain.explain(sql).unwrap().starts_with("SCAN"));
    indexed.explain(sql).unwrap().starts_with("SEARCH")
}

#[test]
fn indexed_lookups_return_the_same_rows_as_full_scans() {
    let temp = TempDir::new();
    let (mut indexed, mut plain) = twin_databases(&temp, 1500);
    let mut rng = Lcg(42);
    let mut searched = 0;
    let mut checked = 0;
    for round in 0..4 {
        for _ in 0..150 {
            let clause = random_clause(&mut rng);
            for sql in [
                format!("SELECT * FROM t WHERE {clause}"),
                format!("SELECT id, score FROM t AS x WHERE {clause} ORDER BY id DESC LIMIT 7"),
                format!("SELECT grp, COUNT(*), MAX(score) FROM t WHERE {clause} GROUP BY grp"),
            ] {
                if assert_same(&indexed, &plain, &sql) {
                    searched += 1;
                }
                checked += 1;
            }
        }
        let change = match round {
            0 => "UPDATE t SET grp = grp + 3, name = 'n4' WHERE id % 7 = 0".to_string(),
            1 => "DELETE FROM t WHERE grp < -10 OR score IS NULL".to_string(),
            _ => {
                let values: Vec<String> = (0..200)
                    .map(|i| row_sql(&mut rng, 10_000 * (round + 1) + i))
                    .collect();
                format!("INSERT INTO t VALUES {}", values.join(", "))
            }
        };
        run(&mut indexed, &change);
        run(&mut plain, &change);
    }
    assert!(
        searched * 2 > checked,
        "only {searched} of {checked} queries used an index"
    );
}

#[test]
fn explain_names_the_index_and_the_conditions_it_serves() {
    let temp = TempDir::new();
    let (indexed, _) = twin_databases(&temp, 50);
    for (sql, plan) in [
        (
            "SELECT * FROM t WHERE grp = 3",
            "SEARCH t USING INDEX t_grp (grp = ?)",
        ),
        (
            "SELECT * FROM t AS x WHERE x.grp > 1 AND x.grp < 4",
            "SEARCH t USING INDEX t_grp (grp > ? AND grp < ?)",
        ),
        (
            "SELECT * FROM t WHERE score < 2 AND name = 'n3'",
            "SEARCH t USING INDEX t_name_score (name = ? AND score < ?)",
        ),
        (
            "SELECT * FROM t WHERE grp IS NULL",
            "SEARCH t USING INDEX t_grp (grp IS NULL)",
        ),
        (
            "SELECT * FROM t WHERE score = 2",
            "SEARCH t USING INDEX t_score (score = ?)",
        ),
        ("SELECT * FROM t WHERE note = 'row 3'", "SCAN t"),
        ("SELECT * FROM t WHERE grp = 1 OR grp = 2", "SCAN t"),
        ("SELECT * FROM t", "SCAN t"),
        ("SELECT 1", "NO TABLE"),
    ] {
        assert_eq!(indexed.explain(sql).unwrap(), plan, "{sql}");
    }
    assert!(matches!(
        indexed.explain("DELETE FROM t"),
        Err(EngineError::Invalid(_))
    ));
}

#[test]
fn numbers_of_the_other_type_find_the_same_rows() {
    let temp = TempDir::new();
    let mut db = Database::create(temp.path("mixed.db")).unwrap();
    run(&mut db, "CREATE TABLE t (id INTEGER, score REAL)");
    run(
        &mut db,
        "INSERT INTO t VALUES (1, 2), (2, 2.5), (3, -0.0), (4, 0), (5, NULL), (2, 9)",
    );
    run(&mut db, "CREATE INDEX t_id ON t (id)");
    run(&mut db, "CREATE INDEX t_score ON t (score)");
    let ids = |db: &Database, sql: &str| -> Vec<Value> {
        sorted(db.query(sql).unwrap().rows)
            .into_iter()
            .map(|row| row[0].clone())
            .collect()
    };
    assert_eq!(
        ids(&db, "SELECT id FROM t WHERE score = 2"),
        vec![Value::Integer(1)]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM t WHERE score = 0"),
        vec![Value::Integer(3), Value::Integer(4)]
    );
    assert_eq!(
        ids(&db, "SELECT score FROM t WHERE id = 2.0"),
        vec![Value::Real(2.5), Value::Real(9.0)]
    );
    assert!(ids(&db, "SELECT id FROM t WHERE id = 2.5").is_empty());
    assert_eq!(
        ids(&db, "SELECT id FROM t WHERE id > 1.5 AND id < 3.5"),
        vec![Value::Integer(2), Value::Integer(2), Value::Integer(3)]
    );
    assert_eq!(
        ids(&db, "SELECT id FROM t WHERE score IS NULL"),
        vec![Value::Integer(5)]
    );
    assert!(ids(&db, "SELECT id FROM t WHERE score = NULL").is_empty());
}

#[test]
fn indexes_survive_reopen_and_keep_working() {
    let temp = TempDir::new();
    let path = temp.path("reopen.db");
    {
        let mut db = Database::create(&path).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, k TEXT)");
        run(&mut db, "INSERT INTO t VALUES (1, 'a'), (2, 'b'), (3, 'a')");
        run(&mut db, "CREATE UNIQUE INDEX t_id ON t (id)");
        run(&mut db, "CREATE INDEX t_k ON t (k)");
    }
    let mut db = Database::open(&path).unwrap();
    let indexes: Vec<&str> = db
        .catalog()
        .indexes()
        .iter()
        .map(|index| index.name.as_str())
        .collect();
    assert_eq!(indexes, ["t_id", "t_k"]);
    assert_eq!(
        db.explain("SELECT * FROM t WHERE k = 'a'").unwrap(),
        "SEARCH t USING INDEX t_k (k = ?)"
    );
    assert_eq!(
        sorted(db.query("SELECT id FROM t WHERE k = 'a'").unwrap().rows),
        vec![vec![Value::Integer(1)], vec![Value::Integer(3)]]
    );
    assert!(matches!(
        db.execute_sql("INSERT INTO t VALUES (2, 'c')"),
        Err(EngineError::Constraint(_))
    ));
    run(&mut db, "UPDATE t SET k = 'a' WHERE id = 2");
    run(&mut db, "DELETE FROM t WHERE id = 1");
    drop(db);
    let mut db = Database::open(&path).unwrap();
    assert_eq!(
        sorted(db.query("SELECT id FROM t WHERE k = 'a'").unwrap().rows),
        vec![vec![Value::Integer(2)], vec![Value::Integer(3)]]
    );
    run(&mut db, "DROP TABLE t");
    assert!(db.catalog().indexes().is_empty());
}

#[test]
fn an_index_lookup_reads_only_the_pages_its_rows_are_on() {
    let temp = TempDir::new();
    let path = temp.path("pages.db");
    let root = {
        let mut db = Database::create(&path).unwrap();
        run(&mut db, "CREATE TABLE t (id INTEGER, k INTEGER, pad TEXT)");
        let pad = "p".repeat(200);
        let values: Vec<String> = (0..400)
            .map(|id| format!("({id}, {}, '{pad}')", id % 50))
            .collect();
        run(
            &mut db,
            &format!("INSERT INTO t VALUES {}", values.join(", ")),
        );
        run(&mut db, "CREATE INDEX t_id ON t (id)");
        db.catalog().table("t").unwrap().root_page.unwrap()
    };
    let mut pager = Pager::open(&path).unwrap();
    let chain = table::pages(&pager, root).unwrap();
    assert!(chain.len() > 10);
    let last = *chain.last().unwrap();
    let mut page = [0; PAGE_SIZE];
    pager.read_page(last, &mut page).unwrap();
    page[40] ^= 0xFF;
    pager.write_page(last, &page).unwrap();
    pager.sync().unwrap();
    drop(pager);

    let db = Database::open(&path).unwrap();
    let sql = "SELECT id, k FROM t WHERE id = 3";
    assert_eq!(
        db.explain(sql).unwrap(),
        "SEARCH t USING INDEX t_id (id = ?)"
    );
    assert_eq!(
        db.query(sql).unwrap().rows,
        vec![vec![Value::Integer(3), Value::Integer(3)]]
    );
    assert_eq!(
        db.query("SELECT COUNT(*) FROM t WHERE id BETWEEN 10 AND 19")
            .unwrap()
            .rows,
        vec![vec![Value::Integer(10)]]
    );
    assert!(matches!(
        db.query("SELECT id FROM t WHERE k = 3"),
        Err(EngineError::Storage(_))
    ));
    assert!(matches!(
        db.query("SELECT id FROM t WHERE id = 399"),
        Err(EngineError::Storage(_))
    ));
}
