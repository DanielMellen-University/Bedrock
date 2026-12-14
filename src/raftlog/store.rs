//! The store itself: a journal on a [`Medium`] plus the in-memory view
//! replayed from it.

use std::path::Path;

use super::frame::{self, HEADER_LEN};
use super::medium::{FileMedium, Medium};
use super::record::Record;
use super::state::State;
use super::{HardState, LogEntry, RaftLogError, Result, Snapshot};
use crate::wal::LogIo;

/// How hard each write tries to reach the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Durability {
    /// Sync every write before the call returns. Survives power loss, so a
    /// node can send its reply as soon as a call succeeds.
    #[default]
    Fsync,
    /// Hand writes to the operating system without syncing. Survives the
    /// process crashing but not the machine losing power.
    Buffered,
}

/// A Raft node's durable log and state.
///
/// Every mutating call writes one checksummed record to the journal and, in
/// [`Durability::Fsync`] mode, syncs it before returning. Opening the store
/// replays the journal, so a call that returned is never lost and a call cut
/// short by a crash is never half applied.
pub struct RaftStore<M: Medium = FileMedium> {
    medium: M,
    io: M::Io,
    /// Byte length of the journal, header included.
    end: u64,
    state: State,
    durability: Durability,
    /// Journal length that triggers a check for dead space, if any.
    compaction_threshold: Option<u64>,
    /// The journal length at which that check runs next.
    next_check: u64,
}

/// Journal size at which a store first checks whether it is mostly dead
/// records. See [`RaftStore::set_compaction_threshold`].
pub const DEFAULT_COMPACTION_THRESHOLD: u64 = 1 << 20;

fn io_error(action: &'static str) -> impl FnOnce(std::io::Error) -> RaftLogError {
    move |error| RaftLogError::io(action, &error)
}

impl RaftStore<FileMedium> {
    /// Opens the store kept in `dir`, creating it when it is missing.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(dir, Durability::default())
    }

    /// Like [`RaftStore::open`] with a chosen [`Durability`].
    pub fn open_with(dir: impl AsRef<Path>, durability: Durability) -> Result<Self> {
        let medium = FileMedium::new(dir.as_ref()).map_err(io_error("create the directory"))?;
        Self::open_medium(medium, durability)
    }
}

impl<M: Medium> RaftStore<M> {
    /// Opens the store on any [`Medium`], replaying the journal.
    ///
    /// A torn last record, which is what a crash leaves, is cut off. Damage
    /// a crash can't cause is reported as [`RaftLogError::Corrupt`] and
    /// nothing is rewritten.
    pub fn open_medium(mut medium: M, durability: Durability) -> Result<Self> {
        let mut io = medium
            .open_journal()
            .map_err(io_error("open the journal"))?;
        let size = io.size().map_err(io_error("read the journal"))?;
        let mut bytes = vec![0; size as usize];
        io.read_at(0, &mut bytes)
            .map_err(io_error("read the journal"))?;

        if size < HEADER_LEN as u64 {
            if !frame::is_header_prefix(&bytes) {
                return Err(RaftLogError::corrupt(0, "not a raft log journal"));
            }
            io.set_len(0).map_err(io_error("start the journal"))?;
            io.write_at(0, &frame::header())
                .map_err(io_error("start the journal"))?;
            io.sync().map_err(io_error("start the journal"))?;
            return Ok(RaftStore {
                medium,
                io,
                end: HEADER_LEN as u64,
                state: State::default(),
                durability,
                compaction_threshold: Some(DEFAULT_COMPACTION_THRESHOLD),
                next_check: DEFAULT_COMPACTION_THRESHOLD,
            });
        }

        frame::check_header(&bytes[..HEADER_LEN])?;
        let body = &bytes[HEADER_LEN..];
        let found = frame::scan(body, HEADER_LEN as u64)?;
        let mut state = State::default();
        let mut offset = HEADER_LEN as u64;
        for payload in &found.payloads {
            let record = Record::decode(payload)
                .ok_or_else(|| RaftLogError::corrupt(offset, "unreadable record"))?;
            state
                .replay(&record)
                .map_err(|error| RaftLogError::corrupt(offset, error.to_string()))?;
            offset += (payload.len() + 8) as u64;
        }
        let end = HEADER_LEN as u64 + found.valid_len as u64;
        if end < size {
            io.set_len(end).map_err(io_error("trim the journal"))?;
            io.sync().map_err(io_error("trim the journal"))?;
        }
        Ok(RaftStore {
            medium,
            io,
            end,
            state,
            durability,
            compaction_threshold: Some(DEFAULT_COMPACTION_THRESHOLD),
            next_check: DEFAULT_COMPACTION_THRESHOLD,
        })
    }

