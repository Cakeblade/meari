//! Streaming content hasher and built-in path/artifact filter trait contracts.

use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::model::TaggedHash;

/// Output of streaming hash computation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HashOutput {
    /// Computed content digest with its algorithm tag.
    pub hash: TaggedHash,
    /// Total number of bytes read from the stream.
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
    /// Identifier of the vault being scanned or watched.
    pub vault_id: &'a str,
    /// Vault-relative parent directory (`""` for the vault root).
    pub parent_dir: &'a str,
    /// Direct child file or directory name.
    pub name: &'a str,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Marker filenames observed directly inside a directory (e.g. `["pyvenv.cfg"]`).
    pub marker_files: &'a [&'a str],
}

/// Classification for why a path was excluded from synchronization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IgnoreReason {
    /// Transient editor swap, lock, or temporary file.
    TempOrLockFile,
    /// Operating system metadata file (e.g. `.DS_Store`, `Thumbs.db`).
    OsMetadata,
    /// Development build artifact or environment directory identified by marker files.
    DevArtifactMarker,
    /// Excluded by a user-configured per-vault exclusion rule.
    UserExcluded,
}

/// Decision returned by [`PathFilter::evaluate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterDecision {
    /// Include the entry in scanning and synchronization.
    Allow,
    /// Exclude the entry for the specified reason.
    Ignore(IgnoreReason),
}

/// Built-in and user-configured path filter contract.
pub trait PathFilter: Send + Sync {
    /// Evaluates whether the entry described by `ctx` should be synchronized or ignored.
    fn evaluate(&self, ctx: &FilterContext<'_>) -> FilterDecision;
}
