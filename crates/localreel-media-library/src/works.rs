//! Works: what the library contains, grouped the way people watch it.
//!
//! A work is one folder of episodes or one standalone file. The identity is the
//! derived series key (stable across rescans) or `media:<id>` for a file that
//! shares no folder with anything. Nothing here renames or moves a file.
//!
//! `discovery_page` returns a deterministic permutation of the visible works for
//! a seed, so a phone can page through the whole library with an offset cursor
//! and get the same order twice. The seed is the session: a new one is a new
//! order, and the order never changes underneath a paginating client.
//!
//! Moved verbatim from `localreel-media/src/works.rs` in 18b; the legacy path
//! `localreel_media::WorksService` / `works` re-exports this module. The
//! `media_state` join fragment goes through [`crate::state_read`].

use localreel_db::Database;
use localreel_foundation::error::Result;
use localreel_media_contract::v1::Media;
use serde::{Deserialize, Serialize};

use crate::series::series_id;

/// One work, with the media the player should open.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Work {
    pub work_id: String,
    /// The episode to continue: the one last watched, else episode 1.
    pub media_id: i64,
    pub title: Option<String>,
    pub filename: String,
    pub series_key: Option<String>,
    pub series_title: Option<String>,
    pub series_id: Option<String>,
    pub episode: Option<i64>,
    pub episode_count: i64,
    pub thumbnail_path: Option<String>,
    pub duration: f64,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub position: f64,
    pub finished: bool,
    /// Episodes of this work that are missing on disk.
    pub missing_count: i64,
}

#[derive(Debug, Clone)]
pub struct DiscoveryQuery {
    pub user_id: i64,
    pub seed: u64,
    pub offset: i64,
    pub limit: i64,
    /// Absent means the whole library; an empty string means the source root.
    pub folder: Option<String>,
}

#[derive(Clone)]
pub struct WorksService {
    db: Database,
}

type Cursor = (i64, i64);
type ContinuePage = (Vec<Work>, Option<Cursor>);

impl WorksService {
    pub fn new(db: Database) -> Self {
        Self { db }
    }

