//! Contract tests for schema v4, per-vault user exclusion rules, `filter_preset` updates,
//! `local_hash` invalidation, and atomic `exclude_hold_issue`
//! (`docs/data-spec.md` §3, `docs/modules/daemon/interface.md` §2, `docs/plans/M7.md` "M7-a 설계" a-02).
//! Written by the lead before implementation; workers must not edit this file.

use std::error::Error;
use std::path::Path;

use meari_core::builtin::{ExclusionRuleError, MAX_EXCLUSION_RULES};
use meari_core::index::{
    InboxIssue, IndexError, IndexMutation, IssueInbox as _, IssueKind, IssueResolution,
    RemoteIdentity, RoundRecord, StateIndex as _,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::{Connection, params};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const VAULT: &str = "papers";
const OTHER: &str = "notes";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "meari-test")
}

fn hash(byte: u8) -> TaggedHash {
    TaggedHash {
        algo: 1,
        digest: vec![byte; 32],
    }
}

fn entry(parent_dir: &str, name: &str, byte: u8) -> EntryRecord {
    EntryRecord {
        parent_dir: parent_dir.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash(byte)),
        local_hash: Some(hash(byte)),
        size: 128,
        mtime_ns: 1_700_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn hold_round(at_ms: i64, token: &str, target_path: &str, excludable: bool) -> RoundRecord {
    RoundRecord::NeedsApproval {
        at_ms,
        token: token.to_owned(),
        target_path: target_path.to_owned(),
        detail: format!("hold ({token}) under {target_path}"),
        excludable,
    }
}

fn raw_user_version(path: &Path) -> TestResult<i64> {
    let conn = Connection::open(path)?;
    Ok(conn.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

fn has_column(path: &Path, table: &str, column: &str) -> TestResult<bool> {
    let conn = Connection::open(path)?;
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get(0),
    )?;
    Ok(count == 1)
}

/// Builds a v3 database (as M5/M6 wrote it) with one vault, one entry, and one open hold issue.
fn v3_database(path: &Path) -> TestResult<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.execute_batch(
        r"
        CREATE TABLE vaults (
            vault_id          TEXT PRIMARY KEY,
            local_path        TEXT NOT NULL UNIQUE,
            remote_endpoint   TEXT NOT NULL,
            remote_bucket     TEXT NOT NULL,
            last_etag         TEXT,
            filter_preset     INTEGER NOT NULL DEFAULT 1,
            state             INTEGER NOT NULL DEFAULT 0,
            last_synced_at_ms INTEGER,
            last_error        TEXT,
            watch_error       TEXT,
            trash_state       INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE entries (
            vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
            parent_dir  TEXT NOT NULL,
            name        TEXT NOT NULL,
            is_dir      INTEGER NOT NULL,
            base_hash   BLOB,
            local_hash  BLOB,
            size        INTEGER NOT NULL DEFAULT 0,
            mtime_ns    INTEGER NOT NULL DEFAULT 0,
            sync_status INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (vault_id, parent_dir, name)
        ) WITHOUT ROWID;
        CREATE INDEX idx_entries_name ON entries (vault_id, name COLLATE NOCASE);
        CREATE INDEX idx_entries_hash ON entries (base_hash) WHERE base_hash IS NOT NULL;
        CREATE TABLE inbox_issues (
            issue_id         INTEGER PRIMARY KEY AUTOINCREMENT,
            vault_id         TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
            kind             INTEGER NOT NULL,
            target_path      TEXT NOT NULL,
            detail_msg       TEXT NOT NULL,
            created_at       INTEGER NOT NULL,
            resolved         INTEGER NOT NULL DEFAULT 0,
            approval_token   TEXT,
            requested_action INTEGER
        );
        CREATE UNIQUE INDEX idx_issues_open_hold ON inbox_issues (vault_id)
            WHERE kind = 3 AND resolved = 0;
        CREATE UNIQUE INDEX idx_issues_open_target ON inbox_issues (vault_id, kind, target_path)
            WHERE resolved = 0;
        CREATE TABLE blocked_paths (
            vault_id TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
            path     TEXT NOT NULL,
            reason   INTEGER NOT NULL,
            PRIMARY KEY (vault_id, path)
        ) WITHOUT ROWID;
        PRAGMA user_version = 3;
        ",
    )?;
    conn.execute(
        "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, last_etag, state)
         VALUES (?1, '/vaults/papers', ?2, ?3, 'etag-3', 2)",
        params![VAULT, remote().endpoint(), remote().bucket()],
    )?;
    conn.execute(
        "INSERT INTO inbox_issues
            (vault_id, kind, target_path, detail_msg, created_at, resolved, approval_token)
         VALUES (?1, 3, 'project', 'mass create held', 1000, 0, 'tok-v3')",
        [VAULT],
    )?;
    Ok(conn)
}

fn v1_database(path: &Path) -> TestResult<Connection> {
    let conn = Connection::open(path)?;
    conn.pragma_update(None, "foreign_keys", true)?;
    conn.pragma_update(None, "journal_mode", "WAL")?;
    conn.execute_batch(
        r"
        CREATE TABLE vaults (
            vault_id        TEXT PRIMARY KEY,
            local_path      TEXT NOT NULL UNIQUE,
            remote_endpoint TEXT NOT NULL,
            remote_bucket   TEXT NOT NULL,
            last_etag       TEXT,
            filter_preset   INTEGER NOT NULL DEFAULT 1,
            state           INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE entries (
            vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
            parent_dir  TEXT NOT NULL,
            name        TEXT NOT NULL,
            is_dir      INTEGER NOT NULL,
            base_hash   BLOB,
            local_hash  BLOB,
            size        INTEGER NOT NULL DEFAULT 0,
            mtime_ns    INTEGER NOT NULL DEFAULT 0,
            sync_status INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (vault_id, parent_dir, name)
        ) WITHOUT ROWID;
        CREATE INDEX idx_entries_name ON entries (vault_id, name COLLATE NOCASE);
        CREATE INDEX idx_entries_hash ON entries (base_hash) WHERE base_hash IS NOT NULL;
        CREATE TABLE inbox_issues (
            issue_id    INTEGER PRIMARY KEY AUTOINCREMENT,
            vault_id    TEXT NOT NULL REFERENCES vaults(vault_id) ON DELETE CASCADE,
            kind        INTEGER NOT NULL,
            target_path TEXT NOT NULL,
            detail_msg  TEXT NOT NULL,
            created_at  INTEGER NOT NULL,
            resolved    INTEGER NOT NULL DEFAULT 0
        );
        PRAGMA user_version = 1;
        ",
    )?;
    conn.execute(
        "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, last_etag)
         VALUES (?1, '/vaults/papers', ?2, ?3, 'etag-1')",
        params![VAULT, remote().endpoint(), remote().bucket()],
    )?;
    Ok(conn)
}

fn open_two_vaults() -> TestResult<(tempfile::TempDir, std::path::PathBuf, SqliteStateIndex)> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let index = SqliteStateIndex::open(&path)?;
    index.register_vault(VAULT, "/vaults/papers", &remote())?;
    index.register_vault(OTHER, "/vaults/notes", &remote())?;
    Ok((dir, path, index))
}

#[test]
fn new_database_starts_at_v4_and_v3_migrates_with_backup() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.db");
    drop(SqliteStateIndex::open(&fresh)?);
    assert_eq!(raw_user_version(&fresh)?, 5);
    assert!(has_column(&fresh, "inbox_issues", "excludable")?);
    assert!(has_column(&fresh, "vault_exclusions", "pattern")?);
    assert!(!dir.path().join("fresh.db.v3-backup").exists());

    // v3 -> v4 migration creates .v3-backup and preserves existing hold with excludable = false.
    let v3_path = dir.path().join("v3.db");
    let writer = v3_database(&v3_path)?;
    let index = SqliteStateIndex::open(&v3_path)?;
    drop(writer);
    let issues = index.list_issues(false)?;
    assert_eq!(issues.len(), 1);
    let hold = issues.first().ok_or("missing migrated hold")?;
    assert!(!hold.excludable);
    assert_eq!(hold.approval_token.as_deref(), Some("tok-v3"));
    drop(index);
    assert_eq!(raw_user_version(&v3_path)?, 5);
    let v3_backup = dir.path().join("v3.db.v3-backup");
    assert_eq!(raw_user_version(&v3_backup)?, 3);
    assert!(!has_column(&v3_backup, "inbox_issues", "excludable")?);

    // v1 -> v2 -> v3 -> v4 chain creates all three backups.
    let v1_path = dir.path().join("v1.db");
    let writer = v1_database(&v1_path)?;
    drop(SqliteStateIndex::open(&v1_path)?);
    drop(writer);
    assert_eq!(raw_user_version(&v1_path)?, 5);
    assert_eq!(raw_user_version(&dir.path().join("v1.db.v1-backup"))?, 1);
    assert_eq!(raw_user_version(&dir.path().join("v1.db.v2-backup"))?, 2);
    assert_eq!(raw_user_version(&dir.path().join("v1.db.v3-backup"))?, 3);

    // Future schema version 6 is rejected.
    Connection::open(&fresh)?.execute_batch("PRAGMA user_version = 6")?;
    assert!(matches!(
        SqliteStateIndex::open(&fresh),
        Err(IndexError::Backend(_))
    ));
    Ok(())
}

#[test]
fn failed_v3_migration_rolls_back_cleanly() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let conn = v3_database(&path)?;
    // Pre-create the column so ALTER TABLE inside the v3->v4 migration fails midway.
    conn.execute_batch(
        "ALTER TABLE inbox_issues ADD COLUMN excludable INTEGER NOT NULL DEFAULT 0",
    )?;
    drop(conn);

    assert!(matches!(
        SqliteStateIndex::open(&path),
        Err(IndexError::Backend(_))
    ));
    assert_eq!(raw_user_version(&path)?, 3);
    assert!(!has_column(&path, "vault_exclusions", "pattern")?);
    Ok(())
}

