//! Shared setup for the HTTP layer contract tests (docs/modules/frontend/interface.md): the
//! router of `meari::web` over a daemon context, requests built with the right `Host`, token,
//! cookie, and write headers, and a login helper. This is the only place that builds a
//! `WebContext`, so new fields touch this file alone.
//!
//! M4-c adds what the JSON API tests need: a store whose blob and manifest requests can be held
//! or failed, vault folders under one temporary root (the state folder is `<root>/state`),
//! issues and index entries written straight to the state database, manifests and blobs
//! written straight to the store, and raw requests to a real loopback listener.
//!
//! As in the daemon, the HTTP layer and the daemon context hold separate connections to the
//! same `state.db`. File watching is quiet: a running vault loop sees no local change.
//! Written by the lead; workers must not edit this file.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Cursor;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, Response, StatusCode, header};
use meari::web::{ApiToken, DaemonActivator, SettingsHost, WebContext, router};
use meari_core::api::{ApiError, ApiErrorCode, SessionCodeResponse, TOKEN_HEADER};
use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::daemon::ContentHasher as _;
use meari_core::index::{
    ConflictCopyRecord, IndexMutation, IssueInbox, IssueKind, RemoteIdentity, RoundRecord,
    StateIndex, TrashCheck,
};
use meari_core::model::{
    EntryRecord, SyncStatus, TaggedHash, TrashEntry, VaultManifest, blob_object_key, hash_algo,
    manifest_object_key,
};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ManifestCodec as _, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use meari_engine::daemon::runtime::{
    DaemonContext, PollRequests, RuntimeConfig, SyncRequests, VaultFilterCache, VaultRemovals,
};
use meari_engine::daemon::watch::{ChangeSender, EventSource, WatchError, Watching};
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::{
    EngineError, RoundControl, SyncEngine, SyncOptions, SyncReport, TransferLimits,
};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use meari_storage::s3::S3Config;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{oneshot, watch};
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// The port the router believes it is bound to (no socket is opened by `Web::start`).
pub const PORT: u16 = 47_123;
pub const HOST: &str = "127.0.0.1:47123";
pub const ORIGIN: &str = "http://127.0.0.1:47123";
pub const COOKIE: &str = "meari_session_47123";
pub const TOKEN: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
pub const DEVICE: &str = "pc-a";
/// How long the real-time waits of these tests may take.
pub const WAIT: Duration = Duration::from_secs(10);

/// The remote the daemon is configured with.
pub fn daemon_remote() -> RemoteIdentity {
    RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "meari-test")
}

/// A remote other than the daemon's.
pub fn other_remote() -> RemoteIdentity {
    RemoteIdentity::new("https://other.r2.cloudflarestorage.com", "meari-other")
}

/// Test backend for `/settings`: provides injected environment variables and a gated object store.
pub struct TestSettingsHost {
    vars: HashMap<String, OsString>,
    store: Arc<GateStore>,
    echo_secrets_in_error: bool,
}

impl TestSettingsHost {
    pub fn new(store: Arc<GateStore>, vars: HashMap<String, OsString>) -> Self {
        Self {
            vars,
            store,
            echo_secrets_in_error: false,
        }
    }

    pub fn echoing_secrets(mut self) -> Self {
        self.echo_secrets_in_error = true;
        self
    }
}

impl SettingsHost for TestSettingsHost {
    fn var_os(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    fn open_store(&self, config: S3Config) -> Result<Arc<dyn ObjectStore>, StorageError> {
        if self.echo_secrets_in_error {
            return Err(StorageError::Unauthorized(format!(
                "rejected key {} with secret {}",
                config.access_key_id,
                config.secret_access_key.expose()
            )));
        }
        Ok(Arc::<GateStore>::clone(&self.store))
    }
}

/// The router over a daemon context, and everything a test reaches around it.
pub struct Web {
    pub router: Router,
    pub shutdown: CancellationToken,
    pub tasks: TaskTracker,
    pub daemon: Arc<DaemonContext>,
    /// The HTTP layer's own connection (`WebContext.index` and `inbox`).
    pub index: Arc<SqliteStateIndex>,
    pub store: Arc<GateStore>,
    root: tempfile::TempDir,
}

impl Web {
    pub fn start() -> TestResult<Self> {
        Self::start_with(RuntimeConfig::default())
    }

    /// A daemon context with these runtime settings (the daemon itself is not started).
    pub fn start_with(config: RuntimeConfig) -> TestResult<Self> {
        Self::start_with_safety(config, SafetyThresholds::default())
    }

    /// A daemon context with custom runtime settings and safety thresholds.
    pub fn start_with_safety(
        config: RuntimeConfig,
        safety_limits: SafetyThresholds,
    ) -> TestResult<Self> {
        Self::start_full(config, safety_limits, HashMap::new(), false)
    }

    /// An active router with custom process environment variables for `/settings` tests.
    pub fn start_with_env(
        config: RuntimeConfig,
        vars: HashMap<String, OsString>,
        echo_secrets_in_error: bool,
    ) -> TestResult<Self> {
        Self::start_full(
            config,
            SafetyThresholds::default(),
            vars,
            echo_secrets_in_error,
        )
    }

