//! Page-backed B+tree that maps byte keys to byte values.
//!
//! A tree lives in pages from any [`Pages`] source, such as a
//! [`BufferPool`](crate::buffer_pool::BufferPool). Its root page number never
//! changes, so a caller can record it once (in the catalog, say) and reopen the
//! tree later. When the root fills up, its contents move to a new page and the
//! root becomes an internal node above that page and its new sibling.
//!
//! Every node page starts with a 24 byte header, all little-endian: a CRC-32 of
//! the rest of the header and the body, the bytes `BTRE`, a kind byte (1 for
//! a leaf, 2 for an internal node, 3 for a freed page), a zero byte, a `u16` cell count, a `u16`
//! body length, two zero bytes and a `u64` link. In a leaf the link is the next
//! leaf to the right, or `u64::MAX` for the last leaf. In an internal node it is
//! the child for keys below the first cell.
//!
//! Leaf cells are a `u16` key length, a `u16` value length, the key and the
//! value. Internal cells are a `u16` key length, a `u64` child page and the
//! key; that child holds keys from its key up to, but not including, the next
//! cell's key. Keys compare as bytes, and inserting a key that is already in
//! the tree replaces its value.
//!
//! A node below the root that falls under half full after a delete either
//! merges with a sibling, when both fit in one page, or takes entries from it
//! so the two end up about equally full. A merge frees the right-hand page by
//! marking it freed, so a link that still points at it reads as damaged.
//! Freed pages are not reused yet.
//!
//! The tree reads and writes through its page source, so changes reach the
//! file when that source is flushed. Writes do not go through the write-ahead log yet.

use std::{collections::HashSet, fmt, io, ops::Bound};

use crate::{
    buffer_pool::{Page, Pages, ReadPages},
    pager::PAGE_SIZE,
    wal::crc32,
};

const MAGIC: &[u8; 4] = b"BTRE";
const HEADER_LEN: usize = 24;
const BODY_MAX: usize = PAGE_SIZE - HEADER_LEN;
const LEAF: u8 = 1;
const INTERNAL: u8 = 2;
const FREE: u8 = 3;
/// The link of the last leaf.
const NO_PAGE: u64 = u64::MAX;
/// No real tree gets near this deep, so a deeper walk means pages loop.
const MAX_DEPTH: usize = 64;
/// One cell takes at most a quarter of a node, so an overfull node always
/// splits into two halves that fit.
const MAX_CELL_LEN: usize = BODY_MAX / 4;

/// The most bytes a key and its value may take together. Four entries of
/// this size fill a leaf exactly.
pub const MAX_ENTRY_LEN: usize = MAX_CELL_LEN - 4;
/// The longest key, so that it also fits in an internal node cell.
pub const MAX_KEY_LEN: usize = MAX_CELL_LEN - 10;

/// Why a B-tree operation failed.
#[derive(Debug)]
pub enum BTreeError {
    Io(io::Error),
    /// A node page is damaged or was not written by Bedrock.
    Corrupt(String),
    /// A key of this many bytes is longer than [`MAX_KEY_LEN`].
    KeyTooLarge(usize),
    /// A key and value of this many bytes are longer than [`MAX_ENTRY_LEN`].
    EntryTooLarge(usize),
}

impl fmt::Display for BTreeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BTreeError::Io(error) => write!(f, "B-tree I/O error: {error}"),
            BTreeError::Corrupt(reason) => write!(f, "B-tree data is damaged: {reason}"),
            BTreeError::KeyTooLarge(len) => {
                write!(f, "key is {len} bytes, more than the {MAX_KEY_LEN} allowed")
            }
            BTreeError::EntryTooLarge(len) => write!(
                f,
                "key and value are {len} bytes, more than the {MAX_ENTRY_LEN} allowed"
            ),
        }
    }
}

impl std::error::Error for BTreeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            BTreeError::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for BTreeError {
    fn from(error: io::Error) -> BTreeError {
        BTreeError::Io(error)
    }
}

fn corrupt<T>(page: u64, reason: &str) -> Result<T, BTreeError> {
    Err(BTreeError::Corrupt(format!("page {page}: {reason}")))
}

/// A key and its value.
pub type Entry = (Vec<u8>, Vec<u8>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Node {
    /// Entries sorted by key, and the next leaf to the right.
    Leaf { entries: Vec<Entry>, next: u64 },
    /// The child for keys below the first cell, then sorted (key, child) cells.
    Internal {
        first: u64,
        cells: Vec<(Vec<u8>, u64)>,
    },
}

fn leaf_cell_len(key: &[u8], value: &[u8]) -> usize {
    4 + key.len() + value.len()
}

fn internal_cell_len(key: &[u8]) -> usize {
    10 + key.len()
}

impl Node {
    fn body_len(&self) -> usize {
        match self {
            Node::Leaf { entries, .. } => entries.iter().map(|(k, v)| leaf_cell_len(k, v)).sum(),
            Node::Internal { cells, .. } => cells.iter().map(|(k, _)| internal_cell_len(k)).sum(),
        }
    }

    fn encode(&self) -> Page {
        let mut body = Vec::with_capacity(BODY_MAX);
        let (kind, count, link) = match self {
            Node::Leaf { entries, next } => {
                for (key, value) in entries {
                    body.extend_from_slice(&(key.len() as u16).to_le_bytes());
                    body.extend_from_slice(&(value.len() as u16).to_le_bytes());
                    body.extend_from_slice(key);
                    body.extend_from_slice(value);
                }
                (LEAF, entries.len(), *next)
            }
            Node::Internal { first, cells } => {
                for (key, child) in cells {
                    body.extend_from_slice(&(key.len() as u16).to_le_bytes());
                    body.extend_from_slice(&child.to_le_bytes());
                    body.extend_from_slice(key);
                }
                (INTERNAL, cells.len(), *first)
            }
        };
        debug_assert_eq!(body.len(), self.body_len());
        assert!(body.len() <= BODY_MAX, "node does not fit in a page");
        let mut page = [0; PAGE_SIZE];
        page[4..8].copy_from_slice(MAGIC);
        page[8] = kind;
        page[10..12].copy_from_slice(&(count as u16).to_le_bytes());
        page[12..14].copy_from_slice(&(body.len() as u16).to_le_bytes());
        page[16..24].copy_from_slice(&link.to_le_bytes());
        let end = HEADER_LEN + body.len();
        page[HEADER_LEN..end].copy_from_slice(&body);
        let crc = crc32(&page[4..end]);
        page[..4].copy_from_slice(&crc.to_le_bytes());
        page
    }

    fn decode(number: u64, page: &Page) -> Result<Node, BTreeError> {
        if &page[4..8] != MAGIC {
            return corrupt(number, "not a B-tree page");
        }
        let body_len = usize::from(u16::from_le_bytes([page[12], page[13]]));
        if body_len > BODY_MAX {
            return corrupt(number, "body runs past the page end");
        }
        let end = HEADER_LEN + body_len;
        let stored = u32::from_le_bytes([page[0], page[1], page[2], page[3]]);
        if stored != crc32(&page[4..end]) {
            return corrupt(number, "checksum does not match");
        }
        let count = usize::from(u16::from_le_bytes([page[10], page[11]]));
        let link = u64::from_le_bytes(page[16..24].try_into().expect("eight bytes"));
        let mut body = Reader {
            page: number,
            rest: &page[HEADER_LEN..end],
        };
        let node = match page[8] {
            LEAF => {
                let mut entries = Vec::with_capacity(count);
                for _ in 0..count {
                    let key_len = body.u16()?;
                    let value_len = body.u16()?;
                    let key = body.take(key_len)?.to_vec();
                    let value = body.take(value_len)?.to_vec();
                    if key.len() > MAX_KEY_LEN || leaf_cell_len(&key, &value) > MAX_CELL_LEN {
                        return corrupt(number, "cell is too large");
                    }
                    entries.push((key, value));
                }
                if !entries.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                    return corrupt(number, "keys are out of order");
                }
                Node::Leaf {
                    entries,
                    next: link,
                }
            }
            INTERNAL => {
                if count == 0 || link == NO_PAGE {
                    return corrupt(number, "internal node has no children");
                }
                let mut cells = Vec::with_capacity(count);
                for _ in 0..count {
                    let key_len = body.u16()?;
                    let child = body.u64()?;
                    let key = body.take(key_len)?.to_vec();
                    if key.len() > MAX_KEY_LEN || child == NO_PAGE {
                        return corrupt(number, "internal cell is invalid");
                    }
                    cells.push((key, child));
                }
                if !cells.windows(2).all(|pair| pair[0].0 < pair[1].0) {
                    return corrupt(number, "keys are out of order");
                }
                Node::Internal { first: link, cells }
            }
            FREE => return corrupt(number, "page was freed"),
            _ => return corrupt(number, "unknown node kind"),
        };
        if !body.rest.is_empty() {
            return corrupt(number, "bytes left after the last cell");
        }
        Ok(node)
    }
}

