//! Local state index, vault registry, and issue inbox trait contracts.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::builtin::ExclusionRuleError;
use crate::model::{EntryRecord, TaggedHash};

/// Errors produced by [`StateIndex`] implementations.
#[derive(Debug, Error)]
pub enum IndexError {
    /// Vault ID is not registered in the local index.
    #[error("vault not found: {0}")]
    VaultNotFound(String),
    /// Candidate local path equals, contains, or lies inside an existing vault's path.
    #[error("vault path overlaps with existing vault: {0}")]
    OverlappingVaultPath(String),
    /// Candidate local path is empty, relative, a bare root, or contains `.`/`..` segments.
    #[error("vault path must be rooted and free of `.` or `..` components: {0:?}")]
    InvalidVaultPath(String),
    /// A vault with the same ID is already registered.
    #[error("vault already registered: {0}")]
    VaultAlreadyExists(String),
    /// Issue ID does not exist in `inbox_issues`.
    #[error("issue not found: #{0}")]
    IssueNotFound(i64),
    /// The issue is no longer open. `replaced_by` names the vault's open hold issue when a newer
    /// judgment superseded this one.
    #[error("issue #{issue_id} is already closed ({resolution:?})")]
    IssueClosed {
        /// Identifier of the closed issue.
        issue_id: i64,
        /// How the issue was resolved.
        resolution: IssueResolution,
        /// Successor open hold issue ID if this issue was superseded.
        replaced_by: Option<i64>,
    },
    /// The action does not fit the issue's kind: approving an issue that is neither a hold nor a
    /// trash threshold, acknowledging a hold, or completing a GC approval of another kind.
    #[error("issue #{issue_id} ({kind:?}) does not allow this action")]
    IssueActionNotAllowed {
        /// Identifier of the target issue.
        issue_id: i64,
        /// Kind of the target issue.
        kind: IssueKind,
    },
    /// Exclusion pattern failed [`ExclusionRule::parse`](crate::builtin::ExclusionRule::parse) or exact-path validation.
    #[error("{0}")]
    InvalidExclusionRule(#[from] ExclusionRuleError),
    /// Vault has already reached the maximum number of exclusion rules.
    #[error("vault {vault_id} already has {limit} exclusion rules")]
    ExclusionLimitExceeded {
        /// Identifier of the vault that hit the limit.
        vault_id: String,
        /// Maximum allowed exclusion rules per vault.
        limit: usize,
    },
    /// Underlying `SQLite` or storage backend failure.
    #[error("index backend error: {0}")]
    Backend(String),
}

/// Atomic state mutation applied during [`StateIndex::apply_batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IndexMutation {
    /// Inserts or replaces an entry record in the vault's Base index.
    Upsert(EntryRecord),
    /// Deletes an entry record from the vault's Base index.
    Remove {
        /// Vault-relative parent directory (`""` for the vault root).
        parent_dir: String,
        /// Direct child file or directory name.
        name: String,
    },
}

/// Parameters for vault-wide filename search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchQuery {
    /// Case-insensitive substring to match against entry names.
    pub keyword: String,
    /// Maximum number of matching entries to return.
    pub limit: usize,
}

/// Current operational state of a locally mounted vault. Schema v2 stores only `Synced` and
/// `Hold`; whether a round is running is told by the vault's lock file.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VaultState {
    /// Vault is idle and up to date with its last completed round.
    Synced = 0,
    /// Vault currently has an active sync round running.
    Syncing = 1,
    /// Vault is paused awaiting user approval of a `MassChangeHold` issue.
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

    /// Returns the normalized remote endpoint URL.
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Returns the trimmed remote bucket name.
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
    /// Unique identifier of the vault.
    pub vault_id: String,
    /// Absolute path canonicalized by the caller.
    pub local_path: String,
    /// Normalized remote endpoint and bucket identity.
    pub remote: RemoteIdentity,
    /// Remote manifest `ETag` from the last completed sync, if any.
    pub last_etag: Option<String>,
    /// Whether the built-in default path filter is enabled for this vault.
    pub filter_preset: bool,
    /// Persisted operational state (`Synced` or `Hold`).
    pub state: VaultState,
    /// When a round last ran to the end, in Unix milliseconds.
    pub last_synced_at_ms: Option<i64>,
    /// Error of the last round; written by round results only.
    pub last_error: Option<String>,
    /// Why file watching could not be set up; written by the watcher only.
    pub watch_error: Option<String>,
    /// Monotonically incremented whenever the vault's filter preset or exclusions change.
    pub filter_gen: i64,
}

