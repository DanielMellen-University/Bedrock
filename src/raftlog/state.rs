//! The in-memory view of the store.
//!
//! The journal is the source of truth. This is what replaying it builds and
//! what every read is served from. Each change has a `check` that fails
//! without touching anything and an `apply` that can't fail, so the store
//! can check a change, write it to the journal and only then apply it.

use std::collections::BTreeMap;

use super::record::Record;
use super::{HardState, LogEntry, RaftLogError, Result, Snapshot};

/// Most entries one rebuilt `Append` record carries, so no record gets huge.
const APPEND_CHUNK: usize = 1024;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct State {
    hard_state: HardState,
    /// Entries in order. `log[0]` is at index `offset + 1`.
    log: Vec<LogEntry>,
    /// Index of the last entry folded away before `log[0]`.
    offset: u64,
    /// Term of the entry at `offset`.
    offset_term: u64,
    snapshot: Option<Snapshot>,
    kv: BTreeMap<Vec<u8>, Vec<u8>>,
}

impl State {
    /// Fails without changing anything when `record` can't be applied now.
    pub fn check(&self, record: &Record) -> Result<()> {
        match record {
            Record::HardState(_)
            | Record::KvPut { .. }
            | Record::KvDelete { .. }
            | Record::KvReplace(_) => Ok(()),
            Record::Append(entries) => self.check_append(entries),
            Record::TruncateFrom(index) => self.check_truncate(*index),
            Record::Snapshot(snapshot) => self.check_snapshot(snapshot),
        }
    }

    /// Applies a record that `check` accepted.
    pub fn apply(&mut self, record: &Record) {
        match record {
            Record::HardState(state) => self.set_hard_state(*state),
            Record::Append(entries) => self.apply_append(entries),
            Record::TruncateFrom(index) => self.apply_truncate(*index),
            Record::Snapshot(snapshot) => self.apply_snapshot(snapshot.clone()),
            Record::KvPut { key, value } => self.apply_kv_put(key, value),
            Record::KvDelete { key } => self.apply_kv_delete(key),
            Record::KvReplace(pairs) => self.apply_kv_replace(pairs),
        }
    }

    /// Checks and applies one record read back from the journal.
    pub fn replay(&mut self, record: &Record) -> Result<()> {
        self.check(record)?;
        self.apply(record);
        Ok(())
    }

    /// The shortest list of records that rebuilds this state from nothing.
    pub fn records(&self) -> Vec<Record> {
        let mut records = Vec::new();
        if self.hard_state != HardState::default() {
            records.push(Record::HardState(self.hard_state));
        }
        if let Some(snapshot) = &self.snapshot {
            records.push(Record::Snapshot(snapshot.clone()));
        }
        for chunk in self.log.chunks(APPEND_CHUNK) {
            records.push(Record::Append(chunk.to_vec()));
        }
        if !self.kv.is_empty() {
            records.push(Record::KvReplace(self.kv_pairs()));
        }
        records
    }

    pub fn hard_state(&self) -> HardState {
        self.hard_state
    }

    pub fn set_hard_state(&mut self, state: HardState) {
        self.hard_state = state;
    }

    pub fn first_index(&self) -> u64 {
        self.offset + 1
    }

    pub fn last_index(&self) -> u64 {
        self.offset + self.log.len() as u64
    }

    fn position(&self, index: u64) -> usize {
        (index - self.offset - 1) as usize
    }

    pub fn term_at(&self, index: u64) -> Result<u64> {
        if index == 0 {
            return Ok(0);
        }
        if index < self.offset {
            return Err(RaftLogError::Compacted { index });
        }
        if index == self.offset {
            return Ok(self.offset_term);
        }
        if index > self.last_index() {
            return Err(RaftLogError::Unavailable { index });
        }
        Ok(self.log[self.position(index)].term)
    }

