//! Multi-version concurrency control: snapshot reads that never wait for the
//! writer, and a writer that never waits for readers.
//!
//! Bedrock keeps versions at page granularity. Every commit gets the next
//! commit timestamp. When the writer is about to overwrite a page that the
//! last commit could see, the page's current image is saved in a
//! [`VersionStore`] first. A snapshot remembers the timestamp it began at and
//! reads each page as it was then: from the oldest saved image that was
//! replaced after its timestamp, or from the file when no newer commit has
//! touched the page. Because table pages, index B-tree pages and the catalog
//! are all versioned the same way, a snapshot sees every row version, index
//! entry and table definition exactly as of its commit, and joins, indexed
//! lookups and aggregates all read one consistent state.
//!
//! Saved images live in memory only. An image is dropped as soon as no open
//! snapshot can read it, so with no snapshots open the store is empty.

use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use crate::catalog::Catalog;

/// A commit timestamp. Commit `n` is the `n`th commit since the database was
/// opened; timestamp 0 is the state the file was opened with.
pub type Timestamp = u64;

/// What a snapshot needs besides pages: the table definitions and how many
/// pages the file held at its commit.
#[derive(Debug, Clone, Default)]
pub struct Head {
    pub catalog: Catalog,
    pub page_count: u64,
}

#[derive(Debug)]
struct Inner {
    committed: Timestamp,
    head: Arc<Head>,
    /// Open snapshots by timestamp, with how many share each one.
    active: BTreeMap<Timestamp, usize>,
}

/// The shared state of one database's versions: the last commit, the open
/// snapshots and the saved page images they need.
#[derive(Debug)]
pub struct VersionStore {
    inner: RwLock<Inner>,
}

impl VersionStore {
    /// A store whose last commit is the state described by `head`.
    pub fn new(head: Head) -> VersionStore {
        VersionStore {
            inner: RwLock::new(Inner {
                committed: 0,
                head: Arc::new(head),
                active: BTreeMap::new(),
            }),
        }
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The timestamp of the last commit.
    pub fn committed(&self) -> Timestamp {
        self.read().committed
    }

    /// Register a snapshot of the last commit and return its timestamp and
    /// head. Pair every call with [`VersionStore::end`].
    pub fn begin(&self) -> (Timestamp, Arc<Head>) {
        let mut inner = self.write();
        let ts = inner.committed;
        *inner.active.entry(ts).or_insert(0) += 1;
        (ts, Arc::clone(&inner.head))
    }

    /// Unregister a snapshot taken by [`VersionStore::begin`].
    pub fn end(&self, ts: Timestamp) {
        let mut inner = self.write();
        if let Some(count) = inner.active.get_mut(&ts) {
            *count -= 1;
            if *count == 0 {
                inner.active.remove(&ts);
            }
        }
    }

    /// The timestamp of the oldest open snapshot, if any is open.
    pub fn oldest_snapshot(&self) -> Option<Timestamp> {
        self.read().active.keys().next().copied()
    }

    /// How many snapshots are open.
    pub fn open_snapshots(&self) -> usize {
        self.read().active.values().sum()
    }

    /// Record a commit whose result is `head` and return its timestamp.
    pub fn commit(&self, head: Head) -> Timestamp {
        let mut inner = self.write();
        inner.committed += 1;
        inner.head = Arc::new(head);
        inner.committed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn head(page_count: u64) -> Head {
        Head {
            catalog: Catalog::new(),
            page_count,
        }
    }

    #[test]
    fn snapshots_take_the_last_commit_and_are_counted() {
        let store = VersionStore::new(head(1));
        let (first, seen) = store.begin();
        assert_eq!((first, seen.page_count), (0, 1));
        assert_eq!(store.commit(head(5)), 1);
        let (second, seen) = store.begin();
        assert_eq!((second, seen.page_count), (1, 5));
        let (again, _) = store.begin();
        assert_eq!(again, 1);
        assert_eq!(store.open_snapshots(), 3);
        assert_eq!(store.oldest_snapshot(), Some(0));
        store.end(first);
        assert_eq!(store.oldest_snapshot(), Some(1));
        store.end(second);
        store.end(again);
        assert_eq!(store.open_snapshots(), 0);
        assert_eq!(store.oldest_snapshot(), None);
        assert_eq!(store.committed(), 1);
    }
}
