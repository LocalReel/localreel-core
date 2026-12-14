use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::media_ops::ProbeResult;
use localreel_kernel::storage::{normalize_local_path, MediaUri, Storage};
use localreel_kernel::time::now_secs;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, OptionalExtension, Row, TransactionBehavior};

use crate::model::{
    CacheGcReport, CacheStats, FeedItem, Media, MediaFilter, MediaMetadata, MediaState, ScanIssue,
    ScanRun, SeriesSummary, Source, Track,
};
use crate::series::series_id;
use crate::storage::StorageRegistry;
use crate::tracks::normalize_language;

/// One page of the shared library, filtered for one account.
#[derive(Debug, Clone, Copy)]
pub struct MediaPageQuery<'a> {
    pub user_id: i64,
    pub limit: i64,
    pub offset: i64,
    pub source_id: Option<i64>,
    pub query: Option<&'a str>,
    pub filter: MediaFilter,
    pub include_archived_sources: bool,
    /// The folder below a source root, as [`MediaService::library_folders`]
    /// reports it. `Some("")` asks for the files directly in a root; `None`
    /// asks for the whole library.
    pub folder: Option<&'a str>,
}

/// First-party media service.
///
/// Phase 0 only covers sources and read/state access. Scan/probe/thumbnail/
/// transcode handlers are added in Phase 1/2 and registered with the kernel
/// [`localreel_kernel::jobs::JobRegistry`].
#[derive(Clone)]
pub struct MediaService {
    db: Database,
    storage: Arc<StorageRegistry>,
}

impl MediaService {
    pub fn new(db: Database) -> Self {
        Self {
            db,
            storage: Arc::new(StorageRegistry::new()),
        }
    }

    /// Build a service whose sources can resolve plugin-provided storage.
    pub fn with_storage(db: Database, storage: Arc<StorageRegistry>) -> Self {
        Self { db, storage }
    }

    pub fn storage_for(&self, source: &Source) -> Result<Arc<dyn Storage>> {
        self.storage.for_source(source)
    }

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

    /// Add a source whose kind is served by a registered provider.
    ///
    /// `local` is canonicalized and must be an existing directory; other kinds
    /// must be registered and keep the URI as parsed.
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
                    [&uri],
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

