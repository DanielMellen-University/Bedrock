# Storage internals

This reference is for callers working below SQL. The SQL engine and its secondary indexes use the pager directly.

Back to the [Bedrock README](../README.md).

## Database file and pager

`bedrock::pager::Pager` provides uncached, fixed 4 KiB page storage.
`Pager::create` refuses to overwrite existing files; `Pager::open` validates
the header and requires a whole number of pages. The first 4 KiB are reserved
for the header: eight magic bytes, a little-endian `u32` format version,
a little-endian `u32` page size, and reserved zero bytes. Data page zero
follows the header. `append_page` allocates a page, `read_page` and
`write_page` address existing pages, and `sync` flushes the underlying file.

Use a single pager per file. The pager itself does not cache, log or lock. A failed write may leave partial data on disk. Recovery only applies to changes recorded through the separate WAL API.

## Buffer pool

`bedrock::buffer_pool::BufferPool` takes ownership of a pager and a nonzero
page capacity. Reads hit memory after the first load. Editing marks a
page dirty; the least recently used page is evicted when capacity is
reached, with write-back first if it was dirty. `append_page` writes through
without occupying a frame or evicting any cached data.

Call `flush()` to write dirty pages and sync the file before closing; dropping
the pool does not flush. The pool does not write to the log.
Use only one pager or pool per file. The SQL engine does not use this cache.
