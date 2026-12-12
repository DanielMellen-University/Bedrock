//! B-tree inserts and lookups checked against a `BTreeMap`.

use std::{
    collections::BTreeMap,
    fs,
    num::NonZeroUsize,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    btree::{BTree, Entry},
    buffer_pool::BufferPool,
    pager::{PAGE_SIZE, Pager},
};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-btree-it-{}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn db(&self) -> PathBuf {
        self.0.join("test.db")
    }

    /// A pool over a new file whose page 0 is taken, as the catalog takes it.
    fn create(&self, capacity: usize) -> BufferPool {
        let mut pager = Pager::create(self.db()).unwrap();
        pager.append_page(&[0; PAGE_SIZE]).unwrap();
        BufferPool::new(pager, NonZeroUsize::new(capacity).unwrap())
    }

    fn reopen(&self, capacity: usize) -> BufferPool {
        BufferPool::new(
            Pager::open(self.db()).unwrap(),
            NonZeroUsize::new(capacity).unwrap(),
        )
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

type Oracle = BTreeMap<Vec<u8>, Vec<u8>>;

/// xorshift64, so every run inserts the same keys.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn value_for(key: &[u8]) -> Vec<u8> {
    let len = 1 + key.iter().map(|&b| usize::from(b)).sum::<usize>() % 48;
    key.iter().cycle().take(len).map(|b| b ^ 0x5a).collect()
}

/// Insert every key, then check each lookup, the full scan and the tree
/// invariants against the oracle.
fn insert_and_verify(pool: &mut BufferPool, keys: &[Vec<u8>]) -> (BTree, Oracle) {
    let tree = BTree::create(pool).unwrap();
    let mut oracle = Oracle::new();
    for key in keys {
        let value = value_for(key);
        let old = tree.insert(pool, key, &value).unwrap();
        assert_eq!(old, oracle.insert(key.clone(), value));
    }
    verify(pool, tree, &oracle);
    (tree, oracle)
}

fn verify(pool: &mut BufferPool, tree: BTree, oracle: &Oracle) {
    for (key, value) in oracle {
        assert_eq!(tree.get(pool, key).unwrap().as_ref(), Some(value));
    }
    let expected: Vec<Entry> = oracle.clone().into_iter().collect();
    assert_eq!(tree.entries(pool).unwrap(), expected);
    assert_eq!(tree.check(pool).unwrap().entries, oracle.len());
}

fn numbered(numbers: impl Iterator<Item = u64>) -> Vec<Vec<u8>> {
    numbers.map(|n| n.to_be_bytes().to_vec()).collect()
}

#[test]
fn ten_thousand_random_keys_are_all_found_in_sorted_order() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let keys = numbered((0..10_000).map(|_| rng.next()));
    let (tree, oracle) = insert_and_verify(&mut pool, &keys);
    assert_eq!(oracle.len(), 10_000);
    assert!(tree.check(&mut pool).unwrap().height >= 2);
    let mut missing = Rng(42);
    for _ in 0..1000 {
        let key = missing.next().to_be_bytes();
        assert_eq!(
            tree.get(&mut pool, &key).unwrap(),
            oracle.get(key.as_slice()).cloned()
        );
    }
}

#[test]
fn sequential_keys_fill_leaves_from_the_left() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let (tree, _) = insert_and_verify(&mut pool, &numbered(0..8000));
    let shape = tree.check(&mut pool).unwrap();
    assert!(shape.height >= 2 && shape.leaf_pages > 100, "{shape:?}");
}

#[test]
fn reverse_keys_fill_leaves_from_the_right() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let (tree, _) = insert_and_verify(&mut pool, &numbered((0..8000).rev()));
    assert!(tree.check(&mut pool).unwrap().height >= 2);
}

#[test]
fn long_keys_grow_the_tree_several_levels() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let mut rng = Rng(7);
    let keys: Vec<Vec<u8>> = (0..3000)
        .map(|_| {
            let n = rng.next();
            let mut key = n.to_be_bytes().to_vec();
            key.resize(300, (n >> 56) as u8);
            key
        })
        .collect();
    let (tree, _) = insert_and_verify(&mut pool, &keys);
    let shape = tree.check(&mut pool).unwrap();
    assert!(shape.height >= 4, "{shape:?}");
    assert!(shape.internal_pages > 1, "{shape:?}");
}

#[test]
fn a_flushed_tree_survives_reopen_through_a_small_cache() {
    let temp = TempDir::new();
    let mut rng = Rng(0x0dd_ba11);
    let keys: Vec<Vec<u8>> = (0..3000)
        .map(|_| {
            let mut key = rng.next().to_be_bytes().to_vec();
            key.resize(120, 1);
            key
        })
        .collect();
    let (root, oracle, shape) = {
        // Four frames force evictions of dirty pages during the inserts.
        let mut pool = temp.create(4);
        let (tree, oracle) = insert_and_verify(&mut pool, &keys);
        pool.flush().unwrap();
        (tree.root(), oracle, tree.check(&mut pool).unwrap())
    };
    assert!(shape.height >= 3, "{shape:?}");
    let mut pool = temp.reopen(4);
    let tree = BTree::open(&mut pool, root).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap(), shape);
    verify(&mut pool, tree, &oracle);
    assert_eq!(pool.read_page(0).unwrap(), &[0; PAGE_SIZE]);

    // Writes after the reopen land in the same tree.
    let mut oracle = oracle;
    for n in 0..500u64 {
        let key = n.to_be_bytes();
        tree.insert(&mut pool, &key, b"late").unwrap();
        oracle.insert(key.to_vec(), b"late".to_vec());
    }
    pool.flush().unwrap();
    drop(pool);
    let mut pool = temp.reopen(8);
    let tree = BTree::open(&mut pool, root).unwrap();
    verify(&mut pool, tree, &oracle);
}

#[test]
fn two_trees_share_one_file_without_touching_each_other() {
    let temp = TempDir::new();
    let mut pool = temp.create(8);
    let (evens, odds) = (
        BTree::create(&mut pool).unwrap(),
        BTree::create(&mut pool).unwrap(),
    );
    let mut even_oracle = Oracle::new();
    let mut odd_oracle = Oracle::new();
    for n in 0..4000u64 {
        let (tree, oracle) = if n % 2 == 0 {
            (evens, &mut even_oracle)
        } else {
            (odds, &mut odd_oracle)
        };
        let key = n.to_be_bytes().to_vec();
        tree.insert(&mut pool, &key, &value_for(&key)).unwrap();
        oracle.insert(key.clone(), value_for(&key));
    }
    pool.flush().unwrap();
    drop(pool);
    let mut pool = temp.reopen(8);
    verify(&mut pool, evens, &even_oracle);
    verify(&mut pool, odds, &odd_oracle);
    assert_eq!(evens.get(&mut pool, &1u64.to_be_bytes()).unwrap(), None);
}
