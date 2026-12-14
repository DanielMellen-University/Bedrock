//! Insert and lookup benchmarks for the B-tree and the SQL engine.
//!
//! Run with `cargo run --release --example bench`. Pass a row count to
//! change the default of 100,000, as in `cargo run --release --example bench -- 50000`.
//! Uses only the standard library and times with `std::time::Instant`.

use std::{
    error::Error,
    fs,
    hint::black_box,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use bedrock::{
    btree::BTree,
    buffer_pool::BufferPool,
    engine::Database,
    pager::{PAGE_SIZE, Pager},
    types::Value,
};

const DEFAULT_ROWS: u64 = 100_000;
const LOOKUPS: u64 = 100_000;
const SCAN_LOOKUPS: u64 = 200;
const POOL_PAGES: usize = 1024;
const SQL_BATCH: u64 = 500;

/// Small xorshift generator so key order is the same on every run.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn shuffled(rows: u64, seed: u64) -> Vec<u64> {
    let mut keys: Vec<u64> = (0..rows).collect();
    let mut rng = Rng(seed);
    for i in (1..keys.len()).rev() {
        let j = rng.below(i as u64 + 1) as usize;
        keys.swap(i, j);
    }
    keys
}

struct WorkDir(PathBuf);

impl WorkDir {
    fn new() -> std::io::Result<WorkDir> {
        let path = std::env::temp_dir().join(format!("bedrock-bench-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path)?;
        Ok(WorkDir(path))
    }
}

impl Drop for WorkDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn per_second(count: u64, time: Duration) -> f64 {
    count as f64 / time.as_secs_f64()
}

fn row(name: &str, count: u64, time: Duration) {
    println!(
        "| {name} | {count} | {:.3} s | {:.0} |",
        time.as_secs_f64(),
        per_second(count, time)
    );
}

fn btree_bench(dir: &Path, rows: u64) -> Result<(), Box<dyn Error>> {
    let mut pager = Pager::create(dir.join("btree.db"))?;
    pager.append_page(&[0; PAGE_SIZE])?;
    let mut pool = BufferPool::new(pager, NonZeroUsize::new(POOL_PAGES).unwrap());
    let tree = BTree::create(&mut pool)?;
    let order = shuffled(rows, 0x9E37_79B9_7F4A_7C15);

    let start = Instant::now();
    for key in &order {
        let bytes = key.to_be_bytes();
        tree.insert(&mut pool, &bytes, &bytes)?;
    }
    pool.flush()?;
    row("B-tree insert, random keys", rows, start.elapsed());

    let probes = shuffled(rows, 0xD1B5_4A32_D192_ED03);
    let start = Instant::now();
    let mut found = 0u64;
    for i in 0..LOOKUPS {
        let bytes = probes[(i % rows) as usize].to_be_bytes();
        if black_box(tree.get(&mut pool, &bytes)?).is_some() {
            found += 1;
        }
    }
    assert_eq!(found, LOOKUPS);
    row("B-tree lookup, random keys", LOOKUPS, start.elapsed());
    pool.flush()?;
    Ok(())
}

fn insert_sql(table: &str, keys: &[u64]) -> String {
    let mut sql = format!("INSERT INTO {table} VALUES ");
    for (i, key) in keys.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        sql.push_str(&format!("({key}, 'name{key}', {})", *key as f64 / 4.0));
    }
    sql
}

fn sql_bench(dir: &Path, rows: u64) -> Result<(), Box<dyn Error>> {
    let mut db = Database::create(dir.join("sql.db"))?;
    db.execute_sql(
        "CREATE TABLE plain (id INTEGER PRIMARY KEY, name TEXT, price REAL);
         CREATE TABLE indexed (id INTEGER PRIMARY KEY, name TEXT, price REAL);
         CREATE INDEX indexed_id ON indexed (id);",
    )?;
    let order = shuffled(rows, 0x2545_F491_4F6C_DD1D);

    let mut plain = Duration::ZERO;
    let mut indexed = Duration::ZERO;
    for batch in order.chunks(SQL_BATCH as usize) {
        let start = Instant::now();
        db.execute_sql(&insert_sql("plain", batch))?;
        plain += start.elapsed();
        let start = Instant::now();
        db.execute_sql(&insert_sql("indexed", batch))?;
        indexed += start.elapsed();
    }
    row("SQL insert, no index", rows, plain);
    row("SQL insert, one secondary index", rows, indexed);

    let probes = shuffled(rows, 0x1234_5678_9ABC_DEF1);
    for (name, table, lookups) in [
        ("SQL lookup by id, full scan", "plain", SCAN_LOOKUPS),
        ("SQL lookup by id, secondary index", "indexed", LOOKUPS),
    ] {
        let start = Instant::now();
        let mut found = 0u64;
        for i in 0..lookups {
            let key = probes[(i % rows) as usize];
            let result = db.query(&format!("SELECT name FROM {table} WHERE id = {key}"))?;
            if black_box(result.rows.len()) == 1 {
                found += 1;
            }
        }
        assert_eq!(found, lookups);
        row(name, lookups, start.elapsed());
    }

    let plan = db.explain("SELECT name FROM indexed WHERE id = 1")?;
    assert!(plan.contains("USING INDEX"), "{plan}");
    let count = db.query("SELECT COUNT(*) FROM plain")?;
    assert_eq!(count.rows[0][0], Value::Integer(rows as i64));
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    let rows = match std::env::args().nth(1) {
        Some(arg) => arg
            .parse::<u64>()
            .map_err(|_| "row count must be a number")?,
        None => DEFAULT_ROWS,
    };
    if rows == 0 {
        return Err("row count must be at least 1".into());
    }
    let dir = WorkDir::new()?;
    println!(
        "Rows: {rows}
"
    );
    println!("| Benchmark | Operations | Time | Per second |");
    println!("| --- | ---: | ---: | ---: |");
    btree_bench(&dir.0, rows)?;
    sql_bench(&dir.0, rows)?;
    Ok(())
}
