//! Pure domain models, fixed trait contracts, and stateless policies for Meari.
//!
//! This crate defines the shared types, object key conventions, synchronization
//! and GC planning traits, storage/index abstractions, and local HTTP control DTOs
//! without performing any I/O.

pub mod api;
pub mod builtin;
pub mod daemon;
pub mod index;
pub mod model;
pub mod names;
pub mod policy;
pub mod storage;
