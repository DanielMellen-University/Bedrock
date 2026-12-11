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

Use a single pager per file for now. There is no locking, cache, transaction
atomicity, write-ahead log, or crash recovery yet. A failed write may leave
partial data on disk. The pager does not execute SQL.

## License

MIT
