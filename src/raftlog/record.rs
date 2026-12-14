//! What one journal frame says happened.
//!
//! Each mutating call on the store writes exactly one record, so a crash
//! leaves the call either fully applied or not applied at all.

use super::codec::{Reader, Writer};
use super::{HardState, LogEntry};

const HARD_STATE: u8 = 1;
const APPEND: u8 = 2;
const TRUNCATE_FROM: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Record {
    /// Replaces the saved term and vote.
    HardState(HardState),
    /// Adds entries to the end of the log.
    Append(Vec<LogEntry>),
    /// Removes the entry at this index and everything after it.
    TruncateFrom(u64),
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
