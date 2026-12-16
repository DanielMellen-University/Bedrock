//! Bedrock is an embedded relational database engine written in Rust.
//!
//! Open a file with [`engine::Database`] and run SQL with
//! [`engine::Database::execute_sql`]. The `bedrock` binary is a shell on top of
//! it. Snapshot reads are in [`mvcc`], shared access from threads in [`shared`],
//! and the Raft storage layer that Ballot can use in [`raftlog`]. See
//! `DESIGN.md` and `ROADMAP.md` for the design and milestones.

pub mod aggregate;
pub mod ast;
pub mod btree;
pub mod buffer_pool;
pub mod catalog;
pub mod engine;
pub mod eval;
pub mod index;
pub mod join;
pub mod lexer;
pub mod mvcc;
pub mod pager;
pub mod parser;
pub mod query;
pub mod raftlog;
pub mod recovery;
pub mod shared;
pub mod shell;
pub mod table;
pub mod types;
pub mod wal;

pub use ast::Statement;
pub use parser::{ParseError, parse_expression, parse_sql, parse_statement};

/// Returns the crate version from `Cargo.toml`.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_is_not_empty() {
        assert!(!version().is_empty());
    }
}
