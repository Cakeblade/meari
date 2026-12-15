//! Contract tests for removing a vault from the state database and for issue numbers that never
//! go back (docs/modules/daemon/interface.md §2 "이슈 번호" and rule 5, docs/data-spec.md §3,
//! docs/plans/M6.md "M6-a 설계" a-01). Written by the lead before the implementation; workers
//! must not edit this file.

use std::path::{Path, PathBuf};

use meari_core::index::{
    BlockedPath, BlockedReason, ConflictCopyRecord, IndexError, IndexMutation, IssueCounts,
    IssueInbox, RemoteIdentity, RoundRecord, StateIndex, TrashCheck, VaultState,
};
use meari_core::model::{EntryRecord, SyncStatus, TaggedHash};
use meari_index::sqlite::SqliteStateIndex;
use rusqlite::Connection;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const VAULT: &str = "papers";
const OTHER: &str = "notes";
const VAULT_PATH: &str = "/vaults/papers";

fn remote() -> RemoteIdentity {
    RemoteIdentity::new("https://account.r2.cloudflarestorage.com", "meari-test")
}

/// A file database with two vaults. The path lets tests read and change rows the trait does not
/// expose. Bind `_dir` when destructuring: `..` would drop the folder at the end of the statement.
struct Fixture {
    _dir: TempDir,
    path: PathBuf,
    index: SqliteStateIndex,
}

fn fixture() -> TestResult<Fixture> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("state.db");
    let index = SqliteStateIndex::open(&path)?;
    index.register_vault(VAULT, VAULT_PATH, &remote())?;
    index.register_vault(OTHER, "/vaults/notes", &remote())?;
    Ok(Fixture {
        _dir: dir,
        path,
        index,
    })
}

fn file(name: &str, content: u8) -> EntryRecord {
    let hash = TaggedHash::new(1, vec![content; 32]);
    EntryRecord {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash.clone()),
        local_hash: Some(hash),
        size: 1_000,
        mtime_ns: 1_700_000_000_000_000_000,
        status: SyncStatus::Synced,
    }
}

fn completed(
    at_ms: i64,
    copies: &[&str],
    trash: Option<bool>,
    blocked: Option<&[&str]>,
) -> RoundRecord {
    RoundRecord::Completed {
        at_ms,
        conflict_copies: copies
            .iter()
            .map(|copy| ConflictCopyRecord {
                copy_path: (*copy).to_owned(),
                detail: format!("conflict copy {copy}"),
            })
            .collect(),
        trash: trash.map(|over_limit| TrashCheck {
            over_limit,
            detail: format!("trash measured at {at_ms}"),
        }),
        blocked: blocked.map(|paths| {
            paths
                .iter()
                .map(|path| BlockedPath {
                    path: (*path).to_owned(),
                    reason: BlockedReason::InvalidName,
                    detail: format!("{path} cannot be used here"),
                })
                .collect()
        }),
    }
}

fn conflict(at_ms: i64, copy: &str) -> RoundRecord {
    completed(at_ms, &[copy], None, None)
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

fn latest(index: &SqliteStateIndex) -> TestResult<Option<i64>> {
    Ok(index.issue_counts()?.latest_issue_id)
}

fn require_latest(index: &SqliteStateIndex) -> TestResult<i64> {
    latest(index)?.ok_or_else(|| "no issue id was issued".into())
}

/// Ids of the vault's issues, open or closed.
fn issue_ids(index: &SqliteStateIndex, vault_id: &str) -> TestResult<Vec<i64>> {
    Ok(index
        .list_issues(true)?
        .into_iter()
        .filter(|issue| issue.vault_id == vault_id)
        .map(|issue| issue.issue_id)
        .collect())
}

/// Opens a fresh conflict issue on `OTHER` and returns its id.
fn open_new_issue(index: &SqliteStateIndex, at_ms: i64, copy: &str) -> TestResult<i64> {
    index.record_round(OTHER, &conflict(at_ms, copy))?;
    issue_ids(index, OTHER)?
        .into_iter()
        .max()
        .ok_or_else(|| "the new issue is missing".into())
}

fn count(path: &Path, table: &str, vault_id: &str) -> TestResult<i64> {
    Ok(Connection::open(path)?.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE vault_id = ?1"),
        [vault_id],
        |row| row.get(0),
    )?)
}

fn trash_state(path: &Path, vault_id: &str) -> TestResult<i64> {
    Ok(Connection::open(path)?.query_row(
        "SELECT trash_state FROM vaults WHERE vault_id = ?1",
        [vault_id],
        |row| row.get(0),
    )?)
}

