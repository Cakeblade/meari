//! Local state index, vault registry, and issue inbox trait contracts.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::model::{EntryRecord, TaggedHash};

/// Errors produced by [`StateIndex`] implementations.
#[derive(Debug, Error)]
pub enum IndexError {
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    #[error("vault path overlaps with existing vault: {0}")]
    OverlappingVaultPath(String),
    #[error("index backend error: {0}")]
    Backend(String),
}

/// Atomic state mutation applied during [`StateIndex::apply_batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexMutation {
    Upsert(EntryRecord),
    Remove { parent_dir: String, name: String },
}

/// Parameters for vault-wide filename search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    pub keyword: String,
    pub limit: usize,
}

/// Current operational state of a locally mounted vault.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultState {
    Synced = 0,
    Syncing = 1,
    Hold = 2,
}

/// Local vault mapping record persisted in `vaults`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultRecord {
    pub vault_id: String,
    pub local_path: String,
    pub last_etag: Option<String>,
    pub filter_preset: bool,
    pub state: VaultState,
}

/// Category of persistent user-actionable issue stored in `inbox_issues`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    Conflict = 1,
    Blocked = 2,
    MassChangeHold = 3,
    TrashThreshold = 4,
}

/// Persistent issue record backing the dashboard Issue Inbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIssue {
    pub issue_id: i64,
    pub vault_id: String,
    pub kind: IssueKind,
    pub target_path: String,
    pub detail_msg: String,
    pub created_at_ms: i64,
    pub resolved: bool,
}

/// Swappable local index contract optimized for `O(log N)` point lookups and
/// `O(log N + k)` direct-child directory listings.
pub trait StateIndex: Send + Sync {
    /// Point lookup for a single `(parent_dir, name)` entry.
    fn get_entry(
        &self,
        vault_id: &str,
        parent_dir: &str,
        name: &str,
    ) -> Result<Option<EntryRecord>, IndexError>;

    /// Lists only direct children of `parent_dir`, ordered directories-first then by name.
    fn list_dir(&self, vault_id: &str, parent_dir: &str) -> Result<Vec<EntryRecord>, IndexError>;

    /// Case-insensitive filename search across a vault, capped at `query.limit`.
    fn search_by_name(
        &self,
        vault_id: &str,
        query: &SearchQuery,
    ) -> Result<Vec<EntryRecord>, IndexError>;

    /// Reverse hash lookup to detect existing local blobs or moves.
    fn contains_hash(&self, hash: &TaggedHash) -> Result<bool, IndexError>;

    /// Atomically applies entry mutations and updates the vault's last synced remote `ETag`.
    fn apply_batch(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
    ) -> Result<(), IndexError>;
}
