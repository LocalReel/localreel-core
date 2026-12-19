//! Transactional discovery apply: the library half of the scanner contract.
//!
//! The scanner produces a [`DiscoveryBatch`] (candidates + traversal
//! completeness) and calls [`DiscoveryApply::apply_discovery`]. The library
//! owns the single transaction that:
//!
//! * validates the source snapshot (`sources.id` exists and `sources.uri`
//!   equals the batch's `source_uri`);
//! * walks candidates in the given order (which decides new row ids);
//! * skips duplicates inside the batch and candidates owned by another source
//!   (reported as conflicts, not errors);
//! * derives series columns and `in_root` exactly like the legacy scanner;
//! * on a fingerprint change, invalidates derived state through
//!   [`crate::ports::DerivedStatePort`] and resets probe/thumbnail columns;
//! * on unchanged fingerprints clears `missing_at` and backfills series columns
//!   when `series_rev < SERIES_REV`;
//! * inserts new rows with a fresh `uid` and `title = derive_title(filename)`;
//! * only for a **Complete** traversal, marks unseen rows missing (never
//!   deletes rows or user state).
//!
//! All counters, conflict messages and the `discovered` accounting match the
//! legacy `scan.rs` transaction. Any error (including a derived-state port
//! error) rolls the whole transaction back; conflicts and duplicates never
//! error.
//!
//! There is **no SQL** in this module against `media_variants`, `media_tracks`,
//! `media_state`, `scan_runs` or `scan_issues`.

use std::collections::{HashMap, HashSet};

use localreel_foundation::error::{KernelError, Result};
use localreel_foundation::time::now_secs;
use localreel_media_contract::v1::{
    DiscoveryApplyReport, DiscoveryBatch, DiscoveryConflict, Source, TraversalCompleteness,
};
use localreel_storage_local::MediaUri;
use rusqlite::{params, OptionalExtension};
use uuid::Uuid;

use crate::library::MediaLibrary;
use crate::ports::InvalidationScope;
use crate::series;

/// Bump when the series parser's output changes so existing rows are recomputed
/// on the next scan (see `media.series_rev`). Kept at 2, as in the legacy
/// scanner.
pub const SERIES_REV: i64 = 2;

/// A filesystem path in the shape `series::derive` produces: forward slashes,
/// no trailing separator, lowercase, and without the Windows verbatim prefix.
fn normalize_key(path: &std::path::Path) -> String {
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    text.trim_end_matches('/').to_ascii_lowercase()
}

