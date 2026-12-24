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
