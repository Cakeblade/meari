//! Error responses for API clients and browsers.

use axum::Json;
use axum::http::{StatusCode, Uri};
use axum::response::{Html, IntoResponse as _, Response};
use meari_core::api::{ApiError, ApiErrorCode};

use super::is_api_path;

pub(super) async fn not_found(uri: Uri) -> Response {
    for_path(uri.path(), ApiErrorCode::NotFound)
}

pub(super) async fn method_not_allowed(uri: Uri) -> Response {
    for_path(uri.path(), ApiErrorCode::MethodNotAllowed)
}

pub(super) fn for_path(path: &str, error: ApiErrorCode) -> Response {
    if is_api_path(path) {
        api(error)
    } else {
        html(error, message(error))
    }
}

pub(super) fn api(error: ApiErrorCode) -> Response {
    (
        status(error),
        Json(ApiError {
            error,
            message: message(error).to_owned(),
            replaced_by: None,
        }),
    )
        .into_response()
}

pub(super) fn html(error: ApiErrorCode, message: &'static str) -> Response {
    let page = format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Meari</title><p>{message}</p></html>"
    );
    (status(error), Html(page)).into_response()
}

fn message(error: ApiErrorCode) -> &'static str {
    match error {
        ApiErrorCode::BadRequest => "The request is invalid.",
        ApiErrorCode::Unauthorized => "A valid API token is required.",
        ApiErrorCode::Forbidden => "The request is forbidden.",
        ApiErrorCode::NotFound => "The requested resource was not found.",
        ApiErrorCode::MethodNotAllowed => "This method is not allowed for the requested resource.",
        ApiErrorCode::IssueClosed => "The issue is closed.",
        ApiErrorCode::ActionNotAllowed => "This action is not allowed for the issue.",
        ApiErrorCode::VaultConflict => "The vault conflicts with a registered vault.",
        ApiErrorCode::RemoteMismatch => "The vault belongs to a different remote.",
        ApiErrorCode::Internal => "An internal error occurred.",
        ApiErrorCode::NotImplemented => "This operation is not implemented.",
        ApiErrorCode::Unavailable => "The daemon is shutting down.",
    }
}

fn status(error: ApiErrorCode) -> StatusCode {
    StatusCode::from_u16(error.http_status()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}
