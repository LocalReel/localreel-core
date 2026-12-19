//! Legacy `localreel_media::service` — compatibility facade over the new
//! components (18b).
//!
//! `MediaService` keeps every public method and signature the API, server and
//! old tests rely on. Internally:
//!
//! * library-owned methods delegate to [`MediaLibrary`] (sources, media reads,
//!   series/feed/folders, guarded probe publication, metadata store, thumbnail
//!   paths, probe candidates);
//! * scan history reads delegate to the scanner's [`ScanStore`] (readable even
//!   when no scanner provider is active);
//! * `apply_probe_for_media` maps the kernel `ProbeResult` to the contract's
//!   `ProbeSnapshot` and lets the library run the T02-guarded update + the
//!   same-transaction derived-state port (embedded tracks);
//! * 18c: `media_variants` cache queries/GC and `media_tracks` read/replace now
//!   delegate to [`localreel_media_processing::MediaProcessing`], which owns all
//!   SQL for those tables and the provenance/port policy; old method signatures
//!   stay here unchanged.
//! * T19 methods stay here for the next route: `media_state` read/write,
//!   `delete_source` and the remaining cross-owner parts of the compatibility
//!   layer.
//!
//! Transitional direct SQL writers in this crate (not moved in 18b; T19 routes
//! them through the library API). "Direct" means the module itself issues the
//! owner-table DML:
//!
//! * this file (`service.rs`): `delete_source` (T19 `media_state` plus
//!   artifact files and a read-only variant listing), `get_state`/`save_state`/
//!   `patch_state` (`media_state`, T19);
//! * `legacy.rs`: the legacy-database import writes `sources`/`media` and
//!   preserved state.
//!
//! **Delegations, not direct writers (18c):** `find_variant`, `record_variant*`,
//! `touch_*`, `cache_stats`, `gc_*`, `replace_probe_tracks`, `list_tracks` and
//! `get_track` call `localreel-media-processing`; `derived.rs` keeps only the
//! `DerivedStatePort` compatibility facade over that owner.
//!
//! **Delegated** (not direct SQL writers) compatibility flows:
//! `state_migration.rs`, `backup.rs` import and `restore.rs` call
//! `MediaService`/other services instead of issuing owner-table DML of their
//! own in production. They remain cross-owner flows by behavior and stay listed
//! for T19 routing, but the direct SQL inventory belongs only to the three
//! files above.
//!
//! The scanner (`scan.rs`, `MediaJobs` adapter) has zero direct media SQL; the
//! library never writes `media_state`/`media_variants`/`media_tracks`.

use std::path::Path;
use std::sync::Arc;

use localreel_business_contract::BusinessEndpoint;
use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::media_ops::ProbeResult;
use localreel_kernel::storage::{MediaUri, Storage};
use localreel_media_library::MediaLibrary;
use localreel_media_playback::PlaybackStrategyRegistry;
use localreel_media_processing::MediaProcessing;
use localreel_media_scanner::ScanStore;
use localreel_share::ShareService;
use localreel_user_state::UserStateStore;

use crate::derived::probe_snapshot;
use crate::model::{
    CacheGcReport, CacheStats, DeleteSourceReport, Media, MediaMetadata, MediaState, MediaVariant,
    RemapReport, ScanIssue, ScanRun, Source, Track,
};
use crate::storage::StorageRegistry;

pub use localreel_media_library::MediaPageQuery;

/// First-party media service.
///
/// Phase 0 only covers sources and read/state access. Scan/probe/thumbnail/
/// transcode handlers are added in Phase 1/2 and registered with the kernel
/// [`localreel_kernel::jobs::JobRegistry`].
#[derive(Clone)]
pub struct MediaService {
    db: Database,
    storage: Arc<StorageRegistry>,
    library: MediaLibrary,
    processing: MediaProcessing,
    state: UserStateStore,
    share: ShareService,
}

impl MediaService {
    pub fn new(db: Database) -> Self {
        let processing = MediaProcessing::new(db.clone());
        let library =
            MediaLibrary::new(db.clone()).with_derived_state(Arc::new(processing.clone()));
        let state = UserStateStore::new(db.clone());
        let share = ShareService::new(db.clone());
        Self {
            db,
            storage: Arc::new(StorageRegistry::new()),
            library,
            processing,
            state,
            share,
        }
    }

    /// Build a service whose sources can resolve plugin-provided storage.
    pub fn with_storage(db: Database, storage: Arc<StorageRegistry>) -> Self {
        let processing = MediaProcessing::new(db.clone());
        let library =
            MediaLibrary::new(db.clone()).with_derived_state(Arc::new(processing.clone()));
        let state = UserStateStore::new(db.clone());
        let share = ShareService::new(db.clone());
        Self {
            db,
            storage,
            library,
            processing,
            state,
            share,
        }
    }

    /// Install the provider chosen by a production `PlaybackStrategyRegistry`.
    /// `None` from the registry is preserved as a missing strategy (feed fails
    /// closed with `playback_strategy_unavailable`), never replaced by builtin.
    pub fn with_playback_registry(mut self, registry: &PlaybackStrategyRegistry) -> Self {
        self.library = self
            .library
            .with_playback_strategy(registry.active_strategy());
        self
    }

    pub(crate) fn share_owner(&self) -> &ShareService {
        &self.share
    }

    /// Route favorites/progress and share-link operations to an installed
    /// business service plugin. Media/library reads remain local.
    pub fn with_remote_business(mut self, endpoint: BusinessEndpoint) -> Self {
        self.state = UserStateStore::with_remote(self.db.clone(), endpoint.clone());
        self.share = ShareService::with_remote(self.db.clone(), endpoint);
        self
    }

    pub fn storage_for(&self, source: &Source) -> Result<Arc<dyn Storage>> {
        self.storage.for_source(source)
    }

    pub fn get_source(&self, id: i64) -> Result<Option<Source>> {
        self.library.get_source(id)
    }

    pub fn list_sources(&self) -> Result<Vec<Source>> {
        self.library.list_sources()
    }

    pub fn list_sources_with_archived(&self, include_archived: bool) -> Result<Vec<Source>> {
        self.library.list_sources_with_archived(include_archived)
    }

    /// Add a local directory or HLS endpoint. Local paths are canonicalized and
    /// must exist; duplicates are returned as-is.
    pub fn add_source(&self, raw_uri: &str) -> Result<Source> {
        let parsed = MediaUri::parse(raw_uri)?;
        let kind = match &parsed {
            MediaUri::Local(_) => "local",
            MediaUri::Http(_) => "hls",
            MediaUri::S3 { .. } => "s3",
        };
        self.add_source_with_kind(raw_uri, kind)
    }

    /// Validate and normalize a backup source without writing it. The backup
    /// importer uses this before its single transaction, so one bad source is
    /// a warning rather than a partial import.
    pub fn normalize_source_uri(&self, raw_uri: &str) -> Result<(String, &'static str)> {
        let parsed = MediaUri::parse(raw_uri)?;
        let kind = match &parsed {
            MediaUri::Local(_) => "local",
            MediaUri::Http(_) => "hls",
            MediaUri::S3 { .. } => "s3",
        };
        if !self.storage.has(kind) {
            return Err(KernelError::InvalidInput(format!(
                "no storage provider registered for source kind '{kind}'"
            )));
        }
        let normalized = if kind == "local" {
            match parsed {
                MediaUri::Local(path) => {
                    let canonical = path.canonicalize().map_err(|error| {
                        KernelError::InvalidInput(format!(
                            "source does not exist: {} ({error})",
                            path.display()
                        ))
                    })?;
                    if !canonical.is_dir() {
                        return Err(KernelError::InvalidInput(format!(
                            "source is not a directory: {}",
                            canonical.display()
                        )));
                    }
                    MediaUri::Local(canonical)
                }
                other => other,
            }
        } else {
            parsed
        };
        Ok((normalized.to_uri(), kind))
    }

