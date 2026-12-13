//! Crash recovery for the write-ahead log.
//!
//! [`recover`] runs when a database is reopened. It reads the whole log and
//! works in three passes:
//!
//! 1. **Analysis.** Each transaction is classified from its records.
//!    One with a `Commit` record is committed. One with an `Abort` record is
//!    aborted. One with neither was running when the process died, and is
//!    called in flight. Records that cannot belong to a well formed log
//!    are rejected before any page is touched.
//! 2. **Redo.** The `after` image of every page write by a committed
//!    transaction is copied into the page store in log order. This restores
//!    changes that were logged and committed but never reached the database
//!    file.
//! 3. **Undo.** The `before` image of every page write by an aborted or in
//!    flight transaction is copied back in reverse log order. This removes
//!    changes that reached the database file but never committed.
//!
//! A page write by an unfinished transaction is not undone when a committed
//! transaction wrote the same page later. Pages are logged whole, so that
//! later commit already holds the page contents that must survive.
//!
//! After the passes the page store is synced, and an `Abort` record is
//! appended for each in flight transaction so its id is closed in the log.
//! Running recovery again gives the same pages.
//!
//! `checkpoint` runs the same redo and undo passes while the database is
//! open, syncs the database file and then trims the log to its header. A
//! crash at any point before the trim leaves the whole log in place, so the
//! next recovery repeats the work; after the trim the database file alone
//! holds every committed change.

use std::{collections::BTreeMap, io, path::Path};

use crate::pager::Pager;
use crate::wal::{LogIo, LogRecord, Lsn, PageStore, Record, Wal};

fn invalid_data(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// What a recovery run found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Records read from the log.
    pub records_scanned: u64,
    /// Transactions with a `Commit` record.
    pub committed_txs: u64,
    /// Transactions that were still running: no `Commit` and no `Abort`.
    pub uncommitted_txs: u64,
    /// Transactions with an `Abort` record.
    pub aborted_txs: u64,
    /// Page images copied forward by the redo pass.
    pub pages_redone: u64,
    /// Page images copied back by the undo pass.
    pub pages_undone: u64,
    /// One more than the highest transaction id in the log.
    pub next_tx_id: u64,
    /// Bytes of torn final record dropped when the log was opened.
    pub discarded_tail_len: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Committed,
    Aborted,
    InFlight,
}

struct Analysis {
    outcomes: BTreeMap<u64, Outcome>,
    /// LSN of the newest committed write to each page.
    last_committed_write: BTreeMap<u64, Lsn>,
    next_tx_id: u64,
}

impl Analysis {
    fn count(&self, outcome: Outcome) -> u64 {
        self.outcomes.values().filter(|&&o| o == outcome).count() as u64
    }
}

/// Classify every transaction and check the records fit together.
fn analyze(records: &[LogRecord], page_count: u64) -> io::Result<Analysis> {
    let mut outcomes = BTreeMap::new();
    for log in records {
        let tx_id = log.record.tx_id();
        if let Record::Begin { .. } = log.record {
            if outcomes.insert(tx_id, Outcome::InFlight).is_some() {
                return Err(invalid_data("transaction begins twice"));
            }
            continue;
        }
        let Some(outcome) = outcomes.get_mut(&tx_id) else {
            return Err(invalid_data(
                "record belongs to a transaction that never began",
            ));
        };
        if *outcome != Outcome::InFlight {
            return Err(invalid_data("record follows the end of its transaction"));
        }
        match &log.record {
            Record::PageWrite { page_number, .. } if *page_number >= page_count => {
                return Err(invalid_data("log refers to a page outside the database"));
            }
            Record::Commit { .. } => *outcome = Outcome::Committed,
            Record::Abort { .. } => *outcome = Outcome::Aborted,
            _ => {}
        }
    }
    let mut last_committed_write = BTreeMap::new();
    for log in records {
        if let Record::PageWrite {
            tx_id, page_number, ..
        } = &log.record
            && outcomes[tx_id] == Outcome::Committed
        {
            last_committed_write.insert(*page_number, log.lsn);
        }
    }
    let next_tx_id = outcomes
        .keys()
        .next_back()
        .map_or(1, |id| id.saturating_add(1));
    Ok(Analysis {
        outcomes,
        last_committed_write,
        next_tx_id,
    })
}

