//! One writer, many readers: a [`Database`] behind a reader-writer lock.
//!
//! [`SharedDatabase`] wraps a database in an [`RwLock`] so many threads can
//! run `SELECT`s at the same time while writes go one at a time and never
//! overlap a read. A reader therefore always sees whole statements, never a
//! half-applied write. Wrap it in an [`Arc`](std::sync::Arc) to share it
//! between threads.
//!
//! ```
//! # use std::sync::Arc;
//! # let dir = std::env::temp_dir().join(format!("bedrock-shared-doc-{}", std::process::id()));
//! # let _ = std::fs::remove_dir_all(&dir);
//! # std::fs::create_dir(&dir).unwrap();
//! # let path = dir.join("doc.db");
//! use bedrock::shared::SharedDatabase;
//!
//! let db = Arc::new(SharedDatabase::create(&path).unwrap());
//! db.execute_sql("CREATE TABLE t (id INTEGER); INSERT INTO t VALUES (1)").unwrap();
//! let reader = {
//!     let db = Arc::clone(&db);
//!     std::thread::spawn(move || db.query("SELECT id FROM t").unwrap().rows.len())
//! };
//! assert_eq!(reader.join().unwrap(), 1);
//! # drop(db);
//! # let _ = std::fs::remove_dir_all(&dir);
//! ```

use std::{
    path::Path,
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use crate::{
    ast::Statement,
    engine::{Database, EngineError, ExecResult, QueryResult},
    parser::parse_sql,
};

/// A database many threads can read at once, with writes one at a time.
pub struct SharedDatabase {
    inner: RwLock<Database>,
}

impl SharedDatabase {
    /// Wrap an already open database.
    pub fn new(db: Database) -> SharedDatabase {
        SharedDatabase {
            inner: RwLock::new(db),
        }
    }

    /// Create a new database file, refusing to overwrite an existing path.
    pub fn create(path: impl AsRef<Path>) -> Result<SharedDatabase, EngineError> {
        Ok(SharedDatabase::new(Database::create(path)?))
    }

    /// Open an existing database file.
    pub fn open(path: impl AsRef<Path>) -> Result<SharedDatabase, EngineError> {
        Ok(SharedDatabase::new(Database::open(path)?))
    }

    /// Open the file at `path`, creating it first if it does not exist.
    pub fn open_or_create(path: impl AsRef<Path>) -> Result<SharedDatabase, EngineError> {
        Ok(SharedDatabase::new(Database::open_or_create(path)?))
    }

    /// A read guard: many may be held at once, and no writer runs while one
    /// is held. Use it for `SELECT`s and catalog reads.
    pub fn read(&self) -> RwLockReadGuard<'_, Database> {
        self.inner
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// A write guard: exclusive, waits for every reader and writer.
    pub fn write(&self) -> RwLockWriteGuard<'_, Database> {
        self.inner
            .write()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// A write guard if one is free right now, without waiting.
    pub fn try_write(&self) -> Option<RwLockWriteGuard<'_, Database>> {
        match self.inner.try_write() {
            Ok(guard) => Some(guard),
            Err(std::sync::TryLockError::Poisoned(poison)) => Some(poison.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }

    /// Run a single `SELECT` under a read lock, alongside other readers.
    pub fn query(&self, sql: &str) -> Result<QueryResult, EngineError> {
        self.read().query(sql)
    }

    /// Run one parsed statement: `SELECT` under a read lock, everything else
    /// under the write lock.
    pub fn execute(&self, statement: &Statement) -> Result<ExecResult, EngineError> {
        if matches!(statement, Statement::Select(_)) {
            self.read().execute_read(statement)
        } else {
            self.write().execute(statement)
        }
    }

    /// Run SQL text holding one or more statements. Each statement takes the
    /// read or write lock on its own, so readers are only shut out for the
    /// length of one write statement. The first error stops the rest.
    pub fn execute_sql(&self, sql: &str) -> Result<Vec<ExecResult>, EngineError> {
        let mut results = Vec::new();
        for statement in parse_sql(sql)? {
            results.push(self.execute(&statement)?);
        }
        Ok(results)
    }
}
