//! Contract tests for the M5 upload rule (docs/modules/daemon/interface.md §5 rule 5,
//! docs/plans/M5.md X1-2): a round skips uploading only the hashes that the commit attempt's
//! remote manifest already names, entries or trash, and uploads everything else again even when
//! the bucket holds it, so the blob gets a fresh date and GC's grace period protects it.
//! Written by the lead before the implementation; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared round support also serves the other round scenarios"
)]
mod round_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    CountingStore, Device, Fault, FaultStore, TestResult, blake, blob_key, encode, put_blob,
    remote_manifest,
};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// When the test bucket starts (Unix ms).
const T0: i64 = 1_765_500_000_000;
/// Ten days later: outside a seven-day grace period.
const T1: i64 = T0 + 10 * DAY_MS;

/// A memory store dated by a hand-moved clock that starts at `T0`, and the clock.
fn clocked() -> (Arc<InMemoryObjectStore>, Arc<AtomicI64>) {
    let clock = Arc::new(AtomicI64::new(T0));
    let reading = Arc::clone(&clock);
    let store = InMemoryObjectStore::with_clock(Arc::new(move || reading.load(Ordering::SeqCst)));
    (Arc::new(store), clock)
}

fn counting(memory: &Arc<InMemoryObjectStore>) -> Arc<CountingStore> {
    let inner: Arc<dyn ObjectStore> = Arc::<InMemoryObjectStore>::clone(memory);
    Arc::new(CountingStore::new(inner, Duration::ZERO))
}

/// The remote date of the blob holding `bytes`, if it exists and is dated.
async fn dated(store: &dyn ObjectStore, bytes: &[u8]) -> TestResult<Option<i64>> {
    Ok(store
        .head(&blob_key(bytes))
        .await?
        .and_then(|meta| meta.last_modified_ms))
}

/// Uploads of the blob holding `bytes` that reached the store since the last reset.
fn puts_of(counting: &CountingStore, bytes: &[u8]) -> TestResult<usize> {
    Ok(counting
        .counts()?
        .puts_by_key
        .get(&blob_key(bytes))
        .copied()
        .unwrap_or(0))
}

#[tokio::test]
async fn content_outside_the_remote_manifest_is_uploaded_again() -> TestResult {
    let (memory, clock) = clocked();
    let counting = counting(&memory);
    // Another vault, or a version overwritten long ago, left this content in the bucket.
    put_blob(memory.as_ref(), b"shared bytes").await?;
    assert_eq!(dated(memory.as_ref(), b"shared bytes").await?, Some(T0));

    clock.store(T1, Ordering::SeqCst);
    let a = Device::new(
        "win-desktop",
        Arc::<CountingStore>::clone(&counting) as Arc<dyn ObjectStore>,
    )?;
    a.write("copy.txt", b"shared bytes")?;
    a.sync().await?;
    assert_eq!(
        puts_of(&counting, b"shared bytes")?,
        1,
        "uploaded again although the bucket holds it"
    );
    assert_eq!(
        dated(memory.as_ref(), b"shared bytes").await?,
        Some(T1),
        "the fresh date lets GC's grace period protect it"
    );
    Ok(())
}

#[tokio::test]
async fn content_the_remote_manifest_names_is_not_uploaded() -> TestResult {
    let (memory, clock) = clocked();
    let counting = counting(&memory);
    let a = Device::new(
        "win-desktop",
        Arc::<CountingStore>::clone(&counting) as Arc<dyn ObjectStore>,
    )?;
    a.write("a.txt", b"kept bytes")?;
    a.write("old.txt", b"trashed bytes")?;
    a.sync().await?;
    a.remove("old.txt")?;
    let trashed = a.sync().await?;
    assert_eq!(
        trashed.remote_trashed, 1,
        "old.txt went to the remote trash"
    );

    clock.store(T1, Ordering::SeqCst);
    counting.reset()?;
    a.write("copy-of-a.txt", b"kept bytes")?; // named by a remote entry
    a.write("back-again.txt", b"trashed bytes")?; // named only by the remote trash
    let report = a.sync().await?;
    assert_eq!(report.uploaded, 2);
    assert_eq!(puts_of(&counting, b"kept bytes")?, 0, "an entry names it");
    assert_eq!(
        puts_of(&counting, b"trashed bytes")?,
        0,
        "the trash names it"
    );
    assert_eq!(
        dated(memory.as_ref(), b"kept bytes").await?,
        Some(T0),
        "not written again"
    );
    Ok(())
}

