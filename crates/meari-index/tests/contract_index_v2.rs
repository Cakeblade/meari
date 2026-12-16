//! Contract tests for the state database v2 (docs/data-spec.md §3, docs/modules/daemon/interface.md
//! §2 rules 6-8, docs/plans/M3.md M3-a): the v1 migration and its backup, round records, the issue
//! inbox, and concurrent writers.

use std::path::Path;

use meari_core::index::{
    ConflictCopyRecord, InboxIssue, IndexError, IndexMutation, IssueInbox, IssueKind,
    IssueResolution, RemoteIdentity, RoundRecord, StateIndex, VaultRecord, VaultState,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::Connection;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VAULT: &str = "papers";
const OTHER: &str = "notes";

/// The M2 schema (v1), frozen here so the migration tests do not depend on today's code.
const V1_SCHEMA: &str = r"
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
";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test")
}

fn index() -> TestResult<SqliteStateIndex> {
    let index = SqliteStateIndex::open_in_memory()?;
    index.register_vault(VAULT, "/vaults/papers", &remote())?;
    index.register_vault(OTHER, "/vaults/notes", &remote())?;
    Ok(index)
}

fn file(name: &str, content: u8) -> EntryRecord {
    let hash = TaggedHash::new(1, vec![content; 32]);
    EntryRecord {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash.clone()),
        local_hash: Some(hash),
        size: u64::from(content),
        mtime_ns: 1_700_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn hold(at_ms: i64, token: &str) -> RoundRecord {
    RoundRecord::NeedsApproval {
        at_ms,
        token: token.to_owned(),
        target_path: "docs".to_owned(),
        detail: format!("mass delete ({token})"),
        excludable: false,
    }
}

fn completed(at_ms: i64, copies: &[&str]) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: copies
            .iter()
            .map(|path| ConflictCopyRecord {
                copy_path: (*path).to_owned(),
                detail: format!("conflict copy {path}"),
            })
            .collect(),
        trash: None,
        blocked: None,
    }
}

fn failed(message: &str) -> RoundRecord {
    RoundRecord::Failed {
        message: message.to_owned(),
    }
}

fn vault(index: &SqliteStateIndex, vault_id: &str) -> TestResult<VaultRecord> {
    index
        .get_vault(vault_id)?
        .ok_or_else(|| format!("{vault_id} is not registered").into())
}

fn issue(index: &SqliteStateIndex, issue_id: i64) -> TestResult<InboxIssue> {
    index
        .get_issue(issue_id)?
        .ok_or_else(|| format!("issue #{issue_id} not found").into())
}

fn open_hold(index: &SqliteStateIndex, vault_id: &str) -> TestResult<InboxIssue> {
    index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::MassChangeHold)
        .ok_or_else(|| format!("{vault_id} has no open hold issue").into())
}

fn ids(issues: &[InboxIssue]) -> Vec<i64> {
    issues.iter().map(|issue| issue.issue_id).collect()
}

fn backend(error: &rusqlite::Error) -> IndexError {
    IndexError::Backend(error.to_string())
}