    /// The durability this store was opened with.
    pub fn durability(&self) -> Durability {
        self.durability
    }

    /// Makes every earlier write durable. Calls are already durable in
    /// [`Durability::Fsync`] mode, so this is for [`Durability::Buffered`]
    /// stores that batch several writes before one sync.
    pub fn sync(&mut self) -> Result<()> {
        self.io.sync().map_err(io_error("sync the journal"))
    }

    /// Byte length of the journal, header included.
    pub fn journal_len(&self) -> u64 {
        self.end
    }

    /// Rewrites the journal as the shortest list of records that rebuilds
    /// the current state, dropping everything superseded: old terms and
    /// votes, truncated entries, compacted entries and overwritten keys.
    ///
    /// The new journal replaces the old one in one step, so a crash leaves
    /// one or the other. If the replacement fails the store keeps working on
    /// the old journal.
    pub fn compact(&mut self) -> Result<()> {
        let bytes = self.live_journal()?;
        self.install(&bytes)
    }

    /// The journal bytes that rebuild the current state and nothing else.
    fn live_journal(&self) -> Result<Vec<u8>> {
        let mut bytes = frame::header().to_vec();
        for record in self.state.records() {
            bytes.extend_from_slice(&frame::encode_frame(&record.encode())?);
        }
        Ok(bytes)
    }

    fn install(&mut self, bytes: &[u8]) -> Result<()> {
        let io = self
            .medium
            .replace_journal(bytes)
            .map_err(io_error("replace the journal"))?;
        self.io = io;
        self.end = bytes.len() as u64;
        Ok(())
    }

    /// The journal length at which the store starts checking for dead
    /// space, or `None` when it never rewrites on its own.
    pub fn compaction_threshold(&self) -> Option<u64> {
        self.compaction_threshold
    }

    /// Sets when the store rewrites its own journal. Once the journal passes
    /// `threshold` bytes the store works out how big a fresh journal would
    /// be, and rewrites when the live data is under half of the current
    /// size. The next check waits until the journal has doubled, so the cost
    /// of checking stays small next to the writes. `None` turns it off;
    /// snapshots and [`RaftStore::compact`] still rewrite.
    pub fn set_compaction_threshold(&mut self, threshold: Option<u64>) {
        self.compaction_threshold = threshold;
        self.next_check = threshold.unwrap_or(u64::MAX);
    }

    fn compact_if_mostly_dead(&mut self) {
        let Some(threshold) = self.compaction_threshold else {
            return;
        };
        if self.end < self.next_check {
            return;
        }
        if let Ok(live) = self.live_journal()
            && (live.len() as u64) * 2 < self.end
        {
            // A failed install leaves the old journal whole, so carry on.
            let _ = self.install(&live);
        }
        self.next_check = threshold.max(self.end.saturating_mul(2));
    }

    /// Checks `record`, writes it to the journal and applies it.
    fn commit(&mut self, record: Record) -> Result<()> {
        self.state.check(&record)?;
        let frame = frame::encode_frame(&record.encode())?;
        let written = self
            .io
            .write_at(self.end, &frame)
            .and_then(|()| match self.durability {
                Durability::Fsync => self.io.sync(),
                Durability::Buffered => Ok(()),
            });
        if let Err(error) = written {
            let _ = self.io.set_len(self.end);
            return Err(RaftLogError::io("write the journal", &error));
        }
        self.end += frame.len() as u64;
        self.state.apply(&record);
        self.compact_if_mostly_dead();
        Ok(())
    }

    /// Returns the saved term and vote. A fresh store returns term zero and no vote.
    pub fn hard_state(&self) -> HardState {
        self.state.hard_state()
    }

    /// Saves the term and vote, replacing what was there.
    pub fn save_hard_state(&mut self, state: HardState) -> Result<()> {
        if state == self.state.hard_state() {
            return Ok(());
        }
        self.commit(Record::HardState(state))
    }

    /// Index of the first entry still in the log. When the log is empty this
    /// is one past [`RaftStore::last_index`].
    pub fn first_index(&self) -> u64 {
        self.state.first_index()
    }