    fn start_full(
        config: RuntimeConfig,
        safety_limits: SafetyThresholds,
        vars: HashMap<String, OsString>,
        echo_secrets_in_error: bool,
    ) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let state_dir = root.path().join("state");
        std::fs::create_dir(&state_dir)?;
        let database = state_dir.join("state.db");
        let daemon_index = Arc::new(SqliteStateIndex::open(&database)?);
        let index = Arc::new(SqliteStateIndex::open(&database)?);
        let store = Arc::new(GateStore::new());
        let engine = SyncEngine {
            store: Arc::<GateStore>::clone(&store),
            codec: Arc::new(EnvelopeManifestCodec::default()),
            index: Arc::<SqliteStateIndex>::clone(&daemon_index),
            planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
            conflict_namer: Arc::new(DefaultConflictNamer),
            gc_planner: Arc::new(DefaultGcPlanner),
            hasher: Arc::new(Blake3Hasher::default()),
            path_filter: Arc::new(DefaultPathFilter),
        };
        let daemon = Arc::new(DaemonContext {
            engine: Arc::new(engine),
            inbox: daemon_index,
            events: Arc::new(QuietEvents),
            state_dir: state_dir.clone(),
            device_name: DEVICE.to_owned(),
            remote: daemon_remote(),
            safety_limits,
            transfers: TransferLimits::new(8, 2),
            poll_requests: PollRequests::new(),
            sync_requests: SyncRequests::new(),
            filter_cache: VaultFilterCache::new(Arc::new(DefaultPathFilter)),
            removals: VaultRemovals::new(),
            config,
        });
        let shutdown = CancellationToken::new();
        let tasks = TaskTracker::new();
        let mut settings = TestSettingsHost::new(Arc::clone(&store), vars);
        if echo_secrets_in_error {
            settings = settings.echoing_secrets();
        }
        let context = WebContext {
            daemon: Mutex::new(Some(Arc::clone(&daemon))),
            state_dir,
            index: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn StateIndex>,
            inbox: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn IssueInbox>,
            port: PORT,
            token: ApiToken::parse(TOKEN)?,
            shutdown: shutdown.clone(),
            tasks: tasks.clone(),
            settings: Arc::new(settings),
            activator: Mutex::new(None),
        };
        Ok(Self {
            router: router(context),
            shutdown,
            tasks,
            daemon,
            index,
            store,
            root,
        })
    }

    pub async fn send(&self, request: Request<Body>) -> TestResult<Response<Body>> {
        Ok(self.router.clone().oneshot(request).await?)
    }

    /// `GET uri` with the API token.
    pub async fn get(&self, uri: &str) -> TestResult<Response<Body>> {
        self.send(request("GET", uri, &api())?).await
    }

