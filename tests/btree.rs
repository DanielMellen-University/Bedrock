//! B-tree inserts and lookups checked against a `BTreeMap`.

use std::{
    collections::BTreeMap,
    fs,
    num::NonZeroUsize,
    ops::Bound,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

use bedrock::{
    btree::{BTree, BTreeError, Entry, MAX_ENTRY_LEN, MAX_KEY_LEN},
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

#[test]
fn empty_and_single_entry_trees() {
    let temp = TempDir::new();
    let mut pool = temp.create(8);
    let tree = BTree::create(&mut pool).unwrap();
    verify(&mut pool, tree, &Oracle::new());
    assert_eq!(tree.get(&mut pool, b"").unwrap(), None);

    // The empty key and an empty value are both allowed.
    tree.insert(&mut pool, b"", b"").unwrap();
    let mut oracle = Oracle::from([(vec![], vec![])]);
    verify(&mut pool, tree, &oracle);
    tree.insert(&mut pool, b"only", b"one").unwrap();
    oracle.insert(b"only".to_vec(), b"one".to_vec());
    verify(&mut pool, tree, &oracle);
    assert_eq!(tree.check(&mut pool).unwrap().height, 1);
}

#[test]
fn a_leaf_splits_exactly_when_it_overflows() {
    let temp = TempDir::new();
    let mut pool = temp.create(8);
    let tree = BTree::create(&mut pool).unwrap();
    let mut oracle = Oracle::new();
    for n in 0..4u8 {
        let value = vec![n; MAX_ENTRY_LEN - 1];
        tree.insert(&mut pool, &[n], &value).unwrap();
        oracle.insert(vec![n], value);
    }
    // Four largest entries fill the root leaf to the last byte.
    assert_eq!(tree.check(&mut pool).unwrap().height, 1);
    tree.insert(&mut pool, &[4], b"x").unwrap();
    oracle.insert(vec![4], b"x".to_vec());
    let shape = tree.check(&mut pool).unwrap();
    assert_eq!((shape.height, shape.leaf_pages), (2, 2));
    verify(&mut pool, tree, &oracle);
}

#[test]
fn largest_keys_and_entries_are_accepted_and_one_more_byte_is_not() {
    let temp = TempDir::new();
    let mut pool = temp.create(8);
    let tree = BTree::create(&mut pool).unwrap();
    let mut oracle = Oracle::new();
    for n in 0..40u8 {
        let key = vec![n; MAX_KEY_LEN];
        let value = vec![!n; MAX_ENTRY_LEN - MAX_KEY_LEN];
        tree.insert(&mut pool, &key, &value).unwrap();
        oracle.insert(key, value);
    }
    verify(&mut pool, tree, &oracle);
    assert!(matches!(
        tree.insert(&mut pool, &[0; MAX_KEY_LEN + 1], b""),
        Err(BTreeError::KeyTooLarge(_))
    ));
    assert!(matches!(
        tree.insert(&mut pool, b"k", &[0; MAX_ENTRY_LEN]),
        Err(BTreeError::EntryTooLarge(_))
    ));
    verify(&mut pool, tree, &oracle);
}

#[test]
fn overwrites_replace_values_even_when_they_grow() {
    let temp = TempDir::new();
    let mut pool = temp.create(16);
    let mut rng = Rng(99);
    let keys = numbered((0..2000).map(|_| rng.next() % 3000));
    let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
    let leaves_before = tree.check(&mut pool).unwrap().leaf_pages;
    // Bigger values force splits during updates.
    for key in keys.iter().rev() {
        let value = vec![key[7]; 200];
        let old = tree.insert(&mut pool, key, &value).unwrap();
        assert_eq!(old, oracle.insert(key.clone(), value));
    }
    verify(&mut pool, tree, &oracle);
    assert!(tree.check(&mut pool).unwrap().leaf_pages > leaves_before);
}

#[test]
fn missing_keys_are_not_found_on_any_side() {
    let temp = TempDir::new();
    let mut pool = temp.create(16);
    let keys = numbered((1..2000).map(|n| n * 10));
    let (tree, _) = insert_and_verify(&mut pool, &keys);
    for probe in [0u64, 5, 15, 9_995, 19_991, 20_000, u64::MAX] {
        assert_eq!(tree.get(&mut pool, &probe.to_be_bytes()).unwrap(), None);
    }
    // Prefixes and extensions of a stored key are different keys.
    let stored = 500u64.to_be_bytes();
    assert_eq!(tree.get(&mut pool, &stored[..7]).unwrap(), None);
    assert_eq!(
        tree.get(&mut pool, &[&stored[..], &[0]].concat()).unwrap(),
        None
    );
}

#[test]
fn ranges_match_the_reference_map() {
    let temp = TempDir::new();
    let mut pool = temp.create(16);
    let mut rng = Rng(0xfeed);
    let keys = numbered((0..3000).map(|_| rng.next() % 10_000));
    let (tree, oracle) = insert_and_verify(&mut pool, &keys);
    for _ in 0..300 {
        let a = rng.next() % 10_500;
        let b = a + 1 + rng.next() % 2000;
        let (a, b) = (a.to_be_bytes(), b.to_be_bytes());
        let bound = |pick: u64, key: &[u8; 8]| match pick % 3 {
            0 => Bound::Included(key.to_vec()),
            1 => Bound::Excluded(key.to_vec()),
            _ => Bound::Unbounded,
        };
        let start = bound(rng.next(), &a);
        let end = bound(rng.next(), &b);
        let start = start.as_ref().map(Vec::as_slice);
        let end = end.as_ref().map(Vec::as_slice);
        let expected: Vec<Entry> = oracle
            .range::<[u8], _>((start, end))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        assert_eq!(tree.range(&mut pool, start, end).unwrap(), expected);
    }
}

fn shuffled(mut keys: Vec<Vec<u8>>, rng: &mut Rng) -> Vec<Vec<u8>> {
    for i in (1..keys.len()).rev() {
        keys.swap(i, (rng.next() % (i as u64 + 1)) as usize);
    }
    keys
}

/// Delete `keys` in order, checking the tree after every delete and
/// comparing every entry with the oracle now and then.
fn delete_and_verify(pool: &mut BufferPool, tree: BTree, oracle: &mut Oracle, keys: &[Vec<u8>]) {
    for (i, key) in keys.iter().enumerate() {
        assert_eq!(tree.delete(pool, key).unwrap(), oracle.remove(key));
        assert_eq!(tree.check(pool).unwrap().entries, oracle.len());
        assert_eq!(tree.get(pool, key).unwrap(), None);
        if i % 1000 == 0 {
            verify(pool, tree, oracle);
        }
    }
    verify(pool, tree, oracle);
}

fn empty_shape(pool: &mut BufferPool, tree: BTree) {
    let shape = tree.check(pool).unwrap();
    assert_eq!((shape.height, shape.leaf_pages, shape.entries), (1, 1, 0));
}

#[test]
fn deleting_half_of_ten_thousand_random_keys_keeps_the_rest_findable() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let mut rng = Rng(0x5eed_d00d);
    let keys = numbered((0..10_000).map(|_| rng.next()));
    let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
    let before = tree.check(&mut pool).unwrap();
    let (gone, kept): (Vec<_>, Vec<_>) = keys
        .iter()
        .cloned()
        .enumerate()
        .partition(|(i, _)| i % 2 == 0);
    let gone = shuffled(gone.into_iter().map(|(_, k)| k).collect(), &mut rng);
    delete_and_verify(&mut pool, tree, &mut oracle, &gone);
    assert_eq!(oracle.len(), 5000);
    for key in &gone {
        assert_eq!(tree.get(&mut pool, key).unwrap(), None);
    }
    let after = tree.check(&mut pool).unwrap();
    assert!(
        after.height >= 2 && after.leaf_pages < before.leaf_pages,
        "{after:?}"
    );

    let rest = shuffled(kept.into_iter().map(|(_, k)| k).collect(), &mut rng);
    delete_and_verify(&mut pool, tree, &mut oracle, &rest);
    empty_shape(&mut pool, tree);
    verify(&mut pool, tree, &Oracle::new());
}

#[test]
fn sequential_deletes_empty_the_tree_from_the_left() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let keys = numbered(0..8000);
    let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
    delete_and_verify(&mut pool, tree, &mut oracle, &keys[..4000]);
    assert!(tree.check(&mut pool).unwrap().height >= 2);
    delete_and_verify(&mut pool, tree, &mut oracle, &keys[4000..]);
    empty_shape(&mut pool, tree);
}

