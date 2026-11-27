use meari_core::storage::{ByteStream, ETag, StorageError};
use object_store::{MultipartUpload, PutPayload};
use tokio::io::AsyncReadExt as _;

use super::error::{Operation, map_error};
use super::{PART_BYTES, required_etag};

pub(super) async fn upload(
    upload: &mut dyn MultipartUpload,
    body: ByteStream,
    content_len: u64,
) -> Result<ETag, StorageError> {
    let result = upload_parts(upload, body, content_len).await;
    if result.is_err() && upload.abort().await.is_err() {
        // Cleanup failure must not hide the original upload or body error. The bucket drops
        // the leftover parts by its incomplete-upload lifecycle rule.
        tracing::warn!("could not abort the failed multipart upload");
    }
    result
}

async fn upload_parts(
    upload: &mut dyn MultipartUpload,
    mut body: ByteStream,
    content_len: u64,
) -> Result<ETag, StorageError> {
    let mut remaining = content_len;
    while remaining > 0 {
        let size = remaining.min(PART_BYTES);
        let payload = read_part(&mut body, size).await?;
        upload
            .put_part(payload)
            .await
            .map_err(|error| map_error(error, Operation::UnconditionalWrite))?;
        remaining -= size;
    }
    let mut extra = [0; 1];
    let count = body
        .read(&mut extra)
        .await
        .map_err(|error| StorageError::Other(format!("body read failed: {error}")))?;
    if count != 0 {
        return Err(StorageError::Other(
            "content length mismatch: body exceeds declared length".to_owned(),
        ));
    }
    let result = upload
        .complete()
        .await
        .map_err(|error| map_error(error, Operation::UnconditionalWrite))?;
    required_etag(result.e_tag)
}