    /// Move a local source to a new directory without losing media ids/state.
    ///
    /// Only media whose old canonical path is under the old root and whose new
    /// file exists are rewritten. Missing/out-of-root rows are reported and
    /// left untouched. `dry_run` computes the same report without writing.
    pub fn remap_source(
        &self,
        id: i64,
        new_uri_raw: &str,
        dry_run: bool,
    ) -> Result<crate::model::RemapReport> {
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
        let mut report = crate::model::RemapReport {
            source_id: id,
            old_uri: source.uri.clone(),
            new_uri: new_uri.clone(),
            dry_run,
            media_total: media_rows.len() as i64,
            ..crate::model::RemapReport::default()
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

    /// Delete a source after an explicit confirmation.
    ///
    /// `delete_media=false` is the safe default: if the source still has media,
    /// the call is refused with a conflict so the caller can show counts and
    /// ask again. `dry_run=true` returns the same counts without changing
    /// anything. When confirmed, media/state/variants cascade via the schema;
    /// known thumbnail/transcode files are removed first, best-effort.
    pub fn delete_source(
        &self,
        id: i64,
        delete_media: bool,
        dry_run: bool,
        thumbnail_dir: &Path,
        transcode_dir: &Path,
    ) -> Result<crate::model::DeleteSourceReport> {
        let source = self
            .get_source(id)?
            .ok_or_else(|| KernelError::NotFound(format!("source {id}")))?;
        let (media_count, state_count, variants): (i64, i64, Vec<(String, String)>) =
            self.db.with_read(|connection| {
                let media_count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM media WHERE source_id = ?1",
                    [id],
                    |row| row.get(0),
                )?;
                let state_count: i64 = connection.query_row(
                    "SELECT COUNT(*) FROM media_state s
                     JOIN media m ON m.id = s.media_id
                     WHERE m.source_id = ?1",
                    [id],
                    |row| row.get(0),
                )?;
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
                Ok((media_count, state_count, variants))
            })?;

        let mut report = crate::model::DeleteSourceReport {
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

        self.db.with_write(|connection| {
            connection.execute("DELETE FROM sources WHERE id = ?1", [id])?;
            Ok(())
        })?;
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
        let limit = limit.clamp(1, 500);
        let offset = offset.max(0);
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, uid, source_id, uri, canonical_path, filename, title,
                        duration, width, height, file_size, modified_at, video_codec,
                        audio_codec, bitrate, thumbnail_path, missing_at, created_at,
                        updated_at, series_key, series_title, episode
                 FROM media
                 ORDER BY created_at DESC, id DESC
                 LIMIT ?1 OFFSET ?2",
            )?;
            let rows = statement.query_map(params![limit, offset], row_to_media)?;
            let mut media = Vec::new();
            for row in rows {
                media.push(row?);
            }
            Ok(media)
        })
    }

    /// Paginated media list plus the total count, optionally filtered by source.
    ///
    /// `user_id` scopes the `Continue`/`Favorites` filters and the ordering to
    /// one account; the media rows themselves are shared by the household.
    pub fn list_media_page(&self, page: MediaPageQuery<'_>) -> Result<(Vec<Media>, i64)> {
        self.list_media_page_sorted(page, None)
    }

    pub fn list_media_page_sorted(
        &self,
        page: MediaPageQuery<'_>,
        sort: Option<&str>,
    ) -> Result<(Vec<Media>, i64)> {
        let MediaPageQuery {
            user_id,
            limit,
            offset,
            source_id,
            query,
            filter,
            include_archived_sources,
            folder,
        } = page;
        let limit = limit.clamp(1, 200);
        let offset = offset.max(0);
        self.db.with_read(|connection| {
            let mut conditions = Vec::new();
            // The join parameter comes before any condition parameter because
            // the join appears before the WHERE clause in the SQL text.
            let mut values: Vec<Value> = vec![user_id.into()];

            if let Some(source_id) = source_id {
                conditions.push("m.source_id = ?");
                values.push(source_id.into());
            }
            if !include_archived_sources {
                conditions
                    .push("m.source_id IN (SELECT id FROM sources WHERE archived_at IS NULL)");
            }
            if let Some(query) = query.map(str::trim).filter(|query| !query.is_empty()) {
                let pattern = format!("%{query}%");
                conditions.push("(m.title LIKE ? OR m.filename LIKE ? OR m.uri LIKE ?)");
                values.push(pattern.clone().into());
                values.push(pattern.clone().into());
                values.push(pattern.into());
            }
            match filter {
                MediaFilter::All => {}
                MediaFilter::Favorites => conditions.push("s.favorite = 1"),
                MediaFilter::Liked => conditions.push("s.liked = 1"),
                MediaFilter::Continue => conditions.push(
                    "s.position > 0.0 AND s.duration > 0.0 AND s.position < s.duration - 5.0",
                ),
            }

            let where_clause = if conditions.is_empty() {
                String::new()
            } else {
                format!("WHERE {}", conditions.join(" AND "))
            };
            let from =
                "FROM media m LEFT JOIN media_state s ON s.media_id = m.id AND s.user_id = ?";
            let order = match sort {
                Some("title:asc") => {
                    "COALESCE(NULLIF(m.title, ''), m.filename) COLLATE NOCASE, m.id"
                }
                Some("title:desc") => {
                    "COALESCE(NULLIF(m.title, ''), m.filename) COLLATE NOCASE DESC, m.id"
                }
                Some("episode:asc") => "m.episode IS NULL, m.episode, m.id",
                Some("episode:desc") => "m.episode IS NULL, m.episode DESC, m.id",
                Some("duration:asc") => "m.duration IS NULL, m.duration, m.id",
                Some("duration:desc") => "m.duration IS NULL, m.duration DESC, m.id",
                Some("recent:asc") => "m.created_at, m.id",
                Some("recent:desc") => "m.created_at DESC, m.id DESC",
                Some(_) => {
                    return Err(localreel_kernel::error::KernelError::InvalidInput(
                        "unsupported media sort".into(),
                    ))
                }
                None => match filter {
                    MediaFilter::Continue | MediaFilter::Favorites | MediaFilter::Liked => {
                        "s.updated_at DESC, m.id DESC"
                    }
                    MediaFilter::All => "m.created_at DESC, m.id DESC",
                },
            };
            let select_sql = format!(
                "SELECT m.id, m.uid, m.source_id, m.uri, m.canonical_path, m.filename,
                        m.title, m.duration, m.width, m.height, m.file_size, m.modified_at,
                        m.video_codec, m.audio_codec, m.bitrate, m.thumbnail_path,
                        m.missing_at, m.created_at, m.updated_at, m.series_key,
                        m.series_title, m.episode
                 {from} {where_clause}
                 ORDER BY {order}"
            );

            if let Some(folder) = folder {
                // The folder is a Rust-side idea: it is computed from the source
                // root and the file's path, so SQL cannot express "in this
                // folder" without matching a same-named folder at any depth.
                // Read the matching rows in order, judge each one, then page the
                // filtered list in memory. The total has to be the filtered
                // length, or the "load more" button counts rows the person will
                // never see.
                let mut statement = connection.prepare(&select_sql)?;
                let rows = statement.query_map(params_from_iter(values.iter()), row_to_media)?;
                let mut roots: HashMap<i64, String> = HashMap::new();
                {
                    let mut sources = connection.prepare("SELECT id, uri FROM sources")?;
                    let rows = sources.query_map([], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                    })?;
                    for row in rows {
                        let (id, uri) = row?;
                        roots.insert(id, uri);
                    }
                }
                let mut matched: Vec<Media> = Vec::new();
                for row in rows {
                    let media = row?;
                    let Some(root) = roots.get(&media.source_id) else {
                        continue;
                    };
                    if folder_key(root, &media.canonical_path) == folder {
                        matched.push(media);
                    }
                }
                let total = matched.len() as i64;
                let offset = offset as usize;
                let items = matched
                    .into_iter()
                    .skip(offset)
                    .take(limit as usize)
                    .collect();
                return Ok((items, total));
            }

            let count_sql = format!("SELECT COUNT(*) {from} {where_clause}");
            let total: i64 =
                connection.query_row(&count_sql, params_from_iter(values.iter()), |row| {
                    row.get(0)
                })?;

            let list_sql = format!("{select_sql} LIMIT ? OFFSET ?");
            values.push(limit.into());
            values.push(offset.into());
            let mut statement = connection.prepare(&list_sql)?;
            let rows = statement.query_map(params_from_iter(values.iter()), row_to_media)?;
            let mut media = Vec::new();
            for row in rows {
                media.push(row?);
            }
            Ok((media, total))
        })
    }

    /// Shows for one account, newest activity first.
    ///
    /// A show is a normalized parent directory (`media.series_key`); rows
    /// without one are movies and stay out. The id is derived from the key, so
    /// it survives rescans and a rebuilt database.
    pub fn list_series(&self, user_id: i64) -> Result<Vec<SeriesSummary>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT m.series_key, m.series_title, m.episode, m.id, m.duration,
                        m.thumbnail_path, m.updated_at, s.position, s.duration, s.updated_at
                 FROM media m
                 LEFT JOIN media_state s ON s.media_id = m.id AND s.user_id = ?1
                 WHERE m.series_key IS NOT NULL
                   AND m.source_id IN (SELECT id FROM sources WHERE archived_at IS NULL)",
            )?;
            let rows = statement.query_map([user_id], |row| {
                Ok(SeriesEpisode {
                    key: row.get(0)?,
                    series_title: row.get(1)?,
                    episode: row.get(2)?,
                    media_id: row.get(3)?,
                    media_duration: row.get(4)?,
                    thumbnail_path: row.get(5)?,
                    media_updated_at: row.get(6)?,
                    position: row.get(7)?,
                    state_duration: row.get(8)?,
                    state_updated_at: row.get(9)?,
                })
            })?;
            let mut episodes = Vec::new();
            for row in rows {
                episodes.push(row?);
            }
            Ok(group_series(episodes))
        })
    }

    /// One show plus its episodes in episode order (specials/movies last).
    pub fn series_detail(
        &self,
        user_id: i64,
        series_id: &str,
    ) -> Result<Option<(SeriesSummary, Vec<Media>)>> {
        let summaries = self.list_series(user_id)?;
        let Some(summary) = summaries
            .into_iter()
            .find(|summary| summary.id == series_id)
        else {
            return Ok(None);
        };
        let episodes = self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, uid, source_id, uri, canonical_path, filename, title,
                        duration, width, height, file_size, modified_at, video_codec,
                        audio_codec, bitrate, thumbnail_path, missing_at, created_at,
                        updated_at, series_key, series_title, episode
                 FROM media
                 WHERE series_key = ?1
                   AND source_id IN (SELECT id FROM sources WHERE archived_at IS NULL)
                 ORDER BY episode IS NULL, episode, id",
            )?;
            let rows = statement.query_map([&summary.key], row_to_media)?;
            let mut media = Vec::new();
            for row in rows {
                media.push(row?);
            }
            Ok(media)
        })?;
        Ok(Some((summary, episodes)))
    }

    /// Ranked feed: continue-watching first, then unwatched episodes in series
    /// order, then already-watched items. Extras and missing files never enter
    /// the feed. Returns `(items, total)` where `total` is the candidate count
    /// before the limit. Ranking is per account.
    pub fn feed(&self, user_id: i64, limit: i64, offset: i64) -> Result<(Vec<FeedItem>, i64)> {
        let limit = limit.clamp(1, 200) as usize;
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT m.id, m.title, m.filename, m.series_key, m.series_title,
                        m.episode, m.width, m.height, m.video_codec, m.audio_codec,
                        COALESCE(m.duration, s.duration, 0.0),
                        COALESCE(s.position, 0.0),
                        COALESCE(s.updated_at, 0),
                        COALESCE(s.favorite, 0),
                        COALESCE(s.liked, 0),
                        m.created_at, m.thumbnail_path
                 FROM media m
                 JOIN sources src ON src.id = m.source_id
                 LEFT JOIN media_state s ON s.media_id = m.id AND s.user_id = ?1
                 WHERE src.archived_at IS NULL
                   AND m.missing_at IS NULL",
            )?;
            let rows = statement.query_map([user_id], |row| {
                Ok(FeedCandidate {
                    id: row.get(0)?,
                    title: row.get(1)?,
                    filename: row.get(2)?,
                    series_key: row.get(3)?,
                    series_title: row.get(4)?,
                    episode: row.get(5)?,
                    width: row.get(6)?,
                    height: row.get(7)?,
                    video_codec: row.get(8)?,
                    audio_codec: row.get(9)?,
                    duration: row.get(10)?,
                    position: row.get(11)?,
                    state_updated_at: row.get(12)?,
                    favorite: row.get::<_, i64>(13)? != 0,
                    liked: row.get::<_, i64>(14)? != 0,
                    created_at: row.get(15)?,
                    thumbnail_path: row.get(16)?,
                })
            })?;
            let mut candidates = Vec::new();
            for row in rows {
                candidates.push(row?);
            }
            Ok(rank_feed(candidates, limit, offset.max(0) as usize))
        })
    }

    /// The library, grouped by the folder each file sits in.
    ///
    /// The grouping used to be `series_key`, guessed from filenames, and it was
    /// offered as a "short drama" tab. Nobody organised their library that way:
    /// they made folders. This walks up from each file to the directory below the
    /// source root, so the answer is the structure the person built.
    ///
    /// Returns `(folders sorted by count, total clips, total seconds)`.
    pub fn library_folders(&self, _user_id: i64) -> Result<(Vec<LibraryFolder>, i64, f64)> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT src.uri, m.canonical_path, COALESCE(m.duration, 0.0)
                 FROM media m
                 JOIN sources src ON src.id = m.source_id
                 WHERE src.archived_at IS NULL AND m.missing_at IS NULL",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, f64>(2)?,
                ))
            })?;

            let mut totals: HashMap<String, (i64, f64)> = HashMap::new();
            let mut all_clips = 0i64;
            let mut all_seconds = 0.0f64;
            for row in rows {
                let (root, path, duration) = row?;
                all_clips += 1;
                all_seconds += duration;
                let key = folder_key(&root, &path);
                let entry = totals.entry(key).or_insert((0, 0.0));
                entry.0 += 1;
                entry.1 += duration;
            }

            let mut folders: Vec<LibraryFolder> = totals
                .into_iter()
                .map(|(path, (count, duration))| LibraryFolder {
                    path,
                    count,
                    duration,
                })
                .collect();
            // Biggest first; the order a person would scan.
            folders.sort_by(|left, right| {
                right
                    .count
                    .cmp(&left.count)
                    .then_with(|| left.path.cmp(&right.path))
            });
            Ok((folders, all_clips, all_seconds))
        })
    }
    /// Atomically publish probe metadata and tracks only for the input version
    /// that was actually probed. Size + mtime is deliberately a weak fingerprint.
    pub fn apply_probe_for_media(&self, media: &Media, probe: &ProbeResult) -> Result<bool> {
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
                return Ok(false);
            }
            Self::replace_probe_tracks_in(&transaction, media.id, probe)?;
            transaction.commit()?;
            Ok(true)
        })
    }

    /// Update the metadata fields produced by `ffprobe`.
    pub fn update_probe(&self, media_id: i64, probe: &ProbeResult) -> Result<()> {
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

    pub fn set_thumbnail_for_media(&self, media: &Media, thumbnail_path: &str) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute("UPDATE media SET thumbnail_path = ?1 WHERE id = ?2 AND file_size = ?3 AND modified_at = ?4", params![thumbnail_path, media.id, media.file_size, media.modified_at])?;
            Ok(())
        })
    }

    pub fn set_thumbnail(&self, media_id: i64, thumbnail_path: &str) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media SET thumbnail_path = ?1, updated_at = ?2 WHERE id = ?3",
                params![thumbnail_path, now_secs(), media_id],
            )?;
            Ok(())
        })
    }

    pub fn find_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
    ) -> Result<Option<crate::model::MediaVariant>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, media_id, kind, preset, path, size, created_at, last_used_at
                     FROM media_variants
                     WHERE media_id = ?1 AND kind = ?2 AND preset = ?3
                     ORDER BY created_at DESC LIMIT 1",
                    params![media_id, kind, preset],
                    |row| {
                        Ok(crate::model::MediaVariant {
                            id: row.get(0)?,
                            media_id: row.get(1)?,
                            kind: row.get(2)?,
                            preset: row.get(3)?,
                            path: row.get(4)?,
                            size: row.get(5)?,
                            created_at: row.get(6)?,
                            last_used_at: row.get(7)?,
                        })
                    },
                )
                .optional()?)
        })
    }

    pub fn record_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
        path: &str,
        size: i64,
    ) -> Result<()> {
        let now = now_secs();
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT(media_id, kind, preset, path) DO UPDATE SET
                     size = excluded.size, last_used_at = excluded.last_used_at",
                params![media_id, kind, preset, path, size, now],
            )?;
            Ok(())
        })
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
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                 SELECT id, ?2, ?3, ?4, ?5, ?6, ?6 FROM media
                 WHERE id = ?1 AND file_size = ?7 AND modified_at = ?8
                 ON CONFLICT(media_id, kind, preset, path) DO UPDATE SET size = excluded.size, last_used_at = excluded.last_used_at",
                params![media.id, kind, preset, path, size, now_secs(), media.file_size, media.modified_at],
            )?;
            Ok(())
        })
    }

    /// Mark a row as unreadable, the same way a scan marks a vanished file.
    ///
    /// A file can pass the extension check, exist on disk, and still be
    /// something ffprobe cannot read: a truncated download, a `.mp4` that is
    /// really an HTML error page, a zero-byte placeholder. Without this the row
    /// stayed in the library as an item with no duration that could not be
    /// played, and the feed offered it like any other.
    ///
    /// `missing_at` is the signal the interface already understands: the card
    /// gets the "missing" badge, the show tile turns to its missing state and
    /// the player skips it instead of stopping on a black frame.
    pub fn mark_unreadable(&self, media_id: i64) -> Result<bool> {
        let now = now_secs();
        self.db.with_write(|connection| {
            let changed = connection.execute(
                "UPDATE media SET missing_at = ?1, updated_at = ?1
                 WHERE id = ?2 AND missing_at IS NULL",
                params![now, media_id],
            )?;
            Ok(changed > 0)
        })
    }

    pub fn touch_variant(&self, media_id: i64, preset: &str) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media_variants SET last_used_at = ?1
                 WHERE media_id = ?2 AND kind = 'transcode' AND preset = ?3",
                params![now_secs(), media_id, preset],
            )?;
            Ok(())
        })
    }

    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.db.with_read(|connection| {
            let mut stats = CacheStats::default();
            let total: i64 = connection.query_row(
                "SELECT COALESCE(SUM(size), 0) FROM media_variants",
                [],
                |row| row.get(0),
            )?;
            let mut statement = connection.prepare(
                "SELECT kind, COUNT(*), COALESCE(SUM(size), 0)
                 FROM media_variants GROUP BY kind",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (kind, count, bytes) = row?;
                match kind.as_str() {
                    "transcode" => {
                        stats.transcode_count = count;
                        stats.transcode_bytes = bytes;
                    }
                    "thumbnail" => {
                        stats.thumbnail_count = count;
                        stats.thumbnail_bytes = bytes;
                    }
                    _ => {}
                }
            }
            stats.total_bytes = total;
            Ok(stats)
        })
    }

    pub fn touch_hls_variant(&self, media_id: i64) -> Result<()> {
        self.db.with_write(|connection| {
            connection.execute(
                "UPDATE media_variants SET last_used_at = ?1 WHERE media_id = ?2 AND kind = 'hls'",
                params![now_secs(), media_id],
            )?;
            Ok(())
        })
    }

    /// Remove HLS package directories older than `max_age_secs` and drop their
    /// variant rows. Returns `(directories_removed, bytes_freed)`.
    pub fn gc_hls_cache(&self, hls_dir: &Path, max_age_secs: i64) -> Result<(i64, i64)> {
        if max_age_secs <= 0 {
            return Ok((0, 0));
        }
        // Serialize the last-use check with touches. Never infer activity from
        // directory mtime: reading segments does not update it.
        self.db.with_write(|connection| {
            let mut statement = connection.prepare("SELECT id, path FROM media_variants WHERE kind = 'hls' AND COALESCE(last_used_at, created_at) < ?1")?;
            let rows = statement.query_map([now_secs().saturating_sub(max_age_secs.max(3600))], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)))?;
            let mut candidates = Vec::new();
            for row in rows { candidates.push(row?); }
            drop(statement);
            let mut removed = 0;
            let mut freed = 0i64;
            for (id, path) in candidates {
                let relative = Path::new(&path);
                if relative.components().any(|part| !matches!(part, std::path::Component::Normal(_))) { continue; }
                let Some(parent) = relative.parent().filter(|parent| !parent.as_os_str().is_empty()) else { continue; };
                let directory = hls_dir.join(parent);
                let size = directory_size(&directory);
                match std::fs::remove_dir_all(&directory) {
                    Ok(()) => {},
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {},
                    Err(_) => continue,
                }
                connection.execute("DELETE FROM media_variants WHERE id = ?1", [id])?;
                removed += 1;
                freed = freed.saturating_add(i64::try_from(size).unwrap_or(i64::MAX));
            }
            Ok((removed, freed))
        })
    }

    /// Reclaim transcode variants by age and then by total size.
    ///
    /// Thumbnails are intentionally excluded. Files touched within
    /// `protect_recent_secs` (active/recent playback) are never candidates.
    /// Paths containing directories are skipped so a poisoned DB row cannot
    /// delete outside the transcode directory.
    pub fn gc_transcode_cache(
        &self,
        transcode_dir: &Path,
        max_bytes: u64,
        max_age_secs: i64,
        protect_recent_secs: i64,
    ) -> Result<CacheGcReport> {
        let now = now_secs();
        let variants = self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, media_id, kind, preset, path, size, created_at, last_used_at
                 FROM media_variants
                 WHERE kind = 'transcode'
                 ORDER BY COALESCE(last_used_at, created_at) ASC, id ASC",
            )?;
            let rows = statement.query_map([], |row| {
                Ok(crate::model::MediaVariant {
                    id: row.get(0)?,
                    media_id: row.get(1)?,
                    kind: row.get(2)?,
                    preset: row.get(3)?,
                    path: row.get(4)?,
                    size: row.get(5)?,
                    created_at: row.get(6)?,
                    last_used_at: row.get(7)?,
                })
            })?;
            let mut variants = Vec::new();
            for row in rows {
                variants.push(row?);
            }
            Ok(variants)
        })?;

        let total: i64 = variants.iter().map(|variant| variant.size).sum();
        let is_protected = |variant: &crate::model::MediaVariant| {
            protect_recent_secs > 0
                && variant.last_used_at.unwrap_or(variant.created_at) >= now - protect_recent_secs
        };
        let is_expired = |variant: &crate::model::MediaVariant| {
            max_age_secs > 0
                && variant.last_used_at.unwrap_or(variant.created_at) < now - max_age_secs
        };

        let mut remove_ids = HashSet::new();
        let mut remaining = total;
        for variant in &variants {
            if !is_protected(variant) && is_expired(variant) {
                remove_ids.insert(variant.id);
                remaining -= variant.size;
            }
        }
        if remaining.max(0) as u64 > max_bytes {
            for variant in &variants {
                if remaining.max(0) as u64 <= max_bytes {
                    break;
                }
                if is_protected(variant) || remove_ids.contains(&variant.id) {
                    continue;
                }
                remove_ids.insert(variant.id);
                remaining -= variant.size;
            }
        }

        let mut removed = 0i64;
        let mut freed_bytes = 0i64;
        for variant in &variants {
            if !remove_ids.contains(&variant.id) {
                continue;
            }
            if !is_safe_variant_name(&variant.path) {
                continue;
            }
            let file = transcode_dir.join(&variant.path);
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    tracing::warn!(path = %file.display(), "cache GC could not remove file: {error}");
                    continue;
                }
            }
            self.db.with_write(|connection| {
                connection.execute("DELETE FROM media_variants WHERE id = ?1", [variant.id])?;
                Ok(())
            })?;
            removed += 1;
            freed_bytes += variant.size;
        }

        Ok(CacheGcReport {
            removed,
            freed_bytes,
            kept: variants.len() as i64 - removed,
            remaining_bytes: total - freed_bytes,
        })
    }

    /// Media rows that still need metadata or a thumbnail for a source.
    pub fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id FROM media
                 WHERE source_id = ?1
                   AND (video_codec IS NULL OR width IS NULL OR thumbnail_path IS NULL)
                 ORDER BY id ASC",
            )?;
            let rows = statement.query_map([source_id], |row| row.get(0))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row?);
            }
            Ok(ids)
        })
    }

    pub fn list_scan_runs(&self, limit: i64) -> Result<Vec<ScanRun>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, source_id, source_uri, started_at, finished_at, status,
                        discovered, added, updated, unchanged, removed, failed
                 FROM scan_runs
                 ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.clamp(1, 200)], |row| {
                Ok(ScanRun {
                    id: row.get(0)?,
                    source_id: row.get(1)?,
                    source_uri: row.get(2)?,
                    started_at: row.get(3)?,
                    finished_at: row.get(4)?,
                    status: row.get(5)?,
                    discovered: row.get(6)?,
                    added: row.get(7)?,
                    updated: row.get(8)?,
                    unchanged: row.get(9)?,
                    removed: row.get(10)?,
                    failed: row.get(11)?,
                })
            })?;
            let mut runs = Vec::new();
            for row in rows {
                runs.push(row?);
            }
            Ok(runs)
        })
    }

    pub fn list_scan_issues(&self, limit: i64) -> Result<Vec<ScanIssue>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, run_id, source_id, path, message, created_at
                 FROM scan_issues ORDER BY id DESC LIMIT ?1",
            )?;
            let rows = statement.query_map([limit.clamp(1, 200)], |row| {
                Ok(ScanIssue {
                    id: row.get(0)?,
                    run_id: row.get(1)?,
                    source_id: row.get(2)?,
                    path: row.get(3)?,
                    message: row.get(4)?,
                    created_at: row.get(5)?,
                })
            })?;
            let mut issues = Vec::new();
            for row in rows {
                issues.push(row?);
            }
            Ok(issues)
        })
    }

    pub fn get_media(&self, id: i64) -> Result<Option<Media>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, uid, source_id, uri, canonical_path, filename, title,
                            duration, width, height, file_size, modified_at, video_codec,
                            audio_codec, bitrate, thumbnail_path, missing_at, created_at,
                            updated_at, series_key, series_title, episode
                     FROM media WHERE id = ?1",
                    [id],
                    row_to_media,
                )
                .optional()?)
        })
    }

    /// Look a media row up by its public uid.
    ///
    /// The HLS routes are uid-based (`/hls/<uid>/index.m3u8`) and need the id to
    /// keep the playback session alive.
    pub fn get_media_by_uid(&self, uid: &str) -> Result<Option<Media>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, uid, source_id, uri, canonical_path, filename, title,
                            duration, width, height, file_size, modified_at, video_codec,
                            audio_codec, bitrate, thumbnail_path, missing_at, created_at,
                            updated_at, series_key, series_title, episode
                     FROM media WHERE uid = ?1",
                    [uid],
                    row_to_media,
                )
                .optional()?)
        })
    }

    /// Replace the embedded tracks of one media item from a fresh probe.
    ///
    /// A re-probe is authoritative: the old rows are deleted first, so a track
    /// that no longer exists cannot linger in the player's menu. Returns how
    /// many tracks were written.
    pub fn replace_probe_tracks(&self, media_id: i64, probe: &ProbeResult) -> Result<usize> {
        self.db.with_write(|connection| {
            let transaction = connection.transaction()?;
            let written = Self::replace_probe_tracks_in(&transaction, media_id, probe)?;
            transaction.commit()?;
            Ok(written)
        })
    }

    fn replace_probe_tracks_in(
        transaction: &rusqlite::Transaction<'_>,
        media_id: i64,
        probe: &ProbeResult,
    ) -> Result<usize> {
        let now = now_secs();
        let tracks: Vec<&localreel_kernel::media_ops::ProbeStream> = probe
            .streams
            .iter()
            .filter(|stream| stream.codec_type == "audio")
            .collect();
        // The container's `default` disposition wins; without one, the first
        // audio track is what a player would pick anyway.
        let marked_default = tracks.iter().any(|stream| stream.is_default);
        let fallback_default = if marked_default {
            None
        } else {
            tracks.first().map(|stream| stream.index)
        };

        transaction.execute(
            "DELETE FROM media_tracks WHERE media_id = ?1 AND source = 'embedded'",
            [media_id],
        )?;
        let mut written = 0usize;
        for stream in &tracks {
            let is_default = stream.is_default || Some(stream.index) == fallback_default;
            transaction.execute(
                "INSERT OR IGNORE INTO media_tracks (
                         media_id, kind, source, stream_index, path, format, language,
                         title, channels, is_default, is_forced, created_at
                     ) VALUES (?1, 'audio', 'embedded', ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    media_id,
                    stream.index,
                    stream.codec_name,
                    stream.language.as_deref().and_then(normalize_language),
                    stream.title,
                    stream.channels.map(i64::from),
                    i64::from(is_default),
                    i64::from(stream.is_forced),
                    now,
                ],
            )?;
            written += 1;
        }
        Ok(written)
    }

    /// Tracks of one media item, video streams excluded.
    ///
    /// Ordered by stream index so the menu follows the file.
    pub fn list_tracks(&self, media_id: i64) -> Result<Vec<Track>> {
        self.db.with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, media_id, kind, source, stream_index, path, format, language,
                        title, channels, is_default, is_forced
                 FROM media_tracks
                 WHERE media_id = ?1
                 ORDER BY kind, COALESCE(stream_index, 2147483647), id",
            )?;
            let rows = statement.query_map([media_id], row_to_track)?;
            let mut tracks = Vec::new();
            for row in rows {
                tracks.push(row?);
            }
            Ok(tracks)
        })
    }

    pub fn get_track(&self, media_id: i64, track_id: i64) -> Result<Option<Track>> {
        self.db.with_read(|connection| {
            Ok(connection
                .query_row(
                    "SELECT id, media_id, kind, source, stream_index, path, format, language,
                            title, channels, is_default, is_forced
                     FROM media_tracks WHERE id = ?1 AND media_id = ?2",
                    params![track_id, media_id],
                    row_to_track,
                )
                .optional()?)
        })
    }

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
        candidate: &crate::metadata::MetadataCandidate,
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
    pub fn poster_paths(&self, ids: &[i64]) -> Result<HashMap<i64, String>> {
        let mut posters = HashMap::new();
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

    /// The series grouping the scan derived for one item.
    ///
    /// Kept out of [`Media`] because it is display metadata, not a property of
    /// the file, but the metadata matcher needs the show's name.
    pub fn series_info(&self, media_id: i64) -> Result<(Option<String>, Option<String>)> {
        self.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT series_key, series_title FROM media WHERE id = ?1",
                [media_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }

    /// Media ids a metadata match should cover, optionally limited to one source.
    pub fn media_ids(&self, source_id: Option<i64>) -> Result<Vec<i64>> {
        self.db.with_read(|connection| {
            let mut ids = Vec::new();
            match source_id {
                Some(source_id) => {
                    let mut statement = connection
                        .prepare("SELECT id FROM media WHERE source_id = ?1 ORDER BY id")?;
                    for row in statement.query_map([source_id], |row| row.get(0))? {
                        ids.push(row?);
                    }
                }
                None => {
                    let mut statement = connection.prepare("SELECT id FROM media ORDER BY id")?;
                    for row in statement.query_map([], |row| row.get(0))? {
                        ids.push(row?);
                    }
                }
            }
            Ok(ids)
        })
    }

    pub fn get_state(&self, user_id: i64, media_id: i64) -> Result<MediaState> {
        self.db.with_read(|connection| {
            let state = connection
                .query_row(
                    "SELECT media_id, liked, favorite, position, duration, updated_at
                     FROM media_state WHERE media_id = ?1 AND user_id = ?2",
                    params![media_id, user_id],
                    |row| {
                        Ok(MediaState {
                            user_id,
                            media_id: row.get(0)?,
                            liked: row.get::<_, i64>(1)? != 0,
                            favorite: row.get::<_, i64>(2)? != 0,
                            position: row.get(3)?,
                            duration: row.get(4)?,
                            updated_at: row.get(5)?,
                        })
                    },
                )
                .optional()?;
            Ok(state.unwrap_or(MediaState {
                user_id,
                media_id,
                liked: false,
                favorite: false,
                position: 0.0,
                duration: 0.0,
                updated_at: 0,
            }))
        })
    }

    /// Upsert the full state object for the state's own user. Callers merge
    /// partial patches before calling this; doing the merge in one writer
    /// transaction avoids the lost-update race in the previous implementation.
    pub fn save_state(&self, state: &MediaState) -> Result<MediaState> {
        let now = now_secs();
        self.db.with_write(|connection| {
            connection.execute(
                "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(media_id, user_id) DO UPDATE SET
                     liked = excluded.liked,
                     favorite = excluded.favorite,
                     position = excluded.position,
                     duration = excluded.duration,
                     updated_at = excluded.updated_at",
                params![
                    state.media_id,
                    state.user_id,
                    state.liked as i64,
                    state.favorite as i64,
                    state.position,
                    state.duration,
                    now
                ],
            )?;
            let mut saved = state.clone();
            saved.updated_at = now;
            Ok(saved)
        })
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
        fn check(value: Option<f64>, name: &str) -> Result<()> {
            if let Some(value) = value {
                if !value.is_finite() || value < 0.0 {
                    return Err(KernelError::InvalidInput(format!(
                        "{name} must be finite and non-negative"
                    )));
                }
            }
            Ok(())
        }
        check(position, "position")?;
        check(duration, "duration")?;

        let now = now_secs();
        self.db.with_write(|connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing = transaction
                .query_row(
                    "SELECT liked, favorite, position, duration
                     FROM media_state WHERE media_id = ?1 AND user_id = ?2",
                    params![media_id, user_id],
                    |row| {
                        Ok((
                            row.get::<_, i64>(0)? != 0,
                            row.get::<_, i64>(1)? != 0,
                            row.get::<_, f64>(2)?,
                            row.get::<_, f64>(3)?,
                        ))
                    },
                )
                .optional()?;
            let (mut liked_value, mut favorite_value, mut position_value, mut duration_value) =
                existing.unwrap_or((false, false, 0.0, 0.0));
            if let Some(value) = liked {
                liked_value = value;
            }
            if let Some(value) = favorite {
                favorite_value = value;
            }
            if let Some(value) = position {
                position_value = value;
            }
            if let Some(value) = duration {
                duration_value = value;
            }
            if duration_value > 0.0 && position_value > duration_value + 30.0 {
                return Err(KernelError::InvalidInput(
                    "position exceeds duration".to_string(),
                ));
            }
            transaction.execute(
                "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(media_id, user_id) DO UPDATE SET
                     liked = excluded.liked,
                     favorite = excluded.favorite,
                     position = excluded.position,
                     duration = excluded.duration,
                     updated_at = excluded.updated_at",
                params![
                    media_id,
                    user_id,
                    liked_value as i64,
                    favorite_value as i64,
                    position_value,
                    duration_value,
                    now
                ],
            )?;
            transaction.commit()?;
            Ok(MediaState {
                user_id,
                media_id,
                liked: liked_value,
                favorite: favorite_value,
                position: position_value,
                duration: duration_value,
                updated_at: now,
            })
        })
    }

    pub fn media_count(&self) -> Result<i64> {
        self.db.with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?)
        })
    }

    /// The share module lives next door and needs the connection, not the
    /// storage registry.
    pub(crate) fn database(&self) -> &Database {
        &self.db
    }
}

