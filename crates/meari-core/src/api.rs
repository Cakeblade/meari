//! `127.0.0.1` control API DTOs (`docs/modules/frontend/interface.md`) shared by the daemon's
//! HTTP layer, the CLI, and the tray.

use serde::{Deserialize, Serialize};

use crate::index::{IssueKind, IssueResolution, VaultState};
use crate::model::SyncStatus;

/// Port the daemon listens on unless `--http-port` says otherwise.
pub const DEFAULT_HTTP_PORT: u16 = 47700;

/// Request header that carries the API token on `/api/v1` paths.
pub const TOKEN_HEADER: &str = "X-Meari-Token";

/// Discovery file in the state folder (`docs/data-spec.md` §5).
pub const DISCOVERY_FILE: &str = "http.json";

/// API token file in the state folder (`docs/data-spec.md` §5).
pub const TOKEN_FILE: &str = "api.token";

/// Windows app id of Meari's notifications. `meari install` registers it under
/// `HKCU\Software\Classes\AppUserModelId`; the tray uses it only while that registration exists,
/// because Windows drops toasts from an unregistered id (docs/plans/M6.md M6-0, M6-d).
pub const APP_USER_MODEL_ID: &str = "Meari.Tray";

/// Contents of the discovery file the daemon writes after binding its port and removes on a
/// clean shutdown. A stale file is told apart by the daemon lock, not by these fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpDiscovery {
    /// The port actually bound (the OS picks one for `--http-port 0`).
    pub port: u16,
    /// Process ID of the running daemon.
    pub pid: u32,
    /// Daemon start timestamp in Unix milliseconds.
    pub started_at_ms: i64,
}

/// Aggregate daemon status reported on `GET /api/v1/status`. `SetupRequired` is reported while
/// the daemon is waiting in setup-only mode; otherwise, when several apply, `AttentionRequired`
/// wins over `Syncing`, which wins over `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    /// Remote storage and device settings are missing; waiting for initial setup via `/settings`.
    SetupRequired,
    /// No vault is syncing and no open issues or errors require attention.
    Idle,
    /// At least one vault is currently running a sync round.
    Syncing,
    /// At least one vault is in `Hold`, has an error, or has unresolved issues.
    AttentionRequired,
}

/// Blob transfers holding transfer permits right now, across every vault.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTransfers {
    /// Number of active blob uploads.
    pub uploading: usize,
    /// Number of active blob downloads.
    pub downloading: usize,
}

/// Per-vault status summary returned in daemon status and vault list responses.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStatusDto {
    /// Unique identifier of the vault.
    pub vault_id: String,
    /// Local filesystem root path of the vault.
    pub local_path: String,
    /// `hold` from the database; otherwise `syncing` while the vault's round lock is held.
    pub state: VaultState,
    /// Timestamp of the last completed sync round in Unix milliseconds.
    pub last_synced_at_ms: Option<i64>,
    /// Error of the vault's last round, if it failed.
    pub last_error: Option<String>,
    /// Why file watching could not be set up, if it could not.
    pub watch_error: Option<String>,
    /// The vault's open `mass_change_hold` issue.
    pub hold_issue_id: Option<i64>,
}

/// Response payload for `GET /api/v1/status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusResponse {
    /// Aggregate daemon operational state.
    pub daemon_state: DaemonState,
    /// Number of currently open issues in the inbox.
    pub unresolved_issue_count: usize,
    /// Largest issue id ever issued, even if that issue was later deleted with its vault (M6);
    /// `None` before the first issue. It never decreases and ids are never reused, so a client
    /// counts new issues against an earlier value.
    pub latest_issue_id: Option<i64>,
    /// Counts of currently active blob transfers.
    pub active_transfers: ActiveTransfers,
    /// Status summaries for all locally registered vaults.
    pub vaults: Vec<VaultStatusDto>,
}

/// `GET /api/v1/vaults`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultListResponse {
    /// Locally registered vaults and their current states.
    pub vaults: Vec<VaultStatusDto>,
}

/// One vault found in the bucket by listing its manifest objects under `vaults/` (M6, Y1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteVaultDto {
    /// Unique identifier of the remote vault.
    pub vault_id: String,
    /// Size of the vault's manifest object in bytes, from the listing.
    pub manifest_size: u64,
    /// When the manifest object was last written, in remote Unix milliseconds, from the listing.
    pub last_modified_ms: i64,
    /// This device's folder when a vault with this id is registered here on the daemon's
    /// remote; `None` when it is not registered or is registered on another remote.
    pub local_path: Option<String>,
}

/// `GET /api/v1/remote-vaults`, ordered by `vault_id`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteVaultListResponse {
    /// Remote vaults discovered in the configured bucket.
    pub vaults: Vec<RemoteVaultDto>,
}

