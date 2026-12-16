//! Regression contract tests for post-M7 audit fixes in `meari-engine`:
//! - P1-1: `missing_ancestor_dirs` collects R6-unchanged ancestor dirs for folder-only downloads
//!   (both empty remote subfolders and folders whose children are excluded by M7 rules).
//! - P1-2: Upload/commit staleness guard aborts manifest commit when upload exceeds safe window.
//! - P2-A: Mid-round ABA exclusion cycle (add rule -> edit file with identical size & mtime ->
//!   remove rule before `update_index`) strips stale `local_hash` via schema v5 `filter_gen`.
//!
//! Written by the lead before implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2/M3/M7 scenarios"
)]
mod round_support;

use std::fs::File;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use meari_core::index::StateIndex as _;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_engine::sync::{EngineError, SyncOutcome};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{Device, Fault, FaultStore, TestResult, VAULT};

fn memory() -> Arc<dyn ObjectStore> {
    Arc::new(InMemoryObjectStore::new())
}

fn overwrite_preserving_mtime(path: &Path, content: &[u8], mtime: SystemTime) -> bool {
    std::fs::write(path, content).is_ok()
        && File::options()
            .write(true)
            .open(path)
            .and_then(|file| file.set_modified(mtime))
            .is_ok()
}

// ---------------------------------------------------------------------------------------------
// P1-1: Folder-only download under locally deleted R6-protected ancestor directories

#[tokio::test]
async fn folder_only_download_recreates_r6_unchanged_ancestor_dirs_without_livelock() -> TestResult
{
    let store = memory();
    let a = Device::new("win-desktop", Arc::clone(&store))?;
    let b = Device::new("linux-laptop", Arc::clone(&store))?;

    // Sync keep.txt (prevents EmptyLocal safety hold) and a/b/old.txt across both devices.
    a.write("keep.txt", b"stay")?;
    a.write("a/b/old.txt", b"old")?;
    a.sync().await?;
    b.sync().await?;

    // Device A deletes the entire local `a/` tree.
    std::fs::remove_dir_all(a.path("a"))?;

    // Device B deletes old.txt and creates (1) an empty folder `a/b/empty/` and
    // (2) a folder `a/b/logs/` containing only `app.log` (which A excludes via M7 rule `*.log`).
    std::fs::remove_file(b.path("a/b/old.txt"))?;
    std::fs::create_dir_all(b.path("a/b/empty"))?;
    b.write("a/b/logs/app.log", b"excluded-on-a")?;
    b.sync().await?;

    a.index.add_exclusion(VAULT, "*.log")?;
    let report = a.sync().await?;
    assert_eq!(report.outcome, SyncOutcome::Completed);
    assert_eq!(
        report.skipped,
        Vec::new(),
        "no Undecidable or ChangedBeforeApply skips: {report:?}"
    );
    assert!(a.path("a/b/empty").is_dir(), "a/b/empty must exist locally");
    assert!(a.path("a/b/logs").is_dir(), "a/b/logs must exist locally");
    assert!(
        !a.path("a/b/logs/app.log").exists(),
        "excluded child must not download"
    );
    assert!(a.index.get_entry(VAULT, "", "a")?.is_some());
    assert!(a.index.get_entry(VAULT, "a", "b")?.is_some());
    assert!(a.index.get_entry(VAULT, "a/b", "empty")?.is_some());
    assert!(a.index.get_entry(VAULT, "a/b", "logs")?.is_some());
    assert!(
        a.index
            .get_vault(VAULT)?
            .ok_or("vault")?
            .last_etag
            .is_some(),
        "last_etag must advance cleanly"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// P1-2: Stale upload window aborts manifest commit before put_stream(manifest)

struct SlowUploadStore {
    inner: Arc<dyn ObjectStore>,
    advance_by: Duration,
    manifest_puts: Arc<AtomicUsize>,
}

#[async_trait]
impl ObjectStore for SlowUploadStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if key.starts_with("blobs/") {
            tokio::time::advance(self.advance_by).await;
        }
        if key.starts_with("vaults/") {
            self.manifest_puts.fetch_add(1, Ordering::SeqCst);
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

#[tokio::test(start_paused = true)]
async fn stale_upload_exceeding_commit_window_aborts_before_manifest_put() -> TestResult {
    let manifest_puts = Arc::new(AtomicUsize::new(0));
    let store: Arc<dyn ObjectStore> = Arc::new(SlowUploadStore {
        inner: memory(),
        advance_by: Duration::from_secs(3_601),
        manifest_puts: Arc::clone(&manifest_puts),
    });
    let a = Device::new("win-desktop", store)?;
    a.write("fresh.txt", b"data")?;

    let err = a
        .sync()
        .await
        .err()
        .ok_or("stale upload must not commit manifest")?;
    assert!(
        matches!(err, EngineError::Storage(StorageError::TransientNetwork(_))),
        "expected TransientNetwork for stale upload guard, got: {err:?}"
    );
    assert_eq!(
        manifest_puts.load(Ordering::SeqCst),
        0,
        "manifest put_stream must not be called after stale upload"
    );
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// P2-A: Mid-round ABA (add rule -> same size & mtime edit -> remove rule) strips local_hash

#[tokio::test]
async fn mid_round_aba_filter_cycle_strips_stale_local_hash_and_next_round_uploads() -> TestResult {
    let faults = Arc::new(FaultStore::new(memory()));
    let store: Arc<dyn ObjectStore> = Arc::<FaultStore>::clone(&faults);
    let a = Device::new("win-desktop", Arc::clone(&store))?;

    a.write("notes.txt", b"a")?;
    a.sync().await?;

    a.write("notes.txt", b"bbbb")?;
    let mtime = std::fs::metadata(a.path("notes.txt"))?.modified()?;
    let path = a.path("notes.txt");
    let index = Arc::clone(&a.index);
    let hook_ok = Arc::new(AtomicUsize::new(0));
    let hook_flag = Arc::clone(&hook_ok);
    faults.set(Fault::BeforeCommit(Box::new(move || {
        if index.add_exclusion(VAULT, "/notes.txt").is_ok()
            && overwrite_preserving_mtime(&path, b"cccc", mtime)
            && index.remove_exclusion(VAULT, "/notes.txt").is_ok()
        {
            hook_flag.store(1, Ordering::SeqCst);
        }
    })))?;

    let first = a.sync().await?;
    assert_eq!(first.outcome, SyncOutcome::Completed);
    assert_eq!(hook_ok.load(Ordering::SeqCst), 1, "ABA hook must succeed");

    let entry = a
        .index
        .get_entry(VAULT, "", "notes.txt")?
        .ok_or("missing notes.txt after ABA round")?;
    assert_eq!(
        entry.local_hash, None,
        "filter_gen mismatch must strip stale local_hash even when final rules match start"
    );

    let second = a.sync().await?;
    assert_eq!(second.uploaded, 1);
    let b = Device::new("linux-laptop", Arc::clone(&store))?;
    b.sync().await?;
    assert_eq!(b.read("notes.txt")?, b"cccc");
    Ok(())
}
