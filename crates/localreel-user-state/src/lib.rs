//! User favorites, likes and playback progress (`media_state`).
//!
//! T19 data owner for the state/favorite/progress table. The legacy
//! `localreel_media::MediaService::{get_state,save_state,patch_state}` methods
//! delegate here; `localreel-media-library` reads the same table only through
//! its read-only `state_read` contract. No media/library SQL is issued here.

use localreel_business_contract::BusinessEndpoint;
use localreel_kernel::db::Database;
use localreel_kernel::error::{KernelError, Result};
use localreel_kernel::time::now_secs;
use localreel_media_contract::v1::MediaState;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde_json::json;

#[derive(Clone)]
pub struct UserStateStore {
    db: Database,
    remote: Option<BusinessEndpoint>,
}

impl UserStateStore {
    pub fn new(db: Database) -> Self {
        Self { db, remote: None }
    }

    /// Favorites/progress calls go through an installed user-state plugin.
    pub fn with_remote(db: Database, endpoint: BusinessEndpoint) -> Self {
        Self {
            db,
            remote: Some(endpoint),
        }
    }

    pub fn get_state(&self, user_id: i64, media_id: i64) -> Result<MediaState> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("user_state.get_state", json!([user_id, media_id]));
        }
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

    pub fn save_state(&self, state: &MediaState) -> Result<MediaState> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("user_state.save_state", json!([state]));
        }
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

    pub fn patch_state(
        &self,
        user_id: i64,
        media_id: i64,
        liked: Option<bool>,
        favorite: Option<bool>,
        position: Option<f64>,
        duration: Option<f64>,
    ) -> Result<MediaState> {
        if let Some(remote) = &self.remote {
            return remote.call_typed(
                "user_state.patch_state",
                json!([user_id, media_id, liked, favorite, position, duration]),
            );
        }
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

    /// Count state rows whose media belongs to one source (read-only report).
    pub fn count_for_source(&self, source_id: i64) -> Result<i64> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("user_state.count_for_source", json!([source_id]));
        }
        self.db.with_read(|connection| {
            Ok(connection.query_row(
                "SELECT COUNT(*) FROM media_state s
                 JOIN media m ON m.id = s.media_id
                 WHERE m.source_id = ?1",
                [source_id],
                |row| row.get(0),
            )?)
        })
    }

    /// Remove the state rows that belong to a source before the library removes
    /// the source/media rows. Doing this explicitly keeps the state owner as the
    /// only module that deletes `media_state` (no foreign-key cascade write).
    pub fn delete_for_source(&self, source_id: i64) -> Result<usize> {
        if let Some(remote) = &self.remote {
            return remote.call_typed("user_state.delete_for_source", json!([source_id]));
        }
        self.db.with_write(|connection| {
            Ok(connection.execute(
                "DELETE FROM media_state
                 WHERE media_id IN (SELECT id FROM media WHERE source_id = ?1)",
                [source_id],
            )?)
        })
    }

    /// Read the state inside an owner transaction without opening a nested
    /// connection (used by the backup importer's all-or-nothing transaction).
    pub fn get_state_in_transaction(
        connection: &rusqlite::Connection,
        user_id: i64,
        media_id: i64,
    ) -> Result<MediaState> {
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
    }

    /// State owner contribution to the backup importer's single transaction.
    pub fn upsert_state_in_transaction(
        connection: &rusqlite::Connection,
        state: &MediaState,
        updated_at: i64,
    ) -> Result<()> {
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
                updated_at
            ],
        )?;
        Ok(())
    }

    /// The legacy-v1 importer owns one transaction across sources/media/state;
    /// this helper is the state owner's contribution to that transaction. It is
    /// never used for normal writes (those go through `save_state`/`patch_state`).
    pub fn upsert_legacy_state_in_transaction(
        connection: &rusqlite::Connection,
        media_id: i64,
        liked: bool,
        favorite: bool,
        position: f64,
        duration: f64,
        now: i64,
    ) -> Result<()> {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (?1, 1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(media_id, user_id) DO UPDATE SET
                 liked = excluded.liked,
                 favorite = excluded.favorite,
                 position = excluded.position,
                 duration = excluded.duration,
                 updated_at = excluded.updated_at",
            params![
                media_id,
                liked as i64,
                favorite as i64,
                position,
                duration,
                now
            ],
        )?;
        Ok(())
    }
}
