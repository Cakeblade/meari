//! SQLite-backed [`StateIndex`] implementation.

use std::borrow::Cow;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use meari_core::builtin::ExclusionRule;
use meari_core::index::{
    BlockedPath, ConflictCopyRecord, IndexError, IndexMutation, IssueResolution, RemoteIdentity,
    RoundRecord, SearchQuery, StateIndex, TrashCheck, VaultRecord, VaultState,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use rusqlite::types::Value;
use rusqlite::{
    Connection, Params, Row, Transaction, TransactionBehavior, params, params_from_iter,
};

use crate::schema::{
    INITIAL_SCHEMA_SQL, MIGRATE_V1_SQL, MIGRATE_V2_SQL, MIGRATE_V3_SQL, MIGRATE_V4_SQL,
};

mod blocked;
mod exclusions;
mod inbox;

const SCHEMA_VERSION: i64 = 5;
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
const ENTRY_COLUMNS: &str =
    "parent_dir, name, is_dir, base_hash, local_hash, size, mtime_ns, sync_status";
const VAULT_COLUMNS: &str = "vault_id, local_path, remote_endpoint, remote_bucket, last_etag,
                            filter_preset, state, last_synced_at_ms, last_error, watch_error,
                            filter_gen";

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
        conn.busy_timeout(BUSY_TIMEOUT).map_err(backend)?;
        conn.pragma_update(None, "foreign_keys", true)
            .map_err(backend)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(backend)?;
        initialize_schema(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Acquires the database connection mutex and runs `f` against it.
    pub fn with_connection<T>(
        &self,
        f: impl FnOnce(&Connection) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        let guard = self.lock_connection()?;
        f(&guard)
    }

    fn with_read_transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        let mut guard = self.lock_connection()?;
        let transaction = guard
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(backend)?;
        let result = f(&transaction)?;
        transaction.commit().map_err(backend)?;
        Ok(result)
    }

    fn with_write_transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, IndexError>,
    ) -> Result<T, IndexError> {
        let mut guard = self.lock_connection()?;
        // Acquire the SQLite write lock up front so concurrent connections wait up to
        // BUSY_TIMEOUT instead of failing mid-transaction with SQLITE_BUSY on upgrade.
        let transaction = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        let result = f(&transaction)?;
        transaction.commit().map_err(backend)?;
        Ok(result)
    }

    fn lock_connection(&self) -> Result<MutexGuard<'_, Connection>, IndexError> {
        self.conn
            .lock()
            .map_err(|error| IndexError::Backend(format!("sqlite mutex poisoned: {error}")))
    }
}

fn initialize_schema(conn: &mut Connection) -> Result<(), IndexError> {
    loop {
        let version = schema_version(conn)?;
        let (next_version, sql) = match version {
            0 => (SCHEMA_VERSION, INITIAL_SCHEMA_SQL),
            1 => (2, MIGRATE_V1_SQL),
            2 => (3, MIGRATE_V2_SQL),
            3 => (4, MIGRATE_V3_SQL),
            4 => (SCHEMA_VERSION, MIGRATE_V4_SQL),
            SCHEMA_VERSION => return Ok(()),
            value => return Err(unsupported_schema_version(value)),
        };
        if version != 0 {
            backup_schema(conn, version)?;
        }

        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(backend)?;
        // If another opener migrated first, restart so the next step gets its own backup.
        if schema_version(&transaction)? != version {
            continue;
        }
        transaction.execute_batch(sql).map_err(backend)?;
        transaction
            .pragma_update(None, "user_version", next_version)
            .map_err(backend)?;
        transaction.commit().map_err(backend)?;
    }
}

fn schema_version(conn: &Connection) -> Result<i64, IndexError> {
    conn.pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(backend)
}

fn backup_schema(conn: &Connection, version: i64) -> Result<(), IndexError> {
    let Some(path) = conn.path().filter(|path| !path.is_empty()) else {
        return Ok(());
    };
    let backup = with_name_suffix(Path::new(path), &format!(".v{version}-backup"));

    // Hold the write lock on another connection so concurrent opens wait for the backup to finish
    // and VACUUM can read the WAL on this connection outside a transaction.
    let mut lock_conn = Connection::open(path).map_err(backend)?;
    lock_conn.busy_timeout(BUSY_TIMEOUT).map_err(backend)?;
    let lock = lock_conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(backend)?;
    if schema_version(&lock)? == version {
        vacuum_backup(conn, &backup)?;
    }
    lock.commit().map_err(backend)
}

