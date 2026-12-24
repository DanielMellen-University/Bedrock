# Concurrent access

These are distinct Rust APIs. The SQL shell does not turn on either wrapper for you, and processes must not share a database file.

Back to the [Bedrock README](../README.md).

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
snapshots until `commit`. Explicit `rollback` restores pages and reports errors; rollback on drop is best effort.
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
