//! Page-backed B+tree that maps byte keys to byte values.
//!
//! A tree lives in pages from a [`BufferPool`]. Its root page number never
//! changes, so a caller can record it once (in the catalog, say) and reopen the
//! tree later. When the root fills up, its contents move to a new page and the
//! root becomes an internal node above that page and its new sibling.
//!
//! Every node page starts with a 24 byte header, all little-endian: a CRC-32 of
//! the rest of the header and the body, the bytes `BTRE`, a kind byte (1 for
//! a leaf, 2 for an internal node), a zero byte, a `u16` cell count, a `u16`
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
//! The tree reads and writes through the pool, so changes reach the file when
//! the pool is flushed. Writes do not go through the write-ahead log yet.

use std::{fmt, io};

use crate::{
    buffer_pool::{BufferPool, Page},
    pager::PAGE_SIZE,
    wal::crc32,
};

const MAGIC: &[u8; 4] = b"BTRE";
const HEADER_LEN: usize = 24;
const BODY_MAX: usize = PAGE_SIZE - HEADER_LEN;
const LEAF: u8 = 1;
const INTERNAL: u8 = 2;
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

fn read_node(pool: &mut BufferPool, number: u64) -> Result<Node, BTreeError> {
    Node::decode(number, pool.read_page(number)?)
}

/// The child of an internal node that holds `key`.
fn child_for(first: u64, cells: &[(Vec<u8>, u64)], key: &[u8]) -> u64 {
    match cells.partition_point(|(cell, _)| cell.as_slice() <= key) {
        0 => first,
        i => cells[i - 1].1,
    }
}

/// A handle to one B-tree, named by its root page.
///
/// The handle holds no pages itself. Every call reads and writes through the
/// buffer pool it is given, so the same pool can hold many trees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BTree {
    root: u64,
}

impl BTree {
    /// Append an empty leaf as the root of a new tree.
    pub fn create(pool: &mut BufferPool) -> Result<BTree, BTreeError> {
        let empty = Node::Leaf {
            entries: Vec::new(),
            next: NO_PAGE,
        };
        let root = pool.append_page(&empty.encode())?;
        Ok(BTree { root })
    }

    /// Open the tree whose root is page `root`, checking that the page is a
    /// B-tree node.
    pub fn open(pool: &mut BufferPool, root: u64) -> Result<BTree, BTreeError> {
        read_node(pool, root)?;
        Ok(BTree { root })
    }

    /// The root page number, which stays the same for the life of the tree.
    pub fn root(&self) -> u64 {
        self.root
    }

    /// Find the value stored for `key`.
    pub fn get(&self, pool: &mut BufferPool, key: &[u8]) -> Result<Option<Vec<u8>>, BTreeError> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pager::Pager;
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
}
