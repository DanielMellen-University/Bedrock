//! A durable store for a Raft node's log and state.
//!
//! This is the storage layer a Raft implementation calls to keep its term
//! and vote, its log, its snapshot and its key-value data across restarts.
//! Entries are opaque byte payloads, so the layer knows nothing about the
//! caller's types. Ballot's `Storage` trait maps onto it one to one:
//!
//! | Ballot call | [`RaftStore`] method |
//! | --- | --- |
//! | `hard_state`, `save_hard_state` | [`RaftStore::hard_state`], [`RaftStore::save_hard_state`] |
//! | `first_index`, `last_index`, `term_at` | [`RaftStore::first_index`], [`RaftStore::last_index`], [`RaftStore::term_at`] |
//! | `entries` | [`RaftStore::entries`] |
//! | `append` | [`RaftStore::append`] |
//! | `truncate_from` | [`RaftStore::truncate_from`] |
//! | `snapshot`, `save_snapshot` | [`RaftStore::snapshot`], [`RaftStore::save_snapshot`] |
//! | `kv_get`, `kv_put`, `kv_delete`, `kv_pairs`, `kv_replace` | the `kv_` methods of [`RaftStore`] |
//!
//! `tests/ballot_storage.rs` runs Ballot's storage test cases against it
//! through a thin adapter with Ballot's trait shape.
//!
//! # Example
//!
//! ```
//! use bedrock::raftlog::{HardState, LogEntry, MemMedium, Durability, RaftStore};
//!
//! # fn main() -> Result<(), bedrock::raftlog::RaftLogError> {
//! let medium = MemMedium::new();
//! let mut store = RaftStore::open_medium(medium.clone(), Durability::Fsync)?;
//! store.save_hard_state(HardState { term: 2, voted_for: Some(1) })?;
//! store.append(&[LogEntry::new(1, 2, b"put x 1".to_vec())])?;
//! drop(store);
//!
//! // A restarted process finds everything the calls above returned from.
//! let store = RaftStore::open_medium(medium, Durability::Fsync)?;
//! assert_eq!(store.hard_state().voted_for, Some(1));
//! assert_eq!(store.entries(1, 2)?[0].payload, b"put x 1");
//! # Ok(())
//! # }
//! ```
//!
//! On disk, use [`RaftStore::open`] with a directory.
//!
//! # What a caller can rely on
//!
//! - **Atomic calls.** Each mutating call writes one checksummed record.
//!   After a crash the call is either fully applied or not applied. An
//!   [`RaftStore::append`] of several entries is one record.
//! - **Durable returns.** With [`Durability::Fsync`] (the default) a call
//!   that returned `Ok` is on disk, so a node can reply to a peer right away.
//!   [`Durability::Buffered`] survives a process crash but not power loss;
//!   [`RaftStore::sync`] makes the writes so far durable.
//! - **Rejected calls change nothing.** A call that returns an error from the
//!   Raft rules ([`RaftLogError::NotContiguous`], [`RaftLogError::TermWentBack`],
//!   [`RaftLogError::Compacted`], [`RaftLogError::Unavailable`] and
//!   [`RaftLogError::StaleSnapshot`]) writes nothing. A call that fails with
//!   [`RaftLogError::Io`] is rolled back and the store stays usable.
//! - **Recovery on open.** A torn last record is cut off. Damage that a crash
//!   can't cause is reported as [`RaftLogError::Corrupt`] and nothing is
//!   rewritten.
//! - **Compaction.** [`RaftStore::save_snapshot`] rewrites the journal without
//!   the entries it covers. A journal that is mostly dead records also
//!   rewrites itself (see [`RaftStore::set_compaction_threshold`]). The swap
//!   is one atomic replace, so a crash leaves the old journal or the new one.
//!
//! # Limits
//!
//! The whole log is held in memory, as in Ballot's own backends, and range
//! reads come from there. One process should own a directory at a time; there
//! is no file lock. Terms, indexes and node ids are `u64`.
//!
//! # Journal format
//!
//! One file, `raftlog`, made of a 32 byte header and CRC-32 framed records
//! (see the `frame` module). The header carries a format version, currently
//! 1. Opening a journal with another version fails instead of guessing.
//!
//! # Where the pieces come from
//!
//! The journal sits on [`crate::wal::LogIo`], the byte-addressable log
//! trait the write-ahead log uses, and checksums with [`crate::wal::crc32`],
//! so files and test media plug in the same way. [`MemMedium`] can drop
//! unsynced bytes, tear the last write and fail writes, syncs and rewrites,
//! which is how the crash tests run without touching a disk.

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
pub use store::{DEFAULT_COMPACTION_THRESHOLD, Durability, RaftStore};
pub use types::{HardState, LogEntry, Snapshot, SnapshotMeta};
