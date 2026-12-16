//! Contract tests for the state database v3 (docs/data-spec.md §3, docs/modules/daemon/interface.md
//! §2 rules 6-8, docs/plans/M5.md "M5-e 설계" 1-2): the v2 migration and its backup, the trash
//! threshold issue recorded by rounds, `approve_gc` requests, and issue counts.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};

use meari_core::index::{
    ConflictCopyRecord, InboxIssue, IndexError, IssueCounts, IssueInbox, IssueKind,
    IssueResolution, RemoteIdentity, RoundRecord, StateIndex, TrashCheck, VaultRecord, VaultState,
};
use meari_core::model::TaggedHash;
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::Connection;
use tempfile::TempDir;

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

/// The M3 changes (v1 → v2), frozen the same way.
const V2_CHANGES: &str = r"
ALTER TABLE vaults ADD COLUMN last_synced_at_ms INTEGER;
ALTER TABLE vaults ADD COLUMN last_error TEXT;
ALTER TABLE vaults ADD COLUMN watch_error TEXT;
ALTER TABLE inbox_issues ADD COLUMN approval_token TEXT;
ALTER TABLE inbox_issues ADD COLUMN requested_action INTEGER;
CREATE UNIQUE INDEX idx_issues_open_hold ON inbox_issues (vault_id)
    WHERE kind = 3 AND resolved = 0;
CREATE UNIQUE INDEX idx_issues_open_target ON inbox_issues (vault_id, kind, target_path)
    WHERE resolved = 0;
";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test")
}

/// A file database with two vaults. The path lets tests read columns the trait does not expose.
/// Bind `_dir` when destructuring: `..` would drop the directory at the end of the statement.
struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    index: SqliteStateIndex,
}

fn fixture() -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let index = SqliteStateIndex::open(&path)?;
    index.register_vault(VAULT, "/vaults/papers", &remote())?;
    index.register_vault(OTHER, "/vaults/notes", &remote())?;
    Ok(Fixture {
        _dir: dir,
        path,
        index,
    })
}

fn trash_round(at_ms: i64, over_limit: bool) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: Vec::new(),
        trash: Some(TrashCheck {
            over_limit,
            detail: format!("trash measured at {at_ms}"),
        }),
        blocked: None,
    }
}

fn unmeasured_round(at_ms: i64) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: Vec::new(),
        trash: None,
        blocked: None,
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

fn failed(message: &str) -> RoundRecord {
    RoundRecord::Failed {
        message: message.to_owned(),
    }
}

fn issue(index: &SqliteStateIndex, issue_id: i64) -> TestResult<InboxIssue> {
    index
        .get_issue(issue_id)?
        .ok_or_else(|| format!("issue #{issue_id} not found").into())
}

/// Every trash threshold issue of `vault_id`, open or closed, newest first.
fn trash_issues(index: &SqliteStateIndex, vault_id: &str) -> TestResult<Vec<InboxIssue>> {
    Ok(index
        .list_issues(true)?
        .into_iter()
        .filter(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::TrashThreshold)
        .collect())
}

fn open_trash_issue(index: &SqliteStateIndex, vault_id: &str) -> TestResult<Option<InboxIssue>> {
    Ok(trash_issues(index, vault_id)?
        .into_iter()
        .find(|issue| issue.resolution.is_none()))
}

