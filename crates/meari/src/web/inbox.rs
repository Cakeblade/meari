//! JSON endpoints for listing and resolving inbox issues.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use meari_core::api::{
    ApiErrorCode, InboxAction, InboxListResponse, ResolveIssueRequest, ResolveIssueResponse,
};
use meari_core::index::InboxIssue;
use serde::Deserialize;

use crate::rules::{self, ResolveError, kind_name, resolution_name};

use super::errors::ApiFailure;
use super::extract::{ApiJson, ApiPath, ApiQuery};
use super::{WebContext, WebState};

#[derive(Deserialize)]
pub(super) struct ListQuery {
    #[serde(default)]
    include_resolved: bool,
}

pub(super) async fn list(
    State(state): State<Arc<WebState>>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> Result<Json<InboxListResponse>, ApiFailure> {
    state.require_daemon()?;
    let issues = load_issues(state, query.include_resolved).await?;
    Ok(Json(InboxListResponse {
        issues: issues.into_iter().map(rules::issue_dto).collect(),
    }))
}

pub(super) async fn load_issues(
    state: Arc<WebState>,
    include_resolved: bool,
) -> Result<Vec<InboxIssue>, ApiFailure> {
    tokio::task::spawn_blocking(move || read_issues(&state.context, include_resolved))
        .await
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue listing task failed."))?
}

pub(super) fn read_issues(
    context: &WebContext,
    include_resolved: bool,
) -> Result<Vec<InboxIssue>, ApiFailure> {
    context
        .inbox
        .list_issues(include_resolved)
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue list could not be read."))
}

pub(super) async fn resolve(
    State(state): State<Arc<WebState>>,
    ApiPath(issue_id): ApiPath<i64>,
    ApiJson(request): ApiJson<ResolveIssueRequest>,
) -> Result<Json<ResolveIssueResponse>, ApiFailure> {
    resolve_issue(state, issue_id, request.action)
        .await
        .map(Json)
}

pub(super) async fn resolve_issue(
    state: Arc<WebState>,
    issue_id: i64,
    action: InboxAction,
) -> Result<ResolveIssueResponse, ApiFailure> {
    let daemon = state.require_daemon()?;
    tokio::task::spawn_blocking(move || {
        let inbox = state.context.inbox.as_ref();
        let checked = rules::check_resolution(inbox, issue_id, |_| action)?;
        let vault_id = checked.issue.vault_id.clone();
        let response = checked.apply(inbox)?;
        if action == InboxAction::ExcludePath {
            if let Err(error) = daemon
                .filter_cache
                .refresh_from_index(state.context.index.as_ref(), &vault_id)
            {
                tracing::debug!(
                    vault_id = %vault_id,
                    %error,
                    "Could not refresh the filter cache after excluding hold path"
                );
            }
            daemon.sync_requests.request(&vault_id);
        }
        Ok(response)
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue resolution task failed."))?
    .map_err(|error| resolve_error(&error))
}

pub(super) async fn load_issue(
    state: Arc<WebState>,
    issue_id: i64,
) -> Result<InboxIssue, ApiFailure> {
    tokio::task::spawn_blocking(move || {
        state
            .context
            .inbox
            .get_issue(issue_id)
            .map_err(ResolveError::from)?
            .ok_or(ResolveError::NotFound(issue_id))
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue lookup task failed."))?
    .map_err(|error| resolve_error(&error))
}

fn resolve_error(error: &ResolveError) -> ApiFailure {
    match *error {
        ResolveError::NotFound(issue_id) => ApiFailure::new(
            ApiErrorCode::NotFound,
            format!("Issue #{issue_id} was not found."),
        ),
        ResolveError::Closed {
            issue_id,
            resolution,
            replaced_by,
        } => ApiFailure::issue_closed(
            format!(
                "Issue #{issue_id} is already closed ({}).",
                resolution_name(resolution)
            ),
            replaced_by,
        ),
        ResolveError::NotAllowed { issue_id, kind } => ApiFailure::new(
            ApiErrorCode::ActionNotAllowed,
            format!(
                "Issue #{issue_id} ({}) does not allow this action.",
                kind_name(kind)
            ),
        ),
        ResolveError::ExclusionLimitExceeded { limit, .. } => ApiFailure::new(
            ApiErrorCode::BadRequest,
            format!("At most {limit} exclusion rules are allowed per vault."),
        ),
        ResolveError::InvalidExclusionRule(ref err) => {
            ApiFailure::new(ApiErrorCode::BadRequest, err.to_string())
        }
        ResolveError::Index(_) => ApiFailure::new(
            ApiErrorCode::Internal,
            "The state database could not resolve the issue.",
        ),
    }
}
