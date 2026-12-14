//! What one journal frame says happened.
//!
//! Each mutating call on the store writes exactly one record, so a crash
//! leaves the call either fully applied or not applied at all.

use super::codec::{Reader, Writer};
use super::{HardState, LogEntry, Snapshot, SnapshotMeta};

const HARD_STATE: u8 = 1;
const APPEND: u8 = 2;
const TRUNCATE_FROM: u8 = 3;
const SNAPSHOT: u8 = 4;
const KV_PUT: u8 = 5;
const KV_DELETE: u8 = 6;
const KV_REPLACE: u8 = 7;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    /// Replaces the saved term and vote.
    HardState(HardState),
    /// Adds entries to the end of the log.
    Append(Vec<LogEntry>),
    /// Removes the entry at this index and everything after it.
    TruncateFrom(u64),
    /// Saves a snapshot and drops the log entries it covers.
    Snapshot(Snapshot),
    /// Sets a key.
    KvPut { key: Vec<u8>, value: Vec<u8> },
    /// Removes a key.
    KvDelete { key: Vec<u8> },
    /// Replaces every key and value.
    KvReplace(Vec<(Vec<u8>, Vec<u8>)>),
}

impl Record {
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        match self {
            Record::HardState(state) => {
                w.u8(HARD_STATE).u64(state.term);
                match state.voted_for {
                    Some(id) => w.u8(1).u64(id),
                    None => w.u8(0),
                };
            }
            Record::Append(entries) => {
                w.u8(APPEND).u64(entries.len() as u64);
                for entry in entries {
                    w.u64(entry.index).u64(entry.term).bytes(&entry.payload);
                }
            }
            Record::TruncateFrom(index) => {
                w.u8(TRUNCATE_FROM).u64(*index);
            }
            Record::Snapshot(snapshot) => {
                w.u8(SNAPSHOT)
                    .u64(snapshot.meta.last_index)
                    .u64(snapshot.meta.last_term)
                    .bytes(&snapshot.data)
                    .u64(snapshot.members.len() as u64);
                for member in &snapshot.members {
                    w.u64(*member);
                }
            }
            Record::KvPut { key, value } => {
                w.u8(KV_PUT).bytes(key).bytes(value);
            }
            Record::KvDelete { key } => {
                w.u8(KV_DELETE).bytes(key);
            }
            Record::KvReplace(pairs) => {
                w.u8(KV_REPLACE).u64(pairs.len() as u64);
                for (key, value) in pairs {
                    w.bytes(key).bytes(value);
                }
            }
        }
        w.0
    }

    /// Parses a payload made by [`Record::encode`]. Anything else, including
    /// extra bytes at the end, is `None`.
    pub fn decode(bytes: &[u8]) -> Option<Record> {
        let mut r = Reader::new(bytes);
        let record = match r.u8()? {
            HARD_STATE => {
                let term = r.u64()?;
                let voted_for = match r.u8()? {
                    0 => None,
                    1 => Some(r.u64()?),
                    _ => return None,
                };
                Record::HardState(HardState { term, voted_for })
            }
            APPEND => {
                let count = r.u64()?;
                let mut entries = Vec::new();
                for _ in 0..count {
                    let index = r.u64()?;
                    let term = r.u64()?;
                    entries.push(LogEntry::new(index, term, r.bytes()?));
                }
                Record::Append(entries)
            }
            TRUNCATE_FROM => Record::TruncateFrom(r.u64()?),
            SNAPSHOT => {
                let meta = SnapshotMeta {
                    last_index: r.u64()?,
                    last_term: r.u64()?,
                };
                let data = r.bytes()?;
                let count = r.u64()?;
                let mut members = Vec::new();
                for _ in 0..count {
                    members.push(r.u64()?);
                }
                Record::Snapshot(Snapshot {
                    meta,
                    data,
                    members,
                })
            }
            KV_PUT => Record::KvPut {
                key: r.bytes()?,
                value: r.bytes()?,
            },
            KV_DELETE => Record::KvDelete { key: r.bytes()? },
            KV_REPLACE => {
                let count = r.u64()?;
                let mut pairs = Vec::new();
                for _ in 0..count {
                    pairs.push((r.bytes()?, r.bytes()?));
                }
                Record::KvReplace(pairs)
            }
            _ => return None,
        };
        r.done().then_some(record)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(record: Record) {
        assert_eq!(Record::decode(&record.encode()), Some(record));
    }

    #[test]
    fn hard_state_records_round_trip() {
        round_trip(Record::HardState(HardState::default()));
        round_trip(Record::HardState(HardState {
            term: 9,
            voted_for: Some(3),
        }));
    }

    #[test]
    fn append_and_truncate_records_round_trip() {
        round_trip(Record::Append(vec![]));
        round_trip(Record::Append(vec![
            LogEntry::new(1, 1, b"a".to_vec()),
            LogEntry::new(2, 3, Vec::new()),
        ]));
        round_trip(Record::TruncateFrom(12));
    }

    #[test]
    fn snapshot_records_round_trip_with_and_without_members() {
        for members in [vec![], vec![1, 2, 4]] {
            round_trip(Record::Snapshot(Snapshot {
                meta: SnapshotMeta {
                    last_index: 5,
                    last_term: 2,
                },
                data: b"state".to_vec(),
                members,
            }));
        }
    }

    #[test]
    fn key_value_records_round_trip() {
        round_trip(Record::KvPut {
            key: b"k".to_vec(),
            value: Vec::new(),
        });
        round_trip(Record::KvDelete { key: b"k".to_vec() });
        round_trip(Record::KvReplace(vec![]));
        round_trip(Record::KvReplace(vec![
            (b"a".to_vec(), b"1".to_vec()),
            (b"b".to_vec(), b"2".to_vec()),
        ]));
    }

    #[test]
    fn a_member_count_larger_than_the_bytes_does_not_decode() {
        let mut bytes = Record::Snapshot(Snapshot {
            meta: SnapshotMeta {
                last_index: 1,
                last_term: 1,
            },
            data: Vec::new(),
            members: vec![1],
        })
        .encode();
        let count_at = 1 + 8 + 8 + 8;
        bytes[count_at..count_at + 8].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(Record::decode(&bytes), None);
    }

    #[test]
    fn cut_off_or_extended_records_do_not_decode() {
        let bytes = Record::Append(vec![LogEntry::new(1, 1, b"abc".to_vec())]).encode();
        for cut in 0..bytes.len() {
            assert_eq!(Record::decode(&bytes[..cut]), None, "cut at {cut}");
        }
        let mut longer = bytes;
        longer.push(0);
        assert_eq!(Record::decode(&longer), None);
        assert_eq!(Record::decode(&[99]), None);
    }
}
