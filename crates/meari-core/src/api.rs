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
    pub pid: u32,
    pub started_at_ms: i64,
}

/// Aggregate daemon status reported on `GET /api/v1/status`. When several apply,
/// `AttentionRequired` wins over `Syncing`, which wins over `Idle`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Idle,
    Syncing,
    AttentionRequired,
}

/// Blob transfers holding transfer permits right now, across every vault.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTransfers {
    pub uploading: usize,
    pub downloading: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStatusDto {
    pub vault_id: String,
    pub local_path: String,
    /// `hold` from the database; otherwise `syncing` while the vault's round lock is held.
    pub state: VaultState,
    pub last_synced_at_ms: Option<i64>,
    /// Error of the vault's last round, if it failed.
    pub last_error: Option<String>,
    /// Why file watching could not be set up, if it could not.
    pub watch_error: Option<String>,
    /// The vault's open `mass_change_hold` issue.
    pub hold_issue_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusResponse {
    pub daemon_state: DaemonState,
    pub unresolved_issue_count: usize,
    /// Largest issue id ever issued, even if that issue was later deleted with its vault (M6);
    /// `None` before the first issue. It never decreases and ids are never reused, so a client
    /// counts new issues against an earlier value.
    pub latest_issue_id: Option<i64>,
    pub active_transfers: ActiveTransfers,
    pub vaults: Vec<VaultStatusDto>,
}

/// `GET /api/v1/vaults`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultListResponse {
    pub vaults: Vec<VaultStatusDto>,
}

/// One vault found in the bucket by listing its manifest objects under `vaults/` (M6, Y1).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteVaultDto {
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
    pub vaults: Vec<RemoteVaultDto>,
}

/// `POST /api/v1/vaults` (M7 allows `use_default_filter: false`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectVaultRequest {
    pub vault_id: String,
    pub local_path: String,
    pub use_default_filter: bool,
}

/// `GET /api/v1/vaults/{vault_id}/exclusions` and the response of its update routes (M7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultExclusionsResponse {
    pub vault_id: String,
    pub use_default_filter: bool,
    /// Normalized user exclusion rules, ordered lexicographically.
    pub rules: Vec<String>,
}

/// `POST /api/v1/vaults/{vault_id}/exclusions/add` and `.../remove` (M7).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExclusionPatternRequest {
    pub pattern: String,
}

/// `POST /api/v1/vaults/{vault_id}/exclusions/default-filter` (M7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultFilterRequest {
    pub use_default_filter: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirEntryDto {
    pub name: String,
    pub is_dir: bool,
    pub status: SyncStatus,
    pub hash_short: Option<String>,
    pub size: u64,
    pub mtime_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirListingResponse {
    pub vault_id: String,
    pub current_dir: String,
    pub parent_dir: Option<String>,
    pub items: Vec<DirEntryDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchEntryDto {
    pub parent_dir: String,
    pub name: String,
    pub is_dir: bool,
    pub status: SyncStatus,
    pub size: u64,
    pub mtime_ms: i64,
}

/// `GET /api/v1/vaults/{vault_id}/search`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResponse {
    pub vault_id: String,
    pub query: String,
    pub items: Vec<SearchEntryDto>,
    /// More entries matched than `items` holds.
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashItemDto {
    pub original_parent: String,
    pub original_name: String,
    pub hash_short: String,
    pub size: u64,
    pub deleted_at_ms: i64,
}

/// `GET /api/v1/vaults/{vault_id}/trash`. Totals cover the whole trash; `items` holds the
/// newest of the entries under `dir`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashListResponse {
    pub vault_id: String,
    /// The filter that was applied; `""` is the whole vault.
    pub dir: String,
    pub total_count: usize,
    pub total_bytes: u64,
    /// Entries whose original parent is `dir` or lies under it.
    pub matched_count: usize,
    pub items: Vec<TrashItemDto>,
}

/// Identifies one trash entry: a path is trashed at most once per manifest commit, and
/// `deleted_at_ms` is that commit's strictly increasing `updated_at_ms`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashItemRef {
    pub original_parent: String,
    pub original_name: String,
    pub deleted_at_ms: i64,
}

/// `POST /api/v1/vaults/{vault_id}/trash/restore`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTrashRequest {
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreItemResult {
    pub item: TrashItemRef,
    pub status: RestoreItemStatus,
    /// Vault-relative path for `restored`, `already_present`, and `restore_path_blocked`.
    pub path: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTrashResponse {
    pub vault_id: String,
    /// One result per requested item, in request order.
    pub results: Vec<RestoreItemResult>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InboxAction {
    ApproveSync,
    ExcludePath,
    Acknowledge,
    ApproveGc,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxIssueDto {
    pub issue_id: i64,
    pub vault_id: String,
    pub kind: IssueKind,
    pub target_path: String,
    pub detail_msg: String,
    pub approval_requested: bool,
    /// `None` while the issue is open.
    pub resolution: Option<IssueResolution>,
    pub available_actions: Vec<InboxAction>,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxListResponse {
    pub issues: Vec<InboxIssueDto>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIssueRequest {
    pub action: InboxAction,
}

/// `approve_sync` only records the request (`resolved: false, follow_up_triggered: true`);
/// the daemon's round closes the issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIssueResponse {
    pub issue_id: i64,
    pub resolved: bool,
    pub follow_up_triggered: bool,
}

/// `POST /api/v1/session/code`: a one-time browser login code.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCodeResponse {
    pub code: String,
    /// `http://127.0.0.1:<port>/login?code=<code>`.
    pub login_url: String,
    pub expires_in_secs: u64,
}

/// Machine-readable error code of [`ApiError`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApiErrorCode {
    BadRequest,
    Unauthorized,
    Forbidden,
    NotFound,
    MethodNotAllowed,
    /// The issue is closed; `replaced_by` names its successor when it was superseded.
    IssueClosed,
    ActionNotAllowed,
    /// The vault id is taken or its path overlaps another vault.
    VaultConflict,
    /// The vault is registered on a different remote than the daemon's.
    RemoteMismatch,
    Internal,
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
    pub error: ApiErrorCode,
    pub message: String,
    pub replaced_by: Option<i64>,
}
