//! Contract tests for blocked paths in the state database (docs/modules/daemon/interface.md §2
//! rule 7, docs/data-spec.md §3 ④, docs/plans/M5.md "M5-f 설계" 2): a completed round replaces the
//! vault's set of blocked paths and opens or closes one `Blocked` issue per path.
//! Written by the lead before the implementation; workers must not edit this file.

use std::path::{Path, PathBuf};

use meari_core::index::{
    BlockedPath, BlockedReason, InboxIssue, IndexError, IssueInbox, IssueKind, IssueResolution,
    RemoteIdentity, RoundRecord, StateIndex,
};
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::Connection;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VAULT: &str = "papers";
const OTHER: &str = "notes";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test")
}

/// A file database with two vaults. Bind `_dir` when destructuring: `..` would drop the folder.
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

fn blocked(path: &str, reason: BlockedReason, at_ms: i64) -> BlockedPath {
    BlockedPath {
        path: path.to_owned(),
        reason,
        detail: format!("{reason:?} seen at {at_ms}"),
    }
}

/// A completed round that measured these blocked paths.
fn round(at_ms: i64, paths: &[(&str, BlockedReason)]) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: Vec::new(),
        trash: None,
        blocked: Some(
            paths
                .iter()
                .map(|(path, reason)| blocked(path, *reason, at_ms))
                .collect(),
        ),
    }
}

/// A completed round that did not measure blocked paths.
fn unmeasured(at_ms: i64) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: Vec::new(),
        trash: None,
        blocked: None,
    }
}

/// Every `Blocked` issue of `vault_id`, open or closed, oldest first.
fn blocked_issues(index: &SqliteStateIndex, vault_id: &str) -> TestResult<Vec<InboxIssue>> {
    let mut issues: Vec<InboxIssue> = index
        .list_issues(true)?
        .into_iter()
        .filter(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::Blocked)
        .collect();
    issues.reverse();
    Ok(issues)
}

fn open_for(
    index: &SqliteStateIndex,
    vault_id: &str,
    path: &str,
) -> TestResult<Option<InboxIssue>> {
    Ok(blocked_issues(index, vault_id)?
        .into_iter()
        .find(|issue| issue.target_path == path && issue.resolution.is_none()))
}

fn require_open(index: &SqliteStateIndex, vault_id: &str, path: &str) -> TestResult<InboxIssue> {
    open_for(index, vault_id, path)?
        .ok_or_else(|| format!("no open blocked issue for {vault_id}:{path}").into())
}

