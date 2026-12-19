//! Watch history: a log of what was actually played, not where playback stopped.
//!
//! Progress already lives in `media_state` and is the thing the player resumes
//! from. History is a different record: each entry is one viewing with its own
//! `event_id`, so a clip watched twice is two rows, and deleting a row cannot
//! move the progress bar. The two are deliberately not derived from each other.

use localreel_business_contract::BusinessEndpoint;
use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

/// One recorded viewing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchEvent {
    pub id: i64,
    pub event_id: String,
    pub media_id: i64,
    pub work_id: Option<String>,
    pub episode: Option<i64>,
    pub position: f64,
    pub duration: f64,
    pub watched_at: i64,
}

/// What the phone sends when a play actually produced a frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordInput {
    pub event_id: String,
    pub media_id: i64,
    pub work_id: Option<String>,
    pub episode: Option<i64>,
    pub position: f64,
    pub duration: f64,
    pub watched_at: i64,
}

/// One history row with the media facts a list needs, so the phone does not have
/// to join two responses itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    #[serde(flatten)]
    pub event: WatchEvent,
    pub title: Option<String>,
    pub filename: String,
    pub series_title: Option<String>,
    pub series_id: Option<String>,
    pub thumbnail_path: Option<String>,
    pub media_duration: f64,
    pub missing: bool,
    /// Whether the media is still reachable; a deleted file is marked, not
    /// silently dropped, so the person can tell why a row will not play.
    pub available: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryQuery {
    pub user_id: i64,
    pub from: Option<i64>,
    pub to: Option<i64>,
    pub query: Option<String>,
    /// `watched_at:id` of the last row of the previous page.
    pub cursor: Option<(i64, i64)>,
    pub limit: i64,
    pub ascending: bool,
}

#[derive(Clone)]
pub struct HistoryService {
    db: Database,
    remote: Option<BusinessEndpoint>,
}

impl HistoryService {
    pub fn new(db: Database) -> Self {
        Self { db, remote: None }
    }

    /// History calls go through an installed business service plugin.
    pub fn with_remote(db: Database, endpoint: BusinessEndpoint) -> Self {
        Self {
            db,
            remote: Some(endpoint),
        }
    }

