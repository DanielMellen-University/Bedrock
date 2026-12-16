# Bedrock design

This doc explains what Bedrock is, the decisions that are locked, and the ideas you need to understand to follow the code.

## What it is

Bedrock is a small relational database you can link into a program, the way SQLite works, plus a command-line shell for typing SQL. There is no server. A program opens a database file and runs SQL against it.

Data is stored on disk in fixed-size 4 KiB pages. Tables keep their rows in chains of pages, and secondary indexes are B-trees. The write-ahead log is a lower level API: changes made through it are logged before they touch the main file, so if the program crashes or the power goes out, recovery replays the log on startup and nothing that was committed is lost. SQL statements write straight to the database file and do not go through the log.

## Locked decisions

| Decision | Choice |
| --- | --- |
| Language | Rust |
| Shape | Embedded library plus a CLI shell |
| Storage | Fixed 4 KiB pages on disk, B-tree secondary indexes, write-ahead log and crash recovery as a lower level API |
| Concurrency | One writer, many readers, plus snapshot reads that never wait for the writer (MVCC). |
| SQL | CREATE TABLE, INSERT, SELECT with WHERE, UPDATE, DELETE, indexes, joins, and aggregates (COUNT, SUM, AVG, MIN, MAX, GROUP BY) |

All backlog items are done.

## How it works

From the bottom up:

1. **Pager.** The database file is split into fixed 4 KiB pages. The pager reads and writes one page at a time by page number, and a file header at the start records things like the file format and the root page of the tree.
2. **Buffer pool.** Disk is slow, so the buffer pool keeps recently used pages in memory. It tracks which pages were changed (dirty pages) and, when it is full, evicts the page that was used least recently (LRU). Dirty pages are written to disk on flush.
3. **B-tree.** Secondary indexes are B-trees, and tables keep their rows in chains of pages. Leaf nodes hold keys and rows in sorted order, and internal nodes hold keys that point to child pages. A lookup walks down from the root, so it only reads a few pages even in a big table. When a node fills up, it splits into two and pushes a key up to its parent. Deletes merge or borrow from sibling nodes to keep the tree balanced.
4. **Write-ahead log (WAL).** Before a changed page is written to the main file, a record describing the change is appended to the log. On startup after a crash, recovery redoes changes from committed transactions and undoes changes from transactions that never committed. Checkpoints copy logged changes into the main file and trim the log.
5. **SQL front end.** A lexer splits SQL text into tokens, and a parser turns the tokens into a syntax tree. Bad SQL gives an error with a line and column.
6. **Catalog.** Table and index definitions are stored inside the database itself, so they survive a reopen. Column types are INTEGER, REAL, TEXT and BLOB.
7. **Executor.** Runs the statements: INSERT, SELECT with WHERE, aggregates with GROUP BY and HAVING, ORDER BY and LIMIT, UPDATE, DELETE and joins.
8. **Concurrency.** A reader-writer lock lets many readers run together while writers go one at a time.
9. **Snapshots (MVCC).** Readers can take a snapshot of the last commit and keep reading it while the writer commits newer rows. Every commit gets a timestamp. Before the writer overwrites a page the last commit could see, the old image is saved in memory with that timestamp. A snapshot reads each page as of its own timestamp, so table pages, index pages and the catalog are all consistent, and images no open snapshot can read are dropped. Versions are per page rather than per row, which keeps indexes correct without extra bookkeeping.
10. **CLI shell.** An interactive prompt for typing SQL, with extras like `.tables`, `.schema`, timing and CSV import.

## How a query runs

SQL text, to tokens (lexer), to a syntax tree (parser), to the engine, which uses the catalog to find each table's page chain or index and reads and writes those pages. SQL changes are written straight to the file and synced, not logged.

## Dependencies

- Nothing blocks Bedrock.
- Ballot uses Bedrock for storage through `bedrock::raftlog` (backlog item 19). The API is in place, Ballot's storage tests run against it, and Ballot stores its log and state in Bedrock when built with its optional `bedrock` feature.

## Concepts to understand

- Why databases store data in fixed-size pages, and what the buffer pool does.
- How a B-tree finds a key in a few page reads, and what happens when a node splits.
- Why the write-ahead log is written before the data page, and how redo and undo recover after a crash.
- What one writer and many readers allows, and what MVCC adds: readers that never wait and keep their snapshot.
- How a SQL string goes from text to a syntax tree to reading B-tree pages.

## Main risks

## Known limits

- SQL statements and catalog changes are not routed through the write-ahead log, so a crash in the middle of a statement can leave it partly applied.
- Writes go one at a time. MVCC removes the wait between readers and the writer, not between two writers.
- MVCC keeps old page versions in memory, and snapshots do not survive a restart.
- Tables keep rows in page chains, freed pages are not reused, and SELECT DISTINCT is not supported.