fn require_open_trash_issue(index: &SqliteStateIndex, vault_id: &str) -> TestResult<InboxIssue> {
    open_trash_issue(index, vault_id)?
        .ok_or_else(|| format!("{vault_id} has no open trash threshold issue").into())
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

fn trash_state(path: &Path, vault_id: &str) -> TestResult<i64> {
    Ok(Connection::open(path)?.query_row(
        "SELECT trash_state FROM vaults WHERE vault_id = ?1",
        [vault_id],
        |row| row.get(0),
    )?)
}

fn requested_action(path: &Path, issue_id: i64) -> TestResult<Option<i64>> {
    Ok(Connection::open(path)?.query_row(
        "SELECT requested_action FROM inbox_issues WHERE issue_id = ?1",
        [issue_id],
        |row| row.get(0),
    )?)
}

fn raw_user_version(path: &Path) -> TestResult<i64> {
    Ok(Connection::open(path)?.pragma_query_value(None, "user_version", |row| row.get(0))?)
}

// ---- Trash threshold issues recorded by rounds (daemon §2 rule 7) ----

#[test]
fn an_over_limit_trash_opens_one_issue_and_stays_quiet_after_acknowledge() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    assert_eq!(trash_state(&path, VAULT)?, 0, "a new vault starts at 0");

    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;
    assert_eq!(
        opened,
        InboxIssue {
            issue_id: opened.issue_id,
            vault_id: VAULT.to_owned(),
            kind: IssueKind::TrashThreshold,
            target_path: String::new(),
            detail_msg: "trash measured at 1000".to_owned(),
            created_at_ms: 1_000,
            approval_token: None,
            approval_requested: false,
            excludable: false,
            resolution: None,
        }
    );
    assert_eq!(trash_state(&path, VAULT)?, 1);

    // Still over: the open issue stays as it was, no second one.
    index.record_round(VAULT, &trash_round(2_000, true))?;
    assert_eq!(trash_issues(&index, VAULT)?, std::slice::from_ref(&opened));

    // Acknowledged, and still over: it does not come back.
    index.acknowledge(opened.issue_id)?;
    index.record_round(VAULT, &trash_round(3_000, true))?;
    assert_eq!(open_trash_issue(&index, VAULT)?, None);
    assert_eq!(trash_issues(&index, VAULT)?.len(), 1);
    assert_eq!(trash_state(&path, VAULT)?, 1);

    // Back under the limit resets the state; the next overflow opens a new issue.
    index.record_round(VAULT, &trash_round(4_000, false))?;
    assert_eq!(trash_state(&path, VAULT)?, 0);
    assert_eq!(
        issue(&index, opened.issue_id)?.resolution,
        Some(IssueResolution::Acknowledged),
        "a closed issue keeps how it was closed"
    );
    index.record_round(VAULT, &trash_round(5_000, true))?;
    let reopened = require_open_trash_issue(&index, VAULT)?;
    assert!(reopened.issue_id > opened.issue_id, "{reopened:?}");
    assert_eq!(reopened.created_at_ms, 5_000);
    assert_eq!(trash_issues(&index, VAULT)?.len(), 2);
    Ok(())
}

#[test]
fn a_trash_back_under_the_limit_closes_the_open_issue_as_completed() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;
    index.request_approval(opened.issue_id)?;

    index.record_round(VAULT, &trash_round(2_000, false))?;
    let closed = issue(&index, opened.issue_id)?;
    assert_eq!(closed.resolution, Some(IssueResolution::Completed));
    assert!(!closed.approval_requested, "{closed:?}");
    assert_eq!(index.pending_gc_approvals()?, Vec::new());
    assert_eq!(trash_state(&path, VAULT)?, 0);

    // Under the limit with nothing open changes nothing.
    index.record_round(VAULT, &trash_round(3_000, false))?;
    assert_eq!(trash_issues(&index, VAULT)?, [closed]);
    assert_eq!(trash_state(&path, VAULT)?, 0);
    Ok(())
}