/// `state.db` + `.v1-backup` → `state.db.v1-backup`, next to the original.
fn with_name_suffix(path: &Path, suffix: &str) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(suffix);
    path.with_file_name(name)
}

/// Writes the backup under a temporary name and renames it into place, so a crash mid-backup
/// never leaves a partial file under the final name. The caller holds the database write lock,
/// which keeps other processes out of this function.
fn vacuum_backup(conn: &Connection, backup: &Path) -> Result<(), IndexError> {
    let backup_error = |what: &str, error: std::io::Error| {
        IndexError::Backend(format!("{what} {}: {error}", backup.display()))
    };
    if backup
        .try_exists()
        .map_err(|error| backup_error("check backup", error))?
    {
        return Ok(());
    }
    let partial = with_name_suffix(backup, ".partial");
    // A leftover partial file comes from a crash during an earlier backup.
    match fs::remove_file(&partial) {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(backup_error("remove stale partial backup for", error)),
    }
    let partial_path = partial
        .to_str()
        .ok_or_else(|| IndexError::Backend("backup path is not valid UTF-8".to_owned()))?;
    conn.execute("VACUUM INTO ?1", [partial_path])
        .map_err(backend)?;
    fs::rename(&partial, backup).map_err(|error| backup_error("finish backup", error))
}

fn unsupported_schema_version(version: i64) -> IndexError {
    IndexError::Backend(format!("unsupported schema version: {version}"))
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
        self.with_write_transaction(|transaction| {
            require_vault(transaction, vault_id)?;
            apply_batch_transaction(transaction, vault_id, mutations, new_remote_etag, false)
        })
    }

    fn apply_batch_for_filter_gen(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
        expected_filter_gen: i64,
    ) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            // If filter rules changed while this round was in flight, strip local_hash on upserts
            // so the next scan re-evaluates and re-hashes affected entries under the new filter.
            let current_gen = vault_filter_gen(transaction, vault_id)?;
            let strip_local_hash = current_gen != expected_filter_gen;
            apply_batch_transaction(
                transaction,
                vault_id,
                mutations,
                new_remote_etag,
                strip_local_hash,
            )
        })
    }

    fn register_vault_with_filter(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
        filter_preset: bool,
    ) -> Result<(), IndexError> {
        validate_vault_path(local_path)?;
        self.with_write_transaction(|transaction| {
            register_vault_transaction(transaction, vault_id, local_path, remote, filter_preset)
        })
    }

    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError> {
        let sql = format!("SELECT {VAULT_COLUMNS} FROM vaults WHERE vault_id = ?1");
        self.with_connection(|conn| {
            let vaults = query_vaults(conn, &sql, [vault_id])?;
            Ok(vaults.into_iter().next())
        })
    }

    fn vault_filter(
        &self,
        vault_id: &str,
    ) -> Result<Option<(VaultRecord, Vec<String>)>, IndexError> {
        let sql = format!("SELECT {VAULT_COLUMNS} FROM vaults WHERE vault_id = ?1");
        self.with_read_transaction(|transaction| {
            let Some(vault) = query_vaults(transaction, &sql, [vault_id])?
                .into_iter()
                .next()
            else {
                return Ok(None);
            };
            let rules = exclusions::list(transaction, vault_id)?;
            Ok(Some((vault, rules)))
        })
    }

    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError> {
        let sql = format!("SELECT {VAULT_COLUMNS} FROM vaults ORDER BY vault_id");
        self.with_connection(|conn| query_vaults(conn, &sql, []))
    }

    fn remove_vault(&self, vault_id: &str) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            let deleted = transaction
                .execute("DELETE FROM vaults WHERE vault_id = ?1", [vault_id])
                .map_err(backend)?;
            if deleted == 0 {
                return Err(IndexError::VaultNotFound(vault_id.to_owned()));
            }
            Ok(())
        })
    }

    fn list_exclusions(&self, vault_id: &str) -> Result<Vec<String>, IndexError> {
        self.with_connection(|conn| exclusions::list(conn, vault_id))
    }

    fn add_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError> {
        let rule = ExclusionRule::parse(pattern)?;
        self.with_write_transaction(|transaction| exclusions::add(transaction, vault_id, &rule))
    }

    fn remove_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError> {
        let rule = ExclusionRule::parse(pattern)?;
        self.with_write_transaction(|transaction| exclusions::remove(transaction, vault_id, &rule))
    }

    fn set_filter_preset(&self, vault_id: &str, enabled: bool) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            exclusions::set_filter_preset(transaction, vault_id, enabled)
        })
    }

    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS} FROM entries WHERE vault_id = ?1 ORDER BY parent_dir, name"
        );
        self.with_connection(|conn| {
            require_vault(conn, vault_id)?;
            query_entries(conn, &sql, [vault_id])
        })
    }

    fn record_round(&self, vault_id: &str, record: &RoundRecord) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            require_vault(transaction, vault_id)?;
            match record {
                RoundRecord::Completed {
                    at_ms,
                    conflict_copies,
                    trash,
                    blocked,
                } => record_completed(
                    transaction,
                    vault_id,
                    *at_ms,
                    conflict_copies,
                    trash.as_ref(),
                    blocked.as_deref(),
                ),
                RoundRecord::NeedsApproval {
                    at_ms,
                    token,
                    target_path,
                    detail,
                    excludable,
                } => record_needs_approval(
                    transaction,
                    vault_id,
                    *at_ms,
                    token,
                    target_path,
                    detail,
                    *excludable,
                ),
                RoundRecord::Failed { message } => {
                    transaction
                        .execute(
                            "UPDATE vaults SET last_error = ?2 WHERE vault_id = ?1",
                            params![vault_id, message],
                        )
                        .map_err(backend)?;
                    Ok(())
                }
            }
        })
    }

    fn set_watch_error(&self, vault_id: &str, error: Option<&str>) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            require_vault(transaction, vault_id)?;
            transaction
                .execute(
                    "UPDATE vaults SET watch_error = ?2 WHERE vault_id = ?1",
                    params![vault_id, error],
                )
                .map_err(backend)?;
            Ok(())
        })
    }
}