fn row_to_source(row: &Row<'_>) -> rusqlite::Result<Source> {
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

fn row_to_metadata(row: &Row<'_>) -> rusqlite::Result<MediaMetadata> {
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

fn row_to_track(row: &Row<'_>) -> rusqlite::Result<Track> {
    Ok(Track {
        id: row.get(0)?,
        media_id: row.get(1)?,
        kind: row.get(2)?,
        source: row.get(3)?,
        stream_index: row.get(4)?,
        path: row.get(5)?,
        format: row.get(6)?,
        language: row.get(7)?,
        title: row.get(8)?,
        channels: row.get(9)?,
        is_default: row.get::<_, i64>(10)? != 0,
        is_forced: row.get::<_, i64>(11)? != 0,
    })
}

fn row_to_media(row: &Row<'_>) -> rusqlite::Result<Media> {
    let series_key: Option<String> = row.get(19)?;
    let series_id = series_key.as_deref().map(series_id);
    Ok(Media {
        id: row.get(0)?,
        uid: row.get(1)?,
        source_id: row.get(2)?,
        uri: row.get(3)?,
        canonical_path: row.get(4)?,
        filename: row.get(5)?,
        title: row.get(6)?,
        duration: row.get(7)?,
        width: row.get(8)?,
        height: row.get(9)?,
        file_size: row.get(10)?,
        modified_at: row.get(11)?,
        video_codec: row.get(12)?,
        audio_codec: row.get(13)?,
        bitrate: row.get(14)?,
        thumbnail_path: row.get(15)?,
        missing_at: row.get(16)?,
        created_at: row.get(17)?,
        updated_at: row.get(18)?,
        series_key,
        series_title: row.get(20)?,
        episode: row.get(21)?,
        series_id,
    })
}

/// One episode row as seen by the series grouping.
struct SeriesEpisode {
    key: String,
    series_title: Option<String>,
    episode: Option<i64>,
    media_id: i64,
    media_duration: Option<f64>,
    thumbnail_path: Option<String>,
    media_updated_at: i64,
    position: Option<f64>,
    state_duration: Option<f64>,
    state_updated_at: Option<i64>,
}

/// Group one account's episode rows into show summaries.
fn group_series(episodes: Vec<SeriesEpisode>) -> Vec<SeriesSummary> {
    let mut groups: HashMap<String, Vec<SeriesEpisode>> = HashMap::new();
    for episode in episodes {
        groups.entry(episode.key.clone()).or_default().push(episode);
    }
    let mut summaries: Vec<SeriesSummary> = groups
        .into_iter()
        .map(|(key, mut episodes)| build_series_summary(&key, &mut episodes))
        .collect();
    // Newest activity first, then title; the key only breaks exact ties so the
    // order stays stable across calls.
    summaries.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.key.cmp(&right.key))
    });
    summaries
}