#[test]
fn reverse_deletes_empty_the_tree_from_the_right() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let keys = numbered(0..8000);
    let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
    let reversed: Vec<Vec<u8>> = keys.into_iter().rev().collect();
    delete_and_verify(&mut pool, tree, &mut oracle, &reversed[..4000]);
    assert!(tree.check(&mut pool).unwrap().height >= 2);
    delete_and_verify(&mut pool, tree, &mut oracle, &reversed[4000..]);
    empty_shape(&mut pool, tree);
}

#[test]
fn deleting_long_keys_shrinks_a_tall_tree_level_by_level() {
    let temp = TempDir::new();
    let mut pool = temp.create(64);
    let mut rng = Rng(11);
    let keys: Vec<Vec<u8>> = (0..3000)
        .map(|_| {
            let n = rng.next();
            let mut key = n.to_be_bytes().to_vec();
            key.resize(300, (n >> 56) as u8);
            key
        })
        .collect();
    let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
    let mut height = tree.check(&mut pool).unwrap().height;
    assert!(height >= 4);
    let mut heights = vec![height];
    for key in shuffled(keys, &mut rng) {
        assert_eq!(tree.delete(&mut pool, &key).unwrap(), oracle.remove(&key));
        let shape = tree.check(&mut pool).unwrap();
        assert_eq!(shape.entries, oracle.len());
        assert!(shape.height <= height);
        if shape.height < height {
            height = shape.height;
            heights.push(height);
        }
    }
    assert_eq!(heights.last(), Some(&1), "{heights:?}");
    empty_shape(&mut pool, tree);
}

