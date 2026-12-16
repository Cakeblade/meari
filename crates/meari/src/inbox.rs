use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use meari_core::api::{
    ApiError, ApiErrorCode, InboxAction, ResolveIssueRequest, ResolveIssueResponse, TOKEN_HEADER,
};
use meari_core::builtin::ExclusionRule;
use meari_core::index::{InboxIssue, IssueInbox, IssueKind, IssueResolution};
use meari_engine::lock::daemon_running;
use reqwest::StatusCode;

use crate::args::{Inbox, InboxCommand};
use crate::rules::{self, ResolveError, kind_name, resolution_name};
use crate::web::ApiToken;
use crate::{CommandResult, Host, discovery, output_error, state, timestamp};

pub(super) async fn run(
    host: &dyn Host,
    state_dir: Option<PathBuf>,
    input: Inbox,
    stdout: &mut dyn Write,
) -> CommandResult<()> {
    let state_dir = state::required_dir(host, state_dir)?;
    if let Some(command) = input.command {
        let message = match command {
            InboxCommand::Exclude { id } => exclude(&state_dir, id).await?,
            other @ (InboxCommand::Approve { .. } | InboxCommand::Ack { .. }) => {
                tokio::task::spawn_blocking(move || act(&state_dir, &other))
                    .await
                    .map_err(|error| format!("could not act on the issue: {error}"))??
            }
        };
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
    match rules::available_actions(issue).as_slice() {
        [InboxAction::ApproveSync] => format!("approve: meari inbox approve {id}"),
        [InboxAction::ApproveSync, InboxAction::ExcludePath] => {
            format!("approve: meari inbox approve {id}; or exclude path: meari inbox exclude {id}")
        }
        [InboxAction::ApproveGc, InboxAction::Acknowledge] => format!(
            "empty the trash: meari inbox approve {id}; or acknowledge: meari inbox ack {id}"
        ),
        [InboxAction::Acknowledge] => format!("acknowledge: meari inbox ack {id}"),
        _ => "approval requested".to_owned(),
    }
}

async fn exclude(state_dir: &Path, id: i64) -> CommandResult<String> {
    let discovery_dir = state_dir.to_owned();
    let daemon = tokio::task::spawn_blocking(move || discovery::running_daemon(&discovery_dir))
        .await
        .map_err(|error| format!("could not read daemon state: {error}"))??;
    if let Some((port, token)) = daemon {
        exclude_online(port, &token, id).await
    } else {
        let index_dir = state_dir.to_owned();
        tokio::task::spawn_blocking(move || exclude_offline(&index_dir, id))
            .await
            .map_err(|error| format!("could not exclude path for #{id}: {error}"))?
    }
}

async fn exclude_online(port: u16, token: &ApiToken, id: i64) -> CommandResult<String> {
    let client = discovery::http_client(Duration::from_secs(10))
        .map_err(|error| format!("could not build the inbox HTTP client: {error}"))?;
    let response = client
        .post(format!("http://127.0.0.1:{port}/api/v1/inbox/{id}/resolve"))
        .header(TOKEN_HEADER, discovery::token_header(token)?)
        .json(&ResolveIssueRequest {
            action: InboxAction::ExcludePath,
        })
        .send()
        .await
        .map_err(|error| format!("could not exclude path for #{id}: {error}"))?;
    let status = response.status();
    if status == StatusCode::OK {
        let _: ResolveIssueResponse = response
            .json()
            .await
            .map_err(|error| format!("could not read daemon response for #{id}: {error}"))?;
        return Ok(format!(
            "excluded path for #{id}; the daemon will re-evaluate it shortly"
        ));
    }
    if status == StatusCode::NOT_FOUND {
        return Err(not_found(id));
    }

    let failure = format!(
        "could not exclude path for #{id} (HTTP {})",
        status.as_u16()
    );
    match response.json::<ApiError>().await {
        Ok(error) => {
            if status == StatusCode::CONFLICT && error.error == ApiErrorCode::IssueClosed {
                return match error.replaced_by {
                    Some(replacement) => Err(format!(
                        "issue #{id} was replaced by #{replacement} after the plan changed; review it with: meari inbox"
                    )),
                    None => Err(discovery::redact_token(&error.message, token)),
                };
            }
            Err(format!(
                "{failure}: {}",
                discovery::redact_token(&error.message, token)
            ))
        }
        Err(_) => Err(failure),
    }
}

fn exclude_offline(state_dir: &Path, id: i64) -> CommandResult<String> {
    let command = InboxCommand::Exclude { id };
    let index = state::open_existing(state_dir)?.ok_or_else(|| not_found(id))?;
    let checked = rules::check_resolution(&index, id, |_| InboxAction::ExcludePath)
        .map_err(|error| action_error(&error, &command))?;
    let rule = ExclusionRule::from_exact_path(&checked.issue.target_path)
        .map_err(|error| error.to_string())?;
    checked
        .apply(&index)
        .map_err(|error| action_error(&error, &command))?;
    Ok(format!(
        "added exclusion rule {} for #{id}; it will take effect on the next sync",
        rule.as_str()
    ))
}

fn act(state_dir: &Path, command: &InboxCommand) -> CommandResult<String> {
    let id = match *command {
        InboxCommand::Approve { id } | InboxCommand::Ack { id } | InboxCommand::Exclude { id } => {
            id
        }
    };
    let index = state::open_existing(state_dir)?.ok_or_else(|| not_found(id))?;
    let checked = rules::check_resolution(&index, id, |kind| match command {
        InboxCommand::Approve { .. } if kind == IssueKind::TrashThreshold => InboxAction::ApproveGc,
        InboxCommand::Approve { .. } => InboxAction::ApproveSync,
        InboxCommand::Ack { .. } => InboxAction::Acknowledge,
        InboxCommand::Exclude { .. } => InboxAction::ExcludePath,
    })
    .map_err(|error| action_error(&error, command))?;
    if matches!(command, InboxCommand::Approve { .. }) {
        require_running_daemon(state_dir, &checked.issue)?;
    }
    let already_requested = checked.issue.approval_requested;
    let kind = checked.issue.kind;
    let response = checked
        .apply(&index)
        .map_err(|error| action_error(&error, command))?;
    match command {
        InboxCommand::Approve { .. } if already_requested => {
            Ok(format!("approval of #{id} was already requested"))
        }
        InboxCommand::Approve { .. } if kind == IssueKind::TrashThreshold => Ok(format!(
            "approval of #{id} recorded; the daemon will empty the trash shortly"
        )),
        InboxCommand::Approve { .. } => Ok(format!(
            "approval of #{id} recorded; the daemon will run it shortly"
        )),
        InboxCommand::Ack { .. } => Ok(format!("acknowledged #{}", response.issue_id)),
        InboxCommand::Exclude { .. } => {
            Err("exclude must run through the async command path".to_owned())
        }
    }
}

fn require_running_daemon(state_dir: &Path, issue: &InboxIssue) -> CommandResult<()> {
    let running = daemon_running(state_dir)
        .map_err(|error| format!("could not check daemon status: {error}"))?;
    if running {
        return Ok(());
    }
    if issue.kind == IssueKind::TrashThreshold {
        return Err(
            "the daemon is not running, so the request was not recorded; to empty the trash, start it with: meari daemon"
                .to_owned(),
        );
    }
    let token = issue
        .approval_token
        .as_deref()
        .ok_or_else(|| format!("issue #{} is missing its approval token", issue.issue_id))?;
    Err(format!(
        "the daemon is not running, so the approval was not recorded; to approve now, run: meari sync {} --accept {token}",
        issue.vault_id
    ))
}

fn action_error(error: &ResolveError, command: &InboxCommand) -> String {
    match *error {
        ResolveError::NotFound(id) => not_found(id),
        ResolveError::Closed {
            issue_id,
            resolution,
            replaced_by,
        } => match command {
            InboxCommand::Approve { .. } | InboxCommand::Exclude { .. } => {
                approval_closed(issue_id, resolution, replaced_by)
            }
            InboxCommand::Ack { .. } => already_closed(issue_id, resolution),
        },
        ResolveError::NotAllowed { issue_id, kind } => match command {
            InboxCommand::Approve { .. } => approve_not_allowed(issue_id, kind),
            InboxCommand::Ack { .. } => format!(
                "issue #{issue_id} is a {}; approve it with: meari inbox approve {issue_id}",
                kind_name(kind)
            ),
            InboxCommand::Exclude { .. } => {
                format!("issue #{issue_id} ({}) cannot be excluded", kind_name(kind))
            }
        },
        ResolveError::ExclusionLimitExceeded {
            ref vault_id,
            limit,
        } => {
            format!("vault {vault_id:?} has reached the limit of {limit} exclusion rules")
        }
        ResolveError::InvalidExclusionRule(ref error) => error.to_string(),
        ResolveError::Index(ref error) => error.to_string(),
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
