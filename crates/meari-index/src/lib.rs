//! Local state index implementations (default: `SQLite` `WITHOUT ROWID` clustered B-Tree).
//!
//! Provides [`sqlite::SqliteStateIndex`], which implements both [`meari_core::index::StateIndex`]
//! and [`meari_core::index::IssueInbox`] over a single WAL-mode `SQLite` database.

pub mod schema;
pub mod sqlite;