    /// Every work the account can see, newest activity first.
    pub fn list_works(&self, user_id: i64, folder: Option<&str>) -> Result<Vec<Work>> {
        let rows = self.rows(user_id, folder)?;
        let mut works: Vec<Work> = rows.into_iter().map(|row| row.into_work()).collect();
        works.sort_by(|a, b| {
            b.position
                .partial_cmp(&a.position)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.media_id.cmp(&a.media_id))
        });
        Ok(works)
    }

    /// A deterministic page of works for one seed.
    ///
    /// The whole visible set is ordered by a hash of `seed` and the work key, so
    /// page N+1 is computed from the same ordering page N used. The response also
    /// says whether anything follows, which is what lets the phone stop asking.
    pub fn discovery_page(&self, query: DiscoveryQuery) -> Result<(Vec<Work>, bool)> {
        self.discover(query, true, true)
    }

    pub fn discover(
        &self,
        query: DiscoveryQuery,
        grouped: bool,
        shuffle: bool,
    ) -> Result<(Vec<Work>, bool)> {
        let mut works: Vec<Work> = self
            .query_rows(query.user_id, query.folder.as_deref(), None, grouped)?
            .into_iter()
            .map(|row| row.into_work())
            .collect();
        if shuffle {
            works.sort_by_cached_key(|work| seeded_key(query.seed, &work.work_id));
        } else {
            works.sort_by(|a, b| a.work_id.cmp(&b.work_id));
        }
        let offset = query.offset.max(0) as usize;
        let limit = query.limit.clamp(1, 60) as usize;
        let page: Vec<Work> = works.iter().skip(offset).take(limit).cloned().collect();
        let more = offset + page.len() < works.len();
        Ok((page, more))
    }

    /// The episodes of one work, in episode order.
    ///
    /// The work id is the series key, or `media:<id>` for a standalone file, so
    /// no separate table has to be kept in sync with the scanner.
    pub fn episodes(&self, work_id: &str) -> Result<Vec<Media>> {
        let standalone = work_id
            .strip_prefix("media:")
            .and_then(|id| id.parse::<i64>().ok());
        self.db.with_read(|conn| {
            let (sql, value): (&str, Box<dyn rusqlite::ToSql>) = match standalone {
                Some(id) => (
                    "SELECT id, uid, source_id, uri, canonical_path, filename, title, duration, width, height,
                            file_size, modified_at, video_codec, audio_codec, bitrate, thumbnail_path,
                            missing_at, created_at, updated_at, series_key, series_title, episode
                     FROM media WHERE id = ?1",
                    Box::new(id),
                ),
                None => (
                    "SELECT id, uid, source_id, uri, canonical_path, filename, title, duration, width, height,
                            file_size, modified_at, video_codec, audio_codec, bitrate, thumbnail_path,
                            missing_at, created_at, updated_at, series_key, series_title, episode
                     FROM media WHERE series_key = ?1 AND missing_at IS NULL
                     ORDER BY (episode IS NULL), episode ASC, filename ASC, id ASC",
                    Box::new(work_id.to_string()),
                ),
            };
            let mut statement = conn.prepare(sql)?;
            let mut rows = statement.query([value.as_ref()])?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(Media {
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
                    series_key: row.get(19)?,
                    series_title: row.get(20)?,
                    episode: row.get(21)?,
                    series_id: None,
                });
            }
            Ok(out)
        })
    }

    fn rows(&self, user_id: i64, folder: Option<&str>) -> Result<Vec<WorkRow>> {
        self.query_rows(user_id, folder, None, true)
    }

    /// Keyset pagination keeps the next page stable as already seen items move to the top.
    pub fn continue_page(
        &self,
        user_id: i64,
        folder: Option<&str>,
        before: Option<(i64, i64)>,
        limit: i64,
    ) -> Result<ContinuePage> {
        self.continue_scoped(user_id, folder, before, limit, true)
    }

    pub fn continue_scoped(
        &self,
        user_id: i64,
        folder: Option<&str>,
        before: Option<Cursor>,
        limit: i64,
        grouped: bool,
    ) -> Result<ContinuePage> {
        let limit = limit.clamp(1, 60);
        let mut rows = self.query_rows(user_id, folder, Some((before, limit + 1)), grouped)?;
        let more = rows.len() > limit as usize;
        rows.truncate(limit as usize);
        let cursor = rows
            .last()
            .filter(|_| more)
            .map(|row| (row.updated, row.media_id));
        Ok((rows.into_iter().map(WorkRow::into_work).collect(), cursor))
    }

    fn query_rows(
        &self,
        user_id: i64,
        folder: Option<&str>,
        page: Option<(Option<Cursor>, i64)>,
        grouped: bool,
    ) -> Result<Vec<WorkRow>> {
        let state_join = crate::state_read::state_left_join("s", "?1");
        self.db.with_read(|conn| {
            // One row per work: the episode to continue, the episode count, and
            // how many siblings are missing. `ROW_NUMBER` picks the
            // representative without loading every episode into the process.
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(user_id), Box::new(grouped)];
            let mut sql = format!(
                "WITH visible AS (
                    SELECT m.id, m.title, m.filename, m.series_key, m.series_title, m.episode,
                           m.thumbnail_path, m.duration, m.width, m.height, m.missing_at,
                           -- A file sitting directly in the source root has the
                           -- root as its parent directory, but it is not a show:
                           -- it is one loose file, so it keeps its own work id.
                           CASE
                               WHEN NOT ?2 OR m.series_key IS NULL OR m.series_key = '' THEN 'media:' || m.id
                               WHEN lower(m.series_key) = replace(replace(lower(src.uri), 'file:///', ''), '\\', '/') THEN 'media:' || m.id
                               ELSE m.series_key
                           END AS work_key,
                           COALESCE(s.position, 0) AS position,
                           COALESCE(s.updated_at, 0) AS state_updated,
                           COALESCE(s.duration, 0) AS state_duration,
                           (COALESCE(s.duration, m.duration, 0) > 0 AND COALESCE(s.position, 0) >= COALESCE(s.duration, m.duration, 0) * 0.92) AS finished
                    FROM media m
                    {state_join}
                    LEFT JOIN sources src ON src.id = m.source_id
                    WHERE m.missing_at IS NULL"
            );
            if let Some(folder) = folder {
                // The filter is a path prefix, so a nested folder still names one
                // subtree. It is applied before grouping: a work is one folder,
                // never half of one.
                // Two forms are accepted:
                //  * an absolute prefix of the canonical path (the original
                //    behaviour, kept for callers that already know the root), and
                //  * a folder key relative to the source root, which is what
                //    /library/folders returns. Comparing the absolute path
                //    against that key never matched, so a folder chosen in the
                //    app showed an empty list.
                let raw = folder.replace('\\', "/");
                let relative = raw.trim_matches('/').to_lowercase();
                let root = "replace(replace(lower(src.uri), 'file:///', ''), char(92), '/')";
                // canonical_path keeps the platform separators (backslashes on a
                // Windows library); both sides are compared with forward slashes.
                let path = "replace(lower(m.canonical_path), char(92), '/')";
                if relative.is_empty() {
                    // The empty string is the source root: works whose files sit
                    // directly in it, not every work in the library.
                    sql.push_str(&format!(
                        " AND ({path} LIKE ({root} || '/%')
                          AND instr(substr({path}, length({root}) + 2), '/') = 0)"
                    ));
                } else {
                    values.push(Box::new(format!("{raw}%")));
                    let absolute_index = values.len();
                    values.push(Box::new(relative));
                    let relative_index = values.len();
                    sql.push_str(&format!(
                        " AND (m.canonical_path LIKE ?{absolute_index}
                          OR {path} LIKE ({root} || '/' || ?{relative_index} || '/%'))"
                    ));
                }
            }
            sql.push_str(
                " ),
                 ranked AS (
                    SELECT *, ROW_NUMBER() OVER (
                        PARTITION BY work_key
                         ORDER BY state_updated DESC, (position > 0 AND finished = 0) DESC,
                                  (episode IS NULL), episode ASC, id ASC
                    ) AS rank,
                    COUNT(*) OVER (PARTITION BY work_key) AS episode_count,
                    SUM(CASE WHEN missing_at IS NOT NULL THEN 1 ELSE 0 END) OVER (PARTITION BY work_key) AS missing_count
                    FROM visible
                 )
                 SELECT work_key, id, title, filename, series_key, series_title, episode,
                        episode_count, missing_count, thumbnail_path, duration, width, height,
                        position, finished, state_updated
                 FROM ranked WHERE rank = 1",
            );
            if let Some((before, limit)) = page {
                sql.push_str(" AND position > 0 AND finished = 0");
                if let Some((updated, id)) = before {
                    sql.push_str(" AND (state_updated, id) < (?, ?)");
                    values.push(Box::new(updated));
                    values.push(Box::new(id));
                }
                sql.push_str(" ORDER BY state_updated DESC, id DESC LIMIT ?");
                values.push(Box::new(limit));
            }
            let params: Vec<&dyn rusqlite::ToSql> =
                values.iter().map(|value| value.as_ref()).collect();
            let mut statement = conn.prepare(&sql)?;
            let mut rows = statement.query(params.as_slice())?;
            let mut out = Vec::new();
            while let Some(row) = rows.next()? {
                out.push(WorkRow {
                    updated: row.get(15)?,
                    work_key: row.get(0)?,
                    media_id: row.get(1)?,
                    title: row.get(2)?,
                    filename: row.get(3)?,
                    series_key: row.get(4)?,
                    series_title: row.get(5)?,
                    episode: row.get(6)?,
                    episode_count: row.get(7)?,
                    missing_count: row.get(8)?,
                    thumbnail_path: row.get(9)?,
                    duration: row.get::<_, Option<f64>>(10)?.unwrap_or(0.0),
                    width: row.get(11)?,
                    height: row.get(12)?,
                    position: row.get(13)?,
                    finished: row.get::<_, i64>(14)? != 0,
                });
            }
            Ok(out)
        })
    }
}