#[test]
fn needs_approval_holds_the_vault_and_keeps_one_hold_issue() -> TestResult {
    let index = index()?;
    index.record_round(VAULT, &failed("network down"))?;
    index.record_round(VAULT, &hold(1_000, "aaaaaaaaaaaa"))?;

    let held = vault(&index, VAULT)?;
    assert_eq!(held.state, VaultState::Hold);
    assert_eq!(held.last_error, None, "an approval is not an error");
    assert_eq!(held.last_synced_at_ms, None);
    let first = open_hold(&index, VAULT)?;
    assert_eq!(
        first,
        InboxIssue {
            issue_id: first.issue_id,
            vault_id: VAULT.to_owned(),
            kind: IssueKind::MassChangeHold,
            target_path: "docs".to_owned(),
            detail_msg: "mass delete (aaaaaaaaaaaa)".to_owned(),
            created_at_ms: 1_000,
            approval_token: Some("aaaaaaaaaaaa".to_owned()),
            approval_requested: false,
            excludable: false,
            resolution: None,
        }
    );

    // The same token again leaves the issue as it is, approval request included.
    index.request_approval(first.issue_id)?;
    index.record_round(VAULT, &hold(2_000, "aaaaaaaaaaaa"))?;
    let same = open_hold(&index, VAULT)?;
    assert_eq!(same.issue_id, first.issue_id);
    assert_eq!(same.created_at_ms, 1_000);
    assert!(same.approval_requested);

    // A different token supersedes it: the old row closes with its request, a new row opens.
    index.record_round(VAULT, &hold(3_000, "bbbbbbbbbbbb"))?;
    let newer = open_hold(&index, VAULT)?;
    assert_ne!(newer.issue_id, first.issue_id);
    assert_eq!(newer.approval_token.as_deref(), Some("bbbbbbbbbbbb"));
    assert_eq!(newer.created_at_ms, 3_000);
    assert!(!newer.approval_requested);
    let old = issue(&index, first.issue_id)?;
    assert_eq!(old.resolution, Some(IssueResolution::Superseded));
    assert!(!old.approval_requested);
    assert_eq!(
        old.approval_token.as_deref(),
        Some("aaaaaaaaaaaa"),
        "rows keep their content"
    );
    assert_eq!(
        index.list_issues(false)?.len(),
        1,
        "one open hold per vault"
    );
    Ok(())
}

#[test]
fn a_completed_round_releases_the_hold_and_records_conflict_copies() -> TestResult {
    let index = index()?;
    index.record_round(VAULT, &hold(1_000, "aaaaaaaaaaaa"))?;
    let held = open_hold(&index, VAULT)?;
    index.request_approval(held.issue_id)?;

    // A failure keeps the state, the issue, and the approval request for the next try.
    index.record_round(VAULT, &failed("network down"))?;
    let after_failure = vault(&index, VAULT)?;
    assert_eq!(after_failure.state, VaultState::Hold);
    assert_eq!(after_failure.last_error.as_deref(), Some("network down"));
    assert!(open_hold(&index, VAULT)?.approval_requested);

    index.record_round(
        VAULT,
        &completed(5_000, &["a (pc-b).txt", "docs/b (pc-b).md"]),
    )?;
    let synced = vault(&index, VAULT)?;
    assert_eq!(synced.state, VaultState::Synced);
    assert_eq!(synced.last_synced_at_ms, Some(5_000));
    assert_eq!(synced.last_error, None);
    let released = issue(&index, held.issue_id)?;
    assert_eq!(released.resolution, Some(IssueResolution::Completed));
    assert!(!released.approval_requested);
    assert_eq!(ids(&index.pending_approvals()?), Vec::<i64>::new());

    let open = index.list_issues(false)?;
    let mut conflicts: Vec<String> = open
        .iter()
        .map(|issue| {
            format!(
                "{:?} {} | {} | {} | {:?}",
                issue.kind,
                issue.target_path,
                issue.detail_msg,
                issue.created_at_ms,
                issue.approval_token
            )
        })
        .collect();
    conflicts.sort();
    assert_eq!(
        conflicts,
        [
            "Conflict a (pc-b).txt | conflict copy a (pc-b).txt | 5000 | None",
            "Conflict docs/b (pc-b).md | conflict copy docs/b (pc-b).md | 5000 | None",
        ]
    );

    // The same copy path is not opened twice while its issue is open.
    index.record_round(VAULT, &completed(6_000, &["a (pc-b).txt"]))?;
    assert_eq!(index.list_issues(false)?.len(), 2);

    // Once acknowledged, a new copy at that path opens a new issue.
    let first = open
        .iter()
        .find(|issue| issue.target_path == "a (pc-b).txt")
        .ok_or("conflict issue")?;
    index.acknowledge(first.issue_id)?;
    index.record_round(VAULT, &completed(7_000, &["a (pc-b).txt"]))?;
    let reopened: Vec<InboxIssue> = index
        .list_issues(false)?
        .into_iter()
        .filter(|issue| issue.target_path == "a (pc-b).txt")
        .collect();
    assert_eq!(reopened.len(), 1);
    assert_ne!(ids(&reopened), [first.issue_id]);

    // The other vault was never touched.
    let other = vault(&index, OTHER)?;
    assert_eq!(other.state, VaultState::Synced);
    assert_eq!(other.last_synced_at_ms, None);
    Ok(())
}

