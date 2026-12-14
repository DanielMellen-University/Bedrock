# Bedrock backlog

Items are ranked from highest priority. Agents claim the lowest-numbered open item, one item per PR. Each PR is made of small working commits and is merged with a normal merge, never a squash.

1. **Repo setup and design doc (done).** Cargo project, CI (fmt, Clippy, tests) and this plain-English design doc. Done when CI is green on an empty library and the design doc explains pages, the B-tree and the log.
2. **Database file and pager (done).** Fixed 4 KiB pages, file header, read and write page by number. Done when a test writes pages, reopens the file and reads back the same bytes.
3. **Buffer pool (done).** Caches pages in memory, tracks dirty pages, evicts with LRU when full. Done when repeated reads of one page hit memory once, and dirty pages reach disk on flush.
4. **B-tree lookup and insert (done).** Leaf and internal node layout, search, insert with leaf splits. Done when 10,000 random keys insert and every one is found in sorted order.
5. **B-tree delete and rebalance (done).** Delete keys, merge or borrow from sibling nodes. Done when deleting half the keys keeps the tree balanced and the rest findable.
6. **Write-ahead log (done).** Every change is appended to the log before its page is written. Done when the log holds a record for each change, and a test proves log-before-page order.
7. **Crash recovery (done).** Redo committed transactions and undo unfinished ones when the file reopens. Done when a test kills the process at random points during writes and reopen always shows only committed data.
8. **SQL lexer and parser (done).** Turns SQL text into a syntax tree for the supported statements. Done when each supported statement parses, and bad SQL gives an error with line and column.
9. **Catalog and types (done).** Stores table and index definitions inside the database; INTEGER, REAL, TEXT, BLOB. Done when CREATE TABLE survives a reopen and its columns are listed correctly.
10. **Basic statements and CLI shell (done).** INSERT, SELECT with WHERE, UPDATE, DELETE, plus an interactive shell. Done when a shell script of these statements prints the expected rows.
11. **Secondary indexes (done).** CREATE INDEX and using an index for WHERE lookups. Done when an indexed lookup returns the same rows as a full scan, checked by a test.
12. **Joins (done).** INNER JOIN and LEFT JOIN of two or more tables. Done when join results on a fixed dataset match hand-computed answers.
13. **Aggregates and GROUP BY (done).** COUNT, SUM, AVG, MIN, MAX, with and without GROUP BY. Done when aggregate results match hand-computed answers, including NULL handling.
14. **One writer, many readers (done).** A reader-writer lock so many readers run together and writers go one at a time. Done when a threaded test runs many readers during writes with no torn reads.
15. **ORDER BY and LIMIT (done).** Sorting results and cutting them to a count. Done when sorted output matches a reference sort, with and without LIMIT.
16. **Checkpoints (done).** Copies logged changes into the main file and trims the log. Done when after a checkpoint the log is smaller and recovery still gives the same data.
17. **Shell extras (done).** `.tables`, `.schema`, timing, and importing CSV. Done when each shell command works in a scripted session test.
18. **Docs, benchmarks and v1.0 (done).** README, quick start, insert and lookup benchmarks. Done when a new reader can build it and run the shell from the README alone.
19. **Storage layer for Ballot (done).** Stable API that Ballot's storage trait calls for its log and state. Done when Ballot's storage tests pass against Bedrock.
20. **MVCC (later).** Multiple row versions so readers and writers never block each other. Done when a reader keeps seeing its snapshot while a writer commits newer rows.
