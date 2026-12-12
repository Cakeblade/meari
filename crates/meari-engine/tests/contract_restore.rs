//! Contract tests for `SyncEngine::list_trash` and `SyncEngine::restore_from_trash` against a
//! store (docs/modules/daemon/interface.md §7, docs/plans/M4.md M4-a): one commit per batch,
//! the conditional commit under contention and lost replies, missing blobs, refusals before any
//! read, cancellation, and how a restore meets rounds and holds.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared round support also serves the transfer counting tests"
)]
mod round_support;

use std::io::Cursor;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::builtin::DefaultConflictNamer;
use meari_core::index::RemoteIdentity;
use meari_core::model::{EntryKey, ManifestEntry, TrashEntry, VaultManifest, manifest_object_key};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_engine::restore::{
    RestoreError, RestoreOptions, RestoreReport, RestoreStatus, TrashRef, plan_restore,
};
use meari_engine::sync::{SyncOutcome, SyncReport};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    Device, Fault, FaultStore, TestResult, VAULT, blake, blob_key, encode, options, put_blob,
    remote_identity, remote_manifest,
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const WAIT: Duration = Duration::from_secs(10);

fn restore_options(device: &str) -> RestoreOptions {
    RestoreOptions {
        device_name: device.to_owned(),
        remote: remote_identity(),
    }
}

async fn restore(device: &Device, items: &[TrashRef]) -> Result<RestoreReport, RestoreError> {
    device
        .engine
        .restore_from_trash(
            VAULT,
            &restore_options(&device.name),
            items,
            &CancellationToken::new(),
        )
        .await
}

fn reference(entry: &TrashEntry) -> TrashRef {
    TrashRef {
        original_parent: entry.original_parent.clone(),
        original_name: entry.original_name.clone(),
        deleted_at_ms: entry.deleted_at_ms,
    }
}

fn statuses(report: &RestoreReport) -> Vec<RestoreStatus> {
    report
        .items
        .iter()
        .map(|item| item.status.clone())
        .collect()
}

fn restored(parent: &str, name: &str) -> RestoreStatus {
    RestoreStatus::Restored {
        key: EntryKey::new(parent, name),
    }
}

fn file_names(manifest: &VaultManifest) -> Vec<String> {
    manifest
        .entries
        .iter()
        .filter(|entry| !entry.is_dir)
        .map(|entry| entry.name.clone())
        .collect()
}

async fn current(store: &dyn ObjectStore) -> TestResult<(ETag, VaultManifest)> {
    remote_manifest(store)
        .await?
        .ok_or_else(|| "no remote manifest".into())
}

async fn put_manifest(store: &dyn ObjectStore, manifest: &VaultManifest) -> TestResult<ETag> {
    let bytes = encode(manifest)?;
    let len = u64::try_from(bytes.len())?;
    Ok(store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes)),
            len,
            WriteCondition::Unconditional,
        )
        .await?)
}

/// Device `win-desktop` uploads `files`, deletes them, and syncs again, so they sit in the
/// remote trash. Returns the device and the trash references in `files` order.
async fn trashed_files(
    store: Arc<dyn ObjectStore>,
    files: &[(&str, &[u8])],
) -> TestResult<(Device, Vec<TrashRef>)> {
    let device = Device::new("win-desktop", store)?;
    for (name, bytes) in files {
        device.write(name, bytes)?;
    }
    device.sync().await?;
    for (name, _) in files {
        device.remove(name)?;
    }
    // Deleting every file holds the round (EmptyLocal); approve that exact plan.
    if let SyncOutcome::NeedsApproval { token, .. } = device.sync().await?.outcome {
        let mut approved = options(&device.name);
        approved.accept_token = Some(token);
        device.sync_with(&approved).await?;
    }
    let (_, manifest) = current(device.engine.store.as_ref()).await?;
    let mut references = Vec::new();
    for (name, _) in files {
        let entry = manifest
            .trash
            .iter()
            .find(|entry| entry.original_parent.is_empty() && entry.original_name == *name)
            .ok_or_else(|| format!("{name} is not in the trash"))?;
        references.push(reference(entry));
    }
    Ok((device, references))
}