    /// `method uri` with the API token and this JSON body.
    pub async fn send_json(
        &self,
        method: &str,
        uri: &str,
        body: &serde_json::Value,
    ) -> TestResult<Response<Body>> {
        self.send(with_body(method, uri, &api_json(), body.to_string())?)
            .await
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

    // -----------------------------------------------------------------------------------------
    // Folders and vaults

    /// The temporary root holding the state folder and the vault folders.
    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn state_dir(&self) -> &Path {
        &self.daemon.state_dir
    }

    /// Creates `<root>/<rel>` (and its parents) and returns it.
    pub fn folder(&self, rel: &str) -> TestResult<PathBuf> {
        let path = self.root.path().join(rel);
        std::fs::create_dir_all(&path)?;
        Ok(path)
    }

    /// Creates `<root>/<id>` and registers it as vault `id` with the daemon's remote.
    pub fn vault(&self, id: &str) -> TestResult<PathBuf> {
        let path = self.folder(id)?;
        self.register(id, &path, &daemon_remote())?;
        Ok(path)
    }

    /// Registers `path` (normalized as `meari vault add` stores it) as vault `id`.
    pub fn register(&self, id: &str, path: &Path, remote: &RemoteIdentity) -> TestResult {
        self.index.register_vault(id, &normalized(path)?, remote)?;
        Ok(())
    }

    /// One round of vault `id` with the daemon's device name, remote, and transfer permits.
    pub async fn sync(&self, id: &str) -> TestResult<SyncReport> {
        Ok(self.sync_controlled(id, &self.control()).await?)
    }

    /// One round of vault `id` under `control`.
    pub async fn sync_controlled(
        &self,
        id: &str,
        control: &RoundControl,
    ) -> Result<SyncReport, EngineError> {
        let options = SyncOptions {
            device_name: DEVICE.to_owned(),
            remote: daemon_remote(),
            safety_limits: unlimited(),
            accept_token: None,
        };
        self.daemon
            .engine
            .sync_once_with(id, &options, control)
            .await
    }

    /// Round controls sharing the daemon's transfer permits.
    pub fn control(&self) -> RoundControl {
        RoundControl {
            transfers: self.daemon.transfers.clone(),
            ..RoundControl::default()
        }
    }

    // -----------------------------------------------------------------------------------------
    // The state database

    /// Writes these entries into vault `id`'s Base (the local index).
    pub fn upsert(&self, id: &str, entries: Vec<EntryRecord>) -> TestResult {
        let mutations: Vec<_> = entries.into_iter().map(IndexMutation::Upsert).collect();
        self.index.apply_batch(id, &mutations, None)?;
        Ok(())
    }

    /// Records a round of vault `id` that stopped for approval of `token`; returns the vault's
    /// open hold issue (a new one when `token` differs from the open hold's).
    pub fn hold(&self, id: &str, token: &str) -> TestResult<i64> {
        self.index.record_round(
            id,
            &RoundRecord::NeedsApproval {
                at_ms: now_ms()?,
                token: token.to_owned(),
                target_path: "project/build_out".to_owned(),
                detail: format!("mass create held ({token})"),
                excludable: false,
            },
        )?;
        self.newest_open(id, IssueKind::MassChangeHold)
    }

    /// Records a completed round of vault `id` that made a conflict copy at `copy_path`;
    /// returns the new conflict issue. A completed round also closes an open hold.
    pub fn conflict(&self, id: &str, copy_path: &str) -> TestResult<i64> {
        self.index.record_round(
            id,
            &RoundRecord::Completed {
                at_ms: now_ms()?,
                conflict_copies: vec![ConflictCopyRecord {
                    copy_path: copy_path.to_owned(),
                    detail: format!("conflict copy {copy_path}"),
                }],
                trash: None,
                blocked: None,
            },
        )?;
        self.newest_open(id, IssueKind::Conflict)
    }

    /// Records a daemon round of vault `id` whose trash is over the limit; returns the vault's
    /// open trash threshold issue.
    pub fn trash_issue(&self, id: &str) -> TestResult<i64> {
        self.index.record_round(
            id,
            &RoundRecord::Completed {
                at_ms: now_ms()?,
                conflict_copies: Vec::new(),
                trash: Some(TrashCheck {
                    over_limit: true,
                    detail: "trash holds 1001 entries, 5 bytes; the limit is 1000 entries or 1073741824 bytes"
                        .to_owned(),
                }),
                blocked: None,
            },
        )?;
        self.newest_open(id, IssueKind::TrashThreshold)
    }

    fn newest_open(&self, id: &str, kind: IssueKind) -> TestResult<i64> {
        self.index
            .list_issues(false)?
            .into_iter()
            .find(|issue| issue.vault_id == id && issue.kind == kind)
            .map(|issue| issue.issue_id)
            .ok_or_else(|| format!("no open {kind:?} issue in {id}").into())
    }

    // -----------------------------------------------------------------------------------------
    // The remote, written and read past the gates

    /// Stores `manifest` as vault `id`'s remote manifest.
    pub async fn put_manifest(&self, id: &str, manifest: &VaultManifest) -> TestResult {
        let bytes = EnvelopeManifestCodec::default().encode(manifest)?;
        self.put_raw(&manifest_object_key(id), bytes).await
    }

    /// Stores `bytes` under `key` unconditionally.
    pub async fn put_raw(&self, key: &str, bytes: Vec<u8>) -> TestResult {
        let len = u64::try_from(bytes.len())?;
        self.store
            .inner
            .put_stream(
                key,
                Box::pin(Cursor::new(bytes)),
                len,
                WriteCondition::Unconditional,
            )
            .await?;
        Ok(())
    }

    /// Vault `id`'s remote manifest, or `None` when there is none.
    pub async fn manifest(&self, id: &str) -> TestResult<Option<VaultManifest>> {
        let (_, mut stream) = match self.store.inner.get_stream(&manifest_object_key(id)).await {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok(Some(EnvelopeManifestCodec::default().decode(&bytes)?))
    }

    /// Stores `bytes` as a blob; returns its BLAKE3 hash.
    pub async fn put_blob(&self, bytes: &[u8]) -> TestResult<TaggedHash> {
        let hash = Blake3Hasher::default()
            .hash_stream(&mut Cursor::new(bytes.to_vec()))
            .await?
            .hash;
        self.put_raw(&blob_object_key(&hash), bytes.to_vec())
            .await?;
        Ok(hash)
    }
}

/// A router started in setup-only mode (`daemon == None`) with a one-shot activation receiver.
pub struct SetupWeb {
    pub router: Router,
    pub shutdown: CancellationToken,
    pub tasks: TaskTracker,
    pub index: Arc<SqliteStateIndex>,
    pub store: Arc<GateStore>,
    pub state_dir: PathBuf,
    pub activated: Mutex<Option<oneshot::Receiver<Arc<DaemonContext>>>>,
    _root: tempfile::TempDir,
}

impl SetupWeb {
    pub fn start() -> TestResult<Self> {
        Self::start_with_env(HashMap::new(), false)
    }

    pub fn start_with_env(
        vars: HashMap<String, OsString>,
        echo_secrets_in_error: bool,
    ) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let state_dir = root.path().join("state");
        std::fs::create_dir(&state_dir)?;
        let database = state_dir.join("state.db");
        let index = Arc::new(SqliteStateIndex::open(&database)?);
        let store = Arc::new(GateStore::new());
        let shutdown = CancellationToken::new();
        let tasks = TaskTracker::new();
        let (tx, rx) = oneshot::channel();
        let mut settings = TestSettingsHost::new(Arc::clone(&store), vars);
        if echo_secrets_in_error {
            settings = settings.echoing_secrets();
        }
        let context = WebContext {
            daemon: Mutex::new(None),
            state_dir: state_dir.clone(),
            index: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn StateIndex>,
            inbox: Arc::<SqliteStateIndex>::clone(&index) as Arc<dyn IssueInbox>,
            port: PORT,
            token: ApiToken::parse(TOKEN)?,
            shutdown: shutdown.clone(),
            tasks: tasks.clone(),
            settings: Arc::new(settings),
            activator: Mutex::new(Some(DaemonActivator {
                config: RuntimeConfig::default(),
                safety_limits: SafetyThresholds::default(),
                sender: tx,
            })),
        };
        Ok(Self {
            router: router(context),
            shutdown,
            tasks,
            index,
            store,
            state_dir,
            activated: Mutex::new(Some(rx)),
            _root: root,
        })
    }

    pub async fn send(&self, request: Request<Body>) -> TestResult<Response<Body>> {
        Ok(self.router.clone().oneshot(request).await?)
    }

    pub async fn get(&self, uri: &str) -> TestResult<Response<Body>> {
        self.send(request("GET", uri, &api())?).await
    }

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

    /// Logs in with a fresh code while in setup-only mode; verifies `303 /settings`.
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
        if header_value(response.headers(), "location") != Some("/settings") {
            return Err(format!(
                "setup login did not redirect to /settings: {:?}",
                header_value(response.headers(), "location")
            )
            .into());
        }
        session_id(response.headers()).ok_or_else(|| "missing session cookie value".into())
    }

