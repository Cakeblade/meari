//! Shared setup for the GC contract tests (docs/modules/daemon/interface.md §8,
//! docs/plans/M5.md "M5-d 설계"): a bucket whose objects are dated by a hand-moved remote clock,
//! a fake local clock, and a store wrapper that runs hooks and injects failures at the points a
//! GC run passes.
//! Written by the lead; workers must not edit this file.

use std::collections::{HashMap, HashSet};
use std::io::Cursor;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::future::BoxFuture;
use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::model::{
    ManifestEntry, TaggedHash, TrashEntry, VaultManifest, blob_object_key, hash_algo,
    manifest_object_key,
};
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ManifestCodec as _, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use meari_engine::gc::{
    Collector, GcClock, GcControl, GcError, GcMode, GcOptions, GcReport, GcTrigger,
};
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::SyncEngine;
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use meari_storage::memory::InMemoryObjectStore;
use tokio::io::AsyncReadExt as _;
use tokio_util::sync::CancellationToken;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

/// When the test bucket starts (Unix ms).
pub const T0: i64 = 1_765_500_000_000;
pub const SECOND_MS: i64 = 1_000;
pub const MINUTE_MS: i64 = 60 * SECOND_MS;
pub const HOUR_MS: i64 = 60 * MINUTE_MS;
pub const DAY_MS: i64 = 24 * HOUR_MS;
pub const LEASE_KEY: &str = "gc/lease";

pub fn blake(bytes: &[u8]) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, blake3::hash(bytes).as_bytes().to_vec())
}

pub fn blob_key(bytes: &[u8]) -> String {
    blob_object_key(&blake(bytes))
}

/// A file entry at the vault root holding `bytes`.
pub fn file(name: &str, bytes: &[u8]) -> ManifestEntry {
    ManifestEntry {
        parent_dir: String::new(),
        name: name.to_owned(),
        is_dir: false,
        blob_hash: Some(blake(bytes)),
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        mtime_ns: 0,
    }
}

/// A trash entry for `name`, which held `bytes`, deleted at `deleted_at_ms`.
pub fn trashed(name: &str, bytes: &[u8], deleted_at_ms: i64) -> TrashEntry {
    TrashEntry {
        original_parent: String::new(),
        original_name: name.to_owned(),
        blob_hash: blake(bytes),
        size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        deleted_at_ms,
    }
}

pub fn manifest(
    entries: Vec<ManifestEntry>,
    trash: Vec<TrashEntry>,
    updated_at_ms: i64,
) -> VaultManifest {
    VaultManifest {
        updated_at_ms,
        writer_device: "seed".to_owned(),
        entries,
        trash,
    }
}

// ---------------------------------------------------------------------------------------------
// Local clock

/// A local clock whose wall clock and monotonic clock move separately (`GcClock`).
#[derive(Debug)]
pub struct FakeClock {
    wall_ms: AtomicI64,
    monotonic_ms: AtomicU64,
}

impl FakeClock {
    pub fn new(wall_ms: i64) -> Arc<Self> {
        Arc::new(Self {
            wall_ms: AtomicI64::new(wall_ms),
            monotonic_ms: AtomicU64::new(0),
        })
    }

    /// Time passes normally: both clocks move.
    pub fn advance(&self, ms: u64) {
        self.monotonic_ms.fetch_add(ms, Ordering::SeqCst);
        self.wall_ms
            .fetch_add(i64::try_from(ms).unwrap_or(i64::MAX), Ordering::SeqCst);
    }

    /// Only the wall clock moves, as after a sleep (forward) or a clock change (either way).
    pub fn jump_wall(&self, ms: i64) {
        self.wall_ms.fetch_add(ms, Ordering::SeqCst);
    }

    pub fn set_wall(&self, ms: i64) {
        self.wall_ms.store(ms, Ordering::SeqCst);
    }
}

impl GcClock for FakeClock {
    fn wall_ms(&self) -> i64 {
        self.wall_ms.load(Ordering::SeqCst)
    }

    fn monotonic(&self) -> Duration {
        Duration::from_millis(self.monotonic_ms.load(Ordering::SeqCst))
    }
}

// ---------------------------------------------------------------------------------------------
// Hooks and failures

/// A point of a GC run where a hook runs (once, then it is gone).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    /// Before the n-th `list("vaults/")` (1-based).
    ListVaults(usize),
    /// After `list("blobs/")` has its result, before the result is returned.
    ListedBlobs,
    /// Before a `head("gc/lease")`.
    HeadLease,
    /// Before the first `head` of a blob key.
    HeadBlob,
    /// Before a conditional write to this key is applied.
    ConditionalPut(String),
    /// Before a `delete_batch`.
    Delete,
}

pub type Hook = Box<dyn FnOnce() -> BoxFuture<'static, ()> + Send>;

