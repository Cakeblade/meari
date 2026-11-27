//! Shared setup for the sync round contract tests: devices on temporary folders, a shared
//! store, and store wrappers that inject the failures the round must survive.

use std::collections::{BTreeMap, HashMap};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use meari_core::builtin::{
    DefaultConflictNamer, DefaultGcPlanner, DefaultPathFilter, DefaultSyncPlanner,
};
use meari_core::index::{RemoteIdentity, StateIndex};
use meari_core::model::{
    TaggedHash, VaultManifest, blob_object_key, hash_algo, manifest_object_key,
};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ManifestCodec, ObjectStore, StorageError, WriteCondition,
};
use meari_engine::hasher::Blake3Hasher;
use meari_engine::sync::{EngineError, SyncEngine, SyncOptions, SyncReport};
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::codec::EnvelopeManifestCodec;
use tokio::io::AsyncReadExt as _;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const VAULT: &str = "papers";

pub fn remote_identity() -> RemoteIdentity {
    RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "meari-test")
}

pub fn unlimited() -> SafetyThresholds {
    SafetyThresholds {
        max_batch_create_count: usize::MAX,
        max_batch_upload_bytes: u64::MAX,
        max_batch_delete_count: usize::MAX,
    }
}

pub fn options(device: &str) -> SyncOptions {
    SyncOptions {
        device_name: device.to_owned(),
        remote: remote_identity(),
        safety_limits: unlimited(),
        accept_token: None,
    }
}

pub fn blake(bytes: &[u8]) -> TaggedHash {
    TaggedHash::new(hash_algo::BLAKE3, blake3::hash(bytes).as_bytes().to_vec())
}

/// A device: its own vault folder and local index, sharing one remote store.
pub struct Device {
    pub name: String,
    root: tempfile::TempDir,
    pub index: Arc<SqliteStateIndex>,
    pub engine: SyncEngine,
}

impl Device {
    pub fn new(name: &str, store: Arc<dyn ObjectStore>) -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let local_path = root
            .path()
            .to_str()
            .ok_or("non-UTF-8 temp path")?
            .to_owned();
        let index = Arc::new(SqliteStateIndex::open_in_memory()?);
        index.register_vault(VAULT, &local_path, &remote_identity())?;
        let shared_index: Arc<dyn StateIndex> = Arc::<SqliteStateIndex>::clone(&index);
        let engine = SyncEngine {
            store,
            codec: Arc::new(EnvelopeManifestCodec::default()),
            index: shared_index,
            planner: Arc::new(DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer))),
            conflict_namer: Arc::new(DefaultConflictNamer),
            gc_planner: Arc::new(DefaultGcPlanner),
            hasher: Arc::new(Blake3Hasher::default()),
            path_filter: Arc::new(DefaultPathFilter),
        };
        Ok(Self {
            name: name.to_owned(),
            root,
            index,
            engine,
        })
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn path(&self, rel: &str) -> PathBuf {
        self.root.path().join(rel)
    }

    pub fn write(&self, rel: &str, bytes: &[u8]) -> TestResult {
        let path = self.path(rel);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, bytes)?;
        Ok(())
    }

    pub fn read(&self, rel: &str) -> TestResult<Vec<u8>> {
        Ok(std::fs::read(self.path(rel))?)
    }

    pub fn remove(&self, rel: &str) -> TestResult {
        std::fs::remove_file(self.path(rel))?;
        Ok(())
    }

    /// Every path under the vault: `Some(bytes)` for a file, `None` for a folder.
    pub fn tree(&self) -> TestResult<BTreeMap<String, Option<Vec<u8>>>> {
        let mut tree = BTreeMap::new();
        collect_tree(self.root.path(), "", &mut tree)?;
        Ok(tree)
    }

    pub async fn sync(&self) -> Result<SyncReport, EngineError> {
        self.engine.sync_once(VAULT, &options(&self.name)).await
    }

    pub async fn sync_with(&self, options: &SyncOptions) -> Result<SyncReport, EngineError> {
        self.engine.sync_once(VAULT, options).await
    }

    pub fn last_etag(&self) -> TestResult<Option<String>> {
        Ok(self
            .index
            .get_vault(VAULT)?
            .and_then(|vault| vault.last_etag))
    }
}

