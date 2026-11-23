//! SQLite-backed [`StateIndex`] implementation.

use std::path::Path;
use std::sync::Mutex;

use meari_core::index::{IndexError, IndexMutation, SearchQuery, StateIndex};
use meari_core::model::{EntryRecord, TaggedHash};
use rusqlite::Connection;

use crate::schema::INITIAL_SCHEMA_SQL;

/// Default local index backed by a single WAL-mode `SQLite` database.
pub struct SqliteStateIndex {
    conn: Mutex<Connection>,
}

impl SqliteStateIndex {
    /// Opens (or creates) a `SQLite` state database at `path` and ensures schema initialization.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let conn = Connection::open(path).map_err(|e| IndexError::Backend(e.to_string()))?;
        Self::init(conn)
    }

    /// Opens an in-memory `SQLite` state database for unit and integration tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn open_in_memory() -> Result<Self, IndexError> {
        let conn = Connection::open_in_memory().map_err(|e| IndexError::Backend(e.to_string()))?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, IndexError> {
        conn.execute_batch(INITIAL_SCHEMA_SQL)
            .map_err(|e| IndexError::Backend(e.to_string()))?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        let guard = self
            .conn
            .lock()
            .map_err(|e| IndexError::Backend(format!("sqlite mutex poisoned: {e}")))?;
        f(&guard)
    }
}

impl StateIndex for SqliteStateIndex {
    fn get_entry(
        &self,
        _vault_id: &str,
        _parent_dir: &str,
        _name: &str,
    ) -> Result<Option<EntryRecord>, IndexError> {
        todo!("M1: implement SQLite point lookup by (vault_id, parent_dir, name)")
    }

    fn list_dir(&self, _vault_id: &str, _parent_dir: &str) -> Result<Vec<EntryRecord>, IndexError> {
        todo!("M1: implement SQLite direct-child listing ordered by is_dir DESC, name ASC")
    }

    fn search_by_name(
        &self,
        _vault_id: &str,
        _query: &SearchQuery,
    ) -> Result<Vec<EntryRecord>, IndexError> {
        todo!("M1: implement SQLite case-insensitive filename search")
    }

    fn contains_hash(&self, _hash: &TaggedHash) -> Result<bool, IndexError> {
        todo!("M1: implement SQLite reverse hash existence check")
    }

    fn apply_batch(
        &self,
        _vault_id: &str,
        _mutations: &[IndexMutation],
        _new_remote_etag: Option<&str>,
    ) -> Result<(), IndexError> {
        todo!("M1: implement atomic SQLite transaction batch commit")
    }
}
