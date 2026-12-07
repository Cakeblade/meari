//! Error responses for API clients and browsers.

use askama::Template;
use axum::Json;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{Html, IntoResponse, Response};
use meari_core::api::{ApiError, ApiErrorCode};

use super::is_api_path;

#[derive(Debug)]
pub(super) struct ApiFailure(ApiError);

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorTemplate<'a> {
    message: &'a str,
    fragment: bool,
}

impl ApiFailure {
    pub(super) fn new(error: ApiErrorCode, message: impl Into<String>) -> Self {
        Self(ApiError {
            error,
            message: message.into(),
            replaced_by: None,
        })
    }

    pub(super) fn issue_closed(message: String, replaced_by: Option<i64>) -> Self {
        Self(ApiError {
            error: ApiErrorCode::IssueClosed,
            message,
            replaced_by,
        })
    }

    pub(super) fn into_html(self, headers: &HeaderMap) -> Response {
        self.render_html(is_htmx(headers))
    }

    pub(super) fn into_fragment(self) -> Response {
        self.render_html(true)
    }

    fn render_html(self, fragment: bool) -> Response {
        let template = ErrorTemplate {
            message: &self.0.message,
            fragment,
        };
        let status = status(self.0.error);
        if let Ok(html) = render(&template) {
            return (status, html).into_response();
        }
        let fallback = if fragment {
            "<p>An error occurred.</p>"
        } else {
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>Meari</title></head><body><p>An error occurred.</p></body></html>"
        };
        (status, Html(fallback)).into_response()
    }
}

impl IntoResponse for ApiFailure {
    fn into_response(self) -> Response {
        (status(self.0.error), Json(self.0)).into_response()
    }
}

pub(super) async fn not_found(uri: Uri, headers: HeaderMap) -> Response {
    for_path(uri.path(), &headers, ApiErrorCode::NotFound)
}

pub(super) async fn method_not_allowed(uri: Uri, headers: HeaderMap) -> Response {
    for_path(uri.path(), &headers, ApiErrorCode::MethodNotAllowed)
}

pub(super) fn for_path(path: &str, headers: &HeaderMap, error: ApiErrorCode) -> Response {
    if is_api_path(path) {
        api(error)
    } else {
        ApiFailure::new(error, message(error)).into_html(headers)
    }
}

pub(super) fn api(error: ApiErrorCode) -> Response {
    ApiFailure::new(error, message(error)).into_response()
}

pub(super) fn is_htmx(headers: &HeaderMap) -> bool {
    headers
        .get_all("hx-request")
        .iter()
        .any(|value| value == "true")
}

pub(super) fn render(template: &impl Template) -> Result<Html<String>, ApiFailure> {
    template.render().map(Html).map_err(|error| {
        tracing::error!(%error, "Could not render the dashboard template");
        ApiFailure::new(
            ApiErrorCode::Internal,
            "The dashboard could not be rendered.",
        )
    })
}

pub(super) fn render_fragment(
    status: StatusCode,
    fragment: Result<impl Template, ApiFailure>,
) -> Response {
    match fragment.and_then(|template| render(&template)) {
        Ok(html) => (status, html).into_response(),
        Err(error) => error.into_fragment(),
    }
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