    /// Entries from `from` up to but not including `to`.
    pub fn entries(&self, from: u64, to: u64) -> Result<Vec<LogEntry>> {
        if from <= self.offset {
            return Err(RaftLogError::Compacted { index: from });
        }
        let end = self.last_index() + 1;
        if to > end {
            return Err(RaftLogError::Unavailable { index: end });
        }
        if from >= to {
            return Ok(Vec::new());
        }
        Ok(self.log[self.position(from)..self.position(to)].to_vec())
    }

    pub fn check_append(&self, entries: &[LogEntry]) -> Result<()> {
        let mut previous = self.term_at(self.last_index())?;
        for (expected, entry) in (self.last_index() + 1..).zip(entries) {
            if entry.index != expected {
                return Err(RaftLogError::NotContiguous {
                    expected,
                    got: entry.index,
                });
            }
            if entry.term < previous {
                return Err(RaftLogError::TermWentBack {
                    index: entry.index,
                    term: entry.term,
                    previous,
                });
            }
            previous = entry.term;
        }
        Ok(())
    }

    pub fn apply_append(&mut self, entries: &[LogEntry]) {
        self.log.extend_from_slice(entries);
    }

    pub fn check_truncate(&self, index: u64) -> Result<()> {
        if index <= self.offset {
            return Err(RaftLogError::Compacted { index });
        }
        if index > self.last_index() + 1 {
            return Err(RaftLogError::Unavailable { index });
        }
        Ok(())
    }

    pub fn apply_truncate(&mut self, index: u64) {
        let keep = self.position(index);
        self.log.truncate(keep);
    }

    pub fn kv_get(&self, key: &[u8]) -> Option<Vec<u8>> {
        self.kv.get(key).cloned()
    }

