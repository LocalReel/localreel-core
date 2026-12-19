//! The `media.library@1.0.0` component: sole writer of `sources`, `media`,
//! `media_fts` (through its triggers) and `media_metadata`.
//!
//! What lives here:
//!
//! * source rows: read/list/insert/enable/archive/remap;
//! * guarded probe publication and thumbnail paths (the probe *calculation*
//!   stays in the compatibility layer / 18c; the guarded `media` write is the
//!   library's);
//! * metadata storage and read;
//! * the composition point for the read models ([`crate::read`]), the
//!   transactional discovery apply ([`crate::discovery`]) and the
//!   `DerivedStatePort` seam ([`crate::ports`]).
//!
//! What does **not** live here: `media_state` writes (T19), `media_variants` /
//! `media_tracks` writes (18c; reached only through [`DerivedStatePort`]),
//! `scan_runs` / `scan_issues` writes (scanner), the network metadata adapter
//! (compatibility layer), `delete_source`'s artifact/count orchestration
//! (compatibility layer). T19 makes [`MediaLibrary::delete_source_row`] the
//! sole `sources` DELETE; the schema cascade handles dependants.

use std::path::Path;
use std::sync::Arc;

use localreel_db::Database;
use localreel_foundation::error::{KernelError, Result};
use localreel_foundation::time::now_secs;
use localreel_media_contract::v1::{
    Media, MediaFilter, MediaMetadata, ProbeApplyReport, ProbeSnapshot, RemapReport, Source,
};
use localreel_media_playback::{BuiltinPlaybackStrategy, PlaybackStrategy};
use localreel_storage_local::storage::normalize_local_path;
use localreel_storage_local::MediaUri;
use rusqlite::{params, OptionalExtension, Row};

use crate::metadata::MetadataCandidate;
use crate::ports::{DerivedStatePort, NoDerivedState};

/// One page of the shared library, filtered for one account.
///
/// Same fields and semantics as the legacy `service::MediaPageQuery`.
#[derive(Debug, Clone, Copy)]
pub struct MediaPageQuery<'a> {
    pub user_id: i64,
    pub limit: i64,
    pub offset: i64,
    pub source_id: Option<i64>,
    pub query: Option<&'a str>,
    pub filter: MediaFilter,
    pub include_archived_sources: bool,
    /// The folder below a source root, as [`MediaLibrary::library_folders`]
    /// reports it. `Some("")` asks for the files directly in a root; `None`
    /// asks for the whole library.
    pub folder: Option<&'a str>,
}

/// The media library candidate.
///
/// Cloning is cheap: the database handle and the derived-state port are shared.
#[derive(Clone)]
pub struct MediaLibrary {
    db: Database,
    derived: Arc<dyn DerivedStatePort>,
    /// False until [`Self::with_derived_state`] installs an owner; drives the
    /// `deferred_invalidation` report of discovery/probe (D10).
    derived_available: bool,
    /// Pure mode policy installed for feed reads. Legacy/candidate assemblies
    /// keep the builtin provider; `None` is an explicit fail-closed profile.
    playback_strategy: Option<Arc<dyn PlaybackStrategy>>,
}

impl MediaLibrary {
    /// Build a library over `db` with **no** derived-state owner.
    ///
    /// Discovery/probe still update `media`, but invalidation/track replacement
    /// is skipped and reported as `deferred_invalidation = true`. The legacy
    /// facade and the candidate harness install [`crate::ports`]'s compatibility
    /// implementation via [`Self::with_derived_state`].
    pub fn new(db: Database) -> Self {
        Self {
            db,
            derived: Arc::new(NoDerivedState),
            derived_available: false,
            playback_strategy: Some(Arc::new(BuiltinPlaybackStrategy)),
        }
    }

    /// Install the derived-state owner (18c; legacy compatibility in 18b).
    pub fn with_derived_state(mut self, derived: Arc<dyn DerivedStatePort>) -> Self {
        self.derived = derived;
        self.derived_available = true;
        self
    }