#[test]
fn rounds_that_do_not_measure_the_trash_leave_its_state_alone() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;

    // Nothing measured yet: none of these opens a trash issue.
    index.record_round(VAULT, &unmeasured_round(500))?;
    index.record_round(VAULT, &failed("offline"))?;
    assert_eq!(trash_issues(&index, VAULT)?, Vec::new());
    assert_eq!(trash_state(&path, VAULT)?, 0);

    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;

    // An unmeasured completed round, a failed round, and a hold neither close nor reopen it.
    index.record_round(VAULT, &unmeasured_round(2_000))?;
    index.record_round(VAULT, &failed("offline"))?;
    index.record_round(VAULT, &hold(3_000, "aaaaaaaaaaaa"))?;
    assert_eq!(require_open_trash_issue(&index, VAULT)?, opened);
    assert_eq!(trash_state(&path, VAULT)?, 1);

    // After acknowledging, an unmeasured round does not reset the state either.
    index.acknowledge(opened.issue_id)?;
    index.record_round(VAULT, &unmeasured_round(4_000))?;
    index.record_round(VAULT, &trash_round(5_000, true))?;
    assert_eq!(open_trash_issue(&index, VAULT)?, None);
    assert_eq!(trash_state(&path, VAULT)?, 1);
    Ok(())
}

#[test]
fn a_measured_round_still_releases_the_hold_and_records_conflict_copies() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &hold(1_000, "aaaaaaaaaaaa"))?;
    let held = open_hold(&index, VAULT)?;

    index.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: 2_000,
            conflict_copies: vec![ConflictCopyRecord {
                copy_path: "a (pc-b).txt".to_owned(),
                detail: "conflict copy".to_owned(),
            }],
            trash: Some(TrashCheck {
                over_limit: true,
                detail: "trash is full".to_owned(),
            }),
            blocked: None,
        },
    )?;
    assert_eq!(
        issue(&index, held.issue_id)?.resolution,
        Some(IssueResolution::Completed)
    );
    let open: Vec<(IssueKind, String)> = index
        .list_issues(false)?
        .into_iter()
        .map(|issue| (issue.kind, issue.target_path))
        .collect();
    assert_eq!(open.len(), 2, "{open:?}");
    assert!(
        open.contains(&(IssueKind::Conflict, "a (pc-b).txt".to_owned())),
        "{open:?}"
    );
    assert!(
        open.contains(&(IssueKind::TrashThreshold, String::new())),
        "{open:?}"
    );
    let record = index.get_vault(VAULT)?.ok_or("vault")?;
    assert_eq!(record.state, VaultState::Synced);
    assert_eq!(record.last_synced_at_ms, Some(2_000));
    assert_eq!(trash_state(&path, VAULT)?, 1);
    Ok(())
}

#[test]
fn each_vault_has_its_own_trash_state() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    index.record_round(OTHER, &trash_round(1_100, true))?;
    let papers = require_open_trash_issue(&index, VAULT)?;
    let notes = require_open_trash_issue(&index, OTHER)?;
    assert_ne!(papers.issue_id, notes.issue_id);

    index.record_round(OTHER, &trash_round(2_000, false))?;
    assert_eq!(require_open_trash_issue(&index, VAULT)?, papers);
    assert_eq!(open_trash_issue(&index, OTHER)?, None);
    assert_eq!(trash_state(&path, VAULT)?, 1);
    assert_eq!(trash_state(&path, OTHER)?, 0);
    Ok(())
}

#[test]
fn opening_a_trash_issue_that_is_already_open_does_not_fail_the_round() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;
    // Force the state back to 0 while the issue stays open, as some race could leave it.
    Connection::open(&path)?.execute(
        "UPDATE vaults SET trash_state = 0 WHERE vault_id = ?1",
        [VAULT],
    )?;

    index.record_round(VAULT, &trash_round(2_000, true))?;
    assert_eq!(trash_issues(&index, VAULT)?, [opened]);
    assert_eq!(trash_state(&path, VAULT)?, 1);
    Ok(())
}

// ---- Approvals and the two mailboxes (daemon §2 rule 8) ----

