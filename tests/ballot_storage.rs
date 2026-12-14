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
                #[allow(dead_code)]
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

/// Cases that edit the journal file the way a crash or a bad disk would.
mod files {
    use super::*;

    const HEADER: usize = 32;

    fn journal(dir: &Path) -> PathBuf {
        dir.join("raftlog")
    }

    fn open(dir: &Path) -> Result<BedrockStorage<FileMedium>> {
        BedrockStorage::open(dir)
    }

    #[test]
    fn both_durability_modes_survive_a_clean_reopen() {
        for durability in [Durability::Fsync, Durability::Buffered] {
            let temp = TempDir::new("durability");
            {
                let mut store = BedrockStorage::open_with(temp.path(), durability).unwrap();
                store.save_hard_state(state(2, Some(1))).unwrap();
                store.append(&run(1, 3, 2)).unwrap();
            }
            let store = BedrockStorage::open_with(temp.path(), durability).unwrap();
            assert_eq!(store.hard_state().unwrap(), state(2, Some(1)));
            assert_eq!(log_of(&store), run(1, 3, 2));
        }
    }

    #[test]
    fn the_journal_is_one_file_named_raftlog() {
        let temp = TempDir::new("one-file");
        {
            let mut store = open(temp.path()).unwrap();
            store.append(&run(1, 1, 1)).unwrap();
        }
        let names: Vec<_> = fs::read_dir(temp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, ["raftlog"]);
        assert_eq!(&fs::read(journal(temp.path())).unwrap()[..8], b"BEDROCKR");
    }

    #[test]
    fn a_torn_last_record_is_dropped_at_every_cut_point() {
        let temp = TempDir::new("torn-setup");
        {
            let mut store = open(temp.path()).unwrap();
            store.append(&run(1, 2, 1)).unwrap();
        }
        let two = fs::read(journal(temp.path())).unwrap();
        {
            let mut store = open(temp.path()).unwrap();
            store.append(&run(3, 3, 1)).unwrap();
        }
        let three = fs::read(journal(temp.path())).unwrap();
        for cut in two.len() + 1..three.len() {
            let dir = TempDir::new("torn");
            fs::write(journal(dir.path()), &three[..cut]).unwrap();
            let mut store = open(dir.path()).unwrap();
            assert_eq!(log_of(&store), run(1, 2, 1), "cut at byte {cut}");
            assert_eq!(
                fs::metadata(journal(dir.path())).unwrap().len(),
                two.len() as u64,
                "the torn bytes are trimmed"
            );
            store.append(&run(3, 4, 2)).unwrap();
            drop(store);
            let store = open(dir.path()).unwrap();
            let mut want = run(1, 2, 1);
            want.extend(run(3, 4, 2));
            assert_eq!(log_of(&store), want);
        }
    }

    #[test]
    fn a_damaged_last_record_and_trailing_garbage_are_dropped() {
        let temp = TempDir::new("garbage");
        {
            let mut store = open(temp.path()).unwrap();
            store.append(&run(1, 1, 1)).unwrap();
            store.append(&run(2, 2, 1)).unwrap();
            store.append(&run(3, 3, 1)).unwrap();
        }
        let path = journal(temp.path());
        let mut bytes = fs::read(&path).unwrap();
        *bytes.last_mut().unwrap() ^= 0xff;
        fs::write(&path, &bytes).unwrap();
        let store = open(temp.path()).unwrap();
        assert_eq!(log_of(&store), run(1, 2, 1));
        drop(store);

        let mut bytes = fs::read(&path).unwrap();
        bytes.extend_from_slice(&[7, 0, 0, 0, 1, 2]);
        fs::write(&path, &bytes).unwrap();
        let store = open(temp.path()).unwrap();
        assert_eq!(log_of(&store), run(1, 2, 1));
    }