#[tokio::test]
async fn a_retried_commit_uploads_what_the_new_remote_no_longer_names() -> TestResult {
    // Advisor risk 1 (plans/M5.md): another device overwrites a file, which orphans its old blob,
    // while this device copies the old content based on the stale manifest. The first attempt may
    // skip the blob, but the retry must upload it, because the new remote no longer names it.
    let (memory, clock) = clocked();
    let counting = counting(&memory);
    let faults = Arc::new(FaultStore::new(
        Arc::<CountingStore>::clone(&counting) as Arc<dyn ObjectStore>
    ));
    let a = Device::new(
        "win-desktop",
        Arc::<FaultStore>::clone(&faults) as Arc<dyn ObjectStore>,
    )?;
    a.write("a.txt", b"old bytes")?;
    a.sync().await?;
    let (_, first) = remote_manifest(memory.as_ref())
        .await?
        .ok_or("the first commit")?;

    clock.store(T1, Ordering::SeqCst);
    a.write("b.txt", b"old bytes")?;
    put_blob(memory.as_ref(), b"new bytes").await?;
    let mut overwritten = first;
    overwritten.updated_at_ms += 1;
    overwritten.writer_device = "linux-laptop".to_owned();
    let entry = overwritten
        .entries
        .iter_mut()
        .find(|entry| entry.name == "a.txt")
        .ok_or("a.txt in the manifest")?;
    entry.blob_hash = Some(blake(b"new bytes"));
    entry.size = 9;
    faults.set(Fault::CompetingCommit(encode(&overwritten)?))?;
    counting.reset()?;
    let commits_before = faults.conditional_manifest_writes();

    a.sync().await?;
    assert_eq!(
        faults.conditional_manifest_writes(),
        commits_before + 2,
        "the first commit lost the race and the round tried again"
    );
    assert_eq!(
        puts_of(&counting, b"old bytes")?,
        1,
        "the retry uploads the blob the new remote no longer names"
    );
    assert_eq!(
        dated(memory.as_ref(), b"old bytes").await?,
        Some(T1),
        "fresh, so GC's grace period protects it"
    );
    let (_, last) = remote_manifest(memory.as_ref())
        .await?
        .ok_or("the final commit")?;
    assert!(
        last.entries
            .iter()
            .any(|entry| entry.name == "b.txt" && entry.blob_hash == Some(blake(b"old bytes"))),
        "b.txt points at the old content"
    );
    assert_eq!(
        a.read("a.txt")?,
        b"new bytes",
        "the other device's overwrite came down"
    );
    Ok(())
}

/// Counts `head` calls on blob keys and passes everything through.
struct BlobHeads {
    inner: Arc<dyn ObjectStore>,
    heads: AtomicUsize,
}

#[async_trait]
impl ObjectStore for BlobHeads {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        if key.starts_with("blobs/") {
            self.heads.fetch_add(1, Ordering::SeqCst);
        }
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

#[tokio::test]
async fn rounds_do_not_head_blobs_before_uploading() -> TestResult {
    let (memory, _) = clocked();
    let probe = Arc::new(BlobHeads {
        inner: memory,
        heads: AtomicUsize::new(0),
    });
    let a = Device::new(
        "win-desktop",
        Arc::<BlobHeads>::clone(&probe) as Arc<dyn ObjectStore>,
    )?;
    for index in 0..3 {
        a.write(&format!("{index}.txt"), format!("file {index}").as_bytes())?;
    }
    a.write("dup.txt", b"file 0")?;
    let report = a.sync().await?;
    assert_eq!(report.uploaded, 4);
    assert_eq!(
        probe.heads.load(Ordering::SeqCst),
        0,
        "the skip set comes from the manifest, not from the bucket"
    );
    Ok(())
}
