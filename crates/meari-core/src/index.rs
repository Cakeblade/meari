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
    #[error("vault path must be rooted and free of `.` or `..` components: {0:?}")]
    InvalidVaultPath(String),
    #[error("vault already registered: {0}")]
    VaultAlreadyExists(String),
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

/// Remote bucket a vault is bound to. The endpoint is normalized on construction so that
/// registration and later comparisons agree on equivalent spellings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIdentity {
    endpoint: String,
    bucket: String,
}

impl RemoteIdentity {
    /// Lowercases the scheme and host, keeps any path as written, and drops trailing `/`.
    pub fn new(endpoint: &str, bucket: &str) -> Self {
        Self {
            endpoint: normalize_endpoint(endpoint),
            bucket: bucket.trim().to_owned(),
        }
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }
}

fn normalize_endpoint(endpoint: &str) -> String {
    let trimmed = endpoint.trim().trim_end_matches('/');
    let Some((scheme, rest)) = trimmed.split_once("://") else {
        return trimmed.to_ascii_lowercase();
    };
    let (host, path) = match rest.find('/') {
        Some(index) => rest.split_at(index),
        None => (rest, ""),
    };
    format!(
        "{}://{}{path}",
        scheme.to_ascii_lowercase(),
        host.to_ascii_lowercase()
    )
}

/// Local vault mapping record persisted in `vaults`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultRecord {
    pub vault_id: String,
    /// Absolute path canonicalized by the caller.
    pub local_path: String,
    pub remote: RemoteIdentity,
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

    /// Registers a vault. Checks run in this order: `InvalidVaultPath` when `local_path` is
    /// empty, does not start at a root (`/`, `\`, or a drive such as `C:\`), is only a root
    /// with no components, or has a `.` or `..` component; `VaultAlreadyExists` for a duplicate id; `OverlappingVaultPath` when
    /// `local_path` equals, contains, or lies inside another vault's path, compared component
    /// by component with extended-length prefixes ignored (case-insensitive on Windows).
    fn register_vault(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), IndexError>;

    /// Looks up a registered vault; `Ok(None)` when it is not registered.
    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError>;

    /// Lists registered vaults ordered by `vault_id`.
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError>;

    /// Lists every entry of a vault (the Base) in binary `(parent_dir, name)` order.
    fn list_entries(&self, vault_id: &str) -> Result<Vec<EntryRecord>, IndexError>;
}