/// `POST /api/v1/vaults` (M7 allows `use_default_filter: false`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectVaultRequest {
    /// Vault identifier to register or connect.
    pub vault_id: String,
    /// Local directory path to bind to the vault.
    pub local_path: String,
    /// Whether to enable the built-in default path filter.
    pub use_default_filter: bool,
}

/// `GET /api/v1/vaults/{vault_id}/exclusions` and the response of its update routes (M7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultExclusionsResponse {
    /// Vault identifier.
    pub vault_id: String,
    /// Whether the built-in default path filter is enabled.
    pub use_default_filter: bool,
    /// Normalized user exclusion rules, ordered lexicographically.
    pub rules: Vec<String>,
}

/// `POST /api/v1/vaults/{vault_id}/exclusions/add` and `.../remove` (M7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionPatternRequest {
    /// Raw exclusion pattern to validate, normalize, and add or remove.
    pub pattern: String,
}

/// `POST /api/v1/vaults/{vault_id}/exclusions/default-filter` (M7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultFilterRequest {
    /// Desired state of the built-in default path filter.
    pub use_default_filter: bool,
}

/// Single entry in a vault directory listing response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryDto {
    /// Direct child file or directory name.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Current synchronization status.
    pub status: SyncStatus,
    /// Short hex prefix of the content hash for files, or `None` for directories/unhashed entries.
    pub hash_short: Option<String>,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification time in Unix milliseconds.
    pub mtime_ms: i64,
}

/// Response payload for `GET /api/v1/vaults/{vault_id}/entries`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirListingResponse {
    /// Vault identifier.
    pub vault_id: String,
    /// Normalized vault-relative directory path being listed (`""` for root).
    pub current_dir: String,
    /// Parent directory path, or `None` when `current_dir` is the vault root.
    pub parent_dir: Option<String>,
    /// Direct child entries ordered directories-first then by name.
    pub items: Vec<DirEntryDto>,
}

/// Single entry in a vault filename search response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchEntryDto {
    /// Vault-relative parent directory (`""` for root).
    pub parent_dir: String,
    /// Direct child file or directory name.
    pub name: String,
    /// Whether the entry is a directory.
    pub is_dir: bool,
    /// Current synchronization status.
    pub status: SyncStatus,
    /// File size in bytes (`0` for directories).
    pub size: u64,
    /// Last modification time in Unix milliseconds.
    pub mtime_ms: i64,
}

/// `GET /api/v1/vaults/{vault_id}/search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    /// Vault identifier.
    pub vault_id: String,
    /// Search keyword evaluated by the query.
    pub query: String,
    /// Matching entries up to the result limit.
    pub items: Vec<SearchEntryDto>,
    /// More entries matched than `items` holds.
    pub truncated: bool,
}

/// Single soft-deleted file entry in a trash listing response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashItemDto {
    /// Vault-relative parent directory before deletion.
    pub original_parent: String,
    /// File name before deletion.
    pub original_name: String,
    /// Short hex prefix of the deleted file's content hash.
    pub hash_short: String,
    /// File size in bytes.
    pub size: u64,
    /// Manifest commit timestamp when the entry was trashed, in Unix milliseconds.
    pub deleted_at_ms: i64,
}

/// `GET /api/v1/vaults/{vault_id}/trash`. Totals cover the whole trash; `items` holds the
/// newest of the entries under `dir`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashListResponse {
    /// Vault identifier.
    pub vault_id: String,
    /// The filter that was applied; `""` is the whole vault.
    pub dir: String,
    /// Total number of entries in the vault's trash.
    pub total_count: usize,
    /// Total byte size of all entries in the vault's trash.
    pub total_bytes: u64,
    /// Entries whose original parent is `dir` or lies under it.
    pub matched_count: usize,
    /// Newest matching trash items within the page limit.
    pub items: Vec<TrashItemDto>,
}

/// Identifies one trash entry: a path is trashed at most once per manifest commit, and
/// `deleted_at_ms` is that commit's strictly increasing `updated_at_ms`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashItemRef {
    /// Vault-relative parent directory before deletion.
    pub original_parent: String,
    /// File name before deletion.
    pub original_name: String,
    /// Manifest commit timestamp when the entry was trashed, in Unix milliseconds.
    pub deleted_at_ms: i64,
}

/// `POST /api/v1/vaults/{vault_id}/trash/restore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTrashRequest {
    /// Trash entries to restore into the vault.
    pub items: Vec<TrashItemRef>,
}

/// What became of one requested trash entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreItemStatus {
    /// Committed back into the vault at `path`.
    Restored,
    /// The same content already sits at `path`; nothing changed.
    AlreadyPresent,
    /// No such trash entry (never there, or already restored).
    NotFound,
    /// An ancestor at `path` is a file or differs only in letter case.
    RestorePathBlocked,
    /// The entry's blob is gone from the remote.
    BlobMissing,
}

