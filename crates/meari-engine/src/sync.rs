//! Synchronization orchestrator wiring `SyncPlanner`, `ObjectStore`, `ManifestCodec`, and `StateIndex`.

use std::sync::Arc;

use meari_core::daemon::{ContentHasher, PathFilter};
use meari_core::index::StateIndex;
use meari_core::policy::{ConflictNamer, GcPlanner, SyncPlanner};
use meari_core::storage::{ManifestCodec, ObjectStore};
use thiserror::Error;

/// Top-level synchronization engine errors.
#[derive(Debug, Error)]
pub enum EngineError {
    #[error("storage error: {0}")]
    Storage(#[from] meari_core::storage::StorageError),
    #[error("manifest codec error: {0}")]
    Codec(#[from] meari_core::storage::CodecError),
    #[error("local index error: {0}")]
    Index(#[from] meari_core::index::IndexError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

/// Composable synchronization engine accepting trait implementations for every swappable boundary.
pub struct SyncEngine {
    pub store: Arc<dyn ObjectStore>,
    pub codec: Arc<dyn ManifestCodec>,
    pub index: Arc<dyn StateIndex>,
    pub planner: Arc<dyn SyncPlanner>,
    pub conflict_namer: Arc<dyn ConflictNamer>,
    pub gc_planner: Arc<dyn GcPlanner>,
    pub hasher: Arc<dyn ContentHasher>,
    pub path_filter: Arc<dyn PathFilter>,
}

impl std::fmt::Debug for SyncEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Every field is a swappable trait object without a meaningful Debug form.
        formatter.debug_struct("SyncEngine").finish_non_exhaustive()
    }
}