    /// Index of the last entry in the log, or zero when there are none.
    pub fn last_index(&self) -> u64 {
        self.state.last_index()
    }

    /// Returns the term of the entry at `index`. Index zero has term zero,
    /// and the last index covered by the snapshot has the snapshot's term.
    pub fn term_at(&self, index: u64) -> Result<u64> {
        self.state.term_at(index)
    }

    /// Returns the entries from `from` up to but not including `to`.
    pub fn entries(&self, from: u64, to: u64) -> Result<Vec<LogEntry>> {
        self.state.entries(from, to)
    }

    /// Returns the latest saved snapshot, if there is one.
    pub fn snapshot(&self) -> Option<Snapshot> {
        self.state.snapshot()
    }

    /// Returns the value stored for `key`.
    pub fn kv_get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.state.kv_get(key)
    }

    /// Returns every key and value, sorted by key.
    pub fn kv_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.state.kv_pairs()
    }

    /// Adds entries to the end of the log in one atomic step. The first one
    /// must sit right after the current last entry and the rest must follow
    /// in order, with terms that never go down.
    pub fn append(&mut self, entries: &[LogEntry]) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        self.commit(Record::Append(entries.to_vec()))
    }

    /// Saves a snapshot and drops the log entries it covers. If the log has
    /// the snapshot's last entry with the same term, the entries after it
    /// stay. Otherwise the log no longer agrees with the snapshot and is
    /// cleared. A snapshot must reach past the one already saved.
    ///
    /// The journal is rewritten right after, so the compacted entries stop
    /// taking space. If that rewrite fails the snapshot is still saved and
    /// the old journal stays in use; call [`RaftStore::compact`] to retry.
    pub fn save_snapshot(&mut self, snapshot: Snapshot) -> Result<()> {
        self.commit(Record::Snapshot(snapshot))?;
        let _ = self.compact();
        Ok(())
    }

    /// Sets `key` to `value`.
    pub fn kv_put(&mut self, key: &[u8], value: &[u8]) -> Result<()> {
        self.commit(Record::KvPut {
            key: key.to_vec(),
            value: value.to_vec(),
        })
    }

    /// Removes `key`. Removing a missing key is fine and writes nothing.
    pub fn kv_delete(&mut self, key: &[u8]) -> Result<()> {
        if self.state.kv_get(key).is_none() {
            return Ok(());
        }
        self.commit(Record::KvDelete { key: key.to_vec() })
    }

    /// Replaces all key-value data with `pairs` in one atomic step. When a
    /// key repeats, the last value wins.
    pub fn kv_replace(&mut self, pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Result<()> {
        self.commit(Record::KvReplace(pairs))
    }

    /// Removes the entry at `index` and everything after it. A follower does
    /// this when its log disagrees with the leader's. Entries inside the
    /// snapshot can't be removed. Truncating just past the end does nothing.
    pub fn truncate_from(&mut self, index: u64) -> Result<()> {
        self.state.check_truncate(index)?;
        if index > self.state.last_index() {
            return Ok(());
        }
        self.commit(Record::TruncateFrom(index))
    }
}

#[cfg(test)]
mod tests {
    use super::super::MemMedium;
    use super::super::state::tests::run;
    use super::*;

    fn open(medium: &MemMedium) -> RaftStore<MemMedium> {
        RaftStore::open_medium(medium.clone(), Durability::Fsync).unwrap()
    }

    #[test]
    fn a_fresh_store_is_empty_and_writes_a_header() {
        let medium = MemMedium::new();
        let store = open(&medium);
        assert_eq!(store.hard_state(), HardState::default());
        assert_eq!((store.first_index(), store.last_index()), (1, 0));
        assert_eq!(store.journal_len(), HEADER_LEN as u64);
        assert_eq!(medium.durable_bytes().len(), HEADER_LEN);
    }