#[test]
fn trash_and_hold_approvals_go_to_separate_mailboxes() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    index.record_round(OTHER, &hold(1_100, "aaaaaaaaaaaa"))?;
    let trash = require_open_trash_issue(&index, VAULT)?;
    let held = open_hold(&index, OTHER)?;

    let requested = index.request_approval(trash.issue_id)?;
    assert!(requested.approval_requested, "{requested:?}");
    assert_eq!(requested.resolution, None);
    assert_eq!(requested.approval_token, None);
    assert_eq!(
        index.request_approval(trash.issue_id)?,
        requested,
        "requesting again changes nothing"
    );
    index.request_approval(held.issue_id)?;

    // The stored values tell the two actions apart.
    assert_eq!(requested_action(&path, trash.issue_id)?, Some(2));
    assert_eq!(requested_action(&path, held.issue_id)?, Some(1));

    assert_eq!(ids(&index.pending_gc_approvals()?), [trash.issue_id]);
    assert_eq!(ids(&index.pending_approvals()?), [held.issue_id]);
    assert!(
        index
            .list_issues(false)?
            .iter()
            .all(|issue| issue.approval_requested),
        "both read back as requested"
    );

    // A starting daemon clears both kinds.
    assert_eq!(index.clear_approval_requests()?, 2);
    assert_eq!(index.pending_gc_approvals()?, Vec::new());
    assert_eq!(index.pending_approvals()?, Vec::new());
    assert_eq!(requested_action(&path, trash.issue_id)?, None);
    Ok(())
}

#[test]
fn pending_gc_approvals_come_oldest_first_and_only_while_open() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(OTHER, &trash_round(1_000, true))?;
    index.record_round(VAULT, &trash_round(2_000, true))?;
    let older = require_open_trash_issue(&index, OTHER)?;
    let newer = require_open_trash_issue(&index, VAULT)?;
    index.request_approval(newer.issue_id)?;
    index.request_approval(older.issue_id)?;
    assert_eq!(
        ids(&index.pending_gc_approvals()?),
        [older.issue_id, newer.issue_id]
    );

    index.record_round(OTHER, &trash_round(3_000, false))?;
    assert_eq!(ids(&index.pending_gc_approvals()?), [newer.issue_id]);
    Ok(())
}

#[test]
fn only_holds_and_trash_issues_can_be_approved() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: 1_000,
            conflict_copies: vec![ConflictCopyRecord {
                copy_path: "a (pc-b).txt".to_owned(),
                detail: "conflict copy".to_owned(),
            }],
            trash: Some(TrashCheck {
                over_limit: true,
                detail: "trash is full".to_owned(),
            }),
            blocked: None,
        },
    )?;
    let conflict = index
        .list_issues(false)?
        .into_iter()
        .find(|issue| issue.kind == IssueKind::Conflict)
        .ok_or("conflict issue")?;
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

    // A closed trash issue cannot be approved; the check order is missing, closed, not allowed.
    let trash = require_open_trash_issue(&index, VAULT)?;
    index.acknowledge(trash.issue_id)?;
    let result = index.request_approval(trash.issue_id);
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
    Ok(())
}

#[test]
fn acknowledging_a_requested_trash_issue_withdraws_the_request() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;
    index.request_approval(opened.issue_id)?;

    let acknowledged = index.acknowledge(opened.issue_id)?;
    assert_eq!(acknowledged.resolution, Some(IssueResolution::Acknowledged));
    assert!(!acknowledged.approval_requested, "{acknowledged:?}");
    assert_eq!(index.pending_gc_approvals()?, Vec::new());

    // The state stays 1, so the same overflow does not reopen it.
    assert_eq!(trash_state(&path, VAULT)?, 1);
    index.record_round(VAULT, &trash_round(2_000, true))?;
    assert_eq!(open_trash_issue(&index, VAULT)?, None);
    Ok(())
}

// ---- complete_gc_approval (daemon §2 rule 8) ----

