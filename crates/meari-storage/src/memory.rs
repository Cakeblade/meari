//! In-memory [`ObjectStore`] implementation with atomic `If-Match` / `If-None-Match` semantics
//! for M1 unit and integration tests.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use meari_core::storage::{
    ByteStream, ETag, HeadMeta, MAX_MANIFEST_BYTES, ObjectInfo, ObjectStore, StorageError,
    WriteCondition,
};
use tokio::io::AsyncReadExt as _;
use tokio::sync::RwLock;

#[derive(Clone, Debug)]
struct StoredObject {
    etag: ETag,
    bytes: Vec<u8>,
    size: u64,
    last_modified_ms: i64,
}

#[derive(Debug, Default)]
struct StoreState {
    objects: HashMap<String, StoredObject>,
    version: u64,
}

/// Thread-safe in-memory object store modeling Cloudflare R2 conditional-write semantics.
pub struct InMemoryObjectStore {
    inner: RwLock<StoreState>,
    clock: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl InMemoryObjectStore {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(system_time_ms))
    }

    /// Uses the given clock to date writes in Unix milliseconds.
    pub fn with_clock(clock: Arc<dyn Fn() -> i64 + Send + Sync>) -> Self {
        Self {
            inner: RwLock::default(),
            clock,
        }
    }
}

fn system_time_ms() -> i64 {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(elapsed) => i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX),
        Err(error) => i64::try_from(error.duration().as_millis()).map_or(i64::MIN, |ms| -ms),
    }
}

impl Default for InMemoryObjectStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for InMemoryObjectStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InMemoryObjectStore")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl ObjectStore for InMemoryObjectStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        let guard = self.inner.read().await;
        Ok(guard.objects.get(key).map(head_meta))
    }

    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        let guard = self.inner.read().await;
        let object = guard.objects.get(key).ok_or(StorageError::NotFound)?;
        let meta = head_meta(object);
        Ok((meta, Box::pin(std::io::Cursor::new(object.bytes.clone()))))
    }

    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        if !matches!(condition, WriteCondition::Unconditional) && content_len > MAX_MANIFEST_BYTES {
            return Err(StorageError::Other(
                "conditional write exceeds the manifest size limit".to_owned(),
            ));
        }
        let mut bytes = Vec::new();
        // One byte past the declared length is enough to detect a long body.
        body.take(content_len.saturating_add(1))
            .read_to_end(&mut bytes)
            .await
            .map_err(|error| StorageError::Other(format!("body read failed: {error}")))?;

        let size = u64::try_from(bytes.len())
            .map_err(|error| StorageError::Other(format!("object size out of range: {error}")))?;
        if size != content_len {
            return Err(StorageError::Other(format!(
                "content length mismatch: expected {content_len}, got {size}"
            )));
        }

        let mut guard = self.inner.write().await;
        check_condition(guard.objects.get(key), &condition)?;
        guard.version = guard
            .version
            .checked_add(1)
            .ok_or_else(|| StorageError::Other("object version exhausted".to_owned()))?;
        let etag = ETag(format!("v{}", guard.version));
        guard.objects.insert(
            key.to_owned(),
            StoredObject {
                etag: etag.clone(),
                bytes,
                size,
                last_modified_ms: (self.clock)(),
            },
        );
        Ok(etag)
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        let mut guard = self.inner.write().await;
        for key in keys {
            guard.objects.remove(key);
        }
        Ok(())
    }

    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError> {
        if !(prefix.is_empty() || prefix.ends_with('/')) {
            return Err(StorageError::Other(
                "list prefix must end with '/'".to_owned(),
            ));
        }
        let guard = self.inner.read().await;
        let mut objects: Vec<_> = guard
            .objects
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, object)| ObjectInfo {
                key: key.clone(),
                size: object.size,
                last_modified_ms: object.last_modified_ms,
            })
            .collect();
        drop(guard);
        objects.sort_unstable_by(|left, right| left.key.cmp(&right.key));
        Ok(objects)
    }
}

fn head_meta(object: &StoredObject) -> HeadMeta {
    HeadMeta {
        etag: object.etag.clone(),
        size: object.size,
        last_modified_ms: (object.last_modified_ms > 0).then_some(object.last_modified_ms),
    }
}

fn check_condition(
    current: Option<&StoredObject>,
    condition: &WriteCondition,
) -> Result<(), StorageError> {
    let satisfied = match condition {
        WriteCondition::Unconditional => true,
        WriteCondition::IfNotExists => current.is_none(),
        WriteCondition::IfMatch(expected) => current.is_some_and(|obj| &obj.etag == expected),
    };
    if satisfied {
        Ok(())
    } else {
        Err(StorageError::PreconditionFailed)
    }
}
