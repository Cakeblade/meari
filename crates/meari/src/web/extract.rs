//! Request extractors with the JSON API's error format.

use axum::Json;
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::{StatusCode, request::Parts};
use meari_core::api::ApiErrorCode;
use serde::de::DeserializeOwned;

use crate::rules::trash;

use super::errors::ApiFailure;

pub(super) const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct ApiPath<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for ApiPath<T> {
    type Rejection = ApiFailure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::from_request_parts(parts, state).await.map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::BadRequest,
                "The request path contains missing or invalid parameters.",
            )
        })?;
        Ok(Self(value))
    }
}

pub(super) struct ApiQuery<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiFailure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(value) = Query::from_request_parts(parts, state).await.map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::BadRequest,
                "The query string contains missing or invalid parameters.",
            )
        })?;
        Ok(Self(value))
    }
}

pub(super) struct ApiJson<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiFailure;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::from_request(request, state)
            .await
            .map_err(|rejection| json_error(&rejection))?;
        Ok(Self(value))
    }
}

pub(super) fn query_dir(value: &str) -> Result<String, ApiFailure> {
    trash::dir(value).map_err(|_| {
        ApiFailure::new(
            ApiErrorCode::BadRequest,
            "Use a vault-relative directory with '/' separators and no empty, '.' or '..' components.",
        )
    })
}

pub(super) fn query_limit(
    value: Option<&str>,
    default: usize,
    max: usize,
) -> Result<usize, ApiFailure> {
    let Some(value) = value else {
        return Ok(default);
    };
    if value.is_empty() || !value.as_bytes().iter().all(u8::is_ascii_digit) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "The limit must be a non-negative integer.",
        ));
    }
    // The digits are valid, so an overflow also means the limit exceeds the cap.
    Ok(value.parse::<usize>().unwrap_or(max).clamp(1, max))
}

fn json_error(rejection: &JsonRejection) -> ApiFailure {
    // Axum's rejection text can contain values from the request.
    let message = match rejection {
        JsonRejection::JsonSyntaxError(_) => "The request body is not valid JSON.",
        JsonRejection::JsonDataError(_) => "The JSON body contains missing or invalid fields.",
        JsonRejection::MissingJsonContentType(_) => "The request must use a JSON Content-Type.",
        JsonRejection::BytesRejection(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            "The request body exceeds the 4 MiB limit."
        }
        JsonRejection::BytesRejection(_) => "The request body could not be read.",
        _ => "The request body could not be decoded as JSON.",
    };
    ApiFailure::new(ApiErrorCode::BadRequest, message)
}
