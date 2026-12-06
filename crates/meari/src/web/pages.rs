//! Browser login, logout, and the embedded dashboard assets.

use std::sync::Arc;

use axum::extract::{Extension, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse as _, Response};
use meari_core::api::ApiErrorCode;
use serde::Deserialize;

use super::WebState;
use super::errors;
use super::sessions::{SessionId, session_cookie};

const HTMX: &[u8] = include_bytes!("../../assets/htmx.min.js");

#[derive(Deserialize)]
struct LoginQuery {
    code: String,
}

pub(super) async fn login(
    State(state): State<Arc<WebState>>,
    method: Method,
    uri: Uri,
) -> Response {
    if method != Method::GET {
        return errors::method_not_allowed(uri).await;
    }
    let Some(code) = login_code(&uri) else {
        return expired_login();
    };

    match state
        .sessions()
        .and_then(|mut sessions| sessions.login(&code, &state.cookie_name))
    {
        Ok(Some(cookie)) => (
            StatusCode::SEE_OTHER,
            [
                (header::LOCATION, HeaderValue::from_static("/")),
                (header::SET_COOKIE, cookie),
            ],
        )
            .into_response(),
        Ok(None) => expired_login(),
        Err(error) => errors::for_path(uri.path(), error),
    }
}

pub(super) async fn logout(
    State(state): State<Arc<WebState>>,
    Extension(session): Extension<SessionId>,
    uri: Uri,
) -> Response {
    match end_session(&state, &session) {
        Ok(cookie) => (
            StatusCode::OK,
            [(header::SET_COOKIE, cookie)],
            [("hx-redirect", "/")],
        )
            .into_response(),
        Err(error) => errors::for_path(uri.path(), error),
    }
}

pub(super) async fn home() -> Html<&'static str> {
    Html(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Meari</title><h1>Meari dashboard</h1></html>",
    )
}

pub(super) async fn htmx() -> impl axum::response::IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        HTMX,
    )
}

fn login_code(uri: &Uri) -> Option<String> {
    let query = uri.query()?;
    // The form decoder accepts malformed percent escapes and replaces invalid UTF-8.
    if query.contains('%') {
        validate_query_encoding(query)?;
    }
    let Query(LoginQuery { code }) = Query::try_from_uri(uri).ok()?;
    (!code.is_empty()).then_some(code)
}

fn validate_query_encoding(query: &str) -> Option<()> {
    let mut parts = query.split('%');
    let mut decoded = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let digits = part.get(..2)?;
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        decoded.push(u8::from_str_radix(digits, 16).ok()?);
        decoded.extend_from_slice(part.get(2..)?.as_bytes());
    }
    std::str::from_utf8(&decoded).ok()?;
    Some(())
}

fn expired_login() -> Response {
    errors::html(
        ApiErrorCode::Forbidden,
        "This login link has expired. Run <code>meari dashboard</code> again.",
    )
}

fn end_session(state: &WebState, session: &SessionId) -> Result<HeaderValue, ApiErrorCode> {
    let cookie = session_cookie(&state.cookie_name, None)?;
    state.sessions()?.logout(session);
    Ok(cookie)
}
