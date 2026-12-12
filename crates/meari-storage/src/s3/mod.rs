//! S3-compatible object storage with streaming uploads and downloads.

mod config;
mod error;
mod multipart;

pub use config::{S3Config, SecretString};

use std::fmt;

use async_trait::async_trait;
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, MAX_MANIFEST_BYTES, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use object_store::aws::AmazonS3;
use object_store::path::Path;
use object_store::{ObjectStore as _, ObjectStoreExt as _, PutMode, PutPayload, UpdateVersion};
use tokio::io::AsyncReadExt as _;
use tokio_util::io::StreamReader;

use error::{Operation, map_error};

/// Single PUT threshold and multipart part size required by R2.
pub const PART_BYTES: u64 = 8 * 1024 * 1024;

const MAX_UPLOAD_BYTES: u64 = PART_BYTES * 10_000;

/// S3-compatible store with separate retry policies for blobs and conditional writes.
pub struct S3ObjectStore {
    blobs: AmazonS3,
    manifests: AmazonS3,
    endpoint: String,
    bucket: String,
}

impl S3ObjectStore {
    /// Builds both clients without making network requests.
    pub fn new(config: S3Config) -> Result<Self, StorageError> {
        let (blobs, manifests) = config::build_clients(&config)?;
        Ok(Self {
            blobs,
            manifests,
            endpoint: config.endpoint,
            bucket: config.bucket,
        })
    }
}

