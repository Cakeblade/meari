//! Remote object storage adapters (`S3`/R2, in-memory) and envelope manifest codecs.
//!
//! Provides [`s3::S3ObjectStore`] for S3-compatible object storage and
//! [`codec::EnvelopeManifestCodec`] for self-describing manifest serialization.

pub mod codec;
#[cfg(any(test, feature = "test-utils"))]
pub mod memory;
pub mod s3;
