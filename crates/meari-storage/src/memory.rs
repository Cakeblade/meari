//! In-memory [`ObjectStore`] implementation with atomic `If-Match` / `If-None-Match` semantics
//! for M1 unit and integration tests.

use std::collections::HashMap;

use async_trait::async_trait;
use meari_core::storage::{ByteStream, ETag, HeadMeta, ObjectStore, StorageError, WriteCondition};
use tokio::sync::RwLock;

#[derive(Clone, Debug)]
struct StoredObject {
    etag: ETag,
    bytes: Vec<u8>,
}

/// Thread-safe in-memory object store modeling Cloudflare R2 conditional-write semantics.
#[derive(Debug, Default)]
pub struct InMemoryObjectStore {
    inner: RwLock<HashMap<String, StoredObject>>,
}

impl InMemoryObjectStore {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ObjectStore for InMemoryObjectStore {
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError> {
        let guard = self.inner.read().await;
        Ok(guard.get(key).map(|obj| HeadMeta {
            etag: obj.etag.clone(),
            size: obj.bytes.len() as u64,
        }))
    }

    async fn get_stream(&self, _key: &str) -> Result<(HeadMeta, ByteStream), StorageError> {
        todo!("M1: implement in-memory stream download")
    }

    async fn put_stream(
        &self,
        _key: &str,
        _body: ByteStream,
        _content_len: u64,
        _condition: WriteCondition,
    ) -> Result<ETag, StorageError> {
        todo!("M1: implement in-memory conditional put_stream")
    }

    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError> {
        let mut guard = self.inner.write().await;
        for key in keys {
            guard.remove(key);
        }
        Ok(())
    }
}
