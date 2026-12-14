use std::fmt;

/// Why a storage call failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RaftLogError {
    /// The entry was folded into a snapshot and is gone from the log.
    Compacted { index: u64 },
    /// The entry is past the end of the log.
    Unavailable { index: u64 },
    /// Appended entries must follow the last entry with no gaps.
    NotContiguous { expected: u64, got: u64 },
    /// Terms in the log never go down, so an entry can't have a lower term
    /// than the one before it.
    TermWentBack {
        index: u64,
        term: u64,
        previous: u64,
    },
    /// A snapshot must cover more of the log than the one already saved.
    StaleSnapshot { have: u64, got: u64 },
    /// The disk call failed. Carries what was being done and the OS error.
    Io { action: String, error: String },
    /// The journal holds something a crash can't explain, such as a bad
    /// checksum before the last record or a log that skips an index.
    Corrupt { offset: u64, reason: String },
}

impl RaftLogError {
    /// Wraps an OS error with what was being done when it happened.
    pub fn io(action: impl Into<String>, error: &std::io::Error) -> Self {
        RaftLogError::Io {
            action: action.into(),
            error: error.to_string(),
        }
    }

    /// Builds a [`RaftLogError::Corrupt`] at a byte offset in the journal.
    pub fn corrupt(offset: u64, reason: impl Into<String>) -> Self {
        RaftLogError::Corrupt {
            offset,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for RaftLogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RaftLogError::Compacted { index } => {
                write!(f, "entry {index} is inside the snapshot")
            }
            RaftLogError::Unavailable { index } => {
                write!(f, "entry {index} is past the end of the log")
            }
            RaftLogError::NotContiguous { expected, got } => {
                write!(f, "expected entry {expected} next but got {got}")
            }
            RaftLogError::TermWentBack {
                index,
                term,
                previous,
            } => write!(
                f,
                "entry {index} has term {term}, lower than the term {previous} before it"
            ),
            RaftLogError::StaleSnapshot { have, got } => write!(
                f,
                "snapshot up to {got} is not newer than the saved one up to {have}"
            ),
            RaftLogError::Io { action, error } => write!(f, "could not {action}: {error}"),
            RaftLogError::Corrupt { offset, reason } => {
                write!(f, "raft log is damaged at byte {offset}: {reason}")
            }
        }
    }
}

impl std::error::Error for RaftLogError {}

/// Result type for storage calls.
pub type Result<T> = std::result::Result<T, RaftLogError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_name_the_index() {
        assert_eq!(
            RaftLogError::Compacted { index: 7 }.to_string(),
            "entry 7 is inside the snapshot"
        );
        assert_eq!(
            RaftLogError::NotContiguous {
                expected: 3,
                got: 5
            }
            .to_string(),
            "expected entry 3 next but got 5"
        );
    }

    #[test]
    fn io_errors_keep_the_action() {
        let os = std::io::Error::other("disk full");
        let err = RaftLogError::io("write the journal", &os);
        assert_eq!(err.to_string(), "could not write the journal: disk full");
    }

    #[test]
    fn corruption_names_the_byte() {
        let err = RaftLogError::corrupt(40, "bad checksum");
        assert_eq!(
            err.to_string(),
            "raft log is damaged at byte 40: bad checksum"
        );
    }
}
