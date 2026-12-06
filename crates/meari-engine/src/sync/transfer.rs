use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::FutureExt as _;
use futures_util::stream::{self, Stream, StreamExt as _};
use meari_core::api::ActiveTransfers;
use meari_core::storage::StorageError;
use tokio::sync::{AcquireError, SemaphorePermit};

use super::{EngineError, LARGE_TRANSFER_BYTES, TransferLimits};

/// Transfers each queue keeps in flight. The permits set the real limit; this is a constant
/// above the default eight because `available_permits()` drops to zero while other vaults'
/// rounds hold the shared permits.
const TRANSFER_BUFFER: usize = 64;

pub(super) struct TransferPermits<'a> {
    // Decrement before releasing permits so a newly admitted job cannot be counted too soon.
    _count: ActiveTransfer<'a>,
    _large: Option<SemaphorePermit<'a>>,
    _all: SemaphorePermit<'a>,
}

pub(super) enum TransferKind {
    Upload,
    Download,
}

impl TransferLimits {
    pub(super) async fn acquire(
        &self,
        size: u64,
        kind: TransferKind,
    ) -> Result<TransferPermits<'_>, AcquireError> {
        let large = if size >= LARGE_TRANSFER_BYTES {
            Some(self.large.acquire().await?)
        } else {
            None
        };
        let all = self.all.acquire().await?;
        Ok(TransferPermits {
            _count: ActiveTransfer::new(self, kind),
            _large: large,
            _all: all,
        })
    }
}

struct ActiveTransfer<'a> {
    limits: &'a TransferLimits,
    kind: TransferKind,
}

impl<'a> ActiveTransfer<'a> {
    fn new(limits: &'a TransferLimits, kind: TransferKind) -> Self {
        *kind.count(&mut limits.active_counts()) += 1;
        Self { limits, kind }
    }
}

impl Drop for ActiveTransfer<'_> {
    fn drop(&mut self) {
        *self.kind.count(&mut self.limits.active_counts()) -= 1;
    }
}

impl TransferKind {
    fn count<'a>(&self, counts: &'a mut ActiveTransfers) -> &'a mut usize {
        match self {
            Self::Upload => &mut counts.uploading,
            Self::Download => &mut counts.downloading,
        }
    }
}

pub(super) fn split_transfers<T>(
    jobs: impl IntoIterator<Item = T>,
    size: impl Fn(&T) -> u64,
) -> [Vec<T>; 2] {
    let (large, small) = jobs
        .into_iter()
        .partition(|job| size(job) >= LARGE_TRANSFER_BYTES);
    [large, small]
}

/// Creates each transfer only after `acquire` resolved for it, so the work in flight stays
/// near the permit count however many jobs there are. Large and small jobs wait in separate
/// queues: a large job waiting for the `large` permit never holds up the small ones.
pub(super) fn run_transfers<J, A, P, F>(
    [large, small]: [J; 2],
    acquire: impl Fn(J::Item) -> A + Copy + Send,
    transfer: impl Fn(P) -> F + Copy + Send,
) -> impl Stream<Item = F::Output> + Send
where
    J: Iterator + Send,
    A: Future<Output = P> + Send,
    F: Future + Send,
{
    let queue = |jobs| {
        stream::iter(jobs)
            .then(acquire)
            .map(transfer)
            .buffer_unordered(TRANSFER_BUFFER)
    };
    stream::select(queue(large), queue(small))
}

pub(super) async fn finish_uploads(
    uploads: impl Stream<Item = Result<(), EngineError>>,
    failed: &AtomicBool,
) -> Result<(), EngineError> {
    let mut uploads = pin!(uploads);
    while let Some(result) = uploads.next().await {
        if let Err(mut error) = result {
            failed.store(true, Ordering::Relaxed);
            // Check work that is ready now without waiting for pending requests.
            while let Some(Some(result)) = uploads.next().now_or_never() {
                if let Err(candidate) = result
                    && upload_error_priority(&candidate) < upload_error_priority(&error)
                {
                    error = candidate;
                }
            }
            return Err(error);
        }
    }
    Ok(())
}

fn upload_error_priority(error: &EngineError) -> u8 {
    if matches!(error, EngineError::Storage(StorageError::Unauthorized(_))) {
        0
    } else if matches!(error, EngineError::FileChangedDuringUpload { .. }) {
        1
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use std::future::{self, Ready};
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;

    use futures_util::stream::FuturesUnordered;
    use meari_core::model::EntryKey;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn transfer_queues_pull_at_most_one_waiter_each() {
        let limits = TransferLimits::new(4, 1);
        let taken = AtomicUsize::new(0);
        let started = AtomicUsize::new(0);
        let jobs = [0, LARGE_TRANSFER_BYTES].into_iter().cycle().take(1_000);
        let queues = split_transfers(jobs, |size| *size).map(|jobs| {
            jobs.into_iter().inspect(|_| {
                taken.fetch_add(1, Ordering::Relaxed);
            })
        });
        let mut transfers = pin!(run_transfers(
            queues,
            |size| limits.acquire(size, TransferKind::Upload),
            |permits| {
                started.fetch_add(1, Ordering::Relaxed);
                async move {
                    let _permits = permits.expect("open semaphores");
                    future::pending::<()>().await;
                }
            },
        ));

        assert!(
            tokio::time::timeout(Duration::from_millis(1), transfers.next())
                .await
                .is_err()
        );
        assert_eq!(started.load(Ordering::Relaxed), 4);
        let taken = taken.load(Ordering::Relaxed);
        assert!(taken <= 4 + 2, "pulled {taken} jobs");
    }

    fn ready(error: EngineError) -> Ready<Result<(), EngineError>> {
        future::ready(Err(error))
    }

    #[tokio::test]
    async fn errors_that_finish_together_are_ranked() {
        let failed = AtomicBool::new(false);
        let uploads: FuturesUnordered<_> = [
            ready(EngineError::Storage(StorageError::Other("5xx".to_owned()))),
            ready(EngineError::FileChangedDuringUpload {
                key: EntryKey::new("", "a.txt"),
            }),
            ready(EngineError::Storage(StorageError::Unauthorized(
                "expired token".to_owned(),
            ))),
        ]
        .into_iter()
        .collect();
        let result = finish_uploads(uploads, &failed).await;
        assert!(
            matches!(
                result,
                Err(EngineError::Storage(StorageError::Unauthorized(_)))
            ),
            "{result:?}"
        );
        assert!(
            failed.load(Ordering::Relaxed),
            "the others are told to stop"
        );

        let uploads: FuturesUnordered<_> = [
            ready(EngineError::Storage(StorageError::Other("5xx".to_owned()))),
            ready(EngineError::FileChangedDuringUpload {
                key: EntryKey::new("", "a.txt"),
            }),
        ]
        .into_iter()
        .collect();
        let result = finish_uploads(uploads, &AtomicBool::new(false)).await;
        assert!(
            matches!(result, Err(EngineError::FileChangedDuringUpload { .. })),
            "{result:?}"
        );
    }
}
