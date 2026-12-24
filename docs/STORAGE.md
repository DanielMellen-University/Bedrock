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
