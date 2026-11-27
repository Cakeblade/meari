//! Remote object storage adapters (S3/R2, in-memory) and envelope manifest codecs.

pub mod codec;
#[cfg(any(test, feature = "test-utils"))]
pub mod memory;
pub mod s3;
