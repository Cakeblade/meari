//! Plan and commit restores from a vault's remote trash.

mod plan;
mod storage;

use meari_core::index::{IndexError, RemoteIdentity};
use meari_core::model::{EntryKey, TrashEntry, VaultManifest};
use meari_core::names::NameProblem;
use meari_core::storage::{CodecError, ETag, StorageError};
use thiserror::Error;

pub use plan::plan_restore;

/// Identifies a file in the vault's trash (data-spec §4②).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashRef {
    /// Original parent folder relative to the vault root.
    pub original_parent: String,
    /// Original file name before it was moved to trash.
    pub original_name: String,
    /// Deletion timestamp in milliseconds since the Unix epoch.
    pub deleted_at_ms: i64,
}

/// Options required when committing a trash restore to the remote manifest.
#[derive(Clone, Debug)]
pub struct RestoreOptions {
    /// Device name recorded as the manifest writer.
    pub device_name: String,
    /// Expected remote endpoint and bucket identity.
    pub remote: RemoteIdentity,
}

/// Per-target outcome of planning or committing a trash restore.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreStatus {
    /// The entry was moved back into the active manifest entries.
    Restored {
        /// Restored entry key in the active manifest.
        key: EntryKey,
    },
    /// The target path already holds an active entry in the manifest.
    AlreadyPresent {
        /// Conflicting active entry key.
        key: EntryKey,
    },
    /// No matching trash entry was found in the manifest.
    NotFound,
    /// A file occupies an ancestor directory of the target path.
    PathBlocked {
        /// Blocking ancestor entry key.
        key: EntryKey,
    },
    /// The underlying blob object is missing from remote storage.
    BlobMissing,
}

/// Restore outcome for a single requested [`TrashRef`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreItem {
    /// Requested trash entry identifier.
    pub target: TrashRef,
    /// Planned or committed outcome for this target.
    pub status: RestoreStatus,
}

/// Summary returned after committing a trash restore round.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreReport {
    /// Per-target restore outcomes in request order.
    pub items: Vec<RestoreItem>,
    /// Final manifest `ETag` observed or committed (`None` if no manifest existed).
    pub final_etag: Option<ETag>,
}

/// Snapshot of a vault's remote trash entries and the manifest `ETag` read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashListing {
    /// Trash entries present in the remote manifest.
    pub entries: Vec<TrashEntry>,
    /// `ETag` of the fetched manifest (`None` if no manifest exists yet).
    pub etag: Option<ETag>,
}

/// Errors returned when listing or restoring entries from remote trash.
#[derive(Debug, Error)]
pub enum RestoreError {
    /// The configured device name is invalid for manifest metadata.
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName {
        /// Rejected device name.
        name: String,
        /// Validation failure reason.
        problem: NameProblem,
    },
    /// No vault with the given ID is registered in the local state index.
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    /// The vault's registered remote differs from the configured remote.
    #[error("registered remote differs from configured remote")]
    RemoteMismatch {
        /// Remote identity stored in the local index.
        registered: RemoteIdentity,
        /// Remote identity supplied in options.
        configured: RemoteIdentity,
    },
    /// Remote object storage returned an error.
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    /// Encoding or decoding the vault manifest failed.
    #[error("manifest codec error: {0}")]
    Codec(#[from] CodecError),
    /// Reading the local state index failed.
    #[error("local index error: {0}")]
    Index(#[from] IndexError),
    /// Manifest conditional update kept contending beyond the retry budget.
    #[error("manifest commit contention after {attempts} attempts")]
    CommitContention {
        /// Number of commit attempts made.
        attempts: u32,
    },
    /// The restore operation was cancelled before committing.
    #[error("trash restore cancelled")]
    Cancelled,
}

/// Planned manifest update and per-item outcomes produced by [`plan_restore`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePlan {
    /// Updated manifest to commit, or `None` when nothing changed.
    pub manifest: Option<VaultManifest>,
    /// Per-target restore outcomes.
    pub items: Vec<RestoreItem>,
}

impl TrashRef {
    fn identity(&self) -> (&str, &str, i64) {
        (
            &self.original_parent,
            &self.original_name,
            self.deleted_at_ms,
        )
    }
}

fn trash_identity(entry: &TrashEntry) -> (&str, &str, i64) {
    (
        &entry.original_parent,
        &entry.original_name,
        entry.deleted_at_ms,
    )
}
