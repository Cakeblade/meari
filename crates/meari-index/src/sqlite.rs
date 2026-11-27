//! SQLite-backed [`StateIndex`] implementation.

use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use meari_core::index::{
    IndexError, IndexMutation, RemoteIdentity, SearchQuery, StateIndex, VaultRecord, VaultState,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use rusqlite::types::Value;
use rusqlite::{Connection, Params, Row, TransactionBehavior, params, params_from_iter};

use crate::schema::INITIAL_SCHEMA_SQL;

const SCHEMA_VERSION: i64 = 1;
const ENTRY_COLUMNS: &str =
    "parent_dir, name, is_dir, base_hash, local_hash, size, mtime_ns, sync_status";
const VAULT_COLUMNS: &str =
    "vault_id, local_path, remote_endpoint, remote_bucket, last_etag, filter_preset, state";

/// Default local index backed by a single WAL-mode `SQLite` database.
#[derive(Debug)]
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

    fn init(mut conn: Connection) -> Result<Self, IndexError> {
        conn.busy_timeout(Duration::from_secs(5)).map_err(backend)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(backend)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(backend)?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let version: i64 = transaction
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(backend)?;
        match version {
            0 => {
                transaction
                    .execute_batch(INITIAL_SCHEMA_SQL)
                    .map_err(backend)?;
                transaction
                    .pragma_update(None, "user_version", SCHEMA_VERSION)
                    .map_err(backend)?;
            }
            SCHEMA_VERSION => {}
            value => {
                return Err(IndexError::Backend(format!(
                    "unsupported schema version: {value}"
                )));
            }
        }
        transaction.commit().map_err(backend)?;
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

    fn register_vault(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), IndexError> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|error| IndexError::Backend(format!("sqlite mutex poisoned: {error}")))?;
        register_vault_transaction(&mut guard, vault_id, local_path, remote)
    }

    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError> {
        let sql = format!("SELECT {VAULT_COLUMNS} FROM vaults WHERE vault_id = ?1");
        self.with_connection(|conn| {
            let vaults = query_vaults(conn, &sql, [vault_id])?;
            Ok(vaults.into_iter().next())
        })
    }

    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError> {
        let sql = format!("SELECT {VAULT_COLUMNS} FROM vaults ORDER BY vault_id");
        self.with_connection(|conn| query_vaults(conn, &sql, []))
    }

    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM entries WHERE vault_id = ?1 ORDER BY parent_dir, name"
        );
        self.with_connection(|conn| {
            if !vault_exists(conn, vault_id)? {
                return Err(IndexError::VaultNotFound(vault_id.to_owned()));
            }
            query_entries(conn, &sql, [vault_id])
        })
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
    if !vault_exists(&transaction, vault_id)? {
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

fn register_vault_transaction(
    conn: &mut Connection,
    vault_id: &str,
    local_path: &str,
    remote: &RemoteIdentity,
) -> Result<(), IndexError> {
    let transaction = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(backend)?;
    if vault_exists(&transaction, vault_id)? {
        return Err(IndexError::VaultAlreadyExists(vault_id.to_owned()));
    }
    {
        let mut statement = transaction
            .prepare("SELECT local_path FROM vaults")
            .map_err(backend)?;
        let mut rows = statement.query([]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let existing_path: String = row.get(0).map_err(backend)?;
            if paths_overlap(local_path, &existing_path) {
                return Err(IndexError::OverlappingVaultPath(existing_path));
            }
        }
    }
    transaction
        .execute(
            "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket)
             VALUES (?1, ?2, ?3, ?4)",
            params![vault_id, local_path, remote.endpoint(), remote.bucket()],
        )
        .map_err(backend)?;
    transaction.commit().map_err(backend)
}

fn vault_exists(conn: &Connection, vault_id: &str) -> Result<bool, IndexError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM vaults WHERE vault_id = ?1)",
        [vault_id],
        |row| row.get(0),
    )
    .map_err(backend)
}

fn paths_overlap(left: &str, right: &str) -> bool {
    let left = path_components(left);
    let right = path_components(right);
    left.starts_with(&right) || right.starts_with(&left)
}

fn path_components(path: &str) -> Vec<&str> {
    path.split(['/', '\\'])
        .filter(|component| !component.is_empty())
        .collect()
}