struct Reader<'a> {
    page: u64,
    rest: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8], BTreeError> {
        if len > self.rest.len() {
            return corrupt(self.page, "cell runs past the body end");
        }
        let (head, rest) = self.rest.split_at(len);
        self.rest = rest;
        Ok(head)
    }

    fn u16(&mut self) -> Result<usize, BTreeError> {
        let bytes = self.take(2)?;
        Ok(usize::from(u16::from_le_bytes([bytes[0], bytes[1]])))
    }

    fn u64(&mut self) -> Result<u64, BTreeError> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("eight bytes"),
        ))
    }
}

fn read_node(pool: &mut impl ReadPages, number: u64) -> Result<Node, BTreeError> {
    Node::decode(number, pool.read_page(number)?)
}

fn write_node(pool: &mut impl Pages, number: u64, node: &Node) -> Result<(), BTreeError> {
    *pool.edit_page(number)? = node.encode();
    Ok(())
}

/// Mark a page that left the tree as freed.
fn free_page(pool: &mut impl Pages, number: u64) -> Result<(), BTreeError> {
    let page = pool.edit_page(number)?;
    *page = [0; PAGE_SIZE];
    page[4..8].copy_from_slice(MAGIC);
    page[8] = FREE;
    page[16..24].copy_from_slice(&NO_PAGE.to_le_bytes());
    let crc = crc32(&page[4..HEADER_LEN]);
    page[..4].copy_from_slice(&crc.to_le_bytes());
    Ok(())
}

/// The child of an internal node that holds `key`.
fn child_for(first: u64, cells: &[(Vec<u8>, u64)], key: &[u8]) -> u64 {
    match cells.partition_point(|(cell, _)| cell.as_slice() <= key) {
        0 => first,
        i => cells[i - 1].1,
    }
}

/// Where to cut an overfull node: the first cell at which the cells before
/// it hold at least half the bytes.
fn split_point(lens: &[usize]) -> usize {
    let total: usize = lens.iter().sum();
    let mut left = 0;
    for (i, len) in lens.iter().enumerate() {
        if left * 2 >= total {
            return i;
        }
        left += len;
    }
    lens.len()
}

/// Write a node back to its page, or split it if it no longer fits.
///
/// A split keeps the lower half on `number` and moves the upper half to a new
/// page. It returns the first key of the new page and its number, for the
/// parent to add.
fn store(
    pool: &mut impl Pages,
    number: u64,
    node: Node,
) -> Result<Option<(Vec<u8>, u64)>, BTreeError> {
    if node.body_len() <= BODY_MAX {
        write_node(pool, number, &node)?;
        return Ok(None);
    }
    match node {
        Node::Leaf { mut entries, next } => {
            let lens: Vec<usize> = entries.iter().map(|(k, v)| leaf_cell_len(k, v)).collect();
            let upper = entries.split_off(split_point(&lens));
            let separator = upper[0].0.clone();
            let right = pool.append_page(
                &Node::Leaf {
                    entries: upper,
                    next,
                }
                .encode(),
            )?;
            write_node(
                pool,
                number,
                &Node::Leaf {
                    entries,
                    next: right,
                },
            )?;
            Ok(Some((separator, right)))
        }
        Node::Internal { first, mut cells } => {
            let lens: Vec<usize> = cells.iter().map(|(k, _)| internal_cell_len(k)).collect();
            let mut upper = cells.split_off(split_point(&lens));
            // The middle key moves up to the parent; its child becomes the
            // first child of the new node.
            let (separator, upper_first) = upper.remove(0);
            let right = pool.append_page(
                &Node::Internal {
                    first: upper_first,
                    cells: upper,
                }
                .encode(),
            )?;
            write_node(pool, number, &Node::Internal { first, cells })?;
            Ok(Some((separator, right)))
        }
    }
}

/// Move the lower half of a split root to a new page and make the root an
/// internal node over both halves, so the root page number stays the same.
fn grow_root(pool: &mut impl Pages, root: u64, cell: (Vec<u8>, u64)) -> Result<(), BTreeError> {
    let lower = *pool.read_page(root)?;
    let first = pool.append_page(&lower)?;
    write_node(
        pool,
        root,
        &Node::Internal {
            first,
            cells: vec![cell],
        },
    )
}

/// Where to cut the cells of two siblings so the halves are as even as
/// possible. In internal nodes the cell at the cut moves up to the parent and
/// counts toward neither half. The halves are never empty.
fn even_cut(lens: &[usize], internal: bool) -> usize {
    let total: usize = lens.iter().sum();
    let mut best = (usize::MAX, 1);
    let mut left = 0;
    for cut in 1..lens.len() - usize::from(internal) {
        left += lens[cut - 1];
        let right = total - left - if internal { lens[cut] } else { 0 };
        if left.max(right) < best.0 {
            best = (left.max(right), cut);
        }
    }
    best.1
}

/// A node below the root that needs a sibling's help: less than half full.
fn underfull(node: &Node) -> bool {
    node.body_len() * 2 < BODY_MAX
}