/// An error a read of a key keeps failing with.
#[derive(Clone, Copy, Debug)]
pub enum Fail {
    NotFound,
    Other,
    Transient,
}

impl Fail {
    fn error(self) -> StorageError {
        match self {
            Self::NotFound => StorageError::NotFound,
            Self::Other => StorageError::Other("injected server error".to_owned()),
            Self::Transient => StorageError::TransientNetwork("injected timeout".to_owned()),
        }
    }
}

/// Runs hooks and injects failures in front of `inner`, and counts what reached it.
pub struct HookStore {
    inner: Arc<dyn ObjectStore>,
    hooks: Mutex<Vec<(Event, Hook)>>,
    fail_gets: Mutex<HashMap<String, Fail>>,
    fail_blob_heads: Mutex<Option<Fail>>,
    partial_delete: Mutex<Option<usize>>,
    reject_commits: Mutex<HashSet<String>>,
    lose_reply_once: Mutex<HashSet<String>>,
    fail_commit_once: Mutex<HashSet<String>>,
    vault_lists: AtomicUsize,
    probe_puts: AtomicUsize,
    conditional_puts: Mutex<HashMap<String, usize>>,
    delete_calls: AtomicUsize,
    deleted: Mutex<Vec<String>>,
}

fn guard<T>(mutex: &Mutex<T>) -> Result<MutexGuard<'_, T>, StorageError> {
    mutex
        .lock()
        .map_err(|_| StorageError::Other("test store lock poisoned".to_owned()))
}

impl HookStore {
    pub fn new(inner: Arc<dyn ObjectStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hooks: Mutex::new(Vec::new()),
            fail_gets: Mutex::new(HashMap::new()),
            fail_blob_heads: Mutex::new(None),
            partial_delete: Mutex::new(None),
            reject_commits: Mutex::new(HashSet::new()),
            lose_reply_once: Mutex::new(HashSet::new()),
            fail_commit_once: Mutex::new(HashSet::new()),
            vault_lists: AtomicUsize::new(0),
            probe_puts: AtomicUsize::new(0),
            conditional_puts: Mutex::new(HashMap::new()),
            delete_calls: AtomicUsize::new(0),
            deleted: Mutex::new(Vec::new()),
        })
    }

    /// Runs `hook` once at `event`.
    pub fn on(&self, event: Event, hook: Hook) -> TestResult {
        guard(&self.hooks)?.push((event, hook));
        Ok(())
    }

    /// Every `get_stream` of `key` fails with `fail` from now on.
    pub fn fail_get(&self, key: &str, fail: Fail) -> TestResult {
        guard(&self.fail_gets)?.insert(key.to_owned(), fail);
        Ok(())
    }

    /// Reads of `key` work again (undoes `fail_get`).
    pub fn stop_failing_get(&self, key: &str) -> TestResult {
        guard(&self.fail_gets)?.remove(key);
        Ok(())
    }

    /// Every `head` of a blob key fails with `fail` from now on.
    pub fn fail_blob_heads(&self, fail: Fail) -> TestResult {
        *guard(&self.fail_blob_heads)? = Some(fail);
        Ok(())
    }

    /// The next `delete_batch` deletes only its first `applied` keys and then fails, as a
    /// `DeleteObjects` reply that lists errors for some keys.
    pub fn fail_next_delete(&self, applied: usize) -> TestResult {
        *guard(&self.partial_delete)? = Some(applied);
        Ok(())
    }

    /// Every conditional write to `key` is refused with 412 without being applied.
    pub fn reject_commits(&self, key: &str) -> TestResult {
        guard(&self.reject_commits)?.insert(key.to_owned());
        Ok(())
    }

    /// The next conditional write to `key` is applied, but its reply is a server error.
    pub fn lose_reply_once(&self, key: &str) -> TestResult {
        guard(&self.lose_reply_once)?.insert(key.to_owned());
        Ok(())
    }

    /// The next conditional write to `key` is not applied and fails with a server error, as a
    /// request lost before it reached the bucket (the result is unknown to the writer).
    pub fn fail_commit_once(&self, key: &str) -> TestResult {
        guard(&self.fail_commit_once)?.insert(key.to_owned());
        Ok(())
    }

    /// Writes of a GC clock probe (`gc/probe/...`) that reached this store: one per GC run or
    /// trash emptying that got past its checks.
    pub fn probe_puts(&self) -> usize {
        self.probe_puts.load(Ordering::SeqCst)
    }

    /// Conditional writes to `key` that reached this store, refused or not.
    pub fn conditional_puts(&self, key: &str) -> TestResult<usize> {
        Ok(guard(&self.conditional_puts)?
            .get(key)
            .copied()
            .unwrap_or(0))
    }

    pub fn delete_calls(&self) -> usize {
        self.delete_calls.load(Ordering::SeqCst)
    }

    /// Every key passed to `delete_batch`, in call order.
    pub fn deleted(&self) -> TestResult<Vec<String>> {
        Ok(guard(&self.deleted)?.clone())
    }

    /// Runs the first hook registered for `event`, outside the lock.
    async fn fire(&self, event: &Event) -> Result<(), StorageError> {
        let hook = {
            let mut hooks = guard(&self.hooks)?;
            hooks
                .iter()
                .position(|(wanted, _)| wanted == event)
                .map(|index| hooks.remove(index).1)
        };
        if let Some(hook) = hook {
            hook().await;
        }
        Ok(())
    }
}

