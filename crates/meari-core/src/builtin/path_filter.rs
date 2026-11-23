//! Built-in zero-config [`PathFilter`]: temp/lock files, OS metadata, and dev artifact folders.

use crate::daemon::{FilterContext, FilterDecision, PathFilter};

/// Default built-in path filter (rules in `docs/modules/daemon/overview.md` §3).
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultPathFilter;

impl PathFilter for DefaultPathFilter {
    fn evaluate(&self, _ctx: &FilterContext<'_>) -> FilterDecision {
        todo!("M1-a-01: built-in filter rules")
    }
}
