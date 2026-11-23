//! Shared `127.0.0.1` HTTP API DTOs consumed by the daemon, CLI, web dashboard, and future tray.

use serde::{Deserialize, Serialize};

use crate::index::{IssueKind, VaultState};
use crate::model::SyncStatus;

/// Aggregate daemon status reported on `GET /api/v1/status`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonState {
    Idle,
    Syncing,
    AttentionRequired,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTransfers {
    pub uploading: usize,
    pub downloading: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultStatusDto {
    pub vault_id: String,
    pub local_path: String,
    pub state: VaultState,
    pub last_synced_at_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusResponse {
    pub daemon_state: DaemonState,
    pub unresolved_issue_count: usize,
    pub active_transfers: ActiveTransfers,
    pub vaults: Vec<VaultStatusDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteVaultSummaryDto {
    pub vault_id: String,
    pub connected: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectVaultRequest {
    pub vault_id: String,
    pub local_path: String,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashItemDto {
    pub original_parent: String,
    pub original_name: String,
    pub hash_short: String,
    pub size: u64,
    pub deleted_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrashListResponse {
    pub vault_id: String,
    pub total_bytes: u64,
    pub items: Vec<TrashItemDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreTrashRequest {
    pub original_parent: String,
    pub original_name: String,
    pub deleted_at_ms: i64,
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveIssueResponse {
    pub issue_id: i64,
    pub resolved: bool,
    pub follow_up_triggered: bool,
}
