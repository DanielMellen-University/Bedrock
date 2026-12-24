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

Add Bedrock as a Git dependency, or use a `path` dependency pointing at a local checkout:

```toml
[dependencies]
bedrock = { git = "https://github.com/DanielMellen-University/Bedrock.git" }
```

This example creates a new file in the working directory. `Database::create` refuses to overwrite an existing file. Use a fresh directory for each run.

```rust
use bedrock::{engine::Database, shell::format_value};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut db = Database::create("library-demo.db")?;
    db.execute_sql("CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL)")?;
    db.execute_sql("INSERT INTO books VALUES (1, 'The Wind in the Willows')")?;
    for row in db.query("SELECT title FROM books")?.rows {
        println!("{}", format_value(&row[0]));
    }
    Ok(())
}
```

`execute_sql` returns a result for each statement. `query` returns the columns and rows of a single `SELECT`. Open the same file later with `Database::open`.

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

## Further reading

- [SQL and shell reference](docs/SQL.md#catalog-and-types)

- [Storage internals](docs/STORAGE.md#database-file-and-pager)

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
