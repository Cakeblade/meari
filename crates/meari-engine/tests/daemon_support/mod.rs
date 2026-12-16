//! Shared setup for the daemon runtime tests, which run on paused time: one vault loop on a test
//! device or a whole daemon, a fake watcher the test feeds by hand, and store and index wrappers
//! that count or fail calls.

use std::collections::BTreeSet;
use std::io::{self, Cursor};
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::index::{
    InboxIssue, IndexError, IndexMutation, IssueInbox as _, IssueKind, RemoteIdentity, RoundRecord,
    SearchQuery, StateIndex, VaultRecord,
};
use meari_core::model::{
    EntryKey, EntryRecord, TaggedHash, join_rel_path, manifest_object_key, split_rel_path,
};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ManifestCodec as _, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use meari_engine::daemon::runtime::{
    DaemonContext, DaemonError, PollRequests, RuntimeConfig, SyncRequests, VaultExit,
    VaultFilterCache, VaultRemovals, run_daemon, run_vault,
};
use meari_engine::daemon::watch::{ChangeSender, EventSource, WatchError, Watching};
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::{SyncEngine, TransferLimits};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::round_support::{
    Device, TestResult, VAULT, remote_identity, remote_manifest, unlimited,
};

pub fn secs(value: u64) -> Duration {
    Duration::from_secs(value)
}

/// Default timings, except that taking a lock gives up after 50 ms of real time.
pub fn test_config() -> RuntimeConfig {
    RuntimeConfig {
        lock_wait: Duration::from_millis(50),
        ..RuntimeConfig::default()
    }
}

/// `test_config` with polls pushed out of the way (one hour).
pub fn quiet_polls() -> RuntimeConfig {
    let mut config = test_config();
    config.schedule.poll_interval = secs(3600);
    config
}