/// Per-item outcome of a trash restore request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreItemResult {
    /// Requested trash entry reference.
    pub item: TrashItemRef,
    /// Outcome status for this item.
    pub status: RestoreItemStatus,
    /// Vault-relative path for `restored`, `already_present`, and `restore_path_blocked`.
    pub path: Option<String>,
}

/// Response payload for `POST /api/v1/vaults/{vault_id}/trash/restore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTrashResponse {
    /// Vault identifier.
    pub vault_id: String,
    /// One result per requested item, in request order.
    pub results: Vec<RestoreItemResult>,
}

/// Action a user can take on an [`InboxIssueDto`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxAction {
    /// Approve a held sync batch so the next round commits it.
    ApproveSync,
    /// Add an exact exclusion rule for the held issue's `target_path`.
    ExcludePath,
    /// Dismiss a `Conflict`, `Blocked`, or `TrashThreshold` issue.
    Acknowledge,
    /// Approve emptying the vault's remote trash on a `TrashThreshold` issue.
    ApproveGc,
}

/// Issue inbox item serialized for the local HTTP control API.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIssueDto {
    /// Monotonically assigned issue identifier.
    pub issue_id: i64,
    /// Vault that raised this issue.
    pub vault_id: String,
    /// Category of the issue.
    pub kind: IssueKind,
    /// Vault-relative path associated with the issue, or empty if vault-wide.
    pub target_path: String,
    /// Human-readable details describing the issue.
    pub detail_msg: String,
    /// Whether approval has already been requested for this issue.
    pub approval_requested: bool,
    /// `None` while the issue is open.
    pub resolution: Option<IssueResolution>,
    /// Actions currently permitted on this issue.
    pub available_actions: Vec<InboxAction>,
    /// Creation timestamp in Unix milliseconds.
    pub created_at_ms: i64,
}

/// Response payload for `GET /api/v1/inbox`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxListResponse {
    /// Matching inbox issues, ordered newest first.
    pub issues: Vec<InboxIssueDto>,
}

/// Request payload for `POST /api/v1/inbox/{issue_id}/resolve`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIssueRequest {
    /// Action to apply to the issue.
    pub action: InboxAction,
}

/// `approve_sync` only records the request (`resolved: false, follow_up_triggered: true`);
/// the daemon's round closes the issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIssueResponse {
    /// Identifier of the targeted issue.
    pub issue_id: i64,
    /// Whether the issue is now closed.
    pub resolved: bool,
    /// Whether a follow-up sync or GC round was triggered.
    pub follow_up_triggered: bool,
}

/// `POST /api/v1/session/code`: a one-time browser login code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCodeResponse {
    /// One-time login code.
    pub code: String,
    /// `http://127.0.0.1:<port>/login?code=<code>`.
    pub login_url: String,
    /// Lifetime of the one-time code in seconds.
    pub expires_in_secs: u64,
}

/// Machine-readable error code of [`ApiError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCode {
    /// Request parameters or payload failed validation (`HTTP` 400).
    BadRequest,
    /// Missing or invalid API token or session (`HTTP` 401).
    Unauthorized,
    /// Caller is not permitted to perform this operation (`HTTP` 403).
    Forbidden,
    /// Requested vault, path, or issue was not found (`HTTP` 404).
    NotFound,
    /// HTTP method is not supported for this route (`HTTP` 405).
    MethodNotAllowed,
    /// The issue is closed; `replaced_by` names its successor when it was superseded.
    IssueClosed,
    /// Requested action is not valid for the issue's kind or current state (`HTTP` 409).
    ActionNotAllowed,
    /// The vault id is taken or its path overlaps another vault.
    VaultConflict,
    /// The vault is registered on a different remote than the daemon's.
    RemoteMismatch,
    /// Unexpected internal daemon error (`HTTP` 500).
    Internal,
    /// Endpoint or feature is not implemented (`HTTP` 501).
    NotImplemented,
    /// Try again later: the remote failed or the daemon is shutting down.
    Unavailable,
}

impl ApiErrorCode {
    /// The HTTP status code that carries this error.
    pub fn http_status(self) -> u16 {
        match self {
            Self::BadRequest => 400,
            Self::Unauthorized => 401,
            Self::Forbidden => 403,
            Self::NotFound => 404,
            Self::MethodNotAllowed => 405,
            Self::IssueClosed
            | Self::ActionNotAllowed
            | Self::VaultConflict
            | Self::RemoteMismatch => 409,
            Self::Internal => 500,
            Self::NotImplemented => 501,
            Self::Unavailable => 503,
        }
    }
}

/// Body of every error response on `/api/v1` paths.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    /// Machine-readable error code.
    pub error: ApiErrorCode,
    /// Human-readable error message.
    pub message: String,
    /// Successor hold issue ID when `error` is [`ApiErrorCode::IssueClosed`] due to supersession.
    pub replaced_by: Option<i64>,
}
