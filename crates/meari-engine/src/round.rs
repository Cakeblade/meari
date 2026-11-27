//! Pure decisions shared by the stages of a synchronization round.

mod approval;
mod exclusions;
mod index;
mod manifest;

use meari_core::model::NodeSnapshot;
use meari_core::policy::ConflictOp;

pub use approval::{ApprovalReason, approval_token, empty_side_reasons};
pub use exclusions::{ExclusionInput, Exclusions, SkipReason, SkippedEntry, exclusions};
pub use index::{Applied, ConflictResult, LocalResult, index_mutations};
pub use manifest::{RoundError, base_snapshots, next_manifest, remote_snapshots};

fn conflict_copy(op: &ConflictOp) -> NodeSnapshot {
    NodeSnapshot {
        name: op.conflict_copy_name.clone(),
        ..op.local_entry.clone()
    }
}