    #[test]
    fn damage_before_the_last_record_is_reported_not_repaired() {
        let temp = TempDir::new("damage");
        {
            let mut store = open(temp.path()).unwrap();
            for i in 1..=3 {
                store.append(&run(i, i, 1)).unwrap();
            }
        }
        let path = journal(temp.path());
        let mut bad = fs::read(&path).unwrap();
        bad[HEADER + 10] ^= 0xff;
        fs::write(&path, &bad).unwrap();
        match open(temp.path()) {
            Err(StorageError::Corrupt { offset, .. }) => assert_eq!(offset, HEADER as u64),
            other => panic!("expected corruption, got {:?}", other.map(|_| ())),
        }
        assert_eq!(fs::read(&path).unwrap(), bad, "nothing is rewritten");
    }

    #[test]
    fn a_log_that_skips_an_index_is_reported() {
        let temp = TempDir::new("gap");
        let path = journal(temp.path());
        let mut sizes = Vec::new();
        {
            let mut store = open(temp.path()).unwrap();
            for i in 1..=3 {
                store.append(&run(i, i, 1)).unwrap();
                sizes.push(fs::metadata(&path).unwrap().len() as usize);
            }
        }
        // Drop entry 2's record from the middle of the file.
        let bytes = fs::read(&path).unwrap();
        let mut gap = bytes[..sizes[0]].to_vec();
        gap.extend_from_slice(&bytes[sizes[1]..]);
        fs::write(&path, &gap).unwrap();
        match open(temp.path()) {
            Err(StorageError::Corrupt { offset, reason }) => {
                assert_eq!(offset, sizes[0] as u64);
                assert!(reason.contains("expected entry 2"), "{reason}");
            }
            other => panic!("expected corruption, got {:?}", other.map(|_| ())),
        }
    }

    #[test]
    fn a_leftover_temp_file_from_a_crashed_rewrite_is_removed() {
        let temp = TempDir::new("leftover");
        {
            let mut store = open(temp.path()).unwrap();
            store.append(&run(1, 5, 1)).unwrap();
            store.save_snapshot(snap(3, 1, b"s")).unwrap();
        }
        fs::write(temp.path().join("raftlog.tmp"), b"half written").unwrap();
        for _ in 0..2 {
            let store = open(temp.path()).unwrap();
            assert_eq!(store.snapshot().unwrap(), Some(snap(3, 1, b"s")));
            assert_eq!(store.first_index().unwrap(), idx(4));
            assert_eq!(log_of(&store), run(4, 5, 1));
            assert!(!temp.path().join("raftlog.tmp").exists());
        }
    }

    #[test]
    fn a_file_that_is_not_a_journal_is_reported() {
        let temp = TempDir::new("foreign");
        fs::write(
            journal(temp.path()),
            b"definitely not a journal, but long enough",
        )
        .unwrap();
        assert!(matches!(
            open(temp.path()),
            Err(StorageError::Corrupt { offset: 0, .. })
        ));
    }

    #[test]
    fn an_unknown_version_is_reported() {
        let temp = TempDir::new("version");
        {
            open(temp.path()).unwrap();
        }
        let path = journal(temp.path());
        let mut bytes = fs::read(&path).unwrap();
        bytes[8] = 9;
        fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            open(temp.path()),
            Err(StorageError::Corrupt { offset: 8, .. })
                | Err(StorageError::Corrupt { offset: 28, .. })
        ));
    }

    #[test]
    fn a_journal_cut_inside_its_header_starts_over() {
        let temp = TempDir::new("short-header");
        {
            open(temp.path()).unwrap();
        }
        let path = journal(temp.path());
        let bytes = fs::read(&path).unwrap();
        fs::write(&path, &bytes[..12]).unwrap();
        let mut store = open(temp.path()).unwrap();
        assert_eq!(store.last_index().unwrap(), LogIndex::ZERO);
        store.append(&run(1, 1, 1)).unwrap();
        assert_eq!(fs::read(&path).unwrap()[..HEADER], bytes[..HEADER]);
    }

    #[test]
    fn a_missing_directory_is_created() {
        let temp = TempDir::new("nested");
        let dir = temp.path().join("a").join("b");
        let mut store = open(&dir).unwrap();
        store.append(&run(1, 1, 1)).unwrap();
        assert!(journal(&dir).exists());
    }
}

/// Crash recovery on the in-memory medium, which keeps what was synced and
/// loses the rest.
mod crash {
    use super::*;