    /// Receives the activated `DaemonContext` sent by `POST /settings`.
    pub async fn receive_activated(&self) -> TestResult<Arc<DaemonContext>> {
        let rx = self
            .activated
            .lock()
            .map_err(|_| "activated lock poisoned")?
            .take()
            .ok_or("activator receiver already taken")?;
        Ok(tokio::time::timeout(WAIT, rx).await??)
    }

    /// Stores raw bytes directly into the underlying in-memory store (bypassing gates).
    pub async fn put_raw(&self, key: &str, bytes: Vec<u8>) -> TestResult {
        let length = u64::try_from(bytes.len())?;
        let stream: ByteStream = Box::pin(Cursor::new(bytes));
        self.store
            .inner
            .put_stream(key, stream, length, WriteCondition::Unconditional)
            .await?;
        Ok(())
    }
}

/// File watching that is set up and never reports a change: it keeps the change sender alive,
/// so a running vault loop counts as watched and never falls back to frequent safety scans.
struct QuietEvents;

impl EventSource for QuietEvents {
    fn watch(
        &self,
        _vault_id: &str,
        _root: &Path,
        changes: ChangeSender,
    ) -> Result<Watching, WatchError> {
        Ok(Watching::new(changes))
    }
}

fn unlimited() -> SafetyThresholds {
    SafetyThresholds {
        max_batch_create_count: usize::MAX,
        max_batch_upload_bytes: u64::MAX,
        max_batch_delete_count: usize::MAX,
    }
}

pub fn now_ms() -> TestResult<i64> {
    Ok(i64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
    )?)
}

/// `path` canonicalized without the Windows extended-length prefix, as `meari vault add` and
/// `POST /api/v1/vaults` store it.
pub fn normalized(path: &Path) -> TestResult<String> {
    let canonical = std::fs::canonicalize(path)?;
    let text = canonical.to_str().ok_or("non-UTF-8 path")?;
    Ok(match text.strip_prefix(r"\\?\UNC\") {
        Some(rest) => format!(r"\\{rest}"),
        None => text.strip_prefix(r"\\?\").unwrap_or(text).to_owned(),
    })
}

/// A BLAKE3-tagged hash whose 32 digest bytes are all `byte`.
pub fn hash_of(byte: u8) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, vec![byte; 32])
}

/// A synced file of the Base whose hash digest is all `byte`.
pub fn file(parent: &str, name: &str, byte: u8, size: u64, mtime_ns: i64) -> EntryRecord {
    EntryRecord {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: false,
        base_hash: Some(hash_of(byte)),
        local_hash: Some(hash_of(byte)),
        size,
        mtime_ns,
        status: SyncStatus::Synced,
    }
}

/// A synced folder of the Base.
pub fn folder(parent: &str, name: &str, mtime_ns: i64) -> EntryRecord {
    EntryRecord {
        parent_dir: parent.to_owned(),
        name: name.to_owned(),
        is_dir: true,
        base_hash: None,
        local_hash: None,
        size: 0,
        mtime_ns,
        status: SyncStatus::Synced,
    }
}

/// A trash item of a manifest.
pub fn trashed(
    parent: &str,
    name: &str,
    hash: &TaggedHash,
    size: u64,
    deleted_at_ms: i64,
) -> TrashEntry {
    TrashEntry {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        blob_hash: hash.clone(),
        size,
        deleted_at_ms,
    }
}

/// A manifest with no entries and this trash.
pub fn trash_manifest(trash: Vec<TrashEntry>) -> VaultManifest {
    VaultManifest {
        updated_at_ms: 1,
        writer_device: "pc-z".to_owned(),
        entries: Vec::new(),
        trash,
    }
}

// ---------------------------------------------------------------------------------------------
// Requests and responses

/// A request with exactly these headers (repeated names are sent as separate headers).
pub fn request<V: AsRef<str>>(
    method: &str,
    uri: &str,
    headers: &[(&str, V)],
) -> TestResult<Request<Body>> {
    with_body(method, uri, headers, Body::empty())
}

