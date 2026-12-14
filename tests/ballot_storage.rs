#![allow(dead_code)]

//! Ballot's storage tests, run against Bedrock.
//!
//! Ballot keeps a Raft node's term, vote, log, snapshot and key-value data
//! behind a `Storage` trait. This file mirrors that trait's shape with a thin
//! adapter over [`bedrock::raftlog::RaftStore`] and ports Ballot's storage
//! test cases to it, so the backend is checked against exactly what Ballot
//! asks of it. The restart and crash cases from Ballot's disk tests follow
//! the same plan. Ballot item 14 wires the real trait; nothing here depends
//! on the Ballot crate.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use bedrock::raftlog::{
    Durability, FileMedium, HardState as RawHardState, LogEntry, Medium, MemMedium, RaftLogError,
    RaftStore, Snapshot as RawSnapshot, SnapshotMeta as RawSnapshotMeta,
};

/// The types and trait Ballot's storage module exposes, in the same shape.
mod ballot_shape {
    macro_rules! id_type {
        ($name:ident) => {
            #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
            pub struct $name(u64);

            impl $name {
                pub const ZERO: $name = $name(0);

                pub fn new(value: u64) -> Self {
                    $name(value)
                }

                pub fn get(self) -> u64 {
                    self.0
                }
            }
        };
    }

    id_type!(Term);
    id_type!(LogIndex);
    id_type!(NodeId);