struct WorkRow {
    updated: i64,
    work_key: String,
    media_id: i64,
    title: Option<String>,
    filename: String,
    series_key: Option<String>,
    series_title: Option<String>,
    episode: Option<i64>,
    episode_count: i64,
    missing_count: i64,
    thumbnail_path: Option<String>,
    duration: f64,
    width: Option<i64>,
    height: Option<i64>,
    position: f64,
    finished: bool,
}

impl WorkRow {
    fn into_work(self) -> Work {
        // A standalone file is not a one-episode show: it keeps no series key
        // and no series id, so the player never offers an episode list for it.
        let standalone = self.work_key.starts_with("media:");
        let series_key = if standalone {
            None
        } else {
            self.series_key.clone()
        };
        let series = series_key.as_deref().map(series_id);
        Work {
            work_id: self.work_key,
            media_id: self.media_id,
            title: self.title,
            filename: self.filename,
            series_key,
            series_title: if standalone {
                None
            } else {
                self.series_title.clone()
            },
            series_id: series,
            episode: self.episode,
            episode_count: self.episode_count.max(1),
            thumbnail_path: self.thumbnail_path,
            duration: self.duration,
            width: self.width,
            height: self.height,
            position: self.position,
            finished: self.finished,
            missing_count: self.missing_count,
        }
    }
}

/// FNV-1a over the seed and the work key. Ordering only; not a security hash.
pub fn seeded_key(seed: u64, work_id: &str) -> u64 {
    const OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET;
    for byte in seed.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }
    for byte in work_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}
