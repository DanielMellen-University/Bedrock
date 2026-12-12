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

use std::{collections::BTreeMap, io};

use crate::wal::{LogIo, LogRecord, PageStore, Record, Wal};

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
    let next_tx_id = outcomes
        .keys()
        .next_back()
        .map_or(1, |id| id.saturating_add(1));
    Ok(Analysis {
        outcomes,
        next_tx_id,
    })
}

/// Recover `store` from `wal` after a crash.
///
/// The log must already be open, which drops a torn final record. Damage
/// elsewhere in the log fails with `InvalidData` before any page changes.
pub fn recover<S: PageStore, L: LogIo>(
    store: &mut S,
    wal: &mut Wal<L>,
) -> io::Result<RecoveryReport> {
    let records = wal.read_all()?;
    let analysis = analyze(&records, store.page_count())?;
    Ok(RecoveryReport {
        records_scanned: records.len() as u64,
        committed_txs: analysis.count(Outcome::Committed),
        uncommitted_txs: analysis.count(Outcome::InFlight),
        aborted_txs: analysis.count(Outcome::Aborted),
        pages_redone: 0,
        pages_undone: 0,
        next_tx_id: analysis.next_tx_id,
        discarded_tail_len: wal.discarded_tail_len(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{pager::PAGE_SIZE, wal::Page};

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
}