fn build_series_summary(key: &str, episodes: &mut [SeriesEpisode]) -> SeriesSummary {
    debug_assert!(!episodes.is_empty(), "a series group is never empty");
    // `episode IS NULL` sorts first in SQLite, which would put specials before
    // the show, so order explicitly: numbered episodes ascending, then
    // specials/movies by id.
    episodes.sort_by_key(|episode| {
        (
            episode.episode.is_none(),
            episode.episode.unwrap_or(0),
            episode.media_id,
        )
    });
    let title = episodes
        .iter()
        .find_map(|episode| {
            episode
                .series_title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
        })
        .map(str::to_string)
        .unwrap_or_else(|| series_title_from_key(key));
    let watched_count = episodes
        .iter()
        .filter(|episode| {
            let Some(position) = episode.position else {
                return false;
            };
            let duration = episode.state_duration.unwrap_or(0.0);
            position > 0.0 && (duration <= 0.0 || position / duration >= 0.95)
        })
        .count() as i64;
    // The most recently touched episode; the episode number only breaks a tie
    // between two states written in the same second.
    let latest_state = episodes
        .iter()
        .filter_map(|episode| {
            episode
                .state_updated_at
                .map(|updated_at| (updated_at, episode))
        })
        .min_by_key(|(updated_at, episode)| {
            (
                std::cmp::Reverse(*updated_at),
                episode.episode.is_none(),
                episode.episode.unwrap_or(0),
                episode.media_id,
            )
        });
    let (last_media_id, last_position, last_duration) = match latest_state {
        Some((_, episode)) => (
            episode.media_id,
            episode.position.unwrap_or(0.0),
            episode.state_duration.unwrap_or(0.0),
        ),
        None => {
            // Nothing watched yet: point at the first episode with the media
            // row's duration so the client can render a progress bar.
            let first = &episodes[0];
            (first.media_id, 0.0, first.media_duration.unwrap_or(0.0))
        }
    };
    let poster = episodes
        .iter()
        .find(|episode| {
            episode
                .thumbnail_path
                .as_deref()
                .is_some_and(|path| !path.is_empty())
        })
        .unwrap_or(&episodes[0]);
    SeriesSummary {
        id: series_id(key),
        key: key.to_string(),
        title,
        episode_count: episodes.len() as i64,
        watched_count,
        last_media_id,
        last_position,
        last_duration,
        poster_media_id: poster.media_id,
        thumbnail_path: poster.thumbnail_path.clone(),
        updated_at: episodes
            .iter()
            .map(|episode| episode.media_updated_at)
            .max()
            .unwrap_or(0),
    }
}

