//! Daemon decisions as pure functions (`docs/modules/daemon/interface.md` §6): the per-vault
//! scheduler, error classification, and how a finished round is read and recorded. The runtime
//! (M3-d) only carries these decisions out.

/// Bucket GC scheduling.
pub mod gc_schedule;
/// Error classification and round reporting.
pub mod outcome;
/// The vault loops and the supervisor.
pub mod runtime;
/// Per-vault scheduling and triggers.
pub mod schedule;
/// File watching.
pub mod watch;