/// Fix the too-empty child at position `i` of an internal node, whose new
/// contents are `node`. Position 0 is `first` and position `i` is
/// `cells[i - 1]`. The child pairs with its left sibling, or with its right
/// one when it is the first child. If both fit in one page they merge into
/// the left page, the right page is freed and its separator leaves `cells`.
/// Otherwise the pair is cut evenly and the separator between them changes.
fn rebalance(
    pool: &mut impl Pages,
    first: u64,
    cells: &mut Vec<(Vec<u8>, u64)>,
    i: usize,
    node: Node,
) -> Result<(), BTreeError> {
    // The pair is children j and j + 1, split by cells[j].
    let j = i.saturating_sub(1);
    let left_page = if j == 0 { first } else { cells[j - 1].1 };
    let right_page = cells[j].1;
    let (left, right) = if i == j {
        (node, read_node(pool, right_page)?)
    } else {
        (read_node(pool, left_page)?, node)
    };
    match (left, right) {
        (
            Node::Leaf {
                entries: mut all, ..
            },
            Node::Leaf { entries, next },
        ) => {
            all.extend(entries);
            let lens: Vec<usize> = all.iter().map(|(k, v)| leaf_cell_len(k, v)).collect();
            if lens.iter().sum::<usize>() <= BODY_MAX {
                write_node(pool, left_page, &Node::Leaf { entries: all, next })?;
                free_page(pool, right_page)?;
                cells.remove(j);
            } else {
                let upper = all.split_off(even_cut(&lens, false));
                cells[j].0 = upper[0].0.clone();
                let lower = Node::Leaf {
                    entries: all,
                    next: right_page,
                };
                write_node(pool, left_page, &lower)?;
                write_node(
                    pool,
                    right_page,
                    &Node::Leaf {
                        entries: upper,
                        next,
                    },
                )?;
            }
        }
        (
            Node::Internal {
                first: left_first,
                cells: mut all,
            },
            Node::Internal {
                first: right_first,
                cells: upper,
            },
        ) => {
            // The separator comes down between the two halves.
            all.push((cells[j].0.clone(), right_first));
            all.extend(upper);
            let lens: Vec<usize> = all.iter().map(|(k, _)| internal_cell_len(k)).collect();
            if lens.iter().sum::<usize>() <= BODY_MAX {
                let merged = Node::Internal {
                    first: left_first,
                    cells: all,
                };
                write_node(pool, left_page, &merged)?;
                free_page(pool, right_page)?;
                cells.remove(j);
            } else {
                let mut upper = all.split_off(even_cut(&lens, true));
                let (separator, upper_first) = upper.remove(0);
                cells[j].0 = separator;
                let lower = Node::Internal {
                    first: left_first,
                    cells: all,
                };
                write_node(pool, left_page, &lower)?;
                let upper = Node::Internal {
                    first: upper_first,
                    cells: upper,
                };
                write_node(pool, right_page, &upper)?;
            }
        }
        _ => return corrupt(left_page, "siblings are at different depths"),
    }
    Ok(())
}

type DeleteResult = Result<Option<(Vec<u8>, Node)>, BTreeError>;

/// Delete `key` below `number`. When the key is there, return its value and
/// the node's new contents without writing them: the caller writes the node
/// back, splits it or rebalances it, since a node left too empty needs its
/// parent's help. Nothing is written for a missing key.
fn delete_below(pool: &mut impl Pages, number: u64, key: &[u8], depth: usize) -> DeleteResult {
    if depth > MAX_DEPTH {
        return corrupt(number, "tree is deeper than any real tree");
    }
    match read_node(pool, number)? {
        Node::Leaf { mut entries, next } => {
            let Ok(i) = entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) else {
                return Ok(None);
            };
            let (_, old) = entries.remove(i);
            Ok(Some((old, Node::Leaf { entries, next })))
        }
        Node::Internal { first, mut cells } => {
            let i = cells.partition_point(|(cell, _)| cell.as_slice() <= key);
            let child = if i == 0 { first } else { cells[i - 1].1 };
            let Some((old, node)) = delete_below(pool, child, key, depth + 1)? else {
                return Ok(None);
            };
            if underfull(&node) {
                rebalance(pool, first, &mut cells, i, node)?;
            } else if let Some(cell) = store(pool, child, node)? {
                // A longer separator from below can overflow the child.
                cells.insert(i, cell);
            }
            Ok(Some((old, Node::Internal { first, cells })))
        }
    }
}

type InsertResult = Result<(Option<Vec<u8>>, Option<(Vec<u8>, u64)>), BTreeError>;

/// Insert below `number` and return the old value plus any split for the
/// caller to add to its own node.
fn insert_below(
    pool: &mut impl Pages,
    number: u64,
    key: &[u8],
    value: &[u8],
    depth: usize,
) -> InsertResult {
    if depth > MAX_DEPTH {
        return corrupt(number, "tree is deeper than any real tree");
    }
    match read_node(pool, number)? {
        Node::Leaf { mut entries, next } => {
            let old = match entries.binary_search_by(|(k, _)| k.as_slice().cmp(key)) {
                Ok(i) => Some(std::mem::replace(&mut entries[i].1, value.to_vec())),
                Err(i) => {
                    entries.insert(i, (key.to_vec(), value.to_vec()));
                    None
                }
            };
            let split = store(pool, number, Node::Leaf { entries, next })?;
            Ok((old, split))
        }
        Node::Internal { first, mut cells } => {
            let i = cells.partition_point(|(cell, _)| cell.as_slice() <= key);
            let child = if i == 0 { first } else { cells[i - 1].1 };
            let (old, split) = insert_below(pool, child, key, value, depth + 1)?;
            let Some(new_cell) = split else {
                return Ok((old, None));
            };
            cells.insert(i, new_cell);
            Ok((old, store(pool, number, Node::Internal { first, cells })?))
        }
    }
}

fn after_start(key: &[u8], start: Bound<&[u8]>) -> bool {
    match start {
        Bound::Included(s) => key >= s,
        Bound::Excluded(s) => key > s,
        Bound::Unbounded => true,
    }
}

fn before_end(key: &[u8], end: Bound<&[u8]>) -> bool {
    match end {
        Bound::Included(e) => key <= e,
        Bound::Excluded(e) => key < e,
        Bound::Unbounded => true,
    }
}

/// Page counts and height reported by [`BTree::check`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TreeShape {
    /// Levels from the root to the leaves; a tree that is one leaf has 1.
    pub height: usize,
    pub internal_pages: usize,
    pub leaf_pages: usize,
    pub entries: usize,
}

/// A handle to one B-tree, named by its root page.
///
/// The handle holds no pages itself. Every call reads and writes through the
/// page source it is given, so the same source can hold many trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BTree {
    root: u64,
}

impl BTree {
    /// Append an empty leaf as the root of a new tree.
    pub fn create(pool: &mut impl Pages) -> Result<BTree, BTreeError> {
        let empty = Node::Leaf {
            entries: Vec::new(),
            next: NO_PAGE,
        };
        let root = pool.append_page(&empty.encode())?;
        Ok(BTree { root })
    }

    /// Open the tree whose root is page `root`, checking that the page is a
    /// B-tree node.
    pub fn open(pool: &mut impl ReadPages, root: u64) -> Result<BTree, BTreeError> {
        read_node(pool, root)?;
        Ok(BTree { root })
    }

    /// The root page number, which stays the same for the life of the tree.
    pub fn root(&self) -> u64 {
        self.root
    }