#[async_trait]
impl ObjectStore for HookStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        if key == LEASE_KEY {
            self.fire(&Event::HeadLease).await?;
        } else if key.starts_with("blobs/") {
            self.fire(&Event::HeadBlob).await?;
            let fail = *guard(&self.fail_blob_heads)?;
            if let Some(fail) = fail {
                return Err(fail.error());
            }
        }
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        let fail = guard(&self.fail_gets)?.get(key).copied();
        if let Some(fail) = fail {
            return Err(fail.error());
        }
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if matches!(condition, WriteCondition::Unconditional) {
            if key.starts_with("gc/probe/") {
                self.probe_puts.fetch_add(1, Ordering::SeqCst);
            }
            return self
                .inner
                .put_stream(key, body, content_len, condition)
                .await;
        }
        *guard(&self.conditional_puts)?
            .entry(key.to_owned())
            .or_default() += 1;
        self.fire(&Event::ConditionalPut(key.to_owned())).await?;
        if guard(&self.reject_commits)?.contains(key) {
            return Err(StorageError::PreconditionFailed);
        }
        if guard(&self.fail_commit_once)?.remove(key) {
            return Err(StorageError::Other(
                "injected server error before the write".to_owned(),
            ));
        }
        let lose = guard(&self.lose_reply_once)?.remove(key);
        let result = self
            .inner
            .put_stream(key, body, content_len, condition)
            .await;
        if lose && result.is_ok() {
            return Err(StorageError::Other("injected lost reply".to_owned()));
        }
        result
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.fire(&Event::Delete).await?;
        self.delete_calls.fetch_add(1, Ordering::SeqCst);
        guard(&self.deleted)?.extend(keys.iter().cloned());
        let partial = guard(&self.partial_delete)?.take();
        if let Some(applied) = partial {
            let done: Vec<String> = keys.iter().take(applied).cloned().collect();
            self.inner.delete_batch(&done).await?;
            return Err(StorageError::Other(
                "injected partial delete failure".to_owned(),
            ));
        }
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        if prefix == "vaults/" {
            let nth = self.vault_lists.fetch_add(1, Ordering::SeqCst) + 1;
            self.fire(&Event::ListVaults(nth)).await?;
            return self.inner.list(prefix).await;
        }
        let listed = self.inner.list(prefix).await?;
        if prefix == "blobs/" {
            self.fire(&Event::ListedBlobs).await?;
        }
        Ok(listed)
    }
}

// ---------------------------------------------------------------------------------------------
// The bucket

/// A memory bucket dated by `remote`, behind a `HookStore`, and the local clock GC sees.
pub struct Bucket {
    pub remote: Arc<AtomicI64>,
    pub memory: Arc<InMemoryObjectStore>,
    pub store: Arc<HookStore>,
    pub local: Arc<FakeClock>,
}

impl Default for Bucket {
    fn default() -> Self {
        Self::new()
    }
}

impl Bucket {
    /// Remote and local clocks both at `T0`.
    pub fn new() -> Self {
        let remote = Arc::new(AtomicI64::new(T0));
        let reading = Arc::clone(&remote);
        let memory = Arc::new(InMemoryObjectStore::with_clock(Arc::new(move || {
            reading.load(Ordering::SeqCst)
        })));
        let store = HookStore::new(Arc::<InMemoryObjectStore>::clone(&memory));
        Self {
            remote,
            memory,
            store,
            local: FakeClock::new(T0),
        }
    }

    /// Like `new`, but the remote clock also moves with tokio's (paused) time, so GC loop tests
    /// see cooldowns end and leases expire as time passes. `set_remote` and `advance_remote`
    /// still move it by hand. Call inside a tokio runtime.
    pub fn paused() -> Self {
        let remote = Arc::new(AtomicI64::new(T0));
        let start = tokio::time::Instant::now();
        let reading = Arc::clone(&remote);
        let memory = Arc::new(InMemoryObjectStore::with_clock(Arc::new(move || {
            let elapsed = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
            reading.load(Ordering::SeqCst).saturating_add(elapsed)
        })));
        let store = HookStore::new(Arc::<InMemoryObjectStore>::clone(&memory));
        Self {
            remote,
            memory,
            store,
            local: FakeClock::new(T0),
        }
    }