/// Copy the `after` image of each committed page write into the store.
fn redo<S: PageStore>(
    store: &mut S,
    records: &[LogRecord],
    analysis: &Analysis,
) -> io::Result<u64> {
    let mut redone = 0;
    for log in records {
        if let Record::PageWrite {
            tx_id,
            page_number,
            after,
            ..
        } = &log.record
            && analysis.outcomes[tx_id] == Outcome::Committed
        {
            store.write_page(*page_number, after)?;
            redone += 1;
        }
    }
    Ok(redone)
}

/// Copy the `before` image of each unfinished page write back, newest first.
///
/// A write is skipped when a committed transaction wrote the same page
/// later, since that commit decides the page.
fn undo<S: PageStore>(
    store: &mut S,
    records: &[LogRecord],
    analysis: &Analysis,
) -> io::Result<u64> {
    let mut undone = 0;
    for log in records.iter().rev() {
        let Record::PageWrite {
            tx_id,
            page_number,
            before,
            ..
        } = &log.record
        else {
            continue;
        };
        if analysis.outcomes[tx_id] == Outcome::Committed {
            continue;
        }
        let superseded = analysis
            .last_committed_write
            .get(page_number)
            .is_some_and(|&lsn| lsn > log.lsn);
        if !superseded {
            store.write_page(*page_number, before)?;
            undone += 1;
        }
    }
    Ok(undone)
}

/// Recover `store` from `wal` after a crash.
///
/// The log must already be open, which drops a torn final record. Damage
/// elsewhere in the log fails with `InvalidData` before any page changes.
///
/// Once the store is synced, each in flight transaction gets an `Abort`
/// record, so a transaction id from before the crash is never open again.
pub fn recover<S: PageStore, L: LogIo>(
    store: &mut S,
    wal: &mut Wal<L>,
) -> io::Result<RecoveryReport> {
    let records = wal.read_all()?;
    let analysis = analyze(&records, store.page_count())?;
    let pages_redone = redo(store, &records, &analysis)?;
    let pages_undone = undo(store, &records, &analysis)?;
    store.sync()?;
    let in_flight: Vec<u64> = analysis
        .outcomes
        .iter()
        .filter(|&(_, &outcome)| outcome == Outcome::InFlight)
        .map(|(&tx_id, _)| tx_id)
        .collect();
    for &tx_id in &in_flight {
        wal.append(&Record::Abort { tx_id })?;
    }
    if !in_flight.is_empty() {
        wal.sync()?;
    }
    Ok(RecoveryReport {
        records_scanned: records.len() as u64,
        committed_txs: analysis.count(Outcome::Committed),
        uncommitted_txs: in_flight.len() as u64,
        aborted_txs: analysis.count(Outcome::Aborted),
        pages_redone,
        pages_undone,
        next_tx_id: analysis.next_tx_id,
        discarded_tail_len: wal.discarded_tail_len(),
    })
}

/// Open a database file and its log, then [`recover`] them.
pub fn recover_files(
    db_path: impl AsRef<Path>,
    wal_path: impl AsRef<Path>,
) -> io::Result<RecoveryReport> {
    let mut pager = Pager::open(db_path)?;
    let mut wal = Wal::open(wal_path)?;
    recover(&mut pager, &mut wal)
}

/// What a checkpoint found and did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckpointReport {
    /// Records read from the log.
    pub records_scanned: u64,
    /// Page images copied forward from committed transactions.
    pub pages_redone: u64,
    /// Page images copied back for aborted transactions.
    pub pages_undone: u64,
    /// Log size in bytes before the checkpoint.
    pub log_bytes_before: u64,
    /// Log size in bytes after the checkpoint.
    pub log_bytes_after: u64,
}

