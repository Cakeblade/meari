//! Loopback HTTP routing and authentication for the daemon.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::{from_fn_with_state, map_response};
use axum::routing::{delete, get, post};
use meari_core::api::ApiErrorCode;
use meari_core::index::{IssueInbox, StateIndex};
use meari_engine::daemon::runtime::DaemonContext;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

mod api;
mod browse;
mod browse_pages;
mod errors;
mod exclusion_pages;
mod exclusions;
mod extract;
mod guard;
mod inbox;
mod pages;
mod server;
mod sessions;
mod token;
mod trash;
mod vaults;

pub use server::serve_until_stopped;
pub use token::{ApiToken, TokenError};

use sessions::SessionStore;

const LOGIN_PATH: &str = "/login";
const SHUTDOWN_PATH: &str = "/api/v1/shutdown";

/// Dependencies shared by the daemon's HTTP handlers.
pub struct WebContext {
    /// Background daemon runtime context for triggering polls, syncs, and removals.
    pub daemon: Arc<DaemonContext>,
    /// Local SQLite state index shared with handlers.
    pub index: Arc<dyn StateIndex>,
    /// Issue inbox store for listing and resolving user-attention items.
    pub inbox: Arc<dyn IssueInbox>,
    /// Bound loopback TCP port used for `Host` and cookie-name validation.
    pub port: u16,
    /// Bearer token required on `/api/v1/*` requests.
    pub token: ApiToken,
    /// Shared cancellation token triggered on shutdown.
    pub shutdown: CancellationToken,
    /// Tracker for background tasks spawned by HTTP handlers.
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
        trash_semaphore: Arc::new(Semaphore::new(1)),
    });

    let routes: Router = Router::new()
        .merge(api_routes())
        .merge(screen_routes())
        .route("/assets/htmx.min.js", get(pages::htmx))
        .route("/assets/meari.css", get(pages::stylesheet))
        .fallback(errors::not_found)
        .method_not_allowed_fallback(errors::method_not_allowed)
        .layer(DefaultBodyLimit::max(extract::MAX_BODY_BYTES))
        .with_state(Arc::clone(&state));

    // Wrap the inner router as a service so the guards run before its path and method dispatch.
    Router::new()
        .fallback_service(routes)
        .layer(from_fn_with_state(state, guard::check_request))
        .layer(map_response(guard::secure_response))
}

fn api_routes() -> Router<Arc<WebState>> {
    Router::new()
        .route("/api/v1/session/code", post(api::issue_code))
        .route(SHUTDOWN_PATH, post(api::shutdown))
        .route(
            "/api/v1/status",
            get(vaults::status).head(errors::method_not_allowed),
        )
        .route(
            "/api/v1/vaults",
            get(vaults::list)
                .head(errors::method_not_allowed)
                .post(vaults::connect),
        )
        .route(
            "/api/v1/vaults/{vault_id}/entries",
            get(browse::entries).head(errors::method_not_allowed),
        )
        .route(
            "/api/v1/vaults/{vault_id}/search",
            get(browse::search).head(errors::method_not_allowed),
        )
        .route(
            "/api/v1/vaults/{vault_id}/trash",
            get(trash::list).head(errors::method_not_allowed),
        )
        .route(
            "/api/v1/vaults/{vault_id}/trash/restore",
            post(trash::restore),
        )
        .route(
            "/api/v1/vaults/{vault_id}/exclusions",
            get(exclusions::list).head(errors::method_not_allowed),
        )
        .route(
            "/api/v1/vaults/{vault_id}/exclusions/add",
            post(exclusions::add),
        )
        .route(
            "/api/v1/vaults/{vault_id}/exclusions/remove",
            post(exclusions::remove),
        )
        .route(
            "/api/v1/vaults/{vault_id}/exclusions/default-filter",
            post(exclusions::default_filter),
        )
        .route(
            "/api/v1/inbox",
            get(inbox::list).head(errors::method_not_allowed),
        )
        .route("/api/v1/inbox/{issue_id}/resolve", post(inbox::resolve))
        .route(
            "/api/v1/remote-vaults",
            get(vaults::list_remote).head(errors::method_not_allowed),
        )
        .route("/api/v1/vaults/{vault_id}", delete(vaults::disconnect))
}

fn screen_routes() -> Router<Arc<WebState>> {
    Router::new()
        .route(LOGIN_PATH, get(pages::login))
        .route("/logout", post(pages::logout))
        .route("/", get(pages::home))
        .route("/inbox", get(pages::inbox))
        .route("/inbox/{issue_id}/resolve", post(pages::resolve_issue))
        .route("/vaults", get(pages::vaults).post(pages::connect_vault))
        .route(
            "/vaults/{vault_id}/disconnect",
            post(pages::disconnect_vault),
        )
        .route(
            "/remote-vaults",
            get(pages::remote_vaults).head(errors::method_not_allowed),
        )
        .route("/remote-vaults/connect", post(pages::connect_remote_vault))
        .route("/vaults/{vault_id}/browse", get(browse_pages::browse))
        .route("/vaults/{vault_id}/search", get(browse_pages::search))
        .route("/vaults/{vault_id}/trash", get(browse_pages::trash))
        .route(
            "/vaults/{vault_id}/trash/restore",
            post(browse_pages::restore),
        )
        .route(
            "/vaults/{vault_id}/exclusions",
            get(exclusion_pages::exclusions).head(errors::method_not_allowed),
        )
        .route(
            "/vaults/{vault_id}/exclusions/add",
            post(exclusion_pages::add),
        )
        .route(
            "/vaults/{vault_id}/exclusions/remove",
            post(exclusion_pages::remove),
        )
        .route(
            "/vaults/{vault_id}/exclusions/default-filter",
            post(exclusion_pages::default_filter),
        )
}

struct WebState {
    context: WebContext,
    loopback_host: String,
    localhost: String,
    cookie_name: String,
    sessions: Mutex<SessionStore>,
    trash_semaphore: Arc<Semaphore>,
}

impl WebState {
    fn sessions(&self) -> Result<MutexGuard<'_, SessionStore>, ApiErrorCode> {
        self.sessions.lock().map_err(|_| ApiErrorCode::Internal)
    }
}

fn is_api_path(path: &str) -> bool {
    path == "/api/v1" || path.starts_with("/api/v1/")
}
