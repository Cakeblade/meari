//! Test-only orchestration of the M1 sync components.

use std::collections::BTreeMap;
use std::io::Cursor;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use meari_core::builtin::{DefaultConflictNamer, DefaultSyncPlanner};
use meari_core::daemon::ContentHasher;
use meari_core::index::{IndexError, IndexMutation, StateIndex};
use meari_core::model::{
    EntryKey, EntryRecord, ManifestEntry, NodeSnapshot, SyncStatus, TaggedHash, TrashEntry,
    VaultManifest, blob_object_key, manifest_object_key,
};
use meari_core::policy::{SafetyThresholds, SyncPlan, SyncPlanInput, SyncPlanOutput, SyncPlanner};
use meari_core::storage::{ETag, ManifestCodec, ObjectStore, StorageError, WriteCondition};
use meari_engine::hasher::Blake3Hasher;
use meari_index::sqlite::SqliteStateIndex;
use meari_storage::{codec::EnvelopeManifestCodec, memory::InMemoryObjectStore};
use tokio::io::AsyncReadExt as _;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub struct Cloud {
    pub store: Arc<InMemoryObjectStore>,
    pub codec: EnvelopeManifestCodec,
    pub vault_id: String,
}

impl Cloud {
    pub fn new(vault_id: &str) -> TestResult<Self> {
        if vault_id.is_empty() {
            return Err("vault id must not be empty".into());
        }
        Ok(Self {
            store: Arc::new(InMemoryObjectStore::new()),
            codec: EnvelopeManifestCodec::default(),
            vault_id: vault_id.to_owned(),
        })
    }