#[test]
fn round_records_leave_the_base_and_last_etag_alone() -> TestResult {
    let index = index()?;
    index.apply_batch(
        VAULT,
        &[IndexMutation::Upsert(file("a.txt", 1))],
        Some("etag-1"),
    )?;
    for record in [
        hold(1_000, "aaaaaaaaaaaa"),
        failed("network down"),
        completed(2_000, &["a (pc-b).txt"]),
    ] {
        index.record_round(VAULT, &record)?;
        assert_eq!(index.list_entries(VAULT)?, [file("a.txt", 1)]);
        assert_eq!(vault(&index, VAULT)?.last_etag.as_deref(), Some("etag-1"));
    }

    for result in [
        index.record_round("ghost", &completed(1, &[])),
        index.set_watch_error("ghost", Some("x")),
    ] {
        assert!(
            matches!(&result, Err(IndexError::VaultNotFound(id)) if id == "ghost"),
            "{result:?}"
        );
    }
    Ok(())
}

#[test]
fn watch_errors_and_round_errors_are_kept_apart() -> TestResult {
    let index = index()?;
    index.set_watch_error(VAULT, Some("inotify watch limit reached"))?;
    index.record_round(VAULT, &failed("network down"))?;
    let both = vault(&index, VAULT)?;
    assert_eq!(both.last_error.as_deref(), Some("network down"));
    assert_eq!(
        both.watch_error.as_deref(),
        Some("inotify watch limit reached")
    );

    index.record_round(VAULT, &completed(1_000, &[]))?;
    let after_round = vault(&index, VAULT)?;
    assert_eq!(after_round.last_error, None);
    assert_eq!(
        after_round.watch_error.as_deref(),
        Some("inotify watch limit reached"),
        "a successful round does not clear the watch error"
    );

    index.record_round(VAULT, &failed("timeout"))?;
    index.set_watch_error(VAULT, None)?;
    let cleared = vault(&index, VAULT)?;
    assert_eq!(cleared.watch_error, None);
    assert_eq!(
        cleared.last_error.as_deref(),
        Some("timeout"),
        "clearing the watch error does not touch the round error"
    );
    Ok(())
}

/// An open conflict issue, a superseded hold, and the current open hold, in that order.
struct InboxFixture {
    conflict: InboxIssue,
    superseded: InboxIssue,
    current: InboxIssue,
}

fn inbox_fixture(index: &SqliteStateIndex) -> TestResult<InboxFixture> {
    index.record_round(VAULT, &completed(1_000, &["a (pc-b).txt"]))?;
    let conflict = index
        .list_issues(false)?
        .into_iter()
        .next()
        .ok_or("conflict issue")?;
    index.record_round(VAULT, &hold(2_000, "aaaaaaaaaaaa"))?;
    let superseded = open_hold(index, VAULT)?;
    index.record_round(VAULT, &hold(3_000, "bbbbbbbbbbbb"))?;
    let current = open_hold(index, VAULT)?;
    Ok(InboxFixture {
        conflict,
        superseded,
        current,
    })
}

