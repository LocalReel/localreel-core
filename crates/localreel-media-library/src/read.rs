//! Read models over `media` (and the read-only `media_state` join).
//!
//! Moved from `localreel-media/src/service.rs` in 18b: library page with
//! filters/sorting/folders, series list/detail, ranked feed, folder summary
//! and single-row lookups. Algorithms, ordering and page limits are unchanged.
//! Every `media_state` access goes through [`crate::state_read`]; this module
//! never writes `media_state`, `media_variants` or `media_tracks`.

use std::collections::HashMap;

use localreel_foundation::error::{KernelError, Result};
use localreel_media_contract::v1::{FeedItem, Media, MediaFilter, SeriesSummary};
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, OptionalExtension, Row};

use crate::feed::{
    folder_key, group_series, rank_feed_with_strategy, FeedCandidate, LibraryFolder, SeriesEpisode,
};
use crate::library::{MediaLibrary, MediaPageQuery};
use crate::series::series_id;
use crate::state_read;

impl MediaLibrary {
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
        self.database().with_read(|connection| {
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
        self.database().with_read(|connection| {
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
            let from = format!("FROM media m {}", state_read::state_left_join("s", "?"));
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
                Some(_) => return Err(KernelError::InvalidInput("unsupported media sort".into())),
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
        self.database().with_read(|connection| {
            let state_join = state_read::state_left_join("s", "?1");
            let sql = format!(
                "SELECT m.series_key, m.series_title, m.episode, m.id, m.duration,
                        m.thumbnail_path, m.updated_at, s.position, s.duration, s.updated_at
                 FROM media m
                 {state_join}
                 WHERE m.series_key IS NOT NULL
                   AND m.source_id IN (SELECT id FROM sources WHERE archived_at IS NULL)"
            );
            let mut statement = connection.prepare(&sql)?;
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
        let episodes = self.database().with_read(|connection| {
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
        let strategy = self.playback_strategy();
        self.database().with_read(|connection| {
            let state_join = state_read::state_left_join("s", "?1");
            let sql = format!(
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
                 {state_join}
                 WHERE src.archived_at IS NULL
                   AND m.missing_at IS NULL"
            );
            let mut statement = connection.prepare(&sql)?;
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
            rank_feed_with_strategy(
                candidates,
                limit,
                offset.max(0) as usize,
                strategy.as_deref(),
            )
            .map_err(|error| KernelError::Media(error.to_string()))
        })
    }

    /// The library, grouped by the folder each file sits in.
    ///
    /// Returns `(folders sorted by count, total clips, total seconds)`.
    pub fn library_folders(&self, _user_id: i64) -> Result<(Vec<LibraryFolder>, i64, f64)> {
        self.database().with_read(|connection| {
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

    pub fn get_media(&self, id: i64) -> Result<Option<Media>> {
        self.database().with_read(|connection| {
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
        self.database().with_read(|connection| {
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

    /// Media rows that still need metadata or a thumbnail for a source.
    ///
    /// T02: a vanished file (`missing_at IS NOT NULL`) must not drive repeated
    /// probe work, so it is excluded here.
    pub fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
        self.database().with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id FROM media
                 WHERE source_id = ?1
                   AND missing_at IS NULL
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

    /// The series grouping the scan derived for one item.
    ///
    /// Kept out of [`Media`] because it is display metadata, not a property of
    /// the file, but the metadata matcher needs the show's name.
    pub fn series_info(&self, media_id: i64) -> Result<(Option<String>, Option<String>)> {
        self.database().with_read(|connection| {
            Ok(connection.query_row(
                "SELECT series_key, series_title FROM media WHERE id = ?1",
                [media_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
    }

    /// Media ids a metadata match should cover, optionally limited to one source.
    pub fn media_ids(&self, source_id: Option<i64>) -> Result<Vec<i64>> {
        self.database().with_read(|connection| {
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

    pub fn media_count(&self) -> Result<i64> {
        self.database().with_read(|connection| {
            Ok(connection.query_row("SELECT COUNT(*) FROM media", [], |row| row.get(0))?)
        })
    }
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
