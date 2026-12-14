# Changelog

All notable changes to Bedrock are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [1.0.0] - 2026-12-14

First release. Bedrock is an embedded relational database written in Rust with
no dependencies outside the standard library: a library to link into a program
and a command-line shell.

### Added

- Database file and pager with a file header and fixed 4 KiB pages.
- Buffer pool with LRU eviction and dirty page tracking.
- B-tree with lookup, range scans, insert with splits, delete with merge and
  borrow, and a structural check.
- Write-ahead log that records page images before they reach the database
  file, crash recovery that redoes committed transactions and undoes
  unfinished ones, and checkpoints that copy logged changes into the file and
  trim the log.
- SQL lexer and parser with line and column error positions.
- Catalog of table and index definitions stored in the database, with the
  INTEGER, REAL, TEXT and BLOB types.
- SQL engine: CREATE and DROP TABLE, INSERT (including INSERT SELECT),
  SELECT with WHERE, UPDATE and DELETE, with PRIMARY KEY, UNIQUE and NOT NULL
  checks.
- Interactive shell with .tables, .schema, .timer and CSV import.
- Secondary indexes, UNIQUE indexes, and index lookups for WHERE conditions,
  with EXPLAIN.
- INNER, LEFT and CROSS JOIN.
- Aggregates COUNT, SUM, AVG, MIN and MAX, with GROUP BY and HAVING.
- ORDER BY, LIMIT and OFFSET.
- One writer and many readers through shared::SharedDatabase.
- Raft storage layer in bedrock::raftlog for Ballot's log and state.
- Snapshot reads (MVCC) through mvcc::MvccDatabase: a reader keeps seeing its
  snapshot while the writer commits newer rows, and neither waits for the
  other.
- Insert and lookup benchmarks in examples/bench.rs.

### Known limits

- SQL statements and catalog changes write straight to the database file and
  are not routed through the write-ahead log, so a crash in the middle of a
  statement can leave it partly applied. The log, recovery and checkpoints are
  used by the lower level WAL API and its tests.
- Writes go one at a time. Snapshot reads remove the wait between readers and
  the writer, not between two writers.
- MVCC keeps old page versions in memory. A snapshot held open across many
  writes costs memory in proportion to the pages those writes changed, and
  snapshots do not survive a restart.
- The Raft storage layer keeps the whole log in memory and takes no file lock.
- There is no file lock, so one process should open a database file at a time.
- Tables keep rows in page chains, freed pages are not reused, and SELECT
  DISTINCT is not supported yet.
