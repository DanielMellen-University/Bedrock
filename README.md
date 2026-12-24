# Bedrock

[![Rust stable CI](https://github.com/DanielMellen-University/Bedrock/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/DanielMellen-University/Bedrock/actions/workflows/rust.yml) [![MIT license](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Bedrock is a Rust database library and a SQL shell. Open a local file, run a query, and close it again. There is no server to configure and no dependency outside the Rust standard library.

The project is small enough to follow a query from SQL text to the 4 KiB pages it reads. Tables store rows in page chains. Secondary indexes use a B+tree, so a matching filter can find rows without scanning the whole table.

**Durability boundary:** SQL writes are synced to the database file, but they do not go through the write-ahead log. Crash recovery and checkpoints are available to callers of the separate page API. See [known limits](#known-limits).

- [Quick start](#quick-start) builds the shell and runs a first session.
- [Benchmarks](#benchmarks) has insert and lookup numbers.
- [DESIGN.md](DESIGN.md) explains the design decisions and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones, all done.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features, all done.
- [CHANGELOG.md](CHANGELOG.md) lists what changed in each version.

## What it does

- Run SQL from the shell or from `bedrock::engine::Database`: create tables, insert, filter, update and delete rows, join tables, and group results. The shell also imports CSV.
- Use B+tree secondary indexes for supported filters. The Rust API exposes `Database::explain` to see whether a query takes that path.
- Share a database within one process using a reader-writer lock or use in-memory MVCC snapshots, depending on the API you choose.
- Use the separate page-level WAL and recovery APIs, or the Raft journal used by [Ballot](https://github.com/DanielMellen-University/Ballot). Neither is the SQL shell’s write path.

## Quick start

Use Git, a [current stable Rust toolchain](https://rustup.rs/), and a POSIX shell. The commands below were checked on Linux with Rust 1.94.1.

```sh
git clone https://github.com/DanielMellen-University/Bedrock.git
cd Bedrock
cargo build --release --locked

demo_dir=$(mktemp -d)
./target/release/bedrock "$demo_dir/shop.db" <<'SQL'
CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price REAL);
INSERT INTO items VALUES (1, 'lamp', 24.5), (2, 'desk', 180), (3, 'chair', 75);
CREATE INDEX items_price ON items (price);
SELECT name, price FROM items WHERE price < 100 ORDER BY price;
SQL
```

The query returns:

```text
name  | price
------+------
lamp  | 24.5
chair | 75.0
(2 rows)
```

Open the same file in a new process to check persistence:

```sh
printf 'SELECT COUNT(*) AS items FROM items;\n' | ./target/release/bedrock "$demo_dir/shop.db"
```

The count is `3`. To try the interactive shell on that file, run `./target/release/bedrock "$demo_dir/shop.db"`, then enter `.help`, `.tables`, or `.quit`. SQL statements end with a semicolon. The example leaves its database in the temporary directory so you can reopen it.

## Architecture

The shell and the Rust API share an engine. That engine parses SQL, looks up the schema, then either scans table pages or uses an index range to find matching rows. It applies the remaining filter either way.

```mermaid
flowchart TD
    CLI["SQL shell"] --> Engine["Database engine"]
    API["Embedded Rust caller"] --> Engine
    Engine --> Parse["Lexer and parser"]
    Parse --> Exec["Statement executor"]
    Exec --> Catalog["Catalog and types"]
    Exec --> Scan["Table page chains"]
    Exec --> Index["Secondary B+tree indexes"]
    Catalog --> Pager["4 KiB pager"]
    Scan --> Pager
    Index --> Pager
    Pager --> DB["Database file"]
    Low["Separate page-level caller"] --> WAL["WalPager and log"]
    WAL --> Pager
    WAL --> Log["Separate WAL file"]
```

Start with [the shell](src/main.rs), [the SQL engine](src/engine.rs), and [the pager](src/pager.rs). The [design notes](DESIGN.md) explain the other APIs and trade-offs.

## Build and test

The [Rust CI workflow](.github/workflows/rust.yml) checks formatting, Clippy, tests, and docs on Linux. Run the same checks from the checkout with a stable toolchain that includes `rustfmt` and `clippy`:

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
RUSTDOCFLAGS=-Dwarnings cargo doc --locked --no-deps
```

The repository has no Cargo dependencies. The tests cover query results, index maintenance, and the lower-level storage and recovery APIs.

## Use it from Rust

Add Bedrock as a Git dependency from its repository, or as a path dependency on a local clone, in your `Cargo.toml`:

```toml
[dependencies]
bedrock = { git = "https://github.com/DanielMellen-University/Bedrock" }
```

Then open a file and run SQL:

```rust
use bedrock::engine::Database;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Database::open_or_create("shop.db")?;
    db.execute_sql("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY, name TEXT, price REAL)")?;
    db.execute_sql("INSERT INTO items VALUES (1, 'lamp', 24.5), (2, 'desk', 180)")?;
    let cheap = db.query("SELECT name FROM items WHERE price < 100 ORDER BY price")?;
    for row in &cheap.rows {
        println!("{}", bedrock::shell::format_value(&row[0]));
    }
    Ok(())
}
```

`execute_sql` runs one or more statements and returns what each one did. `query` runs a single `SELECT` and returns a `QueryResult` with `columns` and `rows`. To share one database between threads, wrap it in `shared::SharedDatabase` (see [One writer, many readers](#one-writer-many-readers)).

## Benchmarks

`examples/bench.rs` times inserts and lookups with `std::time::Instant`. It uses only the standard library. Run it with:

```sh
cargo run --release --example bench
```

Pass a row count to change the default of 100,000, as in `cargo run --release --example bench -- 50000`.

What it measures, all with 100,000 rows and keys in random order:

- **B-tree insert** and **B-tree lookup**: 8 byte keys and 8 byte values inserted straight into `btree::BTree` through a 1024 page buffer pool. The insert time includes the final flush to disk. Lookups run 100,000 times.
- **SQL insert**: `INSERT` statements of 500 rows each into a table with `id INTEGER PRIMARY KEY, name TEXT, price REAL`, once without an index and once with a secondary index on `id`. Each statement is synced to disk before it returns.
- **SQL lookup by id**: `SELECT name FROM t WHERE id = ?` with a different id each time. Without an index the query scans the whole table, so it runs 200 times; with the index it runs 100,000 times.

Numbers below are from December 14, 2026 on a Linux x86_64 machine: 8 vCPUs (Intel Xeon), 15 GiB of RAM, Debian 13, rustc 1.100.1, release build, database files in the temporary directory. They are the median of three runs. Expect different numbers on other hardware and disks.

| Benchmark | Operations | Time | Per second |
| --- | ---: | ---: | ---: |
| B-tree insert, random keys | 100,000 | 3.926 s | 25,468 |
| B-tree lookup, random keys | 100,000 | 3.389 s | 29,510 |
| SQL insert, no index | 100,000 | 7.315 s | 13,671 |
| SQL insert, one secondary index | 100,000 | 10.893 s | 9,181 |
| SQL lookup by id, full scan | 200 | 6.119 s | 33 |
| SQL lookup by id, secondary index | 100,000 | 4.851 s | 20,615 |

The index makes a lookup by id roughly 600 times faster than a full scan at this size, and the gap grows with the table because a scan reads every row. Inserts with the index are slower because each row also updates the index tree.

## Database file and pager

`bedrock::pager::Pager` provides uncached, fixed 4 KiB page storage.
`Pager::create` refuses to overwrite existing files; `Pager::open` validates
the header and requires a whole number of pages. The first 4 KiB are reserved
for the header: eight magic bytes, a little-endian `u32` format version,
a little-endian `u32` page size, and reserved zero bytes. Data page zero
follows the header. `append_page` allocates a page, `read_page` and
`write_page` address existing pages, and `sync` flushes the underlying file.

Use a single pager per file. The pager itself does not cache, log or lock. A failed write may leave
partial data on disk, which the log and crash recovery repair.

## Buffer pool

`bedrock::buffer_pool::BufferPool` takes ownership of a pager and a nonzero
page capacity. Reads hit memory after the first load. Editing marks a
page dirty; the least recently used page is evicted when capacity is
reached, with write-back first if it was dirty. `append_page` writes through
without occupying a frame or evicting any cached data.

Call `flush()` to write dirty pages and sync the file before closing; dropping
the pool does not flush. The pool does not write to the log.
Use only one pager or pool per file.

## B-tree

`bedrock::btree::BTree` is a B+tree of byte keys and byte values stored in
buffer pool pages. `BTree::create` appends an empty root leaf and
`BTree::open` takes a root page number back. The root page never moves: when
the root splits, its contents go to a new page and the root becomes an
internal node above the two halves, so a root number recorded in the catalog
stays valid.

```rust
let mut pool = BufferPool::new(Pager::create("fruit.db")?, NonZeroUsize::new(64).unwrap());
let tree = BTree::create(&mut pool)?;
tree.insert(&mut pool, b"apple", b"red")?;
assert_eq!(tree.get(&mut pool, b"apple")?, Some(b"red".to_vec()));
assert_eq!(tree.delete(&mut pool, b"apple")?, Some(b"red".to_vec()));
let a_words = tree.range(&mut pool, Bound::Included(b"a".as_slice()), Bound::Excluded(b"b".as_slice()))?;
pool.flush()?;
```

Leaves hold entries sorted by key and link to the next leaf, so `range` and
`entries` return keys in order by walking the leaves left to right. Internal
nodes hold separator keys and child page numbers. Inserting a key that is
already there replaces its value and returns the old one. A key can be up to
`MAX_KEY_LEN` (1008) bytes and a key plus its value up to `MAX_ENTRY_LEN`
(1014), so four of the largest entries fill a leaf and any full node splits
into two halves that fit. Every page carries a CRC-32, and a damaged page
returns `BTreeError::Corrupt`.

`delete` removes a key and returns its old value, or `None` without
writing anything when the key is missing. A node below the root that drops
under half full merges with a sibling when the two fit in one page, and
otherwise takes entries from it so both end up about equally full; the
parent's separator key moves to match. Merges can cascade up the tree. When
the root is left with a single child, that child's contents move into the
root page and the tree gets one level shorter, so the root page number still
never changes. Pages that leave the tree are marked freed and read as damaged
if anything still points at them; they are not reused yet.

`check` walks the whole tree and checks key order, separator bounds, leaf
depth, empty leaves and leaf links. The tests compare thousands of inserts and
deletes in random, sequential and reverse order, plus mixed workloads, against
a `BTreeMap`, running `check` as they go.

Tables keep their rows in page chains instead of the tree, freed pages are not
reused, and tree writes do not go through the log. Secondary indexes do use
the tree (see [Secondary indexes](#secondary-indexes)).

## Write-ahead log

Before a changed page goes to the database file, a record of the change is
appended to a separate log file and synced to disk. If the program dies
between the two steps, the log still says what was about to happen, which is
what crash recovery uses.

The invariant: **a page is never written to the database until the log
record that describes it is durable.** `bedrock::wal::WalPager` wraps a
pager and a log and enforces it. Call `begin`, then `log_page_write` with the
page's old and new bytes, then `write_page` with the new bytes. `write_page`
syncs the log first if it has not been synced yet, and rejects any page that
has no matching log record. `commit` and `abort` log the outcome and sync
the log before returning.

Log file format, all integers little-endian:

- A 32 byte header: the bytes `BEDROCKW`, a `u32` version, a `u32` page size, 12 zero
  bytes and a CRC-32 of the first 28 bytes.
- Records back to back, each a frame of a CRC-32 (covering the rest of the
  frame), a `u32` payload length, a `u64` log sequence number and the
  payload. Sequence numbers start at 1 and go up by one.
- Payloads are `Begin`, `PageWrite` (page number plus the full page before and
  after the change), `Commit` and `Abort`, each tagged with a transaction id.

`Wal::open` checks every checksum and sequence number. A cut-off or damaged
final record is a write that never finished, so it is dropped and the log is
trimmed to the last whole record. Damage anywhere earlier is an error.

The buffer pool does not route its writes through `WalPager`, and the SQL engine
does not use the log (see [Known limits](#known-limits)).

## Crash recovery

`bedrock::recovery::recover_files(db_path, wal_path)` brings a database back
to a consistent state after the process died. It opens both files, which
drops a torn final log record, and then makes three passes over the log:

1. Analysis sorts every transaction into committed (it has a `Commit`
   record), aborted (it has an `Abort` record) or in flight (neither).
2. Redo copies the new page images of committed transactions into the
   database file in log order, restoring commits that never reached the file.
3. Undo copies the old page images of aborted and in flight transactions back
   in reverse order, removing changes that reached the file without a commit.

Afterwards the database file is synced and each in flight transaction gets an
`Abort` record, so its id cannot be mistaken for a live one. The returned
`RecoveryReport` counts the records read, the transactions of each kind and
the pages redone and undone. `next_tx_id` is the first id that is safe to use
for new transactions. Running recovery again gives the same pages.

Recovery needs the log to be intact. A checksum failure anywhere but the final
record, or records that do not fit together, return `InvalidData` before any
page is changed. If an unfinished transaction wrote a page that a later
committed transaction also wrote, the commit decides the page; the caller is
expected to keep two transactions from changing one page at the same time.

`tests/recovery.rs` includes a test that starts a child process, kills it at
sixteen different points while it writes, and checks after each recovery that
the database holds exactly the committed data.

## Checkpoints

Without checkpoints the log only grows. `WalPager::checkpoint` copies every
logged change into the database file and trims the log back to its 32 byte
header:

1. The log is synced.
2. The same redo and undo passes recovery uses run against the database
   file: committed page images are written in log order, including ones that
   were logged but never written, and aborted changes are rolled back.
3. The database file is synced.
4. The log is cut to its header and synced. New records start again at
   LSN 1.

A crash before step 4 leaves the whole log in place, so the next recovery
repeats the work and ends with the same pages. After step 4 the database file
alone holds every committed change. A checkpoint refuses to run while a
transaction is active, since that transaction's undo images exist only in the
log. `set_checkpoint_threshold(Some(bytes))` makes `commit` and `abort`
checkpoint on their own once the log reaches that size and no transaction is
active. `bedrock::recovery::checkpoint_files(db_path, wal_path)` recovers a
pair of files and then checkpoints them.

`tests/checkpoint.rs` fails a checkpoint at every page write, with the last
write torn in half, and checks that recovery still gives exactly the committed
data. It also runs commit, rollback and checkpoint cycles over a table tree
and a secondary index tree, compares the file before and after each
checkpoint, and deletes the log at the end to show the file holds all the
data.

## Catalog and types

Bedrock stores four column types, `INTEGER` (`i64`), `REAL` (`f64`), `TEXT`
and `BLOB`, and any value can be `NULL`. `bedrock::types` has `ColumnType`
and `Value`. A value is checked against its column with `into_column`, which
widens an integer to a real and otherwise refuses a different type or a
`NULL` in a `NOT NULL` column. `Value::encode` and `encode_row` give the
stored bytes, and `Value::compare` is a total order: `NULL`, then numbers,
then text, then blobs.

`bedrock::catalog::Catalog` keeps every table and index definition inside the
database file. It lives in a chain of pages that starts at page 0, so it has
to be the first thing written to a new file. Each page
carries a magic, a version, the next page and a CRC-32; a catalog bigger than
one page takes more pages from the end of the file. Opening a file with a
damaged page, a chain that loops or leaves the file, or a payload that does not
decode returns `CatalogError::Corrupt`, never a panic.

```rust
let mut pager = Pager::create("app.db")?;
let mut catalog = Catalog::open(&mut pager)?;
catalog.create_table_from_sql(
    &mut pager,
    "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL)",
)?;
// Later, after reopening the file:
let catalog = Catalog::open(&mut Pager::open("app.db")?)?;
let users = catalog.table("users").unwrap();
```

`create_table`, `create_index`, `drop_table` and `drop_index` change the
catalog and save it in one call. Names are matched without regard to case.
Duplicate tables, indexes and columns, unknown tables and columns, empty
column lists and more than one primary key are errors, and `IF NOT EXISTS`
and `IF EXISTS` are honored. Dropping a table drops its indexes. Defaults must
be literals. Catalog writes go straight to the pager and do not use the
write-ahead log yet.

## SQL engine and shell

`bedrock::engine::Database` opens a database file and runs SQL against it.
`CREATE TABLE`, `DROP TABLE`, `CREATE INDEX`, `DROP INDEX`, `INSERT`,
`SELECT ... WHERE`, `UPDATE` and `DELETE` are supported. `SELECT` can sort and cut its rows with `ORDER BY`,
`LIMIT` and `OFFSET`, fold them with `COUNT`, `SUM`, `AVG`, `MIN`, `MAX`
and `GROUP BY`, and join tables with `INNER JOIN` and `LEFT JOIN`.

```rust
let mut db = Database::open_or_create("shop.db")?;
db.execute_sql("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT, price REAL)")?;
db.execute_sql("INSERT INTO items VALUES (1, 'lamp', 24.5), (2, 'desk', 180)")?;
let cheap = db.query("SELECT name FROM items WHERE price < 100")?;
let top = db.query("SELECT name FROM items ORDER BY price DESC LIMIT 1")?;
let stats = db.query("SELECT COUNT(*), AVG(price) FROM items")?;
```

Each table keeps its rows in a chain of pages that starts at the root page
recorded in the catalog. Rows are stored in insertion order. A query scans the
whole chain unless an index can answer its `WHERE` clause. `INSERT` checks
the column count, the types, `NOT NULL` and every `PRIMARY KEY` and `UNIQUE`
key before anything is written, and `UPDATE` checks the same for the changed
rows. Every statement is synced to disk before it returns, so its changes
survive closing and reopening the file.

Expressions support `=`, `!=`, `<`, `<=`, `>`, `>=`, `AND`, `OR`,
`NOT`, `IS [NOT] NULL`, `IN`, `BETWEEN`, `LIKE`, `||`, unary minus and
`+ - * / %`. Comparisons with `NULL` are unknown, and `WHERE` keeps only rows
whose condition is true. Integer math fails on overflow, and division by zero
gives `NULL`. `SELECT DISTINCT` parses but returns a "not supported yet" error.

`ORDER BY` sorts by one or more terms, each `ASC` (the default) or `DESC`. A
term can be a column, an expression, a select-list alias or the 1-based
position of an output column. Values sort by `Value::compare`, so `NULL` comes
first when ascending and last when descending, and rows that tie keep their
table order. `LIMIT` keeps at most that many rows and `OFFSET` skips rows
first; both run after `WHERE` and `ORDER BY` and must be non-negative
integers. `LIMIT 0` returns no rows. Both also work in the `SELECT` of an
`INSERT ... SELECT`.

Aggregates fold the rows a query reads into one value per group:

| Call | Result |
| --- | --- |
| `COUNT(*)` | every row, including rows of `NULL`s |
| `COUNT(x)` | the rows where `x` is not `NULL` |
| `SUM(x)` | the total, an `INTEGER` unless a `REAL` is added; fails on integer overflow |
| `AVG(x)` | the mean, always a `REAL` |
| `MIN(x)`, `MAX(x)` | the smallest or largest by `Value::compare`, so any type works |

All but `COUNT(*)` skip `NULL` values, and `SUM`, `AVG`, `MIN` and `MAX` give
`NULL` when there is nothing to fold. `SUM` and `AVG` accept only numbers.
`DISTINCT` inside a call, as in `COUNT(DISTINCT x)`, folds each distinct value
once. Without `GROUP BY` the whole table is one group, so an empty table still
returns one row: `COUNT` is 0 and the rest are `NULL`.

`GROUP BY` takes columns or expressions, a select-list alias, or the 1-based
position of an output column. `NULL` keys fall into one group, groups come out
in key order, and an empty input gives no groups. `HAVING` filters groups
after they are folded. The select list, `HAVING` and `ORDER BY` can mix
aggregates and grouping expressions, as in `SUM(qty) / COUNT(qty)`. An
aggregate in `WHERE`, an aggregate inside another, and a plain column that is
neither grouped nor inside an aggregate are errors.

```sql
SELECT region, COUNT(*) AS orders, SUM(qty) AS units
FROM sales
WHERE price IS NOT NULL
GROUP BY region
HAVING SUM(qty) >= 10
ORDER BY units DESC
LIMIT 3;
```

`JOIN` (or `INNER JOIN`) keeps the row pairs its `ON` condition accepts.
`LEFT JOIN` (or `LEFT OUTER JOIN`) also keeps each left row that matched
nothing, with `NULL` in every column of the right table. `CROSS JOIN` pairs
every row with every row. Joins chain left to right, so an `ON` condition can
read the tables before it but not the ones after.

```sql
SELECT c.name, COUNT(o.id) AS orders, SUM(o.total) AS spent
FROM customers AS c
LEFT JOIN orders o ON o.customer_id = c.id AND o.total > 10
WHERE c.city = 'Calgary'
GROUP BY c.name
ORDER BY spent DESC;
```

A table can take an alias, with or without `AS`, and is then named only by
that alias. A table joined to itself needs one, since two tables may not
share a name. Columns are named `alias.col`, or just `col` when only one
table has it; a bare name that more than one table has is an "ambiguous
column name" error. `SELECT *` lists every column of every table in join
order and `SELECT c.*` lists one table's columns.

`ON` runs during the join and `WHERE` runs on the joined rows. That matters
for `LEFT JOIN`: a condition on the right table in `ON` keeps the left row
with `NULL`s, while the same condition in `WHERE` drops it. `NULL` never
equals `NULL`, so rows with `NULL` join keys match nothing. Grouping,
`HAVING`, `ORDER BY` and `LIMIT` then work on the joined rows as they do on
one table.

Each join is a nested loop: every row so far is tried against every row of
the next table. The first table can still use an index for its `WHERE`
conditions, and `Database::explain` gives one line per table:

```text
SEARCH customers AS c USING INDEX customers_city (city = ?)
LEFT JOIN SCAN orders AS o
```

A dropped table's pages are not reused.

The `bedrock` binary is an interactive shell on one file, which it creates if
needed:

```sh
cargo run -- shop.db
```

```text
bedrock> SELECT id, name FROM items WHERE price < 100;
id | name
---+-----
1  | lamp
(1 row)
```

Statements end with a semicolon and may span lines. `.help` lists what is
supported and `.quit` or `.exit` leaves. Shell extras: `.tables` lists
tables, `.schema [TABLE]` prints the `CREATE TABLE` and `CREATE INDEX`
statements for one table or all of them, `.timer on|off` prints how long each statement takes, and
`.import FILE TABLE` imports a CSV file whose first row names the columns
to fill (quoted fields, `NULL` for unquoted empty fields, one statement so
a bad row imports nothing). Piped input runs as a script with
no prompts, so `cargo run -- shop.db < setup.sql` works too. A failed
statement prints an error and the session goes on; a script with any error
exits with status 1.

## Secondary indexes

`CREATE [UNIQUE] INDEX name ON table (col, ...)` builds a B-tree over the
rows already in the table, and `DROP INDEX` removes it. The definition
and the tree's root page live in the catalog, so indexes survive closing and
reopening the file.

```sql
CREATE TABLE orders (id INTEGER PRIMARY KEY, customer TEXT, total REAL);
CREATE INDEX orders_customer ON orders (customer, total);
SELECT id FROM orders WHERE customer = 'ada' AND total >= 50;
```

Each index key is the row's indexed values followed by the row's location
(its page and slot), so many rows can share a value. Values are encoded so
that comparing keys as bytes sorts them the way `Value::compare` does:
`NULL` first, numbers by value, text and blobs by bytes.

Every `INSERT`, `UPDATE` and `DELETE` keeps the table's indexes in step.
Before anything is written, each key is checked to fit in a tree node (about
1000 bytes of indexed values) and `UNIQUE` indexes reject duplicates the way
`UNIQUE` columns do, with `NULL`s allowed to repeat. A rewrite after an
`UPDATE` or `DELETE` can move rows, so the index then deletes the keys
that no longer match a row and inserts the new ones.

A `SELECT` uses an index when its `WHERE` clause has `AND`ed conditions
that compare a column with a constant: `=`, `<`, `<=`, `>`, `>=`, `BETWEEN` or
`IS NULL`. An index serves equality on its leading columns and then a range
on the next one, and the index matching the most columns wins. The lookup
reads only the index pages on the way and the table pages that hold the
matching rows; the full `WHERE` still runs on those rows. Without
`ORDER BY`, rows found through an index come back in index order.
`Database::explain` shows the choice without running the query:

```rust
assert_eq!(
    db.explain("SELECT id FROM orders WHERE customer = 'ada' AND total >= 50")?,
    "SEARCH orders USING INDEX orders_customer (customer = ? AND total >= ?)"
);
assert_eq!(db.explain("SELECT id FROM orders WHERE total > 10")?, "SCAN orders");
```

`tests/index.rs` runs hundreds of random `WHERE` clauses against two
copies of the same table, one indexed and one not, through inserts, updates
and deletes, and checks that both return the same rows. Another test damages
a table page and shows that an index lookup that never needs that page still
works while a full scan fails.

## One writer, many readers

`shared::SharedDatabase` wraps a database in a reader-writer lock for use
from many threads at once (wrap it in an `Arc` to share it). `SELECT`s run
under a read lock, so many readers run together; every other statement
takes the write lock, so writes go one at a time and never overlap a read.
A reader always sees whole statements, never a half-applied write.
`query`, `execute` and `execute_sql` pick the lock per statement, and
`read()` / `write()` hand out the guards directly. Page reads go through a
shared reference, which is what makes concurrent readers possible. A
threaded test runs eight readers during batched writes and checks no read
is torn.

## Snapshot reads (MVCC)

`mvcc::MvccDatabase` gives readers a snapshot of the last commit that never
waits for the writer, and a writer that never waits for readers. A snapshot
keeps returning the same rows, index entries and table definitions however
many newer commits land while it is held.

```rust
use bedrock::mvcc::MvccDatabase;

fn main() -> Result<(), bedrock::engine::EngineError> {
    let db = MvccDatabase::create("app.db")?;
    db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1), (2)")?;

    let reader = db.snapshot()?;
    db.execute_sql("INSERT INTO t VALUES (3); DELETE FROM t WHERE id = 1")?;

    assert_eq!(reader.query("SELECT id FROM t")?.rows.len(), 2); // still the old rows
    assert_eq!(db.query("SELECT id FROM t")?.rows.len(), 2);     // 2 and 3
    Ok(())
}
```

Versions are kept per page, not per row. Before the writer overwrites a page
that the last commit could see, the page's old image is saved in memory with
the commit timestamp that replaced it. A snapshot reads each page as of its own
timestamp, from the oldest saved image newer than it or from the file, so
table pages, index B-trees and the catalog are all versioned the same way and
indexed lookups, joins and aggregates read one consistent state. An image is
dropped as soon as no open snapshot can read it, and the store is empty when no
snapshot is open.

`begin_write` starts the one write transaction. Its changes stay invisible to
snapshots until `commit`; `rollback` (or dropping it) puts every page back.
`MvccDatabase::execute_sql` runs a batch as one transaction.

Things to know:

- Writes go one at a time. MVCC removes the wait between readers and the
  writer, not between two writers.
- Saved images live in memory, so a snapshot held open across many writes
  costs memory in proportion to the pages those writes changed.
- Writes still go straight to the file and are synced per statement. The
  write-ahead log is not involved, so a crash in the middle of a write
  transaction can leave it partly applied, as with the plain engine.
  Snapshots and saved images are in memory and gone after a restart.
- Timestamps count commits since the database was opened.

`tests/mvcc.rs` checks that a snapshot keeps its rows through updates, deletes
and inserts, that readers and the writer never wait on each other with threads,
that collection never drops a version an open snapshot reads (seeded random
runs compared against recorded results), and that a process killed between commits
reopens at its last commit.

## Raft storage layer

`bedrock::raftlog` keeps what a Raft node must not lose: the current term and
vote, the log, a snapshot and a small key-value store. Entries are opaque byte
payloads, so the layer has no idea what a command is.

```rust
use bedrock::raftlog::{HardState, LogEntry, RaftStore};

fn main() -> Result<(), bedrock::raftlog::RaftLogError> {
    let mut store = RaftStore::open("node1")?;
    store.save_hard_state(HardState { term: 2, voted_for: Some(1) })?;
    store.append(&[LogEntry::new(1, 2, b"put x 1".to_vec())])?;
    Ok(())
}
```

Every call is one checksummed record in a single journal file, synced before
the call returns, so a crash leaves it applied or not applied and a torn last
record is cut off on open. Appends must be contiguous with terms that never go
down, `truncate_from` drops a log suffix, and `save_snapshot` drops the covered
prefix and rewrites the journal so it shrinks. `tests/ballot_storage.rs` runs
[Ballot](https://github.com/DanielMellen-University/Ballot)'s storage tests
against it, plus crash cases at every byte of a record and a random comparison
with a reference store. The full list of guarantees is in the module docs.

## Known limits

- **SQL is not routed through the write-ahead log.** SQL statements and
  catalog changes write straight to the database file and sync before they
  return. A crash in the middle of a statement can leave it partly applied.
  The log, crash recovery and checkpoints work on their own API and are
  covered by tests, but the SQL engine does not use them yet.
- **One writer at a time.** Snapshot reads remove the wait between readers
  and the writer, not between two writers.
- **MVCC versions live in memory.** Old page versions are kept in memory, so
  a snapshot held open across many writes costs memory in proportion to the
  pages those writes changed. Snapshots and versions do not survive a restart.
- **The Raft storage layer keeps the whole log in memory**, and it takes no
  file lock, so one process should own a store directory at a time.
- **No file lock on the database.** Open a database file from one process at
  a time.
- Tables keep their rows in page chains rather than in the B-tree, freed
  pages are not reused, and SELECT DISTINCT is not supported yet.

## License

MIT
