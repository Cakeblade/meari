//! Pure, side-effect-free synchronization, conflict naming, and GC policy traits.

use serde::{Deserialize, Serialize};

use crate::model::{EntryKey, NodeSnapshot, TaggedHash, TrashEntry, VaultManifestView};

/// Safety thresholds that pause a sync batch for user approval when exceeded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SafetyThresholds {
    pub max_batch_create_count: usize,
    pub max_batch_upload_bytes: u64,
    pub max_batch_delete_count: usize,
}

impl Default for SafetyThresholds {
    fn default() -> Self {
        Self {
            max_batch_create_count: 500,
            max_batch_upload_bytes: 512 * 1024 * 1024,
            max_batch_delete_count: 200,
        }
    }
}

/// Reason a sync batch was placed on hold awaiting user confirmation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HoldReason {
    MassCreate,
    MassUploadBytes,
    MassDelete,
}

/// Local-to-remote upload operation planned by [`SyncPlanner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UploadOp {
    pub entry: NodeSnapshot,
}

/// Remote-to-local download operation planned by [`SyncPlanner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadOp {
    pub entry: NodeSnapshot,
}

/// Remote soft-delete (move to logical trash) operation planned by [`SyncPlanner`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashOp {
    pub entry: NodeSnapshot,
}

/// Non-destructive conflict resolution operation: keep remote at original path and
/// preserve local version under a device-tagged sibling name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictOp {
    pub local_entry: NodeSnapshot,
    pub remote_entry: NodeSnapshot,
    pub conflict_copy_name: String,
}

/// Action plan emitted by [`SyncPlanner`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncPlan {
    pub uploads: Vec<UploadOp>,
    pub downloads: Vec<DownloadOp>,
    pub local_deletes: Vec<EntryKey>,
    pub remote_trash_moves: Vec<TrashOp>,
    pub conflicts: Vec<ConflictOp>,
    pub base_only_updates: Vec<NodeSnapshot>,
    /// Entries deleted on both sides: drop from Base without any transfer.
    pub base_removals: Vec<EntryKey>,
}

/// Fixed input snapshot for 3-way synchronization planning.
#[derive(Clone, Debug)]
pub struct SyncPlanInput<'a> {
    pub vault_id: &'a str,
    pub device_name: &'a str,
    pub local_entries: &'a [NodeSnapshot],
    pub base_entries: &'a [NodeSnapshot],
    pub remote_entries: &'a [NodeSnapshot],
    pub safety_limits: SafetyThresholds,
}

/// Fixed output of 3-way synchronization planning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncPlanOutput {
    /// Passed safety checks and ready for immediate execution.
    Ready(SyncPlan),
    /// Exceeded a safety threshold and requires explicit user approval.
    Hold {
        reason: HoldReason,
        summary_path: String,
        affected_count: usize,
        affected_bytes: u64,
        pending_plan: SyncPlan,
    },
}

/// Stateless 3-way sync decision engine (`(Base, Local, Remote) -> SyncPlanOutput`).
pub trait SyncPlanner: Send + Sync {
    fn plan(&self, input: SyncPlanInput<'_>) -> SyncPlanOutput;
}

/// Input for generating a non-colliding device-tagged conflict filename.
#[derive(Clone, Debug)]
pub struct ConflictNameInput<'a> {
    pub original_name: &'a str,
    pub device_name: &'a str,
    pub sibling_names: &'a [String],
}

/// Generates conflict copy names such as `"report.final (win-desktop).docx"`.
pub trait ConflictNamer: Send + Sync {
    fn resolve_name(&self, input: ConflictNameInput<'_>) -> String;
}

/// Warning emitted when remote logical trash exceeds configured size or count thresholds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashWarning {
    pub total_bytes: u64,
    pub total_count: usize,
}

/// Input for cross-vault trash retention and orphan blob GC planning.
#[derive(Clone, Debug)]
pub struct GcPlanInput<'a> {
    pub all_vault_manifests: &'a [VaultManifestView],
    pub now_ms: i64,
    pub retention_ms: i64,
    pub trash_warn_bytes: u64,
    pub trash_warn_count: usize,
}

/// Output of cross-vault GC planning.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GcPlanOutput {
    pub expired_orphan_blobs: Vec<TaggedHash>,
    pub pruned_trash_entries_per_vault: Vec<(String, Vec<TrashEntry>)>,
    pub threshold_warning: Option<TrashWarning>,
}

/// Stateless reference-counting GC planner across all vaults in a bucket.
pub trait GcPlanner: Send + Sync {
    fn plan_gc(&self, input: GcPlanInput<'_>) -> GcPlanOutput;
}
