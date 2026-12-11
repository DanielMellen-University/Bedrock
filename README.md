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

Use a single pager per file for now. The pager itself does not cache. There is no locking, transaction
atomicity, write-ahead log, or crash recovery yet. A failed write may leave
partial data on disk. The pager does not execute SQL.

## Buffer pool

`bedrock::buffer_pool::BufferPool` takes ownership of a pager and a nonzero
page capacity. Reads hit memory after the first load. Editing marks a
page dirty; the least recently used page is evicted when capacity is
reached, with write-back first if it was dirty. `append_page` writes through
without occupying a frame or evicting any cached data.

Call `flush()` to write dirty pages and sync the file before closing; dropping
the pool does not flush. There is no WAL, crash recovery, or concurrency yet.
Use only one pager or pool per file.

## License

MIT