/// Copy every logged change into `store`, sync it and trim `wal`.
///
/// Committed page images are written in log order and aborted ones are
/// undone, exactly as `recover` would, so the store ends up holding only
/// committed data. The store is synced before the log is trimmed, which
/// means a crash anywhere in between leaves a log that recovery can replay.
///
/// Every transaction in the log must be finished. A log with a transaction
/// that has no `Commit` or `Abort` record fails with `InvalidInput` before
/// any page changes, since its undo images would be lost.
pub fn checkpoint<S: PageStore, L: LogIo>(
    store: &mut S,
    wal: &mut Wal<L>,
) -> io::Result<CheckpointReport> {
    wal.sync()?;
    let log_bytes_before = wal.byte_len();
    let records = wal.read_all()?;
    let analysis = analyze(&records, store.page_count())?;
    if analysis.count(Outcome::InFlight) > 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a transaction in the log is still running",
        ));
    }
    let pages_redone = redo(store, &records, &analysis)?;
    let pages_undone = undo(store, &records, &analysis)?;
    store.sync()?;
    wal.reset()?;
    Ok(CheckpointReport {
        records_scanned: records.len() as u64,
        pages_redone,
        pages_undone,
        log_bytes_before,
        log_bytes_after: wal.byte_len(),
    })
}