#[test]
fn completing_a_gc_approval_closes_the_issue_and_keeps_the_trash_state() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &trash_round(1_000, true))?;
    let opened = require_open_trash_issue(&index, VAULT)?;
    index.request_approval(opened.issue_id)?;

    index.complete_gc_approval(opened.issue_id)?;
    let closed = issue(&index, opened.issue_id)?;
    assert_eq!(closed.resolution, Some(IssueResolution::Completed));
    assert!(!closed.approval_requested, "{closed:?}");
    assert_eq!(index.pending_gc_approvals()?, Vec::new());
    assert_eq!(trash_state(&path, VAULT)?, 1, "emptying leaves the state");

    // A round that read the manifest before the trash was emptied reports the old trash late.
    index.record_round(VAULT, &trash_round(2_000, true))?;
    assert_eq!(
        open_trash_issue(&index, VAULT)?,
        None,
        "a late round does not reopen it"
    );

    // The next round sees the emptied trash, and a later overflow opens a new issue.
    index.record_round(VAULT, &trash_round(3_000, false))?;
    assert_eq!(trash_state(&path, VAULT)?, 0);
    assert_eq!(
        issue(&index, opened.issue_id)?.resolution,
        Some(IssueResolution::Completed)
    );
    index.record_round(VAULT, &trash_round(4_000, true))?;
    assert!(open_trash_issue(&index, VAULT)?.is_some(), "a new overflow");
    Ok(())
}

#[test]
fn completing_a_gc_approval_checks_the_issue() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;

    let result = index.complete_gc_approval(9_999);
    assert!(
        matches!(result, Err(IndexError::IssueNotFound(9_999))),
        "{result:?}"
    );

    // Already closed (a person acknowledged it while the trash was being emptied): no change.
    index.record_round(VAULT, &trash_round(1_000, true))?;
    let trash = require_open_trash_issue(&index, VAULT)?;
    index.request_approval(trash.issue_id)?;
    let acknowledged = index.acknowledge(trash.issue_id)?;
    index.complete_gc_approval(trash.issue_id)?;
    assert_eq!(issue(&index, trash.issue_id)?, acknowledged);

    // Any other kind is refused, open or closed: the kind is checked before the state.
    index.record_round(OTHER, &hold(1_000, "aaaaaaaaaaaa"))?;
    let held = open_hold(&index, OTHER)?;
    let result = index.complete_gc_approval(held.issue_id);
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
    assert_eq!(issue(&index, held.issue_id)?, held, "the hold is untouched");
    index.record_round(OTHER, &unmeasured_round(2_000))?;
    let result = index.complete_gc_approval(held.issue_id);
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

// ---- Issue counts for the status API ----

#[test]
fn issue_counts_cover_open_issues_and_the_largest_id() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    assert_eq!(
        index.issue_counts()?,
        IssueCounts {
            unresolved: 0,
            latest_issue_id: None,
        }
    );

    index.record_round(
        VAULT,
        &RoundRecord::Completed {
            at_ms: 1_000,
            conflict_copies: vec![ConflictCopyRecord {
                copy_path: "a (pc-b).txt".to_owned(),
                detail: "conflict copy".to_owned(),
            }],
            trash: Some(TrashCheck {
                over_limit: true,
                detail: "trash is full".to_owned(),
            }),
            blocked: None,
        },
    )?;
    index.record_round(OTHER, &hold(2_000, "aaaaaaaaaaaa"))?;
    let all = index.list_issues(true)?;
    let largest = all.iter().map(|issue| issue.issue_id).max();
    assert_eq!(
        index.issue_counts()?,
        IssueCounts {
            unresolved: 3,
            latest_issue_id: largest,
        }
    );

    // Closing everything keeps the largest id, so a tray can still count new issues.
    for issue in index.list_issues(false)? {
        if issue.kind != IssueKind::MassChangeHold {
            index.acknowledge(issue.issue_id)?;
        }
    }
    index.record_round(OTHER, &unmeasured_round(3_000))?;
    assert_eq!(
        index.issue_counts()?,
        IssueCounts {
            unresolved: 0,
            latest_issue_id: largest,
        }
    );
    Ok(())
}

// ---- Schema v3 and the v2 migration (data-spec §3) ----

