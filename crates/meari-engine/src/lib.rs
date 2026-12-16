//! Synchronization engine, streaming BLAKE3 hasher, and daemon runtime orchestration.
//!
//! Organizes local filesystem scanning and apply, round planning and manifest merging,
//! vault sync execution, trash restoration, bucket garbage collection, advisory locks,
//! and the per-vault daemon runtime.

pub mod daemon;
pub mod gc;
pub mod hasher;
pub mod local;
pub mod lock;
pub mod restore;
pub mod round;
pub mod sync;
