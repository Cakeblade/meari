//! Contract tests for counting transfers in flight (docs/modules/daemon/interface.md §5 "전송 수
//! 세기", M4-c): `TransferLimits::active` counts each upload (its blob `PUT`, M5) and each
//! download from the moment it holds its permits until it releases them, never a job still
//! waiting for a permit, and shares one count across clones. Errors and cancellation leave no
//! count behind.
//! Written by the lead; workers must not edit this file.

#[expect(
    dead_code,
    reason = "The shared round support also serves the M2 and M3 round scenarios"
)]
mod round_support;

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use meari_core::api::ActiveTransfers;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, ObjectInfo, ObjectStore, StorageError, WriteCondition,
};
use meari_engine::sync::{RoundControl, TransferLimits};
use meari_storage::memory::InMemoryObjectStore;
use round_support::{Device, TestResult};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const MIB: usize = 1024 * 1024;
const WAIT: Duration = Duration::from_secs(10);

/// Which blob requests the gate holds.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Blob `PUT`: an upload, which holds its permits by then. Uploads stopped checking with a
    /// blob `HEAD` first in M5 (daemon interface §5 rule 5).
    Puts,
    /// Blob `GET`: a download.
    Gets,
    /// Blob uploads fail at once instead of being held.
    FailPuts,
}

/// Holds the chosen blob requests until `open`, and counts how many are waiting at the gate.
struct GateStore {
    inner: Arc<dyn ObjectStore>,
    hold: Hold,
    open: watch::Sender<bool>,
    waiting: AtomicUsize,
}

impl GateStore {
    fn new(inner: Arc<dyn ObjectStore>, hold: Hold) -> Arc<Self> {
        Arc::new(Self {
            inner,
            hold,
            open: watch::Sender::new(false),
            waiting: AtomicUsize::new(0),
        })
    }

    fn open(&self) {
        self.open.send_replace(true);
    }

    fn waiting(&self) -> usize {
        self.waiting.load(Ordering::SeqCst)
    }

    async fn pass(&self, held: Hold, key: &str) -> Result<(), StorageError> {
        if self.hold != held || !key.starts_with("blobs/") {
            return Ok(());
        }
        self.waiting.fetch_add(1, Ordering::SeqCst);
        let result = self
            .open
            .subscribe()
            .wait_for(|open| *open)
            .await
            .map(|_| ());
        self.waiting.fetch_sub(1, Ordering::SeqCst);
        result.map_err(|error| StorageError::Other(error.to_string()))
    }
}

#[async_trait]
impl ObjectStore for GateStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        self.inner.head(key).await
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        self.pass(Hold::Gets, key).await?;
        self.inner.get_stream(key).await
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if self.hold == Hold::FailPuts && key.starts_with("blobs/") {
            return Err(StorageError::Other("injected upload failure".to_owned()));
        }
        self.pass(Hold::Puts, key).await?;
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

fn control(limits: &TransferLimits) -> RoundControl {
    RoundControl {
        transfers: limits.clone(),
        ..RoundControl::default()
    }
}

fn counts(uploading: usize, downloading: usize) -> ActiveTransfers {
    ActiveTransfers {
        uploading,
        downloading,
    }
}

