//! A durable store for a Raft node's log and state.
//!
//! This is the storage layer a Raft implementation calls to keep its term
//! and vote, its log, its snapshot and its key-value data across restarts.
//! Entries are opaque byte payloads, so the layer knows nothing about the
//! caller's types.

#[allow(dead_code)]
mod codec;
mod error;
#[allow(dead_code)]
mod frame;
mod medium;
#[allow(dead_code)]
mod record;
#[allow(dead_code)]
mod state;
mod types;

pub use error::{RaftLogError, Result};
pub use medium::{FileMedium, Medium, MemIo, MemMedium};
pub use types::{HardState, LogEntry, Snapshot, SnapshotMeta};
