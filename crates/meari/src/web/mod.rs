//! Loopback HTTP routing and authentication for the daemon.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use axum::Router;
use axum::extract::DefaultBodyLimit;
use axum::middleware::{from_fn_with_state, map_response};
use axum::routing::{delete, get, post};
use meari_core::api::ApiErrorCode;
use meari_core::index::{IssueInbox, StateIndex};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{ObjectStore, StorageError};
use meari_engine::daemon::runtime::{DaemonContext, RuntimeConfig};
use meari_storage::s3::{S3Config, S3ObjectStore};
use tokio::sync::{Semaphore, oneshot};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

mod api;
mod browse;
mod browse_pages;
mod chrome;
mod errors;
mod exclusion_pages;
mod exclusions;
mod extract;
mod guard;
mod inbox;
mod pages;
mod server;
mod sessions;
mod settings;
mod token;
mod trash;
mod vaults;

pub use server::serve_until_stopped;
pub use token::{ApiToken, TokenError};

use errors::ApiFailure;
use sessions::SessionStore;

const LOGIN_PATH: &str = "/login";
const SHUTDOWN_PATH: &str = "/api/v1/shutdown";

/// Environment and object-store operations used by `/settings` connection tests and activation.
pub trait SettingsHost: Send + Sync + 'static {
    /// Looks up an environment variable by name.
    fn var_os(&self, name: &str) -> Option<OsString>;

    /// Builds an object store for the given remote storage configuration.
    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError>;
}

/// Real process environment and S3 object-store backend for `/settings`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemSettingsHost;

impl SettingsHost for SystemSettingsHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        Ok(Arc::new(S3ObjectStore::new(config)?))
    }
}

/// One-shot activation handle delivered to the daemon supervisor when initial setup finishes.
pub struct DaemonActivator {
    /// Runtime configuration captured when the daemon started in setup-only mode.
    pub config: RuntimeConfig,
    /// Safety hold thresholds captured when the daemon started in setup-only mode.
    pub safety_limits: SafetyThresholds,
    /// One-shot channel delivering the newly built [`DaemonContext`] to the daemon task.
    pub sender: oneshot::Sender<Arc<DaemonContext>>,
}

impl fmt::Debug for DaemonActivator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DaemonActivator")
            .field("config", &self.config)
            .field("safety_limits", &self.safety_limits)
            .finish_non_exhaustive()
    }
}

/// Dependencies shared by the daemon's HTTP handlers.
pub struct WebContext {
    /// Active daemon runtime context (`None` while waiting in setup-only mode).
    pub daemon: Mutex<Option<Arc<DaemonContext>>>,
    /// Local state folder holding `config.toml`, `credentials`, `state.db`, `http.json`, and `api.token`.
    pub state_dir: PathBuf,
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
    /// Environment and object-store operations for `/settings`.
    pub settings: Arc<dyn SettingsHost>,
    /// One-shot activator present only while the daemon is waiting in setup-only mode.
    pub activator: Mutex<Option<DaemonActivator>>,
}

impl fmt::Debug for WebContext {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebContext")
            .field("state_dir", &self.state_dir)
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
        settings_semaphore: Arc::new(Semaphore::new(1)),
    });

    let routes: Router = Router::new()
        .merge(api_routes())
        .merge(screen_routes(Arc::clone(&state)))
        .route("/assets/htmx.min.js", get(pages::htmx))
        .route("/assets/meari.css", get(pages::stylesheet))
        .route("/assets/favicon.svg", get(pages::favicon))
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

fn screen_routes(state: Arc<WebState>) -> Router<Arc<WebState>> {
    let active_routes = Router::new()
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
        .route("/settings/export", post(settings::export))
        .route_layer(from_fn_with_state(state, guard::require_active_screen));

    Router::new()
        .route(LOGIN_PATH, get(pages::login))
        .route("/logout", post(pages::logout))
        .route(
            "/settings",
            get(settings::page)
                .head(errors::method_not_allowed)
                .post(settings::save),
        )
        .route("/settings/test", post(settings::test))
        .route("/settings/import", post(settings::import))
        .merge(active_routes)
}

struct WebState {
    context: WebContext,
    loopback_host: String,
    localhost: String,
    cookie_name: String,
    sessions: Mutex<SessionStore>,
    trash_semaphore: Arc<Semaphore>,
    settings_semaphore: Arc<Semaphore>,
}

impl WebState {
    fn sessions(&self) -> Result<MutexGuard<'_, SessionStore>, ApiErrorCode> {
        self.sessions.lock().map_err(|_| ApiErrorCode::Internal)
    }

    fn daemon(&self) -> Result<Option<Arc<DaemonContext>>, ApiFailure> {
        self.context
            .daemon
            .lock()
            .map(|guard| guard.clone())
            .map_err(|_| {
                ApiFailure::new(
                    ApiErrorCode::Internal,
                    "The daemon runtime state lock is poisoned.",
                )
            })
    }

    fn require_daemon(&self) -> Result<Arc<DaemonContext>, ApiFailure> {
        self.daemon()?.ok_or_else(|| {
            ApiFailure::new(
                ApiErrorCode::Unavailable,
                "Remote storage settings are not configured yet.",
            )
        })
    }
}

fn is_api_path(path: &str) -> bool {
    path == "/api/v1" || path.starts_with("/api/v1/")
}
