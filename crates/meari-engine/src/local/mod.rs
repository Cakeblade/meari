//! Local vault filesystem operations.

use std::time::{SystemTime, UNIX_EPOCH};

pub mod apply;
pub(crate) mod cleanup;
pub mod scan;
pub(crate) mod temporary;

/// Modification time as nanoseconds since the Unix epoch, negative before 1970 and saturated
/// at the `i64` limits. Scanning and the apply rechecks must agree on this value, so it lives
/// in one place.
fn system_time_ns(time: SystemTime) -> i64 {
    let nanos = match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i128::try_from(duration.as_nanos()).unwrap_or(i128::MAX),
        Err(error) => -i128::try_from(error.duration().as_nanos()).unwrap_or(i128::MAX),
    };
    i64::try_from(nanos).unwrap_or(if nanos < 0 { i64::MIN } else { i64::MAX })
}