/// Fallback title: the last segment of the normalized directory key.
fn series_title_from_key(key: &str) -> String {
    key.rsplit(['/', '\\'])
        .next()
        .unwrap_or(key)
        .trim()
        .to_string()
}

fn is_safe_variant_name(name: &str) -> bool {
    let path = Path::new(name);
    path.components().count() == 1 && path.file_name().is_some()
}

/// One row considered for the feed, before ranking.
#[derive(Debug, Clone)]
struct FeedCandidate {
    id: i64,
    title: Option<String>,
    filename: String,
    series_key: Option<String>,
    series_title: Option<String>,
    episode: Option<i64>,
    width: Option<i32>,
    height: Option<i32>,
    video_codec: Option<String>,
    audio_codec: Option<String>,
    duration: f64,
    position: f64,
    state_updated_at: i64,
    favorite: bool,
    liked: bool,
    created_at: i64,
    thumbnail_path: Option<String>,
}

impl FeedCandidate {
    fn finished(&self) -> bool {
        self.position > 0.0 && self.duration > 0.0 && self.position >= self.duration - 15.0
    }
}

/// Rank candidates and keep at most `limit` items.
///
/// Order: continue-watching (most recently resumed first), then unwatched
/// episodes grouped by series (newest series first, episodes ascending), then
/// unwatched single items (newest first), then finished items.
/// One folder of the library, as the person filed it.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryFolder {
    /// Directory path below the source root, with `/` separators.
    pub path: String,
    pub count: i64,
    pub duration: f64,
}