    /// Find the value stored for `key`.
    pub fn get(
        &self,
        pool: &mut impl ReadPages,
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        let mut number = self.root;
        for _ in 0..MAX_DEPTH {
            match read_node(pool, number)? {
                Node::Internal { first, cells } => number = child_for(first, &cells, key),
                Node::Leaf { mut entries, .. } => {
                    return Ok(entries
                        .binary_search_by(|(k, _)| k.as_slice().cmp(key))
                        .ok()
                        .map(|i| std::mem::take(&mut entries[i].1)));
                }
            }
        }
        corrupt(number, "tree is deeper than any real tree")
    }

    /// Insert `key` with `value`, returning the value it replaced.
    ///
    /// Full nodes split on the way back up. When the root splits, its
    /// contents move to a new page and the root becomes an internal node over
    /// the two halves, so the root page number does not change.
    pub fn insert(
        &self,
        pool: &mut impl Pages,
        key: &[u8],
        value: &[u8],
    ) -> Result<Option<Vec<u8>>, BTreeError> {
        if key.len() > MAX_KEY_LEN {
            return Err(BTreeError::KeyTooLarge(key.len()));
        }
        if key.len() + value.len() > MAX_ENTRY_LEN {
            return Err(BTreeError::EntryTooLarge(key.len() + value.len()));
        }
        let (old, split) = insert_below(pool, self.root, key, value, 0)?;
        if let Some(cell) = split {
            grow_root(pool, self.root, cell)?;
        }
        Ok(old)
    }

    /// Delete `key`, returning the value it had, or `None` without writing
    /// anything when the key is not in the tree.
    ///
    /// Nodes left less than half full merge with or borrow from a sibling on
    /// the way back up. When the root is an internal node left with one
    /// child, that child's contents move into the root page and the child
    /// page is freed, so the tree gets shorter and the root page number does
    /// not change.
    pub fn delete(&self, pool: &mut impl Pages, key: &[u8]) -> Result<Option<Vec<u8>>, BTreeError> {
        if key.len() > MAX_KEY_LEN {
            return Ok(None);
        }
        let Some((old, root)) = delete_below(pool, self.root, key, 0)? else {
            return Ok(None);
        };
        match root {
            Node::Internal { first, cells } if cells.is_empty() => {
                let child = *pool.read_page(first)?;
                *pool.edit_page(self.root)? = child;
                free_page(pool, first)?;
            }
            root => {
                if let Some(cell) = store(pool, self.root, root)? {
                    grow_root(pool, self.root, cell)?;
                }
            }
        }
        Ok(Some(old))
    }

    /// Entries with keys between `start` and `end`, in key order.
    ///
    /// The walk goes down to the leaf that holds `start` and then follows leaf
    /// links to the right until a key passes `end`.
    pub fn range(
        &self,
        pool: &mut impl ReadPages,
        start: Bound<&[u8]>,
        end: Bound<&[u8]>,
    ) -> Result<Vec<Entry>, BTreeError> {
        let mut number = self.root;
        let mut depth = 0;
        let (mut entries, mut next) = loop {
            match read_node(pool, number)? {
                Node::Leaf { entries, next } => break (entries, next),
                Node::Internal { first, cells } => {
                    number = match start {
                        Bound::Included(key) | Bound::Excluded(key) => {
                            child_for(first, &cells, key)
                        }
                        Bound::Unbounded => first,
                    };
                }
            }
            depth += 1;
            if depth > MAX_DEPTH {
                return corrupt(number, "tree is deeper than any real tree");
            }
        };
        let mut found = Vec::new();
        let mut leaves = 1;
        loop {
            for (key, value) in entries {
                if !after_start(&key, start) {
                    continue;
                }
                if !before_end(&key, end) {
                    return Ok(found);
                }
                found.push((key, value));
            }
            if next == NO_PAGE {
                return Ok(found);
            }
            leaves += 1;
            if leaves > pool.page_count() {
                return corrupt(next, "leaf links loop");
            }
            (entries, next) = match read_node(pool, next)? {
                Node::Leaf { entries, next } => (entries, next),
                Node::Internal { .. } => return corrupt(next, "leaf links to an internal node"),
            };
        }
    }

    /// Every entry in key order.
    pub fn entries(&self, pool: &mut impl ReadPages) -> Result<Vec<Entry>, BTreeError> {
        self.range(pool, Bound::Unbounded, Bound::Unbounded)
    }

    /// Walk the whole tree and check its invariants: keys sorted and inside
    /// the range their parent gives them, every leaf at the same depth, no
    /// empty leaf below the root, no page reached twice, and the leaf links
    /// visiting every leaf from left to right.
    pub fn check(&self, pool: &mut impl ReadPages) -> Result<TreeShape, BTreeError> {
        let mut walk = Walk::default();
        walk.visit(pool, self.root, None, None, 1)?;
        for pair in walk.leaves.windows(2) {
            if pair[0].1 != pair[1].0 {
                return corrupt(pair[0].0, "leaf link skips the next leaf");
            }
        }
        let (last, link) = *walk.leaves.last().expect("a tree has a leaf");
        if link != NO_PAGE {
            return corrupt(last, "last leaf links to another page");
        }
        walk.shape.height = walk.leaf_depth.expect("a tree has a leaf");
        Ok(walk.shape)
    }
}

#[derive(Default)]
struct Walk {
    shape: TreeShape,
    /// Each leaf in key order, with its link.
    leaves: Vec<(u64, u64)>,
    seen: HashSet<u64>,
    leaf_depth: Option<usize>,
}