    #[test]
    fn hard_state_and_entries_survive_a_reopen() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        let state = HardState {
            term: 3,
            voted_for: Some(2),
        };
        store.save_hard_state(state).unwrap();
        store.append(&run(1, 3, 1)).unwrap();
        store.append(&run(4, 5, 3)).unwrap();
        drop(store);
        let store = open(&medium);
        assert_eq!(store.hard_state(), state);
        assert_eq!(store.last_index(), 5);
        let mut want = run(2, 3, 1);
        want.extend(run(4, 4, 3));
        assert_eq!(store.entries(2, 5).unwrap(), want);
    }

    #[test]
    fn truncation_survives_a_reopen_and_new_entries_replace_the_tail() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 5, 1)).unwrap();
        store.truncate_from(3).unwrap();
        store.append(&run(3, 4, 2)).unwrap();
        drop(store);
        let store = open(&medium);
        let mut want = run(1, 2, 1);
        want.extend(run(3, 4, 2));
        assert_eq!(store.entries(1, 5).unwrap(), want);
    }

    #[test]
    fn truncating_past_the_end_writes_nothing_and_beyond_it_fails() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 1)).unwrap();
        let before = medium.bytes();
        store.truncate_from(3).unwrap();
        assert_eq!(medium.bytes(), before);
        assert_eq!(
            store.truncate_from(4),
            Err(RaftLogError::Unavailable { index: 4 })
        );
        assert_eq!(
            store.truncate_from(0),
            Err(RaftLogError::Compacted { index: 0 })
        );
    }

    fn snap(last_index: u64, last_term: u64, members: Vec<u64>) -> Snapshot {
        Snapshot {
            meta: super::super::SnapshotMeta {
                last_index,
                last_term,
            },
            data: format!("state at {last_index}").into_bytes(),
            members,
        }
    }

    #[test]
    fn a_snapshot_and_the_entries_after_it_survive_a_reopen() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 5, 1)).unwrap();
        store.save_snapshot(snap(3, 1, vec![1, 2, 4])).unwrap();
        store.append(&run(6, 6, 2)).unwrap();
        drop(store);
        let mut store = open(&medium);
        assert_eq!(store.snapshot(), Some(snap(3, 1, vec![1, 2, 4])));
        assert_eq!((store.first_index(), store.last_index()), (4, 6));
        assert_eq!(store.term_at(3), Ok(1));
        assert_eq!(store.term_at(2), Err(RaftLogError::Compacted { index: 2 }));
        store.truncate_from(4).unwrap();
        assert_eq!(open(&medium).last_index(), 3);
    }

    #[test]
    fn a_stale_snapshot_is_rejected_without_writing() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 5, 1)).unwrap();
        store.save_snapshot(snap(4, 1, vec![])).unwrap();
        let before = medium.bytes();
        assert_eq!(
            store.save_snapshot(snap(4, 1, vec![])),
            Err(RaftLogError::StaleSnapshot { have: 4, got: 4 })
        );
        assert_eq!(medium.bytes(), before);
    }

    #[test]
    fn key_values_survive_a_reopen() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.kv_put(b"a", b"1").unwrap();
        store.kv_put(b"b", b"2").unwrap();
        store.kv_delete(b"a").unwrap();
        store.kv_put(b"c", b"3").unwrap();
        drop(store);
        let mut store = open(&medium);
        assert_eq!(
            store.kv_pairs(),
            [
                (b"b".to_vec(), b"2".to_vec()),
                (b"c".to_vec(), b"3".to_vec())
            ]
        );
        store
            .kv_replace(vec![(b"x".to_vec(), b"9".to_vec())])
            .unwrap();
        drop(store);
        let store = open(&medium);
        assert_eq!(store.kv_pairs(), [(b"x".to_vec(), b"9".to_vec())]);
        assert_eq!(store.kv_get(b"b"), None);
    }

    #[test]
    fn deleting_a_missing_key_writes_nothing() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        let before = medium.bytes();
        store.kv_delete(b"missing").unwrap();
        assert_eq!(medium.bytes(), before);
    }

    fn busy_store(medium: &MemMedium) -> RaftStore<MemMedium> {
        let mut store = open(medium);
        store
            .save_hard_state(HardState {
                term: 1,
                voted_for: None,
            })
            .unwrap();
        store
            .save_hard_state(HardState {
                term: 2,
                voted_for: Some(3),
            })
            .unwrap();
        store.append(&run(1, 6, 1)).unwrap();
        store.truncate_from(5).unwrap();
        store.append(&run(5, 8, 2)).unwrap();
        for round in 0..20u8 {
            store.kv_put(b"counter", &[round]).unwrap();
        }
        store.kv_put(b"gone", b"x").unwrap();
        store.kv_delete(b"gone").unwrap();
        store
    }

    #[test]
    fn compaction_shrinks_the_journal_and_keeps_every_answer() {
        let medium = MemMedium::new();
        let mut store = busy_store(&medium);
        let before = store.journal_len();
        let log = store.entries(1, 9).unwrap();
        store.compact().unwrap();
        assert!(
            store.journal_len() < before,
            "{} !< {before}",
            store.journal_len()
        );
        assert_eq!(store.journal_len(), medium.bytes().len() as u64);
        assert_eq!(store.entries(1, 9).unwrap(), log);
        store.save_snapshot(snap(3, 1, vec![1, 2])).unwrap();
        drop(store);
        let store = open(&medium);
        assert_eq!(
            store.hard_state(),
            HardState {
                term: 2,
                voted_for: Some(3)
            }
        );
        assert_eq!(store.entries(4, 9).unwrap(), log[3..].to_vec());
        assert_eq!(store.snapshot(), Some(snap(3, 1, vec![1, 2])));
        assert_eq!(store.kv_pairs(), [(b"counter".to_vec(), vec![19])]);
    }

    #[test]
    fn a_compacted_store_keeps_accepting_writes() {
        let medium = MemMedium::new();
        let mut store = busy_store(&medium);
        store.compact().unwrap();
        store.append(&run(9, 9, 2)).unwrap();
        store.kv_put(b"after", b"1").unwrap();
        drop(store);
        let store = open(&medium);
        assert_eq!(store.last_index(), 9);
        assert_eq!(store.kv_get(b"after"), Some(b"1".to_vec()));
    }

    #[test]
    fn a_failed_replacement_keeps_the_old_journal_in_use() {
        let medium = MemMedium::new();
        let mut store = busy_store(&medium);
        let before = medium.bytes();
        medium.set_fail_replace(true);
        assert!(matches!(store.compact(), Err(RaftLogError::Io { .. })));
        assert_eq!(medium.bytes(), before);
        medium.set_fail_replace(false);
        store.append(&run(9, 9, 2)).unwrap();
        assert_eq!(open(&medium).last_index(), 9);
    }

    #[test]
    fn an_empty_store_compacts_to_just_the_header() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.compact().unwrap();
        assert_eq!(store.journal_len(), HEADER_LEN as u64);
    }

    #[test]
    fn saving_a_snapshot_rewrites_the_journal_without_the_covered_entries() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 40, 1)).unwrap();
        let before = store.journal_len();
        store.save_snapshot(snap(38, 1, vec![])).unwrap();
        assert!(store.journal_len() < before);
        assert_eq!(store.journal_len(), medium.bytes().len() as u64);
        assert_eq!(store.entries(39, 41).unwrap(), run(39, 40, 1));
        assert_eq!(open(&medium).entries(39, 41).unwrap(), run(39, 40, 1));
    }

    #[test]
    fn a_snapshot_survives_when_the_rewrite_fails() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 5, 1)).unwrap();
        medium.set_fail_replace(true);
        store.save_snapshot(snap(3, 1, vec![])).unwrap();
        assert_eq!(store.first_index(), 4);
        drop(store);
        assert_eq!(open(&medium).first_index(), 4);
    }

    #[test]
    fn a_journal_full_of_dead_records_rewrites_itself() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.set_compaction_threshold(Some(2000));
        for round in 0..400u32 {
            store.kv_put(b"counter", &round.to_le_bytes()).unwrap();
        }
        assert!(store.journal_len() < 4000, "{}", store.journal_len());
        assert_eq!(
            store.kv_get(b"counter"),
            Some(399u32.to_le_bytes().to_vec())
        );
        assert_eq!(
            open(&medium).kv_get(b"counter"),
            Some(399u32.to_le_bytes().to_vec())
        );
    }

    #[test]
    fn live_data_is_not_rewritten_over_and_over() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.set_compaction_threshold(Some(500));
        store.append(&run(1, 100, 1)).unwrap();
        let len = store.journal_len();
        store.append(&run(101, 101, 1)).unwrap();
        assert!(store.journal_len() > len);
        assert_eq!(store.last_index(), 101);
    }

    #[test]
    fn turning_the_threshold_off_stops_rewrites() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        assert_eq!(
            store.compaction_threshold(),
            Some(DEFAULT_COMPACTION_THRESHOLD)
        );
        store.set_compaction_threshold(None);
        for round in 0..200u32 {
            store.kv_put(b"k", &round.to_le_bytes()).unwrap();
        }
        assert!(store.journal_len() > 200 * 20);
    }

    #[test]
    fn a_synced_write_survives_a_crash() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 1)).unwrap();
        drop(store);
        medium.crash();
        assert_eq!(open(&medium).last_index(), 2);
    }

    #[test]
    fn a_buffered_write_is_lost_in_a_crash() {
        let medium = MemMedium::new();
        let mut store = RaftStore::open_medium(medium.clone(), Durability::Buffered).unwrap();
        store.append(&run(1, 2, 1)).unwrap();
        drop(store);
        medium.crash();
        assert_eq!(open(&medium).last_index(), 0);
    }

    #[test]
    fn syncing_makes_buffered_writes_survive_a_crash() {
        let medium = MemMedium::new();
        let mut store = RaftStore::open_medium(medium.clone(), Durability::Buffered).unwrap();
        store.append(&run(1, 2, 1)).unwrap();
        store.sync().unwrap();
        store.append(&run(3, 3, 1)).unwrap();
        drop(store);
        medium.crash();
        assert_eq!(open(&medium).last_index(), 2);
    }

    #[test]
    fn a_failed_sync_is_reported_and_rolled_back() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 1)).unwrap();
        medium.set_fail_syncs(true);
        assert!(store.append(&run(3, 3, 1)).is_err());
        assert_eq!(store.last_index(), 2);
        assert!(store.sync().is_err());
        medium.set_fail_syncs(false);
        medium.crash();
        assert_eq!(open(&medium).last_index(), 2);
    }

    #[test]
    fn rejected_writes_leave_the_journal_alone() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 2)).unwrap();
        let before = medium.bytes();
        assert!(store.append(&run(4, 4, 2)).is_err());
        assert!(store.append(&run(3, 3, 1)).is_err());
        assert_eq!(medium.bytes(), before);
    }

    #[test]
    fn a_failed_write_is_rolled_back() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 1)).unwrap();
        let before = medium.bytes();
        medium.set_fail_writes(true);
        let err = store.append(&run(3, 3, 1)).unwrap_err();
        assert!(matches!(err, RaftLogError::Io { .. }), "{err}");
        assert_eq!(medium.bytes(), before);
        assert_eq!(store.last_index(), 2);
        medium.set_fail_writes(false);
        store.append(&run(3, 3, 1)).unwrap();
        assert_eq!(open(&medium).last_index(), 3);
    }

    #[test]
    fn a_torn_last_record_is_cut_off_at_every_length() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 2, 1)).unwrap();
        let two = medium.bytes();
        store.append(&run(3, 3, 1)).unwrap();
        let three = medium.bytes();
        drop(store);
        for cut in two.len() + 1..three.len() {
            let torn = MemMedium::new();
            torn.set_bytes(three[..cut].to_vec());
            let mut store = open(&torn);
            assert_eq!(store.last_index(), 2, "cut at {cut}");
            assert_eq!(torn.bytes(), two, "trimmed at {cut}");
            store.append(&run(3, 4, 2)).unwrap();
            assert_eq!(open(&torn).last_index(), 4);
        }
    }

    #[test]
    fn damage_before_the_last_record_is_reported_not_repaired() {
        let medium = MemMedium::new();
        let mut store = open(&medium);
        store.append(&run(1, 1, 1)).unwrap();
        store.append(&run(2, 2, 1)).unwrap();
        drop(store);
        let mut bytes = medium.bytes();
        bytes[HEADER_LEN + 10] ^= 0xff;
        medium.set_bytes(bytes.clone());
        let err = RaftStore::open_medium(medium.clone(), Durability::Fsync)
            .err()
            .unwrap();
        assert!(matches!(err, RaftLogError::Corrupt { offset, .. } if offset == HEADER_LEN as u64));
        assert_eq!(medium.bytes(), bytes);
    }

    #[test]
    fn a_foreign_file_is_not_a_journal() {
        let medium = MemMedium::new();
        medium.set_bytes(b"this is not a journal at all, sorry".to_vec());
        assert!(matches!(
            RaftStore::open_medium(medium.clone(), Durability::Fsync).err(),
            Some(RaftLogError::Corrupt { .. })
        ));
    }

    #[test]
    fn a_crash_while_creating_the_journal_starts_over() {
        let medium = MemMedium::new();
        medium.set_bytes(frame::header()[..10].to_vec());
        let store = open(&medium);
        assert_eq!(store.last_index(), 0);
        assert_eq!(medium.bytes().len(), HEADER_LEN);
    }
}
