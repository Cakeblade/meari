//! Remote object storage and self-describing manifest codec trait contracts.

use std::pin::Pin;

use async_trait::async_trait;
use thiserror::Error;
use tokio::io::AsyncRead;

use crate::model::VaultManifest;

/// Fixed 4-byte magic prefix for Meari manifest envelopes (`"MARI"`).
pub const MANIFEST_MAGIC: [u8; 4] = *b"MARI";

/// Fixed byte length of the manifest envelope header (`4B Magic + 1B Ver + 1B Codec + 1B Comp`).
pub const MANIFEST_HEADER_LEN: usize = 7;

/// Current manifest schema version.
pub const MANIFEST_SCHEMA_V1: u8 = 1;

/// Serializer IDs encoded in byte 5 of the manifest envelope header.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SerializerId {
    /// Compact binary `postcard` encoding.
    Postcard = 1,
    /// `MessagePack` binary encoding.
    MsgPack = 2,
    /// UTF-8 `JSON` encoding.
    Json = 3,
}

impl TryFrom<u8> for SerializerId {
    type Error = CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            1 => Ok(Self::Postcard),
            2 => Ok(Self::MsgPack),
            3 => Ok(Self::Json),
            other => Err(CodecError::UnsupportedSerializer(other)),
        }
    }
}

/// Compressor IDs encoded in byte 6 of the manifest envelope header.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CompressorId {
    /// Uncompressed payload.
    None = 0,
    /// `Zstandard` compression.
    Zstd = 1,
    /// `LZ4` frame compression.
    Lz4 = 2,
}

impl TryFrom<u8> for CompressorId {
    type Error = CodecError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::Zstd),
            2 => Ok(Self::Lz4),
            other => Err(CodecError::UnsupportedCompressor(other)),
        }
    }
}

/// Object version fingerprint corresponding to S3 `ETag`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ETag(pub String);

/// Optimistic concurrency precondition for [`ObjectStore::put_stream`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WriteCondition {
    /// Unconditional write (e.g. idempotent content-addressed blob upload).
    Unconditional,
    /// Create only if the object does not exist (`If-None-Match: *`).
    IfNotExists,
    /// Replace only if the current remote `ETag` matches (`If-Match: <ETag>`).
    IfMatch(ETag),
}

/// Lightweight metadata returned by `HEAD` or stream headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadMeta {
    /// Object version tag (`ETag`) reported by the storage backend.
    pub etag: ETag,
    /// Object payload size in bytes.
    pub size: u64,
    /// Remote last modification time in Unix milliseconds, or `None` if unknown or nonpositive.
    pub last_modified_ms: Option<i64>,
}

/// Metadata for an object returned by [`ObjectStore::list`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjectInfo {
    /// Full object key within the bucket.
    pub key: String,
    /// Object payload size in bytes.
    pub size: u64,
    /// Remote last modification time in Unix milliseconds.
    pub last_modified_ms: i64,
}

/// Errors produced by [`ObjectStore`] implementations.
#[derive(Debug, Error)]
pub enum StorageError {
    /// Requested object key does not exist.
    #[error("object not found")]
    NotFound,
    /// Conditional write precondition (`If-Match` or `If-None-Match`) failed (`HTTP` 412).
    #[error("conditional write precondition failed (HTTP 412)")]
    PreconditionFailed,
    /// Retryable network, timeout, or 5xx transport error.
    #[error("transient network error: {0}")]
    TransientNetwork(String),
    /// Authentication or authorization failure (401/403).
    #[error("unauthorized storage request: {0}")]
    Unauthorized(String),
    /// Unclassified or permanent storage backend error.
    #[error("storage error: {0}")]
    Other(String),
}

/// Asynchronous streaming body to guarantee bounded memory usage regardless of file size.
pub type ByteStream = Pin<Box<dyn AsyncRead + Send + Unpin>>;

/// Remote S3-compatible object storage contract (Cloudflare R2, S3, Tigris, `MinIO`, in-memory).
#[async_trait]
pub trait ObjectStore: Send + Sync {
    /// Checks object existence, version `ETag`, and byte size without downloading body bytes.
    async fn head(&self, key: &str) -> Result<Option<HeadMeta>, StorageError>;

    /// Opens an object as an asynchronous byte stream alongside its metadata.
    async fn get_stream(&self, key: &str) -> Result<(HeadMeta, ByteStream), StorageError>;

    /// Uploads a byte stream with an optional atomic precondition and returns the new `ETag`.
    async fn put_stream(
        &self,
        key: &str,
        body: ByteStream,
        content_len: u64,
        condition: WriteCondition,
    ) -> Result<ETag, StorageError>;

    /// Deletes a batch of orphan blob keys (missing keys are treated as success).
    async fn delete_batch(&self, keys: &[String]) -> Result<(), StorageError>;

    /// Lists objects below a slash-terminated prefix in ascending byte order by key.
    /// An empty prefix lists every object.
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, StorageError>;
}

/// Errors produced by [`ManifestCodec`] implementations.
#[derive(Debug, Error)]
pub enum CodecError {
    /// Input is shorter than [`MANIFEST_HEADER_LEN`].
    #[error("manifest payload too short for 7-byte envelope header")]
    TruncatedHeader,
    /// Envelope header does not start with [`MANIFEST_MAGIC`].
    #[error("invalid manifest magic bytes")]
    InvalidMagic,
    /// Envelope schema version byte is not supported by this decoder.
    #[error("unsupported manifest schema version: {0}")]
    UnsupportedSchemaVersion(u8),
    /// Serializer ID byte is unknown or unsupported.
    #[error("unsupported serializer id: {0}")]
    UnsupportedSerializer(u8),
    /// Compressor ID byte is unknown or unsupported.
    #[error("unsupported compressor id: {0}")]
    UnsupportedCompressor(u8),
    /// Underlying serializer or deserializer failed.
    #[error("serialization error: {0}")]
    Serialization(String),
    /// Underlying compressor or decompressor failed.
    #[error("compression error: {0}")]
    Compression(String),
    /// Decoded manifest contains two entries with the same `(parent_dir, name)` key.
    #[error("duplicate manifest entry key: parent {parent_dir:?}, name {name:?}")]
    DuplicateEntry {
        /// Parent directory of the duplicate entry.
        parent_dir: String,
        /// Name of the duplicate entry.
        name: String,
    },
    /// Encoded or decoded manifest exceeds [`MAX_MANIFEST_BYTES`].
    #[error("manifest exceeds the size limit of {limit} bytes")]
    ManifestTooLarge {
        /// Maximum allowed byte length.
        limit: u64,
    },
}

/// Upper bound for a manifest in memory: the downloaded object, the decompressed payload,
/// the serialized payload, and a conditional single `PUT` all use this one limit, so a writer
/// never produces a manifest that readers refuse.
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024 * 1024;

/// Swappable serializer/compressor contract for remote `VaultManifest` payloads.
pub trait ManifestCodec: Send + Sync {
    /// Encodes a manifest with the 7-byte self-describing envelope header.
    fn encode(&self, manifest: &VaultManifest) -> Result<Vec<u8>, CodecError>;

    /// Inspects the envelope header and decodes raw bytes back into a [`VaultManifest`].
    fn decode(&self, raw_bytes: &[u8]) -> Result<VaultManifest, CodecError>;
}