impl fmt::Debug for S3ObjectStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("S3ObjectStore")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ObjectStore for S3ObjectStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        let path = object_path(key)?;
        // HEAD uses the retrying blob client; with no body, its connect and idle timeouts
        // bound the whole request, so it needs no separate total limit.
        match self.blobs.head(&path).await {
            Ok(meta) => head_meta(meta).map(Some),
            Err(error) => match map_error(error, Operation::Read) {
                StorageError::NotFound => Ok(None),
                error @ (StorageError::PreconditionFailed
                | StorageError::TransientNetwork(_)
                | StorageError::Unauthorized(_)
                | StorageError::Other(_)) => Err(error),
            },
        }
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        let path = object_path(key)?;
        let response = self
            .blobs
            .get(&path)
            .await
            .map_err(|error| map_error(error, Operation::Read))?;
        let meta = head_meta(response.meta.clone())?;
        let stream = response
            .into_stream()
            .map_err(|error| std::io::Error::other(map_error(error, Operation::Read)));
        Ok((meta, Box::pin(StreamReader::new(stream))))
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        validate_upload_size(content_len, &condition)?;
        let path = object_path(key)?;
        if condition == WriteCondition::Unconditional && content_len > PART_BYTES {
            let mut upload = self
                .blobs
                .put_multipart(&path)
                .await
                .map_err(|error| map_error(error, Operation::UnconditionalWrite))?;
            return multipart::upload(upload.as_mut(), body, content_len).await;
        }
        let payload = read_payload(body, content_len).await?;
        let (client, mode, operation) = match condition {
            WriteCondition::Unconditional => (
                &self.blobs,
                PutMode::Overwrite,
                Operation::UnconditionalWrite,
            ),
            WriteCondition::IfNotExists => (
                &self.manifests,
                PutMode::Create,
                Operation::ConditionalWrite,
            ),
            WriteCondition::IfMatch(etag) => (
                &self.manifests,
                PutMode::Update(UpdateVersion {
                    e_tag: Some(etag.0),
                    version: None,
                }),
                Operation::ConditionalWrite,
            ),
        };
        let result = client
            .put_opts(&path, payload, mode.into())
            .await
            .map_err(|error| map_error(error, operation))?;
        required_etag(result.e_tag)
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        let paths = keys
            .iter()
            .map(|key| object_path(key))
            .collect::<Result<Vec<_>, _>>()?;
        let mut results = self
            .blobs
            .delete_stream(stream::iter(paths.into_iter().map(Ok)).boxed());
        let mut first_error = None;
        while let Some(result) = results.next().await {
            match result {
                Ok(_) | Err(object_store::Error::NotFound { .. }) => {}
                Err(error) => {
                    first_error.get_or_insert_with(|| map_error(error, Operation::Delete));
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        let path = if prefix.is_empty() {
            None
        } else {
            let path = prefix
                .strip_suffix('/')
                .ok_or_else(|| StorageError::Other("list prefix must end with '/'".to_owned()))?;
            Some(object_path(path)?)
        };
        let mut stream = self.blobs.list(path.as_ref());
        let mut objects = Vec::new();
        while let Some(meta) = stream
            .try_next()
            .await
            .map_err(|error| map_error(error, Operation::List))?
        {
            // Path parsing can strip delimiters from a noncanonical prefix.
            if meta.location.as_ref().starts_with(prefix) {
                objects.push(ObjectInfo {
                    key: meta.location.to_string(),
                    size: meta.size,
                    last_modified_ms: meta.last_modified.timestamp_millis(),
                });
            }
        }
        objects.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        objects.dedup_by(|left, right| left.key == right.key);
        Ok(objects)
    }
}

fn object_path(key: &str) -> Result<Path, StorageError> {
    Path::parse(key).map_err(|_| StorageError::Other("invalid object key".to_owned()))
}

fn head_meta(meta: object_store::ObjectMeta) -> Result<HeadMeta, StorageError> {
    let last_modified_ms = meta.last_modified.timestamp_millis();
    Ok(HeadMeta {
        etag: required_etag(meta.e_tag)?,
        size: meta.size,
        last_modified_ms: (last_modified_ms > 0).then_some(last_modified_ms),
    })
}

fn required_etag(etag: Option<String>) -> Result<ETag, StorageError> {
    etag.map(ETag)
        .ok_or_else(|| StorageError::Other("S3 response has no ETag".to_owned()))
}

fn validate_upload_size(content_len: u64, condition: &WriteCondition) -> Result<(), StorageError> {
    match condition {
        WriteCondition::Unconditional if content_len > MAX_UPLOAD_BYTES => Err(
            StorageError::Other("multipart upload exceeds the part count limit".to_owned()),
        ),
        WriteCondition::IfMatch(_) | WriteCondition::IfNotExists
            if content_len > MAX_MANIFEST_BYTES =>
        {
            Err(StorageError::Other(
                "conditional write exceeds the manifest size limit".to_owned(),
            ))
        }
        WriteCondition::Unconditional
        | WriteCondition::IfMatch(_)
        | WriteCondition::IfNotExists => Ok(()),
    }
}

async fn read_payload(body: ByteStream, content_len: u64) -> Result<PutPayload, StorageError> {
    let mut bytes = Vec::new();
    body.take(content_len.saturating_add(1))
        .read_to_end(&mut bytes)
        .await
        .map_err(|error| StorageError::Other(format!("body read failed: {error}")))?;
    let size = u64::try_from(bytes.len())
        .map_err(|_| StorageError::Other("object size out of range".to_owned()))?;
    if size != content_len {
        return Err(StorageError::Other(format!(
            "content length mismatch: expected {content_len}, got {size}"
        )));
    }
    Ok(bytes.into())
}

#[cfg(test)]
mod tests {
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::task::{Context, Poll};

    use tokio::io::{AsyncRead, ReadBuf};

    use super::*;

    struct CountingReader {
        bytes_read: Arc<AtomicU64>,
    }

    impl AsyncRead for CountingReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _context: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<std::io::Result<()>> {
            let count = buffer.remaining().min(1024);
            buffer.put_slice(&[0; 1024][..count]);
            self.bytes_read
                .fetch_add(u64::try_from(count).expect("count"), Ordering::Relaxed);
            Poll::Ready(Ok(()))
        }
    }

    fn offline_store() -> S3ObjectStore {
        S3ObjectStore::new(S3Config {
            endpoint: "http://127.0.0.1:1".to_owned(),
            region: "auto".to_owned(),
            bucket: "test".to_owned(),
            access_key_id: "test".to_owned(),
            secret_access_key: SecretString::new("secret".to_owned()),
            allow_http: false,
        })
        .expect("offline store")
    }

    #[tokio::test]
    async fn single_put_payload_requires_the_declared_length() {
        for bytes in [b"".as_slice(), b"hello".as_slice()] {
            let body = Box::pin(std::io::Cursor::new(bytes.to_vec()));
            let size = u64::try_from(bytes.len()).expect("size");
            let payload = read_payload(body, size).await.expect("payload");
            assert_eq!(payload.content_length(), bytes.len());
            assert_eq!(
                payload
                    .iter()
                    .flat_map(|part| part.iter().copied())
                    .collect::<Vec<_>>(),
                bytes
            );
        }
        for declared in [4, 6] {
            let body = Box::pin(std::io::Cursor::new(b"hello".to_vec()));
            assert!(matches!(
                read_payload(body, declared).await,
                Err(StorageError::Other(_))
            ));
        }
    }

    #[tokio::test]
    async fn oversized_body_is_read_only_to_the_first_extra_byte() {
        let bytes_read = Arc::new(AtomicU64::new(0));
        let body = Box::pin(CountingReader {
            bytes_read: Arc::clone(&bytes_read),
        });
        assert!(matches!(
            read_payload(body, 3).await,
            Err(StorageError::Other(_))
        ));
        assert_eq!(bytes_read.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn body_error_after_the_declared_bytes_prevents_a_request() {
        let stream = futures_util::stream::iter([
            Ok(bytes::Bytes::from_static(b"abc")),
            Err(std::io::Error::other("source failed at EOF")),
        ]);
        let body = Box::pin(StreamReader::new(stream));
        let result = offline_store()
            .put_stream("key", body, 3, WriteCondition::Unconditional)
            .await;
        let error = result.expect_err("body error");
        assert!(error.to_string().contains("source failed at EOF"));
    }

    #[tokio::test]
    async fn unsupported_sizes_are_rejected_before_reading_the_body() {
        let store = offline_store();
        for (condition, size) in [
            (WriteCondition::Unconditional, MAX_UPLOAD_BYTES + 1),
            (WriteCondition::IfNotExists, MAX_MANIFEST_BYTES + 1),
            (
                WriteCondition::IfMatch(ETag("old".to_owned())),
                MAX_MANIFEST_BYTES + 1,
            ),
        ] {
            let bytes_read = Arc::new(AtomicU64::new(0));
            let body = Box::pin(CountingReader {
                bytes_read: Arc::clone(&bytes_read),
            });
            assert!(matches!(
                store.put_stream("key", body, size, condition).await,
                Err(StorageError::Other(_))
            ));
            assert_eq!(bytes_read.load(Ordering::Relaxed), 0);
        }
        assert!(validate_upload_size(PART_BYTES, &WriteCondition::Unconditional).is_ok());
        assert!(validate_upload_size(PART_BYTES + 1, &WriteCondition::Unconditional).is_ok());
        assert!(validate_upload_size(MAX_UPLOAD_BYTES, &WriteCondition::Unconditional).is_ok());
        assert!(validate_upload_size(MAX_MANIFEST_BYTES, &WriteCondition::IfNotExists).is_ok());
        assert!(
            validate_upload_size(
                MAX_MANIFEST_BYTES,
                &WriteCondition::IfMatch(ETag("old".to_owned()))
            )
            .is_ok()
        );
    }

    #[tokio::test]
    async fn multipart_limit_is_checked_before_starting_an_upload() {
        let bytes_read = Arc::new(AtomicU64::new(0));
        let body = Box::pin(CountingReader {
            bytes_read: Arc::clone(&bytes_read),
        });
        let error = offline_store()
            .put_stream(
                "key",
                body,
                MAX_UPLOAD_BYTES + 1,
                WriteCondition::Unconditional,
            )
            .await
            .expect_err("part count limit");
        assert!(matches!(
            error,
            StorageError::Other(message) if message == "multipart upload exceeds the part count limit"
        ));
        assert_eq!(bytes_read.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn invalid_keys_fail_before_a_request() {
        let store = offline_store();
        assert!(matches!(
            store.head("bad//key").await,
            Err(StorageError::Other(_))
        ));
        assert!(matches!(
            store.get_stream("bad//key").await,
            Err(StorageError::Other(_))
        ));
        assert!(matches!(
            store.delete_batch(&["bad//key".to_owned()]).await,
            Err(StorageError::Other(_))
        ));
        assert!(store.delete_batch(&[]).await.is_ok());
    }

    #[test]
    fn missing_response_etag_is_refused() {
        assert!(matches!(required_etag(None), Err(StorageError::Other(_))));
        assert_eq!(
            required_etag(Some("\"opaque\"".to_owned())).expect("etag"),
            ETag("\"opaque\"".to_owned())
        );
    }
}
