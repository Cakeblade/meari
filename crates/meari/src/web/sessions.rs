//! One-time login codes and bounded, expiring browser sessions.

use std::time::Duration;

use axum::http::{HeaderMap, HeaderValue, header};
use meari_core::api::ApiErrorCode;
use tokio::time::Instant;

use super::token::{random_secret, same_secret};

pub(super) const CODE_LIFETIME: Duration = Duration::from_secs(60);
const SESSION_IDLE_LIMIT: Duration = Duration::from_mins(30);
const SESSION_LIFETIME: Duration = Duration::from_hours(12);
const MAX_CODES: usize = 16;
const MAX_SESSIONS: usize = 16;
const MAX_COOKIE_CANDIDATES: usize = 16;

#[derive(Default)]
pub(super) struct SessionStore {
    codes: Vec<LoginCode>,
    sessions: Vec<Session>,
    order: u64,
}

#[derive(Clone)]
pub(super) struct SessionId(String);

struct LoginCode {
    value: String,
    issued_at: Instant,
    order: u64,
}

struct Session {
    id: SessionId,
    created_at: Instant,
    last_used_at: Instant,
    order: u64,
}

impl SessionStore {
    pub(super) fn issue_code(&mut self) -> Result<String, ApiErrorCode> {
        let value = self.new_secret()?;
        let order = self.next_order()?;
        let now = Instant::now();
        self.codes.retain(|code| code.is_active(now));
        self.evict_oldest_code();
        self.codes.push(LoginCode {
            value: value.clone(),
            issued_at: now,
            order,
        });
        Ok(value)
    }

    pub(super) fn login(
        &mut self,
        code: &str,
        cookie_name: &str,
    ) -> Result<Option<HeaderValue>, ApiErrorCode> {
        let now = Instant::now();
        let Some(position) = self.codes.iter().position(|entry| {
            same_secret(entry.value.as_bytes(), code.as_bytes()) && entry.is_active(now)
        }) else {
            return Ok(None);
        };

        let id = SessionId(self.new_secret()?);
        let cookie = session_cookie(cookie_name, Some(&id))?;
        let order = self.next_order()?;
        self.codes.swap_remove(position);
        self.sessions.retain(|session| session.is_active(now));
        self.evict_oldest_session();
        self.sessions.push(Session {
            id,
            created_at: now,
            last_used_at: now,
            order,
        });
        Ok(Some(cookie))
    }

    pub(super) fn authenticate(
        &mut self,
        headers: &HeaderMap,
        cookie_name: &str,
    ) -> Result<Option<SessionId>, ApiErrorCode> {
        let now = Instant::now();
        let Some(position) = cookie_candidates(headers, cookie_name).find_map(|candidate| {
            self.sessions.iter().position(|session| {
                same_secret(session.id.0.as_bytes(), candidate) && session.is_active(now)
            })
        }) else {
            return Ok(None);
        };

        let order = self.next_order()?;
        let session = self
            .sessions
            .get_mut(position)
            .ok_or(ApiErrorCode::Internal)?;
        session.last_used_at = now;
        session.order = order;
        Ok(Some(session.id.clone()))
    }

    pub(super) fn logout(&mut self, id: &SessionId) {
        self.sessions.retain(|session| session.id.0 != id.0);
    }

    fn new_secret(&self) -> Result<String, ApiErrorCode> {
        let secret = random_secret().map_err(|_| ApiErrorCode::Internal)?;
        if self.codes.iter().any(|code| code.value == secret)
            || self.sessions.iter().any(|session| session.id.0 == secret)
        {
            return Err(ApiErrorCode::Internal);
        }
        Ok(secret)
    }

    fn next_order(&mut self) -> Result<u64, ApiErrorCode> {
        self.order = self.order.checked_add(1).ok_or(ApiErrorCode::Internal)?;
        Ok(self.order)
    }

    fn evict_oldest_code(&mut self) {
        if self.codes.len() >= MAX_CODES
            && let Some((position, _)) = self
                .codes
                .iter()
                .enumerate()
                .min_by_key(|(_, code)| code.order)
        {
            self.codes.swap_remove(position);
        }
    }

    fn evict_oldest_session(&mut self) {
        if self.sessions.len() >= MAX_SESSIONS
            && let Some((position, _)) = self
                .sessions
                .iter()
                .enumerate()
                .min_by_key(|(_, session)| session.order)
        {
            self.sessions.swap_remove(position);
        }
    }
}

pub(super) fn session_cookie(
    name: &str,
    id: Option<&SessionId>,
) -> Result<HeaderValue, ApiErrorCode> {
    let attributes = "HttpOnly; SameSite=Strict; Path=/";
    let cookie = match id {
        Some(id) => format!("{name}={}; {attributes}", id.0),
        None => format!("{name}=; Max-Age=0; {attributes}"),
    };
    let mut value = HeaderValue::from_str(&cookie).map_err(|_| ApiErrorCode::Internal)?;
    value.set_sensitive(true);
    Ok(value)
}

impl LoginCode {
    fn is_active(&self, now: Instant) -> bool {
        now.duration_since(self.issued_at) < CODE_LIFETIME
    }
}

impl Session {
    fn is_active(&self, now: Instant) -> bool {
        now.duration_since(self.last_used_at) < SESSION_IDLE_LIMIT
            && now.duration_since(self.created_at) < SESSION_LIFETIME
    }
}

fn cookie_candidates<'a>(
    headers: &'a HeaderMap,
    cookie_name: &'a str,
) -> impl Iterator<Item = &'a [u8]> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .flat_map(|value| value.as_bytes().split(|&byte| byte == b';'))
        .filter_map(move |pair| {
            pair.trim_ascii()
                .strip_prefix(cookie_name.as_bytes())?
                .strip_prefix(b"=")
        })
        .take(MAX_COOKIE_CANDIDATES)
}
