//! Contract tests for the M3-f follow-up fixes (docs/plans/M3.md M3-g): blob transfers bounded
//! by their permits without head-of-line blocking, downloads that stop mid-file on cancel, and
//! leftover engine temporary files kept out of every side and removed.

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2 and M3 round scenarios"
)]
mod round_support;

use std::future::Future;
use std::io::{self, Cursor};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, ready};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::daemon::{FilterContext, FilterDecision, PathFilter};
use meari_core::index::StateIndex as _;
use meari_core::model::{ManifestEntry, VaultManifest, manifest_object_key};
use meari_core::policy::SafetyThresholds;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_engine::round::SkipReason;
use meari_engine::sync::{
    EngineError, LARGE_TRANSFER_BYTES, RoundControl, SyncOutcome, SyncReport, TransferLimits,
};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{
    Device, TestResult, VAULT, blake, blob_key, encode, options, put_blob, remote_manifest,
    unlimited,
};
use tokio::io::{AsyncRead, AsyncReadExt as _, ReadBuf};
use tokio::sync::{Notify, watch};

const MIB: usize = 1024 * 1024;
const LARGE_FILES: u8 = 3;
const SMALL_FILES: usize = 10;

fn limits(all: usize, large: usize) -> RoundControl {
    RoundControl {
        transfers: TransferLimits::new(all, large),
        ..RoundControl::default()
    }
}

fn is_blob(key: &str) -> bool {
    key.starts_with("blobs/")
}

/// Holds every large blob transfer until `open` is called, and counts the small blob transfers
/// that went through meanwhile.
struct GateStore {
    inner: Arc<dyn ObjectStore>,
    open: watch::Sender<bool>,
    small_done: AtomicUsize,
}

impl GateStore {
    fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            open: watch::Sender::new(false),
            small_done: AtomicUsize::new(0),
        }
    }

    fn open(&self) {
        self.open.send_replace(true);
    }

    fn small_done(&self) -> usize {
        self.small_done.load(Ordering::SeqCst)
    }

    /// Waits for the gate when `size` makes the transfer large; returns whether it was large.
    async fn hold_if_large(&self, size: u64) -> Result<bool, StorageError> {
        if size < LARGE_TRANSFER_BYTES {
            return Ok(false);
        }
        self.open
            .subscribe()
            .wait_for(|open| *open)
            .await
            .map_err(|error| StorageError::Other(error.to_string()))?;
        Ok(true)
    }

    fn count_small<T>(&self, large: bool, result: &Result<T, StorageError>) {
        if !large && result.is_ok() {
            self.small_done.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl ObjectStore for GateStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        if !is_blob(key) {
            return self.inner.get_stream(key).await;
        }
        let size = self.inner.head(key).await?.map_or(0, |meta| meta.size);
        let large = self.hold_if_large(size).await?;
        let result = self.inner.get_stream(key).await;
        self.count_small(large, &result);
        result
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if !is_blob(key) {
            return self
                .inner
                .put_stream(key, body, content_len, condition)
                .await;
        }
        let large = self.hold_if_large(content_len).await?;
        let result = self
            .inner
            .put_stream(key, body, content_len, condition)
            .await;
        self.count_small(large, &result);
        result
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        self.inner.delete_batch(keys).await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        self.inner.list(prefix).await
    }
}

/// Large files first in key order (`a-large/`), then small ones (`b-small/`).
fn write_large_then_small(device: &Device) -> TestResult {
    for index in 0..LARGE_FILES {
        device.write(&format!("a-large/{index}.bin"), &vec![index; 8 * MIB + 1])?;
    }
    for index in 0..SMALL_FILES {
        device.write(
            &format!("b-small/{index:02}.txt"),
            format!("small file {index}").as_bytes(),
        )?;
    }
    Ok(())
}

/// Runs `round` while the gate holds the large transfers; once every small transfer went
/// through (or 10 seconds passed), opens the gate and lets the round finish. Returns the report
/// and how many small transfers went through while the gate was closed.
async fn run_behind_gate(
    round: impl Future<Output = Result<SyncReport, EngineError>>,
    gate: &GateStore,
) -> TestResult<(SyncReport, usize)> {
    let watch_small = async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while gate.small_done() < SMALL_FILES && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let while_held = gate.small_done();
        gate.open();
        while_held
    };
    let (report, while_held) = tokio::join!(round, watch_small);
    Ok((report?, while_held))
}

// ---------------------------------------------------------------------------------------------
// Transfer bounds (M3-g-01)