    pub async fn read_manifest(&self) -> TestResult<(Option<ETag>, VaultManifest)> {
        let result = self
            .store
            .get_stream(&manifest_object_key(&self.vault_id))
            .await;
        let (meta, mut stream) = match result {
            Ok(object) => object,
            Err(StorageError::NotFound) => {
                return Ok((
                    None,
                    VaultManifest {
                        updated_at_ms: 0,
                        writer_device: String::new(),
                        entries: Vec::new(),
                        trash: Vec::new(),
                    },
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        let codec = self.codec;
        let manifest = tokio::task::spawn_blocking(move || codec.decode(&bytes)).await??;
        Ok((Some(meta.etag), manifest))
    }

    pub async fn upload_blob(&self, bytes: &[u8]) -> TestResult<TaggedHash> {
        let hash = hash(bytes).await?;
        self.store
            .put_stream(
                &blob_object_key(&hash),
                Box::pin(Cursor::new(bytes.to_vec())),
                u64::try_from(bytes.len())?,
                WriteCondition::Unconditional,
            )
            .await?;
        Ok(hash)
    }

    pub async fn read_blob(&self, hash: &TaggedHash) -> TestResult<Vec<u8>> {
        let (_, mut stream) = self.store.get_stream(&blob_object_key(hash)).await?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await?;
        Ok(bytes)
    }

    pub async fn commit_manifest(
        &self,
        manifest: &VaultManifest,
        expected: Option<ETag>,
    ) -> TestResult<Result<ETag, StorageError>> {
        self.check_blobs(manifest).await?;
        let codec = self.codec;
        let manifest = manifest.clone();
        let bytes = tokio::task::spawn_blocking(move || codec.encode(&manifest)).await??;
        let condition = match expected {
            Some(etag) => WriteCondition::IfMatch(etag),
            None => WriteCondition::IfNotExists,
        };
        let size = u64::try_from(bytes.len())?;
        Ok(self
            .store
            .put_stream(
                &manifest_object_key(&self.vault_id),
                Box::pin(Cursor::new(bytes)),
                size,
                condition,
            )
            .await)
    }

    async fn check_blobs(&self, manifest: &VaultManifest) -> TestResult {
        for entry in &manifest.entries {
            if let Some(hash) = &entry.blob_hash {
                self.check_blob(hash).await?;
            }
        }
        for entry in &manifest.trash {
            self.check_blob(&entry.blob_hash).await?;
        }
        Ok(())
    }

    async fn check_blob(&self, hash: &TaggedHash) -> TestResult {
        let key = blob_object_key(hash);
        if self.store.head(&key).await?.is_none() {
            return Err(format!("manifest references missing blob: {key}").into());
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalItem {
    Directory,
    File(Vec<u8>),
}

pub struct Device {
    pub name: String,
    pub vault_id: String,
    pub local: BTreeMap<EntryKey, LocalItem>,
    pub base: Vec<NodeSnapshot>,
    pub index: Arc<SqliteStateIndex>,
    pub last_etag: Option<ETag>,
}

#[derive(Debug)]
pub struct PreparedSync {
    pub read_etag: Option<ETag>,
    pub plan: SyncPlan,
    pub manifest: Option<VaultManifest>,
}

#[derive(Debug)]
pub struct SyncOutcome {
    pub plan: SyncPlan,
    pub etag: Option<ETag>,
}

impl Device {
    pub async fn new(vault_id: &str, name: &str) -> TestResult<Self> {
        let vault = vault_id.to_owned();
        let path = format!("/devices/{name}/{vault_id}");
        let index = tokio::task::spawn_blocking(move || -> TestResult<_> {
            let index = SqliteStateIndex::open_in_memory()?;
            index.with_connection(|conn| {
                conn.execute(
                    "INSERT INTO vaults (vault_id, local_path) VALUES (?1, ?2)",
                    [&vault, &path],
                )
                .map_err(|error| IndexError::Backend(error.to_string()))?;
                Ok(())
            })?;
            Ok(index)
        })
        .await??;
        Ok(Self {
            name: name.to_owned(),
            vault_id: vault_id.to_owned(),
            local: BTreeMap::new(),
            base: Vec::new(),
            index: Arc::new(index),
            last_etag: None,
        })
    }

    pub fn write_file(&mut self, parent: &str, name: &str, bytes: &[u8]) -> TestResult {
        let key = entry_key(parent, name)?;
        if matches!(self.local.get(&key), Some(LocalItem::Directory)) {
            return Err("cannot write a file over a directory".into());
        }
        self.local.insert(key, LocalItem::File(bytes.to_vec()));
        Ok(())
    }

    pub fn delete_file(&mut self, parent: &str, name: &str) -> TestResult {
        let key = entry_key(parent, name)?;
        if !matches!(self.local.get(&key), Some(LocalItem::File(_))) {
            return Err("file to delete does not exist".into());
        }
        self.local.remove(&key);
        Ok(())
    }

    pub fn create_dir(&mut self, parent: &str, name: &str) -> TestResult {
        let key = entry_key(parent, name)?;
        if matches!(self.local.get(&key), Some(LocalItem::File(_))) {
            return Err("cannot create a directory over a file".into());
        }
        self.local.insert(key, LocalItem::Directory);
        Ok(())
    }

    pub async fn local_snapshots(&self) -> TestResult<Vec<NodeSnapshot>> {
        snapshots(&self.local).await
    }

    pub async fn indexed_entry(&self, parent: &str, name: &str) -> TestResult<Option<EntryRecord>> {
        let index = Arc::clone(&self.index);
        let vault = self.vault_id.clone();
        let key = entry_key(parent, name)?;
        Ok(
            tokio::task::spawn_blocking(move || {
                index.get_entry(&vault, &key.parent_dir, &key.name)
            })
            .await??,
        )
    }

    pub async fn indexed_dir(&self, parent: &str) -> TestResult<Vec<EntryRecord>> {
        let index = Arc::clone(&self.index);
        let vault = self.vault_id.clone();
        let parent = parent.to_owned();
        Ok(tokio::task::spawn_blocking(move || index.list_dir(&vault, &parent)).await??)
    }

    pub async fn indexed_etag(&self) -> TestResult<Option<ETag>> {
        let index = Arc::clone(&self.index);
        let vault = self.vault_id.clone();
        let etag: Option<String> = tokio::task::spawn_blocking(move || {
            index.with_connection(|conn| {
                conn.query_row(
                    "SELECT last_etag FROM vaults WHERE vault_id = ?1",
                    [&vault],
                    |row| row.get(0),
                )
                .map_err(|error| IndexError::Backend(error.to_string()))
            })
        })
        .await??;
        Ok(etag.map(ETag))
    }

    pub async fn sync(&mut self, cloud: &Cloud) -> TestResult<SyncOutcome> {
        let prepared = self.prepare_sync(cloud).await?;
        Ok(self.finish_sync(cloud, prepared).await??)
    }

    pub async fn prepare_sync(&self, cloud: &Cloud) -> TestResult<PreparedSync> {
        if self.vault_id != cloud.vault_id {
            return Err("device and cloud vault ids differ".into());
        }
        let (read_etag, mut manifest) = cloud.read_manifest().await?;
        let plan = self.plan(&manifest).await?;
        self.upload_blobs(cloud, &plan).await?;
        let manifest = if plan.uploads.is_empty()
            && plan.remote_trash_moves.is_empty()
            && plan.conflicts.is_empty()
        {
            None
        } else {
            self.update_manifest(&mut manifest, &plan)?;
            Some(manifest)
        };
        Ok(PreparedSync {
            read_etag,
            plan,
            manifest,
        })
    }

    pub async fn finish_sync(
        &mut self,
        cloud: &Cloud,
        prepared: PreparedSync,
    ) -> TestResult<Result<SyncOutcome, StorageError>> {
        let PreparedSync {
            read_etag,
            plan,
            manifest,
        } = prepared;
        let etag = if let Some(manifest) = manifest {
            match cloud.commit_manifest(&manifest, read_etag).await? {
                Ok(etag) => Some(etag),
                Err(error) => return Ok(Err(error)),
            }
        } else {
            read_etag
        };
        let local = self.apply_local(cloud, &plan).await?;
        let base = snapshots(&local).await?;
        self.update_index(&base, etag.clone()).await?;
        self.local = local;
        self.base = base;
        self.last_etag.clone_from(&etag);
        Ok(Ok(SyncOutcome { plan, etag }))
    }

    async fn plan(&self, manifest: &VaultManifest) -> TestResult<SyncPlan> {
        let local = self.local_snapshots().await?;
        let remote: Vec<NodeSnapshot> = manifest
            .entries
            .iter()
            .map(|entry| NodeSnapshot {
                parent_dir: entry.parent_dir.clone(),
                name: entry.name.clone(),
                is_dir: entry.is_dir,
                content_hash: entry.blob_hash.clone(),
                size: entry.size,
                mtime_ns: entry.mtime_ns,
            })
            .collect();
        let planner = DefaultSyncPlanner::new(Arc::new(DefaultConflictNamer));
        match planner.plan(SyncPlanInput {
            vault_id: &self.vault_id,
            device_name: &self.name,
            local_entries: &local,
            base_entries: &self.base,
            remote_entries: &remote,
            safety_limits: SafetyThresholds {
                max_batch_create_count: usize::MAX,
                max_batch_upload_bytes: u64::MAX,
                max_batch_delete_count: usize::MAX,
            },
        }) {
            SyncPlanOutput::Ready(plan) => Ok(plan),
            SyncPlanOutput::Hold { reason, .. } => Err(format!("sync held: {reason:?}").into()),
        }
    }

    async fn upload_blobs(&self, cloud: &Cloud, plan: &SyncPlan) -> TestResult {
        for op in &plan.uploads {
            if !op.entry.is_dir {
                self.upload_file(cloud, &op.entry).await?;
            }
        }
        for op in &plan.conflicts {
            self.upload_file(cloud, &op.local_entry).await?;
        }
        Ok(())
    }

    async fn upload_file(&self, cloud: &Cloud, entry: &NodeSnapshot) -> TestResult {
        let Some(LocalItem::File(bytes)) = self.local.get(&entry.key()) else {
            return Err("planned upload has no local file".into());
        };
        let hash = cloud.upload_blob(bytes).await?;
        if entry.content_hash.as_ref() != Some(&hash) {
            return Err("uploaded content differs from planned hash".into());
        }
        Ok(())
    }

    fn update_manifest(&self, manifest: &mut VaultManifest, plan: &SyncPlan) -> TestResult {
        let now_ms = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        // Type replacements can delete and upload the same key, so removals go first.
        for op in &plan.remote_trash_moves {
            let entry = &op.entry;
            manifest
                .entries
                .retain(|item| item.key_tuple() != (&entry.parent_dir, &entry.name));
            if !entry.is_dir {
                let hash = entry.content_hash.clone().ok_or("trash file has no hash")?;
                manifest.trash.push(TrashEntry {
                    original_parent: entry.parent_dir.clone(),
                    original_name: entry.name.clone(),
                    blob_hash: hash,
                    size: entry.size,
                    deleted_at_ms: now_ms,
                });
            }
        }
        for op in &plan.uploads {
            upsert_manifest_entry(manifest, &op.entry)?;
        }
        for op in &plan.conflicts {
            let mut copy = op.local_entry.clone();
            copy.name.clone_from(&op.conflict_copy_name);
            upsert_manifest_entry(manifest, &copy)?;
        }
        manifest.sort_entries();
        manifest.updated_at_ms = now_ms;
        manifest.writer_device.clone_from(&self.name);
        Ok(())
    }

    async fn apply_local(
        &self,
        cloud: &Cloud,
        plan: &SyncPlan,
    ) -> TestResult<BTreeMap<EntryKey, LocalItem>> {
        let mut local = self.local.clone();
        for key in &plan.local_deletes {
            local.remove(key);
        }
        for op in &plan.conflicts {
            let item = local
                .remove(&op.local_entry.key())
                .ok_or("conflict local file is missing")?;
            local.insert(
                EntryKey::new(&op.local_entry.parent_dir, &op.conflict_copy_name),
                item,
            );
            download(cloud, &mut local, &op.remote_entry).await?;
        }
        for op in &plan.downloads {
            download(cloud, &mut local, &op.entry).await?;
        }
        Ok(local)
    }

    async fn update_index(&self, base: &[NodeSnapshot], etag: Option<ETag>) -> TestResult {
        let previous: BTreeMap<EntryKey, &NodeSnapshot> =
            self.base.iter().map(|entry| (entry.key(), entry)).collect();
        let current: BTreeMap<EntryKey, &NodeSnapshot> =
            base.iter().map(|entry| (entry.key(), entry)).collect();
        let mut mutations = Vec::new();
        for entry in base {
            if previous.get(&entry.key()).copied() != Some(entry) {
                mutations.push(IndexMutation::Upsert(EntryRecord {
                    parent_dir: entry.parent_dir.clone(),
                    name: entry.name.clone(),
                    is_dir: entry.is_dir,
                    base_hash: entry.content_hash.clone(),
                    local_hash: entry.content_hash.clone(),
                    size: entry.size,
                    mtime_ns: entry.mtime_ns,
                    status: SyncStatus::Synced,
                }));
            }
        }
        for key in previous.keys() {
            if !current.contains_key(key) {
                mutations.push(IndexMutation::Remove {
                    parent_dir: key.parent_dir.clone(),
                    name: key.name.clone(),
                });
            }
        }
        let index = Arc::clone(&self.index);
        let vault = self.vault_id.clone();
        tokio::task::spawn_blocking(move || {
            index.apply_batch(
                &vault,
                &mutations,
                etag.as_ref().map(|value| value.0.as_str()),
            )
        })
        .await??;
        Ok(())
    }
}

fn entry_key(parent: &str, name: &str) -> TestResult<EntryKey> {
    if name.is_empty() || name.contains('/') || name.contains('\\') {
        return Err("entry name must be a nonempty path component".into());
    }
    Ok(EntryKey::new(parent, name))
}

pub async fn hash(bytes: &[u8]) -> TestResult<TaggedHash> {
    let mut reader = bytes;
    Ok(Blake3Hasher::default().hash_stream(&mut reader).await?.hash)
}

async fn snapshots(local: &BTreeMap<EntryKey, LocalItem>) -> TestResult<Vec<NodeSnapshot>> {
    let mut entries = Vec::new();
    for (key, item) in local {
        let (is_dir, content_hash, size) = match item {
            LocalItem::Directory => (true, None, 0),
            LocalItem::File(bytes) => {
                (false, Some(hash(bytes).await?), u64::try_from(bytes.len())?)
            }
        };
        entries.push(NodeSnapshot {
            parent_dir: key.parent_dir.clone(),
            name: key.name.clone(),
            is_dir,
            content_hash,
            size,
            mtime_ns: 0,
        });
    }
    Ok(entries)
}

fn upsert_manifest_entry(manifest: &mut VaultManifest, entry: &NodeSnapshot) -> TestResult {
    if !entry.is_dir && entry.content_hash.is_none() {
        return Err("manifest file has no hash".into());
    }
    manifest
        .entries
        .retain(|item| item.key_tuple() != (&entry.parent_dir, &entry.name));
    manifest.entries.push(ManifestEntry {
        parent_dir: entry.parent_dir.clone(),
        name: entry.name.clone(),
        is_dir: entry.is_dir,
        blob_hash: entry.content_hash.clone(),
        size: entry.size,
        mtime_ns: entry.mtime_ns,
    });
    Ok(())
}

async fn download(
    cloud: &Cloud,
    local: &mut BTreeMap<EntryKey, LocalItem>,
    entry: &NodeSnapshot,
) -> TestResult {
    let item = if entry.is_dir {
        LocalItem::Directory
    } else {
        let expected = entry
            .content_hash
            .as_ref()
            .ok_or("download file has no hash")?;
        let bytes = cloud.read_blob(expected).await?;
        if hash(&bytes).await? != *expected {
            return Err("downloaded content hash mismatch".into());
        }
        LocalItem::File(bytes)
    };
    local.insert(entry.key(), item);
    Ok(())
}
