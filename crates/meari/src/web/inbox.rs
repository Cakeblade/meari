//! JSON endpoints for listing and resolving inbox issues.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use meari_core::api::{ApiErrorCode, InboxListResponse, ResolveIssueRequest, ResolveIssueResponse};
use serde::Deserialize;

use crate::rules::{self, ResolveError, kind_name, resolution_name};

use super::WebState;
use super::errors::ApiFailure;
use super::extract::{ApiJson, ApiPath, ApiQuery};

#[derive(Deserialize)]
pub(super) struct ListQuery {
    #[serde(default)]
    include_resolved: bool,
}

pub(super) async fn list(
    State(state): State<Arc<WebState>>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> Result<Json<InboxListResponse>, ApiFailure> {
    let inbox = Arc::clone(&state.context.inbox);
    let issues = tokio::task::spawn_blocking(move || inbox.list_issues(query.include_resolved))
        .await
        .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue listing task failed."))?
        .map_err(|_| {
            ApiFailure::new(ApiErrorCode::Internal, "The issue list could not be read.")
        })?;
    Ok(Json(InboxListResponse {
        issues: issues.into_iter().map(rules::issue_dto).collect(),
    }))
}

pub(super) async fn resolve(
    State(state): State<Arc<WebState>>,
    ApiPath(issue_id): ApiPath<i64>,
    ApiJson(request): ApiJson<ResolveIssueRequest>,
) -> Result<Json<ResolveIssueResponse>, ApiFailure> {
    let inbox = Arc::clone(&state.context.inbox);
    let resolved = tokio::task::spawn_blocking(move || {
        let checked = rules::check_resolution(inbox.as_ref(), issue_id, request.action)?;
        checked.apply(inbox.as_ref())
    })
    .await
    .map_err(|_| ApiFailure::new(ApiErrorCode::Internal, "The issue resolution task failed."))?
    .map_err(|error| resolve_error(&error))?;
    Ok(Json(resolved))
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
        ResolveError::Index(_) => ApiFailure::new(
            ApiErrorCode::Internal,
            "The state database could not resolve the issue.",
        ),
    }
}