fn collect_tree(
    dir: &Path,
    prefix: &str,
    tree: &mut BTreeMap<String, Option<Vec<u8>>>,
) -> TestResult {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry
            .file_name()
            .to_str()
            .ok_or("non-UTF-8 name")?
            .to_owned();
        let rel = if prefix.is_empty() {
            name
        } else {
            format!("{prefix}/{name}")
        };
        if entry.file_type()?.is_dir() {
            tree.insert(rel.clone(), None);
            collect_tree(&entry.path(), &rel, tree)?;
        } else {
            tree.insert(rel, Some(std::fs::read(entry.path())?));
        }
    }
    Ok(())
}

/// The remote manifest and its `ETag`, or `None` when the vault has no manifest yet.
pub async fn remote_manifest(store: &dyn ObjectStore) -> TestResult<Option<(ETag, VaultManifest)>> {
    let (meta, mut stream) = match store.get_stream(&manifest_object_key(VAULT)).await {
        Ok(object) => object,
        Err(StorageError::NotFound) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    stream.read_to_end(&mut bytes).await?;
    Ok(Some((
        meta.etag,
        EnvelopeManifestCodec::default().decode(&bytes)?,
    )))
}

pub fn encode(manifest: &VaultManifest) -> TestResult<Vec<u8>> {
    Ok(EnvelopeManifestCodec::default().encode(manifest)?)
}

pub async fn put_blob(store: &dyn ObjectStore, bytes: &[u8]) -> TestResult<TaggedHash> {
    let hash = blake(bytes);
    store
        .put_stream(
            &blob_object_key(&hash),
            Box::pin(Cursor::new(bytes.to_vec())),
            u64::try_from(bytes.len())?,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(hash)
}

// ---------------------------------------------------------------------------------------------
// Fault injection

/// One injected failure, consumed when it fires (except `RejectCommits`).
pub enum Fault {
    /// Before the next conditional manifest write, store these manifest bytes unconditionally,
    /// as if another device committed first.
    CompetingCommit(Vec<u8>),
    /// The next conditional manifest write is applied, but the caller receives this error.
    LoseCommitReply(StorageError),
    /// Every conditional manifest write is rejected without being applied.
    RejectCommits,
    /// The next conditional manifest write fails with this error without being applied.
    FailCommit(StorageError),
    /// Run this right before the next blob download is handed out.
    BeforeBlobGet(Box<dyn FnOnce() + Send>),
    /// Run this right before the next blob upload reads its body.
    BeforeBlobPut(Box<dyn FnOnce() + Send>),
}

pub struct FaultStore {
    inner: Arc<dyn ObjectStore>,
    fault: Mutex<Option<Fault>>,
    conditional_manifest_writes: AtomicUsize,
}

impl FaultStore {
    pub fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            fault: Mutex::new(None),
            conditional_manifest_writes: AtomicUsize::new(0),
        }
    }

    /// How many conditional manifest writes reached this store, faulty or not.
    pub fn conditional_manifest_writes(&self) -> usize {
        self.conditional_manifest_writes.load(Ordering::SeqCst)
    }

    pub fn set(&self, fault: Fault) -> TestResult {
        *self.lock()? = Some(fault);
        Ok(())
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<Fault>>, StorageError> {
        self.fault
            .lock()
            .map_err(|_| StorageError::Other("fault lock poisoned".to_owned()))
    }

    /// Takes the fault if `wanted` says it applies; `RejectCommits` stays armed.
    fn take_if(&self, wanted: impl Fn(&Fault) -> bool) -> Result<Option<Fault>, StorageError> {
        let mut fault = self.lock()?;
        if !fault.as_ref().is_some_and(&wanted) {
            return Ok(None);
        }
        if matches!(fault.as_ref(), Some(Fault::RejectCommits)) {
            return Ok(Some(Fault::RejectCommits));
        }
        Ok(fault.take())
    }
}

fn is_manifest(key: &str) -> bool {
    key.starts_with("vaults/") && key.ends_with("/manifest")
}

fn is_blob(key: &str) -> bool {
    key.starts_with("blobs/")
}

#[async_trait]
impl ObjectStore for FaultStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        if is_blob(key)
            && let Some(Fault::BeforeBlobGet(hook)) =
                self.take_if(|fault| matches!(fault, Fault::BeforeBlobGet(_)))?
        {
            hook();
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
        let conditional_manifest =
            is_manifest(key) && !matches!(condition, WriteCondition::Unconditional);
        if is_blob(key)
            && let Some(Fault::BeforeBlobPut(hook)) =
                self.take_if(|fault| matches!(fault, Fault::BeforeBlobPut(_)))?
        {
            hook();
        }
        if !conditional_manifest {
            return self
                .inner
                .put_stream(key, body, content_len, condition)
                .await;
        }
        self.conditional_manifest_writes
            .fetch_add(1, Ordering::SeqCst);
        let fault = self.take_if(|fault| {
            matches!(
                fault,
                Fault::CompetingCommit(_)
                    | Fault::LoseCommitReply(_)
                    | Fault::RejectCommits
                    | Fault::FailCommit(_)
            )
        })?;
        match fault {
            Some(Fault::CompetingCommit(bytes)) => {
                let len = u64::try_from(bytes.len())
                    .map_err(|error| StorageError::Other(error.to_string()))?;
                self.inner
                    .put_stream(
                        key,
                        Box::pin(Cursor::new(bytes)),
                        len,
                        WriteCondition::Unconditional,
                    )
                    .await?;
                self.inner
                    .put_stream(key, body, content_len, condition)
                    .await
            }
            Some(Fault::LoseCommitReply(error)) => {
                self.inner
                    .put_stream(key, body, content_len, condition)
                    .await?;
                Err(error)
            }
            Some(Fault::RejectCommits) => Err(StorageError::PreconditionFailed),
            Some(Fault::FailCommit(error)) => Err(error),
            Some(Fault::BeforeBlobGet(_) | Fault::BeforeBlobPut(_)) | None => {
                self.inner
                    .put_stream(key, body, content_len, condition)
                    .await
            }
        }
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }
}

