//! Token-authenticated daemon control and deferred endpoints.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use meari_core::api::{ApiErrorCode, SessionCodeResponse};

use super::WebState;
use super::errors::{self, ApiFailure};
use super::sessions::CODE_LIFETIME;

pub(super) async fn issue_code(State(state): State<Arc<WebState>>) -> Response {
    match session_code(&state) {
        Ok(code) => Json(code).into_response(),
        Err(error) => errors::api(error),
    }
}

pub(super) async fn shutdown(State(state): State<Arc<WebState>>) -> StatusCode {
    state.context.shutdown.cancel();
    StatusCode::ACCEPTED
}

pub(super) async fn remote_vaults() -> ApiFailure {
    ApiFailure::new(
        ApiErrorCode::NotImplemented,
        "Listing remote vaults is not implemented.",
    )
}

pub(super) async fn disconnect_vault() -> ApiFailure {
    ApiFailure::new(
        ApiErrorCode::NotImplemented,
        "Disconnecting a vault is not implemented.",
    )
}

fn session_code(state: &WebState) -> Result<SessionCodeResponse, ApiErrorCode> {
    let code = state.sessions()?.issue_code()?;
    let login_url = format!("http://{}/login?code={code}", state.loopback_host);
    Ok(SessionCodeResponse {
        code,
        login_url,
        expires_in_secs: CODE_LIFETIME.as_secs(),
    })
}