    type Mem = BedrockStorage<MemMedium>;

    #[derive(Debug, PartialEq, Eq)]
    struct Observed {
        hard_state: HardState,
        first: LogIndex,
        last: LogIndex,
        log: Vec<Entry>,
        snapshot: Option<Snapshot>,
        kv: Vec<(Vec<u8>, Vec<u8>)>,
    }

    fn observe<S: Storage>(store: &S) -> Observed {
        Observed {
            hard_state: store.hard_state().unwrap(),
            first: store.first_index().unwrap(),
            last: store.last_index().unwrap(),
            log: log_of(store),
            snapshot: store.snapshot().unwrap(),
            kv: store.kv_pairs().unwrap(),
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Hard(u64, Option<u64>),
        Append(u64, u64, u64),
        Truncate(u64),
        Snapshot(u64, u64, Vec<u64>),
        Put(&'static [u8], &'static [u8]),
        Delete(&'static [u8]),
        Replace(Vec<(&'static [u8], &'static [u8])>),
    }

    fn apply<S: Storage>(store: &mut S, op: &Op) -> Result<()> {
        match op {
            Op::Hard(term, vote) => store.save_hard_state(state(*term, *vote)),
            Op::Append(from, to, term) => store.append(&run(*from, *to, *term)),
            Op::Truncate(index) => store.truncate_from(idx(*index)),
            Op::Snapshot(index, term, members) => {
                let mut snapshot = snap(*index, *term, b"state");
                snapshot.members = members.iter().map(|id| NodeId::new(*id)).collect();
                store.save_snapshot(snapshot)
            }
            Op::Put(key, value) => store.kv_put(key, value),
            Op::Delete(key) => store.kv_delete(key),
            Op::Replace(pairs) => store.kv_replace(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_vec(), v.to_vec()))
                    .collect(),
            ),
        }
    }

    fn workload() -> Vec<Op> {
        vec![
            Op::Hard(1, None),
            Op::Append(1, 3, 1),
            Op::Hard(2, Some(1)),
            Op::Append(4, 6, 2),
            Op::Truncate(5),
            Op::Append(5, 7, 3),
            Op::Put(b"a", b"1"),
            Op::Put(b"b", b"2"),
            Op::Snapshot(4, 2, vec![1, 2, 3]),
            Op::Delete(b"a"),
            Op::Append(8, 9, 3),
            Op::Replace(vec![(b"x", b"9"), (b"y", b"8")]),
            Op::Hard(3, None),
            Op::Truncate(8),
        ]
    }

    fn open(medium: &MemMedium, durability: Durability) -> Mem {
        BedrockStorage::open_on(medium.clone(), durability).unwrap()
    }

    fn medium_with(bytes: &[u8]) -> MemMedium {
        let medium = MemMedium::new();
        medium.set_bytes(bytes.to_vec());
        medium
    }

