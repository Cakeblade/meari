//! Streaming content hasher and built-in path/artifact filter trait contracts.

use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::model::TaggedHash;

/// Output of streaming hash computation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashOutput {
    pub hash: TaggedHash,
    pub total_bytes: u64,
}

/// Streaming content hasher contract enforcing bounded constant-size buffer usage.
#[async_trait]
pub trait ContentHasher: Send + Sync {
    /// Unique algorithm tag ID written into [`TaggedHash::algo`].
    fn algo_id(&self) -> u8;

    /// Computes `(TaggedHash, total_bytes)` by streaming from `reader` using fixed-size chunks.
    async fn hash_stream(
        &self,
        reader: &mut (dyn AsyncRead + Unpin + Send),
    ) -> std::io::Result<HashOutput>;
}

/// Context provided to [`PathFilter::evaluate`] during scanning or watching.
#[derive(Clone, Debug)]
pub struct FilterContext<'a> {
    pub vault_id: &'a str,
    pub parent_dir: &'a str,
    pub name: &'a str,
    pub is_dir: bool,
    /// Marker filenames observed directly inside a directory (e.g. `["pyvenv.cfg"]`).
    pub marker_files: &'a [&'a str],
}

/// Classification for why a path was excluded from synchronization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreReason {
    TempOrLockFile,
    OsMetadata,
    DevArtifactMarker,
    UserExcluded,
}

/// Decision returned by [`PathFilter::evaluate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterDecision {
    Allow,
    Ignore(IgnoreReason),
}

/// Built-in and user-configured path filter contract.
pub trait PathFilter: Send + Sync {
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision;
}
