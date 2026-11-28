use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::FutureExt as _;
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use meari_core::storage::StorageError;
use tokio::sync::{AcquireError, SemaphorePermit};

use super::{EngineError, LARGE_TRANSFER_BYTES, TransferLimits};

impl TransferLimits {
    pub(super) async fn acquire(
        &self,
        size: u64,
    ) -> Result<(Option<SemaphorePermit<'_>>, SemaphorePermit<'_>), AcquireError> {
        let large = if size >= LARGE_TRANSFER_BYTES {
            Some(self.large.acquire().await?)
        } else {
            None
        };
        let all = self.all.acquire().await?;
        Ok((large, all))
    }
}

pub(super) async fn finish_uploads(
    mut uploads: FuturesUnordered<impl Future<Output = Result<(), EngineError>>>,
    failed: &AtomicBool,
) -> Result<(), EngineError> {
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

    use meari_core::model::EntryKey;

    use super::*;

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