    /// Add a source whose kind is served by a registered provider.
    ///
    /// `local` is canonicalized and must be an existing directory; other kinds
    /// must be registered and keep the URI as parsed. The provider check and
    /// local normalization stay in the facade; the `sources` write is the
    /// library's.
    pub fn add_source_with_kind(&self, raw_uri: &str, kind: &str) -> Result<Source> {
        if !self.storage.has(kind) {
            return Err(KernelError::InvalidInput(format!(
                "no storage provider registered for source kind '{kind}'"
            )));
        }
        let parsed = MediaUri::parse(raw_uri)?;
        let normalized = if kind == "local" {
            match parsed {
                MediaUri::Local(path) => {
                    let canonical = path.canonicalize().map_err(|error| {
                        KernelError::InvalidInput(format!(
                            "source does not exist: {} ({error})",
                            path.display()
                        ))
                    })?;
                    if !canonical.is_dir() {
                        return Err(KernelError::InvalidInput(format!(
                            "source is not a directory: {}",
                            canonical.display()
                        )));
                    }
                    MediaUri::Local(canonical)
                }
                other => other,
            }
        } else {
            parsed
        };
        let uri = normalized.to_uri();
        self.library.insert_source(&uri, kind)
    }

    pub fn set_source_enabled(&self, id: i64, enabled: bool) -> Result<Source> {
        self.library.set_source_enabled(id, enabled)
    }

    pub fn set_source_archived(&self, id: i64, archived: bool) -> Result<Source> {
        self.library.set_source_archived(id, archived)
    }

    /// Move a local source to a new directory without losing media ids/state.
    ///
    /// Delegates to the library's `remap_source`; T19/18c keep the state and
    /// artifact columns untouched, as before.
    pub fn remap_source(&self, id: i64, new_uri_raw: &str, dry_run: bool) -> Result<RemapReport> {
        self.library.remap_source(id, new_uri_raw, dry_run)
    }