    #[test]
    fn every_returned_call_survives_a_crash() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        let mut twin = BedrockStorage::in_memory();
        for op in workload() {
            apply(&mut store, &op).unwrap();
            apply(&mut twin, &op).unwrap();
            drop(store);
            medium.crash();
            store = open(&medium, Durability::Fsync);
            assert_eq!(observe(&store), observe(&twin), "after {op:?}");
        }
    }

    #[test]
    fn a_crash_at_any_byte_leaves_each_call_applied_or_not() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        for op in workload() {
            let before = medium.bytes();
            let observed_before = observe(&store);
            // What the journal holds if the crash hits right after the
            // record is written, before any rewrite.
            let probe_medium = medium_with(&before);
            let mut probe = open(&probe_medium, Durability::Fsync);
            probe_medium.set_fail_replace(true);
            apply(&mut probe, &op).unwrap();
            let written = probe_medium.bytes();
            drop(probe);

            apply(&mut store, &op).unwrap();
            let observed_after = observe(&store);
            assert!(written.starts_with(&before), "{op:?}");
            for cut in before.len()..written.len() {
                let recovered = open(&medium_with(&written[..cut]), Durability::Fsync);
                assert_eq!(observe(&recovered), observed_before, "{op:?} cut at {cut}");
            }
            let recovered = open(&medium_with(&written), Durability::Fsync);
            assert_eq!(observe(&recovered), observed_after, "{op:?} whole record");
            let recovered = open(&medium_with(&medium.bytes()), Durability::Fsync);
            assert_eq!(observe(&recovered), observed_after, "{op:?} after rewrite");
        }
    }

    #[test]
    fn a_failed_write_leaves_the_call_unapplied_and_the_store_usable() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        for op in workload() {
            let bytes = medium.bytes();
            let observed = observe(&store);
            medium.set_fail_writes(true);
            assert!(
                matches!(apply(&mut store, &op), Err(StorageError::Io { .. })),
                "{op:?}"
            );
            medium.set_fail_writes(false);
            assert_eq!(medium.bytes(), bytes, "{op:?}");
            assert_eq!(observe(&store), observed, "{op:?}");
            apply(&mut store, &op).unwrap();
        }
    }

    #[test]
    fn a_failed_sync_leaves_the_call_unapplied_after_a_crash() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        for op in workload() {
            let observed = observe(&store);
            medium.set_fail_syncs(true);
            assert!(
                matches!(apply(&mut store, &op), Err(StorageError::Io { .. })),
                "{op:?}"
            );
            medium.set_fail_syncs(false);
            assert_eq!(observe(&store), observed, "{op:?}");
            medium.crash();
            assert_eq!(
                observe(&open(&medium, Durability::Fsync)),
                observed,
                "{op:?}"
            );
            apply(&mut store, &op).unwrap();
        }
    }

    #[test]
    fn a_crash_between_a_snapshot_and_the_rewrite_is_finished_on_open() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        store.append(&run(1, 5, 1)).unwrap();
        let grown = medium.bytes().len();
        medium.set_fail_replace(true);
        store.save_snapshot(snap(3, 1, b"s")).unwrap();
        assert!(
            medium.bytes().len() > grown,
            "the old journal is still there"
        );
        drop(store);
        medium.crash();
        medium.set_fail_replace(false);

        let mut store = open(&medium, Durability::Fsync);
        assert_eq!(store.snapshot().unwrap(), Some(snap(3, 1, b"s")));
        assert_eq!(store.first_index().unwrap(), idx(4));
        assert_eq!(log_of(&store), run(4, 5, 1));
        store.store.compact().unwrap();
        assert!(medium.bytes().len() < grown);
        let store = open(&medium, Durability::Fsync);
        assert_eq!(log_of(&store), run(4, 5, 1));
    }

    #[test]
    fn buffered_writes_recover_to_a_whole_call_at_every_torn_length() {
        let ops = workload();
        let synced_after = 5;
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Buffered);
        let mut states = vec![observe(&store)];
        for (i, op) in ops.iter().enumerate() {
            apply(&mut store, op).unwrap();
            states.push(observe(&store));
            if i + 1 == synced_after {
                store.store.sync().unwrap();
            }
        }
        // The snapshot is the ninth call. Its journal rewrite syncs, so
        // everything up to it is durable, and the torn tail starts after it.
        let durable_calls = 9;
        let durable = medium.durable_bytes();
        let current = medium.bytes();
        assert!(current.starts_with(&durable));
        drop(store);

        let mut previous = durable_calls;
        for kept in 0..=(current.len() - durable.len()) {
            let torn = [&durable[..], &current[durable.len()..durable.len() + kept]].concat();
            let recovered = observe(&open(&medium_with(&torn), Durability::Buffered));
            let matched = states
                .iter()
                .position(|s| *s == recovered)
                .unwrap_or_else(|| panic!("kept {kept} bytes: not any whole-call state"));
            assert!(matched >= durable_calls, "kept {kept}: lost a synced call");
            assert!(matched >= previous, "kept {kept}: went back in time");
            previous = matched;
        }
        assert_eq!(previous, ops.len(), "the whole tail recovers");
    }

    #[test]
    fn a_torn_crash_on_the_medium_matches_the_byte_arithmetic() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Buffered);
        store.append(&run(1, 2, 1)).unwrap();
        store.store.sync().unwrap();
        let synced = medium.bytes().len();
        store.append(&run(3, 3, 1)).unwrap();
        drop(store);
        medium.crash_torn(5);
        assert_eq!(medium.bytes().len(), synced + 5);
        let store = open(&medium, Durability::Buffered);
        assert_eq!(store.last_index().unwrap(), idx(2));
        assert_eq!(medium.bytes().len(), synced);
    }

    #[test]
    fn a_log_longer_than_one_record_chunk_survives_compaction() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Buffered);
        for from in (1..=3000).step_by(500) {
            store.append(&run(from, from + 499, 1)).unwrap();
        }
        let big = Entry::new(
            idx(3001),
            Term::new(2),
            Command::Put {
                key: b"big".to_vec(),
                value: vec![7; 200_000],
            },
        );
        store.append(std::slice::from_ref(&big)).unwrap();
        store.store.compact().unwrap();
        drop(store);
        let store = open(&medium, Durability::Fsync);
        assert_eq!(store.last_index().unwrap(), idx(3001));
        assert_eq!(store.entries(idx(3001), idx(3002)).unwrap(), vec![big]);
        assert_eq!(store.entries(idx(1), idx(3001)).unwrap(), run(1, 3000, 1));
    }

    #[test]
    fn a_busy_journal_rewrites_itself_and_still_recovers() {
        let medium = MemMedium::new();
        let mut store = open(&medium, Durability::Fsync);
        store.store.set_compaction_threshold(Some(4096));
        let mut twin = BedrockStorage::in_memory();
        let mut longest = 0;
        for round in 0..600u32 {
            let key = format!("key{}", round % 7);
            store.kv_put(key.as_bytes(), &round.to_le_bytes()).unwrap();
            twin.kv_put(key.as_bytes(), &round.to_le_bytes()).unwrap();
            if round % 50 == 0 {
                let term = u64::from(round / 100) + 1;
                let next = store.last_index().unwrap().get() + 1;
                store.append(&run(next, next, term)).unwrap();
                twin.append(&run(next, next, term)).unwrap();
            }
            longest = longest.max(medium.bytes().len());
            if round % 97 == 0 {
                drop(store);
                medium.crash();
                store = open(&medium, Durability::Fsync);
                store.store.set_compaction_threshold(Some(4096));
                assert_eq!(observe(&store), observe(&twin), "round {round}");
            }
        }
        assert!(longest < 16_000, "the journal grew to {longest} bytes");
        assert_eq!(observe(&store), observe(&twin));
    }
}