/// A request with these headers and this body.
pub fn with_body<V: AsRef<str>>(
    method: &str,
    uri: &str,
    headers: &[(&str, V)],
    body: impl Into<Body>,
) -> TestResult<Request<Body>> {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, value.as_ref());
    }
    Ok(builder.body(body.into())?)
}

/// `Host` and the API token.
pub fn api() -> Vec<(&'static str, &'static str)> {
    vec![("host", HOST), (TOKEN_HEADER, TOKEN)]
}

/// `Host`, the API token, and a JSON content type.
pub fn api_json() -> Vec<(&'static str, &'static str)> {
    let mut headers = api();
    headers.push(("content-type", "application/json"));
    headers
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

pub async fn json<T: DeserializeOwned>(response: Response<Body>) -> TestResult<T> {
    Ok(serde_json::from_slice(&bytes(response).await?)?)
}

/// The `ApiError` body of a JSON API error response.
pub async fn api_error(response: Response<Body>) -> TestResult<ApiError> {
    json(response).await
}

/// The body of a response that must have `status`.
pub async fn expect_json<T: DeserializeOwned>(
    response: Response<Body>,
    status: StatusCode,
) -> TestResult<T> {
    let actual = response.status();
    let body = text(response).await?;
    if actual != status {
        return Err(format!("expected {status}, got {actual}: {body}").into());
    }
    Ok(serde_json::from_str(&body)?)
}

/// The `ApiError` of a response that must have `status` and `code`.
pub async fn expect_error(
    response: Response<Body>,
    status: StatusCode,
    code: ApiErrorCode,
) -> TestResult<ApiError> {
    let error: ApiError = expect_json(response, status).await?;
    if error.error != code {
        return Err(format!("expected {code:?}, got {error:?}").into());
    }
    Ok(error)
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

/// Waits (real time, at most `WAIT`) until `ready` holds.
pub async fn eventually(what: &str, mut ready: impl FnMut() -> bool) -> TestResult {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !ready() {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting until {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Real loopback requests

/// A listener on `127.0.0.1` with a port the OS chose.
pub async fn listen() -> TestResult<(TcpListener, SocketAddr)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let address = listener.local_addr()?;
    Ok((listener, address))
}

/// The status and body of a raw HTTP/1.1 response.
pub struct RawResponse {
    pub status: u16,
    pub body: String,
}

/// Sends one request on a new keep-alive connection, reads the response up to its
/// `Content-Length` as ordinary clients do, and then drops the connection.
/// The router checks `Host` against `PORT`, not the listener's port, so `HOST` is sent.
///
/// It does not send `Connection: close` and read to the end: on Windows the server then resets
/// the connection right after the response (seen with and without shutdown, M4-c), which turns
/// a complete answer into a read error.
pub async fn raw(
    address: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> TestResult<RawResponse> {
    let mut stream = TcpStream::connect(address).await?;
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        write!(request, "{name}: {value}\r\n")?;
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream.write_all(request.as_bytes()).await?;

    let mut received = Vec::new();
    let mut buffer = [0_u8; 8192];
    loop {
        let text = String::from_utf8_lossy(&received);
        if let Some((head, rest)) = text.split_once("\r\n\r\n") {
            let length = content_length(head)?;
            if rest.len() >= length {
                let status = head
                    .split(' ')
                    .nth(1)
                    .ok_or("response without a status")?
                    .parse()?;
                let body = rest.get(..length).ok_or("response body cut short")?;
                return Ok(RawResponse {
                    status,
                    body: body.to_owned(),
                });
            }
        }
        let read = stream.read(&mut buffer).await?;
        if read == 0 {
            return Err(format!("connection closed before a full response: {text}").into());
        }
        received.extend_from_slice(buffer.get(..read).ok_or("read past the buffer")?);
    }
}

fn content_length(head: &str) -> TestResult<usize> {
    let line = head
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim())
        })
        .ok_or("response without a Content-Length")?;
    Ok(line.parse()?)
}

// ---------------------------------------------------------------------------------------------
// Screens (M4-d): pages, attributes, and the encodings the screen contract fixes

/// The status, `content-type`, and body of a screen request with session `id`.
pub struct Page {
    pub status: StatusCode,
    pub content_type: String,
    pub html: String,
}

impl Web {
    /// `GET uri` as a page request with session `id`.
    pub async fn page(&self, id: &str, uri: &str) -> TestResult<Page> {
        self.screen(request("GET", uri, &session(id))?).await
    }

    /// `GET uri` as an HTMX request with session `id`.
    pub async fn fragment(&self, id: &str, uri: &str) -> TestResult<Page> {
        let mut headers = session(id);
        headers.push(("hx-request", "true".to_owned()));
        self.screen(request("GET", uri, &headers)?).await
    }

    /// A screen write: `POST uri` with every header a write needs and this form body.
    pub async fn submit(&self, id: &str, uri: &str, form: &[(&str, &str)]) -> TestResult<Page> {
        let mut headers = write(id);
        headers.push((
            "content-type",
            "application/x-www-form-urlencoded".to_owned(),
        ));
        self.screen(with_body("POST", uri, &headers, form_body(form))?)
            .await
    }

    async fn screen(&self, request: Request<Body>) -> TestResult<Page> {
        let response = self.send(request).await?;
        let status = response.status();
        let content_type = header_value(response.headers(), "content-type")
            .unwrap_or_default()
            .to_owned();
        Ok(Page {
            status,
            content_type,
            html: text(response).await?,
        })
    }
}

/// Reads a screen response into a [`Page`].
pub async fn read_page(response: Response<Body>) -> TestResult<Page> {
    let status = response.status();
    let content_type = header_value(response.headers(), "content-type")
        .unwrap_or_default()
        .to_owned();
    Ok(Page {
        status,
        content_type,
        html: text(response).await?,
    })
}

impl Page {
    /// Whether this is a whole page rather than a fragment.
    pub fn is_document(&self) -> bool {
        self.html
            .trim_start()
            .to_ascii_lowercase()
            .starts_with("<!doctype html>")
    }
}

/// Percent-encodes every byte but the RFC 3986 unreserved characters (`A-Z a-z 0-9 - . _ ~`),
/// with upper-case hex: the screen contract's encoding of query values and item tokens.
pub fn pct(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.extend(format!("%{byte:02X}").chars());
        }
    }
    encoded
}

