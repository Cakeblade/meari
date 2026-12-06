//! Loopback HTTP routing and authentication for the daemon.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::middleware::{from_fn_with_state, map_response};
use axum::routing::{get, post};
use meari_core::api::ApiErrorCode;
use meari_core::index::{IssueInbox, StateIndex};
use meari_engine::daemon::runtime::DaemonContext;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

mod api;
mod errors;
mod guard;
mod pages;
mod server;
mod sessions;
mod token;

pub use server::serve_until_stopped;
pub use token::{ApiToken, TokenError};

use sessions::SessionStore;

const LOGIN_PATH: &str = "/login";
const SHUTDOWN_PATH: &str = "/api/v1/shutdown";

/// Dependencies shared by the daemon's HTTP handlers.
pub struct WebContext {
    pub daemon: Arc<DaemonContext>,
    pub index: Arc<dyn StateIndex>,
    pub inbox: Arc<dyn IssueInbox>,
    pub port: u16,
    pub token: ApiToken,
    pub shutdown: CancellationToken,
    pub tasks: TaskTracker,
}

impl fmt::Debug for WebContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebContext")
            .field("port", &self.port)
            .field("shutdown", &self.shutdown)
            .field("tasks", &self.tasks)
            .finish_non_exhaustive()
    }
}

/// Build the HTTP service with its own in-memory login codes and sessions.
pub fn router(context: WebContext) -> Router {
    let state = Arc::new(WebState {
        loopback_host: format!("127.0.0.1:{}", context.port),
        localhost: format!("localhost:{}", context.port),
        cookie_name: format!("meari_session_{}", context.port),
        context,
        sessions: Mutex::default(),
    });

    let routes: Router = Router::new()
        .route("/api/v1/session/code", post(api::issue_code))
        .route(SHUTDOWN_PATH, post(api::shutdown))
        .route(LOGIN_PATH, get(pages::login))
        .route("/logout", post(pages::logout))
        .route("/", get(pages::home))
        .route("/assets/htmx.min.js", get(pages::htmx))
        .fallback(errors::not_found)
        .method_not_allowed_fallback(errors::method_not_allowed)
        .with_state(Arc::clone(&state));

    // Wrap the inner router as a service so the guards run before its path and method dispatch.
    Router::new()
        .fallback_service(routes)
        .layer(from_fn_with_state(state, guard::check_request))
        .layer(map_response(guard::secure_response))
}

struct WebState {
    context: WebContext,
    loopback_host: String,
    localhost: String,
    cookie_name: String,
    sessions: Mutex<SessionStore>,
}

impl WebState {
    fn sessions(&self) -> Result<MutexGuard<'_, SessionStore>, ApiErrorCode> {
        self.sessions.lock().map_err(|_| ApiErrorCode::Internal)
    }
}

fn is_api_path(path: &str) -> bool {
    path == "/api/v1" || path.starts_with("/api/v1/")
}
