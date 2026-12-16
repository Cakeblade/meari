//! Contract tests for SQLite schema v5 (`vaults.filter_gen`) and atomic filter-generation
//! guarded `StateIndex::apply_batch_for_filter_gen` (`docs/data-spec.md` §3,
//! `docs/modules/daemon/interface.md` §2, `docs/reviews/post-m7-audit.md` P2-A).
//! Written by the lead before implementation; workers must not edit this file.

use std::path::Path;

use meari_core::index::{
    IndexError, IndexMutation, IssueInbox as _, RemoteIdentity, RoundRecord, StateIndex as _,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash, hash_algo};
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::Connection;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const VAULT: &str = "papers";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://r2.example.com", "meari-test")
}

fn hash(byte: u8) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, vec![byte; 32])
}

fn entry(parent: &str, name: &str, byte: u8) -> EntryRecord {
    EntryRecord {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash(byte)),
        local_hash: Some(hash(byte)),
        size: 4,
        mtime_ns: 1_760_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn raw_user_version(path: &Path) -> TestResult<i64> {
    let conn = Connection::open(path)?;
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn has_column(path: &Path, table: &str, column: &str) -> TestResult<bool> {
    let conn = Connection::open(path)?;
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Creates a v4 database directly using the v4 schema (without `vaults.filter_gen`).
fn v4_database(path: &Path) -> TestResult<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         CREATE TABLE vaults (
             vault_id TEXT PRIMARY KEY,
             local_path TEXT NOT NULL UNIQUE,
             remote_endpoint TEXT NOT NULL,
             remote_bucket TEXT NOT NULL,
             last_etag TEXT,
             filter_preset INTEGER NOT NULL DEFAULT 1,
             state INTEGER NOT NULL DEFAULT 0,
             last_synced_at_ms INTEGER,
             last_error TEXT,
             watch_error TEXT,
             trash_state INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE entries (
             vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
             parent_dir TEXT NOT NULL,
             name TEXT NOT NULL,
             is_dir INTEGER NOT NULL,
             base_hash BLOB,
             local_hash BLOB,
             size INTEGER NOT NULL,
             mtime_ns INTEGER NOT NULL,
             sync_status INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (vault_id, parent_dir, name)
         ) WITHOUT ROWID;
         CREATE TABLE inbox_issues (
             issue_id INTEGER PRIMARY KEY AUTOINCREMENT,
             vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
             kind INTEGER NOT NULL,
             target_path TEXT NOT NULL,
             detail_msg TEXT NOT NULL,
             approval_token TEXT,
             requested_action INTEGER,
             resolution INTEGER,
             created_at_ms INTEGER NOT NULL,
             excludable INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE blocked_paths (
             vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
             path TEXT NOT NULL,
             reason TEXT NOT NULL,
             PRIMARY KEY (vault_id, path)
         ) WITHOUT ROWID;
         CREATE TABLE vault_exclusions (
             vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
             pattern TEXT NOT NULL COLLATE NOCASE,
             PRIMARY KEY (vault_id, pattern)
         ) WITHOUT ROWID;
         INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, filter_preset)
         VALUES ('papers', '/vaults/papers', 'https://r2.example.com', 'meari-test', 1);
         INSERT INTO vault_exclusions (vault_id, pattern) VALUES ('papers', '*.log');
         PRAGMA user_version = 4;",
    )?;
    Ok(conn)
}

#[test]
fn v4_database_migrates_to_v5_with_backup_and_preserves_data() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.db");
    drop(SqliteStateIndex::open(&fresh)?);
    assert_eq!(raw_user_version(&fresh)?, 5);
    assert!(has_column(&fresh, "vaults", "filter_gen")?);
    assert!(!dir.path().join("fresh.db.v4-backup").exists());

    let v4_path = dir.path().join("v4.db");
    let writer = v4_database(&v4_path)?;
    let index = SqliteStateIndex::open(&v4_path)?;
    drop(writer);
    let vault = index.get_vault(VAULT)?.ok_or("vault missing")?;
    assert_eq!(vault.filter_gen, 0);
    assert_eq!(index.list_exclusions(VAULT)?, vec!["*.log"]);
    drop(index);

    assert_eq!(raw_user_version(&v4_path)?, 5);
    let backup = dir.path().join("v4.db.v4-backup");
    assert_eq!(raw_user_version(&backup)?, 4);
    assert!(!has_column(&backup, "vaults", "filter_gen")?);

    // Future schema version 6 is rejected.
    Connection::open(&fresh)?.execute_batch("PRAGMA user_version = 6")?;
    assert!(matches!(
        SqliteStateIndex::open(&fresh),
        Err(IndexError::Backend(_))
    ));
    Ok(())
}

#[test]
fn filter_gen_increments_on_every_filter_change_and_guards_apply_batch() -> TestResult {
    let index = SqliteStateIndex::open_in_memory()?;
    index.register_vault(VAULT, "/vaults/papers", &remote())?;
    let g0 = index.get_vault(VAULT)?.ok_or("vault")?.filter_gen;
    assert_eq!(g0, 0);

    // Adding a new rule increments filter_gen; idempotent duplicate does not regress.
    index.add_exclusion(VAULT, "/notes.txt")?;
    let g1 = index.get_vault(VAULT)?.ok_or("vault")?.filter_gen;
    assert!(g1 > g0, "add_exclusion must advance filter_gen");

    // Removing the rule increments filter_gen again (closing the ABA window).
    index.remove_exclusion(VAULT, "/notes.txt")?;
    let g2 = index.get_vault(VAULT)?.ok_or("vault")?.filter_gen;
    assert!(g2 > g1, "remove_exclusion must advance filter_gen");

    // Toggling filter_preset increments filter_gen.
    index.set_filter_preset(VAULT, false)?;
    let g3 = index.get_vault(VAULT)?.ok_or("vault")?.filter_gen;
    assert!(g3 > g2, "set_filter_preset must advance filter_gen");

    // exclude_hold_issue increments filter_gen.
    index.record_round(
        VAULT,
        &RoundRecord::NeedsApproval {
            at_ms: 100,
            token: "tok-1".to_owned(),
            target_path: "build_out".to_owned(),
            detail: "mass create".to_owned(),
            excludable: true,
        },
    )?;
    let hold_id = index
        .list_issues(false)?
        .first()
        .ok_or("missing hold")?
        .issue_id;
    index.exclude_hold_issue(hold_id)?;
    let g4 = index.get_vault(VAULT)?.ok_or("vault")?.filter_gen;
    assert!(g4 > g3, "exclude_hold_issue must advance filter_gen");

    // Matching filter_gen preserves local_hash in apply_batch_for_filter_gen.
    index.apply_batch_for_filter_gen(
        VAULT,
        &[IndexMutation::Upsert(entry("", "a.txt", 1))],
        Some("etag-1"),
        g4,
    )?;
    let a = index.get_entry(VAULT, "", "a.txt")?.ok_or("a.txt")?;
    assert_eq!(a.local_hash, Some(hash(1)));

    // Stale filter_gen (g0 != g4) strips local_hash on Upsert while keeping base_hash & etag.
    index.apply_batch_for_filter_gen(
        VAULT,
        &[IndexMutation::Upsert(entry("", "b.txt", 2))],
        Some("etag-2"),
        g0,
    )?;
    let b = index.get_entry(VAULT, "", "b.txt")?.ok_or("b.txt")?;
    assert_eq!(b.base_hash, Some(hash(2)));
    assert_eq!(b.local_hash, None, "stale generation must strip local_hash");
    assert_eq!(
        index.get_vault(VAULT)?.ok_or("vault")?.last_etag.as_deref(),
        Some("etag-2")
    );
    Ok(())
}