/// A reference store with the plain semantics of Ballot's in-memory
/// backend, used to check Bedrock against random call sequences.
mod model {
    use super::*;
    use std::collections::BTreeMap;

    #[derive(Default)]
    pub struct Model {
        hard_state: HardState,
        log: Vec<Entry>,
        offset: u64,
        offset_term: Term,
        snapshot: Option<Snapshot>,
        kv: BTreeMap<Vec<u8>, Vec<u8>>,
    }

    impl Model {
        fn position(&self, index: LogIndex) -> usize {
            (index.get() - self.offset - 1) as usize
        }
    }

    impl Storage for Model {
        fn hard_state(&self) -> Result<HardState> {
            Ok(self.hard_state)
        }

        fn save_hard_state(&mut self, state: HardState) -> Result<()> {
            self.hard_state = state;
            Ok(())
        }

        fn first_index(&self) -> Result<LogIndex> {
            Ok(idx(self.offset + 1))
        }

        fn last_index(&self) -> Result<LogIndex> {
            Ok(idx(self.offset + self.log.len() as u64))
        }

        fn term_at(&self, index: LogIndex) -> Result<Term> {
            if index == LogIndex::ZERO {
                return Ok(Term::ZERO);
            }
            if index.get() < self.offset {
                return Err(StorageError::Compacted { index });
            }
            if index.get() == self.offset {
                return Ok(self.offset_term);
            }
            if index > self.last_index()? {
                return Err(StorageError::Unavailable { index });
            }
            Ok(self.log[self.position(index)].term)
        }

