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
    pub original_parent: String,
    pub original_name: String,
    pub deleted_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct RestoreOptions {
    pub device_name: String,
    pub remote: RemoteIdentity,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RestoreStatus {
    Restored { key: EntryKey },
    AlreadyPresent { key: EntryKey },
    NotFound,
    PathBlocked { key: EntryKey },
    BlobMissing,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreItem {
    pub target: TrashRef,
    pub status: RestoreStatus,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestoreReport {
    pub items: Vec<RestoreItem>,
    pub final_etag: Option<ETag>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashListing {
    pub entries: Vec<TrashEntry>,
    pub etag: Option<ETag>,
}

#[derive(Debug, Error)]
pub enum RestoreError {
    #[error("invalid device name {name:?}: {problem:?}")]
    InvalidDeviceName { name: String, problem: NameProblem },
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    #[error("registered remote differs from configured remote")]
    RemoteMismatch {
        registered: RemoteIdentity,
        configured: RemoteIdentity,
    },
    #[error("storage error: {0}")]
    Storage(#[from] StorageError),
    #[error("manifest codec error: {0}")]
    Codec(#[from] CodecError),
    #[error("local index error: {0}")]
    Index(#[from] IndexError),
    #[error("manifest commit contention after {attempts} attempts")]
    CommitContention { attempts: u32 },
    #[error("trash restore cancelled")]
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RestorePlan {
    pub manifest: Option<VaultManifest>,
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
