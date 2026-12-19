//! Shared foundation for LocalReel persistence crates.
//!
//! `KernelError`, the in-process [`events::EventBus`] and the time helpers were
//! moved here unchanged from `localreel-kernel` so that the database, job queue
//! and local-storage candidate crates can share one error type and one event
//! bus without depending on the kernel (and without a cycle). `localreel-kernel`
//! re-exports these modules under their old paths.

pub mod error;
pub mod events;
pub mod time;

pub use error::{KernelError, Result};