/// Waits (real time, at most `WAIT`) until `ready` holds.
async fn eventually(what: &str, ready: impl Fn() -> bool) -> TestResult {
    let deadline = tokio::time::Instant::now() + WAIT;
    while !ready() {
        if tokio::time::Instant::now() >= deadline {
            return Err(format!("timed out waiting until {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Ok(())
}

/// Runs `round` next to `check`, which looks at the counts while the gate is closed and must
/// open it before it returns.
async fn alongside<R: Future>(
    round: R,
    check: impl Future<Output = TestResult>,
) -> TestResult<R::Output> {
    let (output, checked) = tokio::join!(round, check);
    checked?;
    Ok(output)
}

fn write_files(device: &Device, count: usize) -> TestResult {
    for index in 0..count {
        device.write(
            &format!("docs/{index:02}.txt"),
            format!("file {index}").as_bytes(),
        )?;
    }
    Ok(())
}

/// A device whose remote already holds `count` files, and a second device behind a gate on the
/// same remote that has not downloaded them yet.
async fn downloader(count: usize, hold: Hold) -> TestResult<(Device, Arc<GateStore>)> {
    let inner: Arc<dyn ObjectStore> = Arc::new(InMemoryObjectStore::new());
    let uploader = Device::new("pc-a", Arc::clone(&inner))?;
    write_files(&uploader, count)?;
    uploader.sync().await?;
    let gate = GateStore::new(inner, hold);
    let device = Device::new("pc-b", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    Ok((device, gate))
}

// ---------------------------------------------------------------------------------------------
// Counting

#[tokio::test]
async fn idle_limits_count_nothing() {
    let limits = TransferLimits::new(8, 2);
    assert_eq!(limits.active(), counts(0, 0));
    assert_eq!(TransferLimits::default().active(), counts(0, 0));
}

#[tokio::test]
async fn an_upload_counts_from_its_permit_and_waiting_ones_do_not() -> TestResult {
    let gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::Puts);
    let device = Device::new("pc-a", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    write_files(&device, 5)?;
    let limits = TransferLimits::new(3, 1);

    let report = alongside(device.sync_controlled(&control(&limits)), async {
        eventually("three uploads hold their permits", || gate.waiting() == 3).await?;
        assert_eq!(
            limits.active(),
            counts(3, 0),
            "the blob HEAD of an upload already counts; the two waiting for a permit do not"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(limits.active(), counts(3, 0), "no more than the permits");
        gate.open();
        Ok(())
    })
    .await??;
    assert_eq!(report.uploaded, 6, "five files and their folder");
    assert_eq!(
        limits.active(),
        counts(0, 0),
        "every count goes with its permit"
    );
    Ok(())
}

#[tokio::test]
async fn a_large_upload_counts_once() -> TestResult {
    let gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::Puts);
    let device = Device::new("pc-a", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    device.write("big.bin", &vec![7; 8 * MIB + 1])?;
    write_files(&device, 2)?;
    let limits = TransferLimits::new(4, 1);

    alongside(device.sync_controlled(&control(&limits)), async {
        eventually("all three uploads hold their permits", || {
            gate.waiting() == 3
        })
        .await?;
        assert_eq!(
            limits.active(),
            counts(3, 0),
            "a large upload holds two permits but is one transfer"
        );
        gate.open();
        Ok(())
    })
    .await??;
    assert_eq!(limits.active(), counts(0, 0));
    Ok(())
}

#[tokio::test]
async fn a_large_upload_waiting_for_the_shared_permit_does_not_count() -> TestResult {
    let gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::Puts);
    let device = Device::new("pc-a", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    device.write("big-1.bin", &vec![1; 8 * MIB + 1])?;
    device.write("big-2.bin", &vec![2; 8 * MIB + 1])?;
    // Both large files get a `large` permit; only one gets the single `all` permit.
    let limits = TransferLimits::new(1, 2);

    alongside(device.sync_controlled(&control(&limits)), async {
        eventually("one upload holds both permits", || gate.waiting() == 1).await?;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            limits.active(),
            counts(1, 0),
            "an upload counts once it holds the shared permit, not the large one alone"
        );
        gate.open();
        Ok(())
    })
    .await??;
    assert_eq!(limits.active(), counts(0, 0));
    Ok(())
}

#[tokio::test]
async fn a_download_counts_while_it_holds_its_permit() -> TestResult {
    let (device, gate) = downloader(5, Hold::Gets).await?;
    let limits = TransferLimits::new(3, 1);

    let report = alongside(device.sync_controlled(&control(&limits)), async {
        eventually("three downloads hold their permits", || gate.waiting() == 3).await?;
        assert_eq!(limits.active(), counts(0, 3));
        gate.open();
        Ok(())
    })
    .await??;
    assert_eq!(report.downloaded, 6, "five files and their folder");
    assert_eq!(limits.active(), counts(0, 0));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Sharing

#[tokio::test]
async fn clones_share_one_count_across_rounds() -> TestResult {
    let sending_gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::Puts);
    let sender = Device::new("pc-a", Arc::clone(&sending_gate) as Arc<dyn ObjectStore>)?;
    write_files(&sender, 2)?;
    let (receiver, receiving_gate) = downloader(2, Hold::Gets).await?;
    let limits = TransferLimits::new(4, 1);
    let sending = control(&limits);
    let receiving = control(&limits);

    let rounds = Box::pin(async {
        tokio::join!(
            sender.sync_controlled(&sending),
            receiver.sync_controlled(&receiving)
        )
    });
    let (sent, fetched) = alongside(rounds, async {
        eventually("both rounds hold their permits", || {
            sending_gate.waiting() == 2 && receiving_gate.waiting() == 2
        })
        .await?;
        assert_eq!(
            limits.active(),
            counts(2, 2),
            "the original sees both rounds"
        );
        assert_eq!(
            sending.transfers.active(),
            counts(2, 2),
            "so does every clone"
        );
        sending_gate.open();
        receiving_gate.open();
        Ok(())
    })
    .await?;
    sent?;
    fetched?;
    assert_eq!(limits.active(), counts(0, 0));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Errors and cancellation

#[tokio::test]
async fn a_cancelled_upload_round_leaves_no_count() -> TestResult {
    let gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::Puts);
    let device = Device::new("pc-a", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    write_files(&device, 4)?;
    let limits = TransferLimits::new(2, 1);
    let cancel = CancellationToken::new();
    let control = RoundControl {
        cancel: cancel.clone(),
        transfers: limits.clone(),
        ..RoundControl::default()
    };

    let result = alongside(device.sync_controlled(&control), async {
        eventually("two uploads hold their permits", || gate.waiting() == 2).await?;
        assert_eq!(limits.active(), counts(2, 0));
        cancel.cancel();
        Ok(())
    })
    .await?;
    assert!(result.is_err(), "cancelled before the commit: {result:?}");
    assert_eq!(
        limits.active(),
        counts(0, 0),
        "dropped uploads release their counts"
    );
    gate.open();
    Ok(())
}

#[tokio::test]
async fn a_cancelled_download_round_leaves_no_count() -> TestResult {
    let (device, gate) = downloader(4, Hold::Gets).await?;
    let limits = TransferLimits::new(2, 1);
    let cancel = CancellationToken::new();
    let control = RoundControl {
        cancel: cancel.clone(),
        transfers: limits.clone(),
        ..RoundControl::default()
    };

    // Downloads run after the commit, so the round may end either way; only the counts matter.
    let _outcome = alongside(device.sync_controlled(&control), async {
        eventually("two downloads hold their permits", || gate.waiting() == 2).await?;
        assert_eq!(limits.active(), counts(0, 2));
        cancel.cancel();
        Ok(())
    })
    .await?;
    assert_eq!(
        limits.active(),
        counts(0, 0),
        "cancelled downloads release their counts"
    );
    gate.open();
    Ok(())
}

#[tokio::test]
async fn a_failed_upload_round_leaves_no_count() -> TestResult {
    let gate = GateStore::new(Arc::new(InMemoryObjectStore::new()), Hold::FailPuts);
    let device = Device::new("pc-a", Arc::clone(&gate) as Arc<dyn ObjectStore>)?;
    write_files(&device, 6)?;
    let limits = TransferLimits::new(3, 1);

    let result = device.sync_controlled(&control(&limits)).await;
    assert!(result.is_err(), "the uploads fail: {result:?}");
    assert_eq!(limits.active(), counts(0, 0));
    Ok(())
}