    pub fn set_remote(&self, ms: i64) {
        self.remote.store(ms, Ordering::SeqCst);
    }

    pub fn advance_remote(&self, ms: i64) {
        self.remote.fetch_add(ms, Ordering::SeqCst);
    }

    /// An engine over the hooked store (GC does not use the local index).
    pub fn engine(&self) -> TestResult<SyncEngine> {
        Ok(SyncEngine {
            store: Arc::<HookStore>::clone(&self.store),
            codec: Arc::new(EnvelopeManifestCodec::default()),
            index: Arc::new(SqliteStateIndex::open_in_memory()?),
            planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
            conflict_namer: Arc::new(DefaultConflictNamer),
            gc_planner: Arc::new(DefaultGcPlanner),
            hasher: Arc::new(Blake3Hasher::default()),
            path_filter: Arc::new(DefaultPathFilter),
        })
    }

    /// A GC assembly over the hooked store, without a state database.
    pub fn collector(&self) -> Collector {
        Collector {
            store: Arc::<HookStore>::clone(&self.store),
            codec: Arc::new(EnvelopeManifestCodec::default()),
            gc_planner: Arc::new(DefaultGcPlanner),
        }
    }

    pub fn control(&self) -> GcControl {
        GcControl {
            cancel: CancellationToken::new(),
            clock: Arc::<FakeClock>::clone(&self.local),
        }
    }

    /// One run with default options for `device`.
    pub async fn run(&self, device: &str, trigger: GcTrigger) -> Result<GcReport, GcError> {
        let options = GcOptions::new(device);
        self.run_with(&options, trigger, GcMode::Run).await
    }

    pub async fn run_with(
        &self,
        options: &GcOptions,
        trigger: GcTrigger,
        mode: GcMode,
    ) -> Result<GcReport, GcError> {
        let engine = self
            .engine()
            .map_err(|error| GcError::InvalidOptions(error.to_string()))?;
        engine.run_gc(options, trigger, mode, &self.control()).await
    }

    /// Writes `bytes` straight into the bucket, dated by the remote clock.
    pub async fn put_raw(&self, key: &str, bytes: &[u8]) -> TestResult<ETag> {
        Ok(self
            .memory
            .put_stream(
                key,
                Box::pin(Cursor::new(bytes.to_vec())),
                u64::try_from(bytes.len())?,
                WriteCondition::Unconditional,
            )
            .await?)
    }

    pub async fn put_blob(&self, bytes: &[u8]) -> TestResult<String> {
        let key = blob_key(bytes);
        self.put_raw(&key, bytes).await?;
        Ok(key)
    }

    pub async fn put_manifest(&self, vault_id: &str, manifest: &VaultManifest) -> TestResult<ETag> {
        let bytes = EnvelopeManifestCodec::default().encode(manifest)?;
        self.put_raw(&manifest_object_key(vault_id), &bytes).await
    }

    /// The object's bytes and `ETag`, or `None`.
    pub async fn raw(&self, key: &str) -> TestResult<Option<(ETag, Vec<u8>)>> {
        let (meta, mut stream) = match self.memory.get_stream(key).await {
            Ok(object) => object,
            Err(StorageError::NotFound) => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok(Some((meta.etag, bytes)))
    }

    pub async fn manifest(&self, vault_id: &str) -> TestResult<Option<(ETag, VaultManifest)>> {
        let Some((etag, bytes)) = self.raw(&manifest_object_key(vault_id)).await? else {
            return Ok(None);
        };
        Ok(Some((
            etag,
            EnvelopeManifestCodec::default().decode(&bytes)?,
        )))
    }

    pub async fn lease(&self) -> TestResult<Option<serde_json::Value>> {
        let Some((_, bytes)) = self.raw(LEASE_KEY).await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    pub async fn put_lease(&self, lease: &serde_json::Value) -> TestResult<ETag> {
        self.put_raw(LEASE_KEY, &serde_json::to_vec(lease)?).await
    }

    /// Keys under `blobs/`, in order.
    pub async fn blob_keys(&self) -> TestResult<Vec<String>> {
        Ok(self
            .memory
            .list("blobs/")
            .await?
            .into_iter()
            .map(|object| object.key)
            .collect())
    }
}

/// A lease in the `gc/lease` format (docs/data-spec.md §4 ③).
pub fn lease(
    state: &str,
    holder: &str,
    acquired_at_ms: i64,
    last_completed: Option<(i64, &str)>,
) -> serde_json::Value {
    serde_json::json!({
        "format": 1,
        "state": state,
        "holder": holder,
        "acquired_at_ms": acquired_at_ms,
        "duration_ms": HOUR_MS,
        "last_completed_at_ms": last_completed.map(|(at, _)| at),
        "last_completed_by": last_completed.map(|(_, by)| by),
    })
}