// ---------------------------------------------------------------------------------------------
// A store that counts manifest reads and can fail or hold blob checks

#[derive(Default)]
struct Probe {
    manifest_gets: AtomicUsize,
    manifest_puts: AtomicUsize,
    blob_heads: AtomicUsize,
    fail_blob_heads: AtomicBool,
    hold_blob_heads: AtomicBool,
    /// Notified when a held blob check starts.
    held: Notify,
}

struct ProbeStore {
    inner: Arc<dyn ObjectStore>,
    probe: Arc<Probe>,
}

fn is_manifest(key: &str) -> bool {
    key == manifest_object_key(VAULT)
}

#[async_trait]
impl ObjectStore for ProbeStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        if key.starts_with("blobs/") {
            self.probe.blob_heads.fetch_add(1, Ordering::SeqCst);
            if self.probe.fail_blob_heads.load(Ordering::SeqCst) {
                return Err(StorageError::TransientNetwork(
                    "blob check failed".to_owned(),
                ));
            }
            if self.probe.hold_blob_heads.load(Ordering::SeqCst) {
                self.probe.held.notify_one();
                std::future::pending::<()>().await;
            }
        }
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        if is_manifest(key) {
            self.probe.manifest_gets.fetch_add(1, Ordering::SeqCst);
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
        if is_manifest(key) {
            self.probe.manifest_puts.fetch_add(1, Ordering::SeqCst);
        }
        self.inner
            .put_stream(key, body, content_len, condition)
            .await
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.inner.list(prefix).await
    }
}

fn probe_store() -> (Arc<dyn ObjectStore>, Arc<Probe>) {
    let probe = Arc::new(Probe::default());
    let store = ProbeStore {
        inner: Arc::new(InMemoryObjectStore::new()),
        probe: Arc::clone(&probe),
    };
    (Arc::new(store), probe)
}

fn fault_store() -> Arc<FaultStore> {
    Arc::new(FaultStore::new(Arc::new(InMemoryObjectStore::new())))
}

// ---------------------------------------------------------------------------------------------
// Listing

#[tokio::test]
async fn the_trash_lists_newest_first_with_the_manifest_etag() -> TestResult {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let device = Device::new("win-desktop", Arc::clone(&store))?;

    let empty = device.engine.list_trash(VAULT, &remote_identity()).await?;
    assert!(empty.entries.is_empty(), "{:?}", empty.entries);
    assert_eq!(empty.etag, None, "no manifest yet");

    let entry = |parent: &str, name: &str, deleted_at_ms: i64| TrashEntry {
        original_parent: parent.to_owned(),
        original_name: name.to_owned(),
        blob_hash: blake(name.as_bytes()),
        size: 1,
        deleted_at_ms,
    };
    let manifest = VaultManifest {
        updated_at_ms: 5_000,
        writer_device: "mac-laptop".to_owned(),
        entries: Vec::new(),
        trash: vec![
            entry("b", "x.txt", 1_000),
            entry("", "new.txt", 3_000),
            entry("a", "y.txt", 1_000),
            entry("a", "x.txt", 1_000),
        ],
    };
    let etag = put_manifest(store.as_ref(), &manifest).await?;

    let listing = device.engine.list_trash(VAULT, &remote_identity()).await?;
    assert_eq!(
        listing.entries,
        [
            entry("", "new.txt", 3_000),
            entry("a", "x.txt", 1_000),
            entry("a", "y.txt", 1_000),
            entry("b", "x.txt", 1_000),
        ]
    );
    assert_eq!(listing.etag, Some(etag));
    Ok(())
}

#[tokio::test]
async fn listing_refuses_an_unknown_vault_and_another_remote_before_reading() -> TestResult {
    let (store, probe) = probe_store();
    let device = Device::new("win-desktop", store)?;

    let result = device
        .engine
        .list_trash("not-registered", &remote_identity())
        .await;
    assert!(
        matches!(&result, Err(RestoreError::VaultNotFound(id)) if id == "not-registered"),
        "{result:?}"
    );
    let other = RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "other-bucket");
    let result = device.engine.list_trash(VAULT, &other).await;
    assert!(
        matches!(result, Err(RestoreError::RemoteMismatch { .. })),
        "{result:?}"
    );
    assert_eq!(probe.manifest_gets.load(Ordering::SeqCst), 0);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Restoring a batch

