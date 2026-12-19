//! `media_variants` ownership, provenance and cache maintenance.
//!
//! New variants record the current media fingerprint (`file_size`,
//! `modified_at`) in the owner-scope `media_variant_provenance` table. When
//! that scope is installed, lookups join against the current `media` row and
//! fail closed for missing or stale provenance. Databases that have not yet
//! applied the new scope keep legacy lookup semantics; the server plan and
//! host-manage plan apply `media.processing/1` before serving.

use std::collections::HashSet;
use std::path::Path;

use localreel_foundation::error::Result;
use localreel_foundation::time::now_secs;
use localreel_media_contract::v1::{CacheGcReport, CacheStats, MediaVariant};
use rusqlite::{params, Connection, OptionalExtension, Row};

use crate::MediaProcessing;

fn row_to_variant(row: &Row<'_>) -> rusqlite::Result<MediaVariant> {
    Ok(MediaVariant {
        id: row.get(0)?,
        media_id: row.get(1)?,
        kind: row.get(2)?,
        preset: row.get(3)?,
        path: row.get(4)?,
        size: row.get(5)?,
        created_at: row.get(6)?,
        last_used_at: row.get(7)?,
    })
}

pub fn provenance_enabled(connection: &Connection) -> Result<bool> {
    let count: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'media_variant_provenance'",
        [],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

fn delete_provenance_for_media(connection: &Connection, media_id: i64) -> Result<()> {
    if provenance_enabled(connection)? {
        connection.execute(
            "DELETE FROM media_variant_provenance WHERE media_id = ?1",
            [media_id],
        )?;
    }
    Ok(())
}

fn delete_variant_row(connection: &Connection, variant_id: i64) -> Result<()> {
    if provenance_enabled(connection)? {
        connection.execute(
            "DELETE FROM media_variant_provenance WHERE variant_id = ?1",
            [variant_id],
        )?;
    }
    connection.execute("DELETE FROM media_variants WHERE id = ?1", [variant_id])?;
    Ok(())
}

fn record_provenance(
    connection: &Connection,
    media_id: i64,
    kind: &str,
    preset: &str,
    path: &str,
    file_size: i64,
    modified_at: i64,
) -> Result<()> {
    if !provenance_enabled(connection)? {
        return Ok(());
    }
    let variant_id: i64 = connection.query_row(
        "SELECT id FROM media_variants
         WHERE media_id = ?1 AND kind = ?2 AND preset = ?3 AND path = ?4
         ORDER BY id DESC LIMIT 1",
        params![media_id, kind, preset, path],
        |row| row.get(0),
    )?;
    connection.execute(
        "INSERT INTO media_variant_provenance
             (variant_id, media_id, file_size, modified_at, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(variant_id) DO UPDATE SET
             media_id = excluded.media_id,
             file_size = excluded.file_size,
             modified_at = excluded.modified_at,
             created_at = excluded.created_at",
        params![variant_id, media_id, file_size, modified_at, now_secs()],
    )?;
    Ok(())
}

/// Invalidate all variants for one media item inside the library transaction.
pub fn invalidate_variants_in(tx: &Connection, media_id: i64) -> Result<()> {
    crate::tracks::ensure_in_transaction(tx)?;
    delete_provenance_for_media(tx, media_id)?;
    tx.execute("DELETE FROM media_variants WHERE media_id = ?1", [media_id])?;
    Ok(())
}

impl MediaProcessing {
    pub fn find_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
    ) -> Result<Option<MediaVariant>> {
        self.database().with_read(|connection| {
            if provenance_enabled(connection)? {
                Ok(connection
                    .query_row(
                        "SELECT v.id, v.media_id, v.kind, v.preset, v.path, v.size,
                                v.created_at, v.last_used_at
                         FROM media_variants v
                         JOIN media m ON m.id = v.media_id
                         JOIN media_variant_provenance p ON p.variant_id = v.id
                         WHERE v.media_id = ?1 AND v.kind = ?2 AND v.preset = ?3
                           AND p.media_id = v.media_id
                           AND p.file_size = m.file_size
                           AND p.modified_at = m.modified_at
                         ORDER BY v.created_at DESC LIMIT 1",
                        params![media_id, kind, preset],
                        row_to_variant,
                    )
                    .optional()?)
            } else {
                Ok(connection
                    .query_row(
                        "SELECT id, media_id, kind, preset, path, size, created_at, last_used_at
                         FROM media_variants
                         WHERE media_id = ?1 AND kind = ?2 AND preset = ?3
                         ORDER BY created_at DESC LIMIT 1",
                        params![media_id, kind, preset],
                        row_to_variant,
                    )
                    .optional()?)
            }
        })
    }

    /// Record a variant for the current row fingerprint (legacy caller helper).
    /// When provenance scope exists, a missing media row leaves the variant
    /// unprovenanced and therefore unusable by `find_variant`.
    pub fn record_variant(
        &self,
        media_id: i64,
        kind: &str,
        preset: &str,
        path: &str,
        size: i64,
    ) -> Result<()> {
        let now = now_secs();
        self.database().with_write(|connection| {
            let transaction = connection.transaction()?;
            transaction.execute(
                "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
                 ON CONFLICT(media_id, kind, preset, path) DO UPDATE SET
                     size = excluded.size, last_used_at = excluded.last_used_at",
                params![media_id, kind, preset, path, size, now],
            )?;
            let fingerprint: Option<(i64, i64)> = transaction
                .query_row(
                    "SELECT file_size, modified_at FROM media WHERE id = ?1",
                    [media_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            if let Some((file_size, modified_at)) = fingerprint {
                record_provenance(
                    &transaction, media_id, kind, preset, path, file_size, modified_at,
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
    }

    /// Publish a derived artifact only if the input fingerprint is still current.
    #[allow(clippy::too_many_arguments)] // mirrors the legacy facade fields explicitly
    pub fn record_variant_for_media(
        &self,
        media_id: i64,
        file_size: i64,
        modified_at: i64,
        kind: &str,
        preset: &str,
        path: &str,
        size: i64,
    ) -> Result<()> {
        let now = now_secs();
        self.database().with_write(|connection| {
            let transaction = connection.transaction()?;
            let changed = transaction.execute(
                "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
                 SELECT id, ?2, ?3, ?4, ?5, ?6, ?6 FROM media
                 WHERE id = ?1 AND file_size = ?7 AND modified_at = ?8
                 ON CONFLICT(media_id, kind, preset, path) DO UPDATE SET
                     size = excluded.size, last_used_at = excluded.last_used_at",
                params![media_id, kind, preset, path, size, now, file_size, modified_at],
            )?;
            if changed > 0 {
                record_provenance(
                    &transaction, media_id, kind, preset, path, file_size, modified_at,
                )?;
            }
            transaction.commit()?;
            Ok(())
        })
    }

    pub fn touch_variant(&self, media_id: i64, preset: &str) -> Result<()> {
        self.database().with_write(|connection| {
            connection.execute(
                "UPDATE media_variants SET last_used_at = ?1
                 WHERE media_id = ?2 AND kind = 'transcode' AND preset = ?3",
                params![now_secs(), media_id, preset],
            )?;
            Ok(())
        })
    }

    pub fn cache_stats(&self) -> Result<CacheStats> {
        self.database().with_read(|connection| {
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
        self.database().with_write(|connection| {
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
        self.database().with_write(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, path FROM media_variants
                 WHERE kind = 'hls' AND COALESCE(last_used_at, created_at) < ?1",
            )?;
            let rows = statement
                .query_map([now_secs().saturating_sub(max_age_secs.max(3600))], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })?;
            let mut candidates = Vec::new();
            for row in rows {
                candidates.push(row?);
            }
            drop(statement);
            let mut removed = 0;
            let mut freed = 0i64;
            for (id, path) in candidates {
                let relative = Path::new(&path);
                if relative
                    .components()
                    .any(|part| !matches!(part, std::path::Component::Normal(_)))
                {
                    continue;
                }
                let Some(parent) = relative
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                else {
                    continue;
                };
                let directory = hls_dir.join(parent);
                let size = directory_size(&directory);
                match std::fs::remove_dir_all(&directory) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => continue,
                }
                delete_variant_row(connection, id)?;
                removed += 1;
                freed = freed.saturating_add(i64::try_from(size).unwrap_or(i64::MAX));
            }
            Ok((removed, freed))
        })
    }

    /// Reclaim transcode variants by age and then by total size.
    pub fn gc_transcode_cache(
        &self,
        transcode_dir: &Path,
        max_bytes: u64,
        max_age_secs: i64,
        protect_recent_secs: i64,
    ) -> Result<CacheGcReport> {
        let now = now_secs();
        let variants = self.database().with_read(|connection| {
            let mut statement = connection.prepare(
                "SELECT id, media_id, kind, preset, path, size, created_at, last_used_at
                 FROM media_variants
                 WHERE kind = 'transcode'
                 ORDER BY COALESCE(last_used_at, created_at) ASC, id ASC",
            )?;
            let rows = statement.query_map([], row_to_variant)?;
            let mut variants = Vec::new();
            for row in rows {
                variants.push(row?);
            }
            Ok(variants)
        })?;

        let total: i64 = variants.iter().map(|variant| variant.size).sum();
        let is_protected = |variant: &MediaVariant| {
            protect_recent_secs > 0
                && variant.last_used_at.unwrap_or(variant.created_at) >= now - protect_recent_secs
        };
        let is_expired = |variant: &MediaVariant| {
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
            self.database()
                .with_write(|connection| delete_variant_row(connection, variant.id))?;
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
}

fn directory_size(directory: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            total = total.saturating_add(directory_size(&path));
        } else {
            total = total.saturating_add(metadata.len());
        }
    }
    total
}

fn is_safe_variant_name(path: &str) -> bool {
    let path = Path::new(path);
    !path.as_os_str().is_empty()
        && path
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}