    /// Install the playback strategy used by [`Self::feed`], or pass `None` to
    /// model a missing provider. Missing is fail-closed: feed returns
    /// `playback_strategy_unavailable`, never a guessed mode.
    pub fn with_playback_strategy(mut self, strategy: Option<Arc<dyn PlaybackStrategy>>) -> Self {
        self.playback_strategy = strategy;
        self
    }

    /// Active playback strategy provider id, when one is installed.
    pub fn playback_strategy_provider(&self) -> Option<&'static str> {
        self.playback_strategy
            .as_deref()
            .map(PlaybackStrategy::provider)
    }

    /// Clone the installed strategy Arc for the read-model transaction.
    pub(crate) fn playback_strategy(&self) -> Option<Arc<dyn PlaybackStrategy>> {
        self.playback_strategy.clone()
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    /// Whether a derived-state owner is installed.
    pub fn has_derived_state(&self) -> bool {
        self.derived_available
    }

    /// The installed derived-state port (crate-internal; the discovery apply
    /// drives it inside its transaction).
    pub(crate) fn derived_state(&self) -> &Arc<dyn DerivedStatePort> {
        &self.derived
    }

    // -----------------------------------------------------------------------
    // Sources
    // -----------------------------------------------------------------------

    pub fn get_source(&self, id: i64) -> Result<Option<Source>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                     FROM sources WHERE id = ?1",
                    [id],
                    row_to_source,
                )
                .optional()?)
        })
    }

    pub fn list_sources(&self) -> Result<Vec<Source>> {
        self.list_sources_with_archived(false)
    }

    pub fn list_sources_with_archived(&self, include_archived: bool) -> Result<Vec<Source>> {
        self.db.with_read(|connection| {
            let sql = if include_archived {
                "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                 FROM sources ORDER BY id ASC"
            } else {
                "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                 FROM sources WHERE archived_at IS NULL ORDER BY id ASC"
            };
            let mut statement = connection.prepare(sql)?;
            let rows = statement.query_map([], row_to_source)?;
            let mut sources = Vec::new();
            for row in rows {
                sources.push(row?);
            }
            Ok(sources)
        })
    }

    /// Insert (or re-activate) one source row.
    ///
    /// Validation (provider registered, local path canonicalized and required
    /// to be an existing directory) stays in the compatibility facade, exactly
    /// as before; this is the single SQL writer for `sources`.
    pub fn insert_source(&self, uri: &str, kind: &str) -> Result<Source> {
        let now = now_secs();
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO sources (uri, kind, enabled, created_at, updated_at, archived_at)
                 VALUES (?1, ?2, 1, ?3, ?3, NULL)
                 ON CONFLICT(uri) DO UPDATE SET
                     kind = excluded.kind,
                     enabled = 1,
                     archived_at = NULL,
                     updated_at = excluded.updated_at",
                params![uri, kind, now],
            )?;
            let source = connection
                .query_row(
                    "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                     FROM sources WHERE uri = ?1",
                    [uri],
                    row_to_source,
                )
                .optional()?
                .ok_or_else(|| KernelError::NotFound("source after insert".into()))?;
            Ok(source)
        })
    }

    pub fn set_source_enabled(&self, id: i64, enabled: bool) -> Result<Source> {
        let now = now_secs();
        self.db.with_write(|connection| {
            let changed = connection.execute(
                "UPDATE sources SET enabled = ?1, updated_at = ?2 WHERE id = ?3",
                params![if enabled { 1 } else { 0 }, now, id],
            )?;
            if changed == 0 {
                return Err(KernelError::NotFound(format!("source {id}")));
            }
            Ok(connection.query_row(
                "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                 FROM sources WHERE id = ?1",
                [id],
                row_to_source,
            )?)
        })
    }

    pub fn set_source_archived(&self, id: i64, archived: bool) -> Result<Source> {
        let now = now_secs();
        self.db.with_write(|connection| {
            let changed = connection.execute(
                "UPDATE sources
                 SET archived_at = ?1, enabled = ?2, updated_at = ?3
                 WHERE id = ?4",
                params![
                    if archived { Some(now) } else { None },
                    if archived { 0 } else { 1 },
                    now,
                    id
                ],
            )?;
            if changed == 0 {
                return Err(KernelError::NotFound(format!("source {id}")));
            }
            Ok(connection.query_row(
                "SELECT id, uri, kind, enabled, created_at, updated_at, archived_at
                 FROM sources WHERE id = ?1",
                [id],
                row_to_source,
            )?)
        })
    }

    /// Delete the owner row after the compatibility orchestration has counted
    /// dependants and removed artifact files. The schema's foreign keys cascade
    /// media/state/variant rows; this owner issues the only `sources` DELETE.
    pub fn delete_source_row(&self, id: i64) -> Result<()> {
        self.db.with_write(|connection| {
            let changed = connection.execute("DELETE FROM sources WHERE id = ?1", [id])?;
            if changed == 0 {
                return Err(KernelError::NotFound(format!("source {id}")));
            }
            Ok(())
        })
    }

    /// Move a local source to a new directory without losing media ids/state.
    ///
    /// Moved verbatim from `service.rs::remap_source`: only media whose old
    /// canonical path is under the old root and whose new file exists are
    /// rewritten. Missing/out-of-root rows are reported and left untouched.
    /// `dry_run` computes the same report without writing.
    pub fn remap_source(&self, id: i64, new_uri_raw: &str, dry_run: bool) -> Result<RemapReport> {
        let source = self
            .get_source(id)?
            .ok_or_else(|| KernelError::NotFound(format!("source {id}")))?;
        let old_root = match MediaUri::parse(&source.uri)? {
            MediaUri::Local(path) => normalize_local_path(&path),
            _ => {
                return Err(KernelError::InvalidInput(
                    "only local sources can be remapped".into(),
                ))
            }
        };
        let new_root = match MediaUri::parse(new_uri_raw)? {
            MediaUri::Local(path) => path,
            _ => {
                return Err(KernelError::InvalidInput(
                    "new remap target must be a local directory".into(),
                ))
            }
        };
        let new_root = normalize_local_path(&new_root.canonicalize().map_err(|error| {
            KernelError::InvalidInput(format!(
                "new source does not exist: {} ({error})",
                new_root.display()
            ))
        })?);
        if !new_root.is_dir() {
            return Err(KernelError::InvalidInput(format!(
                "new source is not a directory: {}",
                new_root.display()
            )));
        }
        let new_uri = MediaUri::Local(new_root.clone()).to_uri();

        let conflict: Option<i64> = self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id FROM sources WHERE uri = ?1 AND id <> ?2",
                    params![new_uri, id],
                    |row| row.get(0),
                )
                .optional()?)
        })?;
        if conflict.is_some() {
            return Err(KernelError::Conflict(format!(
                "another source already uses {new_uri}"
            )));
        }

        let media_rows: Vec<(i64, String)> = self.db.with_read(|connection| {
            let mut statement =
                connection.prepare("SELECT id, canonical_path FROM media WHERE source_id = ?1")?;
            let rows = statement.query_map([id], |row| Ok((row.get(0)?, row.get(1)?)))?;
            let mut media = Vec::new();
            for row in rows {
                media.push(row?);
            }
            Ok(media)
        })?;

        let mut updates = Vec::new();
        let mut report = RemapReport {
            source_id: id,
            old_uri: source.uri.clone(),
            new_uri: new_uri.clone(),
            dry_run,
            media_total: media_rows.len() as i64,
            ..RemapReport::default()
        };
        for (media_id, canonical_path) in &media_rows {
            let old_path = normalize_local_path(Path::new(canonical_path));
            let Ok(relative) = old_path.strip_prefix(&old_root) else {
                report.skipped += 1;
                continue;
            };
            let new_path = new_root.join(relative);
            if !new_path.is_file() {
                report.missing += 1;
                continue;
            }
            report.remapped += 1;
            updates.push((
                *media_id,
                MediaUri::Local(new_path.clone()).to_uri(),
                new_path.to_string_lossy().into_owned(),
            ));
        }

        if report.missing > 0 {
            report.warnings.push(format!(
                "{} media files were not found under the new root; their URIs were left unchanged",
                report.missing
            ));
        }

        if !dry_run {
            let now = now_secs();
            self.db.with_write(|connection| {
                let transaction = connection.transaction()?;
                for (media_id, uri, canonical_path) in &updates {
                    transaction.execute(
                        "UPDATE media SET uri = ?1, canonical_path = ?2, updated_at = ?3
                         WHERE id = ?4",
                        params![uri, canonical_path, now, media_id],
                    )?;
                }
                transaction.execute(
                    "UPDATE sources SET uri = ?1, updated_at = ?2 WHERE id = ?3",
                    params![new_uri, now, id],
                )?;
                transaction.commit()?;
                Ok(())
            })?;
        }

        Ok(report)
    }

    // -----------------------------------------------------------------------
    // Probe publication (guarded media update + derived-state port)
    // -----------------------------------------------------------------------

    /// Publish a probe snapshot and replace embedded tracks only for the input
    /// fingerprint that was actually probed. Size + mtime is deliberately a
    /// weak fingerprint.
    ///
    /// T02: the update is guarded by `file_size`, `modified_at` **and**
    /// `missing_at IS NULL`; a stale or missing row leaves both the media
    /// columns and the embedded tracks untouched (returns `applied = false`).
    /// The media update and `DerivedStatePort::replace_embedded_tracks` run in
    /// one transaction; a port error rolls both back.
    pub fn apply_probe_report(
        &self,
        media: &Media,
        probe: &ProbeSnapshot,
    ) -> Result<ProbeApplyReport> {
        self.db.with_write(|connection| {
            let transaction = connection.transaction()?;
            let changed = transaction.execute(
                "UPDATE media SET duration = ?1, width = ?2, height = ?3,
                     video_codec = ?4, audio_codec = ?5, bitrate = ?6, updated_at = ?7
                 WHERE id = ?8 AND file_size = ?9 AND modified_at = ?10 AND missing_at IS NULL",
                params![
                    probe.duration,
                    probe.width,
                    probe.height,
                    probe.video_codec,
                    probe.audio_codec,
                    probe.bitrate,
                    now_secs(),
                    media.id,
                    media.file_size,
                    media.modified_at
                ],
            )?;
            if changed == 0 {
                return Ok(ProbeApplyReport {
                    applied: false,
                    tracks_written: 0,
                    deferred_invalidation: false,
                });
            }
            let (tracks_written, deferred_invalidation) = if self.derived_available {
                let written =
                    self.derived
                        .replace_embedded_tracks(&transaction, media.id, probe)?;
                (written, false)
            } else {
                (0, true)
            };
            transaction.commit()?;
            Ok(ProbeApplyReport {
                applied: true,
                tracks_written,
                deferred_invalidation,
            })
        })
    }

    /// Boolean convenience wrapper around [`Self::apply_probe_report`].
    pub fn apply_probe(&self, media: &Media, probe: &ProbeSnapshot) -> Result<bool> {
        Ok(self.apply_probe_report(media, probe)?.applied)
    }

    /// Update the metadata fields produced by `ffprobe`; no fingerprint guard
    /// (legacy `update_probe` semantics).
    pub fn update_probe(&self, media_id: i64, probe: &ProbeSnapshot) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media SET
                     duration = ?1, width = ?2, height = ?3, video_codec = ?4,
                     audio_codec = ?5, bitrate = ?6, updated_at = ?7
                 WHERE id = ?8",
                params![
                    probe.duration,
                    probe.width,
                    probe.height,
                    probe.video_codec,
                    probe.audio_codec,
                    probe.bitrate,
                    now_secs(),
                    media_id
                ],
            )?;
            Ok(())
        })
    }

    /// Store a thumbnail path only if the input fingerprint is still current.
    pub fn set_thumbnail_for_media(&self, media: &Media, thumbnail_path: &str) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media SET thumbnail_path = ?1 WHERE id = ?2 AND file_size = ?3 AND modified_at = ?4",
                params![thumbnail_path, media.id, media.file_size, media.modified_at],
            )?;
            Ok(())
        })
    }

    /// Store a thumbnail path without a fingerprint guard (legacy `set_thumbnail`).
    pub fn set_thumbnail(&self, media_id: i64, thumbnail_path: &str) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media SET thumbnail_path = ?1, updated_at = ?2 WHERE id = ?3",
                params![thumbnail_path, now_secs(), media_id],
            )?;
            Ok(())
        })
    }

    // -----------------------------------------------------------------------
    // External metadata store (`media_metadata`)
    // -----------------------------------------------------------------------

    /// External metadata for one media item, when a provider matched it.
    pub fn get_metadata(&self, media_id: i64) -> Result<Option<MediaMetadata>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT media_id, provider, provider_id, title, overview, poster_path,
                            backdrop_path, release_date, vote_average, confidence, fetched_at
                     FROM media_metadata WHERE media_id = ?1",
                    [media_id],
                    row_to_metadata,
                )
                .optional()?)
        })
    }

    /// Store (or replace) what a provider said about one media item.
    pub fn upsert_metadata(
        &self,
        media_id: i64,
        provider: &str,
        candidate: &MetadataCandidate,
        poster_path: Option<&str>,
    ) -> Result<()> {
        let now = now_secs();
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO media_metadata (
                     media_id, provider, provider_id, title, overview, poster_path,
                     backdrop_path, release_date, vote_average, confidence, fetched_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT(media_id) DO UPDATE SET
                     provider = excluded.provider,
                     provider_id = excluded.provider_id,
                     title = excluded.title,
                     overview = excluded.overview,
                     poster_path = excluded.poster_path,
                     backdrop_path = excluded.backdrop_path,
                     release_date = excluded.release_date,
                     vote_average = excluded.vote_average,
                     confidence = excluded.confidence,
                     fetched_at = excluded.fetched_at",
                params![
                    media_id,
                    provider,
                    candidate.provider_id,
                    candidate.title,
                    candidate.overview,
                    poster_path,
                    candidate.backdrop_url,
                    candidate.release_date,
                    candidate.vote_average,
                    candidate.confidence,
                    now,
                ],
            )?;
            Ok(())
        })
    }

    /// Whether the item has no metadata, or it is older than `max_age_secs`.
    pub fn metadata_is_stale(&self, media_id: i64, max_age_secs: i64) -> Result<bool> {
        let fetched: Option<i64> = self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT fetched_at FROM media_metadata WHERE media_id = ?1",
                    [media_id],
                    |row| row.get(0),
                )
                .optional()?)
        })?;
        match fetched {
            None => Ok(true),
            Some(at) => Ok(now_secs() - at >= max_age_secs),
        }
    }

    /// Poster file names for a set of media ids, for list enrichment.
    pub fn poster_paths(&self, ids: &[i64]) -> Result<std::collections::HashMap<i64, String>> {
        let mut posters = std::collections::HashMap::new();
        if ids.is_empty() {
            return Ok(posters);
        }
        self.db.with_read(|connection| {
            let placeholders = (0..ids.len())
                .map(|index| format!("?{}", index + 1))
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = connection.prepare(&format!(
                "SELECT media_id, poster_path FROM media_metadata
                 WHERE poster_path IS NOT NULL AND media_id IN ({placeholders})"
            ))?;
            let values: Vec<&dyn rusqlite::ToSql> =
                ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
            let rows = statement.query_map(rusqlite::params_from_iter(values), |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (media_id, path) = row?;
                posters.insert(media_id, path);
            }
            Ok(())
        })?;
        Ok(posters)
    }
}