fn record_completed(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    conflict_copies: &[ConflictCopyRecord],
    trash: Option<&TrashCheck>,
    blocked: Option<&[BlockedPath]>,
) -> Result<(), IndexError> {
    transaction
        .execute(
            "UPDATE vaults SET state = 0, last_synced_at_ms = ?2, last_error = NULL WHERE vault_id = ?1",
            params![vault_id, at_ms],
        )
        .map_err(backend)?;
    if let Some(issue) = inbox::open_hold(transaction, vault_id)? {
        inbox::close_issue(transaction, issue.issue_id, IssueResolution::Completed)?;
    }
    for copy in conflict_copies {
        inbox::insert_conflict(transaction, vault_id, at_ms, copy)?;
    }
    if let Some(check) = trash {
        record_trash_check(transaction, vault_id, at_ms, check)?;
    }
    if let Some(paths) = blocked {
        blocked::replace_paths(transaction, vault_id, at_ms, paths)?;
    }
    Ok(())
}

fn record_trash_check(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    check: &TrashCheck,
) -> Result<(), IndexError> {
    let trash_state: i64 = transaction
        .query_row(
            "SELECT trash_state FROM vaults WHERE vault_id = ?1",
            [vault_id],
            |row| row.get(0),
        )
        .map_err(backend)?;
    match (check.over_limit, trash_state) {
        (true, 0) => inbox::insert_trash_threshold(transaction, vault_id, at_ms, &check.detail)?,
        (false, 1) => {
            if let Some(issue) = inbox::open_trash_threshold(transaction, vault_id)? {
                inbox::close_issue(transaction, issue.issue_id, IssueResolution::Completed)?;
            }
        }
        (true, 1) | (false, 0) => return Ok(()),
        (_, value) => {
            return Err(IndexError::Backend(format!(
                "invalid trash_state value: {value}"
            )));
        }
    }
    transaction
        .execute(
            "UPDATE vaults SET trash_state = ?2 WHERE vault_id = ?1",
            params![vault_id, i64::from(check.over_limit)],
        )
        .map_err(backend)?;
    Ok(())
}

