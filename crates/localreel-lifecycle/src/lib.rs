//! The Windows install lifecycle contract for LocalReel desktop.
//!
//! One install root has exactly one owner of the version pointer:
//! this crate. Setup and its uninstaller create the stable entry point,
//! maintenance files and system registration; Electron and Core only run
//! payloads selected through [`Installation::resolve_active_entry`]. Update,
//! repair and recovery all go through the same exclusive lock, journal and
//! active-pointer write, so an interrupted transaction can always be traced
//! back to the last verified generation.

pub mod backup;
pub mod error;
pub mod legacy;
pub mod lock;
pub mod manager;
pub mod model;
pub mod pathguard;
pub mod store;

pub use backup::{
    backup_sqlite, restore_sqlite, verify_backup, BackupReport, SqliteBackupManifest,
};
pub use error::LifecycleError;
pub use legacy::{classify_legacy, LegacyDecision, LegacyDiscovery, LegacyInventory};
pub use manager::{
    ApplyOptions, ApplyOutcome, FaultPoint, Installation, RecoveryAction, RecoveryOutcome,
    UninstallReport,
};
pub use model::{
    ActiveState, InstallIdentity, InstallStatus, Journal, JournalPhase, LifecycleOperation,
    ReleaseFile, ReleaseManifest, ReleaseRef, Version,
};
