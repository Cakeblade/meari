use std::collections::BTreeMap;

use meari_core::index::{BlockedPath, BlockedReason, IndexError, IssueResolution};
use rusqlite::{Transaction, params};

use super::{backend, inbox};

pub(super) fn replace_paths(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    paths: &[BlockedPath],
) -> Result<(), IndexError> {
    let mut previous = read_paths(transaction, vault_id)?;
    let mut current = BTreeMap::new();
    for path in paths {
        current.entry(path.path.as_str()).or_insert(path);
    }

    let mut write_path = transaction
        .prepare(
            "INSERT INTO blocked_paths (vault_id, path, reason) VALUES (?1, ?2, ?3)
             ON CONFLICT(vault_id, path) DO UPDATE SET reason = excluded.reason",
        )
        .map_err(backend)?;
    let mut delete_path = transaction
        .prepare("DELETE FROM blocked_paths WHERE vault_id = ?1 AND path = ?2")
        .map_err(backend)?;
    let mut find_open_issue = transaction
        .prepare(inbox::OPEN_ISSUE_SQL)
        .map_err(backend)?;
    let mut open_issue = transaction
        .prepare(
            "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
             VALUES (?1, 2, ?2, ?3, ?4)
             ON CONFLICT(vault_id, kind, target_path) WHERE resolved = 0 DO NOTHING",
        )
        .map_err(backend)?;
    let mut close_issue = transaction
        .prepare(
            "UPDATE inbox_issues SET resolved = ?3, requested_action = NULL
             WHERE vault_id = ?1 AND kind = 2 AND target_path = ?2 AND resolved = 0",
        )
        .map_err(backend)?;
    let completed = inbox::resolution_to_code(IssueResolution::Completed);

    for (path, blocked) in current {
        let old_reason = previous.remove(path);
        if old_reason == Some(blocked.reason) {
            continue;
        }
        write_path
            .execute(params![vault_id, path, reason_to_code(blocked.reason)])
            .map_err(backend)?;
        if old_reason.is_some() {
            close_issue
                .execute(params![vault_id, path, completed])
                .map_err(backend)?;
        }
        if find_open_issue
            .exists(params![vault_id, 2, path])
            .map_err(backend)?
        {
            continue;
        }
        open_issue
            .execute(params![vault_id, path, blocked.detail, at_ms])
            .map_err(backend)?;
    }

    for path in previous.into_keys() {
        delete_path
            .execute(params![vault_id, path])
            .map_err(backend)?;
        close_issue
            .execute(params![vault_id, path, completed])
            .map_err(backend)?;
    }
    Ok(())
}

fn read_paths(
    transaction: &Transaction<'_>,
    vault_id: &str,
) -> Result<BTreeMap<String, BlockedReason>, IndexError> {
    let mut statement = transaction
        .prepare("SELECT path, reason FROM blocked_paths WHERE vault_id = ?1")
        .map_err(backend)?;
    let mut rows = statement.query([vault_id]).map_err(backend)?;
    let mut paths = BTreeMap::new();
    while let Some(row) = rows.next().map_err(backend)? {
        let path = row.get(0).map_err(backend)?;
        let reason = reason_from_code(row.get(1).map_err(backend)?)?;
        paths.insert(path, reason);
    }
    Ok(paths)
}

fn reason_from_code(code: i64) -> Result<BlockedReason, IndexError> {
    match code {
        1 => Ok(BlockedReason::InvalidName),
        2 => Ok(BlockedReason::CaseCollision),
        3 => Ok(BlockedReason::FileTooLarge),
        value => Err(IndexError::Backend(format!(
            "invalid blocked reason: {value}"
        ))),
    }
}

fn reason_to_code(reason: BlockedReason) -> i64 {
    match reason {
        BlockedReason::InvalidName => 1,
        BlockedReason::CaseCollision => 2,
        BlockedReason::FileTooLarge => 3,
    }
}
