//! Request extractors for API clients and browser screens.

use axum::body::{Body, Bytes};
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request};
use axum::http::{HeaderValue, StatusCode, header, request::Parts};
use axum::response::Response;
use axum::{Form, Json};
use meari_core::api::ApiErrorCode;
use serde::de::DeserializeOwned;

use crate::rules::trash;

use super::errors::ApiFailure;

pub(super) const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct ApiPath<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for ApiPath<T> {
    type Rejection = ApiFailure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Path(value) = Path::from_request_parts(parts, state)
            .await
            .map_err(|_| bad_path())?;
        Ok(Self(value))
    }
}

pub(super) struct ApiQuery<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiFailure;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let Query(value) = Query::from_request_parts(parts, state)
            .await
            .map_err(|_| bad_query())?;
        Ok(Self(value))
    }
}

pub(super) struct ScreenPath<T>(pub T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for ScreenPath<T> {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if decode_percent(parts.uri.path()).is_none() {
            return Err(bad_path().into_html(&parts.headers));
        }
        ApiPath::from_request_parts(parts, state)
            .await
            .map(|ApiPath(value)| Self(value))
            .map_err(|error| error.into_html(&parts.headers))
    }
}

pub(super) struct ScreenQuery<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for ScreenQuery<T> {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        if parts
            .uri
            .query()
            .is_some_and(|query| decode_percent(query).is_none())
        {
            return Err(bad_query().into_html(&parts.headers));
        }
        ApiQuery::from_request_parts(parts, state)
            .await
            .map(|ApiQuery(value)| Self(value))
            .map_err(|error| error.into_html(&parts.headers))
    }
}

pub(super) struct ScreenForm<T>(pub T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for ScreenForm<T> {
    type Rejection = Response;

    async fn from_request(request: Request, state: &S) -> Result<Self, Self::Rejection> {
        read_form(request, state)
            .await
            .map(Self)
            .map_err(ApiFailure::into_fragment)
    }
}

async fn read_form<T: DeserializeOwned, S: Send + Sync>(
    request: Request,
    state: &S,
) -> Result<T, ApiFailure> {
    const FORM_TYPE: &str = "application/x-www-form-urlencoded";

    let (mut parts, body) = request.into_parts();
    let content_type = parts
        .headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next());
    if !content_type.is_some_and(|value| value.trim().eq_ignore_ascii_case(FORM_TYPE)) {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "The request must use an application/x-www-form-urlencoded Content-Type.",
        ));
    }
    parts
        .headers
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(FORM_TYPE));

    let bytes = Bytes::from_request(Request::from_parts(parts.clone(), body), state)
        .await
        .map_err(|error| {
            let message = if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                "The request body exceeds the 4 MiB limit."
            } else {
                "The form body could not be read."
            };
            ApiFailure::new(ApiErrorCode::BadRequest, message)
        })?;
    // Axum's form decoder accepts malformed percent escapes and replaces invalid UTF-8.
    if std::str::from_utf8(&bytes)
        .ok()
        .and_then(decode_percent)
        .is_none()
    {
        return Err(ApiFailure::new(
            ApiErrorCode::BadRequest,
            "The form body contains invalid URL encoding.",
        ));
    }
    let Form(value) = Form::from_request(Request::from_parts(parts, Body::from(bytes)), state)
        .await
        .map_err(|_| {
            ApiFailure::new(
                ApiErrorCode::BadRequest,
                "The form contains missing or invalid fields.",
            )
        })?;
    Ok(value)
}

fn bad_path() -> ApiFailure {
    ApiFailure::new(
        ApiErrorCode::BadRequest,
        "The request path contains missing or invalid parameters.",
    )
}

fn bad_query() -> ApiFailure {
    ApiFailure::new(
        ApiErrorCode::BadRequest,
        "The query string contains missing or invalid parameters.",
    )
}

pub(super) fn decode_percent(value: &str) -> Option<String> {
    if !value.contains('%') {
        return Some(value.to_owned());
    }
    let mut parts = value.split('%');
    let mut decoded = parts.next()?.as_bytes().to_vec();
    for part in parts {
        let digits = part.get(..2)?;
        if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        decoded.push(u8::from_str_radix(digits, 16).ok()?);
        decoded.extend_from_slice(part.get(2..)?.as_bytes());
    }
    String::from_utf8(decoded).ok()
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