    pub fn kv_pairs(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.kv
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn apply_kv_put(&mut self, key: &[u8], value: &[u8]) {
        self.kv.insert(key.to_vec(), value.to_vec());
    }

    pub fn apply_kv_delete(&mut self, key: &[u8]) {
        self.kv.remove(key);
    }

    pub fn apply_kv_replace(&mut self, pairs: &[(Vec<u8>, Vec<u8>)]) {
        self.kv = pairs.iter().cloned().collect();
    }

    pub fn snapshot(&self) -> Option<Snapshot> {
        self.snapshot.clone()
    }

    pub fn check_snapshot(&self, snapshot: &Snapshot) -> Result<()> {
        if snapshot.meta.last_index <= self.offset {
            return Err(RaftLogError::StaleSnapshot {
                have: self.offset,
                got: snapshot.meta.last_index,
            });
        }
        Ok(())
    }

    /// Drops the entries the snapshot covers. When the log has the
    /// snapshot's last entry with the same term the entries after it stay.
    /// Otherwise the log disagrees with the snapshot and is cleared.
    pub fn apply_snapshot(&mut self, snapshot: Snapshot) {
        let meta = snapshot.meta;
        let matches = meta.last_index <= self.last_index()
            && self.term_at(meta.last_index) == Ok(meta.last_term);
        if matches {
            let covered = self.position(meta.last_index) + 1;
            self.log.drain(..covered);
        } else {
            self.log.clear();
        }
        self.offset = meta.last_index;
        self.offset_term = meta.last_term;
        self.snapshot = Some(snapshot);
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::raftlog::SnapshotMeta;

    pub fn run(from: u64, to: u64, term: u64) -> Vec<LogEntry> {
        (from..=to)
            .map(|i| LogEntry::new(i, term, format!("e{i}").into_bytes()))
            .collect()
    }

    fn with_log(entries: &[LogEntry]) -> State {
        let mut state = State::default();
        state.check_append(entries).unwrap();
        state.apply_append(entries);
        state
    }

    #[test]
    fn a_fresh_state_is_empty() {
        let state = State::default();
        assert_eq!(state.hard_state(), HardState::default());
        assert_eq!((state.first_index(), state.last_index()), (1, 0));
        assert_eq!(state.entries(1, 1), Ok(vec![]));
        assert_eq!(state.term_at(0), Ok(0));
        assert_eq!(
            state.term_at(1),
            Err(RaftLogError::Unavailable { index: 1 })
        );
    }

    #[test]
    fn appended_entries_read_back_by_range() {
        let all = run(1, 5, 2);
        let state = with_log(&all);
        assert_eq!(state.last_index(), 5);
        assert_eq!(state.entries(1, 6), Ok(all.clone()));
        assert_eq!(state.entries(2, 4), Ok(all[1..3].to_vec()));
        assert_eq!(state.entries(3, 3), Ok(vec![]));
        assert_eq!(state.term_at(5), Ok(2));
    }

    #[test]
    fn reads_outside_the_log_are_errors() {
        let state = with_log(&run(1, 2, 1));
        assert_eq!(
            state.entries(1, 4),
            Err(RaftLogError::Unavailable { index: 3 })
        );
        assert_eq!(
            state.entries(0, 2),
            Err(RaftLogError::Compacted { index: 0 })
        );
        assert_eq!(
            state.term_at(u64::MAX),
            Err(RaftLogError::Unavailable { index: u64::MAX })
        );
    }

    #[test]
    fn truncating_drops_the_tail_and_allows_new_entries() {
        let mut state = with_log(&run(1, 5, 1));
        state.check_truncate(3).unwrap();
        state.apply_truncate(3);
        assert_eq!(state.last_index(), 2);
        assert_eq!(state.entries(1, 3), Ok(run(1, 2, 1)));
        let more = run(3, 4, 2);
        state.check_append(&more).unwrap();
        state.apply_append(&more);
        assert_eq!(state.term_at(3), Ok(2));
    }

    #[test]
    fn truncating_at_the_end_changes_nothing_and_past_it_fails() {
        let mut state = with_log(&run(1, 2, 1));
        assert_eq!(state.check_truncate(3), Ok(()));
        state.apply_truncate(3);
        assert_eq!(state.entries(1, 3), Ok(run(1, 2, 1)));
        assert_eq!(
            state.check_truncate(4),
            Err(RaftLogError::Unavailable { index: 4 })
        );
        assert_eq!(
            state.check_truncate(0),
            Err(RaftLogError::Compacted { index: 0 })
        );
    }

    fn snap(last_index: u64, last_term: u64) -> Snapshot {
        Snapshot {
            meta: SnapshotMeta {
                last_index,
                last_term,
            },
            data: b"state".to_vec(),
            members: vec![1, 2],
        }
    }

    fn save(state: &mut State, snapshot: Snapshot) -> Result<()> {
        state.check_snapshot(&snapshot)?;
        state.apply_snapshot(snapshot);
        Ok(())
    }

    #[test]
    fn a_snapshot_keeps_the_entries_after_it() {
        let mut state = with_log(&run(1, 3, 1));
        state.apply_append(&run(4, 6, 2));
        save(&mut state, snap(4, 2)).unwrap();
        assert_eq!(state.snapshot(), Some(snap(4, 2)));
        assert_eq!((state.first_index(), state.last_index()), (5, 6));
        assert_eq!(state.term_at(4), Ok(2));
        assert_eq!(state.entries(5, 7), Ok(run(5, 6, 2)));
        assert_eq!(
            state.entries(4, 6),
            Err(RaftLogError::Compacted { index: 4 })
        );
        assert_eq!(state.term_at(3), Err(RaftLogError::Compacted { index: 3 }));
        assert_eq!(
            state.check_truncate(4),
            Err(RaftLogError::Compacted { index: 4 })
        );
    }

    #[test]
    fn a_snapshot_past_the_log_or_with_another_term_clears_it() {
        let mut state = with_log(&run(1, 3, 1));
        save(&mut state, snap(10, 4)).unwrap();
        assert_eq!((state.first_index(), state.last_index()), (11, 10));
        assert_eq!(state.term_at(10), Ok(4));

        let mut state = with_log(&run(1, 5, 1));
        save(&mut state, snap(3, 2)).unwrap();
        assert_eq!(state.last_index(), 3);
        assert_eq!(state.term_at(3), Ok(2));
    }

    #[test]
    fn an_old_snapshot_is_stale() {
        let mut state = with_log(&run(1, 5, 1));
        save(&mut state, snap(4, 1)).unwrap();
        assert_eq!(
            save(&mut state, snap(4, 1)),
            Err(RaftLogError::StaleSnapshot { have: 4, got: 4 })
        );
        assert_eq!(
            save(&mut state, snap(2, 1)),
            Err(RaftLogError::StaleSnapshot { have: 4, got: 2 })
        );
        assert_eq!(state.last_index(), 5);
    }

    #[test]
    fn key_value_changes_read_back_sorted() {
        let mut state = State::default();
        assert_eq!(state.kv_get(b"a"), None);
        state.apply_kv_put(b"c", b"3");
        state.apply_kv_put(b"a", b"1");
        state.apply_kv_put(b"b", b"2");
        state.apply_kv_put(b"a", b"9");
        state.apply_kv_delete(b"b");
        state.apply_kv_delete(b"missing");
        assert_eq!(state.kv_get(b"a"), Some(b"9".to_vec()));
        assert_eq!(
            state.kv_pairs(),
            [
                (b"a".to_vec(), b"9".to_vec()),
                (b"c".to_vec(), b"3".to_vec())
            ]
        );
    }

    #[test]
    fn replacing_the_key_values_drops_the_old_keys() {
        let mut state = State::default();
        state.apply_kv_put(b"old", b"x");
        state.apply_kv_replace(&[(b"new".to_vec(), b"y".to_vec())]);
        assert_eq!(state.kv_get(b"old"), None);
        assert_eq!(state.kv_pairs().len(), 1);
    }

    #[test]
    fn records_dispatch_to_the_matching_change() {
        let mut state = State::default();
        let records = [
            Record::HardState(HardState {
                term: 2,
                voted_for: Some(1),
            }),
            Record::Append(run(1, 4, 2)),
            Record::TruncateFrom(4),
            Record::KvPut {
                key: b"k".to_vec(),
                value: b"v".to_vec(),
            },
            Record::Snapshot(snap(2, 2)),
        ];
        for record in &records {
            state.replay(record).unwrap();
        }
        assert_eq!(state.hard_state().term, 2);
        assert_eq!((state.first_index(), state.last_index()), (3, 3));
        assert_eq!(state.kv_get(b"k"), Some(b"v".to_vec()));
        assert_eq!(
            state.replay(&Record::Append(run(9, 9, 2))),
            Err(RaftLogError::NotContiguous {
                expected: 4,
                got: 9
            })
        );
    }

    #[test]
    fn replaying_the_rebuild_records_gives_the_same_state() {
        let mut state = State::default();
        state.apply(&Record::HardState(HardState {
            term: 5,
            voted_for: None,
        }));
        state.apply(&Record::Append(run(1, 3, 1)));
        state.apply(&Record::Append(run(4, 8, 4)));
        state.apply(&Record::Snapshot(snap(5, 4)));
        state.apply(&Record::KvPut {
            key: b"a".to_vec(),
            value: b"1".to_vec(),
        });
        let mut rebuilt = State::default();
        for record in state.records() {
            rebuilt.replay(&record).unwrap();
        }
        assert_eq!(rebuilt, state);
        assert_eq!(State::default().records(), vec![]);
    }

    #[test]
    fn appends_must_be_contiguous_and_never_lower_the_term() {
        let state = with_log(&run(1, 2, 3));
        assert_eq!(
            state.check_append(&run(4, 4, 3)),
            Err(RaftLogError::NotContiguous {
                expected: 3,
                got: 4
            })
        );
        assert_eq!(
            state.check_append(&[run(3, 3, 3)[0].clone(), run(5, 5, 3)[0].clone()]),
            Err(RaftLogError::NotContiguous {
                expected: 4,
                got: 5
            })
        );
        assert_eq!(
            state.check_append(&run(3, 3, 2)),
            Err(RaftLogError::TermWentBack {
                index: 3,
                term: 2,
                previous: 3
            })
        );
        assert_eq!(state.check_append(&[]), Ok(()));
    }
}