    /// Delete a source after an explicit confirmation.
    ///
    /// D2: orchestration stays in the compatibility layer (artifact files and
    /// owner calls across tables), but each owner performs its own SQL:
    /// `UserStateStore::count_for_source` counts state rows, the library's
    /// `delete_source_row` is the sole `sources` DELETE (schema cascades),
    /// and the only remaining cross-owner read is the documented read-only
    /// `media_variants` listing used to clean generated files.
    ///
    /// `delete_media=false` is the safe default: if the source still has media,
    /// the call is refused with a conflict so the caller can show counts and
    /// ask again. `dry_run=true` returns the same counts without changing
    /// anything.
    pub fn delete_source(
        &self,
        id: i64,
        delete_media: bool,
        dry_run: bool,
        thumbnail_dir: &Path,
        transcode_dir: &Path,
    ) -> Result<DeleteSourceReport> {
        let source = self
            .get_source(id)?
            .ok_or_else(|| KernelError::NotFound(format!("source {id}")))?;
        let media_count: i64 = self.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media WHERE source_id = ?1",
                [id],
                |row| row.get(0),
            )?)
        })?;
        let state_count = self.state.count_for_source(id)?;
        let variants: Vec<(String, String)> = self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT v.kind, v.path FROM media_variants v
                 JOIN media m ON m.id = v.media_id
                 WHERE m.source_id = ?1",
            )?;
            let rows = statement.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut variants = Vec::new();
            for row in rows {
                variants.push(row?);
            }
            Ok(variants)
        })?;

        let mut report = DeleteSourceReport {
            source_id: source.id,
            source_uri: source.uri.clone(),
            dry_run,
            archived: media_count > 0 && !delete_media,
            media_count,
            state_count,
            variant_count: variants.len() as i64,
            deleted_files: 0,
        };
        if dry_run {
            return Ok(report);
        }
        if media_count > 0 && !delete_media {
            self.set_source_archived(id, true)?;
            report.archived = true;
            return Ok(report);
        }

        for (kind, path) in &variants {
            if !is_safe_variant_name(path) {
                continue;
            }
            let directory = match kind.as_str() {
                "thumbnail" => thumbnail_dir,
                "transcode" => transcode_dir,
                _ => continue,
            };
            match std::fs::remove_file(directory.join(path)) {
                Ok(()) => report.deleted_files += 1,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %path, "failed to delete source artifact: {error}");
                }
            }
        }

        // T19: delete the state owner's rows explicitly before removing the
        // source row, so the `media_state` FK cascade never becomes a second
        // writer. In remote/plugin mode this goes through the sidecar.
        self.state.delete_for_source(id)?;
        self.library.delete_source_row(id)?;
        Ok(report)
    }

    /// Unfiltered dump of the `media` table, tests only.
    ///
    /// It deliberately ignores archived sources — it is the raw row count, not a
    /// library listing. Anything a browser reads goes through
    /// [`Self::list_media_page`], [`Self::list_series`] or [`Self::feed`], which
    /// hide archived sources because removing a source must take its media off
    /// the screen even though the rows stay.
    pub fn list_media(&self, limit: i64, offset: i64) -> Result<Vec<Media>> {
        self.library.list_media(limit, offset)
    }

    /// Paginated media list plus the total count, optionally filtered by source.
    ///
    /// `user_id` scopes the `Continue`/`Favorites` filters and the ordering to
    /// one account; the media rows themselves are shared by the household.
    pub fn list_media_page(&self, page: MediaPageQuery<'_>) -> Result<(Vec<Media>, i64)> {
        self.library.list_media_page(page)
    }

    pub fn list_media_page_sorted(
        &self,
        page: MediaPageQuery<'_>,
        sort: Option<&str>,
    ) -> Result<(Vec<Media>, i64)> {
        self.library.list_media_page_sorted(page, sort)
    }

    /// Shows for one account, newest activity first.
    pub fn list_series(&self, user_id: i64) -> Result<Vec<crate::model::SeriesSummary>> {
        self.library.list_series(user_id)
    }

    /// One show plus its episodes in episode order (specials/movies last).
    pub fn series_detail(
        &self,
        user_id: i64,
        series_id: &str,
    ) -> Result<Option<(crate::model::SeriesSummary, Vec<Media>)>> {
        self.library.series_detail(user_id, series_id)
    }

    /// Ranked feed: continue-watching first, then unwatched episodes in series
    /// order, then already-watched items.
    pub fn feed(
        &self,
        user_id: i64,
        limit: i64,
        offset: i64,
    ) -> Result<(Vec<crate::model::FeedItem>, i64)> {
        self.library.feed(user_id, limit, offset)
    }

    /// The library, grouped by the folder each file sits in.
    pub fn library_folders(
        &self,
        user_id: i64,
    ) -> Result<(Vec<localreel_media_library::LibraryFolder>, i64, f64)> {
        self.library.library_folders(user_id)
    }

    /// Atomically publish probe metadata and tracks only for the input version
    /// that was actually probed. Size + mtime is deliberately a weak fingerprint.
    ///
    /// The guarded `media` update is the library's (`apply_probe` with the T02
    /// `missing_at IS NULL` + fingerprint guard); embedded-track replacement
    /// runs in the same transaction through the compatibility derived-state
    /// port. The old `MediaService` signature (`&ProbeResult`) is unchanged.
    pub fn apply_probe_for_media(&self, media: &Media, probe: &ProbeResult) -> Result<bool> {
        self.library.apply_probe(media, &probe_snapshot(probe))
    }

    /// Update the metadata fields produced by `ffprobe`.
    pub fn update_probe(&self, media_id: i64, probe: &ProbeResult) -> Result<()> {
        self.library.update_probe(media_id, &probe_snapshot(probe))
    }

    pub fn set_thumbnail_for_media(&self, media: &Media, thumbnail_path: &str) -> Result<()> {
        self.library.set_thumbnail_for_media(media, thumbnail_path)
    }

    pub fn set_thumbnail(&self, media_id: i64, thumbnail_path: &str) -> Result<()> {
        self.library.set_thumbnail(media_id, thumbnail_path)
    }

    // -----------------------------------------------------------------------
    // 18c: `media_variants` (kept in the compatibility layer; T19/18c owner)
    // -----------------------------------------------------------------------

    pub fn find_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
    ) -> Result<Option<MediaVariant>> {
        self.processing.find_variant(media_id, kind, preset)
    }

    pub fn record_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
        path: &str,
        size: i64,
    ) -> Result<()> {
        self.processing
            .record_variant(media_id, kind, preset, path, size)
    }

    /// Publish a derived artifact only if the input fingerprint is still current.
    pub fn record_variant_for_media(
        &self,
        media: &Media,
        kind: &str,
        preset: &str,
        path: &str,
        size: i64,
    ) -> Result<()> {
        self.processing.record_variant_for_media(
            media.id,
            media.file_size,
            media.modified_at,
            kind,
            preset,
            path,
            size,
        )
    }

    pub fn touch_variant(&self, media_id: i64, preset: &str) -> Result<()> {
        self.processing.touch_variant(media_id, preset)
    }

    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.processing.cache_stats()
    }

    pub fn touch_hls_variant(&self, media_id: i64) -> Result<()> {
        self.processing.touch_hls_variant(media_id)
    }

    /// Remove HLS package directories older than `max_age_secs` and drop their
    /// variant rows through the processing owner.
    pub fn gc_hls_cache(&self, hls_dir: &Path, max_age_secs: i64) -> Result<(i64, i64)> {
        self.processing.gc_hls_cache(hls_dir, max_age_secs)
    }

    /// Reclaim transcode variants through the processing owner.
    pub fn gc_transcode_cache(
        &self,
        transcode_dir: &Path,
        max_bytes: u64,
        max_age_secs: i64,
        protect_recent_secs: i64,
    ) -> Result<CacheGcReport> {
        self.processing.gc_transcode_cache(
            transcode_dir,
            max_bytes,
            max_age_secs,
            protect_recent_secs,
        )
    }

    // -----------------------------------------------------------------------
    // Probe candidates + scan history
    // -----------------------------------------------------------------------

    /// Media rows that still need metadata or a thumbnail for a source.
    pub fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
        self.library.probe_candidate_ids(source_id)
    }

    pub fn list_scan_runs(&self, limit: i64) -> Result<Vec<ScanRun>> {
        ScanStore::new(self.db.clone()).list_runs(limit)
    }

    pub fn list_scan_issues(&self, limit: i64) -> Result<Vec<ScanIssue>> {
        ScanStore::new(self.db.clone()).list_issues(limit)
    }

    pub fn get_media(&self, id: i64) -> Result<Option<Media>> {
        self.library.get_media(id)
    }

    /// Look a media row up by its public uid.
    ///
    /// The HLS routes are uid-based (`/hls/<uid>/index.m3u8`) and need the id to
    /// keep the playback session alive.
    pub fn get_media_by_uid(&self, uid: &str) -> Result<Option<Media>> {
        self.library.get_media_by_uid(uid)
    }

    // -----------------------------------------------------------------------
    // 18c: `media_tracks` (kept in the compatibility layer)
    // -----------------------------------------------------------------------

    /// Replace the embedded tracks of one media item from a fresh probe.
    /// The compatibility facade converts the kernel probe and delegates to the
    /// processing owner, which owns all `media_tracks` SQL.
    pub fn replace_probe_tracks(&self, media_id: i64, probe: &ProbeResult) -> Result<usize> {
        let snapshot = probe_snapshot(probe);
        self.processing.replace_probe_tracks(media_id, &snapshot)
    }

    /// Tracks of one media item, video streams excluded, owned by processing.
    pub fn list_tracks(&self, media_id: i64) -> Result<Vec<Track>> {
        self.processing.list_tracks(media_id)
    }

    pub fn get_track(&self, media_id: i64, track_id: i64) -> Result<Option<Track>> {
        self.processing.get_track(media_id, track_id)
    }

    // -----------------------------------------------------------------------
    // `media_metadata` store (library-owned; these are delegations)
    // -----------------------------------------------------------------------

    /// External metadata for one media item, when a provider matched it.
    pub fn get_metadata(&self, media_id: i64) -> Result<Option<MediaMetadata>> {
        self.library.get_metadata(media_id)
    }

    /// Store (or replace) what a provider said about one media item.
    pub fn upsert_metadata(
        &self,
        media_id: i64,
        provider: &str,
        candidate: &crate::metadata::MetadataCandidate,
        poster_path: Option<&str>,
    ) -> Result<()> {
        self.library
            .upsert_metadata(media_id, provider, candidate, poster_path)
    }

    /// Whether the item has no metadata, or it is older than `max_age_secs`.
    pub fn metadata_is_stale(&self, media_id: i64, max_age_secs: i64) -> Result<bool> {
        self.library.metadata_is_stale(media_id, max_age_secs)
    }

    /// Poster file names for a set of media ids, for list enrichment.
    pub fn poster_paths(&self, ids: &[i64]) -> Result<std::collections::HashMap<i64, String>> {
        self.library.poster_paths(ids)
    }

    // -----------------------------------------------------------------------
    // T19: `media_state` (kept in the compatibility layer)
    // -----------------------------------------------------------------------

    pub fn get_state(&self, user_id: i64, media_id: i64) -> Result<MediaState> {
        self.state.get_state(user_id, media_id)
    }

    /// Upsert the full state object for the state's own user. Callers merge
    /// partial patches before calling this; doing the merge in one writer
    /// transaction avoids the lost-update race in the previous implementation.
    pub fn save_state(&self, state: &MediaState) -> Result<MediaState> {
        self.state.save_state(state)
    }

    /// Apply a partial state patch atomically.
    ///
    /// The merge must happen inside one write transaction: the player saves
    /// progress every few seconds while the user can toggle like/favorite at the
    /// same time, and a read-modify-write outside a transaction silently loses
    /// one of the two updates.
    pub fn patch_state(
        &self,
        user_id: i64,
        media_id: i64,
        liked: Option<bool>,
        favorite: Option<bool>,
        position: Option<f64>,
        duration: Option<f64>,
    ) -> Result<MediaState> {
        self.state
            .patch_state(user_id, media_id, liked, favorite, position, duration)
    }

    /// The series grouping the scan derived for one item.
    pub fn series_info(&self, media_id: i64) -> Result<(Option<String>, Option<String>)> {
        self.library.series_info(media_id)
    }

    /// Media ids a metadata match should cover, optionally limited to one source.
    pub fn media_ids(&self, source_id: Option<i64>) -> Result<Vec<i64>> {
        self.library.media_ids(source_id)
    }

    pub fn media_count(&self) -> Result<i64> {
        self.library.media_count()
    }

    /// The share module lives next door and needs the connection, not the
    /// storage registry.
    pub(crate) fn database(&self) -> &Database {
        &self.db
    }
}