fn record_needs_approval(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    token: &str,
    target_path: &str,
    detail: &str,
    excludable: bool,
) -> Result<(), IndexError> {
    transaction
        .execute(
            "UPDATE vaults SET state = 2, last_error = NULL WHERE vault_id = ?1",
            [vault_id],
        )
        .map_err(backend)?;
    if let Some(issue) = inbox::open_hold(transaction, vault_id)? {
        if issue.approval_token.as_deref() == Some(token)
            && issue.target_path == target_path
            && issue.excludable == excludable
        {
            return Ok(());
        }
        inbox::close_issue(transaction, issue.issue_id, IssueResolution::Superseded)?;
    }
    inbox::insert_hold(
        transaction,
        vault_id,
        at_ms,
        token,
        target_path,
        detail,
        excludable,
    )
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

fn vault_filter_gen(conn: &Connection, vault_id: &str) -> Result<i64, IndexError> {
    match conn.query_row(
        "SELECT filter_gen FROM vaults WHERE vault_id = ?1",
        [vault_id],
        |row| row.get(0),
    ) {
        Ok(generation) => Ok(generation),
        Err(rusqlite::Error::QueryReturnedNoRows) => {
            Err(IndexError::VaultNotFound(vault_id.to_owned()))
        }
        Err(error) => Err(backend(error)),
    }
}

fn apply_batch_transaction(
    transaction: &Transaction<'_>,
    vault_id: &str,
    mutations: &[IndexMutation],
    new_remote_etag: Option<&str>,
    strip_local_hash: bool,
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

    for mutation in mutations {
        match mutation {
            IndexMutation::Upsert(entry) => {
                let values = entry_to_values(vault_id, entry, strip_local_hash)?;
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
    Ok(())
}

fn validate_vault_path(path: &str) -> Result<(), IndexError> {
    let normalized = strip_extended_path_prefix(path);
    let rooted = normalized.starts_with(['/', '\\'])
        || (starts_with_drive(&normalized)
            && matches!(normalized.as_bytes().get(2), Some(b'/' | b'\\')));
    // A bare root has no components and would overlap every other vault path.
    let has_components = path_components(&normalized).next().is_some();
    if !rooted
        || !has_components
        || path_components(&normalized).any(|component| matches!(component, "." | ".."))
    {
        return Err(IndexError::InvalidVaultPath(path.to_owned()));
    }
    Ok(())
}

fn register_vault_transaction(
    transaction: &Transaction<'_>,
    vault_id: &str,
    local_path: &str,
    remote: &RemoteIdentity,
    filter_preset: bool,
) -> Result<(), IndexError> {
    if vault_exists(transaction, vault_id)? {
        return Err(IndexError::VaultAlreadyExists(vault_id.to_owned()));
    }
    {
        let mut statement = transaction
            .prepare("SELECT local_path FROM vaults")
            .map_err(backend)?;
        let mut rows = statement.query([]).map_err(backend)?;
        while let Some(row) = rows.next().map_err(backend)? {
            let existing_path: String = row.get(0).map_err(backend)?;
            if paths_overlap(local_path, &existing_path, cfg!(windows)) {
                return Err(IndexError::OverlappingVaultPath(existing_path));
            }
        }
    }
    transaction
        .execute(
            "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, filter_preset)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                vault_id,
                local_path,
                remote.endpoint(),
                remote.bucket(),
                i64::from(filter_preset),
            ],
        )
        .map_err(backend)?;
    Ok(())
}

fn require_vault(conn: &Connection, vault_id: &str) -> Result<(), IndexError> {
    if vault_exists(conn, vault_id)? {
        Ok(())
    } else {
        Err(IndexError::VaultNotFound(vault_id.to_owned()))
    }
}

fn vault_exists(conn: &Connection, vault_id: &str) -> Result<bool, IndexError> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM vaults WHERE vault_id = ?1)",
        [vault_id],
        |row| row.get(0),
    )
    .map_err(backend)
}

fn paths_overlap(left: &str, right: &str, ignore_case: bool) -> bool {
    let left = strip_extended_path_prefix(left);
    let right = strip_extended_path_prefix(right);
    // Zip stops at the shorter path, so matching pairs imply containment in either direction.
    path_components(&left)
        .zip(path_components(&right))
        .all(|(left, right)| {
            if ignore_case {
                left.to_lowercase() == right.to_lowercase()
            } else {
                left == right
            }
        })
}