/// A v2 database written the way M4 left it, with WAL content not yet checkpointed: a held vault
/// with an approval request and a closed conflict. The returned connection keeps the WAL alive;
/// drop it after the migration.
fn v2_database(path: &Path) -> TestResult<Connection> {
    let conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0;")?;
    conn.execute_batch(V1_SCHEMA)?;
    conn.execute_batch(V2_CHANGES)?;
    conn.execute_batch("PRAGMA user_version = 2")?;
    conn.execute(
        "INSERT INTO vaults (vault_id, local_path, remote_endpoint, remote_bucket, last_etag,
                             filter_preset, state, last_synced_at_ms, last_error, watch_error)
         VALUES (?1, '/vaults/papers', ?2, ?3, 'etag-2', 1, 2, 900, NULL, 'no watch')",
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
         VALUES (?1, 1, 'a (pc-b).txt', 'old conflict', 500, 2)",
        [VAULT],
    )?;
    conn.execute(
        "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at, resolved,
                                   approval_token, requested_action)
         VALUES (?1, 3, 'docs', 'mass delete', 800, 0, 'aaaaaaaaaaaa', 1)",
        [VAULT],
    )?;
    Ok(conn)
}

/// A v1 database as M2 left it.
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
    Ok(conn)
}

fn has_column(path: &Path, table: &str, column: &str) -> TestResult<bool> {
    let count: i64 = Connection::open(path)?.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        [table, column],
        |row| row.get(0),
    )?;
    Ok(count == 1)
}

#[test]
fn a_new_database_starts_at_v3_without_backups() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    drop(SqliteStateIndex::open(&path)?);
    assert_eq!(raw_user_version(&path)?, 5);
    assert!(has_column(&path, "vaults", "trash_state")?);
    assert!(has_column(&path, "blocked_paths", "reason")?);
    assert!(!dir.path().join("state.db.v1-backup").exists());
    assert!(!dir.path().join("state.db.v2-backup").exists());

    // Opening it again changes nothing.
    drop(SqliteStateIndex::open(&path)?);
    assert_eq!(raw_user_version(&path)?, 5);
    assert!(!dir.path().join("state.db.v2-backup").exists());
    Ok(())
}

#[test]
fn a_v2_database_is_backed_up_and_migrated() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let backup = dir.path().join("state.db.v2-backup");
    let writer = v2_database(&path)?;

    let index = SqliteStateIndex::open(&path)?;
    drop(writer);
    assert_eq!(
        index.get_vault(VAULT)?.ok_or("vault")?,
        VaultRecord {
            vault_id: VAULT.to_owned(),
            local_path: "/vaults/papers".to_owned(),
            remote: remote(),
            last_etag: Some("etag-2".to_owned()),
            filter_preset: true,
            state: VaultState::Hold,
            last_synced_at_ms: Some(900),
            last_error: None,
            watch_error: Some("no watch".to_owned()),
            filter_gen: 0,
        },
        "data is kept"
    );
    assert_eq!(index.list_entries(VAULT)?.len(), 1);
    let held = open_hold(&index, VAULT)?;
    assert_eq!(held.approval_token.as_deref(), Some("aaaaaaaaaaaa"));
    assert!(held.approval_requested, "the request survives: {held:?}");
    assert_eq!(ids(&index.pending_approvals()?), [held.issue_id]);
    assert_eq!(index.list_issues(true)?.len(), 2);
    drop(index);
    assert_eq!(raw_user_version(&path)?, 5);
    assert_eq!(trash_state(&path, VAULT)?, 0, "existing vaults start at 0");
    assert!(!dir.path().join("state.db.v1-backup").exists());

    // The backup is a consistent v2 copy, including rows that were still in the WAL.
    assert_eq!(raw_user_version(&backup)?, 2);
    let backed_up: i64 = Connection::open(&backup)?.query_row(
        "SELECT COUNT(*) FROM inbox_issues WHERE requested_action = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(backed_up, 1);
    assert!(!has_column(&backup, "vaults", "trash_state")?);

    // Opening the migrated database again changes nothing.
    let before = std::fs::read(&backup)?;
    drop(SqliteStateIndex::open(&path)?);
    assert_eq!(std::fs::read(&backup)?, before);
    assert_eq!(raw_user_version(&path)?, 5);
    Ok(())
}