/// Polls `check` every 100 ms of (paused) time until it holds, for at most `limit`.
pub async fn eventually(
    what: &str,
    limit: Duration,
    mut check: impl AsyncFnMut() -> TestResult<bool>,
) -> TestResult {
    let deadline = tokio::time::Instant::now() + limit;
    loop {
        if check().await? {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("{what}: not within {limit:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

pub fn names(paths: &[&str]) -> BTreeSet<String> {
    paths.iter().map(|path| (*path).to_owned()).collect()
}

pub const FILES: [&str; 5] = ["f1.txt", "f2.txt", "f3.txt", "f4.txt", "f5.txt"];

pub fn memory() -> Arc<dyn ObjectStore> {
    Arc::new(InMemoryObjectStore::new())
}

/// Holds deletions of more than two entries.
pub fn delete_limit() -> SafetyThresholds {
    SafetyThresholds {
        max_batch_delete_count: 2,
        ..unlimited()
    }
}

/// Relative paths of the files in `vault_id`'s remote manifest.
pub async fn remote_files_in(
    store: &dyn ObjectStore,
    vault_id: &str,
) -> TestResult<BTreeSet<String>> {
    let (_, mut stream) = match store.get_stream(&manifest_object_key(vault_id)).await {
        Ok(object) => object,
        Err(StorageError::NotFound) => return Ok(BTreeSet::new()),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    let manifest = EnvelopeManifestCodec::default().decode(&bytes)?;
    Ok(manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| join_rel_path(&entry.parent_dir, &entry.name))
        .collect())
}

/// Relative paths of the files in the remote manifest.
pub async fn remote_files(store: &dyn ObjectStore) -> TestResult<BTreeSet<String>> {
    Ok(remote_manifest(store)
        .await?
        .map(|(_, manifest)| {
            manifest
                .entries
                .iter()
                .filter(|entry| !entry.is_dir)
                .map(|entry| join_rel_path(&entry.parent_dir, &entry.name))
                .collect()
        })
        .unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// Fake watcher

/// An event source the test drives: it keeps the sender of the latest watch.
#[derive(Default)]
pub struct FakeEvents {
    current: Mutex<Option<ChangeSender>>,
    failing: AtomicBool,
    calls: AtomicUsize,
}

impl FakeEvents {
    /// A source whose watches fail until `set_failing(false)`.
    pub fn failing() -> Self {
        let events = Self::default();
        events.set_failing(true);
        events
    }

    pub fn set_failing(&self, failing: bool) {
        self.failing.store(failing, Ordering::SeqCst);
    }

    /// How many times the loop asked for a watch.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    /// Sends a change through the live watch.
    pub fn emit(&self, change: Option<EntryKey>) -> TestResult {
        let current = self.current.lock().map_err(|_| "fake watcher poisoned")?;
        let sender = current.as_ref().ok_or("no live watch")?;
        sender
            .send(change)
            .map_err(|_| "the loop dropped the watch")?;
        Ok(())
    }

    /// Reports a change of the file at `rel`.
    pub fn changed(&self, rel: &str) -> TestResult {
        self.emit(Some(split_rel_path(rel).ok_or("bad relative path")?))
    }

    /// Ends the live watch as the OS would; the loop's channel closes.
    pub fn lose(&self) -> TestResult {
        let lost = self
            .current
            .lock()
            .map_err(|_| "fake watcher poisoned")?
            .take();
        if lost.is_none() {
            return Err("no live watch to lose".into());
        }
        Ok(())
    }
}

impl EventSource for FakeEvents {
    fn watch(
        &self,
        _vault_id: &str,
        _root: &Path,
        changes: ChangeSender,
    ) -> Result<Watching, WatchError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.failing.load(Ordering::SeqCst) {
            return Err(WatchError("inotify watch limit reached".to_owned()));
        }
        *self
            .current
            .lock()
            .map_err(|_| WatchError("fake watcher poisoned".to_owned()))? = Some(changes);
        Ok(Watching::new(()))
    }
}

// ---------------------------------------------------------------------------------------------
// Store and index wrappers

fn is_manifest(key: &str) -> bool {
    key.starts_with("vaults/") && key.ends_with("/manifest")
}

/// Counts manifest reads and polls; can take the store down, make manifest reads or commits
/// hang, hold manifest reads or commits until released, stall a download, or panic once.
pub struct StoreProbe {
    inner: Arc<dyn ObjectStore>,
    down: AtomicBool,
    hang: AtomicBool,
    /// `true` holds manifest reads until it turns `false` again.
    read_gate: watch::Sender<bool>,
    hang_commits: AtomicBool,
    /// `true` holds manifest writes (commits) until it turns `false` again (M6).
    commit_gate: watch::Sender<bool>,
    /// Told when a commit waits at the closed commit gate (M6).
    commit_waiting: Notify,
    /// A key whose next download hands out `prefix` bytes and then stalls (M6).
    stalled_download: Mutex<Option<(String, usize)>>,
    /// Told when that download has handed out its prefix (M6).
    download_stalled: Arc<Notify>,
    panic_next_read: AtomicBool,
    manifest_gets: AtomicUsize,
    manifest_heads: AtomicUsize,
}

impl StoreProbe {
    pub fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            down: AtomicBool::new(false),
            hang: AtomicBool::new(false),
            read_gate: watch::Sender::new(false),
            hang_commits: AtomicBool::new(false),
            commit_gate: watch::Sender::new(false),
            commit_waiting: Notify::new(),
            stalled_download: Mutex::new(None),
            download_stalled: Arc::new(Notify::new()),
            panic_next_read: AtomicBool::new(false),
            manifest_gets: AtomicUsize::new(0),
            manifest_heads: AtomicUsize::new(0),
        }
    }

    /// While set, manifest writes (commits) never finish; a commit is never cancelled.
    pub fn set_hang_commits(&self, hang: bool) {
        self.hang_commits.store(hang, Ordering::SeqCst);
    }

    /// The next manifest read panics, taking its task down.
    pub fn panic_next_read(&self) {
        self.panic_next_read.store(true, Ordering::SeqCst);
    }

    /// While down, every call fails with a network error (a transient error for the daemon).
    pub fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    /// While set, manifest reads never finish (only cancellation ends them).
    pub fn set_hang(&self, hang: bool) {
        self.hang.store(hang, Ordering::SeqCst);
    }

    /// While closed, manifest reads wait; opening the gate lets them go on (M4).
    pub fn set_read_gate(&self, closed: bool) {
        self.read_gate.send_replace(closed);
    }

    /// While closed, commits wait before they reach the store; opening the gate lets them go on
    /// (M6). The engine does not cancel a commit, so a round waiting here cannot stop.
    pub fn set_commit_gate(&self, closed: bool) {
        self.commit_gate.send_replace(closed);
    }

    /// Waits until a commit waits at the closed commit gate.
    pub async fn commit_waiting(&self) {
        self.commit_waiting.notified().await;
    }

    /// The next download of `key` hands out `prefix` bytes and then never more (M6).
    pub fn stall_next_download(&self, key: &str, prefix: usize) -> TestResult {
        *self
            .stalled_download
            .lock()
            .map_err(|_| "store probe poisoned")? = Some((key.to_owned(), prefix));
        Ok(())
    }

    /// Waits until the stalled download has handed out its prefix.
    pub async fn download_stalled(&self) {
        self.download_stalled.notified().await;
    }

    fn take_stall(&self, key: &str) -> Result<Option<usize>, StorageError> {
        let mut stalled = self
            .stalled_download
            .lock()
            .map_err(|_| StorageError::Other("store probe poisoned".to_owned()))?;
        if stalled.as_ref().is_some_and(|(wanted, _)| wanted == key) {
            return Ok(stalled.take().map(|(_, prefix)| prefix));
        }
        Ok(None)
    }

    /// Manifest reads so far: one per round that got past the vault lock.
    pub fn manifest_gets(&self) -> usize {
        self.manifest_gets.load(Ordering::SeqCst)
    }

    /// Manifest `HEAD`s so far: the polls.
    pub fn manifest_heads(&self) -> usize {
        self.manifest_heads.load(Ordering::SeqCst)
    }

    fn check(&self) -> Result<(), StorageError> {
        if self.down.load(Ordering::SeqCst) {
            return Err(StorageError::TransientNetwork(
                "connection reset by the test".to_owned(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ObjectStore for StoreProbe {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        if is_manifest(key) {
            self.manifest_heads.fetch_add(1, Ordering::SeqCst);
        }
        self.check()?;
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        if let Some(prefix) = self.take_stall(key)? {
            let (meta, mut body) = self.inner.get_stream(key).await?;
            let mut bytes = vec![0; prefix];
            body.read_exact(&mut bytes)
                .await
                .map_err(|error| StorageError::Other(error.to_string()))?;
            let body = StalledBody {
                prefix: Cursor::new(bytes),
                stalled: Arc::clone(&self.download_stalled),
            };
            return Ok((meta, Box::pin(body)));
        }
        if is_manifest(key) {
            self.manifest_gets.fetch_add(1, Ordering::SeqCst);
            if self.panic_next_read.swap(false, Ordering::SeqCst) {
                std::panic::resume_unwind(Box::new("the test store panicked"));
            }
            if self.hang.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            let mut gate = self.read_gate.subscribe();
            if gate.wait_for(|closed| !closed).await.is_err() {
                return Err(StorageError::Other("the read gate is gone".to_owned()));
            }
        }
        self.check()?;
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if is_manifest(key) && self.hang_commits.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        if is_manifest(key) {
            let mut gate = self.commit_gate.subscribe();
            let closed = *gate.borrow_and_update();
            if closed {
                self.commit_waiting.notify_one();
            }
            if gate.wait_for(|closed| !closed).await.is_err() {
                return Err(StorageError::Other("the commit gate is gone".to_owned()));
            }
        }
        self.check()?;
        self.inner
            .put_stream(key, body, content_len, condition)
            .await
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.check()?;
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.check()?;
        self.inner.list(prefix).await
    }
}

/// A body that hands out its prefix and then waits forever, like a stalled connection.
struct StalledBody {
    prefix: Cursor<Vec<u8>>,
    stalled: Arc<Notify>,
}

impl AsyncRead for StalledBody {
    fn poll_read(
        self: Pin<&mut Self>,
        context: &mut Context<'_>,
        output: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let body = self.get_mut();
        let before = output.filled().len();
        ready!(Pin::new(&mut body.prefix).poll_read(context, output))?;
        if output.filled().len() > before {
            return Poll::Ready(Ok(()));
        }
        // The prefix is used up: the download has written it and now waits for more.
        body.stalled.notify_one();
        Poll::Pending
    }
}

/// The device's index, except that the next `record_round` calls can be made to fail, or every
/// `record_round` can find the vault gone (M6).
pub struct FlakyIndex {
    inner: Arc<SqliteStateIndex>,
    record_failures: Mutex<usize>,
    vault_gone: AtomicBool,
    gone_records: AtomicUsize,
}

impl FlakyIndex {
    pub fn new(inner: Arc<SqliteStateIndex>) -> Self {
        Self {
            inner,
            record_failures: Mutex::new(0),
            vault_gone: AtomicBool::new(false),
            gone_records: AtomicUsize::new(0),
        }
    }

    /// While set, `record_round` fails with `VaultNotFound`, as if the vault were removed between
    /// the round and its record; the vault stays registered for everything else.
    pub fn set_vault_gone(&self, gone: bool) {
        self.vault_gone.store(gone, Ordering::SeqCst);
    }

    /// How many `record_round` calls failed with `VaultNotFound` so far.
    pub fn gone_records(&self) -> usize {
        self.gone_records.load(Ordering::SeqCst)
    }

    /// The next `count` round records fail as if the database were locked.
    pub fn fail_records(&self, count: usize) -> TestResult {
        *self
            .record_failures
            .lock()
            .map_err(|_| "flaky index poisoned")? = count;
        Ok(())
    }
}

impl StateIndex for FlakyIndex {
    fn get_entry(
        &self,
        vault_id: &str,
        parent_dir: &str,
        name: &str,
    ) -> Result<Option<EntryRecord>, IndexError> {
        self.inner.get_entry(vault_id, parent_dir, name)
    }

    fn list_dir(&self, vault_id: &str, parent_dir: &str) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.list_dir(vault_id, parent_dir)
    }

    fn search_by_name(
        &self,
        vault_id: &str,
        query: &SearchQuery,
    ) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.search_by_name(vault_id, query)
    }

    fn contains_hash(&self, hash: &TaggedHash) -> Result<bool, IndexError> {
        self.inner.contains_hash(hash)
    }

    fn apply_batch(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
    ) -> Result<(), IndexError> {
        self.inner.apply_batch(vault_id, mutations, new_remote_etag)
    }

    fn apply_batch_for_filter_gen(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
        expected_filter_gen: i64,
    ) -> Result<(), IndexError> {
        self.inner.apply_batch_for_filter_gen(
            vault_id,
            mutations,
            new_remote_etag,
            expected_filter_gen,
        )
    }

    fn register_vault_with_filter(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
        filter_preset: bool,
    ) -> Result<(), IndexError> {
        self.inner
            .register_vault_with_filter(vault_id, local_path, remote, filter_preset)
    }

    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError> {
        self.inner.get_vault(vault_id)
    }

    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError> {
        self.inner.list_vaults()
    }

    fn remove_vault(&self, vault_id: &str) -> Result<(), IndexError> {
        self.inner.remove_vault(vault_id)
    }

    fn list_exclusions(&self, vault_id: &str) -> Result<Vec<String>, IndexError> {
        self.inner.list_exclusions(vault_id)
    }

    fn add_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError> {
        self.inner.add_exclusion(vault_id, pattern)
    }

    fn remove_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError> {
        self.inner.remove_exclusion(vault_id, pattern)
    }

    fn set_filter_preset(&self, vault_id: &str, enabled: bool) -> Result<(), IndexError> {
        self.inner.set_filter_preset(vault_id, enabled)
    }

    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError> {
        self.inner.list_entries(vault_id)
    }

    fn record_round(&self, vault_id: &str, record: &RoundRecord) -> Result<(), IndexError> {
        if self.vault_gone.load(Ordering::SeqCst) {
            self.gone_records.fetch_add(1, Ordering::SeqCst);
            return Err(IndexError::VaultNotFound(vault_id.to_owned()));
        }
        {
            let mut left = self
                .record_failures
                .lock()
                .map_err(|_| IndexError::Backend("flaky index poisoned".to_owned()))?;
            if *left > 0 {
                *left -= 1;
                return Err(IndexError::Backend("database is locked".to_owned()));
            }
        }
        self.inner.record_round(vault_id, record)
    }

    fn set_watch_error(&self, vault_id: &str, error: Option<&str>) -> Result<(), IndexError> {
        self.inner.set_watch_error(vault_id, error)
    }
}

// ---------------------------------------------------------------------------------------------
// One vault loop

pub struct LoopOptions {
    pub limits: SafetyThresholds,
    pub config: RuntimeConfig,
    pub events: Arc<FakeEvents>,
    /// Replaces the device's index as the engine's index (the inbox stays the device's).
    pub index: Option<Arc<dyn StateIndex>>,
}

impl Default for LoopOptions {
    fn default() -> Self {
        Self {
            limits: unlimited(),
            config: test_config(),
            events: Arc::new(FakeEvents::default()),
            index: None,
        }
    }
}

/// `run_vault` for the test device's vault, spawned on the test runtime.
pub struct VaultLoop {
    pub device: Device,
    /// The store the loop uses, without the probe (checks through it count and fail nothing).
    pub remote: Arc<dyn ObjectStore>,
    pub probe: Arc<StoreProbe>,
    pub events: Arc<FakeEvents>,
    pub state: tempfile::TempDir,
    /// The loop's context's poll requests (M4).
    pub poll_requests: PollRequests,
    /// The loop's context's sync requests (M7).
    pub sync_requests: SyncRequests,
    /// The loop's context's dynamic path filter cache (M7).
    pub filter_cache: VaultFilterCache,
    shutdown: CancellationToken,
    resumed: watch::Sender<u64>,
    task: JoinHandle<VaultExit>,
}

/// A vault loop that ended on its own, and what is left of it.
pub struct Ended {
    pub device: Device,
    pub exit: VaultExit,
    pub probe: Arc<StoreProbe>,
    /// The state folder with the vault lock.
    pub state: tempfile::TempDir,
}

/// The context of device "pc-a" running on `index` through `probe`; locks go to `state_dir`.
pub fn daemon_context(
    index: &Arc<SqliteStateIndex>,
    probe: &Arc<StoreProbe>,
    state_dir: &Path,
    options: LoopOptions,
) -> Arc<DaemonContext> {
    let engine_index = options
        .index
        .unwrap_or_else(|| Arc::<SqliteStateIndex>::clone(index));
    let engine = SyncEngine {
        store: Arc::<StoreProbe>::clone(probe),
        codec: Arc::new(EnvelopeManifestCodec::default()),
        index: engine_index,
        planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
        conflict_namer: Arc::new(DefaultConflictNamer),
        gc_planner: Arc::new(DefaultGcPlanner),
        hasher: Arc::new(Blake3Hasher::default()),
        path_filter: Arc::new(DefaultPathFilter),
    };
    Arc::new(DaemonContext {
        engine: Arc::new(engine),
        inbox: Arc::<SqliteStateIndex>::clone(index),
        events: options.events,
        state_dir: state_dir.to_path_buf(),
        device_name: "pc-a".to_owned(),
        remote: remote_identity(),
        safety_limits: options.limits,
        transfers: TransferLimits::new(8, 2),
        poll_requests: PollRequests::new(),
        sync_requests: SyncRequests::new(),
        filter_cache: VaultFilterCache::new(Arc::new(DefaultPathFilter)),
        removals: VaultRemovals::new(),
        config: options.config,
    })
}

impl VaultLoop {
    /// Runs the loop of `device` (named "pc-a") over `remote`.
    pub fn start(
        device: Device,
        remote: Arc<dyn ObjectStore>,
        options: LoopOptions,
    ) -> TestResult<Self> {
        let state = tempfile::tempdir()?;
        let probe = Arc::new(StoreProbe::new(Arc::clone(&remote)));
        let events = Arc::clone(&options.events);
        let context = daemon_context(&device.index, &probe, state.path(), options);
        let poll_requests = context.poll_requests.clone();
        let sync_requests = context.sync_requests.clone();
        let filter_cache = context.filter_cache.clone();
        let vault = device
            .index
            .get_vault(VAULT)?
            .ok_or("the test vault is not registered")?;
        let shutdown = CancellationToken::new();
        let (resumed, resumed_receiver) = watch::channel(0);
        let task = tokio::spawn(run_vault(
            context,
            vault,
            shutdown.clone(),
            resumed_receiver,
        ));
        Ok(Self {
            device,
            remote,
            probe,
            events,
            state,
            poll_requests,
            sync_requests,
            filter_cache,
            shutdown,
            resumed,
            task,
        })
    }

    /// Cancels the loop and waits (at most 5 s) for it to return; gives the device back.
    pub async fn stop(self) -> TestResult<Device> {
        self.shutdown.cancel();
        tokio::time::timeout(secs(5), self.task)
            .await
            .map_err(|_| "the vault loop did not stop within 5 s of shutdown")??;
        Ok(self.device)
    }

    /// Waits (at most `limit`) for the loop to end without cancelling it (M6).
    pub async fn ended(self, limit: Duration) -> TestResult<Ended> {
        let exit = tokio::time::timeout(limit, self.task)
            .await
            .map_err(|_| format!("the vault loop did not end within {limit:?}"))??;
        Ok(Ended {
            device: self.device,
            exit,
            probe: self.probe,
            state: self.state,
        })
    }

    /// Tells the loop the machine woke from sleep.
    pub fn resume(&self) {
        self.resumed.send_modify(|count| *count += 1);
    }

    pub fn vault(&self) -> TestResult<VaultRecord> {
        Ok(self
            .device
            .index
            .get_vault(VAULT)?
            .ok_or("the test vault is gone")?)
    }

    pub fn issue(&self, issue_id: i64) -> TestResult<InboxIssue> {
        Ok(self
            .device
            .index
            .get_issue(issue_id)?
            .ok_or("no such issue")?)
    }

    /// Open issues of `kind` in the test vault.
    pub fn open_issues(&self, kind: IssueKind) -> TestResult<Vec<InboxIssue>> {
        Ok(self
            .device
            .index
            .list_issues(false)?
            .into_iter()
            .filter(|issue| issue.vault_id == VAULT && issue.kind == kind)
            .collect())
    }

    pub fn open_holds(&self) -> TestResult<Vec<InboxIssue>> {
        self.open_issues(IssueKind::MassChangeHold)
    }

    pub async fn remote_files(&self) -> TestResult<BTreeSet<String>> {
        remote_files(self.remote.as_ref()).await
    }

    /// Writes a file and reports it through the watch, as the watcher would.
    pub fn edit(&self, rel: &str, bytes: &[u8]) -> TestResult {
        self.device.write(rel, bytes)?;
        self.events.changed(rel)
    }

    /// Waits for the startup round to put exactly `files` on the remote.
    pub async fn synced(&self, files: &[&str]) -> TestResult {
        let expected = names(files);
        eventually("the startup round", secs(10), async || {
            Ok(self.remote_files().await? == expected)
        })
        .await
    }
}

// ---------------------------------------------------------------------------------------------
// A whole daemon

/// `run_daemon` over every vault registered in `index`, spawned on the test runtime.
pub struct DaemonRun {
    pub context: Arc<DaemonContext>,
    pub events: Arc<FakeEvents>,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), DaemonError>>,
}

impl DaemonRun {
    /// Starts a daemon of device "pc-a" on `index` through `probe`, with its locks in
    /// `state_dir` (which outlives the daemon, so tests can look at the locks afterwards).
    pub fn start(
        state_dir: &Path,
        index: &Arc<SqliteStateIndex>,
        probe: &Arc<StoreProbe>,
        options: LoopOptions,
    ) -> Self {
        let events = Arc::clone(&options.events);
        let context = daemon_context(index, probe, state_dir, options);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run_daemon(Arc::clone(&context), shutdown.clone()));
        Self {
            context,
            events,
            shutdown,
            task,
        }
    }

    /// Starts another daemon on the same state folder (and the same context) as `self`.
    pub fn spawn_twin(&self) -> JoinHandle<Result<(), DaemonError>> {
        tokio::spawn(run_daemon(
            Arc::clone(&self.context),
            self.shutdown.child_token(),
        ))
    }

    /// Cancels the daemon without waiting for it; `stop` still waits afterwards (M6).
    pub fn begin_shutdown(&self) {
        self.shutdown.cancel();
    }

    /// Cancels the daemon and returns its result and how long (paused time) it took to return.
    pub async fn stop(self) -> TestResult<(Result<(), DaemonError>, Duration)> {
        let started = tokio::time::Instant::now();
        self.shutdown.cancel();
        let result = tokio::time::timeout(secs(120), self.task)
            .await
            .map_err(|_| "the daemon did not return within 120 s of shutdown")??;
        Ok((result, started.elapsed()))
    }
}
