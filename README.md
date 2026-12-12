# Bedrock

**Status: in development.**

Bedrock is a small relational database written in Rust that you link into a program, the way SQLite works, plus a command-line shell for typing SQL. The storage design calls for an on-disk B-tree and a write-ahead log for crash recovery. It will also become the storage layer for [Ballot](https://github.com/DanielMellen-University/Ballot), a Raft key-value store.

- [DESIGN.md](DESIGN.md) explains the locked decisions and how the pieces fit together.
- [ROADMAP.md](ROADMAP.md) lists the milestones.
- [BACKLOG.md](BACKLOG.md) is the ranked list of features to build.

## Build and test

```sh
cargo build
cargo test
```

## Database file and pager

`bedrock::pager::Pager` provides uncached, fixed 4 KiB page storage.
`Pager::create` refuses to overwrite existing files; `Pager::open` validates
the header and requires a whole number of pages. The first 4 KiB are reserved
for the header: eight magic bytes, a little-endian `u32` format version,
a little-endian `u32` page size, and reserved zero bytes. Data page zero
follows the header. `append_page` allocates a page, `read_page` and
`write_page` address existing pages, and `sync` flushes the underlying file.

Use a single pager per file for now. The pager itself does not cache or log. There is no locking or crash recovery yet. A failed write may leave
partial data on disk. The pager does not execute SQL.

## Buffer pool

`bedrock::buffer_pool::BufferPool` takes ownership of a pager and a nonzero
page capacity. Reads hit memory after the first load. Editing marks a
page dirty; the least recently used page is evicted when capacity is
reached, with write-back first if it was dirty. `append_page` writes through
without occupying a frame or evicting any cached data.

Call `flush()` to write dirty pages and sync the file before closing; dropping
the pool does not flush. The pool does not write to the log yet, and there is no crash recovery or concurrency yet.
Use only one pager or pool per file.

## Write-ahead log

Before a changed page goes to the database file, a record of the change is
appended to a separate log file and synced to disk. If the program dies
between the two steps, the log still says what was about to happen, which is
what crash recovery will use later.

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

Not done yet: nothing reads the log back to recover, the buffer pool does not
route its writes through `WalPager`, and the log is never trimmed.

## License

MIT
