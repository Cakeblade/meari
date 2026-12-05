use std::io::Write;
use std::path::{Path, PathBuf};

use meari_core::index::{InboxIssue, IndexError, IssueInbox, IssueKind, IssueResolution};
use meari_engine::lock::daemon_running;

use crate::args::{Inbox, InboxCommand};
use crate::{CommandResult, Host, output_error, state, timestamp};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: Inbox,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    if let Some(command) = input.command {
        let message = tokio::task::spawn_blocking(move || act(&state_dir, &command))
            .await
            .map_err(|error| format!("could not act on the issue: {error}"))??;
        return writeln!(stdout, "{message}").map_err(|error| output_error(&error));
    }
    let all = input.all;
    let issues = tokio::task::spawn_blocking(move || read_issues(&state_dir, all))
        .await
        .map_err(|error| format!("could not list issues: {error}"))??;
    write_list(stdout, &issues, all)
}

fn read_issues(state_dir: &Path, all: bool) -> CommandResult<Vec<InboxIssue>> {
    let Some(index) = state::open_existing(state_dir)? else {
        return Ok(Vec::new());
    };
    index.list_issues(all).map_err(|error| error.to_string())
}

fn write_list(stdout: &mut dyn Write, issues: &[InboxIssue], all: bool) -> CommandResult<()> {
    if issues.is_empty() {
        let message = if all { "no issues" } else { "no open issues" };
        return writeln!(stdout, "{message}").map_err(|error| output_error(&error));
    }
    for issue in issues {
        let target = if issue.target_path.is_empty() {
            "(vault root)"
        } else {
            &issue.target_path
        };
        let created = timestamp::format_utc(issue.created_at_ms)?;
        let next = next_action(issue);
        writeln!(
            stdout,
            "#{} {} {} {target}\n  {}\n  created {created}; {next}",
            issue.issue_id,
            issue.vault_id,
            kind_name(issue.kind),
            issue.detail_msg
        )
        .map_err(|error| output_error(&error))?;
    }
    Ok(())
}

fn next_action(issue: &InboxIssue) -> String {
    if let Some(resolution) = issue.resolution {
        return resolution_name(resolution).to_owned();
    }
    let id = issue.issue_id;
    match issue.kind {
        IssueKind::MassChangeHold if issue.approval_requested => "approval requested".to_owned(),
        IssueKind::MassChangeHold => format!("approve: meari inbox approve {id}"),
        IssueKind::Conflict | IssueKind::Blocked | IssueKind::TrashThreshold => {
            format!("acknowledge: meari inbox ack {id}")
        }
    }
}

fn act(state_dir: &Path, command: &InboxCommand) -> CommandResult<String> {
    let &(InboxCommand::Approve { id } | InboxCommand::Ack { id }) = command;
    let index = state::open_existing(state_dir)?.ok_or_else(|| not_found(id))?;
    match command {
        InboxCommand::Approve { .. } => approve(&index, state_dir, id),
        InboxCommand::Ack { .. } => index
            .acknowledge(id)
            .map(|issue| format!("acknowledged #{}", issue.issue_id))
            .map_err(|error| action_error(&error, command)),
    }
}

fn approve(index: &dyn IssueInbox, state_dir: &Path, id: i64) -> CommandResult<String> {
    let issue = index
        .get_issue(id)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| not_found(id))?;
    // Same order as `IssueInbox`: not found, then closed, then not allowed.
    if let Some(resolution) = issue.resolution {
        let replaced_by = if resolution == IssueResolution::Superseded {
            find_open_hold(index, &issue.vault_id)?
        } else {
            None
        };
        return Err(approval_closed(id, resolution, replaced_by));
    }
    if issue.kind != IssueKind::MassChangeHold {
        return Err(approve_not_allowed(id, issue.kind));
    }
    let running = daemon_running(state_dir)
        .map_err(|error| format!("could not check daemon status: {error}"))?;
    if !running {
        let token = issue
            .approval_token
            .ok_or_else(|| format!("issue #{id} is missing its approval token"))?;
        return Err(format!(
            "the daemon is not running, so the approval was not recorded; to approve now, run: meari sync {} --accept {token}",
            issue.vault_id
        ));
    }
    index
        .request_approval(id)
        .map_err(|error| action_error(&error, &InboxCommand::Approve { id }))?;
    if issue.approval_requested {
        Ok(format!("approval of #{id} was already requested"))
    } else {
        Ok(format!(
            "approval of #{id} recorded; the daemon will run it shortly"
        ))
    }
}

fn find_open_hold(index: &dyn IssueInbox, vault_id: &str) -> CommandResult<Option<i64>> {
    let issues = index
        .list_issues(false)
        .map_err(|error| error.to_string())?;
    Ok(issues
        .into_iter()
        .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::MassChangeHold)
        .map(|issue| issue.issue_id))
}

fn action_error(error: &IndexError, command: &InboxCommand) -> String {
    match *error {
        IndexError::IssueNotFound(id) => not_found(id),
        IndexError::IssueClosed {
            issue_id,
            resolution,
            replaced_by,
        } => match command {
            InboxCommand::Approve { .. } => approval_closed(issue_id, resolution, replaced_by),
            InboxCommand::Ack { .. } => already_closed(issue_id, resolution),
        },
        IndexError::IssueActionNotAllowed { issue_id, kind } => match command {
            InboxCommand::Approve { .. } => approve_not_allowed(issue_id, kind),
            InboxCommand::Ack { .. } => format!(
                "issue #{issue_id} is a {}; approve it with: meari inbox approve {issue_id}",
                kind_name(kind)
            ),
        },
        IndexError::VaultNotFound(..)
        | IndexError::OverlappingVaultPath(..)
        | IndexError::InvalidVaultPath(..)
        | IndexError::VaultAlreadyExists(..)
        | IndexError::Backend(..) => error.to_string(),
    }
}

fn not_found(id: i64) -> String {
    format!("issue #{id} not found")
}

fn approval_closed(id: i64, resolution: IssueResolution, replaced_by: Option<i64>) -> String {
    if let Some(replacement) = replaced_by {
        return format!(
            "issue #{id} was replaced by #{replacement} after the plan changed; review it with: meari inbox"
        );
    }
    match resolution {
        IssueResolution::Superseded => {
            format!("issue #{id} was replaced after the plan changed; review it with: meari inbox")
        }
        IssueResolution::Completed | IssueResolution::Acknowledged => {
            already_closed(id, resolution)
        }
    }
}

fn already_closed(id: i64, resolution: IssueResolution) -> String {
    format!(
        "issue #{id} is already closed ({})",
        resolution_name(resolution)
    )
}

fn approve_not_allowed(id: i64, kind: IssueKind) -> String {
    format!(
        "issue #{id} is a {}; acknowledge it with: meari inbox ack {id}",
        kind_name(kind)
    )
}

fn kind_name(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Conflict => "conflict",
        IssueKind::Blocked => "blocked",
        IssueKind::MassChangeHold => "mass_change_hold",
        IssueKind::TrashThreshold => "trash_threshold",
    }
}

fn resolution_name(resolution: IssueResolution) -> &'static str {
    match resolution {
        IssueResolution::Completed => "completed",
        IssueResolution::Acknowledged => "acknowledged",
        IssueResolution::Superseded => "superseded",
    }
}