async fn read_part(body: &mut ByteStream, size: u64) -> Result<PutPayload, StorageError> {
    let size = usize::try_from(size)
        .map_err(|_| StorageError::Other("part size out of range".to_owned()))?;
    let mut bytes = vec![0; size];
    let mut filled = 0;
    while filled < size {
        let unfilled = bytes
            .get_mut(filled..)
            .ok_or_else(|| StorageError::Other("part buffer overrun".to_owned()))?;
        let count = body
            .read(unfilled)
            .await
            .map_err(|error| StorageError::Other(format!("body read failed: {error}")))?;
        if count == 0 {
            return Err(StorageError::Other(
                "content length mismatch: body ended before declared length".to_owned(),
            ));
        }
        filled += count;
    }
    Ok(bytes.into())
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll};

    use async_trait::async_trait;
    use object_store::{Extensions, PutResult, UploadPart};
    use tokio::io::{AsyncRead, ReadBuf};

    use super::*;

    struct ChunkedReader {
        remaining: u64,
        bytes_read: Arc<AtomicU64>,
        fail_at: Option<u64>,
    }

    impl AsyncRead for ChunkedReader {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let read = self.bytes_read.load(Ordering::Relaxed);
            if self.fail_at == Some(read) {
                return Poll::Ready(Err(std::io::Error::other("source failed")));
            }
            let available = self
                .remaining
                .min(self.fail_at.map_or(u64::MAX, |limit| limit - read));
            let count = buffer
                .remaining()
                .min(1000)
                .min(usize::try_from(available).expect("available"));
            buffer.put_slice(&[7; 1000][..count]);
            let count = u64::try_from(count).expect("count");
            self.remaining -= count;
            self.bytes_read.fetch_add(count, Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    #[derive(Debug, Default)]
    struct FakeUpload {
        parts: Vec<usize>,
        complete_calls: usize,
        abort_calls: usize,
        successful_completions: usize,
        fail_part: Option<usize>,
        fail_complete: bool,
        fail_abort: bool,
        missing_etag: bool,
        bytes_read: Arc<AtomicU64>,
    }

    #[async_trait]
    impl MultipartUpload for FakeUpload {
        fn put_part(&mut self, data: PutPayload) -> UploadPart {
            self.parts.push(data.content_length());
            let expected_read = u64::try_from(self.parts.iter().sum::<usize>()).expect("read");
            assert_eq!(self.bytes_read.load(Ordering::Relaxed), expected_read);
            let bytes_read = Arc::clone(&self.bytes_read);
            let fail = self.fail_part == Some(self.parts.len());
            Box::pin(async move {
                tokio::task::yield_now().await;
                assert_eq!(bytes_read.load(Ordering::Relaxed), expected_read);
                assert!(data.iter().all(|part| part.iter().all(|byte| *byte == 7)));
                if fail {
                    return Err(request_error());
                }
                Ok(())
            })
        }

        async fn complete(&mut self) -> object_store::Result<PutResult> {
            self.complete_calls += 1;
            if self.fail_complete {
                return Err(request_error());
            }
            self.successful_completions += 1;
            Ok(PutResult {
                e_tag: (!self.missing_etag).then(|| "\"multipart-etag\"".to_owned()),
                version: None,
                extensions: Extensions::default(),
            })
        }

        async fn abort(&mut self) -> object_store::Result<()> {
            self.abort_calls += 1;
            if self.fail_abort {
                return Err(object_store::Error::PermissionDenied {
                    path: "key".to_owned(),
                    source: Box::new(std::io::Error::other("cleanup failed")),
                });
            }
            Ok(())
        }
    }

    fn request_error() -> object_store::Error {
        object_store::Error::Generic {
            store: "fake",
            source: Box::new(std::io::Error::other("request failed")),
        }
    }

    fn body(upload: &FakeUpload, size: u64, fail_at: Option<u64>) -> ByteStream {
        Box::pin(ChunkedReader {
            remaining: size,
            bytes_read: Arc::clone(&upload.bytes_read),
            fail_at,
        })
    }

    #[tokio::test]
    async fn small_reads_fill_parts_and_upload_them_sequentially() {
        let part = usize::try_from(PART_BYTES).expect("part size");
        for (size, expected) in [
            (PART_BYTES * 2 + 5, vec![part, part, 5]),
            (PART_BYTES * 2, vec![part, part]),
        ] {
            let mut fake = FakeUpload::default();
            let reader = body(&fake, size, None);
            let etag = upload(&mut fake, reader, size).await.expect("upload");
            assert_eq!(etag, ETag("\"multipart-etag\"".to_owned()));
            assert_eq!(fake.parts, expected);
            assert_eq!(fake.complete_calls, 1);
            assert_eq!(fake.abort_calls, 0);
            assert_eq!(fake.successful_completions, 1);
        }
    }

    #[tokio::test]
    async fn short_and_long_bodies_abort_without_completing() {
        let declared = PART_BYTES * 2;
        for size in [declared - 1, declared + 1000] {
            let mut fake = FakeUpload::default();
            let reader = body(&fake, size, None);
            let error = upload(&mut fake, reader, declared)
                .await
                .expect_err("length mismatch");
            assert!(
                matches!(error, StorageError::Other(message) if message.contains("content length mismatch"))
            );
            assert!(fake.bytes_read.load(Ordering::Relaxed) <= declared + 1);
            assert_eq!(fake.abort_calls, 1);
            assert_eq!(fake.complete_calls, 0);
            assert_eq!(fake.successful_completions, 0);
        }
    }

    #[tokio::test]
    async fn read_errors_during_a_part_and_at_eof_abort_without_completing() {
        let size = PART_BYTES * 2;
        for fail_at in [PART_BYTES + 1000, size] {
            let mut fake = FakeUpload::default();
            let reader = body(&fake, size, Some(fail_at));
            let error = upload(&mut fake, reader, size)
                .await
                .expect_err("read error");
            assert!(
                matches!(error, StorageError::Other(message) if message == "body read failed: source failed")
            );
            assert_eq!(fake.abort_calls, 1);
            assert_eq!(fake.complete_calls, 0);
            assert_eq!(fake.successful_completions, 0);
        }
    }

    #[tokio::test]
    async fn failed_part_aborts_without_reading_the_next_part() {
        let mut fake = FakeUpload {
            fail_part: Some(1),
            ..FakeUpload::default()
        };
        let size = PART_BYTES * 2 + 5;
        let reader = body(&fake, size, None);
        let error = upload(&mut fake, reader, size)
            .await
            .expect_err("part error");
        assert!(matches!(error, StorageError::Other(message) if message == "S3 write failed"));
        assert_eq!(fake.bytes_read.load(Ordering::Relaxed), PART_BYTES);
        assert_eq!(fake.abort_calls, 1);
        assert_eq!(fake.complete_calls, 0);
        assert_eq!(fake.successful_completions, 0);
    }

    #[tokio::test]
    async fn failed_completion_aborts_and_preserves_the_error_even_if_abort_fails() {
        for fail_abort in [false, true] {
            let mut fake = FakeUpload {
                fail_complete: true,
                fail_abort,
                ..FakeUpload::default()
            };
            let size = PART_BYTES + 1;
            let reader = body(&fake, size, None);
            let error = upload(&mut fake, reader, size)
                .await
                .expect_err("completion error");
            assert!(matches!(error, StorageError::Other(message) if message == "S3 write failed"));
            assert_eq!(fake.abort_calls, 1);
            assert_eq!(fake.complete_calls, 1);
            assert_eq!(fake.successful_completions, 0);
        }
    }

    #[tokio::test]
    async fn completion_requires_an_etag() {
        let mut fake = FakeUpload {
            missing_etag: true,
            ..FakeUpload::default()
        };
        let size = PART_BYTES + 1;
        let reader = body(&fake, size, None);
        let error = upload(&mut fake, reader, size)
            .await
            .expect_err("missing ETag");
        assert!(
            matches!(error, StorageError::Other(message) if message == "S3 response has no ETag")
        );
        assert_eq!(fake.complete_calls, 1);
        assert_eq!(fake.abort_calls, 1);
    }
}