#[tokio::test]
async fn a_batch_is_one_commit_and_other_devices_receive_it() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) =
        trashed_files(Arc::clone(&shared), &[("a.txt", b"a"), ("b.txt", b"b")]).await?;
    let b = Device::new("mac-laptop", shared)?;
    let (before_etag, before) = current(store.as_ref()).await?;
    let a_last_etag = a.last_etag()?;
    let writes = store.conditional_manifest_writes();

    let report = restore(&a, &items).await?;

    assert_eq!(
        statuses(&report),
        [restored("", "a.txt"), restored("", "b.txt")]
    );
    assert_eq!(
        store.conditional_manifest_writes(),
        writes + 1,
        "one commit"
    );
    let (etag, after) = current(store.as_ref()).await?;
    assert_ne!(etag, before_etag);
    assert_eq!(report.final_etag, Some(etag));
    assert_eq!(file_names(&after), ["a.txt", "b.txt"]);
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    assert!(after.updated_at_ms > before.updated_at_ms);
    assert_eq!(after.writer_device, "win-desktop");
    assert_eq!(a.last_etag()?, a_last_etag, "the local index is untouched");
    assert!(!a.path("a.txt").exists(), "local files are untouched");

    let received = b.sync().await?;
    assert_eq!(received.downloaded, 2);
    assert_eq!(b.read("a.txt")?, b"a");
    assert_eq!(b.read("b.txt")?, b"b");
    let own = a.sync().await?;
    assert_eq!(
        own.downloaded, 2,
        "the restoring device receives it like any other"
    );
    assert_eq!(a.read("b.txt")?, b"b");
    Ok(())
}

#[tokio::test]
async fn a_competing_commit_is_reread_and_both_changes_survive() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(shared, &[("old.pdf", b"old")]).await?;
    let (_, mut competing) = current(store.as_ref()).await?;
    let other = put_blob(store.as_ref(), b"other").await?;
    competing.entries.push(ManifestEntry {
        parent_dir: String::new(),
        name: "other.txt".to_owned(),
        is_dir: false,
        blob_hash: Some(other),
        size: 5,
        mtime_ns: 1,
    });
    competing.sort_entries();
    competing.updated_at_ms += 1;
    competing.writer_device = "mac-laptop".to_owned();
    let writes = store.conditional_manifest_writes();
    store.set(Fault::CompetingCommit(encode(&competing)?))?;

    let report = restore(&a, &items).await?;

    assert_eq!(statuses(&report), [restored("", "old.pdf")]);
    assert_eq!(store.conditional_manifest_writes(), writes + 2);
    let (etag, after) = current(store.as_ref()).await?;
    assert_eq!(report.final_etag, Some(etag));
    assert_eq!(file_names(&after), ["old.pdf", "other.txt"]);
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    assert!(after.updated_at_ms > competing.updated_at_ms);
    Ok(())
}

#[tokio::test]
async fn an_item_another_device_restored_first_is_not_found() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(shared, &[("old.pdf", b"old")]).await?;
    let (_, before) = current(store.as_ref()).await?;
    let other = plan_restore(
        &before,
        &items,
        &std::collections::BTreeSet::new(),
        &DefaultConflictNamer,
        "mac-laptop",
        before.updated_at_ms + 1,
    );
    let competing = other.manifest.ok_or("the other device restores it")?;
    store.set(Fault::CompetingCommit(encode(&competing)?))?;

    let report = restore(&a, &items).await?;

    assert_eq!(statuses(&report), [RestoreStatus::NotFound]);
    assert_eq!(report.final_etag, None, "nothing of ours was committed");
    let (_, after) = current(store.as_ref()).await?;
    assert_eq!(after, competing, "no second copy");
    Ok(())
}