/// An `application/x-www-form-urlencoded` body (every value `pct`-encoded, which form decoders
/// accept).
pub fn form_body(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(name, value)| format!("{}={}", pct(name), pct(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// The item token of a trash entry: `<deleted_at_ms>:<pct(parent)>:<pct(name)>`.
pub fn item_token(parent: &str, name: &str, deleted_at_ms: i64) -> String {
    format!("{deleted_at_ms}:{}:{}", pct(parent), pct(name))
}

/// Decodes the HTML character references askama writes (`&amp;`, `&lt;`, `&gt;`, `&quot;`,
/// `&apos;`, and numeric ones).
pub fn html_unescape(text: &str) -> String {
    let mut decoded = String::new();
    let mut rest = text;
    while let Some(start) = rest.find('&') {
        let (before, from_amp) = rest.split_at(start);
        decoded.push_str(before);
        let Some(end) = from_amp.find(';') else {
            decoded.push_str(from_amp);
            return decoded;
        };
        let entity = from_amp.get(1..end).unwrap_or_default();
        let character = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => entity
                .strip_prefix("#x")
                .or_else(|| entity.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| entity.strip_prefix('#').and_then(|dec| dec.parse().ok()))
                .and_then(char::from_u32),
        };
        if let Some(character) = character {
            decoded.push(character);
            rest = from_amp.get(end + 1..).unwrap_or_default();
        } else {
            decoded.push('&');
            rest = from_amp.get(1..).unwrap_or_default();
        }
    }
    decoded.push_str(rest);
    decoded
}

/// The unescaped values of every `attribute="…"` in `html`, in order, then of every
/// `attribute='…'`.
pub fn attribute_values(html: &str, attribute: &str) -> Vec<String> {
    let mut values = Vec::new();
    for quote in ['"', '\''] {
        let marker = format!(" {attribute}={quote}");
        let mut rest = html;
        while let Some(start) = rest.find(&marker) {
            let after = rest.get(start + marker.len()..).unwrap_or_default();
            let Some(end) = after.find(quote) else {
                break;
            };
            values.push(html_unescape(after.get(..end).unwrap_or_default()));
            rest = after.get(end..).unwrap_or_default();
        }
    }
    values
}

/// Every start tag (`<…>`) that contains `needle`, in order.
pub fn tags_with<'a>(html: &'a str, needle: &str) -> Vec<&'a str> {
    let mut tags = Vec::new();
    let mut rest = html;
    while let Some(start) = rest.find('<') {
        let after = rest.get(start..).unwrap_or_default();
        let Some(end) = after.find('>') else {
            break;
        };
        let tag = after.get(..=end).unwrap_or_default();
        if tag.contains(needle) {
            tags.push(tag);
        }
        rest = after.get(end + 1..).unwrap_or_default();
    }
    tags
}

/// The unescaped `value` of every tag with `name="<name>"`, in order.
pub fn input_values(html: &str, name: &str) -> Vec<String> {
    tags_with(html, &format!(" name=\"{name}\""))
        .into_iter()
        .flat_map(|tag| attribute_values(tag, "value"))
        .collect()
}

/// Every attribute name in every tag of `html`, lower-cased, in order.
pub fn attribute_names(html: &str) -> Vec<String> {
    let mut names = Vec::new();
    for tag in tags_with(html, "") {
        let mut quote = None;
        let mut name = String::new();
        for character in tag.chars() {
            if let Some(open) = quote {
                if character == open {
                    quote = None;
                }
                continue;
            }
            match character {
                '"' | '\'' => quote = Some(character),
                '=' => {
                    if !name.is_empty() {
                        names.push(name.to_ascii_lowercase());
                    }
                    name.clear();
                }
                other if other.is_ascii_alphanumeric() || "-_:.@".contains(other) => {
                    name.push(other);
                }
                _ => name.clear(),
            }
        }
    }
    names
}

fn ensure(holds: bool, what: impl FnOnce() -> String) -> TestResult {
    if holds { Ok(()) } else { Err(what().into()) }
}