/// Bookkeeping of one finished sync round, applied atomically by [`StateIndex::record_round`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RoundRecord {
    /// The round ran to the end.
    Completed {
        /// Round completion timestamp in Unix milliseconds.
        at_ms: i64,
        /// Conflict copies created during this round.
        conflict_copies: Vec<ConflictCopyRecord>,
        /// The trash the round measured against the daemon's limits. `None` when the round did
        /// not measure it (CLI `sync`); the vault's trash state then stays as it is.
        trash: Option<TrashCheck>,
        /// Every path of the vault that only the user can unblock, as this round saw them; an
        /// empty list means none. `None` when the round could not see the whole vault; the
        /// blocked paths then stay as they are.
        blocked: Option<Vec<BlockedPath>>,
    },
    /// The round stopped unchanged and needs approval of `token`.
    NeedsApproval {
        /// Timestamp when the hold was recorded, in Unix milliseconds.
        at_ms: i64,
        /// Opaque token identifying the held sync plan.
        token: String,
        /// Representative vault-relative path summarizing the held batch.
        target_path: String,
        /// Human-readable description of the hold reason and counts.
        detail: String,
        /// Whether this hold can be resolved by excluding `target_path`.
        excludable: bool,
    },
    /// The round ended with an error.
    Failed {
        /// Human-readable error message from the failed round.
        message: String,
    },
}

/// Why a path cannot be synced until the user changes it. Stored as `blocked_paths.reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedReason {
    /// The name cannot be used on this device (or is not valid UTF-8).
    InvalidName = 1,
    /// Another entry in the folder differs only in letter case.
    CaseCollision = 2,
    /// The file is over the size limit of a blob.
    FileTooLarge = 3,
}

/// A path a round could not sync for a reason only the user can fix; recorded as a `Blocked`
/// issue whose text is `detail`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlockedPath {
    /// Vault-relative path, `/`-separated.
    pub path: String,
    /// Classification of why synchronization is blocked.
    pub reason: BlockedReason,
    /// Human-readable explanation shown in the issue inbox.
    pub detail: String,
}

/// Whether a round's trash is over the daemon's limits, and the issue text if it is.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashCheck {
    /// `true` if remote trash size or count exceeds configured thresholds.
    pub over_limit: bool,
    /// Human-readable summary of trash usage.
    pub detail: String,
}

/// A conflict copy this device created, recorded as a `Conflict` issue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictCopyRecord {
    /// Vault-relative path of the copy.
    pub copy_path: String,
    /// Human-readable description of the conflict.
    pub detail: String,
}

/// Category of persistent user-actionable issue stored in `inbox_issues`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IssueKind {
    /// A divergent edit produced a local conflict copy.
    Conflict = 1,
    /// A local path could not be synced due to name, case, or size rules.
    Blocked = 2,
    /// A sync batch exceeded safety thresholds and is held for approval.
    MassChangeHold = 3,
    /// Remote trash exceeded configured retention or size thresholds.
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
    /// Monotonically assigned primary key of the issue.
    pub issue_id: i64,
    /// Vault that raised this issue.
    pub vault_id: String,
    /// Category of the issue.
    pub kind: IssueKind,
    /// Vault-relative path associated with the issue, or empty if vault-wide.
    pub target_path: String,
    /// Human-readable details describing the issue.
    pub detail_msg: String,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
    /// Approval token of a `MassChangeHold`; `None` for other kinds.
    pub approval_token: Option<String>,
    /// Whether the user has requested approval to proceed.
    pub approval_requested: bool,
    /// Whether `exclude_path` is allowed on this `MassChangeHold` issue.
    pub excludable: bool,
    /// `None` while the issue is open.
    pub resolution: Option<IssueResolution>,
}