#[tokio::test]
async fn the_same_item_restored_twice_at_once_succeeds_once() -> TestResult {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let (a, items) = trashed_files(Arc::clone(&store), &[("old.pdf", b"old")]).await?;
    let b = Device::new("mac-laptop", Arc::clone(&store))?;

    let (first, second) = tokio::join!(restore(&a, &items), restore(&b, &items));

    let mut results = vec![statuses(&first?), statuses(&second?)];
    results.sort_by_key(|found| matches!(found.as_slice(), [RestoreStatus::NotFound]));
    assert_eq!(
        results,
        [vec![restored("", "old.pdf")], vec![RestoreStatus::NotFound]]
    );
    let (_, after) = current(store.as_ref()).await?;
    assert_eq!(file_names(&after), ["old.pdf"]);
    Ok(())
}

#[tokio::test]
async fn a_lost_commit_reply_is_reported_as_success() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(shared, &[("old.pdf", b"old")]).await?;
    let writes = store.conditional_manifest_writes();
    store.set(Fault::LoseCommitReply(StorageError::TransientNetwork(
        "connection reset".to_owned(),
    )))?;

    let report = restore(&a, &items).await?;

    assert_eq!(statuses(&report), [restored("", "old.pdf")]);
    assert_eq!(
        store.conditional_manifest_writes(),
        writes + 1,
        "not written twice"
    );
    let (etag, after) = current(store.as_ref()).await?;
    assert_eq!(report.final_etag, Some(etag));
    assert_eq!(file_names(&after), ["old.pdf"]);
    Ok(())
}

#[tokio::test]
async fn a_failed_commit_on_an_unmoved_remote_is_not_retried() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(shared, &[("old.pdf", b"old")]).await?;
    let (before_etag, _) = current(store.as_ref()).await?;
    let writes = store.conditional_manifest_writes();
    store.set(Fault::FailCommit(StorageError::TransientNetwork(
        "timed out".to_owned(),
    )))?;

    let result = restore(&a, &items).await;

    assert!(
        matches!(result, Err(RestoreError::Storage(_))),
        "{result:?}"
    );
    assert_eq!(store.conditional_manifest_writes(), writes + 1);
    assert_eq!(current(store.as_ref()).await?.0, before_etag);
    Ok(())
}

#[tokio::test]
async fn repeated_contention_gives_up_after_three_commits() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(shared, &[("old.pdf", b"old")]).await?;
    let (before_etag, _) = current(store.as_ref()).await?;
    let writes = store.conditional_manifest_writes();
    store.set(Fault::RejectCommits)?;

    let result = restore(&a, &items).await;

    assert!(
        matches!(result, Err(RestoreError::CommitContention { attempts: 3 })),
        "{result:?}"
    );
    assert_eq!(store.conditional_manifest_writes(), writes + 3);
    assert_eq!(current(store.as_ref()).await?.0, before_etag);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Blobs

#[tokio::test]
async fn a_missing_blob_is_left_out_of_the_commit() -> TestResult {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let (a, items) = trashed_files(Arc::clone(&store), &[("a.txt", b"a"), ("b.txt", b"b")]).await?;
    store.delete_batch(&[blob_key(b"a")]).await?;

    let report = restore(&a, &items).await?;

    assert_eq!(
        statuses(&report),
        [RestoreStatus::BlobMissing, restored("", "b.txt")]
    );
    let (_, after) = current(store.as_ref()).await?;
    assert_eq!(file_names(&after), ["b.txt"]);
    assert_eq!(
        after
            .trash
            .iter()
            .map(|entry| entry.original_name.as_str())
            .collect::<Vec<_>>(),
        ["a.txt"]
    );
    Ok(())
}

