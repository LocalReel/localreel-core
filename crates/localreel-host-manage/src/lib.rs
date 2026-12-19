//! DB-free LocalReel host management and T18/18a persistence harness.
//!
//! 18a moves plugin permission grants out of the business database into the
//! host-owned file ledger (`<data_dir>/user/grants.json` +
//! `grants.meta.json`), makes [`localreel_plugin::PluginHost`] constructible
//! with `Option<Database>`, and extracts the DB driver / migration runner /
//! job queue / local storage into independent in-process candidate crates.
//!
//! This crate proves the "manage plugins without a database, account or HTTP"
//! path:
//!
//! * [`manager::HostManager`] - list/status/inspect/stage/install/enable/
//!   disable/restart/uninstall/grant/revoke/capabilities/import-legacy-grants,
//!   all over the package directory, host TOML and file ledger;
//! * [`harness`] - explicit `legacy|candidate|alt` profile switching over one
//!   `localreel.db` / `sys_jobs`, plus the legacy grant import / revocation /
//!   rollback scenarios;
//! * [`contracts`] - frozen capability and data-contract declarations;
//! * [`migrate`] - the unified `kernel` -> `media` -> `plugin` migration plan
//!   (the unchanged server CLI applies plugin only in `serve`; T19/T10 unify).
//!
//! Nothing here changes `localreel-server`, `localreel-api` or the production
//! configuration; the CLI is local-only and opens no network listener.

pub mod config;
pub mod contracts;
pub mod error;
pub mod harness;
pub mod manager;
pub mod migrate;
pub mod profile;

pub use error::{HostError, Result};
pub use manager::HostManager;
pub use profile::{sequence_for, PersistenceProfile};

/// Crate version, matching the workspace.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