/// Run random inserts, overwrites, deletes, lookups and ranges against the
/// oracle. `key_of` turns a number into a key, so the same numbers come back.
fn mixed_workload(seed: u64, ops: usize, key_of: impl Fn(u64) -> Vec<u8>) {
    let temp = TempDir::new();
    let mut pool = temp.create(32);
    let tree = BTree::create(&mut pool).unwrap();
    let mut oracle = Oracle::new();
    let mut rng = Rng(seed);
    let (mut deletes, mut hits) = (0, 0);
    for op in 0..ops {
        let key = key_of(rng.next() % 3000);
        match rng.next() % 20 {
            0..=8 => {
                let room = MAX_ENTRY_LEN - key.len();
                let len = (rng.next() as usize % 64).min(room);
                let value = vec![(op % 251) as u8; len];
                let old = tree.insert(&mut pool, &key, &value).unwrap();
                assert_eq!(old, oracle.insert(key, value));
            }
            9..=15 => {
                let old = tree.delete(&mut pool, &key).unwrap();
                hits += usize::from(old.is_some());
                deletes += 1;
                assert_eq!(old, oracle.remove(&key));
            }
            16..=17 => {
                assert_eq!(
                    tree.get(&mut pool, &key).unwrap().as_ref(),
                    oracle.get(&key)
                );
            }
            _ => {
                let end = key_of(rng.next() % 3000);
                let (low, high) = if key <= end { (key, end) } else { (end, key) };
                let got = tree
                    .range(&mut pool, Bound::Included(&low), Bound::Excluded(&high))
                    .unwrap();
                let expected: Vec<Entry> = oracle
                    .range(low.clone()..high.clone())
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect();
                assert_eq!(got, expected);
            }
        }
        if op % 10 == 0 {
            assert_eq!(tree.check(&mut pool).unwrap().entries, oracle.len());
        }
        if op % 2000 == 0 {
            verify(&mut pool, tree, &oracle);
        }
    }
    verify(&mut pool, tree, &oracle);
    assert!(
        deletes > ops / 4 && hits > deletes / 4,
        "{deletes} deletes, {hits} hits"
    );
}

#[test]
fn mixed_small_key_workload_matches_the_reference_map() {
    mixed_workload(0xfeed, 20_000, |n| (n as u16).to_be_bytes().to_vec());
}

#[test]
fn mixed_long_key_workload_matches_the_reference_map() {
    // Keys from a few bytes up to the longest allowed, so separators change
    // length when nodes borrow and parents can overflow during a delete.
    mixed_workload(0xbeef, 12_000, |n| {
        let mut key = n.to_be_bytes().to_vec();
        let len = 8 + (n.wrapping_mul(0x9e37_79b9) % (MAX_KEY_LEN as u64 - 7)) as usize;
        key.resize(len, (n % 7) as u8);
        key
    });
}

#[test]
fn deletes_and_rebalances_survive_reopen_through_a_small_cache() {
    let temp = TempDir::new();
    let mut rng = Rng(0x00c0_ffee);
    let keys: Vec<Vec<u8>> = (0..3000)
        .map(|_| {
            let mut key = rng.next().to_be_bytes().to_vec();
            key.resize(120, 2);
            key
        })
        .collect();
    let gone = shuffled(
        keys.iter()
            .step_by(3)
            .chain(keys.iter().skip(1).step_by(3))
            .cloned()
            .collect(),
        &mut rng,
    );
    let (root, oracle, shape) = {
        // Four frames force dirty pages out during the deletes.
        let mut pool = temp.create(4);
        let (tree, mut oracle) = insert_and_verify(&mut pool, &keys);
        delete_and_verify(&mut pool, tree, &mut oracle, &gone);
        pool.flush().unwrap();
        (tree.root(), oracle, tree.check(&mut pool).unwrap())
    };
    assert_eq!(oracle.len(), 1000);
    let mut pool = temp.reopen(4);
    let tree = BTree::open(&mut pool, root).unwrap();
    assert_eq!(tree.check(&mut pool).unwrap(), shape);
    verify(&mut pool, tree, &oracle);
    for key in &gone {
        assert_eq!(tree.get(&mut pool, key).unwrap(), None);
    }

    // Delete the rest after the reopen, write a few back and reopen again.
    let mut oracle = oracle;
    let rest: Vec<Vec<u8>> = oracle.keys().cloned().collect();
    delete_and_verify(&mut pool, tree, &mut oracle, &rest);
    empty_shape(&mut pool, tree);
    for key in gone.iter().take(200) {
        tree.insert(&mut pool, key, b"back").unwrap();
        oracle.insert(key.clone(), b"back".to_vec());
    }
    pool.flush().unwrap();
    drop(pool);
    let mut pool = temp.reopen(8);
    let tree = BTree::open(&mut pool, root).unwrap();
    verify(&mut pool, tree, &oracle);
}