#[tokio::test]
async fn small_uploads_go_on_while_large_ones_wait() -> TestResult {
    let gate = Arc::new(GateStore::new(Arc::new(InMemoryObjectStore::new())));
    let a = Device::new("win-desktop", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    write_large_then_small(&a)?;

    let (report, while_held) = run_behind_gate(a.sync_controlled(&limits(4, 1)), &gate).await?;
    assert_eq!(
        while_held, SMALL_FILES,
        "every small upload goes through while the large ones are held"
    );
    assert_eq!(report.uploaded, 15, "13 files and 2 folders");
    Ok(())
}

#[tokio::test]
async fn small_downloads_go_on_while_large_ones_wait() -> TestResult {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    write_large_then_small(&a)?;
    a.sync().await?;

    let gate = Arc::new(GateStore::new(inner));
    let b = Device::new("linux-laptop", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    let (report, while_held) = run_behind_gate(b.sync_controlled(&limits(4, 1)), &gate).await?;
    assert_eq!(
        while_held, SMALL_FILES,
        "every small download goes through while the large ones are held"
    );
    assert_eq!(report.downloaded, 15, "13 files and 2 folders");
    assert_eq!(b.tree()?, a.tree()?);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Cancelling a download mid-file (M3-g-02)

/// How the next download of the armed blob stalls.
#[derive(Clone, Copy)]
enum Stall {
    /// `get_stream` never answers.
    Request,
    /// `get_stream` answers; the body hands out `prefix` bytes and then never more.
    Body { prefix: usize },
}

/// Stalls the next download of one blob (once) and says when the download got there.
struct StallStore {
    inner: Arc<dyn ObjectStore>,
    armed: Mutex<Option<(String, Stall)>>,
    reached: Arc<Notify>,
}

impl StallStore {
    fn new(inner: Arc<dyn ObjectStore>) -> Self {
        Self {
            inner,
            armed: Mutex::new(None),
            reached: Arc::new(Notify::new()),
        }
    }

    fn arm(&self, bytes: &[u8], stall: Stall) -> TestResult {
        *self.armed.lock().map_err(|_| "stall lock poisoned")? = Some((blob_key(bytes), stall));
        Ok(())
    }

    fn take(&self, key: &str) -> Result<Option<Stall>, StorageError> {
        let mut armed = self
            .armed
            .lock()
            .map_err(|_| StorageError::Other("stall lock poisoned".to_owned()))?;
        if armed.as_ref().is_some_and(|(wanted, _)| wanted == key) {
            return Ok(armed.take().map(|(_, stall)| stall));
        }
        Ok(None)
    }
}

#[async_trait]
impl ObjectStore for StallStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        match self.take(key)? {
            None => self.inner.get_stream(key).await,
            Some(Stall::Request) => {
                self.reached.notify_one();
                std::future::pending().await
            }
            Some(Stall::Body { prefix }) => {
                let (meta, mut body) = self.inner.get_stream(key).await?;
                let mut bytes = vec![0; prefix];
                body.read_exact(&mut bytes)
                    .await
                    .map_err(|error| StorageError::Other(error.to_string()))?;
                let body = StalledBody {
                    prefix: Cursor::new(bytes),
                    reached: Arc::clone(&self.reached),
                };
                Ok((meta, Box::pin(body)))
            }
        }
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

/// A body that hands out its prefix and then waits forever, like a stalled connection.
struct StalledBody {
    prefix: Cursor<Vec<u8>>,
    reached: Arc<Notify>,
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
        body.reached.notify_one();
        Poll::Pending
    }
}

/// Runs `round` and cancels it as soon as the armed download stalls. The round must then end
/// within 5 seconds.
async fn cancel_when_stalled(
    round: impl Future<Output = Result<SyncReport, EngineError>>,
    store: &StallStore,
    control: &RoundControl,
) -> TestResult<SyncReport> {
    let cancel = async {
        store.reached.notified().await;
        control.cancel.cancel();
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(round, cancel)
    })
    .await?;
    Ok(report?)
}

/// Vault-relative paths of the keys skipped with `reason`, in key order.
fn skipped_with(report: &SyncReport, reason: &SkipReason) -> Vec<String> {
    report
        .skipped
        .iter()
        .filter(|entry| &entry.reason == reason)
        .map(|entry| entry.key.to_rel_path())
        .collect()
}

/// Engine temporary files (`.meari-*.tmp`) anywhere under the vault.
fn engine_temporaries(device: &Device) -> TestResult<Vec<String>> {
    Ok(device
        .tree()?
        .into_keys()
        .filter(|path| {
            let name = path.rsplit('/').next().unwrap_or(path);
            // The engine names them in exactly this case.
            name.strip_prefix(".meari-")
                .and_then(|rest| rest.strip_suffix(".tmp"))
                .is_some()
        })
        .collect())
}

#[tokio::test]
async fn a_download_stalled_mid_file_stops_on_cancel_and_leaves_no_temporary_file() -> TestResult {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    let big = vec![7; 2 * MIB];
    a.write("big.bin", &big)?;
    a.sync().await?;

    let stall = Arc::new(StallStore::new(inner));
    let b = Device::new("linux-laptop", Arc::clone(&stall) as Arc<dyn ObjectStore>)?;
    stall.arm(&big, Stall::Body { prefix: 64 * 1024 })?;
    let control = limits(8, 2);
    let report = cancel_when_stalled(b.sync_controlled(&control), &stall, &control).await?;
    assert_eq!(skipped_with(&report, &SkipReason::Cancelled), ["big.bin"]);
    assert_eq!(report.downloaded, 0);
    assert!(!b.path("big.bin").exists());
    assert_eq!(engine_temporaries(&b)?, Vec::<String>::new());
    assert_eq!(b.last_etag()?, None, "a cancelled download keeps last_etag");

    let next = b.sync().await?;
    assert_eq!(next.downloaded, 1);
    assert_eq!(b.tree()?, a.tree()?);
    assert!(b.last_etag()?.is_some());
    Ok(())
}

#[tokio::test]
async fn a_download_whose_request_hangs_stops_on_cancel() -> TestResult {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    a.write("notes.txt", b"never answered")?;
    a.sync().await?;

    let stall = Arc::new(StallStore::new(inner));
    let b = Device::new("linux-laptop", Arc::clone(&stall) as Arc<dyn ObjectStore>)?;
    stall.arm(b"never answered", Stall::Request)?;
    let control = limits(8, 2);
    let report = cancel_when_stalled(b.sync_controlled(&control), &stall, &control).await?;
    assert_eq!(skipped_with(&report, &SkipReason::Cancelled), ["notes.txt"]);
    assert_eq!(engine_temporaries(&b)?, Vec::<String>::new());
    assert_eq!(b.last_etag()?, None);

    b.sync().await?;
    assert_eq!(b.read("notes.txt")?, b"never answered");
    Ok(())
}

#[tokio::test]
async fn a_cancelled_replacement_keeps_the_old_file_and_its_base_row() -> TestResult {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let a = Device::new("win-desktop", Arc::clone(&inner))?;
    let stall = Arc::new(StallStore::new(Arc::clone(&inner)));
    let b = Device::new("linux-laptop", Arc::clone(&stall) as Arc<dyn ObjectStore>)?;
    let old = vec![1; MIB];
    let new = vec![2; 2 * MIB];
    a.write("doc.bin", &old)?;
    a.sync().await?;
    b.sync().await?;
    let etag_before = b.last_etag()?;
    a.write("doc.bin", &new)?;
    a.sync().await?;

    stall.arm(&new, Stall::Body { prefix: 64 * 1024 })?;
    let control = limits(8, 2);
    let report = cancel_when_stalled(b.sync_controlled(&control), &stall, &control).await?;
    assert_eq!(skipped_with(&report, &SkipReason::Cancelled), ["doc.bin"]);
    assert_eq!(b.read("doc.bin")?, old, "the original file stays");
    assert_eq!(engine_temporaries(&b)?, Vec::<String>::new());
    let row = b.index.get_entry(VAULT, "", "doc.bin")?.ok_or("Base row")?;
    assert_eq!(row.base_hash, Some(blake(&old)), "the Base row stays");
    assert_eq!(b.last_etag()?, etag_before, "last_etag stays");

    b.sync().await?;
    assert_eq!(b.read("doc.bin")?, new);
    assert_eq!(b.last_etag()?, a.last_etag()?);
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Leftover engine temporary files (M3-g-03)

struct AllowAll;

impl PathFilter for AllowAll {
    fn evaluate(&self, _: &FilterContext<'_>) -> FilterDecision {
        FilterDecision::Allow
    }
}

/// A device whose path filter lets everything through, so only the engine keeps its own
/// temporary files out.
fn allow_all(name: &str, store: Arc<dyn ObjectStore>) -> TestResult<Device> {
    let mut device = Device::new(name, store)?;
    device.engine.path_filter = Arc::new(AllowAll);
    Ok(device)
}

/// Stores `manifest` as the vault's manifest, as if another client had committed it.
async fn overwrite_manifest(store: &dyn ObjectStore, manifest: &VaultManifest) -> TestResult {
    let bytes = encode(manifest)?;
    let len = u64::try_from(bytes.len())?;
    store
        .put_stream(
            &manifest_object_key(VAULT),
            Box::pin(Cursor::new(bytes)),
            len,
            WriteCondition::Unconditional,
        )
        .await?;
    Ok(())
}

#[tokio::test]
async fn leftover_engine_temporaries_are_removed_without_a_report() -> TestResult {
    let a = Device::new("win-desktop", Arc::new(InMemoryObjectStore::new()))?;
    a.write(".meari-ab12CD.tmp", b"half a download")?;
    a.write("sub/.meari-Xy9z01.tmp", b"half a download")?;
    a.write("sub/kept.txt", b"kept")?;
    a.write(".meari-notes.txt", b"not ours")?;
    a.write("report.tmp", b"not ours either")?;

    let report = a.sync().await?;
    assert_eq!(engine_temporaries(&a)?, Vec::<String>::new());
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(a.read(".meari-notes.txt")?, b"not ours");
    assert_eq!(
        a.read("report.tmp")?,
        b"not ours either",
        "filtered out, but never removed"
    );
    assert_eq!(a.read("sub/kept.txt")?, b"kept");
    Ok(())
}

#[tokio::test]
async fn engine_temporaries_stay_out_of_every_side_even_when_the_filter_allows_them() -> TestResult
{
    let store: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let a = allow_all("win-desktop", Arc::clone(&store))?;
    a.write(".meari-ab12CD.tmp", b"half a download")?;
    a.write(".meari-my-notes.tmp", b"looks like ours")?;
    a.write("real.txt", b"real")?;

    let report = a.sync().await?;
    assert_eq!(report.uploaded, 1, "only real.txt: {report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert!(!a.path(".meari-ab12CD.tmp").exists());
    assert_eq!(
        a.read(".meari-my-notes.tmp")?,
        b"looks like ours",
        "only the exact shape the engine creates is removed"
    );

    // An older client put an engine temporary into the manifest.
    let (_, mut manifest) = remote_manifest(store.as_ref()).await?.ok_or("manifest")?;
    let hash = put_blob(store.as_ref(), b"half a download").await?;
    manifest.entries.push(ManifestEntry {
        parent_dir: String::new(),
        name: ".meari-Qw12er.tmp".to_owned(),
        is_dir: false,
        blob_hash: Some(hash),
        size: 15,
        mtime_ns: 1_700_000_000_000_000_000,
    });
    manifest.sort_entries();
    manifest.updated_at_ms += 1;
    overwrite_manifest(store.as_ref(), &manifest).await?;

    let b = allow_all("linux-laptop", Arc::clone(&store))?;
    let fetched = b.sync().await?;
    assert_eq!(fetched.downloaded, 1, "only real.txt: {fetched:?}");
    assert!(!b.path(".meari-Qw12er.tmp").exists());
    let again = b.sync().await?;
    assert_eq!(again.remote_trashed, 0, "{again:?}");
    let (_, manifest) = remote_manifest(store.as_ref()).await?.ok_or("manifest")?;
    assert!(
        manifest
            .entries
            .iter()
            .any(|entry| entry.name == ".meari-Qw12er.tmp"),
        "left alone on the remote"
    );
    Ok(())
}

#[tokio::test]
async fn engine_temporaries_are_removed_when_the_round_waits_for_approval() -> TestResult {
    let a = Device::new("win-desktop", Arc::new(InMemoryObjectStore::new()))?;
    for index in 0..3 {
        a.write(&format!("f{index}.txt"), format!("file {index}").as_bytes())?;
    }
    a.write(".meari-ab12CD.tmp", b"half a download")?;
    let mut strict = options(&a.name);
    strict.safety_limits = SafetyThresholds {
        max_batch_create_count: 1,
        ..unlimited()
    };

    let report = a.sync_with(&strict).await?;
    assert!(
        matches!(report.outcome, SyncOutcome::NeedsApproval { .. }),
        "{report:?}"
    );
    assert!(!a.path(".meari-ab12CD.tmp").exists());
    assert_eq!(a.last_etag()?, None, "nothing was committed");
    assert!(
        a.index.list_entries(VAULT)?.is_empty(),
        "the index is unchanged"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_with_an_engine_temporary_name_is_left_alone() -> TestResult {
    let a = Device::new("win-desktop", Arc::new(InMemoryObjectStore::new()))?;
    a.write("target.txt", b"target")?;
    std::os::unix::fs::symlink("target.txt", a.path(".meari-link01.tmp"))?;

    a.sync().await?;
    let link = std::fs::symlink_metadata(a.path(".meari-link01.tmp"))?;
    assert!(link.file_type().is_symlink(), "the link stays");
    assert_eq!(a.read("target.txt")?, b"target", "its target stays");
    Ok(())
}