#[test]
fn the_inbox_lists_newest_first_and_refuses_wrong_actions() -> TestResult {
    let index = index()?;
    let InboxFixture {
        conflict,
        superseded,
        current,
    } = inbox_fixture(&index)?;

    // Newest first; closed issues only on request.
    assert_eq!(
        ids(&index.list_issues(false)?),
        [current.issue_id, conflict.issue_id]
    );
    assert_eq!(
        ids(&index.list_issues(true)?),
        [current.issue_id, superseded.issue_id, conflict.issue_id]
    );
    assert_eq!(index.get_issue(9_999)?, None);

    let result = index.request_approval(superseded.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueClosed {
                issue_id,
                resolution: IssueResolution::Superseded,
                replaced_by: Some(replacement),
            }) if issue_id == superseded.issue_id && replacement == current.issue_id
        ),
        "{result:?}"
    );
    let result = index.request_approval(conflict.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueActionNotAllowed {
                kind: IssueKind::Conflict,
                ..
            })
        ),
        "{result:?}"
    );
    let result = index.request_approval(9_999);
    assert!(
        matches!(result, Err(IndexError::IssueNotFound(9_999))),
        "{result:?}"
    );
    let result = index.acknowledge(current.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueActionNotAllowed {
                kind: IssueKind::MassChangeHold,
                ..
            })
        ),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn approvals_are_idempotent_cleared_at_start_and_end_with_the_hold() -> TestResult {
    let index = index()?;
    let InboxFixture {
        conflict,
        superseded,
        current,
    } = inbox_fixture(&index)?;

    // Approval is idempotent and shows up in the daemon's mailbox.
    let approved = index.request_approval(current.issue_id)?;
    assert!(approved.approval_requested);
    assert_eq!(approved.resolution, None);
    assert_eq!(index.request_approval(current.issue_id)?, approved);
    assert_eq!(ids(&index.pending_approvals()?), [current.issue_id]);

    // A starting daemon clears requests made while it was not running.
    assert_eq!(index.clear_approval_requests()?, 1);
    assert_eq!(ids(&index.pending_approvals()?), Vec::<i64>::new());
    let still_open = issue(&index, current.issue_id)?;
    assert!(!still_open.approval_requested);
    assert_eq!(still_open.resolution, None);
    assert_eq!(index.clear_approval_requests()?, 0);

    let acknowledged = index.acknowledge(conflict.issue_id)?;
    assert_eq!(acknowledged.resolution, Some(IssueResolution::Acknowledged));
    let result = index.acknowledge(conflict.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueClosed {
                resolution: IssueResolution::Acknowledged,
                replaced_by: None,
                ..
            })
        ),
        "{result:?}"
    );

    // Once the hold is released, neither hold row can be approved.
    index.record_round(VAULT, &completed(4_000, &[]))?;
    let result = index.request_approval(current.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueClosed {
                resolution: IssueResolution::Completed,
                replaced_by: None,
                ..
            })
        ),
        "{result:?}"
    );
    let result = index.request_approval(superseded.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueClosed {
                resolution: IssueResolution::Superseded,
                replaced_by: None,
                ..
            })
        ),
        "no open hold to point at: {result:?}"
    );
    // Closed comes before not-allowed for acknowledge too (interface §2.8 check order).
    let result = index.acknowledge(current.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueClosed {
                resolution: IssueResolution::Completed,
                ..
            })
        ),
        "{result:?}"
    );
    Ok(())
}

#[test]
fn pending_approvals_come_oldest_first_across_vaults() -> TestResult {
    let index = index()?;
    index.record_round(OTHER, &hold(1_000, "aaaaaaaaaaaa"))?;
    index.record_round(VAULT, &hold(2_000, "bbbbbbbbbbbb"))?;
    let older = open_hold(&index, OTHER)?;
    let newer = open_hold(&index, VAULT)?;
    index.request_approval(newer.issue_id)?;
    index.request_approval(older.issue_id)?;
    assert_eq!(
        ids(&index.pending_approvals()?),
        [older.issue_id, newer.issue_id]
    );
    Ok(())
}

#[test]
fn the_database_enforces_one_open_issue_per_target() -> TestResult {
    let index = index()?;
    index.record_round(VAULT, &hold(1_000, "aaaaaaaaaaaa"))?;
    index.record_round(VAULT, &completed(2_000, &["a (pc-b).txt"]))?;
    index.record_round(VAULT, &hold(3_000, "bbbbbbbbbbbb"))?;

    let insert = |vault_id: &str, kind: i64, target: &str| {
        index.with_connection(|conn| {
            conn.execute(
                "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
                 VALUES (?1, ?2, ?3, 'raw', 0)",
                rusqlite::params![vault_id, kind, target],
            )
            .map_err(|error| backend(&error))
        })
    };
    assert!(
        insert(VAULT, 3, "elsewhere").is_err(),
        "a second open hold in one vault"
    );
    assert!(
        insert(VAULT, 1, "a (pc-b).txt").is_err(),
        "a second open conflict for one copy"
    );
    insert(OTHER, 3, "docs")?;
    insert(VAULT, 1, "c (pc-b).txt")?;
    Ok(())
}