/// Gives both vaults entries, open and closed issues, and blocked paths.
fn populate(index: &SqliteStateIndex) -> TestResult {
    for vault_id in [VAULT, OTHER] {
        index.apply_batch(
            vault_id,
            &[
                IndexMutation::Upsert(file("a.txt", 1)),
                IndexMutation::Upsert(file("b.txt", 2)),
            ],
            Some("\"etag-1\""),
        )?;
        index.record_round(
            vault_id,
            &completed(1_000, &["a (pc-b).txt"], Some(true), Some(&["x:y.txt"])),
        )?;
        index.record_round(vault_id, &conflict(2_000, "b (pc-b).txt"))?;
    }
    let first = issue_ids(index, VAULT)?
        .into_iter()
        .min()
        .ok_or("papers has no issues")?;
    index.acknowledge(first)?;
    Ok(())
}

// ---- remove_vault (daemon §2 rule 5, data-spec §3 ①) ----

#[test]
fn removing_a_vault_deletes_its_rows_and_leaves_the_other_vault() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    populate(&index)?;
    let other_vault = index.get_vault(OTHER)?;
    let other_entries = index.list_entries(OTHER)?;
    let other_issues: Vec<_> = index
        .list_issues(true)?
        .into_iter()
        .filter(|issue| issue.vault_id == OTHER)
        .collect();
    assert!(
        count(&path, "blocked_paths", VAULT)? > 0,
        "the fixture blocks a path"
    );

    index.remove_vault(VAULT)?;

    assert_eq!(index.get_vault(VAULT)?, None);
    let ids: Vec<_> = index
        .list_vaults()?
        .into_iter()
        .map(|vault| vault.vault_id)
        .collect();
    assert_eq!(ids, [OTHER]);
    assert!(matches!(
        index.list_entries(VAULT),
        Err(IndexError::VaultNotFound(id)) if id == VAULT
    ));
    assert_eq!(count(&path, "entries", VAULT)?, 0);
    assert_eq!(count(&path, "inbox_issues", VAULT)?, 0, "open and closed");
    assert_eq!(count(&path, "blocked_paths", VAULT)?, 0);

    assert_eq!(index.get_vault(OTHER)?, other_vault);
    assert_eq!(index.list_entries(OTHER)?, other_entries);
    let remaining: Vec<_> = index
        .list_issues(true)?
        .into_iter()
        .filter(|issue| issue.vault_id == OTHER)
        .collect();
    assert_eq!(remaining, other_issues);
    assert!(count(&path, "blocked_paths", OTHER)? > 0);
    Ok(())
}

#[test]
fn removing_an_unregistered_vault_is_vault_not_found() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    assert!(matches!(
        index.remove_vault("ghost"),
        Err(IndexError::VaultNotFound(id)) if id == "ghost"
    ));

    index.remove_vault(VAULT)?;
    assert!(
        matches!(index.remove_vault(VAULT), Err(IndexError::VaultNotFound(id)) if id == VAULT),
        "a second removal finds nothing"
    );
    assert!(index.get_vault(OTHER)?.is_some());
    Ok(())
}

#[test]
fn a_removed_vault_can_be_registered_again_from_scratch() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    populate(&index)?;
    index.record_round(VAULT, &hold(3_000, "aaaaaaaaaaaa"))?;
    let before = index.get_vault(VAULT)?.ok_or("papers")?;
    assert_eq!(before.state, VaultState::Hold);
    assert_eq!(trash_state(&path, VAULT)?, 1);

    index.remove_vault(VAULT)?;
    index.register_vault(VAULT, VAULT_PATH, &remote())?;

    let again = index.get_vault(VAULT)?.ok_or("papers again")?;
    assert_eq!(again.local_path, VAULT_PATH);
    assert_eq!(again.remote, remote());
    assert_eq!(again.last_etag, None);
    assert_eq!(again.state, VaultState::Synced);
    assert_eq!(again.last_synced_at_ms, None);
    assert_eq!(again.last_error, None);
    assert_eq!(again.watch_error, None);
    assert_eq!(trash_state(&path, VAULT)?, 0);
    assert!(index.list_entries(VAULT)?.is_empty(), "no entries");
    assert!(issue_ids(&index, VAULT)?.is_empty(), "no issues");
    assert_eq!(count(&path, "blocked_paths", VAULT)?, 0);
    Ok(())
}

// ---- Issue numbers (daemon §2 "이슈 번호") ----

#[test]
fn a_new_database_has_no_latest_issue_id() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    assert_eq!(
        index.issue_counts()?,
        IssueCounts {
            unresolved: 0,
            latest_issue_id: None,
        }
    );
    Ok(())
}

#[test]
fn removing_the_vault_with_the_newest_issue_keeps_the_latest_id() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(OTHER, &conflict(1_000, "a (pc-b).txt"))?;
    index.record_round(VAULT, &conflict(2_000, "a (pc-b).txt"))?;
    let newest = issue_ids(&index, VAULT)?
        .into_iter()
        .max()
        .ok_or("papers has no issue")?;
    assert_eq!(latest(&index)?, Some(newest));

    index.remove_vault(VAULT)?;
    assert_eq!(latest(&index)?, Some(newest), "does not go back");
    assert_eq!(
        index.issue_counts()?.unresolved,
        1,
        "the other vault's issue"
    );

    let next = open_new_issue(&index, 3_000, "c (pc-b).txt")?;
    assert!(next > newest, "{next} after {newest}");
    assert_eq!(latest(&index)?, Some(next));
    Ok(())
}