        fn entries(&self, from: LogIndex, to: LogIndex) -> Result<Vec<Entry>> {
            if from.get() <= self.offset {
                return Err(StorageError::Compacted { index: from });
            }
            let end = self.last_index()?.next();
            if to > end {
                return Err(StorageError::Unavailable { index: end });
            }
            if from >= to {
                return Ok(Vec::new());
            }
            Ok(self.log[self.position(from)..self.position(to)].to_vec())
        }

        fn append(&mut self, entries: &[Entry]) -> Result<()> {
            let mut expected = self.last_index()?.next();
            let mut previous = self.term_at(self.last_index()?)?;
            for entry in entries {
                if entry.index != expected {
                    return Err(StorageError::NotContiguous {
                        expected,
                        got: entry.index,
                    });
                }
                if entry.term < previous {
                    return Err(StorageError::TermWentBack {
                        index: entry.index,
                        term: entry.term,
                        previous,
                    });
                }
                expected = expected.next();
                previous = entry.term;
            }
            self.log.extend_from_slice(entries);
            Ok(())
        }

        fn truncate_from(&mut self, index: LogIndex) -> Result<()> {
            if index.get() <= self.offset {
                return Err(StorageError::Compacted { index });
            }
            let end = self.last_index()?.next();
            if index > end {
                return Err(StorageError::Unavailable { index });
            }
            let keep = self.position(index);
            self.log.truncate(keep);
            Ok(())
        }

        fn snapshot(&self) -> Result<Option<Snapshot>> {
            Ok(self.snapshot.clone())
        }

        fn save_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
            let meta = snapshot.meta;
            if meta.last_index.get() <= self.offset {
                return Err(StorageError::StaleSnapshot {
                    have: idx(self.offset),
                    got: meta.last_index,
                });
            }
            let matches = meta.last_index <= self.last_index()?
                && self.term_at(meta.last_index)? == meta.last_term;
            if matches {
                let covered = self.position(meta.last_index) + 1;
                self.log.drain(..covered);
            } else {
                self.log.clear();
            }
            self.offset = meta.last_index.get();
            self.offset_term = meta.last_term;
            self.snapshot = Some(snapshot);
            Ok(())
        }

        fn kv_get(&self, key: &[u8]) -> Result<Option<Vec<u8>>> {
            Ok(self.kv.get(key).cloned())
        }

        fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
            self.kv.insert(key.to_vec(), value.to_vec());
            Ok(())
        }

        fn kv_delete(&mut self, key: &[u8]) -> Result<()> {
            self.kv.remove(key);
            Ok(())
        }

        fn kv_pairs(&self) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
            Ok(self
                .kv
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect())
        }

        fn kv_replace(&mut self, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
            self.kv = pairs.into_iter().collect();
            Ok(())
        }
    }
}

/// Random call sequences against Bedrock and the reference, with restarts
/// and crashes in between. Every call must give the same answer on both.
mod random {
    use super::model::Model;
    use super::*;

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn same_view<A: Storage, B: Storage>(real: &A, model: &B, context: &str) {
        assert_eq!(real.hard_state(), model.hard_state(), "{context}");
        assert_eq!(real.first_index(), model.first_index(), "{context}");
        assert_eq!(real.last_index(), model.last_index(), "{context}");
        assert_eq!(real.snapshot(), model.snapshot(), "{context}");
        assert_eq!(real.kv_pairs(), model.kv_pairs(), "{context}");
        let first = model.first_index().unwrap();
        let end = model.last_index().unwrap().next();
        assert_eq!(
            real.entries(first, end),
            model.entries(first, end),
            "{context}"
        );
        assert_eq!(real.term_at(idx(0)), model.term_at(idx(0)), "{context}");
        assert_eq!(
            real.term_at(idx(first.get().saturating_sub(1))),
            model.term_at(idx(first.get().saturating_sub(1))),
            "{context}"
        );
    }

