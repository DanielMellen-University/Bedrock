# Bedrock

[![Rust stable CI](https://github.com/DanielMellen-University/Bedrock/actions/workflows/rust.yml/badge.svg?branch=main)](https://github.com/DanielMellen-University/Bedrock/actions/workflows/rust.yml) [![MIT license](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

Bedrock is a Rust database library and a SQL shell. Open a local file, run a query, and close it again. There is no server to configure and no dependency outside the Rust standard library.

The project is small enough to follow a query from SQL text to the 4 KiB pages it reads. Tables store rows in page chains. Secondary indexes use a B+tree, so a matching filter can find rows without scanning the whole table.

**Durability boundary:** SQL writes are synced to the database file, but they do not go through the write-ahead log. Crash recovery and checkpoints are available to callers of the separate page API. See [known limits](#known-limits).

- [Quick start](#quick-start) builds the shell and runs a first session.
- [Benchmarks](docs/BENCHMARKS.md#benchmarks) has insert and lookup numbers.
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

The Bedrock shell below was recorded against a disposable database with the same three rows. It shows the indexed query and `.tables` in a real interactive session.

![Bedrock SQL shell returning lamp and chair for items priced below 100](docs/bedrock-sql-demo.png)

[Raw terminal recording](docs/bedrock-sql-demo.cast). The query returns:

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

## Further reading

- [Benchmarks](docs/BENCHMARKS.md#benchmarks)

- [Raft storage](docs/RAFT.md#raft-storage-layer)

- [Concurrent access](docs/CONCURRENCY.md#one-writer-many-readers)

- [SQL and shell reference](docs/SQL.md#catalog-and-types)

- [Storage internals](docs/STORAGE.md#database-file-and-pager)

## Known limits

- SQL writes and catalog changes sync directly to the database file. A crash during a write can leave it partly applied; the separate WAL API does not protect that SQL session.
- Open one database file from one process. Bedrock does not take a cross-process file lock. Inside a process, the Rust wrappers still allow only one writer.
- MVCC snapshots and old page images are held in memory. Keeping a snapshot open while pages change can increase memory use; snapshots do not survive a restart.
- Freed pages are not reused. Joins use nested loops, and top-level `SELECT DISTINCT` is not implemented.
- The Raft store is an API, not a service. It keeps replayed state in memory and expects one process per store directory.

## License

MIT