#[test]
fn register_vault_with_filter_stores_filter_preset_in_one_transaction() -> TestResult {
    let dir = tempfile::tempdir()?;
    let index = SqliteStateIndex::open(dir.path().join("state.db"))?;
    index.register_vault(VAULT, "/vaults/papers", &remote())?;
    index.register_vault_with_filter(OTHER, "/vaults/notes", &remote(), false)?;

    let first = index.get_vault(VAULT)?.ok_or("missing papers")?;
    let second = index.get_vault(OTHER)?.ok_or("missing notes")?;
    assert!(first.filter_preset);
    assert!(!second.filter_preset);
    Ok(())
}

#[test]
fn exclusion_crud_normalizes_sorts_enforces_limit_and_cascades() -> TestResult {
    let (_dir, _path, index) = open_two_vaults()?;

    // Missing vault -> VaultNotFound.
    assert!(matches!(
        index.list_exclusions("missing"),
        Err(IndexError::VaultNotFound(_))
    ));
    assert!(matches!(
        index.add_exclusion("missing", "*.log"),
        Err(IndexError::VaultNotFound(_))
    ));
    assert!(matches!(
        index.remove_exclusion("missing", "*.log"),
        Err(IndexError::VaultNotFound(_))
    ));
    assert!(matches!(
        index.set_filter_preset("missing", false),
        Err(IndexError::VaultNotFound(_))
    ));

    // Invalid patterns are rejected before touching the database.
    assert!(matches!(
        index.add_exclusion(VAULT, "a//b"),
        Err(IndexError::InvalidExclusionRule(
            ExclusionRuleError::EmptySegment
        ))
    ));
    assert!(matches!(
        index.add_exclusion(VAULT, "**"),
        Err(IndexError::InvalidExclusionRule(
            ExclusionRuleError::DoubleStar
        ))
    ));
    assert!(matches!(
        index.remove_exclusion(VAULT, "!bad"),
        Err(IndexError::InvalidExclusionRule(
            ExclusionRuleError::Negation
        ))
    ));

    // Normalization, COLLATE NOCASE deduplication, and COLLATE BINARY ordering.
    index.add_exclusion(VAULT, "/project/build_out")?;
    index.add_exclusion(VAULT, "project/BUILD_OUT")?;
    index.add_exclusion(VAULT, "*.log")?;
    index.add_exclusion(VAULT, "*.LOG")?;
    index.add_exclusion(VAULT, "/Zeta")?;
    index.add_exclusion(VAULT, "Alpha")?;
    assert_eq!(
        index.list_exclusions(VAULT)?,
        vec![
            "*.log".to_owned(),
            "/Zeta".to_owned(),
            "Alpha".to_owned(),
            "project/build_out".to_owned(),
        ]
    );

    // Non-canonical input removes the canonical entry; removing a missing rule is idempotent.
    index.remove_exclusion(VAULT, "/project/build_out")?;
    index.remove_exclusion(VAULT, "nonexistent")?;
    assert_eq!(
        index.list_exclusions(VAULT)?,
        vec!["*.log".to_owned(), "/Zeta".to_owned(), "Alpha".to_owned()]
    );

    // 500-rule limit: adding a 501st distinct rule fails, re-adding an existing rule succeeds.
    for i in 0..MAX_EXCLUSION_RULES {
        index.add_exclusion(OTHER, &format!("rule-{i:04}"))?;
    }
    assert_eq!(index.list_exclusions(OTHER)?.len(), MAX_EXCLUSION_RULES);
    assert!(matches!(
        index.add_exclusion(OTHER, "rule-overflow"),
        Err(IndexError::ExclusionLimitExceeded {
            ref vault_id,
            limit: MAX_EXCLUSION_RULES,
        }) if vault_id == OTHER
    ));
    index.add_exclusion(OTHER, "RULE-0000")?;

    // Removing a vault cascades its exclusion rules.
    index.remove_vault(OTHER)?;
    assert!(matches!(
        index.list_exclusions(OTHER),
        Err(IndexError::VaultNotFound(_))
    ));
    index.register_vault(OTHER, "/vaults/notes", &remote())?;
    assert_eq!(index.list_exclusions(OTHER)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn removing_exclusion_or_disabling_default_filter_invalidates_local_hash_with_vault_isolation()
-> TestResult {
    let (_dir, _path, index) = open_two_vaults()?;
    let mutations = [
        IndexMutation::Upsert(entry("project/build_out", "a.o", 1)),
        IndexMutation::Upsert(entry("docs", "keep.txt", 2)),
    ];
    index.apply_batch(VAULT, &mutations, Some("etag-a"))?;
    index.apply_batch(OTHER, &mutations, Some("etag-b"))?;

    index.add_exclusion(VAULT, "/project/build_out")?;
    // Removing via non-canonical spelling invalidates only matching rows of VAULT.
    index.remove_exclusion(VAULT, "/project/build_out")?;
    let a_out = index
        .get_entry(VAULT, "project/build_out", "a.o")?
        .ok_or("a.o")?;
    let a_keep = index.get_entry(VAULT, "docs", "keep.txt")?.ok_or("keep")?;
    let b_out = index
        .get_entry(OTHER, "project/build_out", "a.o")?
        .ok_or("other a.o")?;
    assert_eq!(a_out.local_hash, None);
    assert_eq!(a_out.base_hash, Some(hash(1)));
    assert_eq!(a_keep.local_hash, Some(hash(2)));
    assert_eq!(b_out.local_hash, Some(hash(1)));

    // set_filter_preset(true -> false) invalidates all entries in VAULT only.
    index.set_filter_preset(VAULT, false)?;
    assert!(!index.get_vault(VAULT)?.ok_or("vault")?.filter_preset);
    assert_eq!(
        index
            .get_entry(VAULT, "docs", "keep.txt")?
            .ok_or("keep")?
            .local_hash,
        None
    );
    assert_eq!(
        index
            .get_entry(OTHER, "docs", "keep.txt")?
            .ok_or("other keep")?
            .local_hash,
        Some(hash(2))
    );

    // Re-populating local_hash and toggling false -> true preserves local_hash.
    index.apply_batch(
        VAULT,
        &[IndexMutation::Upsert(entry("docs", "keep.txt", 2))],
        None,
    )?;
    index.set_filter_preset(VAULT, true)?;
    assert!(index.get_vault(VAULT)?.ok_or("vault")?.filter_preset);
    assert_eq!(
        index
            .get_entry(VAULT, "docs", "keep.txt")?
            .ok_or("keep")?
            .local_hash,
        Some(hash(2))
    );
    Ok(())
}

#[test]
fn needs_approval_supersedes_when_target_or_excludable_changes_and_validates_column() -> TestResult
{
    let (_dir, path, index) = open_two_vaults()?;

    // Open a hold like one migrated from v3 (excludable = false).
    index.record_round(VAULT, &hold_round(1_000, "tok-1", "project", false))?;
    let first = index
        .list_issues(false)?
        .into_iter()
        .next()
        .ok_or("first hold")?;
    assert!(!first.excludable);

    // Same token, same target_path, same excludable -> stays unchanged.
    index.record_round(VAULT, &hold_round(2_000, "tok-1", "project", false))?;
    let still_first = index
        .list_issues(false)?
        .into_iter()
        .next()
        .ok_or("still first")?;
    assert_eq!(still_first.issue_id, first.issue_id);

    // Same token, different excludable -> supersedes old and opens new.
    index.record_round(VAULT, &hold_round(3_000, "tok-1", "project", true))?;
    let second = index
        .list_issues(false)?
        .into_iter()
        .next()
        .ok_or("second hold")?;
    assert_ne!(second.issue_id, first.issue_id);
    assert!(second.excludable);
    assert_eq!(
        index.get_issue(first.issue_id)?.and_then(|i| i.resolution),
        Some(IssueResolution::Superseded)
    );

    // Same token, same excludable, different target_path -> supersedes again.
    index.record_round(
        VAULT,
        &hold_round(4_000, "tok-1", "project/build_out", true),
    )?;
    let third = index
        .list_issues(false)?
        .into_iter()
        .next()
        .ok_or("third hold")?;
    assert_ne!(third.issue_id, second.issue_id);
    assert_eq!(third.target_path, "project/build_out");
    assert_eq!(
        index.get_issue(second.issue_id)?.and_then(|i| i.resolution),
        Some(IssueResolution::Superseded)
    );

    // Corrupted excludable value (not 0 or 1) surfaces as Backend error.
    Connection::open(&path)?.execute(
        "UPDATE inbox_issues SET excludable = 2 WHERE issue_id = ?1",
        [third.issue_id],
    )?;
    assert!(matches!(
        index.get_issue(third.issue_id),
        Err(IndexError::Backend(_))
    ));
    Ok(())
}

#[test]
fn exclude_hold_issue_checks_order_enforces_atomicity_and_derives_rooted_rule() -> TestResult {
    let (_dir, _path, index) = open_two_vaults()?;

    // 1. Missing issue -> IssueNotFound.
    assert!(matches!(
        index.exclude_hold_issue(999),
        Err(IndexError::IssueNotFound(999))
    ));

    // 2. Non-hold open issue (TrashThreshold with empty target_path) -> IssueActionNotAllowed (not InvalidExclusionRule).
    index.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: 1_000,
            conflict_copies: Vec::new(),
            trash: Some(meari_core::index::TrashCheck {
                over_limit: true,
                detail: "trash over limit".to_owned(),
            }),
            blocked: None,
        },
    )?;
    let trash_issue = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::TrashThreshold)
        .ok_or("trash issue")?;
    assert!(matches!(
        index.exclude_hold_issue(trash_issue.issue_id),
        Err(IndexError::IssueActionNotAllowed {
            issue_id,
            kind: IssueKind::TrashThreshold,
        }) if issue_id == trash_issue.issue_id
    ));

    // 3. Closed hold issue -> IssueClosed with replaced_by.
    index.record_round(VAULT, &hold_round(2_000, "tok-a", "build_out", false))?;
    let first_hold = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::MassChangeHold)
        .ok_or("first hold")?;
    // Open hold with excludable = false -> IssueActionNotAllowed.
    assert!(matches!(
        index.exclude_hold_issue(first_hold.issue_id),
        Err(IndexError::IssueActionNotAllowed {
            issue_id,
            kind: IssueKind::MassChangeHold,
        }) if issue_id == first_hold.issue_id
    ));

    index.record_round(VAULT, &hold_round(3_000, "tok-b", "build_out", true))?;
    let open_hold: InboxIssue = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::MassChangeHold)
        .ok_or("open hold")?;
    assert!(matches!(
        index.exclude_hold_issue(first_hold.issue_id),
        Err(IndexError::IssueClosed {
            issue_id,
            resolution: IssueResolution::Superseded,
            replaced_by: Some(replacement),
        }) if issue_id == first_hold.issue_id && replacement == open_hold.issue_id
    ));

    // 4. Normal exclude_hold_issue derives rooted rule "/build_out" and keeps issue open.
    let returned = index.exclude_hold_issue(open_hold.issue_id)?;
    assert_eq!(returned.issue_id, open_hold.issue_id);
    assert_eq!(returned.resolution, None);
    assert_eq!(index.list_exclusions(VAULT)?, vec!["/build_out".to_owned()]);

    // Duplicate call is idempotent even at the 500-rule limit.
    for i in 0..(MAX_EXCLUSION_RULES - 1) {
        index.add_exclusion(VAULT, &format!("fill-{i:04}"))?;
    }
    assert_eq!(index.list_exclusions(VAULT)?.len(), MAX_EXCLUSION_RULES);
    index.exclude_hold_issue(open_hold.issue_id)?;

    // New target at 500 rules -> ExclusionLimitExceeded.
    index.record_round(VAULT, &hold_round(4_000, "tok-c", "project/out", true))?;
    let full_hold = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::MassChangeHold)
        .ok_or("full hold")?;
    assert!(matches!(
        index.exclude_hold_issue(full_hold.issue_id),
        Err(IndexError::ExclusionLimitExceeded {
            ref vault_id,
            limit: MAX_EXCLUSION_RULES,
        }) if vault_id == VAULT
    ));

    // 5. Approval already requested -> IssueActionNotAllowed.
    index.record_round(OTHER, &hold_round(5_000, "tok-d", "cache", true))?;
    let approved_hold = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.vault_id == OTHER && issue.kind == IssueKind::MassChangeHold)
        .ok_or("other hold")?;
    index.request_approval(approved_hold.issue_id)?;
    assert!(matches!(
        index.exclude_hold_issue(approved_hold.issue_id),
        Err(IndexError::IssueActionNotAllowed {
            issue_id,
            kind: IssueKind::MassChangeHold,
        }) if issue_id == approved_hold.issue_id
    ));
    Ok(())
}