/// A v1 database written the way M2 left it, with WAL content not yet checkpointed. The returned
/// connection keeps the WAL alive; drop it after the migration.
fn v1_database(path: &Path) -> TestResult<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")?;
    conn.execute_batch(V1_SCHEMA)?;
    conn.execute_batch("PRAGMA user_version = 1")?;
    conn.execute(
        "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, last_etag,
                             filter_preset, state)
         VALUES (?1, '/vaults/papers', ?2, ?3, 'etag-1', 0, 1)",
        rusqlite::params![VAULT, remote().endpoint(), remote().bucket()],
    )?;
    let hash = TaggedHash::new(1, vec![7; 32]).to_tagged_bytes();
    conn.execute(
        "INSERT INTO entries (vault_id, parent_dir, name, is_dir, base_hash, local_hash, size,
                              mtime_ns, sync_status)
         VALUES (?1, '', 'a.txt', 0, ?2, ?2, 7, 1700000000000000000, 0)",
        rusqlite::params![VAULT, hash],
    )?;
    conn.execute(
        "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at, resolved)
         VALUES (?1, 1, 'a (pc-b).txt', 'old conflict', 500, 1)",
        [VAULT],
    )?;
    Ok(conn)
}

fn raw_user_version(path: &Path) -> TestResult<i64> {
    Ok(Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

#[test]
fn a_v1_database_is_backed_up_and_migrated() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let backup = dir.path().join("state.db.v1-backup");
    let writer = v1_database(&path)?;

    let index = SqliteStateIndex::open(&path)?;
    drop(writer);
    let migrated = vault(&index, VAULT)?;
    assert_eq!(
        migrated,
        VaultRecord {
            vault_id: VAULT.to_owned(),
            local_path: "/vaults/papers".to_owned(),
            remote: remote(),
            last_etag: Some("etag-1".to_owned()),
            filter_preset: false,
            state: VaultState::Synced,
            last_synced_at_ms: None,
            last_error: None,
            watch_error: None,
            filter_gen: 0,
        },
        "data is kept and the stale `syncing` state becomes `synced`"
    );
    assert_eq!(index.list_entries(VAULT)?.len(), 1);
    let issues = index.list_issues(true)?;
    let old = issues.first().ok_or("old issue")?;
    assert_eq!(old.resolution, Some(IssueResolution::Completed));
    assert_eq!(old.approval_token, None);
    assert!(!old.approval_requested);
    drop(index);
    // A v1 database goes on to the current version 5 (contract_index_v5.rs).
    assert_eq!(raw_user_version(&path)?, 5);

    // The backup is a consistent v1 copy, including rows that were still in the WAL.
    assert_eq!(raw_user_version(&backup)?, 1);
    let backed_up: i64 = Connection::open(&backup)?.query_row(
        "SELECT COUNT(*) FROM vaults WHERE vault_id = ?1 AND last_etag = 'etag-1'",
        [VAULT],
        |row| row.get(0),
    )?;
    assert_eq!(backed_up, 1);

    // Opening the migrated database again changes nothing.
    let before = std::fs::read(&backup)?;
    drop(SqliteStateIndex::open(&path)?);
    assert_eq!(std::fs::read(&backup)?, before);
    assert_eq!(raw_user_version(&path)?, 5);
    Ok(())
}

#[test]
fn an_existing_v1_backup_is_never_overwritten() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let backup = dir.path().join("state.db.v1-backup");
    std::fs::write(&backup, b"keep me")?;
    let writer = v1_database(&path)?;
    let index = SqliteStateIndex::open(&path)?;
    drop(writer);
    assert!(index.get_vault(VAULT)?.is_some());
    assert_eq!(std::fs::read(&backup)?, b"keep me");
    Ok(())
}

