//! SQLite-backed [`StateIndex`] implementation.

use std::path::Path;
use std::sync::Mutex;

use meari_core::index::{IndexError, IndexMutation, SearchQuery, StateIndex};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use rusqlite::types::Value;
use rusqlite::{Connection, Params, Row, params, params_from_iter};

use crate::schema::INITIAL_SCHEMA_SQL;

const ENTRY_COLUMNS: &str =
    "parent_dir, name, is_dir, base_hash, local_hash, size, mtime_ns, sync_status";

/// Default local index backed by a single WAL-mode `SQLite` database.
pub struct SqliteStateIndex {
    conn: Mutex<Connection>,
}

impl SqliteStateIndex {
    /// Opens (or creates) a `SQLite` state database at `path` and ensures schema initialization.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, IndexError> {
        let conn = Connection::open(path).map_err(backend)?;
        Self::init(conn)
    }

    /// Opens an in-memory `SQLite` state database for unit and integration tests.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn open_in_memory() -> Result<Self, IndexError> {
        let conn = Connection::open_in_memory().map_err(backend)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> Result<Self, IndexError> {
        conn.execute_batch(INITIAL_SCHEMA_SQL).map_err(backend)?;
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
        vault_id: &str,
        parent_dir: &str,
        name: &str,
    ) -> Result<Option<EntryRecord>, IndexError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS}
             FROM entries WHERE vault_id = ?1 AND parent_dir = ?2 AND name = ?3"
        );
        self.with_connection(|conn| {
            let entries = query_entries(conn, &sql, params![vault_id, parent_dir, name])?;
            Ok(entries.into_iter().next())
        })
    }

    fn list_dir(&self, vault_id: &str, parent_dir: &str) -> Result<Vec<EntryRecord>, IndexError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS}
             FROM entries WHERE vault_id = ?1 AND parent_dir = ?2
             ORDER BY is_dir DESC, name ASC"
        );
        self.with_connection(|conn| query_entries(conn, &sql, params![vault_id, parent_dir]))
    }

    fn search_by_name(
        &self,
        vault_id: &str,
        query: &SearchQuery,
    ) -> Result<Vec<EntryRecord>, IndexError> {
        let sql = format!(
            r"SELECT {ENTRY_COLUMNS}
              FROM entries WHERE vault_id = ?1
                AND name LIKE '%' || ?2 || '%' ESCAPE '\'
              ORDER BY parent_dir, name LIMIT ?3"
        );
        let keyword = escape_like_keyword(&query.keyword);
        let limit = i64::try_from(query.limit)
            .map_err(|error| IndexError::Backend(format!("search limit out of range: {error}")))?;
        self.with_connection(|conn| query_entries(conn, &sql, params![vault_id, keyword, limit]))
    }

    fn contains_hash(&self, hash: &TaggedHash) -> Result<bool, IndexError> {
        const SQL: &str = "SELECT EXISTS(SELECT 1 FROM entries WHERE base_hash = ?1)";
        self.with_connection(|conn| {
            conn.query_row(SQL, [hash.to_tagged_bytes()], |row| row.get(0))
                .map_err(backend)
        })
    }

    fn apply_batch(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
    ) -> Result<(), IndexError> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|error| IndexError::Backend(format!("sqlite mutex poisoned: {error}")))?;
        apply_batch_transaction(&mut guard, vault_id, mutations, new_remote_etag)
    }
}

fn query_entries(
    conn: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<EntryRecord>, IndexError> {
    let mut statement = conn.prepare(sql).map_err(backend)?;
    let mut rows = statement.query(params).map_err(backend)?;
    let mut entries = Vec::new();
    while let Some(row) = rows.next().map_err(backend)? {
        entries.push(row_to_entry(row)?);
    }
    Ok(entries)
}

fn apply_batch_transaction(
    conn: &mut Connection,
    vault_id: &str,
    mutations: &[IndexMutation],
    new_remote_etag: Option<&str>,
) -> Result<(), IndexError> {
    const UPSERT_SQL: &str = "INSERT INTO entries
            (vault_id, parent_dir, name, is_dir, base_hash, local_hash, size, mtime_ns, sync_status)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ON CONFLICT(vault_id, parent_dir, name) DO UPDATE SET
                is_dir = excluded.is_dir,
                base_hash = excluded.base_hash,
                local_hash = excluded.local_hash,
                size = excluded.size,
                mtime_ns = excluded.mtime_ns,
                sync_status = excluded.sync_status";
    const REMOVE_SQL: &str =
        "DELETE FROM entries WHERE vault_id = ?1 AND parent_dir = ?2 AND name = ?3";
    let transaction = conn.transaction().map_err(backend)?;
    let vault_exists: bool = transaction
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM vaults WHERE vault_id = ?1)",
            [vault_id],
            |row| row.get(0),
        )
        .map_err(backend)?;
    if !vault_exists {
        return Err(IndexError::VaultNotFound(vault_id.to_owned()));
    }

    for mutation in mutations {
        match mutation {
            IndexMutation::Upsert(entry) => {
                let values = entry_to_values(vault_id, entry)?;
                transaction
                    .execute(UPSERT_SQL, params_from_iter(values))
                    .map_err(backend)?;
            }
            IndexMutation::Remove { parent_dir, name } => {
                transaction
                    .execute(REMOVE_SQL, params![vault_id, parent_dir, name])
                    .map_err(backend)?;
            }
        }
    }
    if let Some(etag) = new_remote_etag {
        transaction
            .execute(
                "UPDATE vaults SET last_etag = ?2 WHERE vault_id = ?1",
                params![vault_id, etag],
            )
            .map_err(backend)?;
    }
    transaction.commit().map_err(backend)
}

