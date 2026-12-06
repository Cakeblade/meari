//! Shared setup for the HTTP layer contract tests (docs/modules/frontend/interface.md): the
//! router of `meari::web` over an idle daemon context (no vaults), requests built with the
//! right `Host`, token, cookie, and write headers, and a login helper. This is the only place
//! that builds a `WebContext`, so new fields touch this file alone.
//! Written by the lead; workers must not edit this file.

use std::sync::Arc;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, Response, StatusCode, header};
use meari::web::{ApiToken, WebContext, router};
use meari_core::api::{ApiError, SessionCodeResponse, TOKEN_HEADER};
use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::index::{IssueInbox, RemoteIdentity, StateIndex};
use meari_core::policy::SafetyThresholds;
use meari_engine::daemon::runtime::{DaemonContext, PollRequests, RuntimeConfig};
use meari_engine::daemon::watch::NotifySource;
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::{SyncEngine, TransferLimits};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The port the router believes it is bound to (no socket is opened).
pub const PORT: u16 = 47_123;
pub const HOST: &str = "127.0.0.1:47123";
pub const ORIGIN: &str = "http://127.0.0.1:47123";
pub const COOKIE: &str = "meari_session_47123";
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// The router of an idle daemon, and the shutdown token it watches.
pub struct Web {
    pub router: Router,
    pub shutdown: CancellationToken,
    _state: tempfile::TempDir,
}

impl Web {
    pub fn start() -> TestResult<Self> {
        let state = tempfile::tempdir()?;
        let index = Arc::new(SqliteStateIndex::open(state.path().join("state.db"))?);
        let engine = SyncEngine {
            store: Arc::new(InMemoryObjectStore::new()),
            codec: Arc::new(EnvelopeManifestCodec::default()),
            index: Arc::<SqliteStateIndex>::clone(&index),
            planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
            conflict_namer: Arc::new(DefaultConflictNamer),
            gc_planner: Arc::new(DefaultGcPlanner),
            hasher: Arc::new(Blake3Hasher::default()),
            path_filter: Arc::new(DefaultPathFilter),
        };
        let daemon = Arc::new(DaemonContext {
            engine: Arc::new(engine),
            inbox: Arc::<SqliteStateIndex>::clone(&index),
            events: Arc::new(NotifySource::new(Arc::new(DefaultPathFilter))),
            state_dir: state.path().to_path_buf(),
            device_name: "pc-a".to_owned(),
            remote: RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "meari-test"),
            safety_limits: SafetyThresholds::default(),
            transfers: TransferLimits::new(8, 2),
            poll_requests: PollRequests::new(),
            config: RuntimeConfig::default(),
        });
        let shutdown = CancellationToken::new();
        let context = WebContext {
            daemon,
            index: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn StateIndex>,
            inbox: index as Arc<dyn IssueInbox>,
            port: PORT,
            token: ApiToken::parse(TOKEN)?,
            shutdown: shutdown.clone(),
            tasks: TaskTracker::new(),
        };
        Ok(Self {
            router: router(context),
            shutdown,
            _state: state,
        })
    }

    pub async fn send(&self, request: Request<Body>) -> TestResult<Response<Body>> {
        Ok(self.router.clone().oneshot(request).await?)
    }

    /// A fresh one-time login code.
    pub async fn code(&self) -> TestResult<String> {
        let response = self
            .send(request("POST", "/api/v1/session/code", &api())?)
            .await?;
        if response.status() != StatusCode::OK {
            return Err(format!("code request failed: {}", response.status()).into());
        }
        let code: SessionCodeResponse = json(response).await?;
        Ok(code.code)
    }

    /// Logs in with a fresh code; returns the session id from the cookie.
    pub async fn login(&self) -> TestResult<String> {
        let code = self.code().await?;
        let response = self
            .send(request(
                "GET",
                &format!("/login?code={code}"),
                &[("host", HOST)],
            )?)
            .await?;
        if response.status() != StatusCode::SEE_OTHER {
            return Err(format!("login failed: {}", response.status()).into());
        }
        session_id(response.headers()).ok_or_else(|| "login set no session cookie".into())
    }

    /// The status of `GET /` with session `id`.
    pub async fn home(&self, id: &str) -> TestResult<StatusCode> {
        Ok(self
            .send(request("GET", "/", &session(id))?)
            .await?
            .status())
    }
}

/// A request with exactly these headers (repeated names are sent as separate headers).
pub fn request<V: AsRef<str>>(
    method: &str,
    uri: &str,
    headers: &[(&str, V)],
) -> TestResult<Request<Body>> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, value.as_ref());
    }
    Ok(builder.body(Body::empty())?)
}

/// `Host` and the API token.
pub fn api() -> Vec<(&'static str, &'static str)> {
    vec![("host", HOST), (TOKEN_HEADER, TOKEN)]
}

/// `Host` and the session cookie.
pub fn session(id: &str) -> Vec<(&'static str, String)> {
    vec![
        ("host", HOST.to_owned()),
        ("cookie", format!("{COOKIE}={id}")),
    ]
}

/// Everything a screen write needs: `Host`, the session cookie, `HX-Request`, and `Origin`.
pub fn write(id: &str) -> Vec<(&'static str, String)> {
    let mut headers = session(id);
    headers.push(("hx-request", "true".to_owned()));
    headers.push(("origin", ORIGIN.to_owned()));
    headers
}

pub async fn bytes(response: Response<Body>) -> TestResult<Vec<u8>> {
    Ok(to_bytes(response.into_body(), usize::MAX).await?.to_vec())
}

pub async fn text(response: Response<Body>) -> TestResult<String> {
    Ok(String::from_utf8(bytes(response).await?)?)
}

pub async fn json<T: serde::de::DeserializeOwned>(response: Response<Body>) -> TestResult<T> {
    Ok(serde_json::from_slice(&bytes(response).await?)?)
}

/// The `ApiError` body of a JSON API error response.
pub async fn api_error(response: Response<Body>) -> TestResult<ApiError> {
    json(response).await
}

/// Every `Set-Cookie` header value.
pub fn set_cookies(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .map(str::to_owned)
        .collect()
}

/// The session id a `Set-Cookie` of the session cookie carries.
pub fn session_id(headers: &HeaderMap) -> Option<String> {
    set_cookies(headers).iter().find_map(|cookie| {
        let value = cookie.strip_prefix(COOKIE)?.strip_prefix('=')?;
        let id = value.split(';').next()?.trim();
        (!id.is_empty()).then(|| id.to_owned())
    })
}

pub fn header_value<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub fn is_lower_hex_64(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}