    /// Record one viewing. The `event_id` makes a retry a no-op: the phone may
    /// resend after a network failure and must not create a second row.
    pub fn record(&self, user_id: i64, input: RecordInput) -> Result<WatchEvent> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("history.record", json!([user_id, input]));
        }
        if input.event_id.trim().is_empty() || input.event_id.len() > 64 {
            return Err(KernelError::InvalidInput(
                "event_id must be 1..=64 characters".into(),
            ));
        }
        if !input.position.is_finite() || !input.duration.is_finite() {
            return Err(KernelError::InvalidInput(
                "position and duration must be finite".into(),
            ));
        }
        if input.position < 0.0 || input.duration < 0.0 {
            return Err(KernelError::InvalidInput(
                "position and duration must not be negative".into(),
            ));
        }
        self.db.with_write(|conn| {
            if conn.query_row("SELECT EXISTS(SELECT 1 FROM watch_deletions WHERE user_id=?1 AND event_id=?2)",params![user_id,input.event_id], |row| row.get::<_, bool>(0))? {
                return Err(KernelError::InvalidInput("history event already removed".into()));
            }
            let exists: Option<i64> = conn
                .query_row(
                    "SELECT id FROM media WHERE id = ?1",
                    params![input.media_id],
                    |row| row.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(KernelError::InvalidInput(format!(
                    "media {} does not exist",
                    input.media_id
                )));
            }
            conn.execute(
                "INSERT INTO watch_events (user_id, event_id, media_id, work_id, episode, position, duration, watched_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                 ON CONFLICT(user_id, event_id) DO NOTHING",
                params![
                    user_id,
                    input.event_id,
                    input.media_id,
                    input.work_id,
                    input.episode,
                    input.position,
                    input.duration,
                    input.watched_at
                ],
            )?;
            let event = conn.query_row(
                "SELECT id, event_id, media_id, work_id, episode, position, duration, watched_at
                 FROM watch_events WHERE user_id = ?1 AND event_id = ?2",
                params![user_id, input.event_id],
                |row| {
                    Ok(WatchEvent {
                        id: row.get(0)?,
                        event_id: row.get(1)?,
                        media_id: row.get(2)?,
                        work_id: row.get(3)?,
                        episode: row.get(4)?,
                        position: row.get(5)?,
                        duration: row.get(6)?,
                        watched_at: row.get(7)?,
                    })
                },
            )?;
            Ok(event)
        })
    }

    /// One page of history, newest first unless `ascending` is set.
    ///
    /// Returns the page and whether more rows exist. The cursor is the last row
    /// of the page, so a new event arriving between pages cannot shift the
    /// window and duplicate or skip a row.
    pub fn list(&self, query: HistoryQuery) -> Result<(Vec<HistoryEntry>, bool)> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("history.list", json!([query]));
        }
        self.read_entries(query, 100)
    }

    fn read_entries(
        &self,
        query: HistoryQuery,
        max_rows: i64,
    ) -> Result<(Vec<HistoryEntry>, bool)> {
        let limit = query.limit.clamp(1, max_rows);
        let search = query
            .query
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(|text| format!("%{}%", text.replace('%', "\\%").replace('_', "\\_")));
        self.db.with_read(|conn| {
            let mut sql = String::from(
                "SELECT e.id, e.event_id, e.media_id, e.work_id, e.episode, e.position, e.duration, e.watched_at,
                        m.title, m.filename, m.series_title, m.series_key, m.thumbnail_path, m.duration, m.missing_at
                 FROM watch_events e JOIN media m ON m.id = e.media_id
                 WHERE e.user_id = ?1",
            );
            let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(query.user_id)];
            if let Some(from) = query.from {
                sql.push_str(" AND e.watched_at >= ?");
                values.push(Box::new(from));
            }
            if let Some(to) = query.to {
                sql.push_str(" AND e.watched_at < ?");
                values.push(Box::new(to));
            }
            if let Some(search) = &search {
                sql.push_str(" AND (m.title LIKE ? ESCAPE '\\' OR m.filename LIKE ? ESCAPE '\\' OR m.series_title LIKE ? ESCAPE '\\')");
                values.push(Box::new(search.clone()));
                values.push(Box::new(search.clone()));
                values.push(Box::new(search.clone()));
            }
            if let Some((watched_at, id)) = query.cursor {
                if query.ascending {
                    sql.push_str(" AND (e.watched_at > ? OR (e.watched_at = ? AND e.id > ?))");
                } else {
                    sql.push_str(" AND (e.watched_at < ? OR (e.watched_at = ? AND e.id < ?))");
                }
                values.push(Box::new(watched_at));
                values.push(Box::new(watched_at));
                values.push(Box::new(id));
            }
            sql.push_str(if query.ascending {
                " ORDER BY e.watched_at ASC, e.id ASC LIMIT ?"
            } else {
                " ORDER BY e.watched_at DESC, e.id DESC LIMIT ?"
            });
            values.push(Box::new(limit + 1));

            let mut statement = conn.prepare(&sql)?;
            let params: Vec<&dyn rusqlite::ToSql> = values.iter().map(|value| value.as_ref()).collect();
            let mut rows = statement.query(params.as_slice())?;
            let mut entries = Vec::new();
            while let Some(row) = rows.next()? {
                entries.push(HistoryEntry {
                    event: WatchEvent {
                        id: row.get(0)?,
                        event_id: row.get(1)?,
                        media_id: row.get(2)?,
                        work_id: row.get(3)?,
                        episode: row.get(4)?,
                        position: row.get(5)?,
                        duration: row.get(6)?,
                        watched_at: row.get(7)?,
                    },
                    title: row.get(8)?,
                    filename: row.get(9)?,
                    series_title: row.get(10)?,
                    series_id: row
                        .get::<_, Option<String>>(11)?
                        .map(|key| localreel_media_library::series::series_id(&key)),
                    thumbnail_path: row.get(12)?,
                    media_duration: row.get::<_, Option<f64>>(13)?.unwrap_or(0.0),
                    missing: row.get::<_, Option<i64>>(14)?.is_some(),
                    available: row.get::<_, Option<i64>>(14)?.is_none(),
                });
            }
            let more = entries.len() as i64 > limit;
            entries.truncate(limit as usize);
            Ok((entries, more))
        })
    }

    /// A bounded, fixed-order snapshot for "play this day back".
    pub fn replay(&self, user_id: i64, from: i64, to: i64) -> Result<Vec<HistoryEntry>> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("history.replay", json!([user_id, from, to]));
        }
        let (entries, more) = self.read_entries(
            HistoryQuery {
                user_id,
                from: Some(from),
                to: Some(to),
                query: None,
                cursor: None,
                limit: 10000,
                ascending: true,
            },
            10000,
        )?;
        if more {
            return Err(KernelError::InvalidInput(
                "replay range exceeds 10000 entries".into(),
            ));
        }
        Ok(entries)
    }

    /// Delete named events. Only the current user's rows can be named, and a
    /// row that is already gone is not an error: the phone may retry a delete.
    pub fn remove(&self, user_id: i64, event_ids: &[String]) -> Result<usize> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("history.remove", json!([user_id, event_ids]));
        }
        if event_ids.is_empty() {
            return Ok(0);
        }
        if event_ids.len() > 200 {
            return Err(KernelError::InvalidInput(
                "at most 200 events per request".into(),
            ));
        }
        self.db.with_write(|conn| {
            let tx = conn.unchecked_transaction()?;
            let mut removed = 0usize;
            let mut statement =
                conn.prepare("DELETE FROM watch_events WHERE user_id = ?1 AND event_id = ?2")?;
            for event_id in event_ids {
                if event_id.trim().is_empty() || event_id.len() > 64 {
                    return Err(KernelError::InvalidInput("invalid event id".into()));
                }
                tx.execute(
                    "INSERT OR IGNORE INTO watch_deletions(user_id,event_id) VALUES (?1,?2)",
                    params![user_id, event_id],
                )?;
                removed += statement.execute(params![user_id, event_id])?;
            }
            drop(statement);
            tx.commit()?;
            Ok(removed)
        })
    }

    /// How many events this account has, used by tests and the profile summary.
    pub fn count(&self, user_id: i64) -> Result<i64> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("history.count", json!([user_id]));
        }
        self.db.with_read(|conn| {
            let count = conn.query_row(
                "SELECT COUNT(*) FROM watch_events WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )?;
            Ok(count)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn service() -> (tempfile::TempDir, HistoryService) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path().join("h.db").to_str().unwrap(), 1).unwrap();
        localreel_kernel::migrations::apply(&db, "kernel", localreel_kernel::jobs::migrations())
            .unwrap();
        localreel_kernel::migrations::apply(
            &db,
            "media",
            localreel_media_library::legacy_media_scope::list(),
        )
        .unwrap();
        db.with_write(|conn| {
            conn.execute(
                "INSERT INTO sources (id, uri, kind, enabled, created_at, updated_at)
                 VALUES (1, '/library', 'local', 1, 0, 0)",
                [],
            )?;
            conn.execute(
                "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, file_size, modified_at, created_at, updated_at)
                 VALUES (1, 'u1', 1, 'u1', '/library/a.mp4', 'a.mp4', 10, 0, 0, 0)",
                [],
            )?;
            Ok(())
        })
        .unwrap();
        (dir, HistoryService::new(db))
    }

    fn input(event_id: &str, watched_at: i64) -> RecordInput {
        RecordInput {
            event_id: event_id.into(),
            media_id: 1,
            work_id: Some("w1".into()),
            episode: Some(3),
            position: 42.0,
            duration: 1440.0,
            watched_at,
        }
    }

    #[test]
    fn recording_twice_with_the_same_event_id_keeps_one_row() {
        let (_dir, service) = service();
        let first = service.record(1, input("evt-1", 100)).unwrap();
        let second = service.record(1, input("evt-1", 100)).unwrap();
        assert_eq!(first.id, second.id);
        assert_eq!(service.count(1).unwrap(), 1);
    }

    #[test]
    fn two_viewings_of_the_same_media_are_two_events() {
        let (_dir, service) = service();
        service.record(1, input("evt-1", 100)).unwrap();
        service.record(1, input("evt-2", 200)).unwrap();
        assert_eq!(service.count(1).unwrap(), 2);
        let (entries, more) = service
            .list(HistoryQuery {
                user_id: 1,
                from: None,
                to: None,
                query: None,
                cursor: None,
                limit: 10,
                ascending: false,
            })
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].event.event_id, "evt-2");
        assert!(!more);
        assert_eq!(entries[0].event.episode, Some(3));
        assert_eq!(entries[0].title.as_deref(), None);
        assert!(entries[0].available);
    }

    #[test]
    fn the_cursor_pages_without_duplicating() {
        let (_dir, service) = service();
        for index in 0..5 {
            service
                .record(1, input(&format!("evt-{index}"), 100 + index))
                .unwrap();
        }
        let (first, more) = service
            .list(HistoryQuery {
                user_id: 1,
                from: None,
                to: None,
                query: None,
                cursor: None,
                limit: 2,
                ascending: false,
            })
            .unwrap();
        assert!(more);
        let last = first.last().unwrap();
        let (second, _) = service
            .list(HistoryQuery {
                user_id: 1,
                from: None,
                to: None,
                query: None,
                cursor: Some((last.event.watched_at, last.event.id)),
                limit: 2,
                ascending: false,
            })
            .unwrap();
        assert_eq!(second[0].event.event_id, "evt-2");
        assert!(first
            .iter()
            .all(|a| second.iter().all(|b| a.event.id != b.event.id)));
    }

    #[test]
    fn another_account_never_sees_these_rows() {
        let (_dir, service) = service();
        service.record(1, input("evt-1", 100)).unwrap();
        let (entries, _) = service
            .list(HistoryQuery {
                user_id: 2,
                from: None,
                to: None,
                query: None,
                cursor: None,
                limit: 10,
                ascending: false,
            })
            .unwrap();
        assert!(entries.is_empty());
        assert_eq!(service.remove(2, &["evt-1".into()]).unwrap(), 0);
        assert_eq!(service.count(1).unwrap(), 1);
    }

    #[test]
    fn removing_is_idempotent_and_scoped() {
        let (_dir, service) = service();
        service.record(1, input("evt-1", 100)).unwrap();
        assert_eq!(service.remove(1, &["evt-1".into()]).unwrap(), 1);
        assert_eq!(service.remove(1, &["evt-1".into()]).unwrap(), 0);
        assert_eq!(service.count(1).unwrap(), 0);
    }

    #[test]
    fn deleted_history_does_not_return_after_a_late_retry() {
        let (_dir, service) = service();
        service.record(1, input("late", 42)).unwrap();
        service.remove(1, &["late".into()]).unwrap();
        assert!(service.record(1, input("late", 42)).is_err());
        assert_eq!(service.count(1).unwrap(), 0);
        assert!(service.record(2, input("late", 42)).is_ok());
    }

    #[test]
    fn replay_includes_more_than_one_page() {
        let (_dir, service) = service();
        for i in 0..105 {
            service.record(1, input(&format!("id-{i}"), i)).unwrap();
        }
        let entries = service.replay(1, 0, 105).unwrap();
        assert_eq!(entries.len(), 105);
        assert_eq!(entries.last().unwrap().event.watched_at, 104);
    }

    #[test]
    fn a_day_replays_in_the_order_it_happened() {
        let (_dir, service) = service();
        service.record(1, input("late", 900)).unwrap();
        service.record(1, input("early", 100)).unwrap();
        let replay = service.replay(1, 0, 1000).unwrap();
        assert_eq!(replay[0].event.event_id, "early");
        assert_eq!(replay[1].event.event_id, "late");
        assert!(service.replay(1, 1000, 2000).unwrap().is_empty());
    }

    #[test]
    fn rejects_a_missing_media_and_a_bad_position() {
        let (_dir, service) = service();
        let mut missing = input("evt-1", 100);
        missing.media_id = 999;
        assert!(service.record(1, missing).is_err());
        let mut negative = input("evt-2", 100);
        negative.position = -1.0;
        assert!(service.record(1, negative).is_err());
        let mut unnamed = input("", 100);
        unnamed.event_id = String::new();
        assert!(service.record(1, unnamed).is_err());
    }
}