/// Open a database file and its log, `recover` them and then
/// `checkpoint`, leaving a log that holds only its header.
pub fn checkpoint_files(
    db_path: impl AsRef<Path>,
    wal_path: impl AsRef<Path>,
) -> io::Result<(RecoveryReport, CheckpointReport)> {
    let mut pager = Pager::open(db_path)?;
    let mut wal = Wal::open(wal_path)?;
    let recovered = recover(&mut pager, &mut wal)?;
    let checkpointed = checkpoint(&mut pager, &mut wal)?;
    Ok((recovered, checkpointed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        pager::PAGE_SIZE,
        wal::{HEADER_LEN, Page},
    };

    #[derive(Default)]
    struct MemLog(Vec<u8>);

    impl LogIo for MemLog {
        fn size(&mut self) -> io::Result<u64> {
            Ok(self.0.len() as u64)
        }

        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let start = offset as usize;
            let Some(bytes) = self.0.get(start..start + buf.len()) else {
                return Err(io::ErrorKind::UnexpectedEof.into());
            };
            buf.copy_from_slice(bytes);
            Ok(())
        }

        fn write_at(&mut self, offset: u64, bytes: &[u8]) -> io::Result<()> {
            let start = offset as usize;
            if self.0.len() < start + bytes.len() {
                self.0.resize(start + bytes.len(), 0);
            }
            self.0[start..start + bytes.len()].copy_from_slice(bytes);
            Ok(())
        }

        fn set_len(&mut self, len: u64) -> io::Result<()> {
            self.0.resize(len as usize, 0);
            Ok(())
        }

        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn wal_with(records: Vec<Record>) -> Wal<MemLog> {
        let mut wal = Wal::create_in(MemLog::default()).unwrap();
        for record in records {
            wal.append(&record).unwrap();
        }
        wal
    }

    struct MemStore(Vec<Box<Page>>);

    impl MemStore {
        fn new(pages: usize) -> Self {
            Self((0..pages).map(|_| page(0)).collect())
        }

        fn first_bytes(&self) -> Vec<u8> {
            self.0.iter().map(|p| p[0]).collect()
        }
    }

    impl PageStore for MemStore {
        fn page_count(&self) -> u64 {
            self.0.len() as u64
        }

        fn read_page(&mut self, number: u64, out: &mut Page) -> io::Result<()> {
            *out = *self.0[number as usize];
            Ok(())
        }

        fn write_page(&mut self, number: u64, data: &Page) -> io::Result<()> {
            *self.0[number as usize] = *data;
            Ok(())
        }

        fn sync(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn page(seed: u8) -> Box<Page> {
        Box::new([seed; PAGE_SIZE])
    }

    fn log(records: Vec<Record>) -> Vec<LogRecord> {
        records
            .into_iter()
            .enumerate()
            .map(|(i, record)| LogRecord {
                lsn: i as u64 + 1,
                record,
            })
            .collect()
    }

    fn write(tx_id: u64, page_number: u64, before: u8, after: u8) -> Record {
        Record::PageWrite {
            tx_id,
            page_number,
            before: page(before),
            after: page(after),
        }
    }

    fn invalid(records: Vec<Record>) {
        let error = analyze(&log(records), 4).err().expect("log is invalid");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn analysis_sorts_transactions_by_how_they_ended() {
        let analysis = analyze(
            &log(vec![
                Record::Begin { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                write(1, 0, 0, 1),
                Record::Begin { tx_id: 3 },
                Record::Commit { tx_id: 1 },
                write(2, 1, 0, 2),
                Record::Abort { tx_id: 3 },
            ]),
            4,
        )
        .unwrap();
        assert_eq!(analysis.outcomes[&1], Outcome::Committed);
        assert_eq!(analysis.outcomes[&2], Outcome::InFlight);
        assert_eq!(analysis.outcomes[&3], Outcome::Aborted);
        assert_eq!(analysis.next_tx_id, 4);
    }

    #[test]
    fn analysis_of_an_empty_log_finds_nothing() {
        let analysis = analyze(&[], 4).unwrap();
        assert!(analysis.outcomes.is_empty());
        assert_eq!(analysis.next_tx_id, 1);
    }

    #[test]
    fn analysis_rejects_records_that_cannot_belong_together() {
        invalid(vec![Record::Begin { tx_id: 1 }, Record::Begin { tx_id: 1 }]);
        invalid(vec![write(1, 0, 0, 1)]);
        invalid(vec![Record::Commit { tx_id: 1 }]);
        invalid(vec![
            Record::Begin { tx_id: 1 },
            Record::Commit { tx_id: 1 },
            write(1, 0, 0, 1),
        ]);
        invalid(vec![
            Record::Begin { tx_id: 1 },
            Record::Commit { tx_id: 1 },
            Record::Abort { tx_id: 1 },
        ]);
        invalid(vec![
            Record::Begin { tx_id: 1 },
            Record::Abort { tx_id: 1 },
            Record::Commit { tx_id: 1 },
        ]);
        invalid(vec![Record::Begin { tx_id: 1 }, write(1, 4, 0, 1)]);
    }
    fn run_redo(records: Vec<Record>, pages: usize) -> (MemStore, u64) {
        let records = log(records);
        let analysis = analyze(&records, pages as u64).unwrap();
        let mut store = MemStore::new(pages);
        let redone = redo(&mut store, &records, &analysis).unwrap();
        (store, redone)
    }

    #[test]
    fn redo_replays_only_committed_writes_in_log_order() {
        let (store, redone) = run_redo(
            vec![
                Record::Begin { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                Record::Begin { tx_id: 3 },
                write(1, 0, 0, 10),
                write(2, 1, 0, 20),
                write(3, 2, 0, 30),
                Record::Commit { tx_id: 1 },
                Record::Begin { tx_id: 4 },
                write(4, 0, 10, 40),
                Record::Commit { tx_id: 4 },
                Record::Abort { tx_id: 3 },
            ],
            4,
        );
        assert_eq!(redone, 2);
        assert_eq!(store.first_bytes(), [40, 0, 0, 0]);
    }
    fn run_undo(mut store: MemStore, records: Vec<Record>) -> (MemStore, u64) {
        let records = log(records);
        let analysis = analyze(&records, store.page_count()).unwrap();
        let undone = undo(&mut store, &records, &analysis).unwrap();
        (store, undone)
    }

    fn store_with(bytes: &[u8]) -> MemStore {
        MemStore(bytes.iter().map(|&b| page(b)).collect())
    }

    #[test]
    fn undo_restores_before_images_of_unfinished_and_aborted_writes() {
        let (store, undone) = run_undo(
            store_with(&[11, 22, 33]),
            vec![
                Record::Begin { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                Record::Begin { tx_id: 3 },
                write(1, 0, 1, 11),
                write(2, 1, 2, 22),
                write(3, 2, 3, 33),
                Record::Commit { tx_id: 1 },
                Record::Abort { tx_id: 2 },
            ],
        );
        assert_eq!(undone, 2);
        assert_eq!(store.first_bytes(), [11, 2, 3]);
    }

    #[test]
    fn undo_walks_backwards_so_the_oldest_before_image_wins() {
        let (store, undone) = run_undo(
            store_with(&[0, 0]),
            vec![
                Record::Begin { tx_id: 1 },
                write(1, 0, 5, 6),
                write(1, 0, 6, 7),
                write(1, 0, 7, 8),
            ],
        );
        assert_eq!(undone, 3);
        assert_eq!(store.first_bytes(), [5, 0]);
    }

    #[test]
    fn undo_leaves_a_page_that_a_later_commit_rewrote() {
        let (store, undone) = run_undo(
            store_with(&[9, 9]),
            vec![
                Record::Begin { tx_id: 1 },
                write(1, 0, 1, 2),
                write(1, 1, 1, 2),
                Record::Abort { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                write(2, 0, 2, 9),
                Record::Commit { tx_id: 2 },
            ],
        );
        assert_eq!(undone, 1);
        assert_eq!(store.first_bytes(), [9, 1]);
    }

    #[test]
    fn undo_reaches_back_past_a_committed_write_it_followed() {
        let (store, undone) = run_undo(
            store_with(&[0]),
            vec![
                Record::Begin { tx_id: 1 },
                write(1, 0, 1, 2),
                Record::Commit { tx_id: 1 },
                Record::Begin { tx_id: 2 },
                write(2, 0, 2, 3),
            ],
        );
        assert_eq!(undone, 1);
        assert_eq!(store.first_bytes(), [2]);
    }

    #[test]
    fn checkpoint_applies_commits_undoes_aborts_and_trims_the_log() {
        let mut store = store_with(&[0, 0, 7]);
        let mut wal = wal_with(vec![
            Record::Begin { tx_id: 1 },
            write(1, 0, 0, 10),
            Record::Commit { tx_id: 1 },
            Record::Begin { tx_id: 2 },
            write(2, 1, 0, 20),
            Record::Commit { tx_id: 2 },
            Record::Begin { tx_id: 3 },
            write(3, 2, 0, 7),
            Record::Abort { tx_id: 3 },
        ]);
        let before = wal.byte_len();
        let report = checkpoint(&mut store, &mut wal).unwrap();
        assert_eq!(store.first_bytes(), [10, 20, 0]);
        assert_eq!(
            report,
            CheckpointReport {
                records_scanned: 9,
                pages_redone: 2,
                pages_undone: 1,
                log_bytes_before: before,
                log_bytes_after: HEADER_LEN as u64,
            }
        );
        assert_eq!(wal.byte_len(), HEADER_LEN as u64);
        assert_eq!(wal.last_lsn(), 0);
        assert!(wal.read_all().unwrap().is_empty());
    }

    #[test]
    fn checkpoint_refuses_a_log_with_a_running_transaction() {
        let mut store = store_with(&[5]);
        let mut wal = wal_with(vec![
            Record::Begin { tx_id: 1 },
            write(1, 0, 0, 5),
            Record::Commit { tx_id: 1 },
            Record::Begin { tx_id: 2 },
        ]);
        let before = wal.byte_len();
        let error = checkpoint(&mut store, &mut wal).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(wal.byte_len(), before);
        assert_eq!(store.first_bytes(), [5]);
    }

    #[test]
    fn checkpoint_of_an_empty_log_changes_nothing() {
        let mut store = store_with(&[3, 4]);
        let mut wal = wal_with(Vec::new());
        let report = checkpoint(&mut store, &mut wal).unwrap();
        assert_eq!(report.records_scanned, 0);
        assert_eq!(report.log_bytes_before, report.log_bytes_after);
        assert_eq!(store.first_bytes(), [3, 4]);
    }
}
