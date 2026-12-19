//! Local-filesystem storage for LocalReel.
//!
//! This crate is the in-process candidate for `storage.provider@1.0.0` with
//! provider id `storage.local` and data contract `storage.local` /
//! `localreel.local-files/v1`. It owns [`storage::MediaUri`],
//! [`storage::Storage`], [`storage::LocalStorage`] and
//! [`storage::StorageRouter`] and has no database, network or FFmpeg
//! dependency: it can read files when no database exists. The media crate's
//! `StorageRegistry` and the T07 catalog binding are intentionally left in
//! `localreel-media` for T18b/T18c.
//!
//! `localreel-kernel` re-exports [`storage`] under its old path.

pub use localreel_foundation::error;

pub mod storage;

pub use storage::{FileStat, LocalStorage, MediaUri, Storage, StorageEntry, StorageRouter};
