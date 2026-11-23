//! Default [`ConflictNamer`]: `stem (device).ext`, numbered on collision.

use crate::policy::{ConflictNameInput, ConflictNamer};

/// Default conflict copy namer.
#[derive(Clone, Copy, Debug, Default)]
pub struct DefaultConflictNamer;

impl ConflictNamer for DefaultConflictNamer {
    fn resolve_name(&self, _input: ConflictNameInput<'_>) -> String {
        todo!("M1-a-02: conflict copy naming")
    }
}