pub(crate) fn row_to_source(row: &Row<'_>) -> rusqlite::Result<Source> {
    Ok(Source {
        id: row.get(0)?,
        uri: row.get(1)?,
        kind: row.get(2)?,
        enabled: row.get::<_, i64>(3)? != 0,
        created_at: row.get(4)?,
        updated_at: row.get(5)?,
        archived_at: row.get(6)?,
    })
}

pub(crate) fn row_to_metadata(row: &Row<'_>) -> rusqlite::Result<MediaMetadata> {
    Ok(MediaMetadata {
        media_id: row.get(0)?,
        provider: row.get(1)?,
        provider_id: row.get(2)?,
        title: row.get(3)?,
        overview: row.get(4)?,
        poster_path: row.get(5)?,
        backdrop_path: row.get(6)?,
        release_date: row.get(7)?,
        vote_average: row.get(8)?,
        confidence: row.get(9)?,
        fetched_at: row.get(10)?,
    })
}

/// One legacy-v1 video row supplied to the library owner's import transaction.
/// The compatibility importer reads the old database; the library remains the
/// only module issuing `sources`/`media` DML.
pub struct LegacyMediaImport<'a> {
    pub uri: &'a str,
    pub source_id: i64,
    pub canonical_path: &'a str,
    pub filename: &'a str,
    pub title: Option<&'a str>,
    pub duration: Option<f64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub file_size: i64,
    pub modified_at: i64,
    pub video_codec: Option<&'a str>,
    pub audio_codec: Option<&'a str>,
    pub bitrate: Option<i64>,
    pub thumbnail_path: Option<&'a str>,
    pub missing_at: Option<i64>,
}