    impl LogIndex {
        pub fn next(self) -> LogIndex {
            LogIndex(self.0 + 1)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Command {
        Noop,
        Put { key: Vec<u8>, value: Vec<u8> },
        Delete { key: Vec<u8> },
        Membership { members: Vec<NodeId> },
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Entry {
        pub index: LogIndex,
        pub term: Term,
        pub command: Command,
    }

    impl Entry {
        pub fn new(index: LogIndex, term: Term, command: Command) -> Self {
            Entry {
                index,
                term,
                command,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct HardState {
        pub term: Term,
        pub voted_for: Option<NodeId>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct SnapshotMeta {
        pub last_index: LogIndex,
        pub last_term: Term,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Snapshot {
        pub meta: SnapshotMeta,
        pub data: Vec<u8>,
        pub members: Vec<NodeId>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum StorageError {
        Compacted {
            index: LogIndex,
        },
        Unavailable {
            index: LogIndex,
        },
        NotContiguous {
            expected: LogIndex,
            got: LogIndex,
        },
        TermWentBack {
            index: LogIndex,
            term: Term,
            previous: Term,
        },
        StaleSnapshot {
            have: LogIndex,
            got: LogIndex,
        },
        Io {
            action: String,
            error: String,
        },
        Corrupt {
            offset: u64,
            reason: String,
        },
    }

    pub type Result<T> = std::result::Result<T, StorageError>;

    pub trait Storage {
        fn hard_state(&self) -> Result<HardState>;
        fn save_hard_state(&mut self, state: HardState) -> Result<()>;
        fn first_index(&self) -> Result<LogIndex>;
        fn last_index(&self) -> Result<LogIndex>;
        fn term_at(&self, index: LogIndex) -> Result<Term>;
        fn entries(&self, from: LogIndex, to: LogIndex) -> Result<Vec<Entry>>;
        fn append(&mut self, entries: &[Entry]) -> Result<()>;
        fn truncate_from(&mut self, index: LogIndex) -> Result<()>;
        fn snapshot(&self) -> Result<Option<Snapshot>>;
        fn save_snapshot(&mut self, snapshot: Snapshot) -> Result<()>;
        fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>>;
        fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<()>;
        fn kv_delete(&mut self, key: &[u8]) -> Result<()>;
        fn kv_pairs(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>>;
        fn kv_replace(&mut self, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()>;
    }

    /// A backend a crashed node can be brought back from.
    pub trait Reopen: Storage + Sized {
        fn reopen(self) -> Result<Self>;
    }
}

use ballot_shape::*;

impl From<RaftLogError> for StorageError {
    fn from(error: RaftLogError) -> Self {
        match error {
            RaftLogError::Compacted { index } => StorageError::Compacted {
                index: LogIndex::new(index),
            },
            RaftLogError::Unavailable { index } => StorageError::Unavailable {
                index: LogIndex::new(index),
            },
            RaftLogError::NotContiguous { expected, got } => StorageError::NotContiguous {
                expected: LogIndex::new(expected),
                got: LogIndex::new(got),
            },
            RaftLogError::TermWentBack {
                index,
                term,
                previous,
            } => StorageError::TermWentBack {
                index: LogIndex::new(index),
                term: Term::new(term),
                previous: Term::new(previous),
            },
            RaftLogError::StaleSnapshot { have, got } => StorageError::StaleSnapshot {
                have: LogIndex::new(have),
                got: LogIndex::new(got),
            },
            RaftLogError::Io { action, error } => StorageError::Io { action, error },
            RaftLogError::Corrupt { offset, reason } => StorageError::Corrupt { offset, reason },
        }
    }
}

const NOOP: u8 = 0;
const PUT: u8 = 1;
const DELETE: u8 = 2;
const MEMBERSHIP: u8 = 3;

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    out.extend_from_slice(bytes);
}

/// Turns a command into the opaque payload Bedrock stores.
fn encode_command(command: &Command) -> Vec<u8> {
    let mut out = Vec::new();
    match command {
        Command::Noop => out.push(NOOP),
        Command::Put { key, value } => {
            out.push(PUT);
            put_bytes(&mut out, key);
            put_bytes(&mut out, value);
        }
        Command::Delete { key } => {
            out.push(DELETE);
            put_bytes(&mut out, key);
        }
        Command::Membership { members } => {
            out.push(MEMBERSHIP);
            out.extend_from_slice(&(members.len() as u32).to_le_bytes());
            for member in members {
                out.extend_from_slice(&member.get().to_le_bytes());
            }
        }
    }
    out
}

fn take<'a>(bytes: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some(head)
}

fn take_u32(bytes: &mut &[u8]) -> Option<usize> {
    Some(u32::from_le_bytes(take(bytes, 4)?.try_into().ok()?) as usize)
}

fn take_blob(bytes: &mut &[u8]) -> Option<Vec<u8>> {
    let len = take_u32(bytes)?;
    take(bytes, len).map(<[u8]>::to_vec)
}

fn decode_command(payload: &[u8]) -> Option<Command> {
    let mut rest = payload;
    let kind = take(&mut rest, 1)?[0];
    let command = match kind {
        NOOP => Command::Noop,
        PUT => Command::Put {
            key: take_blob(&mut rest)?,
            value: take_blob(&mut rest)?,
        },
        DELETE => Command::Delete {
            key: take_blob(&mut rest)?,
        },
        MEMBERSHIP => {
            let count = take_u32(&mut rest)?;
            let mut members = Vec::new();
            for _ in 0..count {
                let raw = take(&mut rest, 8)?;
                members.push(NodeId::new(u64::from_le_bytes(raw.try_into().ok()?)));
            }
            Command::Membership { members }
        }
        _ => return None,
    };
    rest.is_empty().then_some(command)
}

fn to_raw_entry(entry: &Entry) -> LogEntry {
    LogEntry::new(
        entry.index.get(),
        entry.term.get(),
        encode_command(&entry.command),
    )
}

fn from_raw_entry(raw: LogEntry) -> Result<Entry> {
    let command = decode_command(&raw.payload).ok_or_else(|| StorageError::Corrupt {
        offset: raw.index,
        reason: "entry payload is not a command".into(),
    })?;
    Ok(Entry::new(
        LogIndex::new(raw.index),
        Term::new(raw.term),
        command,
    ))
}

/// Ballot's `Storage` trait on a Bedrock [`RaftStore`].
struct BedrockStorage<M: Medium + Clone> {
    store: RaftStore<M>,
    medium: M,
    durability: Durability,
}

impl<M: Medium + Clone> BedrockStorage<M> {
    fn open_on(medium: M, durability: Durability) -> Result<Self> {
        let store = RaftStore::open_medium(medium.clone(), durability)?;
        Ok(BedrockStorage {
            store,
            medium,
            durability,
        })
    }
}

impl BedrockStorage<MemMedium> {
    fn in_memory() -> Self {
        Self::open_on(MemMedium::new(), Durability::Fsync).unwrap()
    }
}

impl BedrockStorage<FileMedium> {
    fn open(dir: &Path) -> Result<Self> {
        Self::open_with(dir, Durability::Fsync)
    }

    fn open_with(dir: &Path, durability: Durability) -> Result<Self> {
        let medium =
            FileMedium::new(dir).map_err(|e| RaftLogError::io("open the directory", &e))?;
        Self::open_on(medium, durability)
    }
}

impl<M: Medium + Clone> Storage for BedrockStorage<M> {
    fn hard_state(&self) -> Result<HardState> {
        let raw = self.store.hard_state();
        Ok(HardState {
            term: Term::new(raw.term),
            voted_for: raw.voted_for.map(NodeId::new),
        })
    }

    fn save_hard_state(&mut self, state: HardState) -> Result<()> {
        Ok(self.store.save_hard_state(RawHardState {
            term: state.term.get(),
            voted_for: state.voted_for.map(NodeId::get),
        })?)
    }

    fn first_index(&self) -> Result<LogIndex> {
        Ok(LogIndex::new(self.store.first_index()))
    }

    fn last_index(&self) -> Result<LogIndex> {
        Ok(LogIndex::new(self.store.last_index()))
    }

    fn term_at(&self, index: LogIndex) -> Result<Term> {
        Ok(Term::new(self.store.term_at(index.get())?))
    }

    fn entries(&self, from: LogIndex, to: LogIndex) -> Result<Vec<Entry>> {
        self.store
            .entries(from.get(), to.get())?
            .into_iter()
            .map(from_raw_entry)
            .collect()
    }

    fn append(&mut self, entries: &[Entry]) -> Result<()> {
        let raw: Vec<LogEntry> = entries.iter().map(to_raw_entry).collect();
        Ok(self.store.append(&raw)?)
    }

    fn truncate_from(&mut self, index: LogIndex) -> Result<()> {
        Ok(self.store.truncate_from(index.get())?)
    }

    fn snapshot(&self) -> Result<Option<Snapshot>> {
        Ok(self.store.snapshot().map(|raw| Snapshot {
            meta: SnapshotMeta {
                last_index: LogIndex::new(raw.meta.last_index),
                last_term: Term::new(raw.meta.last_term),
            },
            data: raw.data,
            members: raw.members.into_iter().map(NodeId::new).collect(),
        }))
    }

    fn save_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
        Ok(self.store.save_snapshot(RawSnapshot {
            meta: RawSnapshotMeta {
                last_index: snapshot.meta.last_index.get(),
                last_term: snapshot.meta.last_term.get(),
            },
            data: snapshot.data,
            members: snapshot.members.iter().map(|id| id.get()).collect(),
        })?)
    }

    fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
        Ok(self.store.kv_get(key))
    }

    fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        Ok(self.store.kv_put(key, value)?)
    }

    fn kv_delete(&mut self, key: &[u8]) -> Result<()> {
        Ok(self.store.kv_delete(key)?)
    }

    fn kv_pairs(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
        Ok(self.store.kv_pairs())
    }

    fn kv_replace(&mut self, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        Ok(self.store.kv_replace(pairs)?)
    }
}

/// Closes the journal and opens it again, the way a new process would.
impl<M: Medium + Clone> Reopen for BedrockStorage<M> {
    fn reopen(self) -> Result<Self> {
        let BedrockStorage {
            store,
            medium,
            durability,
        } = self;
        drop(store);
        BedrockStorage::open_on(medium, durability)
    }
}

/// A fresh directory under the system temp dir, removed when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn new(name: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("bedrock-ballot-{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        TempDir(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn idx(n: u64) -> LogIndex {
    LogIndex::new(n)
}

/// Makes an entry whose command is a put of its own index, so entries are
/// easy to tell apart in assertions.
fn entry(index: u64, term: u64) -> Entry {
    Entry::new(
        idx(index),
        Term::new(term),
        Command::Put {
            key: format!("k{index}").into_bytes(),
            value: format!("v{index}").into_bytes(),
        },
    )
}

fn snap(last_index: u64, last_term: u64, data: &[u8]) -> Snapshot {
    Snapshot {
        meta: SnapshotMeta {
            last_index: idx(last_index),
            last_term: Term::new(last_term),
        },
        data: data.to_vec(),
        members: Vec::new(),
    }
}

/// Makes entries `from..=to`, all in `term`.
fn run(from: u64, to: u64, term: u64) -> Vec<Entry> {
    (from..=to).map(|i| entry(i, term)).collect()
}

fn fresh_store_has_term_zero_and_no_vote<S: Storage>(store: S) {
    assert_eq!(store.hard_state().unwrap(), HardState::default());
    assert_eq!(store.hard_state().unwrap().term, Term::ZERO);
    assert_eq!(store.hard_state().unwrap().voted_for, None);
}

fn saved_hard_state_reads_back<S: Storage>(mut store: S) {
    let state = HardState {
        term: Term::new(3),
        voted_for: Some(NodeId::new(2)),
    };
    store.save_hard_state(state).unwrap();
    assert_eq!(store.hard_state().unwrap(), state);

    let cleared = HardState {
        term: Term::new(4),
        voted_for: None,
    };
    store.save_hard_state(cleared).unwrap();
    assert_eq!(store.hard_state().unwrap(), cleared);
}

fn fresh_store_has_an_empty_log<S: Storage>(store: S) {
    assert_eq!(store.first_index().unwrap(), idx(1));
    assert_eq!(store.last_index().unwrap(), LogIndex::ZERO);
    assert_eq!(store.entries(idx(1), idx(1)).unwrap(), Vec::new());
}

fn appended_entries_read_back_in_order<S: Storage>(mut store: S) {
    store.append(&run(1, 3, 1)).unwrap();
    store.append(&run(4, 5, 2)).unwrap();
    assert_eq!(store.first_index().unwrap(), idx(1));
    assert_eq!(store.last_index().unwrap(), idx(5));

    let mut all = run(1, 3, 1);
    all.extend(run(4, 5, 2));
    assert_eq!(store.entries(idx(1), idx(6)).unwrap(), all);
    assert_eq!(store.entries(idx(2), idx(4)).unwrap(), all[1..3].to_vec());
}

fn append_with_a_gap_is_rejected<S: Storage>(mut store: S) {
    store.append(&run(1, 2, 1)).unwrap();
    assert_eq!(
        store.append(&[entry(4, 1)]),
        Err(StorageError::NotContiguous {
            expected: idx(3),
            got: idx(4),
        })
    );
    assert_eq!(
        store.append(&[entry(3, 1), entry(5, 1)]),
        Err(StorageError::NotContiguous {
            expected: idx(4),
            got: idx(5),
        })
    );
    assert_eq!(store.last_index().unwrap(), idx(2));
}

fn reading_past_the_end_is_an_error<S: Storage>(mut store: S) {
    store.append(&run(1, 2, 1)).unwrap();
    assert_eq!(
        store.entries(idx(1), idx(4)),
        Err(StorageError::Unavailable { index: idx(3) })
    );
}

fn reading_index_zero_is_an_error<S: Storage>(store: S) {
    assert_eq!(
        store.entries(LogIndex::ZERO, idx(1)),
        Err(StorageError::Compacted {
            index: LogIndex::ZERO
        })
    );
}

fn term_at_reports_each_entry_term<S: Storage>(mut store: S) {
    assert_eq!(store.term_at(LogIndex::ZERO).unwrap(), Term::ZERO);
    store.append(&run(1, 2, 1)).unwrap();
    store.append(&run(3, 3, 4)).unwrap();
    assert_eq!(store.term_at(LogIndex::ZERO).unwrap(), Term::ZERO);
    assert_eq!(store.term_at(idx(2)).unwrap(), Term::new(1));
    assert_eq!(store.term_at(idx(3)).unwrap(), Term::new(4));
    assert_eq!(
        store.term_at(idx(4)),
        Err(StorageError::Unavailable { index: idx(4) })
    );
}

fn append_with_a_lower_term_is_rejected<S: Storage>(mut store: S) {
    store.append(&run(1, 2, 3)).unwrap();
    assert_eq!(
        store.append(&[entry(3, 2)]),
        Err(StorageError::TermWentBack {
            index: idx(3),
            term: Term::new(2),
            previous: Term::new(3),
        })
    );
    assert_eq!(store.last_index().unwrap(), idx(2));
    store.append(&[entry(3, 3), entry(4, 5)]).unwrap();
    assert_eq!(store.last_index().unwrap(), idx(4));
}

fn truncate_drops_the_tail_and_allows_new_entries<S: Storage>(mut store: S) {
    store.append(&run(1, 5, 1)).unwrap();
    store.truncate_from(idx(3)).unwrap();
    assert_eq!(store.last_index().unwrap(), idx(2));
    assert_eq!(store.entries(idx(1), idx(3)).unwrap(), run(1, 2, 1));

    store.append(&run(3, 4, 2)).unwrap();
    assert_eq!(store.term_at(idx(3)).unwrap(), Term::new(2));
    assert_eq!(store.last_index().unwrap(), idx(4));
}

fn truncate_at_the_end_changes_nothing<S: Storage>(mut store: S) {
    store.append(&run(1, 2, 1)).unwrap();
    store.truncate_from(idx(3)).unwrap();
    assert_eq!(store.entries(idx(1), idx(3)).unwrap(), run(1, 2, 1));
    assert_eq!(
        store.truncate_from(idx(4)),
        Err(StorageError::Unavailable { index: idx(4) })
    );
}

fn fresh_store_has_no_snapshot<S: Storage>(store: S) {
    assert_eq!(store.snapshot().unwrap(), None);
}

fn snapshot_keeps_the_entries_after_it<S: Storage>(mut store: S) {
    store.append(&run(1, 3, 1)).unwrap();
    store.append(&run(4, 6, 2)).unwrap();
    store.save_snapshot(snap(4, 2, b"state at 4")).unwrap();

    assert_eq!(store.snapshot().unwrap(), Some(snap(4, 2, b"state at 4")));
    assert_eq!(store.first_index().unwrap(), idx(5));
    assert_eq!(store.last_index().unwrap(), idx(6));
    assert_eq!(store.term_at(idx(4)).unwrap(), Term::new(2));
    assert_eq!(store.entries(idx(5), idx(7)).unwrap(), run(5, 6, 2));
}

fn entries_inside_a_snapshot_are_compacted<S: Storage>(mut store: S) {
    store.append(&run(1, 5, 1)).unwrap();
    store.save_snapshot(snap(3, 1, b"")).unwrap();
    assert_eq!(
        store.entries(idx(3), idx(5)),
        Err(StorageError::Compacted { index: idx(3) })
    );
    assert_eq!(
        store.term_at(idx(2)),
        Err(StorageError::Compacted { index: idx(2) })
    );
    assert_eq!(
        store.truncate_from(idx(3)),
        Err(StorageError::Compacted { index: idx(3) })
    );
}

fn snapshot_past_the_log_clears_it<S: Storage>(mut store: S) {
    store.append(&run(1, 3, 1)).unwrap();
    store.save_snapshot(snap(10, 4, b"from leader")).unwrap();
    assert_eq!(store.first_index().unwrap(), idx(11));
    assert_eq!(store.last_index().unwrap(), idx(10));
    assert_eq!(store.term_at(idx(10)).unwrap(), Term::new(4));

    store.append(&run(11, 11, 4)).unwrap();
    assert_eq!(store.last_index().unwrap(), idx(11));
}

fn snapshot_with_a_different_term_clears_the_log<S: Storage>(mut store: S) {
    store.append(&run(1, 5, 1)).unwrap();
    store.save_snapshot(snap(3, 2, b"")).unwrap();
    assert_eq!(store.last_index().unwrap(), idx(3));
    assert_eq!(store.term_at(idx(3)).unwrap(), Term::new(2));
    assert_eq!(
        store.entries(idx(4), idx(5)),
        Err(StorageError::Unavailable { index: idx(4) })
    );
}

fn snapshot_keeps_its_member_list<S: Storage>(mut store: S) {
    store.append(&run(1, 3, 1)).unwrap();
    let mut snapshot = snap(2, 1, b"state");
    snapshot.members = vec![NodeId::new(1), NodeId::new(3)];
    store.save_snapshot(snapshot.clone()).unwrap();
    assert_eq!(store.snapshot().unwrap(), Some(snapshot));
}

fn older_snapshot_is_rejected<S: Storage>(mut store: S) {
    store.append(&run(1, 5, 1)).unwrap();
    store.save_snapshot(snap(4, 1, b"new")).unwrap();
    assert_eq!(
        store.save_snapshot(snap(4, 1, b"again")),
        Err(StorageError::StaleSnapshot {
            have: idx(4),
            got: idx(4),
        })
    );
    assert_eq!(
        store.save_snapshot(snap(2, 1, b"old")),
        Err(StorageError::StaleSnapshot {
            have: idx(4),
            got: idx(2),
        })
    );
    assert_eq!(store.snapshot().unwrap(), Some(snap(4, 1, b"new")));
    assert_eq!(store.last_index().unwrap(), idx(5));
}

fn kv_put_get_and_delete<S: Storage>(mut store: S) {
    assert_eq!(store.kv_get(b"a").unwrap(), None);
    store.kv_put(b"a", b"1").unwrap();
    store.kv_put(b"b", b"2").unwrap();
    assert_eq!(store.kv_get(b"a").unwrap(), Some(b"1".to_vec()));

    store.kv_put(b"a", b"3").unwrap();
    assert_eq!(store.kv_get(b"a").unwrap(), Some(b"3".to_vec()));

    store.kv_delete(b"a").unwrap();
    assert_eq!(store.kv_get(b"a").unwrap(), None);
    assert_eq!(store.kv_get(b"b").unwrap(), Some(b"2".to_vec()));

    store.kv_delete(b"missing").unwrap();
}

fn kv_pairs_come_back_sorted<S: Storage>(mut store: S) {
    store.kv_put(b"c", b"3").unwrap();
    store.kv_put(b"a", b"1").unwrap();
    store.kv_put(b"b", b"2").unwrap();
    assert_eq!(
        store.kv_pairs().unwrap(),
        vec![
            (b"a".to_vec(), b"1".to_vec()),
            (b"b".to_vec(), b"2".to_vec()),
            (b"c".to_vec(), b"3".to_vec()),
        ]
    );
}

fn kv_replace_drops_old_keys<S: Storage>(mut store: S) {
    store.kv_put(b"old", b"x").unwrap();
    store
        .kv_replace(vec![(b"new".to_vec(), b"y".to_vec())])
        .unwrap();
    assert_eq!(store.kv_get(b"old").unwrap(), None);
    assert_eq!(store.kv_get(b"new").unwrap(), Some(b"y".to_vec()));
    assert_eq!(store.kv_pairs().unwrap().len(), 1);
}

fn store_works_behind_a_trait_object<S: Storage + 'static>(store: S) {
    let mut store: Box<dyn Storage> = Box::new(store);
    store.append(&run(1, 2, 1)).unwrap();
    store
        .save_hard_state(HardState {
            term: Term::new(1),
            voted_for: Some(NodeId::new(1)),
        })
        .unwrap();
    assert_eq!(store.last_index().unwrap(), idx(2));
    assert_eq!(store.hard_state().unwrap().term, Term::new(1));
}

macro_rules! storage_suite {
    ($backend:ident, |$dir:ident| $make:expr, [$($check:ident),* $(,)?]) => {
        mod $backend {
            $(
                #[test]
                fn $check() {
                    let temp = crate::TempDir::new(stringify!($check));
                    let $dir = temp.path();
                    super::$check($make);
                }
            )*
        }
    };
}

macro_rules! both_backends {
    ([$($check:ident),* $(,)?]) => {
        storage_suite!(memory, |_dir| crate::BedrockStorage::in_memory(), [$($check),*]);
        storage_suite!(file, |dir| crate::BedrockStorage::open(dir).unwrap(), [$($check),*]);
    };
}

both_backends!([
    fresh_store_has_term_zero_and_no_vote,
    saved_hard_state_reads_back,
    fresh_store_has_an_empty_log,
    appended_entries_read_back_in_order,
    append_with_a_gap_is_rejected,
    reading_past_the_end_is_an_error,
    reading_index_zero_is_an_error,
    term_at_reports_each_entry_term,
    append_with_a_lower_term_is_rejected,
    truncate_drops_the_tail_and_allows_new_entries,
    truncate_at_the_end_changes_nothing,
    fresh_store_has_no_snapshot,
    snapshot_keeps_the_entries_after_it,
    entries_inside_a_snapshot_are_compacted,
    snapshot_past_the_log_clears_it,
    snapshot_with_a_different_term_clears_the_log,
    snapshot_keeps_its_member_list,
    older_snapshot_is_rejected,
    kv_put_get_and_delete,
    kv_pairs_come_back_sorted,
    kv_replace_drops_old_keys,
    store_works_behind_a_trait_object,
]);

#[test]
fn every_command_survives_the_payload_encoding() {
    let commands = [
        Command::Noop,
        Command::Put {
            key: b"k".to_vec(),
            value: Vec::new(),
        },
        Command::Delete {
            key: b"gone".to_vec(),
        },
        Command::Membership {
            members: vec![NodeId::new(1), NodeId::new(7)],
        },
        Command::Membership { members: vec![] },
    ];
    let mut store = BedrockStorage::in_memory();
    let entries: Vec<Entry> = commands
        .iter()
        .enumerate()
        .map(|(i, command)| Entry::new(idx(i as u64 + 1), Term::new(1), command.clone()))
        .collect();
    store.append(&entries).unwrap();
    assert_eq!(store.entries(idx(1), idx(6)).unwrap(), entries);
}

#[test]
fn a_payload_that_is_not_a_command_is_reported() {
    assert_eq!(decode_command(&[9]), None);
    assert_eq!(decode_command(&[PUT, 1, 0, 0, 0]), None);
    assert_eq!(decode_command(&[NOOP, 0]), None);
}

fn log_of<S: Storage>(store: &S) -> Vec<Entry> {
    store
        .entries(
            store.first_index().unwrap(),
            store.last_index().unwrap().next(),
        )
        .unwrap()
}

fn state(term: u64, vote: Option<u64>) -> HardState {
    HardState {
        term: Term::new(term),
        voted_for: vote.map(NodeId::new),
    }
}

fn store_compacted_through_two<S: Storage>(store: &mut S) {
    store
        .append(&[
            Entry::new(idx(1), Term::new(1), Command::Noop),
            Entry::new(idx(2), Term::new(2), Command::Noop),
        ])
        .unwrap();
    store.save_snapshot(snap(2, 2, b"state at two")).unwrap();
}

mod edges {
    use super::*;

    fn empty_log_bounds_allow_an_empty_range<S: Storage>(mut store: S) {
        store.append(&[]).unwrap();
        assert_eq!(store.first_index(), Ok(idx(1)));
        assert_eq!(store.last_index(), Ok(LogIndex::ZERO));
        assert_eq!(store.term_at(LogIndex::ZERO), Ok(Term::ZERO));
        assert_eq!(store.entries(idx(1), idx(1)), Ok(vec![]));
        assert_eq!(
            store.term_at(idx(1)),
            Err(StorageError::Unavailable { index: idx(1) })
        );
    }

    fn far_future_lookup_reports_the_requested_index<S: Storage>(mut store: S) {
        store
            .append(&[Entry::new(idx(1), Term::new(1), Command::Noop)])
            .unwrap();
        let future = idx(u64::MAX);
        assert_eq!(
            store.term_at(future),
            Err(StorageError::Unavailable { index: future })
        );
        assert_eq!(store.term_at(idx(1)), Ok(Term::new(1)));
    }

    fn fully_compacted_log_keeps_its_snapshot_boundary<S: Storage>(mut store: S) {
        store_compacted_through_two(&mut store);
        assert_eq!(store.first_index(), Ok(idx(3)));
        assert_eq!(store.last_index(), Ok(idx(2)));
        assert_eq!(store.term_at(idx(2)), Ok(Term::new(2)));
        assert_eq!(store.entries(idx(3), idx(3)), Ok(vec![]));
        assert_eq!(
            store.term_at(idx(1)),
            Err(StorageError::Compacted { index: idx(1) })
        );
    }

    fn zero_index_keeps_its_documented_term_after_compaction<S: Storage>(mut store: S) {
        store_compacted_through_two(&mut store);
        assert_eq!(store.term_at(LogIndex::ZERO), Ok(Term::ZERO));
    }

    fn empty_append_writes_nothing_and_changes_nothing<S: Storage>(mut store: S) {
        store.append(&run(1, 2, 1)).unwrap();
        store.append(&[]).unwrap();
        assert_eq!(log_of(&store), run(1, 2, 1));
    }

    fn a_rejected_batch_leaves_the_log_whole<S: Storage>(mut store: S) {
        store.append(&run(1, 2, 2)).unwrap();
        let bad = [entry(3, 2), entry(4, 1)];
        assert_eq!(
            store.append(&bad),
            Err(StorageError::TermWentBack {
                index: idx(4),
                term: Term::new(1),
                previous: Term::new(2),
            })
        );
        assert_eq!(log_of(&store), run(1, 2, 2));
    }

    fn a_snapshot_matching_the_log_end_empties_the_log<S: Storage>(mut store: S) {
        store.append(&run(1, 3, 1)).unwrap();
        store.save_snapshot(snap(3, 1, b"all")).unwrap();
        assert_eq!(store.first_index(), Ok(idx(4)));
        assert_eq!(store.last_index(), Ok(idx(3)));
        store.append(&run(4, 5, 1)).unwrap();
        assert_eq!(log_of(&store), run(4, 5, 1));
    }

    both_backends!([
        empty_log_bounds_allow_an_empty_range,
        far_future_lookup_reports_the_requested_index,
        fully_compacted_log_keeps_its_snapshot_boundary,
        zero_index_keeps_its_documented_term_after_compaction,
        empty_append_writes_nothing_and_changes_nothing,
        a_rejected_batch_leaves_the_log_whole,
        a_snapshot_matching_the_log_end_empties_the_log,
    ]);
}

mod restart {
    use super::*;

    fn everything_survives_a_reopen<S: Storage + Reopen>(mut store: S) {
        store.save_hard_state(state(4, Some(2))).unwrap();
        store.append(&run(1, 3, 1)).unwrap();
        store.append(&run(4, 6, 2)).unwrap();
        store.truncate_from(idx(6)).unwrap();
        store.append(&run(6, 7, 4)).unwrap();
        store.kv_put(b"a", b"1").unwrap();
        store.kv_put(b"b", b"2").unwrap();
        store.kv_delete(b"a").unwrap();

        let store = store.reopen().unwrap();
        assert_eq!(store.hard_state().unwrap(), state(4, Some(2)));
        let mut want = run(1, 3, 1);
        want.extend(run(4, 5, 2));
        want.extend(run(6, 7, 4));
        assert_eq!(log_of(&store), want);
        assert_eq!(store.kv_pairs().unwrap(), [(b"b".to_vec(), b"2".to_vec())]);
    }

    fn a_snapshot_and_the_log_after_it_survive_a_reopen<S: Storage + Reopen>(mut store: S) {
        let snapshot = Snapshot {
            meta: SnapshotMeta {
                last_index: idx(3),
                last_term: Term::new(1),
            },
            data: b"state".to_vec(),
            members: vec![NodeId::new(1), NodeId::new(2), NodeId::new(4)],
        };
        store.append(&run(1, 5, 1)).unwrap();
        store.save_snapshot(snapshot.clone()).unwrap();
        store.append(&run(6, 6, 2)).unwrap();
        store
            .kv_replace(vec![(b"x".to_vec(), b"1".to_vec())])
            .unwrap();
        store.kv_put(b"y", b"2").unwrap();

        let mut store = store.reopen().unwrap();
        assert_eq!(store.snapshot().unwrap(), Some(snapshot));
        assert_eq!(store.first_index().unwrap(), idx(4));
        assert_eq!(store.term_at(idx(3)).unwrap(), Term::new(1));
        let mut want = run(4, 5, 1);
        want.extend(run(6, 6, 2));
        assert_eq!(log_of(&store), want);
        assert_eq!(
            store.kv_pairs().unwrap(),
            [
                (b"x".to_vec(), b"1".to_vec()),
                (b"y".to_vec(), b"2".to_vec())
            ]
        );
        // Truncating down to the snapshot boundary still works after a reopen.
        store.truncate_from(idx(4)).unwrap();
        let store = store.reopen().unwrap();
        assert_eq!(store.last_index().unwrap(), idx(3));
        assert!(log_of(&store).is_empty());
    }

    fn a_vote_is_durable_and_a_later_term_replaces_it<S: Storage + Reopen>(mut store: S) {
        store.save_hard_state(state(8, Some(2))).unwrap();
        let mut store = store.reopen().unwrap();
        assert_eq!(store.hard_state().unwrap(), state(8, Some(2)));
        store.save_hard_state(state(9, None)).unwrap();
        let store = store.reopen().unwrap();
        assert_eq!(store.hard_state().unwrap(), state(9, None));
    }

    fn reopening_over_and_over_changes_nothing<S: Storage + Reopen>(mut store: S) {
        store.save_hard_state(state(2, Some(1))).unwrap();
        store.append(&run(1, 4, 2)).unwrap();
        store.save_snapshot(snap(2, 2, b"s")).unwrap();
        store.kv_put(b"k", b"v").unwrap();
        for _ in 0..3 {
            store = store.reopen().unwrap();
            assert_eq!(store.hard_state().unwrap(), state(2, Some(1)));
            assert_eq!(log_of(&store), run(3, 4, 2));
            assert_eq!(store.snapshot().unwrap(), Some(snap(2, 2, b"s")));
            assert_eq!(store.kv_get(b"k").unwrap(), Some(b"v".to_vec()));
        }
    }

    fn rejected_writes_do_not_reach_the_next_run<S: Storage + Reopen>(mut store: S) {
        store.append(&run(1, 2, 2)).unwrap();
        assert!(store.append(&run(4, 4, 2)).is_err());
        assert!(store.append(&run(3, 3, 1)).is_err());
        assert!(store.truncate_from(idx(9)).is_err());
        assert!(store.save_snapshot(snap(0, 0, b"")).is_err());
        let store = store.reopen().unwrap();
        assert_eq!(log_of(&store), run(1, 2, 2));
        assert_eq!(store.snapshot().unwrap(), None);
    }

    fn a_snapshot_past_the_log_survives_a_reopen<S: Storage + Reopen>(mut store: S) {
        store.append(&run(1, 3, 1)).unwrap();
        store.save_snapshot(snap(10, 4, b"from leader")).unwrap();
        let mut store = store.reopen().unwrap();
        assert_eq!(store.first_index().unwrap(), idx(11));
        assert_eq!(store.term_at(idx(10)).unwrap(), Term::new(4));
        store.append(&run(11, 12, 4)).unwrap();
        let store = store.reopen().unwrap();
        assert_eq!(log_of(&store), run(11, 12, 4));
    }

    both_backends!([
        everything_survives_a_reopen,
        a_snapshot_and_the_log_after_it_survive_a_reopen,
        a_vote_is_durable_and_a_later_term_replaces_it,
        reopening_over_and_over_changes_nothing,
        rejected_writes_do_not_reach_the_next_run,
        a_snapshot_past_the_log_survives_a_reopen,
    ]);
}