#[test]
fn the_latest_id_survives_removing_every_issue() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(VAULT, &conflict(1_000, "a (pc-b).txt"))?;
    let only = require_latest(&index)?;

    index.remove_vault(VAULT)?;
    assert!(
        index.list_issues(true)?.is_empty(),
        "no issue rows are left"
    );
    assert_eq!(
        index.issue_counts()?,
        IssueCounts {
            unresolved: 0,
            latest_issue_id: Some(only),
        }
    );

    index.register_vault(VAULT, VAULT_PATH, &remote())?;
    index.record_round(VAULT, &conflict(2_000, "a (pc-b).txt"))?;
    let next = require_latest(&index)?;
    assert!(next > only, "{next} after {only}");
    Ok(())
}

#[test]
fn recording_an_open_conflict_copy_again_uses_no_issue_number() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(VAULT, &conflict(1_000, "a (pc-b).txt"))?;
    let opened = require_latest(&index)?;

    index.record_round(VAULT, &conflict(2_000, "a (pc-b).txt"))?;
    assert_eq!(issue_ids(&index, VAULT)?, [opened], "still one issue");
    assert_eq!(latest(&index)?, Some(opened));

    let next = open_new_issue(&index, 3_000, "c (pc-b).txt")?;
    assert_eq!(next, opened + 1, "no number was spent on the repeat");
    Ok(())
}

#[test]
fn reopening_an_open_trash_issue_uses_no_issue_number() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &completed(1_000, &[], Some(true), None))?;
    let opened = require_latest(&index)?;
    // The open issue stays while the state goes back to 0, so the round tries to open it again.
    Connection::open(&path)?.execute(
        "UPDATE vaults SET trash_state = 0 WHERE vault_id = ?1",
        [VAULT],
    )?;

    index.record_round(VAULT, &completed(2_000, &[], Some(true), None))?;
    assert_eq!(issue_ids(&index, VAULT)?, [opened], "still one issue");
    assert_eq!(trash_state(&path, VAULT)?, 1);
    assert_eq!(latest(&index)?, Some(opened));

    let next = open_new_issue(&index, 3_000, "c (pc-b).txt")?;
    assert_eq!(next, opened + 1, "no number was spent on the repeat");
    Ok(())
}

#[test]
fn reopening_an_open_blocked_issue_uses_no_issue_number() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    let record = completed(1_000, &[], None, Some(&["x:y.txt"]));
    index.record_round(VAULT, &record)?;
    let opened = require_latest(&index)?;
    // The open issue stays while its row goes, so the round tries to open it again.
    Connection::open(&path)?.execute("DELETE FROM blocked_paths WHERE vault_id = ?1", [VAULT])?;

    index.record_round(VAULT, &record)?;
    assert_eq!(issue_ids(&index, VAULT)?, [opened], "still one issue");
    assert_eq!(count(&path, "blocked_paths", VAULT)?, 1);
    assert_eq!(latest(&index)?, Some(opened));

    let next = open_new_issue(&index, 3_000, "c (pc-b).txt")?;
    assert_eq!(next, opened + 1, "no number was spent on the repeat");
    Ok(())
}

#[test]
fn recording_the_same_hold_again_uses_no_issue_number() -> TestResult {
    let Fixture { _dir, index, .. } = fixture()?;
    index.record_round(VAULT, &hold(1_000, "aaaaaaaaaaaa"))?;
    let opened = require_latest(&index)?;

    index.record_round(VAULT, &hold(2_000, "aaaaaaaaaaaa"))?;
    assert_eq!(issue_ids(&index, VAULT)?, [opened], "still one issue");
    assert_eq!(latest(&index)?, Some(opened));

    let next = open_new_issue(&index, 3_000, "c (pc-b).txt")?;
    assert_eq!(next, opened + 1, "no number was spent on the repeat");
    Ok(())
}

#[test]
fn a_sequence_already_ahead_of_the_rows_is_reported_and_continued() -> TestResult {
    let Fixture { _dir, path, index } = fixture()?;
    index.record_round(VAULT, &conflict(1_000, "a (pc-b).txt"))?;
    // Databases from before M6 may have spent numbers on ignored inserts.
    Connection::open(path)?.execute(
        "UPDATE sqlite_sequence SET seq = 40 WHERE name = 'inbox_issues'",
        [],
    )?;
    assert_eq!(latest(&index)?, Some(40));

    let next = open_new_issue(&index, 2_000, "c (pc-b).txt")?;
    assert_eq!(next, 41);
    assert_eq!(latest(&index)?, Some(41));
    Ok(())
}