/// A path with `/` separators and without Windows' verbatim prefix, so a
/// `file:///` source URI and a media row's plain path compare the same way.
fn slashed(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/")
}

/// The directory a file sits in, relative to its source root.
///
/// Files directly in the root all land in `""`, which the UI shows as the name
/// of the source itself rather than as a blank row.
fn folder_of(root: &str, path: &str) -> String {
    let root = slashed(root);
    let root = root.trim_end_matches('/');
    let path = slashed(path);
    let relative = path
        .strip_prefix(root)
        .unwrap_or(&path)
        .trim_start_matches('/');
    match relative.rfind('/') {
        Some(index) => relative[..index].to_string(),
        None => String::new(),
    }
}

/// The folder key for a file in the source at `root_uri`.
///
/// Sources are stored as `file:///…` URIs while `media.canonical_path` keeps the
/// plain path, so both sides go through [`slashed`] first. A source that is not
/// local has no directory structure we can see, so its files all sit in the
/// root key rather than being left out of the folders and the counts.
fn folder_key(root_uri: &str, path: &str) -> String {
    match MediaUri::parse(root_uri) {
        Ok(MediaUri::Local(root)) => {
            folder_of(&normalize_local_path(&root).to_string_lossy(), path)
        }
        _ => String::new(),
    }
}
fn rank_feed(candidates: Vec<FeedCandidate>, limit: usize, offset: usize) -> (Vec<FeedItem>, i64) {
    use std::cmp::Ordering;

    let total = candidates.len() as i64;

    // Next episode per series, for autoplay.
    let mut series_episodes: HashMap<&str, Vec<(i64, i64)>> = HashMap::new();
    for candidate in &candidates {
        if let (Some(key), Some(episode)) = (candidate.series_key.as_deref(), candidate.episode) {
            series_episodes
                .entry(key)
                .or_default()
                .push((episode, candidate.id));
        }
    }
    for episodes in series_episodes.values_mut() {
        episodes.sort_unstable();
    }
    let mut next_by_id: HashMap<i64, i64> = HashMap::new();
    for episodes in series_episodes.values() {
        for window in episodes.windows(2) {
            next_by_id.insert(window[0].1, window[1].1);
        }
    }

    let mut ordered: Vec<&FeedCandidate> = Vec::with_capacity(candidates.len());
    let mut seen: HashSet<i64> = HashSet::new();
    fn push<'a>(
        ordered: &mut Vec<&'a FeedCandidate>,
        seen: &mut HashSet<i64>,
        candidate: &'a FeedCandidate,
    ) {
        if seen.insert(candidate.id) {
            ordered.push(candidate);
        }
    }

    let mut resume: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.position > 0.0 && !candidate.finished())
        .collect();
    resume.sort_by(|left, right| {
        right
            .state_updated_at
            .cmp(&left.state_updated_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in resume {
        push(&mut ordered, &mut seen, candidate);
    }

    let mut groups: HashMap<&str, Vec<&FeedCandidate>> = HashMap::new();
    for candidate in &candidates {
        if candidate.position > 0.0 {
            continue;
        }
        if let Some(key) = candidate.series_key.as_deref() {
            groups.entry(key).or_default().push(candidate);
        }
    }
    let mut groups: Vec<(&str, Vec<&FeedCandidate>)> = groups.into_iter().collect();
    groups.sort_by(|left, right| {
        let newest = |episodes: &[&FeedCandidate]| {
            episodes
                .iter()
                .map(|candidate| candidate.created_at)
                .max()
                .unwrap_or(0)
        };
        newest(&right.1)
            .cmp(&newest(&left.1))
            .then_with(|| left.0.cmp(right.0))
    });
    for (_, mut episodes) in groups {
        episodes.sort_by(|left, right| match (left.episode, right.episode) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => left.filename.cmp(&right.filename),
        });
        for candidate in episodes {
            push(&mut ordered, &mut seen, candidate);
        }
    }

    let mut singles: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.position <= 0.0 && candidate.series_key.is_none())
        .collect();
    singles.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in singles {
        push(&mut ordered, &mut seen, candidate);
    }

    let mut finished: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.finished())
        .collect();
    finished.sort_by(|left, right| {
        right
            .state_updated_at
            .cmp(&left.state_updated_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in finished {
        push(&mut ordered, &mut seen, candidate);
    }

    let items = ordered
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|candidate| FeedItem {
            id: candidate.id,
            title: candidate.title.clone(),
            filename: candidate.filename.clone(),
            series_key: candidate.series_key.clone(),
            series_title: candidate.series_title.clone(),
            episode: candidate.episode,
            width: candidate.width,
            height: candidate.height,
            duration: candidate.duration,
            position: candidate.position,
            finished: candidate.finished(),
            favorite: candidate.favorite,
            liked: candidate.liked,
            playback: crate::playback::playback_mode(
                candidate.video_codec.as_deref(),
                candidate.audio_codec.as_deref(),
                &candidate.filename,
            )
            .as_str()
            .to_string(),
            next_id: next_by_id.get(&candidate.id).copied(),
            created_at: candidate.created_at,
            thumbnail_path: candidate.thumbnail_path.clone(),
        })
        .collect();
    (items, total)
}

fn directory_size(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        if let Ok(metadata) = entry.metadata() {
            if metadata.is_dir() {
                total = total.saturating_add(directory_size(&entry.path()));
            } else {
                total = total.saturating_add(metadata.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use localreel_kernel::migrations;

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

    /// A file that exists but cannot be read is not a movie, and the library
    /// must not pretend otherwise.
    #[test]
    fn an_unreadable_file_is_marked_missing_instead_of_listed_as_playable() {
        let (dir, service) = setup();
        let source_dir = dir.path().join("videos");
        std::fs::create_dir_all(&source_dir).unwrap();
        let source = service.add_source(source_dir.to_str().unwrap()).unwrap();
        let media_id = insert_media(&service, source.id, "not-really-a-video");

        let before = service.get_media(media_id).unwrap().unwrap();
        assert!(before.missing_at.is_none());

        assert!(service.mark_unreadable(media_id).unwrap());
        let after = service.get_media(media_id).unwrap().unwrap();
        assert!(
            after.missing_at.is_some(),
            "an unreadable file stays usable"
        );

        // The job may run more than once for one row; a second failure must not
        // keep rewriting the timestamp.
        assert!(!service.mark_unreadable(media_id).unwrap());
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