fn strip_extended_path_prefix(path: &str) -> Cow<'_, str> {
    let Some(rest) = path.strip_prefix(r"\\?\") else {
        return Cow::Borrowed(path);
    };
    if starts_with_drive(rest) {
        return Cow::Borrowed(rest);
    }
    if let Some((prefix, tail)) = rest.split_at_checked(4)
        && prefix.eq_ignore_ascii_case(r"UNC\")
    {
        return Cow::Owned(format!(r"\\{tail}"));
    }
    Cow::Borrowed(path)
}

fn starts_with_drive(path: &str) -> bool {
    matches!(path.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic())
}

fn path_components(path: &str) -> impl Iterator<Item = &str> {
    path.split(['/', '\\'])
        .filter(|component| !component.is_empty())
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
        last_synced_at_ms: row.get("last_synced_at_ms").map_err(backend)?,
        last_error: row.get("last_error").map_err(backend)?,
        watch_error: row.get("watch_error").map_err(backend)?,
        filter_gen: row.get("filter_gen").map_err(backend)?,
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

fn entry_to_values(
    vault_id: &str,
    entry: &EntryRecord,
    strip_local_hash: bool,
) -> Result<[Value; 9], IndexError> {
    let size = i64::try_from(entry.size)
        .map_err(|error| IndexError::Backend(format!("entry size out of range: {error}")))?;
    let local_hash = if strip_local_hash {
        Value::Null
    } else {
        entry
            .local_hash
            .as_ref()
            .map_or(Value::Null, |hash| Value::Blob(hash.to_tagged_bytes()))
    };
    Ok([
        Value::Text(vault_id.to_owned()),
        Value::Text(entry.parent_dir.clone()),
        Value::Text(entry.name.clone()),
        Value::Integer(i64::from(entry.is_dir)),
        entry
            .base_hash
            .as_ref()
            .map_or(Value::Null, |hash| Value::Blob(hash.to_tagged_bytes())),
        local_hash,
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
    use std::sync::Barrier;
    use std::thread;

    use super::{
        SqliteStateIndex, backend, paths_overlap, schema_version, strip_extended_path_prefix,
        validate_vault_path,
    };
    use meari_core::index::{IndexError, RemoteIdentity, StateIndex, VaultState};
    use rusqlite::{Connection, params};

    #[test]
    fn path_overlap_ignores_empty_components() {
        for (left, right, overlaps) in [
            ("/data//vault/", r"\data\vault\\sub", true),
            (r"C:\Users\me\Vault", "C:/Users//me/Vault/", true),
            ("/", "/data/vault", true),
            ("/data/vault", "/data/vault2", false),
            (r"\\?\unc\server\share", r"\\server\share\vault", true),
        ] {
            for ignore_case in [false, true] {
                assert_eq!(
                    paths_overlap(left, right, ignore_case),
                    overlaps,
                    "{left}, {right}"
                );
                assert_eq!(
                    paths_overlap(right, left, ignore_case),
                    overlaps,
                    "{right}, {left}"
                );
            }
        }
    }

    #[test]
    fn path_overlap_obeys_case_rule() {
        for (left, right) in [
            ("/data/vault", "/data/Vault"),
            (r"C:\Données", r"\\?\c:\DONNÉES\sub"),
        ] {
            assert!(!paths_overlap(left, right, false), "{left}, {right}");
            assert!(paths_overlap(left, right, true), "{left}, {right}");
        }
    }

    #[test]
    fn extended_prefixes_are_stripped_from_drive_and_unc_paths() {
        for (path, normalized) in [
            (r"\\?\unc\server\share", r"\\server\share"),
            (r"\\?\C:", "C:"),
            (r"\\?\c:/vault", "c:/vault"),
            (r"\\?\Volume{0f1e}\vault", r"\\?\Volume{0f1e}\vault"),
        ] {
            assert_eq!(strip_extended_path_prefix(path), normalized, "{path}");
        }
    }

    #[test]
    fn vault_path_validation_checks_the_root_after_stripping_prefixes() {
        for path in [
            r"\\?\C:",
            r"\\?\C:vault",
            r"\\?\unc\server\..\vault",
            "1:/vault",
            "É:/vault",
            r"\\",
            r"\\?\unc\",
            "//",
        ] {
            let result = validate_vault_path(path);
            assert!(
                matches!(&result, Err(IndexError::InvalidVaultPath(rejected)) if rejected == path),
                "{path}: {result:?}"
            );
        }
        for path in [
            "C:/",
            r"\\?\c:/vault",
            r"\\?\unc\server\share",
            r"\..hidden\.vault",
        ] {
            assert!(validate_vault_path(path).is_ok(), "{path}");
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
        for (filter, code, state) in [(0, 0, VaultState::Synced), (1, 2, VaultState::Hold)] {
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
        assert_eq!(tables, 0, "opening version 5 must leave its schema intact");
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

    #[test]
    fn concurrent_migrations_keep_both_backups_in_a_quoted_path() {
        let dir = tempfile::Builder::new()
            .prefix("meari's-")
            .tempdir()
            .expect("tempdir");
        let path = dir.path().join("state.db");
        let v1 = Connection::open(&path).expect("connection");
        v1.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA wal_autocheckpoint = 0;
             CREATE TABLE vaults (vault_id TEXT PRIMARY KEY, state INTEGER);
             CREATE TABLE inbox_issues (vault_id TEXT, kind INTEGER, target_path TEXT, resolved INTEGER);
             INSERT INTO vaults VALUES ('vault', 1);
             PRAGMA user_version = 1;",
        )
        .expect("v1 schema");

        let start = Barrier::new(2);
        thread::scope(|scope| {
            let first = scope.spawn(|| {
                start.wait();
                SqliteStateIndex::open(&path)
            });
            start.wait();
            let second = SqliteStateIndex::open(&path);
            first.join().expect("first thread").expect("first open");
            second.expect("second open");
        });

        assert_eq!(schema_version(&v1).expect("migrated version"), 5);
        for (version, expected_state) in [(1, 1), (2, 0), (3, 0), (4, 0)] {
            let backup = Connection::open(dir.path().join(format!("state.db.v{version}-backup")))
                .expect("backup");
            assert_eq!(schema_version(&backup).expect("backup version"), version);
            let state: i64 = backup
                .query_row("SELECT state FROM vaults", [], |row| row.get(0))
                .expect("backed up state");
            assert_eq!(state, expected_state);
        }
    }

    #[test]
    fn failed_migration_rolls_back_added_columns_and_state() {
        let mut conn = Connection::open_in_memory().expect("connection");
        conn.execute_batch(
            "CREATE TABLE vaults (state INTEGER);
             CREATE TABLE inbox_issues (vault_id TEXT, kind INTEGER, target_path TEXT, resolved INTEGER);
             INSERT INTO vaults VALUES (1);
             INSERT INTO inbox_issues VALUES ('vault', 3, 'a', 0), ('vault', 3, 'b', 0);
             PRAGMA user_version = 1;",
        )
        .expect("v1 schema with duplicate open holds");

        assert!(matches!(
            super::initialize_schema(&mut conn),
            Err(IndexError::Backend(_))
        ));
        assert_eq!(schema_version(&conn).expect("version"), 1);
        let columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('vaults')",
                [],
                |row| row.get(0),
            )
            .expect("column count");
        assert_eq!(columns, 1);
        let state: i64 = conn
            .query_row("SELECT state FROM vaults", [], |row| row.get(0))
            .expect("state");
        assert_eq!(state, 1);
    }

    #[test]
    fn failed_v3_migration_rolls_back_to_the_committed_v2_schema() {
        let mut conn = Connection::open_in_memory().expect("connection");
        conn.execute_batch(
            "CREATE TABLE vaults (vault_id TEXT PRIMARY KEY, state INTEGER);
             CREATE TABLE inbox_issues (vault_id TEXT, kind INTEGER, target_path TEXT, resolved INTEGER);
             CREATE TABLE blocked_paths (occupied INTEGER);
             PRAGMA user_version = 1;",
        )
        .expect("v1 schema with a conflicting table");

        assert!(matches!(
            super::initialize_schema(&mut conn),
            Err(IndexError::Backend(_))
        ));
        assert_eq!(schema_version(&conn).expect("version"), 2);
        let columns: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info('vaults') WHERE name = 'trash_state'",
                [],
                |row| row.get(0),
            )
            .expect("column count");
        assert_eq!(columns, 0);
    }
}
