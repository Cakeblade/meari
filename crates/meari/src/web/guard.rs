//! Request validation and security headers for the entire HTTP service.

use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::header::AsHeaderName;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use meari_core::api::{ApiErrorCode, TOKEN_HEADER};

use super::errors::{self, ApiFailure};
use super::pages;
use super::sessions::SessionId;
use super::{LOGIN_PATH, SHUTDOWN_PATH, WebState, is_api_path};

const SECURITY_HEADERS: [(&str, &str); 5] = [
    (
        "content-security-policy",
        "default-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'",
    ),
    ("x-frame-options", "DENY"),
    ("cache-control", "no-store"),
    ("referrer-policy", "no-referrer"),
    ("x-content-type-options", "nosniff"),
];

pub(super) async fn check_request(
    State(state): State<Arc<WebState>>,
    mut request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path();
    // Reject DNS-rebinding requests by requiring a single Host header matching the bound port.
    let Some(host) = loopback_host(&state, request.headers()) else {
        return errors::for_path(path, request.headers(), ApiErrorCode::Forbidden);
    };

    if is_api_path(path) {
        if let Err(error) = check_api(&state, &request) {
            return errors::api(error);
        }
    } else if path != LOGIN_PATH && !path.starts_with("/assets/") {
        match check_screen(&state, &request, host) {
            Ok(session) => {
                request.extensions_mut().insert(session);
            }
            Err(ApiErrorCode::Unauthorized) => return login_notice(request.headers()),
            Err(error) => return errors::for_path(path, request.headers(), error),
        }
    }

    next.run(request).await
}

pub(super) async fn require_active_screen(
    State(state): State<Arc<WebState>>,
    request: Request,
    next: Next,
) -> Response {
    match state.daemon() {
        Ok(Some(_)) => next.run(request).await,
        Ok(None) => {
            if is_write(request.method()) {
                ApiFailure::new(
                    ApiErrorCode::Unavailable,
                    "초기 설정을 먼저 완료해야 합니다. 연결 설정 화면에서 원격 저장소를 연결하세요.",
                )
                .into_fragment()
            } else if errors::is_htmx(request.headers()) {
                (StatusCode::OK, [("hx-redirect", "/settings")]).into_response()
            } else {
                (
                    StatusCode::SEE_OTHER,
                    [(header::LOCATION, HeaderValue::from_static("/settings"))],
                )
                    .into_response()
            }
        }
        Err(error) => error.into_html(request.headers()),
    }
}

pub(super) async fn secure_response(method: Method, uri: Uri, mut response: Response) -> Response {
    let status = response.status();
    if status.is_server_error()
        || matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
    {
        tracing::debug!(method = %method, path = uri.path());
    }
    for (name, value) in SECURITY_HEADERS {
        response
            .headers_mut()
            .insert(name, HeaderValue::from_static(value));
    }
    response
}

fn loopback_host<'a>(state: &'a WebState, headers: &HeaderMap) -> Option<&'a str> {
    let host = single_header(headers, header::HOST)?.as_bytes();
    [state.loopback_host.as_str(), state.localhost.as_str()]
        .into_iter()
        .find(|allowed| allowed.as_bytes() == host)
}

fn check_api(state: &WebState, request: &Request) -> Result<(), ApiErrorCode> {
    if !single_header(request.headers(), TOKEN_HEADER)
        .is_some_and(|candidate| state.context.token.matches(candidate.as_bytes()))
    {
        return Err(ApiErrorCode::Unauthorized);
    }

    if request.method() == Method::POST && request.uri().path() == SHUTDOWN_PATH {
        return Ok(());
    }
    check_shutdown(state, request.method())
}

fn check_screen(
    state: &WebState,
    request: &Request,
    host: &str,
) -> Result<SessionId, ApiErrorCode> {
    let headers = request.headers();
    let session = state
        .sessions()?
        .authenticate(headers, &state.cookie_name)?
        .ok_or(ApiErrorCode::Unauthorized)?;

    // Require both the custom HTMX header and a matching Origin to block cross-site form posts.
    if is_write(request.method()) && !valid_screen_write(headers, host) {
        return Err(ApiErrorCode::Forbidden);
    }
    check_shutdown(state, request.method())?;
    Ok(session)
}

fn login_notice(headers: &HeaderMap) -> Response {
    let mut response = pages::login_notice();
    if errors::is_htmx(headers) {
        response
            .headers_mut()
            .insert("hx-refresh", HeaderValue::from_static("true"));
    }
    response
}

fn single_header(headers: &HeaderMap, name: impl AsHeaderName) -> Option<&HeaderValue> {
    let mut values = headers.get_all(name).iter();
    let value = values.next()?;
    values.next().is_none().then_some(value)
}

fn valid_screen_write(headers: &HeaderMap, host: &str) -> bool {
    single_header(headers, "hx-request").is_some_and(|value| value == "true")
        && single_header(headers, header::ORIGIN)
            .and_then(|value| value.as_bytes().strip_prefix(b"http://"))
            == Some(host.as_bytes())
}

fn check_shutdown(state: &WebState, method: &Method) -> Result<(), ApiErrorCode> {
    if is_write(method) && state.context.shutdown.is_cancelled() {
        return Err(ApiErrorCode::Unavailable);
    }
    Ok(())
}

fn is_write(method: &Method) -> bool {
    method != Method::GET && method != Method::HEAD
}
