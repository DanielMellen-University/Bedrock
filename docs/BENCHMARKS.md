# Benchmarks

Back to the [Bedrock README](../README.md).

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

In this recorded run the index raised equality lookup throughput, while adding work to every insert. The scan and index totals use different operation counts; compare the per-second column, not the elapsed totals. These are historical figures, not a fresh run for the README update.