#[test]
fn a_v1_database_goes_on_to_v3_and_keeps_a_backup_of_each_step() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let writer = v1_database(&path)?;
    let index = SqliteStateIndex::open(&path)?;
    drop(writer);
    let migrated = index.get_vault(VAULT)?.ok_or("vault")?;
    assert_eq!(migrated.last_etag.as_deref(), Some("etag-1"));
    assert_eq!(migrated.state, VaultState::Synced);
    drop(index);

    assert_eq!(raw_user_version(&path)?, 5);
    assert_eq!(trash_state(&path, VAULT)?, 0);
    let v1_backup = dir.path().join("state.db.v1-backup");
    let v2_backup = dir.path().join("state.db.v2-backup");
    assert_eq!(raw_user_version(&v1_backup)?, 1);
    assert!(!has_column(&v1_backup, "vaults", "last_error")?);
    assert_eq!(raw_user_version(&v2_backup)?, 2);
    assert!(has_column(&v2_backup, "vaults", "last_error")?);
    assert!(!has_column(&v2_backup, "vaults", "trash_state")?);
    Ok(())
}

#[test]
fn v2_backups_follow_the_v1_backup_rules() -> TestResult {
    // A partial file left by a crash is replaced.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let partial = dir.path().join("state.db.v2-backup.partial");
    std::fs::write(&partial, b"half a database")?;
    let writer = v2_database(&path)?;
    drop(SqliteStateIndex::open(&path)?);
    drop(writer);
    assert!(!partial.exists(), "the stale partial file is gone");
    assert_eq!(
        raw_user_version(&dir.path().join("state.db.v2-backup"))?,
        2,
        "the backup under the final name is a whole v2 database"
    );

    // An existing backup is never overwritten.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let backup = dir.path().join("state.db.v2-backup");
    std::fs::write(&backup, b"keep me")?;
    let writer = v2_database(&path)?;
    let index = SqliteStateIndex::open(&path)?;
    drop(writer);
    assert!(index.get_vault(VAULT)?.is_some());
    assert_eq!(std::fs::read(&backup)?, b"keep me");
    drop(index);
    assert_eq!(raw_user_version(&path)?, 5);
    Ok(())
}

#[test]
fn two_processes_opening_a_v2_database_at_once_both_succeed() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    drop(v2_database(&path)?);

    let barrier = Arc::new(Barrier::new(2));
    let openers: Vec<_> = (0..2)
        .map(|_| {
            let barrier = Arc::clone(&barrier);
            let path = path.clone();
            std::thread::spawn(move || -> Result<(), IndexError> {
                barrier.wait();
                let index = SqliteStateIndex::open(&path)?;
                index.get_vault(VAULT).map(drop)
            })
        })
        .collect();
    for opener in openers {
        opener.join().map_err(|_| "opener thread panicked")??;
    }
    assert_eq!(raw_user_version(&path)?, 5);
    assert_eq!(raw_user_version(&dir.path().join("state.db.v2-backup"))?, 2);
    assert!(!dir.path().join("state.db.v2-backup.partial").exists());
    Ok(())
}