fn row_to_entry(row: &Row<'_>) -> Result<EntryRecord, IndexError> {
    let is_dir: i64 = row.get("is_dir").map_err(backend)?;
    let is_dir = match is_dir {
        0 => false,
        1 => true,
        value => {
            return Err(IndexError::Backend(format!(
                "invalid is_dir value: {value}"
            )));
        }
    };
    let size: i64 = row.get("size").map_err(backend)?;
    let size = u64::try_from(size)
        .map_err(|error| IndexError::Backend(format!("entry size out of range: {error}")))?;
    let status: i64 = row.get("sync_status").map_err(backend)?;
    let status = status_from_code(status)?;
    let base_hash: Option<Vec<u8>> = row.get("base_hash").map_err(backend)?;
    let local_hash: Option<Vec<u8>> = row.get("local_hash").map_err(backend)?;
    Ok(EntryRecord {
        parent_dir: row.get("parent_dir").map_err(backend)?,
        name: row.get("name").map_err(backend)?,
        is_dir,
        base_hash: decode_hash(base_hash.as_deref())?,
        local_hash: decode_hash(local_hash.as_deref())?,
        size,
        mtime_ns: row.get("mtime_ns").map_err(backend)?,
        status,
    })
}

fn decode_hash(bytes: Option<&[u8]>) -> Result<Option<TaggedHash>, IndexError> {
    bytes
        .map(|bytes| {
            TaggedHash::from_tagged_bytes(bytes)
                .ok_or_else(|| IndexError::Backend("invalid tagged hash bytes".to_owned()))
        })
        .transpose()
}

fn escape_like_keyword(keyword: &str) -> String {
    let mut escaped = String::new();
    for character in keyword.chars() {
        if matches!(character, '%' | '_' | '\\') {
            escaped.push('\\');
        }
        escaped.push(character);
    }
    escaped
}

fn entry_to_values(vault_id: &str, entry: &EntryRecord) -> Result<[Value; 9], IndexError> {
    let size = i64::try_from(entry.size)
        .map_err(|error| IndexError::Backend(format!("entry size out of range: {error}")))?;
    Ok([
        Value::Text(vault_id.to_owned()),
        Value::Text(entry.parent_dir.clone()),
        Value::Text(entry.name.clone()),
        Value::Integer(i64::from(entry.is_dir)),
        entry
            .base_hash
            .as_ref()
            .map_or(Value::Null, |hash| Value::Blob(hash.to_tagged_bytes())),
        entry
            .local_hash
            .as_ref()
            .map_or(Value::Null, |hash| Value::Blob(hash.to_tagged_bytes())),
        Value::Integer(size),
        Value::Integer(entry.mtime_ns),
        Value::Integer(status_to_code(entry.status)),
    ])
}

fn status_to_code(status: SyncStatus) -> i64 {
    match status {
        SyncStatus::Synced => 0,
        SyncStatus::Dirty => 1,
        SyncStatus::Conflict => 2,
        SyncStatus::Blocked => 3,
    }
}

fn status_from_code(code: i64) -> Result<SyncStatus, IndexError> {
    match code {
        0 => Ok(SyncStatus::Synced),
        1 => Ok(SyncStatus::Dirty),
        2 => Ok(SyncStatus::Conflict),
        3 => Ok(SyncStatus::Blocked),
        value => Err(IndexError::Backend(format!(
            "invalid sync_status value: {value}"
        ))),
    }
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "Result::map_err passes the owned SQLite error to this conversion function"
)]
fn backend(error: rusqlite::Error) -> IndexError {
    IndexError::Backend(error.to_string())
}