impl Walk {
    fn visit(
        &mut self,
        pool: &mut impl ReadPages,
        number: u64,
        low: Option<&[u8]>,
        high: Option<&[u8]>,
        depth: usize,
    ) -> Result<(), BTreeError> {
        if depth > MAX_DEPTH || !self.seen.insert(number) {
            return corrupt(number, "page is reached twice");
        }
        let inside =
            |key: &[u8]| low.is_none_or(|low| key >= low) && high.is_none_or(|high| key < high);
        match read_node(pool, number)? {
            Node::Leaf { entries, next } => {
                if entries.is_empty() && depth > 1 {
                    return corrupt(number, "leaf below the root is empty");
                }
                if !entries.iter().all(|(key, _)| inside(key)) {
                    return corrupt(number, "key is outside its parent's range");
                }
                if *self.leaf_depth.get_or_insert(depth) != depth {
                    return corrupt(number, "leaves are at different depths");
                }
                self.shape.leaf_pages += 1;
                self.shape.entries += entries.len();
                self.leaves.push((number, next));
            }
            Node::Internal { first, cells } => {
                if !cells.iter().all(|(key, _)| inside(key)) {
                    return corrupt(number, "key is outside its parent's range");
                }
                self.shape.internal_pages += 1;
                let mut child = first;
                let mut child_low = low;
                for (key, next_child) in &cells {
                    self.visit(pool, child, child_low, Some(key), depth + 1)?;
                    child = *next_child;
                    child_low = Some(key);
                }
                self.visit(pool, child, child_low, high, depth + 1)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        buffer_pool::{BufferPool, PagerReader, PagerWriter},
        pager::Pager,
    };
    use std::{
        fs,
        num::NonZeroUsize,
        path::PathBuf,
        sync::atomic::{AtomicUsize, Ordering},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("bedrock-btree-{}-{id}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        /// A pool over a new file with page 0 taken, the way the catalog
        /// takes it.
        fn pool(&self) -> BufferPool {
            let mut pager = Pager::create(self.0.join("test.db")).unwrap();
            pager.append_page(&[0; PAGE_SIZE]).unwrap();
            BufferPool::new(pager, NonZeroUsize::new(16).unwrap())
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn leaf(keys: &[&[u8]]) -> Node {
        Node::Leaf {
            entries: keys.iter().map(|k| (k.to_vec(), k.repeat(2))).collect(),
            next: 7,
        }
    }

    /// Recompute the checksum after a test edits a page.
    fn reseal(page: &mut Page) {
        let end = HEADER_LEN + usize::from(u16::from_le_bytes([page[12], page[13]]));
        let crc = crc32(&page[4..end]);
        page[..4].copy_from_slice(&crc.to_le_bytes());
    }

    fn reason(result: Result<Node, BTreeError>) -> String {
        match result {
            Err(BTreeError::Corrupt(reason)) => reason,
            other => panic!("expected a damaged page, got {other:?}"),
        }
    }

    #[test]
    fn leaf_and_internal_nodes_round_trip() {
        let internal = Node::Internal {
            first: 3,
            cells: vec![(b"m".to_vec(), 9), (b"t".to_vec(), 4)],
        };
        for node in [leaf(&[]), leaf(&[b"", b"a", b"abc", b"b"]), internal] {
            let page = node.encode();
            assert_eq!(Node::decode(5, &page).unwrap(), node);
            assert_eq!(
                usize::from(u16::from_le_bytes([page[12], page[13]])),
                node.body_len()
            );
        }
    }

    #[test]
    fn decode_rejects_damaged_pages() {
        let good = leaf(&[b"a", b"b"]).encode();

        let mut page = good;
        page[4] = b'X';
        assert!(reason(Node::decode(1, &page)).contains("not a B-tree page"));

        let mut page = good;
        page[HEADER_LEN + 4] ^= 1;
        assert_eq!(
            reason(Node::decode(1, &page)),
            "page 1: checksum does not match"
        );

        let mut page = good;
        page[8] = 9;
        reseal(&mut page);
        assert!(reason(Node::decode(1, &page)).contains("unknown node kind"));

        let mut page = good;
        page[10] = 3;
        reseal(&mut page);
        assert!(reason(Node::decode(1, &page)).contains("past the body end"));

        let mut page = good;
        page[10] = 1;
        reseal(&mut page);
        assert!(reason(Node::decode(1, &page)).contains("bytes left"));

        let mut page = good;
        page[12..14].copy_from_slice(&(BODY_MAX as u16 + 1).to_le_bytes());
        assert!(reason(Node::decode(1, &page)).contains("past the page end"));

        let swapped = Node::Leaf {
            entries: vec![(b"b".to_vec(), vec![]), (b"a".to_vec(), vec![])],
            next: NO_PAGE,
        };
        assert!(reason(Node::decode(1, &swapped.encode())).contains("out of order"));

        let childless = Node::Internal {
            first: 2,
            cells: vec![],
        };
        assert!(reason(Node::decode(1, &childless.encode())).contains("no children"));
    }

    #[test]
    fn a_tree_works_over_a_borrowed_pager() {
        let temp = TempDir::new();
        let path = temp.0.join("borrowed.db");
        let mut pager = Pager::create(&path).unwrap();
        pager.append_page(&[0; PAGE_SIZE]).unwrap();
        let keys: Vec<Vec<u8>> = (0..2000u32).map(|n| n.to_be_bytes().to_vec()).collect();
        let mut writer = PagerWriter::new(&mut pager);
        let tree = BTree::create(&mut writer).unwrap();
        for key in &keys {
            tree.insert(&mut writer, key, b"v").unwrap();
        }
        tree.delete(&mut writer, &keys[7]).unwrap();
        writer.flush().unwrap();
        drop(pager);

        let pager = Pager::open(&path).unwrap();
        let mut reader = PagerReader::new(&pager);
        let tree = BTree::open(&mut reader, tree.root()).unwrap();
        assert!(tree.check(&mut reader).unwrap().height > 1);
        let found = tree.entries(&mut reader).unwrap();
        assert_eq!(found.len(), keys.len() - 1);
        assert_eq!(tree.get(&mut reader, &keys[7]).unwrap(), None);
        assert_eq!(
            tree.get(&mut reader, &keys[8]).unwrap(),
            Some(b"v".to_vec())
        );
    }

    #[test]
    fn empty_tree_finds_nothing_and_reopens() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        assert_eq!(tree.root(), 1);
        assert_eq!(tree.get(&mut pool, b"").unwrap(), None);
        assert_eq!(tree.get(&mut pool, b"missing").unwrap(), None);
        assert_eq!(BTree::open(&mut pool, 1).unwrap(), tree);
        assert!(matches!(
            BTree::open(&mut pool, 0),
            Err(BTreeError::Corrupt(_))
        ));
        assert!(matches!(BTree::open(&mut pool, 2), Err(BTreeError::Io(_))));
    }

    /// Levels from the root down the leftmost path.
    fn height(pool: &mut BufferPool, tree: BTree) -> usize {
        let mut number = tree.root();
        let mut levels = 1;
        while let Node::Internal { first, .. } = read_node(pool, number).unwrap() {
            number = first;
            levels += 1;
        }
        levels
    }

    #[test]
    fn insert_returns_the_value_it_replaced() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        assert_eq!(tree.insert(&mut pool, b"k", b"one").unwrap(), None);
        assert_eq!(tree.insert(&mut pool, b"j", b"other").unwrap(), None);
        assert_eq!(
            tree.insert(&mut pool, b"k", b"two").unwrap(),
            Some(b"one".to_vec())
        );
        assert_eq!(tree.get(&mut pool, b"k").unwrap(), Some(b"two".to_vec()));
        assert_eq!(tree.get(&mut pool, b"j").unwrap(), Some(b"other".to_vec()));
    }

    #[test]
    fn rejects_oversized_keys_and_entries_without_writing() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        let pages = pool.page_count();
        let long_key = vec![1; MAX_KEY_LEN + 1];
        assert!(matches!(
            tree.insert(&mut pool, &long_key, b""),
            Err(BTreeError::KeyTooLarge(len)) if len == MAX_KEY_LEN + 1
        ));
        assert!(matches!(
            tree.insert(&mut pool, b"k", &[0; MAX_ENTRY_LEN]),
            Err(BTreeError::EntryTooLarge(len)) if len == MAX_ENTRY_LEN + 1
        ));
        assert_eq!(pool.page_count(), pages);
        assert_eq!(
            read_node(&mut pool, tree.root()).unwrap(),
            Node::Leaf {
                entries: vec![],
                next: NO_PAGE
            }
        );
    }

    #[test]
    fn a_full_root_leaf_splits_but_keeps_its_page_number() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        let value = |n: u8| vec![n; MAX_ENTRY_LEN - 1];
        for n in 0..4 {
            tree.insert(&mut pool, &[n], &value(n)).unwrap();
        }
        assert_eq!(height(&mut pool, tree), 1);
        tree.insert(&mut pool, &[4], &value(4)).unwrap();
        assert_eq!(height(&mut pool, tree), 2);
        let Node::Internal { first, cells } = read_node(&mut pool, tree.root()).unwrap() else {
            panic!("root should be internal");
        };
        assert_eq!(cells.len(), 1);
        let Node::Leaf { next, .. } = read_node(&mut pool, first).unwrap() else {
            panic!("child should be a leaf");
        };
        assert_eq!(next, cells[0].1);
        for n in 0..5 {
            assert_eq!(tree.get(&mut pool, &[n]).unwrap(), Some(value(n)));
        }
    }

    #[test]
    fn split_point_keeps_both_halves_within_a_page() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..2000 {
            let mut lens = Vec::new();
            let mut total = 0;
            // A node that fit, plus the one cell that overflowed it.
            while total <= BODY_MAX {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                let len = 4 + (seed % (MAX_CELL_LEN as u64 - 3)) as usize;
                if total + len > BODY_MAX + MAX_CELL_LEN {
                    continue;
                }
                lens.push(len);
                total += len;
            }
            let at = split_point(&lens);
            let left: usize = lens[..at].iter().sum();
            assert!(at >= 1 && lens.len() - at >= 2, "{lens:?}");
            assert!(left <= BODY_MAX && total - left <= BODY_MAX, "{lens:?}");
        }
    }

