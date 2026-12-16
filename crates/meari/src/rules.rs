//! Rules shared by the command line and the HTTP API.

use meari_core::api::{InboxAction, InboxIssueDto, ResolveIssueResponse};
use meari_core::builtin::ExclusionRuleError;
use meari_core::index::{InboxIssue, IndexError, IssueInbox, IssueKind, IssueResolution};

pub(crate) mod remote;
pub(crate) mod trash;
pub(crate) mod vault;

#[derive(Debug)]
pub(crate) enum ResolveError {
    NotFound(i64),
    Closed {
        issue_id: i64,
        resolution: IssueResolution,
        replaced_by: Option<i64>,
    },
    NotAllowed {
        issue_id: i64,
        kind: IssueKind,
    },
    ExclusionLimitExceeded {
        vault_id: String,
        limit: usize,
    },
    InvalidExclusionRule(ExclusionRuleError),
    Index(IndexError),
}

pub(crate) struct CheckedResolution {
    pub(crate) issue: InboxIssue,
    action: ResolutionAction,
}

#[derive(Clone, Copy, Debug)]
enum ResolutionAction {
    ApproveSync,
    ExcludePath,
    ApproveGc,
    Acknowledge,
}

pub(crate) fn issue_dto(issue: InboxIssue) -> InboxIssueDto {
    let available_actions = available_actions(&issue);
    InboxIssueDto {
        issue_id: issue.issue_id,
        vault_id: issue.vault_id,
        kind: issue.kind,
        target_path: issue.target_path,
        detail_msg: issue.detail_msg,
        approval_requested: issue.approval_requested,
        resolution: issue.resolution,
        available_actions,
        created_at_ms: issue.created_at_ms,
    }
}

pub(crate) fn is_excludable_hold(issue: &InboxIssue) -> bool {
    issue.kind == IssueKind::MassChangeHold
        && issue.resolution.is_none()
        && issue.excludable
        && !issue.approval_requested
}

pub(crate) fn available_actions(issue: &InboxIssue) -> Vec<InboxAction> {
    if issue.resolution.is_some()
        || (issue.approval_requested
            && matches!(
                issue.kind,
                IssueKind::MassChangeHold | IssueKind::TrashThreshold
            ))
    {
        return Vec::new();
    }
    if is_excludable_hold(issue) {
        return vec![InboxAction::ApproveSync, InboxAction::ExcludePath];
    }
    ResolutionAction::for_kind(issue.kind)
        .iter()
        .copied()
        .map(ResolutionAction::inbox_action)
        .collect()
}

pub(crate) fn check_resolution(
    inbox: &dyn IssueInbox,
    issue_id: i64,
    select_action: impl FnOnce(IssueKind) -> InboxAction,
) -> Result<CheckedResolution, ResolveError> {
    let issue = inbox
        .get_issue(issue_id)?
        .ok_or(ResolveError::NotFound(issue_id))?;
    if let Some(resolution) = issue.resolution {
        let replaced_by = find_replacement(inbox, &issue.vault_id, resolution)?;
        return Err(ResolveError::Closed {
            issue_id,
            resolution,
            replaced_by,
        });
    }
    let action = select_action(issue.kind);
    let action = if action == InboxAction::ExcludePath {
        if !is_excludable_hold(&issue) {
            return Err(ResolveError::NotAllowed {
                issue_id,
                kind: issue.kind,
            });
        }
        ResolutionAction::ExcludePath
    } else {
        ResolutionAction::for_kind(issue.kind)
            .iter()
            .copied()
            .find(|allowed| allowed.inbox_action() == action)
            .ok_or(ResolveError::NotAllowed {
                issue_id,
                kind: issue.kind,
            })?
    };
    Ok(CheckedResolution { issue, action })
}

fn find_replacement(
    inbox: &dyn IssueInbox,
    vault_id: &str,
    resolution: IssueResolution,
) -> Result<Option<i64>, ResolveError> {
    if resolution != IssueResolution::Superseded {
        return Ok(None);
    }
    let open_issues = inbox.list_issues(false).map_err(ResolveError::Index)?;
    Ok(open_issues
        .into_iter()
        .find(|issue| issue.vault_id == vault_id && issue.kind == IssueKind::MassChangeHold)
        .map(|issue| issue.issue_id))
}

impl CheckedResolution {
    pub(crate) fn apply(
        self,
        inbox: &dyn IssueInbox,
    ) -> Result<ResolveIssueResponse, ResolveError> {
        let issue_id = self.issue.issue_id;
        match self.action {
            ResolutionAction::ApproveSync | ResolutionAction::ApproveGc => {
                inbox.request_approval(issue_id)?;
                Ok(ResolveIssueResponse {
                    issue_id,
                    resolved: false,
                    follow_up_triggered: true,
                })
            }
            ResolutionAction::ExcludePath => {
                inbox.exclude_hold_issue(issue_id)?;
                Ok(ResolveIssueResponse {
                    issue_id,
                    resolved: false,
                    follow_up_triggered: true,
                })
            }
            ResolutionAction::Acknowledge => {
                let issue = inbox.acknowledge(issue_id)?;
                Ok(ResolveIssueResponse {
                    issue_id: issue.issue_id,
                    resolved: true,
                    follow_up_triggered: false,
                })
            }
        }
    }
}

impl ResolutionAction {
    fn for_kind(kind: IssueKind) -> &'static [Self] {
        match kind {
            IssueKind::MassChangeHold => &[Self::ApproveSync],
            IssueKind::TrashThreshold => &[Self::ApproveGc, Self::Acknowledge],
            IssueKind::Conflict | IssueKind::Blocked => &[Self::Acknowledge],
        }
    }

    fn inbox_action(self) -> InboxAction {
        match self {
            Self::ApproveSync => InboxAction::ApproveSync,
            Self::ExcludePath => InboxAction::ExcludePath,
            Self::ApproveGc => InboxAction::ApproveGc,
            Self::Acknowledge => InboxAction::Acknowledge,
        }
    }
}

impl From<IndexError> for ResolveError {
    fn from(error: IndexError) -> Self {
        match error {
            IndexError::IssueNotFound(issue_id) => Self::NotFound(issue_id),
            IndexError::IssueClosed {
                issue_id,
                resolution,
                replaced_by,
            } => Self::Closed {
                issue_id,
                resolution,
                replaced_by: replaced_by.filter(|_| resolution == IssueResolution::Superseded),
            },
            IndexError::IssueActionNotAllowed { issue_id, kind } => {
                Self::NotAllowed { issue_id, kind }
            }
            IndexError::InvalidExclusionRule(err) => Self::InvalidExclusionRule(err),
            IndexError::ExclusionLimitExceeded { vault_id, limit } => {
                Self::ExclusionLimitExceeded { vault_id, limit }
            }
            IndexError::VaultNotFound(..)
            | IndexError::OverlappingVaultPath(..)
            | IndexError::InvalidVaultPath(..)
            | IndexError::VaultAlreadyExists(..)
            | IndexError::Backend(..) => Self::Index(error),
        }
    }
}

pub(crate) fn kind_name(kind: IssueKind) -> &'static str {
    match kind {
        IssueKind::Conflict => "conflict",
        IssueKind::Blocked => "blocked",
        IssueKind::MassChangeHold => "mass_change_hold",
        IssueKind::TrashThreshold => "trash_threshold",
    }
}

pub(crate) fn resolution_name(resolution: IssueResolution) -> &'static str {
    match resolution {
        IssueResolution::Completed => "completed",
        IssueResolution::Acknowledged => "acknowledged",
        IssueResolution::Superseded => "superseded",
    }
}
