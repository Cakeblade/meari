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
    #[error("issue not found: #{0}")]
    IssueNotFound(i64),
    /// The issue is no longer open. `replaced_by` names the vault's open hold issue when a newer
    /// judgment superseded this one.
    #[error("issue #{issue_id} is already closed ({resolution:?})")]
    IssueClosed {
        issue_id: i64,
        resolution: IssueResolution,
        replaced_by: Option<i64>,
    },
    /// Approving an issue that is not a hold, or acknowledging a hold.
    #[error("issue #{issue_id} ({kind:?}) does not allow this action")]
    IssueActionNotAllowed { issue_id: i64, kind: IssueKind },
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

/// Current operational state of a locally mounted vault. Schema v2 stores only `Synced` and
/// `Hold`; whether a round is running is told by the vault's lock file.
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
    /// When a round last ran to the end.
    pub last_synced_at_ms: Option<i64>,
    /// Error of the last round; written by round results only.
    pub last_error: Option<String>,
    /// Why file watching could not be set up; written by the watcher only.
    pub watch_error: Option<String>,
}

/// Bookkeeping of one finished sync round, applied atomically by [`StateIndex::record_round`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoundRecord {
    /// The round ran to the end.
    Completed {
        at_ms: i64,
        conflict_copies: Vec<ConflictCopyRecord>,
    },
    /// The round stopped unchanged and needs approval of `token`.
    NeedsApproval {
        at_ms: i64,
        token: String,
        target_path: String,
        detail: String,
    },
    /// The round ended with an error.
    Failed { message: String },
}

/// A conflict copy this device created, recorded as a `Conflict` issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictCopyRecord {
    /// Vault-relative path of the copy.
    pub copy_path: String,
    pub detail: String,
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

/// How an issue was closed. Stored in `inbox_issues.resolved`, where 0 means open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueResolution {
    /// The round it asked for ran to the end (hold released, approval carried out).
    Completed = 1,
    /// A person acknowledged it.
    Acknowledged = 2,
    /// A newer judgment replaced it; it can no longer be approved.
    Superseded = 3,
}

/// Persistent issue record backing the Issue Inbox. Rows never change after they are created,
/// except for `approval_requested` and `resolution`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIssue {
    pub issue_id: i64,
    pub vault_id: String,
    pub kind: IssueKind,
    pub target_path: String,
    pub detail_msg: String,
    pub created_at_ms: i64,
    /// Approval token of a `MassChangeHold`; `None` for other kinds.
    pub approval_token: Option<String>,
    pub approval_requested: bool,
    /// `None` while the issue is open.
    pub resolution: Option<IssueResolution>,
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

    /// Records the vault status and issue changes of one finished round in one transaction
    /// (`docs/modules/daemon/interface.md` §2.7). Fails with `VaultNotFound` for an unregistered
    /// vault.
    fn record_round(&self, vault_id: &str, record: &RoundRecord) -> Result<(), IndexError>;

    /// Records why file watching could not be set up; `None` clears it.
    fn set_watch_error(&self, vault_id: &str, error: Option<&str>) -> Result<(), IndexError>;
}

/// Issues people look at, approve, and acknowledge (`docs/modules/daemon/interface.md` §2.8).
/// The default implementation shares the state database with [`StateIndex`].
pub trait IssueInbox: Send + Sync {
    /// Lists issues, newest first; open ones only unless `include_resolved`.
    fn list_issues(&self, include_resolved: bool) -> Result<Vec<InboxIssue>, IndexError>;

    /// Looks up one issue; `Ok(None)` when it does not exist.
    fn get_issue(&self, issue_id: i64) -> Result<Option<InboxIssue>, IndexError>;

    /// Requests approval of an open hold issue. Succeeds unchanged when already requested.
    fn request_approval(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;

    /// Open hold issues with an approval request, oldest first.
    fn pending_approvals(&self) -> Result<Vec<InboxIssue>, IndexError>;

    /// Clears every approval request and returns how many there were.
    fn clear_approval_requests(&self) -> Result<usize, IndexError>;

    /// Closes an open issue that is not a hold as acknowledged.
    fn acknowledge(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;
}
