use meari_core::builtin::ExclusionRule;
use meari_core::index::{
    ConflictCopyRecord, InboxIssue, IndexError, IssueCounts, IssueInbox, IssueKind, IssueResolution,
};
use rusqlite::{Connection, Params, Row, Transaction, params};

use super::{SqliteStateIndex, backend, exclusions};

const ISSUE_COLUMNS: &str = "issue_id, vault_id, kind, target_path, detail_msg, created_at,
                            resolved, approval_token, requested_action, excludable";
// Even an INSERT ignored by ON CONFLICT advances the issue sequence.
pub(super) const OPEN_ISSUE_SQL: &str = "SELECT 1 FROM inbox_issues
    WHERE vault_id = ?1 AND kind = ?2 AND target_path = ?3 AND resolved = 0";

impl IssueInbox for SqliteStateIndex {
    fn list_issues(&self, include_resolved: bool) -> Result<Vec<InboxIssue>, IndexError> {
        let filter = if include_resolved {
            ""
        } else {
            "WHERE resolved = 0"
        };
        let sql =
            format!("SELECT {ISSUE_COLUMNS} FROM inbox_issues {filter} ORDER BY issue_id DESC");
        self.with_connection(|conn| query_issues(conn, &sql))
    }

    fn get_issue(&self, issue_id: i64) -> Result<Option<InboxIssue>, IndexError> {
        self.with_connection(|conn| issue_by_id(conn, issue_id))
    }

    fn request_approval(&self, issue_id: i64) -> Result<InboxIssue, IndexError> {
        self.with_write_transaction(|transaction| {
            let issue = require_issue(transaction, issue_id)?;
            require_open(transaction, &issue)?;
            let action = match issue.kind {
                IssueKind::MassChangeHold => 1,
                IssueKind::TrashThreshold => 2,
                IssueKind::Conflict | IssueKind::Blocked => return Err(action_not_allowed(&issue)),
            };
            if issue.approval_requested {
                return Ok(issue);
            }
            transaction
                .execute(
                    "UPDATE inbox_issues SET requested_action = ?2 WHERE issue_id = ?1",
                    params![issue_id, action],
                )
                .map_err(backend)?;
            require_issue(transaction, issue_id)
        })
    }

    fn pending_approvals(&self) -> Result<Vec<InboxIssue>, IndexError> {
        let sql = format!(
            "SELECT {ISSUE_COLUMNS} FROM inbox_issues
             WHERE kind = 3 AND resolved = 0 AND requested_action = 1 ORDER BY issue_id ASC"
        );
        self.with_connection(|conn| query_issues(conn, &sql))
    }

    fn pending_gc_approvals(&self) -> Result<Vec<InboxIssue>, IndexError> {
        let sql = format!(
            "SELECT {ISSUE_COLUMNS} FROM inbox_issues
             WHERE kind = 4 AND resolved = 0 AND requested_action = 2 ORDER BY issue_id ASC"
        );
        self.with_connection(|conn| query_issues(conn, &sql))
    }

    fn complete_gc_approval(&self, issue_id: i64) -> Result<(), IndexError> {
        self.with_write_transaction(|transaction| {
            let issue = require_issue(transaction, issue_id)?;
            if issue.kind != IssueKind::TrashThreshold {
                return Err(action_not_allowed(&issue));
            }
            if issue.resolution.is_some() {
                return Ok(());
            }
            close_issue(transaction, issue_id, IssueResolution::Completed)
        })
    }