fn derive_title(filename: &str) -> Option<String> {
    let stem = std::path::Path::new(filename)
        .file_stem()
        .and_then(|value| value.to_str())?
        .replace(['_', '-'], " ");
    let trimmed = stem.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// Transactional apply of one discovery batch (implemented by [`MediaLibrary`]).
pub trait DiscoveryApply: Send + Sync {
    /// Apply the whole batch atomically; returns counters/conflicts. Any error
    /// leaves the database untouched.
    fn apply_discovery(&self, batch: DiscoveryBatch) -> Result<DiscoveryApplyReport>;
}

/// The surface the media scanner needs from the library.
///
/// The scanner never touches `sources`/`media`/`media_fts`/`media_state`/
/// `media_variants`/`media_tracks`; it asks the library to validate the source,
/// hands it a [`DiscoveryBatch`] and reads probe candidates through the library.
pub trait LibraryForScanner: DiscoveryApply + Send + Sync {
    fn get_source(&self, id: i64) -> Result<Option<Source>>;
    fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>>;
}

struct ExistingMedia {
    id: i64,
    file_size: i64,
    modified_at: i64,
}

impl DiscoveryApply for MediaLibrary {
    fn apply_discovery(&self, batch: DiscoveryBatch) -> Result<DiscoveryApplyReport> {
        let in_root_key = match MediaUri::parse(&batch.source_uri)? {
            MediaUri::Local(path) => Some(normalize_key(&path)),
            _ => None,
        };
        let derived_available = self.has_derived_state();
        let derived = self.derived_state().clone();
        self.database().with_write(|connection| {
            let transaction = connection.transaction()?;

            // 1. The batch must belong to a source whose URI is unchanged.
            let stored_uri: Option<String> = transaction
                .query_row(
                    "SELECT uri FROM sources WHERE id = ?1",
                    [batch.source_id],
                    |row| row.get(0),
                )
                .optional()?;
            match stored_uri {
                None => return Err(KernelError::NotFound(format!("source {}", batch.source_id))),
                Some(uri) if uri != batch.source_uri => {
                    return Err(KernelError::Conflict(format!(
                        "source {} uri changed from {} to {}",
                        batch.source_id, batch.source_uri, uri
                    )))
                }
                Some(_) => {}
            }

            let now = now_secs();
            let mut existing: HashMap<String, ExistingMedia> = HashMap::new();
            {
                let mut statement = transaction.prepare(
                    "SELECT uri, id, file_size, modified_at FROM media WHERE source_id = ?1",
                )?;
                let rows = statement.query_map([batch.source_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        ExistingMedia {
                            id: row.get(1)?,
                            file_size: row.get(2)?,
                            modified_at: row.get(3)?,
                        },
                    ))
                })?;
                for row in rows {
                    let (uri, media) = row?;
                    existing.insert(uri, media);
                }
            }

            let mut seen: HashSet<String> = HashSet::new();
            let mut conflicts: Vec<DiscoveryConflict> = Vec::new();
            let mut duplicates = 0usize;
            let mut discovered = 0usize;
            let mut added = 0usize;
            let mut updated = 0usize;
            let mut unchanged = 0usize;
            let mut invalidated_variants = 0usize;
            let mut invalidated_tracks = 0usize;
            let mut deferred_invalidation = false;

            // 2. Candidates in traversal order; the order decides new row ids.
            for candidate in &batch.candidates {
                if !seen.insert(candidate.uri.clone()) {
                    duplicates += 1;
                    continue;
                }
                discovered += 1;

                let owner: Option<i64> = transaction
                    .query_row(
                        "SELECT source_id FROM media WHERE uri = ?1",
                        [&candidate.uri],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(owner_id) = owner {
                    if owner_id != batch.source_id {
                        conflicts.push(DiscoveryConflict {
                            uri: candidate.uri.clone(),
                            source_id: owner_id,
                            message: format!("already indexed by source {owner_id}"),
                        });
                        continue;
                    }
                }

                // A file sitting directly in the source root is not a one-episode
                // show: the folder it lives in is the library, not a title. Parse
                // it for its episode number and extras flag, but drop the series
                // key so the works list and the player treat it as a single work.
                let parsed = series::derive(&candidate.canonical_path, &candidate.filename);
                // Only a local source has a directory a loose file can sit in.
                let in_root = in_root_key
                    .as_deref()
                    .is_some_and(|root| parsed.key == root);
                let series_key = (!in_root).then(|| parsed.key.clone());
                let series_title = (!in_root).then(|| parsed.title.clone());
                let episode = parsed.episode;
                let is_extra = parsed.is_extra;
                let series_rev = SERIES_REV;

                match existing.get(&candidate.uri) {
                    Some(existing) => {
                        let changed = existing.file_size != candidate.file_size
                            || existing.modified_at != candidate.modified_at;
                        if changed {
                            if derived_available {
                                derived.invalidate_media(
                                    &transaction,
                                    existing.id,
                                    InvalidationScope::Variants,
                                )?;
                                derived.invalidate_media(
                                    &transaction,
                                    existing.id,
                                    InvalidationScope::EmbeddedTracks,
                                )?;
                                invalidated_variants += 1;
                                invalidated_tracks += 1;
                            } else {
                                deferred_invalidation = true;
                            }
                            transaction.execute(
                                "UPDATE media SET
                                     canonical_path = ?1, filename = ?2,
                                     file_size = ?3, modified_at = ?4,
                                     series_key = ?5, series_title = ?6,
                                     episode = ?7, is_extra = ?8, series_rev = ?9,
                                     thumbnail_path = NULL, missing_at = NULL,
                                     duration = NULL, width = NULL, height = NULL,
                                     video_codec = NULL, audio_codec = NULL, bitrate = NULL,
                                     updated_at = ?10
                                 WHERE id = ?11",
                                params![
                                    candidate.canonical_path,
                                    candidate.filename,
                                    candidate.file_size,
                                    candidate.modified_at,
                                    series_key,
                                    series_title,
                                    episode,
                                    is_extra as i64,
                                    series_rev,
                                    now,
                                    existing.id
                                ],
                            )?;
                            updated += 1;
                        } else {
                            transaction.execute(
                                "UPDATE media SET missing_at = NULL WHERE id = ?1 AND missing_at IS NOT NULL",
                                [existing.id],
                            )?;
                            // Backfill rows created before the series migration.
                            transaction.execute(
                                "UPDATE media SET series_key = ?2, series_title = ?3,
                                     episode = ?4, is_extra = ?5, series_rev = ?6
                                 WHERE id = ?1 AND series_rev < ?6",
                                params![
                                    existing.id,
                                    series_key,
                                    series_title,
                                    episode,
                                    is_extra as i64,
                                    series_rev
                                ],
                            )?;
                            unchanged += 1;
                        }
                    }
                    None => {
                        let uid = Uuid::new_v4().to_string();
                        transaction.execute(
                            "INSERT INTO media (
                                 uid, source_id, uri, canonical_path, filename, title,
                                 series_key, series_title, episode, is_extra, series_rev,
                                 file_size, modified_at, created_at, updated_at
                             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
                            params![
                                uid,
                                batch.source_id,
                                candidate.uri,
                                candidate.canonical_path,
                                candidate.filename,
                                derive_title(&candidate.filename),
                                series_key,
                                series_title,
                                episode,
                                is_extra as i64,
                                series_rev,
                                candidate.file_size,
                                candidate.modified_at,
                                now
                            ],
                        )?;
                        added += 1;
                    }
                }
            }

            // 3. Missing rows are marked, never deleted. Skip when the walk was
            // incomplete so a permission error cannot hide a whole subtree.
            let mut missing = 0usize;
            if batch.traversal == TraversalCompleteness::Complete {
                for (uri, existing) in &existing {
                    if seen.contains(uri) {
                        continue;
                    }
                    let changed = transaction.execute(
                        "UPDATE media SET missing_at = ?1, updated_at = ?1
                         WHERE id = ?2 AND missing_at IS NULL",
                        params![now, existing.id],
                    )?;
                    missing += changed;
                }
            }

            transaction.commit()?;
            Ok(DiscoveryApplyReport {
                discovered,
                added,
                updated,
                unchanged,
                missing,
                conflicts,
                duplicates,
                invalidated_variants,
                invalidated_tracks,
                deferred_invalidation,
            })
        })
    }
}

impl LibraryForScanner for MediaLibrary {
    fn get_source(&self, id: i64) -> Result<Option<Source>> {
        MediaLibrary::get_source(self, id)
    }

    fn probe_candidate_ids(&self, source_id: i64) -> Result<Vec<i64>> {
        MediaLibrary::probe_candidate_ids(self, source_id)
    }
}

/// Derive the title a new `media` row gets from its filename.
///
/// Exposed so tests can assert the exact legacy rule without duplicating it.
pub fn title_for_filename(filename: &str) -> Option<String> {
    derive_title(filename)
}
