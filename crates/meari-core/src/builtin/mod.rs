//! Default built-in implementations of the pure policy traits.

mod conflict_namer;
mod exclusions;
mod gc_planner;
mod path_filter;
mod sync_planner;

pub use conflict_namer::DefaultConflictNamer;
pub use exclusions::{
    ExclusionRule, ExclusionRuleError, MAX_EXCLUSION_PATTERN_BYTES, MAX_EXCLUSION_RULES,
    VaultPathFilter,
};
pub use gc_planner::DefaultGcPlanner;
pub use path_filter::DefaultPathFilter;
pub use sync_planner::DefaultSyncPlanner;
