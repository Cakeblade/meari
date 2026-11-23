//! Default cross-vault [`GcPlanner`]: trash retention, reference-safe orphan blobs, threshold warning.

use crate::policy::{GcPlanInput, GcPlanOutput, GcPlanner};

/// Default GC planner.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultGcPlanner;

impl GcPlanner for DefaultGcPlanner {
    fn plan_gc(&self, _input: GcPlanInput<'_>) -> GcPlanOutput {
        todo!("M1-a-03: GC planning")
    }
}
