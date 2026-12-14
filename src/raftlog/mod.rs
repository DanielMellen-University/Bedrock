//! A durable store for a Raft node's log and state.
//!
//! This is the storage layer a Raft implementation calls to keep its term
//! and vote, its log, its snapshot and its key-value data across restarts.
//! Entries are opaque byte payloads, so the layer knows nothing about the
//! caller's types.

mod codec;
mod error;
mod frame;
mod medium;
mod record;
mod state;
mod store;
mod types;

pub use error::{RaftLogError, Result};
pub use medium::{FileMedium, Medium, MemIo, MemMedium};
pub use store::{Durability, RaftStore};
pub use types::{HardState, LogEntry, Snapshot, SnapshotMeta};