    fn issue_counts(&self) -> Result<IssueCounts, IndexError> {
        self.with_connection(|conn| {
            let (unresolved, sequence, max_issue_id): (i64, Option<i64>, Option<i64>) = conn
                .query_row(
                    "SELECT (SELECT COUNT(*) FROM inbox_issues WHERE resolved = 0),
                            (SELECT seq FROM sqlite_sequence WHERE name = 'inbox_issues'),
                            (SELECT MAX(issue_id) FROM inbox_issues)",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .map_err(backend)?;
            let unresolved = usize::try_from(unresolved).map_err(|error| {
                IndexError::Backend(format!("unresolved issue count out of range: {error}"))
            })?;
            Ok(IssueCounts {
                unresolved,
                latest_issue_id: sequence.max(max_issue_id),
            })
        })
    }

    fn clear_approval_requests(&self) -> Result<usize, IndexError> {
        self.with_write_transaction(|transaction| {
            transaction
                .execute(
                    "UPDATE inbox_issues SET requested_action = NULL WHERE requested_action IS NOT NULL",
                    [],
                )
                .map_err(backend)
        })
    }

    fn acknowledge(&self, issue_id: i64) -> Result<InboxIssue, IndexError> {
        self.with_write_transaction(|transaction| {
            // Same order as request_approval: missing, then closed, then not allowed.
            let issue = require_issue(transaction, issue_id)?;
            require_open(transaction, &issue)?;
            if issue.kind == IssueKind::MassChangeHold {
                return Err(action_not_allowed(&issue));
            }
            close_issue(transaction, issue_id, IssueResolution::Acknowledged)?;
            require_issue(transaction, issue_id)
        })
    }

    fn exclude_hold_issue(&self, issue_id: i64) -> Result<InboxIssue, IndexError> {
        self.with_write_transaction(|transaction| {
            let issue = require_issue(transaction, issue_id)?;
            require_open(transaction, &issue)?;
            if issue.kind != IssueKind::MassChangeHold
                || !issue.excludable
                || issue.approval_requested
            {
                return Err(action_not_allowed(&issue));
            }
            // Insert the exclusion rule atomically without closing the hold issue; the next
            // round re-plans under the updated filter and resolves the hold if no longer needed.
            let rule = ExclusionRule::from_exact_path(&issue.target_path)?;
            exclusions::add_in_tx(transaction, &issue.vault_id, rule.as_str())?;
            Ok(issue)
        })
    }
}

fn query_issues(conn: &Connection, sql: &str) -> Result<Vec<InboxIssue>, IndexError> {
    let mut statement = conn.prepare(sql).map_err(backend)?;
    let mut rows = statement.query([]).map_err(backend)?;
    let mut issues = Vec::new();
    while let Some(row) = rows.next().map_err(backend)? {
        issues.push(row_to_issue(row)?);
    }
    Ok(issues)
}

fn issue_by_id(conn: &Connection, issue_id: i64) -> Result<Option<InboxIssue>, IndexError> {
    let sql = format!("SELECT {ISSUE_COLUMNS} FROM inbox_issues WHERE issue_id = ?1");
    query_issue(conn, &sql, [issue_id])
}

fn require_issue(conn: &Connection, issue_id: i64) -> Result<InboxIssue, IndexError> {
    issue_by_id(conn, issue_id)?.ok_or(IndexError::IssueNotFound(issue_id))
}

fn require_open(conn: &Connection, issue: &InboxIssue) -> Result<(), IndexError> {
    let Some(resolution) = issue.resolution else {
        return Ok(());
    };
    let replaced_by = if resolution == IssueResolution::Superseded {
        open_hold(conn, &issue.vault_id)?.map(|issue| issue.issue_id)
    } else {
        None
    };
    Err(IndexError::IssueClosed {
        issue_id: issue.issue_id,
        resolution,
        replaced_by,
    })
}

fn action_not_allowed(issue: &InboxIssue) -> IndexError {
    IndexError::IssueActionNotAllowed {
        issue_id: issue.issue_id,
        kind: issue.kind,
    }
}

pub(super) fn open_hold(
    conn: &Connection,
    vault_id: &str,
) -> Result<Option<InboxIssue>, IndexError> {
    let sql = format!(
        "SELECT {ISSUE_COLUMNS} FROM inbox_issues WHERE vault_id = ?1 AND kind = 3 AND resolved = 0"
    );
    query_issue(conn, &sql, [vault_id])
}

pub(super) fn open_trash_threshold(
    conn: &Connection,
    vault_id: &str,
) -> Result<Option<InboxIssue>, IndexError> {
    let sql = format!(
        "SELECT {ISSUE_COLUMNS} FROM inbox_issues WHERE vault_id = ?1 AND kind = 4 AND resolved = 0"
    );
    query_issue(conn, &sql, [vault_id])
}

fn query_issue(
    conn: &Connection,
    sql: &str,
    params: impl Params,
) -> Result<Option<InboxIssue>, IndexError> {
    let mut statement = conn.prepare(sql).map_err(backend)?;
    let mut rows = statement.query(params).map_err(backend)?;
    rows.next().map_err(backend)?.map(row_to_issue).transpose()
}

fn row_to_issue(row: &Row<'_>) -> Result<InboxIssue, IndexError> {
    Ok(InboxIssue {
        issue_id: row.get("issue_id").map_err(backend)?,
        vault_id: row.get("vault_id").map_err(backend)?,
        kind: kind_from_code(row.get("kind").map_err(backend)?)?,
        target_path: row.get("target_path").map_err(backend)?,
        detail_msg: row.get("detail_msg").map_err(backend)?,
        created_at_ms: row.get("created_at").map_err(backend)?,
        approval_token: row.get("approval_token").map_err(backend)?,
        approval_requested: approval_from_code(row.get("requested_action").map_err(backend)?)?,
        excludable: excludable_from_code(row.get("excludable").map_err(backend)?)?,
        resolution: resolution_from_code(row.get("resolved").map_err(backend)?)?,
    })
}

fn kind_from_code(code: i64) -> Result<IssueKind, IndexError> {
    match code {
        1 => Ok(IssueKind::Conflict),
        2 => Ok(IssueKind::Blocked),
        3 => Ok(IssueKind::MassChangeHold),
        4 => Ok(IssueKind::TrashThreshold),
        value => Err(IndexError::Backend(format!("invalid issue kind: {value}"))),
    }
}

fn approval_from_code(code: Option<i64>) -> Result<bool, IndexError> {
    match code {
        None => Ok(false),
        Some(1 | 2) => Ok(true),
        Some(value) => Err(IndexError::Backend(format!(
            "invalid requested_action value: {value}"
        ))),
    }
}

fn excludable_from_code(code: i64) -> Result<bool, IndexError> {
    match code {
        0 => Ok(false),
        1 => Ok(true),
        value => Err(IndexError::Backend(format!(
            "invalid excludable value: {value}"
        ))),
    }
}

fn resolution_from_code(code: i64) -> Result<Option<IssueResolution>, IndexError> {
    match code {
        0 => Ok(None),
        1 => Ok(Some(IssueResolution::Completed)),
        2 => Ok(Some(IssueResolution::Acknowledged)),
        3 => Ok(Some(IssueResolution::Superseded)),
        value => Err(IndexError::Backend(format!(
            "invalid resolved value: {value}"
        ))),
    }
}

pub(super) fn close_issue(
    transaction: &Transaction<'_>,
    issue_id: i64,
    resolution: IssueResolution,
) -> Result<(), IndexError> {
    transaction
        .execute(
            "UPDATE inbox_issues SET resolved = ?2, requested_action = NULL WHERE issue_id = ?1",
            params![issue_id, resolution_to_code(resolution)],
        )
        .map_err(backend)?;
    Ok(())
}

pub(super) fn resolution_to_code(resolution: IssueResolution) -> i64 {
    match resolution {
        IssueResolution::Completed => 1,
        IssueResolution::Acknowledged => 2,
        IssueResolution::Superseded => 3,
    }
}

pub(super) fn insert_conflict(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    copy: &ConflictCopyRecord,
) -> Result<(), IndexError> {
    if open_issue_exists(transaction, vault_id, 1, &copy.copy_path)? {
        return Ok(());
    }
    transaction
        .execute(
            "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
             VALUES (?1, 1, ?2, ?3, ?4)
             ON CONFLICT(vault_id, kind, target_path) WHERE resolved = 0 DO NOTHING",
            params![vault_id, copy.copy_path, copy.detail, at_ms],
        )
        .map_err(backend)?;
    Ok(())
}

pub(super) fn insert_trash_threshold(
    transaction: &Transaction<'_>,
    vault_id: &str,
    at_ms: i64,
    detail: &str,
) -> Result<(), IndexError> {
    if open_issue_exists(transaction, vault_id, 4, "")? {
        return Ok(());
    }
    transaction
        .execute(
            "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at)
             VALUES (?1, 4, '', ?2, ?3)
             ON CONFLICT(vault_id, kind, target_path) WHERE resolved = 0 DO NOTHING",
            params![vault_id, detail, at_ms],
        )
        .map_err(backend)?;
    Ok(())
}

fn open_issue_exists(
    transaction: &Transaction<'_>,
    vault_id: &str,
    kind: i64,
    target_path: &str,
) -> Result<bool, IndexError> {
    transaction
        .prepare(OPEN_ISSUE_SQL)
        .map_err(backend)?
        .exists(params![vault_id, kind, target_path])
        .map_err(backend)
}

pub(super) fn insert_hold(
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
            "INSERT INTO inbox_issues (vault_id, kind, target_path, detail_msg, created_at, approval_token, excludable)
             VALUES (?1, 3, ?2, ?3, ?4, ?5, ?6)",
            params![
                vault_id,
                target_path,
                detail,
                at_ms,
                token,
                i64::from(excludable)
            ],
        )
        .map_err(backend)?;
    Ok(())
}
