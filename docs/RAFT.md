# Raft storage

This library API is storage for a consensus implementation. Bedrock does not run a cluster or implement networked Raft.

Back to the [Bedrock README](../README.md).

## Raft storage layer

`bedrock::raftlog` keeps what a Raft node must not lose: the current term and
vote, the log, a snapshot and a small key-value store. Entries are opaque byte
payloads, so the layer has no idea what a command is.

```rust
use bedrock::raftlog::{HardState, LogEntry, RaftStore};

fn main() -> Result<(), bedrock::raftlog::RaftLogError> {
    let mut store = RaftStore::open("node1")?;
    store.save_hard_state(HardState { term: 2, voted_for: Some(1) })?;
    store.append(&[LogEntry::new(1, 2, b"put x 1".to_vec())])?;
    Ok(())
}
```

Each mutating call writes a checksummed journal record. The default `Fsync` mode syncs it before returning; callers that opt into `Buffered` need an explicit `sync` for durability across power loss. A torn final record is cut off on open. Appends must be contiguous with nondecreasing terms. `truncate_from` drops a suffix. `save_snapshot` drops the covered log entries and attempts to rewrite the journal; if compaction fails, the snapshot is still saved and the old journal stays in use. `tests/ballot_storage.rs` runs
[Ballot](https://github.com/DanielMellen-University/Ballot)'s storage tests
against it, plus crash cases at every byte of a record and a random comparison
with a reference store. The full list of guarantees is in the module docs.
