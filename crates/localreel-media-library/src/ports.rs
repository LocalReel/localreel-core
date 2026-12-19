//! Ports the media library calls into other owners.
//!
//! 18b does **not** own `media_variants` or `media_tracks` (both are 18c) and
//! does not write `media_state` (T19). Two things cross those boundaries:
//!
//! * discovery invalidation: when a file's size/mtime changed, its derived
//!   artifacts (`media_variants`) and embedded tracks (`media_tracks`) must be
//!   dropped in the **same transaction** as the `media` update;
//! * probe track replacement: a guarded probe update and the wholesale
//!   replacement of embedded tracks happen atomically.
//!
//! Both go through [`DerivedStatePort`], implemented by the legacy compatibility
//! layer in 18b and handed to the processing/tracks owner in 18c. The library
//! and the scanner contain **no SQL** against `media_variants` or
//! `media_tracks`.
//!
//! A port implementation runs on the library's write connection *inside* the
//! library's transaction: it must not open or commit its own transaction.

use localreel_foundation::error::Result;
use localreel_media_contract::v1::ProbeSnapshot;
use rusqlite::Connection;

/// Which derived state of one media row becomes stale.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidationScope {
    /// `media_variants` (transcodes, HLS packages, thumbnails).
    Variants,
    /// Embedded `media_tracks` rows.
    EmbeddedTracks,
}

/// Derived-state owner seam (18c). See the module documentation.
pub trait DerivedStatePort: Send + Sync {
    /// Invalidate derived rows for `media_id` inside the caller's transaction.
    /// Must not begin/commit/rollback a transaction itself.
    fn invalidate_media(
        &self,
        tx: &Connection,
        media_id: i64,
        scope: InvalidationScope,
    ) -> Result<()>;

    /// Replace the embedded tracks of `media_id` from `probe` inside the
    /// caller's transaction; returns how many tracks were written.
    fn replace_embedded_tracks(
        &self,
        tx: &Connection,
        media_id: i64,
        probe: &ProbeSnapshot,
    ) -> Result<usize>;
}

/// Default port when no derived-state owner is installed.
///
/// It never writes `media_variants`/`media_tracks`: the library reports
/// `deferred_invalidation = true` instead (D10). The legacy facade and the
/// candidate harness always install the compatibility port, so old behaviour is
/// unchanged; 18c replaces that implementation with the processing/tracks owner.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoDerivedState;

impl DerivedStatePort for NoDerivedState {
    fn invalidate_media(
        &self,
        _tx: &Connection,
        _media_id: i64,
        _scope: InvalidationScope,
    ) -> Result<()> {
        Ok(())
    }

    fn replace_embedded_tracks(
        &self,
        _tx: &Connection,
        _media_id: i64,
        _probe: &ProbeSnapshot,
    ) -> Result<usize> {
        Ok(0)
    }
}