fn query_vaults(
    conn: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Vec<VaultRecord>, IndexError> {
    let mut statement = conn.prepare(sql).map_err(backend)?;
    let mut rows = statement.query(params).map_err(backend)?;
    let mut vaults = Vec::new();
    while let Some(row) = rows.next().map_err(backend)? {
        vaults.push(row_to_vault(row)?);
    }
    Ok(vaults)
}

fn row_to_vault(row: &Row<'_>) -> Result<VaultRecord, IndexError> {
    let filter_preset: i64 = row.get("filter_preset").map_err(backend)?;
    let filter_preset = match filter_preset {
        0 => false,
        1 => true,
        value => {
            return Err(IndexError::Backend(format!(
                "invalid filter_preset value: {value}"
            )));
        }
    };
    let state: i64 = row.get("state").map_err(backend)?;
    let state = match state {
        0 => VaultState::Synced,
        1 => VaultState::Syncing,
        2 => VaultState::Hold,
        value => {
            return Err(IndexError::Backend(format!("invalid state value: {value}")));
        }
    };
    let endpoint: String = row.get("remote_endpoint").map_err(backend)?;
    let bucket: String = row.get("remote_bucket").map_err(backend)?;
    Ok(VaultRecord {
        vault_id: row.get("vault_id").map_err(backend)?,
        local_path: row.get("local_path").map_err(backend)?,
        remote: RemoteIdentity::new(&endpoint, &bucket),
        last_etag: row.get("last_etag").map_err(backend)?,
        filter_preset,
        state,
    })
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

#[cfg(test)]
mod tests {
    use super::{SqliteStateIndex, backend, paths_overlap};
    use meari_core::index::{IndexError, RemoteIdentity, StateIndex, VaultState};
    use rusqlite::{Connection, params};

    #[test]
    fn path_overlap_ignores_empty_components_and_preserves_case() {
        for (left, right, overlaps) in [
            ("/data//vault/", r"\data\vault\\sub", true),
            (r"C:\Users\me\Vault", "C:/Users//me/Vault/", true),
            ("/", "/data/vault", true),
            ("/data/vault", "/data/Vault", false),
            ("/data/vault", "/data/vault2", false),
        ] {
            assert_eq!(paths_overlap(left, right), overlaps, "{left}, {right}");
            assert_eq!(paths_overlap(right, left), overlaps, "{right}, {left}");
        }
    }

    #[test]
    fn vault_rows_decode_states_and_reject_invalid_codes() {
        let index = SqliteStateIndex::open_in_memory().expect("index");
        index
            .register_vault(
                "vault",
                "/vault",
                &RemoteIdentity::new("https://host", "bucket"),
            )
            .expect("register");
        for (filter, code, state) in [
            (0, 0, VaultState::Synced),
            (1, 1, VaultState::Syncing),
            (0, 2, VaultState::Hold),
        ] {
            index
                .with_connection(|conn| {
                    conn.execute(
                        "UPDATE vaults SET filter_preset = ?1, state = ?2",
                        params![filter, code],
                    )
                    .map_err(backend)
                })
                .expect("update codes");
            let vault = index.get_vault("vault").expect("get").expect("vault");
            assert_eq!(vault.filter_preset, filter == 1);
            assert_eq!(vault.state, state);
            assert_eq!(index.list_vaults().expect("list"), [vault]);
        }
        for (filter, state) in [(2, 0), (-1, 0), (1, 3), (1, -1)] {
            index
                .with_connection(|conn| {
                    conn.execute(
                        "UPDATE vaults SET filter_preset = ?1, state = ?2",
                        params![filter, state],
                    )
                    .map_err(backend)
                })
                .expect("update invalid codes");
            assert!(matches!(
                index.get_vault("vault"),
                Err(IndexError::Backend(_))
            ));
            assert!(matches!(index.list_vaults(), Err(IndexError::Backend(_))));
        }
    }

    #[test]
    fn current_schema_version_does_not_recreate_missing_tables() {
        let conn = Connection::open_in_memory().expect("connection");
        conn.pragma_update(None, "user_version", super::SCHEMA_VERSION)
            .expect("version");
        let index = SqliteStateIndex::init(conn).expect("open current version");
        let tables: i64 = index
            .with_connection(|conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
                    [],
                    |row| row.get(0),
                )
                .map_err(backend)
            })
            .expect("table count");
        assert_eq!(tables, 0, "opening version 1 must leave its schema intact");
    }

    #[test]
    fn failed_schema_creation_rolls_back_tables_and_version() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("state.db");
        let conn = Connection::open(&path).expect("connection");
        conn.execute_batch("CREATE VIEW entries AS SELECT 1")
            .expect("conflicting schema object");
        assert!(matches!(
            SqliteStateIndex::init(conn),
            Err(IndexError::Backend(_))
        ));

        let conn = Connection::open(path).expect("reopen");
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .expect("version");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'table'",
                [],
                |row| row.get(0),
            )
            .expect("table count");
        assert_eq!(version, 0);
        assert_eq!(
            tables, 0,
            "tables created before the failure must roll back"
        );
    }
}