/// Object bodies by key.
type Objects = HashMap<String, Vec<u8>>;

/// An R2-like store: the `ETag` is derived from the content, so rewriting the same bytes
/// gives the same `ETag` (storage interface §2.3).
#[derive(Default)]
pub struct ContentEtagStore {
    objects: Mutex<Objects>,
}

fn content_etag(bytes: &[u8]) -> ETag {
    ETag(format!("\"{}\"", blake3::hash(bytes).to_hex()))
}

fn head_of(bytes: &[u8]) -> Result<HeadMeta, StorageError> {
    Ok(HeadMeta {
        etag: content_etag(bytes),
        size: u64::try_from(bytes.len()).map_err(|error| StorageError::Other(error.to_string()))?,
    })
}

impl ContentEtagStore {
    fn lock(&self) -> Result<MutexGuard<'_, Objects>, StorageError> {
        self.objects
            .lock()
            .map_err(|_| StorageError::Other("store lock poisoned".to_owned()))
    }
}

#[async_trait]
impl ObjectStore for ContentEtagStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.lock()?
            .get(key)
            .map(|bytes| head_of(bytes.as_slice()))
            .transpose()
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        let bytes = self
            .lock()?
            .get(key)
            .cloned()
            .ok_or(StorageError::NotFound)?;
        Ok((head_of(&bytes)?, Box::pin(Cursor::new(bytes))))
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        let mut bytes = Vec::new();
        body.take(content_len.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| StorageError::Other(format!("body read failed: {error}")))?;
        if u64::try_from(bytes.len()).ok() != Some(content_len) {
            return Err(StorageError::Other("content length mismatch".to_owned()));
        }
        let mut objects = self.lock()?;
        let current = objects
            .get(key)
            .map(|stored| content_etag(stored.as_slice()));
        let allowed = match &condition {
            WriteCondition::Unconditional => true,
            WriteCondition::IfNotExists => current.is_none(),
            WriteCondition::IfMatch(expected) => current.as_ref() == Some(expected),
        };
        if !allowed {
            return Err(StorageError::PreconditionFailed);
        }
        let etag = content_etag(&bytes);
        objects.insert(key.to_owned(), bytes);
        Ok(etag)
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        let mut objects = self.lock()?;
        for key in keys {
            objects.remove(key);
        }
        Ok(())
    }
}
