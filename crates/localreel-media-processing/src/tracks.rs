//! `media_tracks` reads and embedded-track replacement (owned by this crate).

use localreel_foundation::error::{KernelError, Result};
use localreel_foundation::time::now_secs;
use localreel_media_contract::v1::{ProbeSnapshot, Track};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::lang::normalize_language;
use crate::MediaProcessing;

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

pub fn delete_embedded_tracks_in(tx: &Connection, media_id: i64) -> Result<()> {
    ensure_in_transaction(tx)?;
    tx.execute(
        "DELETE FROM media_tracks WHERE media_id = ?1 AND source = 'embedded'",
        [media_id],
    )?;
    Ok(())
}

/// Wholesale replacement of one item's embedded tracks from a probe snapshot.
pub fn replace_embedded_tracks_in(
    tx: &Connection,
    media_id: i64,
    probe: &ProbeSnapshot,
) -> Result<usize> {
    ensure_in_transaction(tx)?;
    let now = now_secs();
    let tracks = &probe.tracks;
    let marked_default = tracks.iter().any(|track| track.is_default);
    let fallback_default = if marked_default {
        None
    } else {
        tracks.first().map(|track| track.stream_index)
    };

    delete_embedded_tracks_in(tx, media_id)?;
    let mut written = 0usize;
    for track in tracks {
        let is_default = track.is_default || Some(track.stream_index) == fallback_default;
        tx.execute(
            "INSERT OR IGNORE INTO media_tracks (
                     media_id, kind, source, stream_index, path, format, language,
                     title, channels, is_default, is_forced, created_at
                 ) VALUES (?1, 'audio', 'embedded', ?2, NULL, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                media_id,
                track.stream_index,
                track.format,
                track.language.as_deref().and_then(normalize_language),
                track.title,
                track.channels.map(i64::from),
                i64::from(is_default),
                i64::from(track.is_forced),
                now,
            ],
        )?;
        written += 1;
    }
    Ok(written)
}

pub(crate) fn ensure_in_transaction(tx: &Connection) -> Result<()> {
    if tx.is_autocommit() {
        return Err(KernelError::Media(
            "DerivedStatePort must run inside the library transaction".into(),
        ));
    }
    Ok(())
}

impl MediaProcessing {
    /// Replace embedded tracks in a dedicated transaction. Probe publication in
    /// the library uses `DerivedStatePort` instead so both are atomic together.
    pub fn replace_probe_tracks(&self, media_id: i64, probe: &ProbeSnapshot) -> Result<usize> {
        self.database().with_write(|connection| {
            let transaction = connection.transaction()?;
            let written = replace_embedded_tracks_in(&transaction, media_id, probe)?;
            transaction.commit()?;
            Ok(written)
        })
    }

    pub fn list_tracks(&self, media_id: i64) -> Result<Vec<Track>> {
        self.database().with_read(|connection| {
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
        self.database().with_read(|connection| {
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
}