/// Markup no screen may carry (frontend §3④, §9②): style elements and attributes, `<base>`,
/// `javascript:` addresses, event handlers, and the HTMX attributes that take JSON or eval
/// (`hx-on…`, `hx-vals`, `hx-headers`, `hx-vars`, `hx-request`, with or without `data-`).
pub fn check_markup(what: &str, html: &str) -> TestResult {
    let lower = html.to_ascii_lowercase();
    for bad in ["<style", "<base", "javascript:"] {
        ensure(!lower.contains(bad), || format!("{what}: contains {bad}"))?;
    }
    for name in attribute_names(html) {
        let bare = name.strip_prefix("data-").unwrap_or(&name);
        let forbidden = bare == "style"
            || bare.starts_with("on")
            || bare.starts_with("hx-on")
            || matches!(bare, "hx-vals" | "hx-headers" | "hx-vars" | "hx-request");
        ensure(!forbidden, || format!("{what}: attribute {name}"))?;
    }
    Ok(())
}

/// The frame every session page carries (docs/plans/M4.md "M4-d 설계"): a whole document with
/// `Meari` in its title, the HTMX config, the HTMX script and the stylesheet from `/assets` (and
/// no other script), exactly one `#messages` slot, the navigation links (`/`, `/inbox`, `/vaults`,
/// `/remote-vaults`), the logout button, and
/// none of the markup `check_markup` refuses.
pub fn check_frame(what: &str, page: &Page) -> TestResult {
    let html = &page.html;
    ensure(page.is_document(), || format!("{what}: not a whole page"))?;
    ensure(page.content_type.starts_with("text/html"), || {
        format!("{what}: content type {}", page.content_type)
    })?;
    let title = section(html, "<title>", "</title>").unwrap_or_default();
    ensure(title.contains("Meari"), || {
        format!("{what}: title {title:?}")
    })?;
    ensure(tags_with(html, " name=\"htmx-config\"").len() == 1, || {
        format!("{what}: one htmx-config meta")
    })?;
    let mut rest = html.as_str();
    let mut scripts = 0;
    while let Some(start) = rest.find("<script") {
        let after = rest.get(start..).unwrap_or_default();
        let end = after
            .find('>')
            .ok_or_else(|| format!("{what}: open script tag"))?;
        let tag = after.get(..=end).unwrap_or_default();
        ensure(
            attribute_values(tag, "src") == ["/assets/htmx.min.js"],
            || format!("{what}: script {tag}"),
        )?;
        let body = after.get(end + 1..).unwrap_or_default();
        ensure(body.starts_with("</script>"), || {
            format!("{what}: script with content")
        })?;
        scripts += 1;
        rest = body;
    }
    ensure(scripts == 1, || {
        format!("{what}: {scripts} script elements")
    })?;
    let stylesheet = tags_with(html, "<link").into_iter().any(|tag| {
        attribute_values(tag, "rel") == ["stylesheet"]
            && attribute_values(tag, "href") == ["/assets/meari.css"]
    });
    ensure(stylesheet, || format!("{what}: no stylesheet link"))?;
    let slots = html.matches("id=\"messages\"").count();
    ensure(slots == 1, || format!("{what}: {slots} #messages slots"))?;
    let posts = attribute_values(html, "hx-post");
    ensure(posts.iter().any(|post| post == "/logout"), || {
        format!("{what}: no logout button")
    })?;
    let links = attribute_values(html, "href");
    // M6-b-02 added `/remote-vaults` to the navigation.
    for target in ["/", "/inbox", "/vaults", "/remote-vaults"] {
        ensure(links.iter().any(|link| link == target), || {
            format!("{what}: no link to {target}")
        })?;
    }
    check_markup(what, html)
}

/// A fragment (an HTMX answer): HTML without `<!doctype`, `<html`, or `<title>`, and none of the
/// markup `check_markup` refuses.
pub fn check_fragment(what: &str, page: &Page) -> TestResult {
    let lower = page.html.to_ascii_lowercase();
    ensure(!page.is_document() && !lower.contains("<html"), || {
        format!("{what}: a whole page, not a fragment")
    })?;
    ensure(!lower.contains("<title"), || {
        format!("{what}: a fragment with a title")
    })?;
    ensure(page.content_type.starts_with("text/html"), || {
        format!("{what}: content type {}", page.content_type)
    })?;
    ensure(!page.html.trim().is_empty(), || format!("{what}: empty"))?;
    check_markup(what, &page.html)
}

/// The part of `html` from the first `start` to the next `end` after it (both included).
pub fn section<'a>(html: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = html.find(start)?;
    let after = html.get(from..)?;
    let to = after.find(end)? + end.len();
    after.get(..to)
}

/// The element that opens with `id="<id>"`, up to the end of its table row.
pub fn row<'a>(html: &'a str, id: &str) -> Option<&'a str> {
    let marker = format!("id=\"{id}\"");
    let from = html.find(&marker)?;
    let start = html.get(..from)?.rfind('<')?;
    let after = html.get(start..)?;
    let to = after.find("</tr>")? + "</tr>".len();
    after.get(..to)
}

// ---------------------------------------------------------------------------------------------
// The gated store