/// Library-owned contribution to the legacy importer's single transaction.
pub fn upsert_legacy_source_in_transaction(
    connection: &rusqlite::Connection,
    uri: &str,
    kind: &str,
    now: i64,
) -> Result<i64> {
    connection.execute(
        "INSERT INTO sources (uri, kind, enabled, created_at, updated_at)
         VALUES (?1, ?2, 1, ?3, ?3)
         ON CONFLICT(uri) DO UPDATE SET
             kind = excluded.kind,
             updated_at = excluded.updated_at",
        params![uri, kind, now],
    )?;
    Ok(
        connection.query_row("SELECT id FROM sources WHERE uri = ?1", [uri], |row| {
            row.get(0)
        })?,
    )
}

/// Library-owned contribution to the legacy importer's single transaction.
pub fn upsert_legacy_media_in_transaction(
    connection: &rusqlite::Connection,
    row: &LegacyMediaImport<'_>,
    now: i64,
) -> Result<i64> {
    let existing: Option<(i64, String)> = connection
        .query_row(
            "SELECT id, uid FROM media WHERE uri = ?1",
            [row.uri],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, _uid)) = existing {
        connection.execute(
            "UPDATE media SET
                 source_id = ?1, canonical_path = ?2, filename = ?3, title = ?4,
                 duration = ?5, width = ?6, height = ?7, file_size = ?8,
                 modified_at = ?9, video_codec = ?10, audio_codec = ?11,
                 bitrate = ?12, thumbnail_path = ?13, missing_at = ?14,
                 updated_at = ?15
             WHERE id = ?16",
            params![
                row.source_id,
                row.canonical_path,
                row.filename,
                row.title,
                row.duration,
                row.width,
                row.height,
                row.file_size,
                row.modified_at,
                row.video_codec,
                row.audio_codec,
                row.bitrate,
                row.thumbnail_path,
                row.missing_at,
                now,
                id
            ],
        )?;
        return Ok(id);
    }
    let uid = uuid::Uuid::new_v4().to_string();
    connection.execute(
        "INSERT INTO media (
             uid, source_id, uri, canonical_path, filename, title, duration,
             width, height, file_size, modified_at, video_codec, audio_codec,
             bitrate, thumbnail_path, missing_at, created_at, updated_at
         ) VALUES (
             ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13,
             ?14, ?15, ?16, ?17, ?17
         )",
        params![
            uid,
            row.source_id,
            row.uri,
            row.canonical_path,
            row.filename,
            row.title,
            row.duration,
            row.width,
            row.height,
            row.file_size,
            row.modified_at,
            row.video_codec,
            row.audio_codec,
            row.bitrate,
            row.thumbnail_path,
            row.missing_at,
            now
        ],
    )?;
    Ok(connection.last_insert_rowid())
}