    /// Makes one random call on both stores. Returns the name of the call
    /// when it was a change the stores accepted.
    fn one_call(
        rng: &mut Rng,
        real: &mut BedrockStorage<MemMedium>,
        model: &mut Model,
        context: &str,
    ) -> Option<&'static str> {
        let first = model.first_index().unwrap().get();
        let last = model.last_index().unwrap().get();
        let last_term = model.term_at(idx(last)).unwrap().get();
        let key = [b'a' + rng.below(5) as u8];
        match rng.below(12) {
            0 => {
                let state = state(
                    rng.below(9),
                    [None, Some(1), Some(2)][rng.below(3) as usize],
                );
                let done = real.save_hard_state(state);
                assert_eq!(done, model.save_hard_state(state), "{context}");
            }
            1..=3 => {
                let count = 1 + rng.below(4);
                let start = match rng.below(10) {
                    0 => last + 2,
                    _ => last + 1,
                };
                let lower = if rng.below(10) == 0 { 1 } else { 0 };
                let term = (last_term + rng.below(2)).saturating_sub(lower);
                let entries = run(start, start + count - 1, term);
                let done = real.append(&entries);
                assert_eq!(done, model.append(&entries), "{context}");
                return done.is_ok().then_some("append");
            }
            4 | 5 => {
                let index = first.saturating_sub(1) + rng.below(last + 4 - first.min(last + 3));
                let done = real.truncate_from(idx(index));
                assert_eq!(
                    done,
                    model.truncate_from(idx(index)),
                    "{context} truncate {index}"
                );
                return done.is_ok().then_some("truncate");
            }
            6 => {
                let index = first + rng.below(last + 3 - first.min(last + 2));
                let known = model
                    .term_at(idx(index))
                    .map(|t| t.get())
                    .unwrap_or(last_term + 1);
                let term = if rng.below(5) == 0 { known + 1 } else { known };
                let mut snapshot = snap(index, term, b"data");
                snapshot.members = (0..rng.below(4)).map(NodeId::new).collect();
                let done = real.save_snapshot(snapshot.clone());
                assert_eq!(
                    done,
                    model.save_snapshot(snapshot),
                    "{context} snapshot {index}"
                );
                return done.is_ok().then_some("snapshot");
            }
            7 | 8 => {
                let value = rng.next().to_le_bytes();
                assert_eq!(
                    real.kv_put(&key, &value),
                    model.kv_put(&key, &value),
                    "{context}"
                );
            }
            9 => assert_eq!(real.kv_delete(&key), model.kv_delete(&key), "{context}"),
            10 => {
                let pairs: Vec<_> = (0..rng.below(4))
                    .map(|i| (vec![b'p', i as u8], rng.next().to_le_bytes().to_vec()))
                    .collect();
                assert_eq!(
                    real.kv_replace(pairs.clone()),
                    model.kv_replace(pairs),
                    "{context}"
                );
            }
            _ => {
                let from = idx(first + rng.below(last + 2 - first.min(last + 1)));
                let to = idx(from.get() + rng.below(5));
                assert_eq!(real.entries(from, to), model.entries(from, to), "{context}");
                assert_eq!(real.term_at(to), model.term_at(to), "{context}");
            }
        }
        None
    }

    #[test]
    fn bedrock_answers_like_the_reference_through_restarts_and_crashes() {
        let mut accepted = std::collections::BTreeMap::new();
        for seed in 1..=40u64 {
            let medium = MemMedium::new();
            let mut real = BedrockStorage::open_on(medium.clone(), Durability::Fsync).unwrap();
            real.store.set_compaction_threshold(Some(3000));
            let mut model = Model::default();
            let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            for step in 0..400 {
                let context = format!("seed {seed} step {step}");
                if let Some(call) = one_call(&mut rng, &mut real, &mut model, &context) {
                    *accepted.entry(call).or_insert(0) += 1;
                }
                match rng.below(25) {
                    0 => real = real.reopen().unwrap(),
                    1 => {
                        drop(real);
                        medium.crash();
                        real = BedrockStorage::open_on(medium.clone(), Durability::Fsync).unwrap();
                    }
                    2 => real.store.compact().unwrap(),
                    _ => {}
                }
                real.store.set_compaction_threshold(Some(3000));
                same_view(&real, &model, &context);
            }
        }
        for call in ["append", "truncate", "snapshot"] {
            assert!(
                accepted.get(call).copied().unwrap_or(0) >= 200,
                "{call}: {accepted:?}"
            );
        }
    }
}