fn is_safe_variant_name(name: &str) -> bool {
    let path = Path::new(name);
    path.components().count() == 1 && path.file_name().is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::MediaFilter;
    use localreel_kernel::migrations;
    use localreel_kernel::time::now_secs;
    use localreel_media_library::feed::{folder_of, rank_feed, FeedCandidate};
    use rusqlite::params;
    use std::collections::HashSet;

    use crate::scan::discover_source;

    fn setup() -> (tempfile::TempDir, MediaService) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("media.db");
        let db = Database::open(db_path.to_str().unwrap(), 1).unwrap();
        migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations()).unwrap();
        migrations::apply(&db, "media", crate::migrations::list()).unwrap();
        (dir, MediaService::new(db))
    }

    #[test]
    fn adds_a_local_source_idempotently() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let first = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let second = service.add_source(source_dir.to_str().unwrap()).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(service.list_sources().unwrap().len(), 1);
        assert_eq!(first.kind, "local");
    }

    #[test]
    fn toggles_source_enabled_immediately() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        assert!(source.enabled);

        let disabled = service.set_source_enabled(source.id, false).unwrap();
        assert!(!disabled.enabled);
        assert!(!service.get_source(source.id).unwrap().unwrap().enabled);

        let enabled = service.set_source_enabled(source.id, true).unwrap();
        assert!(enabled.enabled);
    }

    fn insert_media(service: &MediaService, source_id: i64, uid: &str) -> i64 {
        let now = now_secs();
        service
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (
                         uid, source_id, uri, canonical_path, filename, file_size,
                         modified_at, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?3, ?4, 0, 0, ?5, ?5)",
                    params![
                        uid,
                        source_id,
                        format!("file:///cache/{uid}.mp4"),
                        format!("{uid}.mp4"),
                        now
                    ],
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap()
    }

    #[test]
    fn superseded_probe_cannot_replace_metadata_or_tracks() {
        use localreel_kernel::media_ops::{ProbeResult, ProbeStream};
        let (dir, service) = setup();
        let source = service.add_source(dir.path().to_str().unwrap()).unwrap();
        let id = insert_media(&service, source.id, "probe-version");
        let old = service.get_media(id).unwrap().unwrap();
        service
            .db
            .with_write(|conn| {
                conn.execute(
                    "UPDATE media SET file_size = file_size + 1 WHERE id = ?1",
                    [id],
                )?;
                Ok(())
            })
            .unwrap();
        let current = service.get_media(id).unwrap().unwrap();
        let probe = ProbeResult {
            duration: Some(42.0),
            streams: vec![ProbeStream {
                index: 2,
                codec_type: "audio".into(),
                language: Some("eng".into()),
                ..ProbeStream::default()
            }],
            ..ProbeResult::default()
        };
        assert!(service.apply_probe_for_media(&current, &probe).unwrap());
        assert!(!service
            .apply_probe_for_media(&old, &ProbeResult::default())
            .unwrap());
        assert_eq!(service.get_media(id).unwrap().unwrap().duration, Some(42.0));
        assert_eq!(service.list_tracks(id).unwrap().len(), 1);
        assert_eq!(service.list_tracks(id).unwrap()[0].stream_index, Some(2));
    }

    #[test]
    fn probe_tracks_are_replaced_wholesale() {
        use localreel_kernel::media_ops::{ProbeResult, ProbeStream};

        let dir = tempfile::tempdir().unwrap();
        let (_dir, service) = setup();
        let videos = dir.path().join("videos");
        std::fs::create_dir_all(&videos).unwrap();
        let source_id = service.add_source(videos.to_str().unwrap()).unwrap().id;
        let media_id = insert_media(&service, source_id, "tracks");

        let stream = |index: i64, language: &str, default: bool| ProbeStream {
            index,
            codec_type: "audio".into(),
            codec_name: Some("aac".into()),
            language: Some(language.into()),
            title: None,
            channels: Some(2),
            is_default: default,
            ..ProbeStream::default()
        };
        let probe = ProbeResult {
            duration: Some(60.0),
            streams: vec![
                ProbeStream {
                    index: 0,
                    codec_type: "video".into(),
                    codec_name: Some("h264".into()),
                    ..ProbeStream::default()
                },
                stream(1, "jpn", true),
                stream(3, "eng", false),
            ],
            ..ProbeResult::default()
        };

        assert_eq!(service.replace_probe_tracks(media_id, &probe).unwrap(), 2);
        let tracks = service.list_tracks(media_id).unwrap();
        assert_eq!(tracks.len(), 2, "video streams are not tracks");
        // Normalized to the short tag the UI compares against.
        assert_eq!(tracks[0].language.as_deref(), Some("ja"));
        assert_eq!(tracks[0].stream_index, Some(1));
        assert!(tracks[0].is_default);
        assert_eq!(tracks[1].language.as_deref(), Some("en"));
        assert_eq!(tracks[1].stream_index, Some(3));
        assert!(!tracks[1].is_default);
        assert_eq!(tracks[1].channels, Some(2));

        // A re-probe that lost the English track must not leave it in the menu.
        let only_japanese = ProbeResult {
            streams: vec![stream(1, "jpn", true)],
            ..ProbeResult::default()
        };
        assert_eq!(
            service
                .replace_probe_tracks(media_id, &only_japanese)
                .unwrap(),
            1
        );
        assert_eq!(service.list_tracks(media_id).unwrap().len(), 1);
    }

    #[test]
    fn the_first_audio_track_is_the_default_when_the_container_says_nothing() {
        use localreel_kernel::media_ops::{ProbeResult, ProbeStream};

        let dir = tempfile::tempdir().unwrap();
        let (_dir, service) = setup();
        let videos = dir.path().join("videos");
        std::fs::create_dir_all(&videos).unwrap();
        let source_id = service.add_source(videos.to_str().unwrap()).unwrap().id;
        let media_id = insert_media(&service, source_id, "defaults");

        let probe = ProbeResult {
            streams: vec![
                ProbeStream {
                    index: 1,
                    codec_type: "audio".into(),
                    codec_name: Some("aac".into()),
                    ..ProbeStream::default()
                },
                ProbeStream {
                    index: 2,
                    codec_type: "audio".into(),
                    codec_name: Some("ac3".into()),
                    ..ProbeStream::default()
                },
            ],
            ..ProbeResult::default()
        };
        service.replace_probe_tracks(media_id, &probe).unwrap();
        let tracks = service.list_tracks(media_id).unwrap();
        assert!(
            tracks[0].is_default,
            "the first track is what a player picks"
        );
        assert!(!tracks[1].is_default);
        // Timestamps and identity are exposed to the UI.
        assert!(tracks[0].id > 0);
        assert_eq!(tracks[0].media_id, media_id);
        assert_eq!(tracks[0].kind, "audio");
        assert_eq!(tracks[0].source, "embedded");

        // get_track is scoped to the media it belongs to.
        assert!(service.get_track(media_id, tracks[0].id).unwrap().is_some());
        assert!(service
            .get_track(media_id + 1, tracks[0].id)
            .unwrap()
            .is_none());
    }

    #[test]
    fn metadata_round_trips_and_goes_stale() {
        let (dir, service) = setup();
        let videos = dir.path().join("videos");
        std::fs::create_dir_all(&videos).unwrap();
        let source_id = service.add_source(videos.to_str().unwrap()).unwrap().id;
        let media_id = insert_media(&service, source_id, "metadata");

        assert!(service.get_metadata(media_id).unwrap().is_none());
        assert!(service.metadata_is_stale(media_id, 60).unwrap());

        let candidate = crate::metadata::MetadataCandidate {
            provider_id: "603".into(),
            title: "The Matrix".into(),
            overview: Some("A hacker learns the truth.".into()),
            release_date: Some("1999-03-31".into()),
            vote_average: Some(8.2),
            poster_url: Some("https://image.tmdb.org/t/p/w500/abc.jpg".into()),
            backdrop_url: None,
            confidence: 1.0,
        };
        service
            .upsert_metadata(media_id, "tmdb", &candidate, Some("603.jpg"))
            .unwrap();

        let stored = service.get_metadata(media_id).unwrap().unwrap();
        assert_eq!(stored.provider, "tmdb");
        assert_eq!(stored.provider_id, "603");
        assert_eq!(stored.title.as_deref(), Some("The Matrix"));
        assert_eq!(stored.poster_path.as_deref(), Some("603.jpg"));
        assert_eq!(stored.vote_average, Some(8.2));
        assert!(!service.metadata_is_stale(media_id, 60).unwrap());
        assert!(
            !service.poster_paths(&[media_id]).unwrap().is_empty(),
            "posters are listed by media id"
        );

        // Re-matching replaces the row rather than failing on the primary key.
        let updated = crate::metadata::MetadataCandidate {
            title: "The Matrix (Remastered)".into(),
            ..candidate
        };
        service
            .upsert_metadata(media_id, "tmdb", &updated, None)
            .unwrap();
        let stored = service.get_metadata(media_id).unwrap().unwrap();
        assert_eq!(stored.title.as_deref(), Some("The Matrix (Remastered)"));
        assert_eq!(stored.poster_path, None);
        assert!(service.poster_paths(&[media_id]).unwrap().is_empty());
    }

    #[test]
    fn cache_stats_and_gc_respect_budget() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "cache-a");

        let transcode_dir = dir.path().join("transcodes");
        std::fs::create_dir_all(&transcode_dir).unwrap();
        for name in ["a.mp4", "b.mp4", "c.mp4"] {
            std::fs::write(transcode_dir.join(name), vec![0u8; 100]).unwrap();
            service
                .record_variant(media_id, "transcode", "h264_aac", name, 100)
                .unwrap();
        }

        let stats = service.cache_stats().unwrap();
        assert_eq!(stats.transcode_count, 3);
        assert_eq!(stats.transcode_bytes, 300);

        let report = service
            .gc_transcode_cache(&transcode_dir, 150, 86_400, 0)
            .unwrap();
        assert_eq!(report.removed, 2);
        assert_eq!(report.freed_bytes, 200);
        assert_eq!(report.kept, 1);
        assert_eq!(report.remaining_bytes, 100);
        assert_eq!(service.cache_stats().unwrap().transcode_count, 1);
        assert_eq!(std::fs::read_dir(&transcode_dir).unwrap().count(), 1);
    }

    #[test]
    fn stale_encode_cannot_publish_and_hls_gc_respects_touches() {
        let (dir, service) = setup();
        let source = service.add_source(dir.path().to_str().unwrap()).unwrap();
        let id = insert_media(&service, source.id, "fingerprint");
        let old = service.get_media(id).unwrap().unwrap();
        service
            .db
            .with_write(|conn| {
                conn.execute(
                    "UPDATE media SET file_size = file_size + 1 WHERE id = ?1",
                    [id],
                )?;
                Ok(())
            })
            .unwrap();
        service
            .record_variant_for_media(&old, "transcode", "default", "stale.mp4", 1)
            .unwrap();
        assert!(service
            .find_variant(id, "transcode", "default")
            .unwrap()
            .is_none());
        let hls = dir.path().join("hls");
        std::fs::create_dir_all(hls.join("test/v1")).unwrap();
        std::fs::write(hls.join("test/v1/index.m3u8"), b"playlist").unwrap();
        service
            .record_variant(id, "hls", "default", "test/v1/index.m3u8", 8)
            .unwrap();
        service
            .db
            .with_write(|conn| {
                conn.execute(
                    "UPDATE media_variants SET last_used_at = 1 WHERE media_id = ?1",
                    [id],
                )?;
                Ok(())
            })
            .unwrap();
        service.touch_hls_variant(id).unwrap();
        assert_eq!(service.gc_hls_cache(&hls, 1).unwrap().0, 0);
        assert!(hls.join("test/v1/index.m3u8").exists());
    }

    #[test]
    fn cache_gc_skips_recently_used_variants() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "cache-b");
        let transcode_dir = dir.path().join("transcodes");
        std::fs::create_dir_all(&transcode_dir).unwrap();
        for name in ["recent-a.mp4", "recent-b.mp4"] {
            std::fs::write(transcode_dir.join(name), vec![0u8; 100]).unwrap();
            service
                .record_variant(media_id, "transcode", "h264_aac", name, 100)
                .unwrap();
        }

        let report = service
            .gc_transcode_cache(&transcode_dir, 100, 86_400, 3600)
            .unwrap();
        assert_eq!(report.removed, 0);
        assert_eq!(report.kept, 2);
        assert_eq!(service.cache_stats().unwrap().transcode_count, 2);
    }

    #[test]
    fn cache_gc_refuses_path_traversal_rows() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "cache-c");
        let transcode_dir = dir.path().join("transcodes");
        std::fs::create_dir_all(&transcode_dir).unwrap();
        let outside = dir.path().join("outside.mp4");
        std::fs::write(&outside, b"keep").unwrap();
        service
            .record_variant(media_id, "transcode", "h264_aac", "../outside.mp4", 4)
            .unwrap();

        let report = service.gc_transcode_cache(&transcode_dir, 0, 0, 0).unwrap();
        assert_eq!(report.removed, 0);
        assert!(outside.is_file());
    }

    #[test]
    fn a_late_probe_result_cannot_overwrite_a_row_a_scan_marked_missing() {
        use localreel_kernel::media_ops::ProbeResult;

        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "late-probe");
        let probe = ProbeResult {
            duration: Some(9.0),
            ..ProbeResult::default()
        };

        let before = service.get_media(media_id).unwrap().unwrap();
        service
            .db
            .with_write(|connection| {
                connection.execute(
                    "UPDATE media SET missing_at = 123 WHERE id = ?1",
                    [media_id],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(!service.apply_probe_for_media(&before, &probe).unwrap());
        let after = service.get_media(media_id).unwrap().unwrap();
        assert!(after.missing_at.is_some());
        assert!(after.duration.is_none());
    }

    /// Removing a source keeps its media rows — that is what "archived" means,
    /// and it is why the files can come back. Everything a browser reads has to
    /// hide them all the same, or the folder you removed is still on screen.
    #[test]
    fn archiving_a_source_takes_its_show_out_of_the_browser() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();

        let first = insert_media(&service, source.id, "show-ep-1");
        let second = insert_media(&service, source.id, "show-ep-2");
        for (id, episode) in [(first, 1_i64), (second, 2)] {
            service
                .db
                .with_write(|connection| {
                    connection.execute(
                        "UPDATE media SET series_key = 'demo-show',
                             series_title = 'Demo Show', episode = ?2 WHERE id = ?1",
                        params![id, episode],
                    )?;
                    Ok(())
                })
                .unwrap();
        }

        let listed = service.list_series(1).unwrap();
        assert_eq!(listed.len(), 1);
        let show_id = listed[0].id.clone();
        assert_eq!(
            service
                .series_detail(1, &show_id)
                .unwrap()
                .expect("the live show resolves")
                .1
                .len(),
            2
        );

        let thumbnails = dir.path().join("thumbnails");
        let transcodes = dir.path().join("transcodes");
        std::fs::create_dir_all(&thumbnails).unwrap();
        std::fs::create_dir_all(&transcodes).unwrap();
        let report = service
            .delete_source(source.id, false, false, &thumbnails, &transcodes)
            .unwrap();
        assert!(report.archived, "removing a source with media archives it");
        assert_eq!(report.media_count, 2, "the rows are kept, not deleted");

        assert!(
            service.list_series(1).unwrap().is_empty(),
            "an archived source's show is still listed"
        );
        assert!(
            service.series_detail(1, &show_id).unwrap().is_none(),
            "an archived source's show still resolves by id"
        );

        // Restoring the source brings the show back: archiving has to be
        // reversible, which is the reason the rows are kept at all.
        service.set_source_archived(source.id, false).unwrap();
        assert_eq!(service.list_series(1).unwrap().len(), 1);
    }

    #[test]
    fn delete_source_requires_confirmation_and_cleans_artifacts() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "delete-a");

        let thumbnails = dir.path().join("thumbnails");
        let transcodes = dir.path().join("transcodes");
        std::fs::create_dir_all(&thumbnails).unwrap();
        std::fs::create_dir_all(&transcodes).unwrap();
        std::fs::write(thumbnails.join("thumb.jpg"), b"thumb").unwrap();
        std::fs::write(transcodes.join("movie.mp4"), b"transcode").unwrap();
        service
            .record_variant(media_id, "thumbnail", "default", "thumb.jpg", 5)
            .unwrap();
        service
            .record_variant(media_id, "transcode", "h264_aac", "movie.mp4", 9)
            .unwrap();

        let preview = service
            .delete_source(source.id, false, true, &thumbnails, &transcodes)
            .unwrap();
        assert!(preview.dry_run);
        assert!(preview.archived);
        assert_eq!(preview.media_count, 1);
        assert_eq!(preview.variant_count, 2);
        assert!(service.get_source(source.id).unwrap().is_some());

        let archived = service
            .delete_source(source.id, false, false, &thumbnails, &transcodes)
            .unwrap();
        assert!(archived.archived);
        assert!(service
            .get_source(source.id)
            .unwrap()
            .unwrap()
            .archived_at
            .is_some());
        assert!(service.list_sources().unwrap().is_empty());
        assert_eq!(service.list_sources_with_archived(true).unwrap().len(), 1);
        let media_count: i64 = service
            .db
            .with_read(|connection| {
                Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(media_count, 1);

        let restored = service.set_source_archived(source.id, false).unwrap();
        assert!(restored.archived_at.is_none());
        assert!(restored.enabled);

        let report = service
            .delete_source(source.id, true, false, &thumbnails, &transcodes)
            .unwrap();
        assert_eq!(report.media_count, 1);
        assert_eq!(report.deleted_files, 2);
        assert!(service.get_source(source.id).unwrap().is_none());
        assert!(!thumbnails.join("thumb.jpg").is_file());
        assert!(!transcodes.join("movie.mp4").is_file());
        let media_count: i64 = service
            .db
            .with_read(|connection| {
                Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?)
            })
            .unwrap();
        assert_eq!(media_count, 0);
    }

    #[test]
    fn remaps_source_root_preserving_media_and_state() {
        let (dir, service) = setup();
        let old_root = dir.path().join("old");
        let new_root = dir.path().join("new");
        std::fs::create_dir_all(&old_root).unwrap();
        std::fs::create_dir_all(&new_root).unwrap();
        std::fs::write(old_root.join("episode.mp4"), b"video").unwrap();
        std::fs::copy(old_root.join("episode.mp4"), new_root.join("episode.mp4")).unwrap();

        let source = service.add_source(old_root.to_str().unwrap()).unwrap();
        let discovery = discover_source(&service.db, &source).unwrap();
        assert_eq!(discovery.added, 1);
        let media = service.list_media(10, 0).unwrap().pop().unwrap();
        service
            .save_state(&MediaState {
                user_id: 1,
                media_id: media.id,
                liked: true,
                favorite: true,
                position: 42.0,
                duration: 100.0,
                updated_at: 0,
            })
            .unwrap();

        let preview = service
            .remap_source(source.id, new_root.to_str().unwrap(), true)
            .unwrap();
        assert_eq!(preview.remapped, 1, "preview={preview:?}");
        assert_eq!(preview.missing, 0);
        assert!(service
            .get_media(media.id)
            .unwrap()
            .unwrap()
            .uri
            .contains("/old/"));

        let report = service
            .remap_source(source.id, new_root.to_str().unwrap(), false)
            .unwrap();
        assert_eq!(report.remapped, 1);
        let media = service.get_media(media.id).unwrap().unwrap();
        assert!(media.uri.contains("/new/"));
        assert!(media.canonical_path.contains("new"));
        let state = service.get_state(1, media.id).unwrap();
        assert!(state.liked);
        assert!(state.favorite);
        assert_eq!(state.position, 42.0);

        let empty_root = dir.path().join("empty");
        std::fs::create_dir_all(&empty_root).unwrap();
        let missing = service
            .remap_source(source.id, empty_root.to_str().unwrap(), true)
            .unwrap();
        assert_eq!(missing.missing, 1);
        assert_eq!(missing.remapped, 0);
    }

    #[test]
    fn remap_rejects_a_source_uri_owned_by_another_source() {
        let (dir, service) = setup();
        let first = dir.path().join("first");
        let second = dir.path().join("second");
        std::fs::create_dir_all(&first).unwrap();
        std::fs::create_dir_all(&second).unwrap();
        let first = service.add_source(first.to_str().unwrap()).unwrap();
        service.add_source(second.to_str().unwrap()).unwrap();
        assert!(matches!(
            service.remap_source(first.id, second.to_str().unwrap(), true),
            Err(KernelError::Conflict(_))
        ));
    }

    #[test]
    fn archived_sources_are_hidden_from_the_media_page() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        std::fs::write(source_dir.join("a.mp4"), b"x").unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        discover_source(&service.db, &source).unwrap();
        assert_eq!(
            service
                .list_media_page(MediaPageQuery {
                    user_id: 1,
                    limit: 10,
                    offset: 0,
                    source_id: None,
                    query: None,
                    filter: MediaFilter::All,
                    include_archived_sources: false,
                    folder: None,
                })
                .unwrap()
                .1,
            1
        );

        service.set_source_archived(source.id, true).unwrap();
        let (items, total) = service
            .list_media_page(MediaPageQuery {
                user_id: 1,
                limit: 10,
                offset: 0,
                source_id: None,
                query: None,
                filter: MediaFilter::All,
                include_archived_sources: false,
                folder: None,
            })
            .unwrap();
        assert!(items.is_empty());
        assert_eq!(total, 0);
        let (items, total) = service
            .list_media_page(MediaPageQuery {
                user_id: 1,
                limit: 10,
                offset: 0,
                source_id: None,
                query: None,
                filter: MediaFilter::All,
                include_archived_sources: true,
                folder: None,
            })
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(total, 1);
    }

    /// Insert one media row whose file sits at `path` (absolute, as the scanner
    /// writes it) so the folder judgement has an input it cannot fake.
    fn insert_media_at(service: &MediaService, source_id: i64, uid: &str, path: &Path) -> i64 {
        let now = now_secs();
        // The scanner writes the path it walked under the canonical source root,
        // so a row's `canonical_path` is the canonical spelling of the file — not
        // the spelling of the temporary directory the test happened to build. On
        // Windows the temp path carries an 8.3 short name and on macOS `/var` is
        // a symlink to `/private/var`; both differ from what `canonicalize`
        // returns, which is exactly what the real rows contain.
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        if !path.exists() {
            std::fs::write(path, b"x").unwrap();
        }
        let canonical = path.canonicalize().unwrap().to_string_lossy().into_owned();
        service
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (
                         uid, source_id, uri, canonical_path, filename, file_size,
                         modified_at, created_at, updated_at, duration
                     ) VALUES (?1, ?2, ?3, ?3, ?4, 0, 0, ?5, ?5, 0.0)",
                    params![
                        uid,
                        source_id,
                        canonical,
                        path.file_name().unwrap().to_string_lossy(),
                        now
                    ],
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap()
    }

    #[test]
    fn a_folder_filter_does_not_mix_same_named_folders() {
        let (dir, service) = setup();
        let root = dir.path().join("media");
        std::fs::create_dir_all(root.join("Season 1").join("Show")).unwrap();
        let source = service.add_source(root.to_str().unwrap()).unwrap();

        let top = insert_media_at(&service, source.id, "top", &root.join("top.mp4"));
        let show = insert_media_at(
            &service,
            source.id,
            "show",
            &root.join("Show").join("ep1.mp4"),
        );
        let nested = insert_media_at(
            &service,
            source.id,
            "nested",
            &root.join("Season 1").join("Show").join("ep1.mp4"),
        );

        let page = |folder: Option<&str>| {
            let (items, total) = service
                .list_media_page(MediaPageQuery {
                    user_id: 1,
                    limit: 50,
                    offset: 0,
                    source_id: None,
                    query: None,
                    filter: MediaFilter::All,
                    include_archived_sources: false,
                    folder,
                })
                .unwrap();
            let ids: Vec<i64> = items.into_iter().map(|item| item.id).collect();
            (ids, total)
        };

        // The same leaf name at two depths is two folders, not one.
        assert_eq!(page(Some("Show")), (vec![show], 1));
        assert_eq!(page(Some("Season 1/Show")), (vec![nested], 1));
        // Files sitting directly in the root are their own folder, named "".
        assert_eq!(page(Some("")), (vec![top], 1));
        assert_eq!(page(None).1, 3);

        // The folders endpoint reads the source's `file:///…` URI, not the plain
        // path stored on the media row; the two have to land on the same keys.
        let (folders, clips, _) = service.library_folders(1).unwrap();
        let mut keys: Vec<String> = folders.into_iter().map(|folder| folder.path).collect();
        keys.sort();
        assert_eq!(keys, vec!["", "Season 1/Show", "Show"]);
        assert_eq!(clips, 3);
    }

    #[test]
    fn a_folder_page_returns_each_clip_once() {
        let (dir, service) = setup();
        let root = dir.path().join("media");
        std::fs::create_dir_all(root.join("Show")).unwrap();
        std::fs::create_dir_all(root.join("Other")).unwrap();
        let source = service.add_source(root.to_str().unwrap()).unwrap();
        for index in 0..7 {
            insert_media_at(
                &service,
                source.id,
                &format!("clip-{index}"),
                &root.join("Show").join(format!("ep{index}.mp4")),
            );
        }
        insert_media_at(
            &service,
            source.id,
            "outside",
            &root.join("Other").join("x.mp4"),
        );

        let mut seen = Vec::new();
        let mut totals = Vec::new();
        for offset in [0, 3, 6] {
            let (items, total) = service
                .list_media_page(MediaPageQuery {
                    user_id: 1,
                    limit: 3,
                    offset,
                    source_id: None,
                    query: None,
                    filter: MediaFilter::All,
                    include_archived_sources: false,
                    folder: Some("Show"),
                })
                .unwrap();
            assert_eq!(total, 7, "the total is the filtered length");
            totals.push(items.len());
            seen.extend(items.into_iter().map(|item| item.id));
        }
        assert_eq!(totals, vec![3, 3, 1]);
        let unique: HashSet<i64> = seen.iter().copied().collect();
        assert_eq!(seen.len(), 7);
        assert_eq!(unique.len(), 7, "no clip is returned twice");
    }

    #[test]
    fn state_defaults_to_zero() {
        let (_dir, service) = setup();
        let state = service.get_state(1, 42).unwrap();
        assert_eq!(state.media_id, 42);
        assert!(!state.liked);
        assert_eq!(state.position, 0.0);
    }
    fn candidate(
        id: i64,
        series: Option<&str>,
        episode: Option<i64>,
        created_at: i64,
        position: f64,
        duration: f64,
    ) -> FeedCandidate {
        FeedCandidate {
            id,
            title: None,
            filename: format!("{id}.mp4"),
            series_key: series.map(str::to_string),
            series_title: series.map(str::to_string),
            episode,
            width: None,
            height: None,
            video_codec: None,
            audio_codec: None,
            duration,
            position,
            state_updated_at: if position > 0.0 { created_at } else { 0 },
            favorite: false,
            liked: false,
            created_at,
            thumbnail_path: None,
        }
    }

    #[test]
    fn feed_ranks_continue_then_series_then_movies_then_finished() {
        let candidates = vec![
            candidate(1, Some("a"), Some(1), 100, 1400.0, 1400.0),
            candidate(2, Some("a"), Some(2), 200, 500.0, 1400.0),
            candidate(3, Some("a"), Some(3), 300, 0.0, 1400.0),
            candidate(4, None, None, 500, 0.0, 7200.0),
            candidate(5, Some("b"), Some(1), 400, 0.0, 1400.0),
        ];
        let (items, total) = rank_feed(candidates, 10, 0);
        assert_eq!(total, 5);
        let ids: Vec<i64> = items.iter().map(|item| item.id).collect();
        // continue (2), newest series first (b=5), then a=3, then the movie, then finished.
        assert_eq!(ids, vec![2, 5, 3, 4, 1]);
        let next = |id: i64| items.iter().find(|item| item.id == id).unwrap().next_id;
        assert_eq!(next(1), Some(2));
        assert_eq!(next(2), Some(3));
        assert_eq!(next(3), None);
        assert_eq!(next(4), None);
    }

    #[test]
    fn feed_respects_the_limit() {
        let candidates = vec![
            candidate(1, Some("a"), Some(1), 100, 0.0, 100.0),
            candidate(2, Some("a"), Some(2), 200, 0.0, 100.0),
            candidate(3, Some("a"), Some(3), 300, 0.0, 100.0),
        ];
        let (items, total) = rank_feed(candidates, 2, 0);
        assert_eq!(total, 3);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, 1);
        assert_eq!(items[1].id, 2);
    }

    #[test]
    fn patch_state_merges_without_losing_concurrent_fields() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let id = insert_media(&service, source.id, "state-patch");

        let liked = service
            .patch_state(1, id, Some(true), None, None, None)
            .unwrap();
        assert!(liked.liked);

        // A progress save must not clear the like, and a like must not reset
        // the position: the merge happens inside one write transaction.
        let progressed = service
            .patch_state(1, id, None, None, Some(42.0), Some(600.0))
            .unwrap();
        assert!(progressed.liked, "progress save must keep the like");
        assert_eq!(progressed.position, 42.0);

        let favorited = service
            .patch_state(1, id, Some(true), Some(true), None, None)
            .unwrap();
        assert!(favorited.favorite);
        assert_eq!(favorited.position, 42.0);

        assert!(service
            .patch_state(1, id, None, None, Some(9999.0), None)
            .is_err());
        assert!(service
            .patch_state(1, id, None, None, Some(f64::NAN), None)
            .is_err());
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_episode(
        service: &MediaService,
        source_id: i64,
        uid: &str,
        series_key: Option<&str>,
        series_title: Option<&str>,
        episode: Option<i64>,
        duration: Option<f64>,
        thumbnail_path: Option<&str>,
        updated_at: i64,
    ) -> i64 {
        service
            .db
            .with_write(|connection| {
                connection.execute(
                    "INSERT INTO media (
                         uid, source_id, uri, canonical_path, filename, duration,
                         thumbnail_path, series_key, series_title, episode, file_size,
                         modified_at, created_at, updated_at
                     ) VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 0, 0, ?10, ?10)",
                    params![
                        uid,
                        source_id,
                        format!("file:///series/{uid}.mp4"),
                        format!("{uid}.mp4"),
                        duration,
                        thumbnail_path,
                        series_key,
                        series_title,
                        episode,
                        updated_at,
                    ],
                )?;
                Ok(connection.last_insert_rowid())
            })
            .unwrap()
    }

    fn save_watch(
        service: &MediaService,
        user_id: i64,
        media_id: i64,
        position: f64,
        duration: f64,
        updated_at: i64,
    ) {
        service
            .db
            .with_write(|connection| {
                // `save_state` stamps `now`, and these tests need two different
                // timestamps within the same second.
                connection.execute(
                    "INSERT INTO media_state (
                         media_id, user_id, liked, favorite, position, duration, updated_at
                     ) VALUES (?1, ?2, 0, 0, ?3, ?4, ?5)",
                    params![media_id, user_id, position, duration, updated_at],
                )?;
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn groups_episodes_into_series_with_per_account_progress() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();

        let alpha1 = insert_episode(
            &service,
            source.id,
            "alpha-1",
            Some("d:/library/alpha"),
            Some("Alpha"),
            Some(1),
            Some(100.0),
            None,
            300,
        );
        let alpha2 = insert_episode(
            &service,
            source.id,
            "alpha-2",
            Some("d:/library/alpha"),
            Some("Alpha"),
            Some(2),
            Some(100.0),
            Some("alpha-2.jpg"),
            300,
        );
        insert_episode(
            &service,
            source.id,
            "alpha-3",
            Some("d:/library/alpha"),
            Some("Alpha"),
            Some(3),
            Some(100.0),
            None,
            300,
        );
        let beta1 = insert_episode(
            &service,
            source.id,
            "beta-1",
            Some("d:/library/beta"),
            None,
            Some(1),
            Some(50.0),
            None,
            200,
        );
        // A movie has no series_key and must never appear as a show.
        insert_episode(
            &service,
            source.id,
            "movie",
            None,
            None,
            None,
            Some(120.0),
            None,
            999,
        );

        // Account 1 finished episode 1 (95% is the bar) and is 40% into
        // episode 2, which it opened last.
        save_watch(&service, 1, alpha1, 95.0, 100.0, 10);
        save_watch(&service, 1, alpha2, 40.0, 100.0, 20);

        let series = service.list_series(1).unwrap();
        assert_eq!(series.len(), 2, "movies are not shows");
        // Newest activity first: alpha's media rows are newer than beta's.
        let alpha = &series[0];
        assert_eq!(alpha.key, "d:/library/alpha");
        assert_eq!(alpha.id, crate::series::series_id("d:/library/alpha"));
        assert_eq!(alpha.id.len(), 16);
        assert_eq!(alpha.title, "Alpha");
        assert_eq!(alpha.episode_count, 3);
        assert_eq!(alpha.watched_count, 1);
        assert_eq!(alpha.last_media_id, alpha2, "most recently touched wins");
        assert_eq!(alpha.last_position, 40.0);
        assert_eq!(alpha.last_duration, 100.0);
        assert_eq!(alpha.poster_media_id, alpha2);
        assert_eq!(alpha.thumbnail_path.as_deref(), Some("alpha-2.jpg"));
        assert_eq!(alpha.updated_at, 300);

        let beta = &series[1];
        // The title falls back to the last segment of the key.
        assert_eq!(beta.title, "beta");
        assert_eq!(beta.episode_count, 1);
        assert_eq!(beta.last_media_id, beta1);
        assert_eq!(beta.last_position, 0.0);
        assert_eq!(beta.last_duration, 50.0);

        // Another account has no progress: every show starts at its first
        // episode, and nothing is watched.
        let fresh = service.list_series(2).unwrap();
        let alpha = fresh
            .iter()
            .find(|show| show.key.ends_with("/alpha"))
            .unwrap();
        assert_eq!(alpha.watched_count, 0);
        assert_eq!(alpha.last_media_id, alpha1);
        assert_eq!(alpha.last_position, 0.0);
        assert_eq!(alpha.last_duration, 100.0);
        assert_eq!(alpha.thumbnail_path.as_deref(), Some("alpha-2.jpg"));
    }

    #[test]
    fn series_detail_orders_episodes_and_rejects_unknown_ids() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();

        let three = insert_episode(
            &service,
            source.id,
            "show-3",
            Some("d:/library/show"),
            Some("Show"),
            Some(3),
            Some(60.0),
            None,
            300,
        );
        let one = insert_episode(
            &service,
            source.id,
            "show-1",
            Some("d:/library/show"),
            Some("Show"),
            Some(1),
            Some(60.0),
            Some("show-1.jpg"),
            300,
        );
        let two = insert_episode(
            &service,
            source.id,
            "show-2",
            Some("d:/library/show"),
            Some("Show"),
            Some(2),
            Some(60.0),
            None,
            300,
        );
        // A special has no episode number and sorts last.
        let special = insert_episode(
            &service,
            source.id,
            "show-sp",
            Some("d:/library/show"),
            Some("Show"),
            None,
            Some(30.0),
            None,
            300,
        );
        insert_episode(
            &service,
            source.id,
            "other-1",
            Some("d:/library/other"),
            Some("Other"),
            Some(1),
            Some(60.0),
            None,
            200,
        );

        let id = crate::series::series_id("d:/library/show");
        let (summary, episodes) = service.series_detail(1, &id).unwrap().unwrap();
        assert_eq!(summary.episode_count, 4);
        let ids: Vec<i64> = episodes.iter().map(|media| media.id).collect();
        assert_eq!(ids, vec![one, two, three, special]);
        // The new fields round-trip through `row_to_media`.
        assert_eq!(episodes[0].series_key.as_deref(), Some("d:/library/show"));
        assert_eq!(episodes[0].series_title.as_deref(), Some("Show"));
        assert_eq!(episodes[0].episode, Some(1));
        assert_eq!(episodes[0].series_id.as_deref(), Some(id.as_str()));

        let stored = service.get_media(one).unwrap().unwrap();
        assert_eq!(stored.series_key.as_deref(), Some("d:/library/show"));
        assert_eq!(stored.episode, Some(1));
        assert_eq!(stored.series_id.as_deref(), Some(id.as_str()));
        let listed = service.list_media(10, 0).unwrap();
        assert_eq!(listed.len(), 5);
        assert!(listed
            .iter()
            .all(|media| media.series_id.is_some() == media.series_key.is_some()));

        assert!(service
            .series_detail(1, "0000000000000000")
            .unwrap()
            .is_none());
    }

    #[test]
    fn the_feed_pages_without_repeating_or_losing_an_item() {
        // Ten clips that share no series: the order is "newest first", so the
        // paging is the only thing under test here.
        let candidates: Vec<FeedCandidate> = (1..=10)
            .map(|id| FeedCandidate {
                id,
                title: None,
                filename: format!("clip{id}.mp4"),
                series_key: None,
                series_title: None,
                episode: None,
                width: None,
                height: None,
                video_codec: None,
                audio_codec: None,
                duration: 60.0,
                position: 0.0,
                state_updated_at: 0,
                favorite: false,
                liked: false,
                created_at: id,
                thumbnail_path: None,
            })
            .collect();

        let (first, total) = rank_feed(candidates.clone(), 4, 0);
        let (second, _) = rank_feed(candidates.clone(), 4, 4);
        let (third, _) = rank_feed(candidates, 4, 8);

        assert_eq!(
            total, 10,
            "the total counts the whole library, not the page"
        );
        assert_eq!(first.len(), 4);
        assert_eq!(second.len(), 4);
        assert_eq!(third.len(), 2, "the last page is short, not padded");

        let mut seen: Vec<i64> = Vec::new();
        for item in first.iter().chain(second.iter()).chain(third.iter()) {
            seen.push(item.id);
        }
        let mut unique = seen.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), seen.len(), "no clip appears on two pages");
        assert_eq!(unique.len(), 10, "every clip is reachable by paging");
    }

    #[test]
    fn a_folder_is_the_directory_relative_to_the_source_root() {
        assert_eq!(folder_of(r"D:\Media", r"D:\Media\Show\ep1.mp4"), "Show");
        assert_eq!(
            folder_of(r"D:\Media", r"D:\Media\Show\Season 1\ep1.mp4"),
            "Show/Season 1"
        );
        assert_eq!(
            folder_of(r"D:\Media", r"D:\Media\loose.mp4"),
            "",
            "a file in the root belongs to the root, not to \"\""
        );
        assert_eq!(
            folder_of("/media", "/media/anime/x/ep1.mkv"),
            "anime/x",
            "POSIX separators are normalised the same way"
        );
    }
}