    #[test]
    fn internal_nodes_split_as_the_tree_grows_past_two_levels() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        // Keys this long fit four to a leaf and four to an internal node, so
        // a few dozen inserts need internal splits.
        let key = |n: u16| {
            let mut key = vec![0; MAX_KEY_LEN];
            key[..2].copy_from_slice(&n.to_be_bytes());
            key
        };
        for n in (0..120).rev() {
            tree.insert(&mut pool, &key(n), &n.to_le_bytes()).unwrap();
        }
        assert!(height(&mut pool, tree) >= 4);
        for n in 0..120 {
            assert_eq!(
                tree.get(&mut pool, &key(n)).unwrap(),
                Some(n.to_le_bytes().to_vec())
            );
        }
        assert_eq!(tree.get(&mut pool, &key(120)).unwrap(), None);
    }

    #[test]
    fn range_honors_each_kind_of_bound() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        assert!(tree.entries(&mut pool).unwrap().is_empty());
        for n in (0..300u16).rev() {
            tree.insert(&mut pool, &n.to_be_bytes(), &[0; 40]).unwrap();
        }
        let keys = |start: Bound<u16>, end: Bound<u16>, pool: &mut BufferPool| {
            let start = start.map(u16::to_be_bytes);
            let end = end.map(u16::to_be_bytes);
            tree.range(
                pool,
                start.as_ref().map(|k| k.as_slice()),
                end.as_ref().map(|k| k.as_slice()),
            )
            .unwrap()
            .into_iter()
            .map(|(k, _)| u16::from_be_bytes([k[0], k[1]]))
            .collect::<Vec<_>>()
        };
        use Bound::{Excluded, Included, Unbounded};
        assert_eq!(keys(Included(10), Excluded(13), &mut pool), [10, 11, 12]);
        assert_eq!(keys(Excluded(10), Included(13), &mut pool), [11, 12, 13]);
        assert_eq!(keys(Included(298), Unbounded, &mut pool), [298, 299]);
        assert_eq!(keys(Unbounded, Excluded(2), &mut pool), [0, 1]);
        assert!(keys(Included(400), Unbounded, &mut pool).is_empty());
        assert!(keys(Excluded(5), Excluded(6), &mut pool).is_empty());
        assert_eq!(keys(Unbounded, Unbounded, &mut pool).len(), 300);
        assert_eq!(
            keys(Included(0), Included(299), &mut pool),
            (0..300).collect::<Vec<_>>()
        );
    }

    #[test]
    fn check_reports_the_shape() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        assert_eq!(
            tree.check(&mut pool).unwrap(),
            TreeShape {
                height: 1,
                internal_pages: 0,
                leaf_pages: 1,
                entries: 0
            }
        );
        for n in 0..5u8 {
            tree.insert(&mut pool, &[n], &[n; MAX_ENTRY_LEN - 1])
                .unwrap();
        }
        assert_eq!(
            tree.check(&mut pool).unwrap(),
            TreeShape {
                height: 2,
                internal_pages: 1,
                leaf_pages: 2,
                entries: 5
            }
        );
    }

    #[test]
    fn check_catches_broken_links_and_misplaced_keys() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        for n in 0..200u16 {
            tree.insert(&mut pool, &n.to_be_bytes(), &[0; 60]).unwrap();
        }
        let Node::Internal { first, cells } = read_node(&mut pool, tree.root()).unwrap() else {
            panic!("root should be internal");
        };

        let Node::Leaf { entries, .. } = read_node(&mut pool, first).unwrap() else {
            panic!("child should be a leaf");
        };
        let saved = *pool.read_page(first).unwrap();
        write_node(
            &mut pool,
            first,
            &Node::Leaf {
                entries: entries.clone(),
                next: NO_PAGE,
            },
        )
        .unwrap();
        let error = tree.check(&mut pool).unwrap_err().to_string();
        assert!(error.contains("leaf link"), "{error}");
        *pool.edit_page(first).unwrap() = saved;
        tree.check(&mut pool).unwrap();

        let mut moved = entries;
        moved.push((cells[0].0.clone(), vec![]));
        moved.sort();
        moved.dedup_by(|a, b| a.0 == b.0);
        write_node(
            &mut pool,
            first,
            &Node::Leaf {
                entries: moved,
                next: cells[0].1,
            },
        )
        .unwrap();
        let error = tree.check(&mut pool).unwrap_err().to_string();
        assert!(error.contains("outside its parent's range"), "{error}");
    }

    /// Every page's bytes, to show that a call wrote nothing.
    fn snapshot(pool: &mut BufferPool) -> Vec<Page> {
        (0..pool.page_count())
            .map(|n| *pool.read_page(n).unwrap())
            .collect()
    }

    #[test]
    fn deleting_a_missing_key_writes_nothing() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        assert_eq!(tree.delete(&mut pool, b"").unwrap(), None);
        assert_eq!(tree.delete(&mut pool, b"missing").unwrap(), None);
        for n in (0..400u16).step_by(2) {
            tree.insert(&mut pool, &n.to_be_bytes(), &[1; 30]).unwrap();
        }
        let before = snapshot(&mut pool);
        for n in (1..401u16).step_by(2) {
            assert_eq!(tree.delete(&mut pool, &n.to_be_bytes()).unwrap(), None);
        }
        assert_eq!(
            tree.delete(&mut pool, &vec![0; MAX_KEY_LEN + 1]).unwrap(),
            None
        );
        assert_eq!(snapshot(&mut pool), before);
        assert_eq!(tree.check(&mut pool).unwrap().entries, 200);
    }

    #[test]
    fn deleting_the_only_key_leaves_an_empty_root_leaf() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        tree.insert(&mut pool, b"k", b"v").unwrap();
        assert_eq!(tree.delete(&mut pool, b"k").unwrap(), Some(b"v".to_vec()));
        assert_eq!(tree.delete(&mut pool, b"k").unwrap(), None);
        assert_eq!(tree.get(&mut pool, b"k").unwrap(), None);
        assert_eq!(
            read_node(&mut pool, tree.root()).unwrap(),
            Node::Leaf {
                entries: vec![],
                next: NO_PAGE
            }
        );
        assert_eq!(tree.check(&mut pool).unwrap().entries, 0);
        tree.insert(&mut pool, b"k", b"again").unwrap();
        assert_eq!(tree.get(&mut pool, b"k").unwrap(), Some(b"again".to_vec()));
    }

    #[test]
    fn deleting_every_key_empties_the_tree_and_it_fills_again() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        for round in 0..2u8 {
            for n in 0..600u16 {
                tree.insert(&mut pool, &n.to_be_bytes(), &[round; 50])
                    .unwrap();
            }
            assert!(tree.check(&mut pool).unwrap().height >= 2);
            for n in 0..600u16 {
                assert_eq!(
                    tree.delete(&mut pool, &n.to_be_bytes()).unwrap(),
                    Some(vec![round; 50])
                );
                assert_eq!(tree.check(&mut pool).unwrap().entries, 599 - usize::from(n));
            }
            assert_eq!(
                tree.check(&mut pool).unwrap(),
                TreeShape {
                    height: 1,
                    internal_pages: 0,
                    leaf_pages: 1,
                    entries: 0
                }
            );
        }
    }

    #[test]
    fn freed_pages_read_as_damaged() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        let other = BTree::create(&mut pool).unwrap();
        free_page(&mut pool, other.root()).unwrap();
        assert!(reason(read_node(&mut pool, other.root())).contains("page was freed"));
        assert!(matches!(
            BTree::open(&mut pool, other.root()),
            Err(BTreeError::Corrupt(_))
        ));
        BTree::open(&mut pool, tree.root()).unwrap();
    }

    /// A key that sorts by `n` and, with [`small_value`], makes every leaf
    /// and internal cell a quarter of a node. A node then holds four cells
    /// and is under half full with one.
    fn long_key(n: u16) -> Vec<u8> {
        let mut key = vec![0; MAX_KEY_LEN];
        key[..2].copy_from_slice(&n.to_be_bytes());
        key
    }

    fn small_value(n: u16) -> Vec<u8> {
        vec![n as u8; MAX_ENTRY_LEN - MAX_KEY_LEN]
    }

    fn number(key: &[u8]) -> u16 {
        u16::from_be_bytes([key[0], key[1]])
    }

    /// The shape of a node for [`build`]: a leaf of long keys, or an internal
    /// node over children.
    enum Spec {
        Leaf(Vec<u16>),
        Inner(Vec<Spec>),
    }

    /// Write a tree of an exact shape straight to pages. The root is an
    /// internal node over `children`.
    fn build(pool: &mut BufferPool, children: Vec<Spec>) -> BTree {
        let tree = BTree::create(pool).unwrap();
        let mut leaves = Vec::new();
        let (_, root) = build_inner(pool, children, &mut leaves);
        write_node(pool, tree.root(), &root).unwrap();
        for i in 0..leaves.len() {
            let next = leaves.get(i + 1).map_or(NO_PAGE, |(page, _)| *page);
            let (page, entries) = leaves[i].clone();
            write_node(pool, page, &Node::Leaf { entries, next }).unwrap();
        }
        tree.check(pool).unwrap();
        tree
    }

    fn build_inner(
        pool: &mut BufferPool,
        children: Vec<Spec>,
        leaves: &mut Vec<(u64, Vec<Entry>)>,
    ) -> (Vec<u8>, Node) {
        let mut built: Vec<(Vec<u8>, u64)> = Vec::new();
        for child in children {
            let (low, node) = match child {
                Spec::Leaf(keys) => {
                    let entries: Vec<Entry> = keys
                        .iter()
                        .map(|&n| (long_key(n), small_value(n)))
                        .collect();
                    (
                        entries[0].0.clone(),
                        Node::Leaf {
                            entries,
                            next: NO_PAGE,
                        },
                    )
                }
                Spec::Inner(children) => build_inner(pool, children, leaves),
            };
            let page = pool.append_page(&node.encode()).unwrap();
            if let Node::Leaf { entries, .. } = node {
                leaves.push((page, entries));
            }
            built.push((low, page));
        }
        let (low, first) = built.remove(0);
        (
            low,
            Node::Internal {
                first,
                cells: built,
            },
        )
    }

    /// The child pages of an internal node and the numbers of its keys.
    fn inner(pool: &mut BufferPool, page: u64) -> (Vec<u64>, Vec<u16>) {
        let Node::Internal { first, cells } = read_node(pool, page).unwrap() else {
            panic!("page {page} should be internal");
        };
        let mut children = vec![first];
        children.extend(cells.iter().map(|(_, child)| *child));
        (children, cells.iter().map(|(key, _)| number(key)).collect())
    }

    /// The key numbers in a leaf and its link.
    fn leaf_keys(pool: &mut BufferPool, page: u64) -> (Vec<u16>, u64) {
        let Node::Leaf { entries, next } = read_node(pool, page).unwrap() else {
            panic!("page {page} should be a leaf");
        };
        (entries.iter().map(|(key, _)| number(key)).collect(), next)
    }

    fn delete_long(pool: &mut BufferPool, tree: BTree, n: u16) {
        assert_eq!(
            tree.delete(pool, &long_key(n)).unwrap(),
            Some(small_value(n))
        );
        tree.check(pool).unwrap();
        assert_eq!(tree.get(pool, &long_key(n)).unwrap(), None);
    }

    #[test]
    fn an_underfull_leaf_borrows_from_its_left_sibling() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![Spec::Leaf(vec![0, 1, 2, 3]), Spec::Leaf(vec![10, 11])],
        );
        let (pages, _) = inner(&mut pool, tree.root());
        delete_long(&mut pool, tree, 11);
        assert_eq!(inner(&mut pool, tree.root()), (pages.clone(), vec![2]));
        assert_eq!(leaf_keys(&mut pool, pages[0]), (vec![0, 1], pages[1]));
        assert_eq!(leaf_keys(&mut pool, pages[1]), (vec![2, 3, 10], NO_PAGE));
    }

    #[test]
    fn an_underfull_first_leaf_borrows_from_its_right_sibling() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![Spec::Leaf(vec![0, 1]), Spec::Leaf(vec![10, 11, 12, 13])],
        );
        let (pages, _) = inner(&mut pool, tree.root());
        delete_long(&mut pool, tree, 0);
        assert_eq!(inner(&mut pool, tree.root()), (pages.clone(), vec![11]));
        assert_eq!(leaf_keys(&mut pool, pages[0]), (vec![1, 10], pages[1]));
        assert_eq!(leaf_keys(&mut pool, pages[1]), (vec![11, 12, 13], NO_PAGE));
    }

    #[test]
    fn an_underfull_internal_node_borrows_through_the_root() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![
                Spec::Inner(
                    [0, 10, 20, 30, 40]
                        .map(|n| Spec::Leaf(vec![n, n + 1]))
                        .into(),
                ),
                Spec::Inner([100, 110].map(|n| Spec::Leaf(vec![n, n + 1])).into()),
            ],
        );
        let (halves, _) = inner(&mut pool, tree.root());
        let (left_leaves, _) = inner(&mut pool, halves[0]);
        // The leaf merge empties the right node, which then takes two
        // children from the left one; 30 moves up to the root.
        delete_long(&mut pool, tree, 111);
        assert_eq!(inner(&mut pool, tree.root()), (halves.clone(), vec![30]));
        assert_eq!(inner(&mut pool, halves[0]).1, [10, 20]);
        let (right_leaves, right_keys) = inner(&mut pool, halves[1]);
        assert_eq!(right_keys, [40, 100]);
        assert_eq!(right_leaves[..2], left_leaves[3..]);
        assert_eq!(tree.check(&mut pool).unwrap().height, 3);
    }

    fn is_freed(pool: &mut BufferPool, page: u64) -> bool {
        matches!(read_node(pool, page), Err(BTreeError::Corrupt(reason)) if reason.contains("freed"))
    }

    #[test]
    fn an_underfull_leaf_merges_into_its_left_sibling() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![
                Spec::Leaf(vec![0, 1]),
                Spec::Leaf(vec![10, 11]),
                Spec::Leaf(vec![20, 21]),
            ],
        );
        let (pages, _) = inner(&mut pool, tree.root());
        delete_long(&mut pool, tree, 11);
        assert_eq!(
            inner(&mut pool, tree.root()),
            (vec![pages[0], pages[2]], vec![20])
        );
        assert_eq!(leaf_keys(&mut pool, pages[0]), (vec![0, 1, 10], pages[2]));
        assert!(is_freed(&mut pool, pages[1]));
    }

    #[test]
    fn an_underfull_first_leaf_merges_with_its_right_sibling() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![
                Spec::Leaf(vec![0, 1]),
                Spec::Leaf(vec![10, 11]),
                Spec::Leaf(vec![20, 21]),
            ],
        );
        let (pages, _) = inner(&mut pool, tree.root());
        delete_long(&mut pool, tree, 0);
        assert_eq!(
            inner(&mut pool, tree.root()),
            (vec![pages[0], pages[2]], vec![20])
        );
        assert_eq!(leaf_keys(&mut pool, pages[0]), (vec![1, 10, 11], pages[2]));
        assert!(is_freed(&mut pool, pages[1]));
    }

    #[test]
    fn a_leaf_that_stays_half_full_is_left_alone() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![Spec::Leaf(vec![0, 1, 2]), Spec::Leaf(vec![10, 11])],
        );
        let (pages, _) = inner(&mut pool, tree.root());
        delete_long(&mut pool, tree, 2);
        assert_eq!(inner(&mut pool, tree.root()), (pages.clone(), vec![10]));
        assert_eq!(leaf_keys(&mut pool, pages[0]), (vec![0, 1], pages[1]));
        assert_eq!(leaf_keys(&mut pool, pages[1]), (vec![10, 11], NO_PAGE));
    }

    #[test]
    fn internal_merges_cascade_and_the_root_collapses_in_place() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = build(
            &mut pool,
            vec![
                Spec::Inner(vec![Spec::Leaf(vec![0, 1]), Spec::Leaf(vec![10, 11])]),
                Spec::Inner(vec![Spec::Leaf(vec![20, 21]), Spec::Leaf(vec![30, 31])]),
            ],
        );
        let (halves, _) = inner(&mut pool, tree.root());
        let (left_leaves, _) = inner(&mut pool, halves[0]);
        let (right_leaves, _) = inner(&mut pool, halves[1]);
        delete_long(&mut pool, tree, 31);
        // Leaves 20 and 30 merged, the two internal nodes merged, and the
        // root took the merged node's contents.
        assert_eq!(tree.check(&mut pool).unwrap().height, 2);
        assert_eq!(
            inner(&mut pool, tree.root()),
            (
                vec![left_leaves[0], left_leaves[1], right_leaves[0]],
                vec![10, 20]
            )
        );
        for page in [halves[0], halves[1], right_leaves[1]] {
            assert!(is_freed(&mut pool, page), "page {page}");
        }
        for n in [0, 1, 10, 11, 20] {
            delete_long(&mut pool, tree, n);
        }
        assert_eq!(
            tree.check(&mut pool).unwrap(),
            TreeShape {
                height: 1,
                internal_pages: 0,
                leaf_pages: 1,
                entries: 2
            }
        );
        assert_eq!(leaf_keys(&mut pool, tree.root()), (vec![21, 30], NO_PAGE));
    }

    #[test]
    fn deleting_shrinks_a_four_level_tree_to_one_leaf() {
        let temp = TempDir::new();
        let mut pool = temp.pool();
        let tree = BTree::create(&mut pool).unwrap();
        for n in 0..150 {
            tree.insert(&mut pool, &long_key(n), &small_value(n))
                .unwrap();
        }
        let mut height = tree.check(&mut pool).unwrap().height;
        assert!(height >= 4, "height {height}");
        let mut seen = vec![height];
        // Delete from the middle outward so both sides shrink.
        let mut order: Vec<u16> = (0..150).collect();
        order.sort_by_key(|&n| (n as i32 - 75).abs());
        for (done, &n) in order.iter().enumerate() {
            delete_long(&mut pool, tree, n);
            let shape = tree.check(&mut pool).unwrap();
            assert!(shape.height <= height, "the tree grew while deleting");
            assert_eq!(shape.entries, 149 - done);
            if shape.height < height {
                height = shape.height;
                seen.push(height);
            }
        }
        assert_eq!(seen.last(), Some(&1));
        assert!(seen.len() >= 4, "{seen:?}");
        for n in 0..150 {
            assert_eq!(tree.get(&mut pool, &long_key(n)).unwrap(), None);
        }
    }

    #[test]
    fn even_cut_keeps_both_halves_within_a_page() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = |below: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % below as u64) as usize
        };
        for case in 0..4000 {
            let internal = case % 2 == 1;
            // An underfull node, a sibling that fit, and for internal nodes
            // the separator that comes down between them.
            let fill = |limit: usize, next: &mut dyn FnMut(usize) -> usize| {
                let mut lens = Vec::new();
                let mut total = 0;
                loop {
                    let len = 4 + next(MAX_CELL_LEN - 3);
                    if total + len > limit {
                        return lens;
                    }
                    lens.push(len);
                    total += len;
                }
            };
            let mut lens = fill(BODY_MAX / 2 - 1, &mut next);
            if internal {
                lens.push(10 + next(MAX_KEY_LEN + 1));
            }
            lens.extend(fill(BODY_MAX, &mut next));
            let total: usize = lens.iter().sum();
            if total <= BODY_MAX {
                continue;
            }
            let at = even_cut(&lens, internal);
            let left: usize = lens[..at].iter().sum();
            let right: usize = lens[at + usize::from(internal)..].iter().sum();
            assert!(
                at >= 1 && at + usize::from(internal) < lens.len(),
                "{lens:?}"
            );
            assert!(left <= BODY_MAX && right <= BODY_MAX, "{lens:?}");
        }
    }
}