/// Columns, foreign keys and indexes of the four tables, whitespace in index SQL collapsed.
fn schema_shape(path: &Path) -> TestResult<Vec<String>> {
    let conn = Connection::open(path)?;
    let mut shape = Vec::new();
    for table in ["vaults", "entries", "inbox_issues", "blocked_paths"] {
        let mut statement = conn.prepare("SELECT * FROM pragma_table_info(?1)")?;
        let columns = statement.query_map([table], |row| {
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
        let mut statement = conn.prepare("SELECT * FROM pragma_foreign_key_list(?1)")?;
        let keys = statement.query_map([table], |row| {
            Ok(format!(
                "{table} fk {} -> {}.{} on delete {}",
                row.get::<_, String>("from")?,
                row.get::<_, String>("table")?,
                row.get::<_, String>("to")?,
                row.get::<_, String>("on_delete")?,
            ))
        })?;
        for key in keys {
            shape.push(key?);
        }
        let without_rowid: i64 = conn.query_row(
            "SELECT wr FROM pragma_table_list WHERE name = ?1",
            [table],
            |row| row.get(0),
        )?;
        shape.push(format!("{table} without_rowid={without_rowid}"));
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
fn migrated_databases_have_the_same_v3_schema_as_a_new_one() -> TestResult {
    let dir = tempfile::tempdir()?;
    let fresh = dir.path().join("fresh.db");
    let from_v2 = dir.path().join("from-v2.db");
    let from_v1 = dir.path().join("from-v1.db");
    drop(SqliteStateIndex::open(&fresh)?);
    let writer = v2_database(&from_v2)?;
    drop(SqliteStateIndex::open(&from_v2)?);
    drop(writer);
    let writer = v1_database(&from_v1)?;
    drop(SqliteStateIndex::open(&from_v1)?);
    drop(writer);

    let shape = schema_shape(&fresh)?;
    assert_eq!(shape, schema_shape(&from_v2)?);
    assert_eq!(shape, schema_shape(&from_v1)?);
    for line in [
        "vaults.trash_state: INTEGER notnull=1 default=Some(\"0\") pk=0",
        "blocked_paths.vault_id: TEXT notnull=1 default=None pk=1",
        "blocked_paths.path: TEXT notnull=1 default=None pk=2",
        "blocked_paths.reason: INTEGER notnull=1 default=None pk=0",
        "blocked_paths fk vault_id -> vaults.vault_id on delete CASCADE",
        "blocked_paths without_rowid=1",
    ] {
        assert!(
            shape.iter().any(|item| item == line),
            "missing {line} in {shape:#?}"
        );
    }
    assert_eq!(
        shape
            .iter()
            .rfind(|item| item.starts_with("vaults."))
            .map(String::as_str),
        Some("vaults.filter_gen: INTEGER notnull=1 default=Some(\"0\") pk=0"),
        "filter_gen is the last column of vaults"
    );
    assert_eq!(
        shape
            .iter()
            .filter(|item| item.starts_with("blocked_paths."))
            .count(),
        3,
        "{shape:#?}"
    );
    Ok(())
}

#[test]
fn blocked_paths_go_away_with_their_vault() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    drop(index);
    let conn = Connection::open(&path)?;
    conn.execute_batch("PRAGMA foreign_keys = ON")?;
    conn.execute(
        "INSERT INTO blocked_paths (vault_id, path, reason) VALUES (?1, 'bad:name.txt', 1)",
        [VAULT],
    )?;
    conn.execute(
        "INSERT INTO blocked_paths (vault_id, path, reason) VALUES (?1, 'big.iso', 3)",
        [OTHER],
    )?;
    let duplicate = conn.execute(
        "INSERT INTO blocked_paths (vault_id, path, reason) VALUES (?1, 'bad:name.txt', 2)",
        [VAULT],
    );
    assert!(duplicate.is_err(), "one row per (vault, path)");
    let unknown = conn.execute(
        "INSERT INTO blocked_paths (vault_id, path, reason) VALUES ('missing', 'x', 1)",
        [],
    );
    assert!(unknown.is_err(), "the vault must exist");

    conn.execute("DELETE FROM vaults WHERE vault_id = ?1", [VAULT])?;
    let left: Vec<String> = conn
        .prepare("SELECT vault_id FROM blocked_paths ORDER BY vault_id")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    assert_eq!(left, [OTHER]);
    Ok(())
}