/// The `blocked_paths` rows of `vault_id` as (path, reason code), in path order.
fn rows(db: &Path, vault_id: &str) -> TestResult<Vec<(String, i64)>> {
    let conn = Connection::open(db)?;
    let mut statement =
        conn.prepare("SELECT path, reason FROM blocked_paths WHERE vault_id = ?1 ORDER BY path")?;
    let rows = statement
        .query_map([vault_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn issue(index: &SqliteStateIndex, issue_id: i64) -> TestResult<InboxIssue> {
    index
        .get_issue(issue_id)?
        .ok_or_else(|| format!("issue #{issue_id} not found").into())
}

#[test]
fn newly_blocked_paths_open_one_issue_each() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(
        VAULT,
        &round(
            1_000,
            &[
                ("a:b.txt", BlockedReason::InvalidName),
                ("video/big.iso", BlockedReason::FileTooLarge),
            ],
        ),
    )?;

    let name = require_open(&index, VAULT, "a:b.txt")?;
    assert_eq!(
        name,
        InboxIssue {
            issue_id: name.issue_id,
            vault_id: VAULT.to_owned(),
            kind: IssueKind::Blocked,
            target_path: "a:b.txt".to_owned(),
            detail_msg: "InvalidName seen at 1000".to_owned(),
            created_at_ms: 1_000,
            approval_token: None,
            approval_requested: false,
            excludable: false,
            resolution: None,
        }
    );
    let big = require_open(&index, VAULT, "video/big.iso")?;
    assert_eq!(big.detail_msg, "FileTooLarge seen at 1000");
    assert_eq!(
        rows(&path, VAULT)?,
        [("a:b.txt".to_owned(), 1), ("video/big.iso".to_owned(), 3)]
    );
    // A completed round still does what it always did.
    let vault = index.get_vault(VAULT)?.ok_or("vault")?;
    assert_eq!(vault.last_synced_at_ms, Some(1_000));
    Ok(())
}

#[test]
fn a_path_still_blocked_keeps_its_issue_and_stays_quiet_after_acknowledge() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    let set = [("a:b.txt", BlockedReason::InvalidName)];
    index.record_round(VAULT, &round(1_000, &set))?;
    let first = require_open(&index, VAULT, "a:b.txt")?;

    index.record_round(VAULT, &round(2_000, &set))?;
    assert_eq!(
        blocked_issues(&index, VAULT)?,
        std::slice::from_ref(&first),
        "no second issue, and the first keeps its text"
    );

    index.acknowledge(first.issue_id)?;
    index.record_round(VAULT, &round(3_000, &set))?;
    assert_eq!(open_for(&index, VAULT, "a:b.txt")?, None, "not reopened");
    assert_eq!(blocked_issues(&index, VAULT)?.len(), 1);
    assert_eq!(rows(&path, VAULT)?, [("a:b.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn a_fixed_path_closes_its_issue_and_a_new_block_opens_a_new_one() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    let set = [("a:b.txt", BlockedReason::InvalidName)];
    index.record_round(VAULT, &round(1_000, &set))?;
    let first = require_open(&index, VAULT, "a:b.txt")?;

    index.record_round(VAULT, &round(2_000, &[]))?;
    assert_eq!(
        issue(&index, first.issue_id)?.resolution,
        Some(IssueResolution::Completed)
    );
    assert_eq!(rows(&path, VAULT)?, Vec::<(String, i64)>::new());

    index.record_round(VAULT, &round(3_000, &set))?;
    let again = require_open(&index, VAULT, "a:b.txt")?;
    assert!(again.issue_id > first.issue_id, "{again:?}");

    // Acknowledged, fixed, and blocked again: a new issue too.
    index.acknowledge(again.issue_id)?;
    index.record_round(VAULT, &round(4_000, &[]))?;
    assert_eq!(
        issue(&index, again.issue_id)?.resolution,
        Some(IssueResolution::Acknowledged),
        "a closed issue keeps how it was closed"
    );
    index.record_round(VAULT, &round(5_000, &set))?;
    let third = require_open(&index, VAULT, "a:b.txt")?;
    assert!(third.issue_id > again.issue_id);
    assert_eq!(third.created_at_ms, 5_000);
    Ok(())
}

#[test]
fn a_changed_reason_closes_the_old_issue_and_opens_a_new_one() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(
        VAULT,
        &round(1_000, &[("Notes.txt", BlockedReason::CaseCollision)]),
    )?;
    let first = require_open(&index, VAULT, "Notes.txt")?;

    index.record_round(
        VAULT,
        &round(2_000, &[("Notes.txt", BlockedReason::FileTooLarge)]),
    )?;
    assert_eq!(
        issue(&index, first.issue_id)?.resolution,
        Some(IssueResolution::Completed),
        "not Superseded: that is for holds"
    );
    let second = require_open(&index, VAULT, "Notes.txt")?;
    assert_eq!(second.detail_msg, "FileTooLarge seen at 2000");
    assert_eq!(rows(&path, VAULT)?, [("Notes.txt".to_owned(), 3)]);

    // A new reason opens a new issue even after the old one was acknowledged.
    index.acknowledge(second.issue_id)?;
    index.record_round(
        VAULT,
        &round(3_000, &[("Notes.txt", BlockedReason::InvalidName)]),
    )?;
    assert_eq!(
        issue(&index, second.issue_id)?.resolution,
        Some(IssueResolution::Acknowledged)
    );
    let third = require_open(&index, VAULT, "Notes.txt")?;
    assert_eq!(third.detail_msg, "InvalidName seen at 3000");
    assert_eq!(rows(&path, VAULT)?, [("Notes.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn rounds_that_do_not_measure_leave_blocked_paths_alone() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(
        VAULT,
        &round(1_000, &[("a:b.txt", BlockedReason::InvalidName)]),
    )?;
    let open = require_open(&index, VAULT, "a:b.txt")?;

    index.record_round(VAULT, &unmeasured(2_000))?;
    index.record_round(
        VAULT,
        &RoundRecord::NeedsApproval {
            at_ms: 3_000,
            token: "aaaaaaaaaaaa".to_owned(),
            target_path: String::new(),
            detail: "hold".to_owned(),
            excludable: false,
        },
    )?;
    index.record_round(
        VAULT,
        &RoundRecord::Failed {
            message: "offline".to_owned(),
        },
    )?;
    assert_eq!(require_open(&index, VAULT, "a:b.txt")?, open);
    assert_eq!(rows(&path, VAULT)?, [("a:b.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn each_vault_has_its_own_blocked_paths() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    let set = [("a:b.txt", BlockedReason::InvalidName)];
    index.record_round(VAULT, &round(1_000, &set))?;
    index.record_round(OTHER, &round(1_100, &set))?;
    let papers = require_open(&index, VAULT, "a:b.txt")?;
    let notes = require_open(&index, OTHER, "a:b.txt")?;
    assert_ne!(papers.issue_id, notes.issue_id);

    index.record_round(VAULT, &round(2_000, &[]))?;
    assert_eq!(open_for(&index, VAULT, "a:b.txt")?, None);
    assert_eq!(require_open(&index, OTHER, "a:b.txt")?, notes);
    assert_eq!(rows(&path, OTHER)?, [("a:b.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn a_path_listed_twice_counts_once_with_its_first_reason() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(
        VAULT,
        &round(
            1_000,
            &[
                ("a:b.txt", BlockedReason::InvalidName),
                ("a:b.txt", BlockedReason::FileTooLarge),
            ],
        ),
    )?;
    assert_eq!(blocked_issues(&index, VAULT)?.len(), 1);
    assert_eq!(
        require_open(&index, VAULT, "a:b.txt")?.detail_msg,
        "InvalidName seen at 1000"
    );
    assert_eq!(rows(&path, VAULT)?, [("a:b.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn writing_a_record_again_changes_nothing_and_never_fails_on_an_open_issue() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    let record = round(1_000, &[("a:b.txt", BlockedReason::InvalidName)]);
    index.record_round(VAULT, &record)?;
    let before = blocked_issues(&index, VAULT)?;
    // The vault loop writes a record again when writing it failed (a "밀린 기록").
    index.record_round(VAULT, &record)?;
    assert_eq!(blocked_issues(&index, VAULT)?, before);

    // An open issue whose row went missing: opening it again does not fail.
    Connection::open(&path)?.execute("DELETE FROM blocked_paths WHERE vault_id = ?1", [VAULT])?;
    index.record_round(VAULT, &record)?;
    assert_eq!(
        blocked_issues(&index, VAULT)?,
        before,
        "still one open issue"
    );
    assert_eq!(rows(&path, VAULT)?, [("a:b.txt".to_owned(), 1)]);
    Ok(())
}

#[test]
fn an_unknown_reason_in_the_table_is_a_backend_error() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    Connection::open(&path)?.execute(
        "INSERT INTO blocked_paths (vault_id, path, reason) VALUES (?1, 'x', 9)",
        [VAULT],
    )?;
    let result = index.record_round(VAULT, &round(1_000, &[]));
    assert!(matches!(result, Err(IndexError::Backend(_))), "{result:?}");
    Ok(())
}

#[test]
fn blocked_issues_can_only_be_acknowledged() -> TestResult {
    let Fixture {
        _dir,
        path: _,
        index,
    } = fixture()?;
    index.record_round(
        VAULT,
        &round(1_000, &[("a:b.txt", BlockedReason::InvalidName)]),
    )?;
    let open = require_open(&index, VAULT, "a:b.txt")?;
    let result = index.request_approval(open.issue_id);
    assert!(
        matches!(
            result,
            Err(IndexError::IssueActionNotAllowed {
                kind: IssueKind::Blocked,
                ..
            })
        ),
        "{result:?}"
    );
    let acknowledged = index.acknowledge(open.issue_id)?;
    assert_eq!(acknowledged.resolution, Some(IssueResolution::Acknowledged));
    Ok(())
}