#[test]
fn a_partial_backup_left_by_a_crash_is_replaced() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let partial = dir.path().join("state.db.v1-backup.partial");
    std::fs::write(&partial, b"half a database")?;
    let writer = v1_database(&path)?;
    drop(SqliteStateIndex::open(&path)?);
    drop(writer);
    assert!(!partial.exists(), "the stale partial file is gone");
    assert_eq!(
        raw_user_version(&dir.path().join("state.db.v1-backup"))?,
        1,
        "the backup under the final name is a whole v1 database"
    );
    Ok(())
}

/// Column and index layout of the three tables, whitespace in index SQL collapsed.
fn schema_shape(path: &Path) -> TestResult<Vec<String>> {
    let conn = Connection::open(path)?;
    let mut shape = Vec::new();
    for table in ["vaults", "entries", "inbox_issues"] {
        let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        let columns = statement.query_map([], |row| {
            Ok(format!(
                "{table}.{}: {} notnull={} default={:?} pk={}",
                row.get::<_, String>("name")?,
                row.get::<_, String>("type")?,
                row.get::<_, i64>("notnull")?,
                row.get::<_, Option<String>>("dflt_value")?,
                row.get::<_, i64>("pk")?,
            ))
        })?;
        for column in columns {
            shape.push(column?);
        }
    }
    let mut statement = conn.prepare(
        "SELECT name, sql FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL ORDER BY name",
    )?;
    let indexes = statement.query_map([], |row| {
        let sql: String = row.get(1)?;
        Ok(format!(
            "index {}: {}",
            row.get::<_, String>(0)?,
            sql.split_whitespace().collect::<Vec<_>>().join(" ")
        ))
    })?;
    for index in indexes {
        shape.push(index?);
    }
    Ok(shape)
}

#[test]
fn a_migrated_database_has_the_same_schema_as_a_new_one() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.db");
    let migrated = dir.path().join("migrated.db");
    drop(SqliteStateIndex::open(&fresh)?);
    let writer = v1_database(&migrated)?;
    drop(SqliteStateIndex::open(&migrated)?);
    drop(writer);

    // The backup is named after the database file it copies.
    assert_eq!(
        raw_user_version(&dir.path().join("migrated.db.v1-backup"))?,
        1
    );
    assert!(!dir.path().join("fresh.db.v1-backup").exists());

    let fresh_shape = schema_shape(&fresh)?;
    assert_eq!(fresh_shape, schema_shape(&migrated)?);
    for column in [
        "vaults.last_synced_at_ms",
        "vaults.last_error",
        "vaults.watch_error",
        "inbox_issues.approval_token",
        "inbox_issues.requested_action",
    ] {
        assert!(
            fresh_shape
                .iter()
                .any(|line| line.starts_with(&format!("{column}:"))),
            "missing {column} in {fresh_shape:#?}"
        );
    }
    Ok(())
}

#[test]
fn two_processes_can_write_at_once_without_busy_errors() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let first = SqliteStateIndex::open(&path)?;
    first.register_vault(VAULT, "/vaults/papers", &remote())?;
    first.register_vault(OTHER, "/vaults/notes", &remote())?;
    // A second connection to the same file stands in for the CLI next to the daemon.
    let second = SqliteStateIndex::open(&path)?;

    let writer = std::thread::spawn(move || -> Result<(), IndexError> {
        for round in 0..50_u8 {
            second.apply_batch(
                OTHER,
                &[IndexMutation::Upsert(file("other.txt", round))],
                Some(&format!("etag-{round}")),
            )?;
            second.record_round(OTHER, &completed(i64::from(round), &[]))?;
        }
        Ok(())
    });
    for round in 0..50_u8 {
        first.apply_batch(
            VAULT,
            &[IndexMutation::Upsert(file("papers.txt", round))],
            Some(&format!("etag-{round}")),
        )?;
        first.record_round(VAULT, &hold(i64::from(round), &format!("token-{round:06}")))?;
    }
    writer.join().map_err(|_| "writer thread panicked")??;
    assert_eq!(vault(&first, VAULT)?.state, VaultState::Hold);
    assert_eq!(vault(&first, OTHER)?.last_synced_at_ms, Some(49));
    Ok(())
}