#[tokio::test]
async fn a_blob_check_error_other_than_absence_commits_nothing() -> TestResult {
    let (store, probe) = probe_store();
    let (a, items) = trashed_files(Arc::clone(&store), &[("old.pdf", b"old")]).await?;
    let (before_etag, _) = current(store.as_ref()).await?;
    let puts = probe.manifest_puts.load(Ordering::SeqCst);
    probe.fail_blob_heads.store(true, Ordering::SeqCst);

    let result = restore(&a, &items).await;

    assert!(
        matches!(result, Err(RestoreError::Storage(_))),
        "{result:?}"
    );
    assert_eq!(probe.manifest_puts.load(Ordering::SeqCst), puts);
    assert_eq!(current(store.as_ref()).await?.0, before_etag);
    Ok(())
}

#[tokio::test]
async fn each_blob_is_checked_once_per_restore() -> TestResult {
    let (store, probe) = probe_store();
    // Same content under two names: one blob, two trash entries.
    let (a, items) = trashed_files(
        Arc::clone(&store),
        &[("a.txt", b"same"), ("b.txt", b"same")],
    )
    .await?;
    let heads = probe.blob_heads.load(Ordering::SeqCst);

    let report = restore(&a, &items).await?;

    assert_eq!(
        statuses(&report),
        [restored("", "a.txt"), restored("", "b.txt")]
    );
    assert_eq!(probe.blob_heads.load(Ordering::SeqCst), heads + 1);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Refusals and cancellation

#[tokio::test]
async fn without_a_manifest_every_item_is_not_found() -> TestResult {
    let (store, probe) = probe_store();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let items = [TrashRef {
        original_parent: String::new(),
        original_name: "old.pdf".to_owned(),
        deleted_at_ms: 1_000,
    }];

    let report = restore(&a, &items).await?;

    assert_eq!(statuses(&report), [RestoreStatus::NotFound]);
    assert_eq!(report.final_etag, None);
    assert_eq!(probe.manifest_puts.load(Ordering::SeqCst), 0);
    assert!(remote_manifest(store.as_ref()).await?.is_none());
    Ok(())
}

#[tokio::test]
async fn refusals_come_before_reading_the_manifest() -> TestResult {
    let (store, probe) = probe_store();
    let (a, items) = trashed_files(Arc::clone(&store), &[("old.pdf", b"old")]).await?;
    let gets = probe.manifest_gets.load(Ordering::SeqCst);
    let never = CancellationToken::new();

    let mut other = restore_options(&a.name);
    other.remote = RemoteIdentity::new("https://example.r2.cloudflarestorage.com", "other-bucket");
    let result = a
        .engine
        .restore_from_trash(VAULT, &other, &items, &never)
        .await;
    assert!(
        matches!(result, Err(RestoreError::RemoteMismatch { .. })),
        "{result:?}"
    );

    let result = a
        .engine
        .restore_from_trash(VAULT, &restore_options("bad:name"), &items, &never)
        .await;
    assert!(
        matches!(&result, Err(RestoreError::InvalidDeviceName { name, .. }) if name == "bad:name"),
        "{result:?}"
    );

    let result = a
        .engine
        .restore_from_trash("not-registered", &restore_options(&a.name), &items, &never)
        .await;
    assert!(
        matches!(&result, Err(RestoreError::VaultNotFound(id)) if id == "not-registered"),
        "{result:?}"
    );
    assert_eq!(probe.manifest_gets.load(Ordering::SeqCst), gets);
    Ok(())
}

#[tokio::test]
async fn a_cancelled_restore_changes_nothing() -> TestResult {
    let (store, probe) = probe_store();
    let (a, items) = trashed_files(Arc::clone(&store), &[("old.pdf", b"old")]).await?;
    let (before_etag, _) = current(store.as_ref()).await?;
    let puts = probe.manifest_puts.load(Ordering::SeqCst);

    let cancelled = CancellationToken::new();
    cancelled.cancel();
    let result = a
        .engine
        .restore_from_trash(VAULT, &restore_options(&a.name), &items, &cancelled)
        .await;
    assert!(matches!(result, Err(RestoreError::Cancelled)), "{result:?}");

    // Cancelled while a blob check is in flight: the check is dropped, not awaited.
    probe.hold_blob_heads.store(true, Ordering::SeqCst);
    let cancel = CancellationToken::new();
    let held_options = restore_options(&a.name);
    let restoring = a
        .engine
        .restore_from_trash(VAULT, &held_options, &items, &cancel);
    let cancelling = async {
        probe.held.notified().await;
        cancel.cancel();
    };
    let (result, ()) =
        tokio::time::timeout(WAIT, async { tokio::join!(restoring, cancelling) }).await?;
    assert!(matches!(result, Err(RestoreError::Cancelled)), "{result:?}");

    assert_eq!(probe.manifest_puts.load(Ordering::SeqCst), puts);
    assert_eq!(current(store.as_ref()).await?.0, before_etag);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Rounds and holds (§7 "라운드·보류와의 관계")

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_round_that_meets_a_restore_at_its_commit_rereads_and_receives_it() -> TestResult {
    let store = fault_store();
    let shared: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&store);
    let (a, items) = trashed_files(Arc::clone(&shared), &[("old.pdf", b"old")]).await?;
    let restorer = Arc::new(Device::new("mac-laptop", shared)?);
    let restored_report = Arc::new(Mutex::new(None));

    // The round uploads, so it commits; the restore commits first, right before it.
    a.write("new.txt", b"new")?;
    let (hook_restorer, hook_report) = (Arc::clone(&restorer), Arc::clone(&restored_report));
    store.set(Fault::BeforeCommit(Box::new(move || {
        let report = tokio::task::block_in_place(|| {
            tokio::runtime::Handle::current().block_on(restore(&hook_restorer, &items))
        });
        if let Ok(mut slot) = hook_report.lock() {
            *slot = Some(report);
        }
    })))?;

    let round: SyncReport = a.sync().await?;

    let report = restored_report
        .lock()
        .map_err(|_| "poisoned")?
        .take()
        .ok_or("the restore ran")??;
    assert_eq!(statuses(&report), [restored("", "old.pdf")]);
    assert!(matches!(round.outcome, SyncOutcome::Completed));
    assert_eq!((round.uploaded, round.downloaded), (1, 1));
    assert_eq!(a.read("old.pdf")?, b"old");
    let (_, after) = current(store.as_ref()).await?;
    assert_eq!(file_names(&after), ["new.txt", "old.pdf"]);
    assert!(after.trash.is_empty(), "{:?}", after.trash);
    Ok(())
}

#[tokio::test]
async fn a_restore_while_held_makes_the_old_approval_token_stale() -> TestResult {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let (a, items) = trashed_files(Arc::clone(&store), &[("old.pdf", b"old")]).await?;
    for name in ["1.txt", "2.txt", "3.txt"] {
        a.write(name, name.as_bytes())?;
    }
    a.sync().await?;
    let mut strict = options(&a.name);
    strict.safety_limits = SafetyThresholds {
        max_batch_delete_count: 1,
        ..round_support::unlimited()
    };
    a.remove("1.txt")?;
    a.remove("2.txt")?;
    let held = a.sync_with(&strict).await?;
    let SyncOutcome::NeedsApproval {
        token: old_token, ..
    } = held.outcome
    else {
        return Err(format!("expected a hold: {held:?}").into());
    };

    let report = restore(&a, &items).await?;
    assert_eq!(statuses(&report), [restored("", "old.pdf")]);
    let (restored_etag, _) = current(store.as_ref()).await?;

    strict.accept_token = Some(old_token.clone());
    let stale = a.sync_with(&strict).await?;
    let SyncOutcome::NeedsApproval {
        token: new_token, ..
    } = stale.outcome
    else {
        return Err(format!("the old token must not run the new plan: {stale:?}").into());
    };
    assert_ne!(new_token, old_token);
    assert_eq!(
        current(store.as_ref()).await?.0,
        restored_etag,
        "nothing applied"
    );
    assert!(!a.path("old.pdf").exists());

    strict.accept_token = Some(new_token);
    let done = a.sync_with(&strict).await?;
    assert!(matches!(done.outcome, SyncOutcome::Completed), "{done:?}");
    assert_eq!((done.remote_trashed, done.downloaded), (2, 1));
    assert_eq!(a.read("old.pdf")?, b"old");
    Ok(())
}
