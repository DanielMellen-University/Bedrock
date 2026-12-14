//! Plain data types of the Raft storage API.
//!
//! Terms, indexes and node ids are bare `u64` values so this module does
//! not depend on any Raft implementation. Log entries carry an opaque byte
//! payload that the caller encodes and decodes.

/// The term and vote a node must save before it replies to anyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HardState {
    /// The latest term this node has seen.
    pub term: u64,
    /// Who this node voted for in `term`, if anyone.
    pub voted_for: Option<u64>,
}

/// One entry in the replicated log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogEntry {
    /// Position in the log. The first entry ever written has index 1.
    pub index: u64,
    /// The term the entry was created in.
    pub term: u64,
    /// The command bytes. Bedrock never looks inside.
    pub payload: Vec<u8>,
}

impl LogEntry {
    /// Makes an entry.
    pub fn new(index: u64, term: u64, payload: impl Into<Vec<u8>>) -> Self {
        LogEntry {
            index,
            term,
            payload: payload.into(),
        }
    }
}

/// Where a snapshot ends in the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapshotMeta {
    /// Index of the last entry the snapshot includes.
    pub last_index: u64,
    /// Term of that entry.
    pub last_term: u64,
}

/// A saved copy of the state machine that replaces the log up to
/// `meta.last_index`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
    pub meta: SnapshotMeta,
    /// The state machine contents, encoded by whoever made the snapshot.
    pub data: Vec<u8>,
    /// Cluster members as of `meta.last_index`. May be empty.
    pub members: Vec<u64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fresh_hard_state_is_term_zero_with_no_vote() {
        let state = HardState::default();
        assert_eq!(state.term, 0);
        assert_eq!(state.voted_for, None);
    }

    #[test]
    fn entries_keep_their_payload_bytes() {
        let entry = LogEntry::new(3, 2, b"put x".to_vec());
        assert_eq!((entry.index, entry.term), (3, 2));
        assert_eq!(entry.payload, b"put x");
    }
}
