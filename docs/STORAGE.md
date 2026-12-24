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

## B-tree

`bedrock::btree::BTree` is a B+tree of byte keys and byte values stored in
buffer pool pages. `BTree::create` appends an empty root leaf and
`BTree::open` takes a root page number back. The root page never moves: when
the root splits, its contents go to a new page and the root becomes an
internal node above the two halves, so a root number recorded in the catalog
stays valid.

```rust
let mut pool = BufferPool::new(Pager::create("fruit.db")?, NonZeroUsize::new(64).unwrap());
let tree = BTree::create(&mut pool)?;
tree.insert(&mut pool, b"apple", b"red")?;
assert_eq!(tree.get(&mut pool, b"apple")?, Some(b"red".to_vec()));
assert_eq!(tree.delete(&mut pool, b"apple")?, Some(b"red".to_vec()));
let a_words = tree.range(&mut pool, Bound::Included(b"a".as_slice()), Bound::Excluded(b"b".as_slice()))?;
pool.flush()?;
```

Leaves hold entries sorted by key and link to the next leaf, so `range` and
`entries` return keys in order by walking the leaves left to right. Internal
nodes hold separator keys and child page numbers. Inserting a key that is
already there replaces its value and returns the old one. A key can be up to
`MAX_KEY_LEN` (1008) bytes and a key plus its value up to `MAX_ENTRY_LEN`
(1014), so four of the largest entries fill a leaf and any full node splits
into two halves that fit. Every B+tree node page carries a CRC-32, and a damaged page
returns `BTreeError::Corrupt`.

`delete` removes a key and returns its old value, or `None` without
writing anything when the key is missing. A node below the root that drops
under half full merges with a sibling when the two fit in one page, and
otherwise takes entries from it so both end up about equally full; the
parent's separator key moves to match. Merges can cascade up the tree. When
the root is left with a single child, that child's contents move into the
root page and the tree gets one level shorter, so the root page number still
never changes. Pages that leave the tree are marked freed and read as damaged
if anything still points at them; they are not reused yet.

`check` walks the whole tree and checks key order, separator bounds, leaf
depth, empty leaves and leaf links. The tests compare thousands of inserts and
deletes in random, sequential and reverse order, plus mixed workloads, against
a `BTreeMap`, running `check` as they go.

Tables keep their rows in page chains instead of the tree, freed pages are not
reused, and tree writes do not go through the log. Secondary indexes do use
the tree (see [Secondary indexes](../README.md#secondary-indexes)).

## Write-ahead log

Before a changed page goes to the database file, a record of the change is
appended to a separate log file and synced to disk. If the program dies
between the two steps, the log still says what was about to happen, which is
what crash recovery uses.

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

The buffer pool does not route its writes through `WalPager`, and the SQL engine
does not use the log (see [Known limits](../README.md#known-limits)).

## Crash recovery

`bedrock::recovery::recover_files(db_path, wal_path)` brings a logged database back
to a consistent state after the process died. It opens both files, which
drops a torn final log record, and then makes three passes over the log:

1. Analysis sorts every transaction into committed (it has a `Commit`
   record), aborted (it has an `Abort` record) or in flight (neither).
2. Redo copies the new page images of committed transactions into the
   database file in log order, restoring commits that never reached the file.
3. Undo copies the old page images of aborted and in flight transactions back
   in reverse order, removing changes that reached the file without a commit.

Afterwards the database file is synced and each in flight transaction gets an
`Abort` record, so its id cannot be mistaken for a live one. The returned
`RecoveryReport` counts the records read, the transactions of each kind and
the pages redone and undone. `next_tx_id` is the first id that is safe to use
for new transactions. Running recovery again gives the same pages.

Recovery needs the log to be intact. A checksum failure anywhere but the final
record, or records that do not fit together, return `InvalidData` before any
page is changed. If an unfinished transaction wrote a page that a later
committed transaction also wrote, the commit decides the page; the caller is
expected to keep two transactions from changing one page at the same time.

`tests/recovery.rs` includes a test that starts a child process, kills it at
sixteen different points while it writes, and checks after each recovery that
the database holds exactly the committed data.

## Checkpoints

Without checkpoints the log only grows. `WalPager::checkpoint` copies every
logged change into the database file and trims the log back to its 32 byte
header:

1. The log is synced.
2. The same redo and undo passes recovery uses run against the database
   file: committed page images are written in log order, including ones that
   were logged but never written, and aborted changes are rolled back.
3. The database file is synced.
4. The log is cut to its header and synced. New records start again at
   LSN 1.

A crash before step 4 leaves the whole log in place, so the next recovery
repeats the work and ends with the same pages. After step 4 the database file
alone holds every committed change. A checkpoint refuses to run while a
transaction is active, since that transaction's undo images exist only in the
log. `set_checkpoint_threshold(Some(bytes))` makes `commit` and `abort`
checkpoint on their own once the log reaches that size and no transaction is
active. `bedrock::recovery::checkpoint_files(db_path, wal_path)` recovers a
pair of files and then checkpoints them.

`tests/checkpoint.rs` fails a checkpoint at every page write, with the last
write torn in half, and checks that recovery still gives exactly the committed
data. It also runs commit, rollback and checkpoint cycles over a table tree
and a secondary index tree, compares the file before and after each
checkpoint, and deletes the log at the end to show the file holds all the
data.