/// A point of the store's traffic that can be held or failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Point {
    /// Blob `HEAD`: the blob check of a restore (uploads stopped checking first in M5).
    BlobHead,
    /// Blob `GET`: a download.
    BlobGet,
    /// Blob `PUT`: an upload.
    BlobPut,
    /// Manifest `GET`: the read of a round, a trash listing, or a restore.
    ManifestGet,
    /// Manifest `PUT`: a commit.
    ManifestPut,
    /// Any `list`: the remote vault listing (M6) or a GC run.
    List,
}

/// How a failed point fails.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// A storage error the client may retry (`503`).
    Transient,
    /// The remote refused the credentials (`500`).
    Unauthorized,
}

struct Gate {
    closed: watch::Sender<bool>,
    waiting: AtomicUsize,
    reached: AtomicUsize,
    failure: Mutex<Option<Failure>>,
}

impl Gate {
    fn new() -> Self {
        Self {
            closed: watch::Sender::new(false),
            waiting: AtomicUsize::new(0),
            reached: AtomicUsize::new(0),
            failure: Mutex::new(None),
        }
    }
}

/// Counts a request as waiting until it passes the gate or is dropped.
struct Waiting<'a>(&'a AtomicUsize);

impl<'a> Waiting<'a> {
    fn new(count: &'a AtomicUsize) -> Self {
        count.fetch_add(1, Ordering::SeqCst);
        Self(count)
    }
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// An in-memory store whose blob and manifest requests can be held until released, or failed.
pub struct GateStore {
    inner: InMemoryObjectStore,
    blob_head: Gate,
    blob_get: Gate,
    blob_put: Gate,
    manifest_get: Gate,
    manifest_put: Gate,
    list: Gate,
}

impl GateStore {
    fn new() -> Self {
        Self {
            inner: InMemoryObjectStore::new(),
            blob_head: Gate::new(),
            blob_get: Gate::new(),
            blob_put: Gate::new(),
            manifest_get: Gate::new(),
            manifest_put: Gate::new(),
            list: Gate::new(),
        }
    }

    /// Requests that reach `point` from now on wait until `release`.
    pub fn hold(&self, point: Point) {
        self.gate(point).closed.send_replace(true);
    }

    /// Lets the waiting requests at `point` through, and later ones too.
    pub fn release(&self, point: Point) {
        self.gate(point).closed.send_replace(false);
    }

    /// Requests that reach `point` from now on fail this way; `None` stops failing.
    pub fn fail(&self, point: Point, failure: Option<Failure>) -> TestResult {
        *self
            .gate(point)
            .failure
            .lock()
            .map_err(|_| "gate lock poisoned")? = failure;
        Ok(())
    }

    /// Requests waiting at `point` right now.
    pub fn waiting(&self, point: Point) -> usize {
        self.gate(point).waiting.load(Ordering::SeqCst)
    }

    /// Requests that ever reached `point`, held, failed, or passed.
    pub fn reached(&self, point: Point) -> usize {
        self.gate(point).reached.load(Ordering::SeqCst)
    }

    /// Waits (real time, at most `WAIT`) until `count` requests wait at `point`.
    pub async fn wait_for(&self, point: Point, count: usize) -> TestResult {
        eventually(&format!("{count} requests wait at {point:?}"), || {
            self.waiting(point) == count
        })
        .await
    }

    fn gate(&self, point: Point) -> &Gate {
        match point {
            Point::BlobHead => &self.blob_head,
            Point::BlobGet => &self.blob_get,
            Point::BlobPut => &self.blob_put,
            Point::ManifestGet => &self.manifest_get,
            Point::ManifestPut => &self.manifest_put,
            Point::List => &self.list,
        }
    }

    async fn pass(&self, point: Option<Point>) -> Result<(), StorageError> {
        let Some(point) = point else {
            return Ok(());
        };
        let gate = self.gate(point);
        gate.reached.fetch_add(1, Ordering::SeqCst);
        let failure = *gate
            .failure
            .lock()
            .map_err(|_| StorageError::Other("gate lock poisoned".to_owned()))?;
        match failure {
            Some(Failure::Transient) => {
                return Err(StorageError::Other("injected storage failure".to_owned()));
            }
            Some(Failure::Unauthorized) => {
                return Err(StorageError::Unauthorized(
                    "injected credential failure".to_owned(),
                ));
            }
            None => {}
        }
        let mut closed = gate.closed.subscribe();
        if *closed.borrow_and_update() {
            let _waiting = Waiting::new(&gate.waiting);
            closed
                .wait_for(|closed| !*closed)
                .await
                .map_err(|error| StorageError::Other(error.to_string()))?;
        }
        Ok(())
    }
}

fn is_blob(key: &str) -> bool {
    key.starts_with("blobs/")
}

fn is_manifest(key: &str) -> bool {
    key.starts_with("vaults/") && key.ends_with("/manifest")
}

#[async_trait]
impl ObjectStore for GateStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.pass(is_blob(key).then_some(Point::BlobHead)).await?;
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        let point = if is_blob(key) {
            Some(Point::BlobGet)
        } else {
            is_manifest(key).then_some(Point::ManifestGet)
        };
        self.pass(point).await?;
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        let point = if is_blob(key) {
            Some(Point::BlobPut)
        } else {
            is_manifest(key).then_some(Point::ManifestPut)
        };
        self.pass(point).await?;
        self.inner
            .put_stream(key, body, content_len, condition)
            .await
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.pass(Some(Point::List)).await?;
        self.inner.list(prefix).await
    }
}
