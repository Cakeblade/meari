//! Default 3-way [`SyncPlanner`] (rules R1–R10 in `docs/modules/sync-policy/interface.md` §2).

use std::sync::Arc;

use crate::policy::{ConflictNamer, SyncPlanInput, SyncPlanOutput, SyncPlanner};

/// Default 3-way sync planner. Names conflict copies with the given [`ConflictNamer`].
pub struct DefaultSyncPlanner {
    namer: Arc<dyn ConflictNamer>,
}

impl DefaultSyncPlanner {
    pub fn new(namer: Arc<dyn ConflictNamer>) -> Self {
        Self { namer }
    }
}

impl SyncPlanner for DefaultSyncPlanner {
    fn plan(&self, _input: SyncPlanInput<'_>) -> SyncPlanOutput {
        let _ = &self.namer;
        todo!("M1-b: 3-way planning")
    }
}
