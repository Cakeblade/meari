//! Default built-in implementations of the pure policy traits.

mod conflict_namer;
mod gc_planner;
mod path_filter;
mod sync_planner;

pub use conflict_namer::DefaultConflictNamer;
pub use gc_planner::DefaultGcPlanner;
pub use path_filter::DefaultPathFilter;
pub use sync_planner::DefaultSyncPlanner;