/// Issue numbers for the status API, read in one statement so both describe the same moment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IssueCounts {
    /// Open issues.
    pub unresolved: usize,
    /// Largest issue id ever issued, even if that issue was later deleted with its vault (M6);
    /// `None` before the first issue. It never decreases.
    pub latest_issue_id: Option<i64>,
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

    /// Atomically applies entry mutations and updates the vault's last synced remote `ETag`,
    /// clearing `local_hash` on upserts if the vault's `filter_gen` no longer matches.
    fn apply_batch_for_filter_gen(
        &self,
        vault_id: &str,
        mutations: &[IndexMutation],
        new_remote_etag: Option<&str>,
        _expected_filter_gen: i64,
    ) -> Result<(), IndexError> {
        self.apply_batch(vault_id, mutations, new_remote_etag)
    }

    /// Registers a vault with `filter_preset` enabled (`true`). Checks run in this order:
    /// `InvalidVaultPath` when `local_path` is empty, does not start at a root (`/`, `\`, or a
    /// drive such as `C:\`), is only a root with no components, or has a `.` or `..` component;
    /// `VaultAlreadyExists` for a duplicate id; `OverlappingVaultPath` when `local_path` equals,
    /// contains, or lies inside another vault's path, compared component by component with
    /// extended-length prefixes ignored (case-insensitive on Windows).
    fn register_vault(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
    ) -> Result<(), IndexError> {
        self.register_vault_with_filter(vault_id, local_path, remote, true)
    }

    /// Registers a vault with the given `filter_preset` in one transaction. Checks run in the same
    /// order as [`StateIndex::register_vault`].
    fn register_vault_with_filter(
        &self,
        vault_id: &str,
        local_path: &str,
        remote: &RemoteIdentity,
        filter_preset: bool,
    ) -> Result<(), IndexError>;

    /// Looks up a registered vault; `Ok(None)` when it is not registered.
    fn get_vault(&self, vault_id: &str) -> Result<Option<VaultRecord>, IndexError>;

    /// Returns `(vault, exclusions)` for a registered vault, or `Ok(None)` if missing.
    #[expect(
        clippy::type_complexity,
        reason = "signature is fixed by docs/modules/daemon/interface.md §2"
    )]
    fn vault_filter(
        &self,
        vault_id: &str,
    ) -> Result<Option<(VaultRecord, Vec<String>)>, IndexError> {
        let Some(vault) = self.get_vault(vault_id)? else {
            return Ok(None);
        };
        let rules = self.list_exclusions(vault_id)?;
        Ok(Some((vault, rules)))
    }

    /// Lists registered vaults ordered by `vault_id`.
    fn list_vaults(&self) -> Result<Vec<VaultRecord>, IndexError>;

    /// Deletes the vault's registration in one write transaction; its entries, issues, blocked
    /// paths, and exclusion rules go with it through the foreign keys. `VaultNotFound` when it is
    /// not registered. The daemon's supervisor or the CLI calls it under the vault lock
    /// (`docs/modules/daemon/interface.md` §6 "볼트 해제").
    fn remove_vault(&self, vault_id: &str) -> Result<(), IndexError>;

    /// Lists a vault's user exclusion rules in `COLLATE BINARY` ascending order. Fails with
    /// `VaultNotFound` for an unregistered vault.
    fn list_exclusions(&self, vault_id: &str) -> Result<Vec<String>, IndexError>;

    /// Validates and normalizes `pattern` with `ExclusionRule::parse`, then adds it to the vault's
    /// exclusions. Idempotent when already present (even at the rule limit).
    fn add_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError>;

    /// Validates and normalizes `pattern` with `ExclusionRule::parse`, removes it from the vault's
    /// exclusions (idempotent if absent), and clears `entries.local_hash` for matching Base
    /// entries of that vault so they are rehashed on the next scan.
    fn remove_exclusion(&self, vault_id: &str, pattern: &str) -> Result<(), IndexError>;

    /// Updates `vaults.filter_preset`, clearing `entries.local_hash` for the vault when disabling
    /// (`true -> false`) so previously filtered Base entries rehash safely.
    fn set_filter_preset(&self, vault_id: &str, enabled: bool) -> Result<(), IndexError>;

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

    /// Requests approval of an open hold issue (`approve_sync`) or an open trash threshold issue
    /// (`approve_gc`). Succeeds unchanged when already requested.
    fn request_approval(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;

    /// Open hold issues with an approval request, oldest first (the vault loops' mailbox).
    fn pending_approvals(&self) -> Result<Vec<InboxIssue>, IndexError>;

    /// Open trash threshold issues with an approval request, oldest first (the GC loop's
    /// mailbox).
    fn pending_gc_approvals(&self) -> Result<Vec<InboxIssue>, IndexError>;

    /// Called after the trash of the issue's vault was emptied: closes the issue as `Completed`
    /// if it is still open, together with its approval request, and succeeds unchanged if it is
    /// already closed. Leaves the vault's trash state as it is. Fails with `IssueNotFound` for a
    /// missing issue, then `IssueActionNotAllowed` when it is not a trash threshold issue.
    fn complete_gc_approval(&self, issue_id: i64) -> Result<(), IndexError>;

    /// Open issue count and largest issue id, for the status API.
    fn issue_counts(&self) -> Result<IssueCounts, IndexError>;

    /// Clears every approval request of both kinds and returns how many there were.
    fn clear_approval_requests(&self) -> Result<usize, IndexError>;

    /// Closes an open issue that is not a hold as acknowledged. A trash threshold issue can be
    /// acknowledged while its approval is requested, which withdraws the request.
    fn acknowledge(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;

    /// Atomically derives an exact exclusion rule from an open, excludable `MassChangeHold`
    /// issue's `target_path` (with `approval_requested == false`) and inserts it without closing
    /// the issue.
    fn exclude_hold_issue(&self, issue_id: i64) -> Result<InboxIssue, IndexError>;
}
