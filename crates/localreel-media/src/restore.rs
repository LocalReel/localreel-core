use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use localreel_kernel::db::Database;
use localreel_kernel::error::Result;
use localreel_kernel::media_ops::{MediaInput, MediaOps};
use localreel_kernel::storage::MediaUri;
use localreel_media_processing::ProcessingOperation;
use serde::{Deserialize, Serialize};

use crate::backup::validate_backup;
use crate::backup::{import_backup, Backup};
use crate::processing_slot::MediaProcessingSlot;
use crate::scan::discover_source;
use crate::service::MediaService;

/// One-command restore: import sources, scan/probe/thumbnail, then replay
/// states. `dry_run` reports the backup contents without writing anything.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RestoreReport {
    pub dry_run: bool,
    pub sources: usize,
    pub sources_added: usize,
    pub states: usize,
    pub media_discovered: usize,
    pub probed: usize,
    pub thumbnails: usize,
    pub states_imported: usize,
    pub missing: usize,
    pub warnings: Vec<String>,
    pub canceled: bool,
}

/// Everything a restore needs besides the database and the progress sink.
pub struct RestoreInput<'a> {
    pub backup: &'a Backup,
    pub media_ops: &'a MediaOps,
    pub thumbnail_dir: &'a Path,
    pub dry_run: bool,
    pub cancel: &'a AtomicBool,
    /// Production jobs pass the selected processing slot so restore probes and
    /// thumbnails execute through the same provider as normal handlers. `None`
    /// keeps the old library/test helper path.
    pub processing: Option<&'a Arc<MediaProcessingSlot>>,
}

pub fn restore_backup(
    db: &Database,
    input: RestoreInput<'_>,
    progress: &mut dyn FnMut(f32, &str),
) -> Result<RestoreReport> {
    let RestoreInput {
        backup,
        media_ops,
        thumbnail_dir,
        dry_run,
        cancel,
        processing,
    } = input;
    validate_backup(backup)?;
    let mut report = RestoreReport {
        dry_run,
        sources: backup.sources.len(),
        states: backup.states.len(),
        ..RestoreReport::default()
    };
    if cancel.load(Ordering::Relaxed) {
        report.canceled = true;
        return Ok(report);
    }

    progress(0.01, "importing sources");
    let first = import_backup(db, backup, dry_run)?;
    report.sources_added = first.sources_added;
    report.warnings.extend(first.warnings);
    if dry_run {
        report.missing = first.missing;
        progress(1.0, "dry run complete");
        return Ok(report);
    }

    let service = MediaService::new(db.clone());
    let source_count = backup.sources.len().max(1);
    for (source_index, uri) in backup.sources.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            report.canceled = true;
            return Ok(report);
        }
        let source_progress = 0.05 + 0.8 * (source_index as f32 / source_count as f32);
        progress(source_progress, "scanning sources");
        let Some(source) = service.list_sources()?.into_iter().find(|s| &s.uri == uri) else {
            report
                .warnings
                .push(format!("source '{uri}' was not found after import"));
            continue;
        };
        if !matches!(MediaUri::parse(&source.uri), Ok(MediaUri::Local(_))) {
            report.warnings.push(format!(
                "source '{}' is not local; skipped scan",
                source.uri
            ));
            continue;
        }

        let discovery = match discover_source(db, &source) {
            Ok(discovery) => discovery,
            Err(error) => {
                report
                    .warnings
                    .push(format!("scan '{}' failed: {error}", source.uri));
                continue;
            }
        };
        report.media_discovered += discovery.discovered;

        let candidate_ids = match service.probe_candidate_ids(source.id) {
            Ok(ids) => ids,
            Err(error) => {
                report
                    .warnings
                    .push(format!("probe candidates '{}' failed: {error}", source.uri));
                continue;
            }
        };
        let candidate_count = candidate_ids.len().max(1);
        for (candidate_index, media_id) in candidate_ids.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                report.canceled = true;
                return Ok(report);
            }
            progress(
                0.05 + 0.8
                    * ((source_index as f32
                        + (candidate_index + 1) as f32 / candidate_count as f32)
                        / source_count as f32),
                "probing media",
            );
            let Some(mut media) = service.get_media(media_id)? else {
                continue;
            };
            let Some(path) = MediaUri::parse(&media.uri)?
                .local_path()
                .map(Path::to_path_buf)
            else {
                continue;
            };
            if !path.is_file() {
                report
                    .warnings
                    .push(format!("media {} is missing: {}", media.id, path.display()));
                continue;
            }

            if media.duration.is_none() || media.video_codec.is_none() {
                let probe_result = match processing {
                    Some(slot) => match slot.acquire(ProcessingOperation::Probe) {
                        Ok(provider) => provider
                            .probe_classified(&MediaInput::path(&path), cancel)
                            .map_err(|failure| failure.message),
                        Err(error) => Err(error.message),
                    },
                    None => media_ops
                        .probe(&MediaInput::path(&path), cancel)
                        .map_err(|error| error.to_string()),
                };
                match probe_result {
                    Ok(probe) => match service.apply_probe_for_media(&media, &probe) {
                        Ok(true) => {
                            media.duration = probe.duration;
                            report.probed += 1;
                        }
                        Ok(false) => {
                            report.warnings.push(format!(
                                "media {} changed during probing; skipped",
                                media.id
                            ));
                            continue;
                        }
                        Err(error) => {
                            report
                                .warnings
                                .push(format!("media {} probe update failed: {error}", media.id));
                            continue;
                        }
                    },
                    Err(error) => report
                        .warnings
                        .push(format!("media {} probe failed: {error}", media.id)),
                }
            }

            if media.thumbnail_path.is_none() {
                let filename = format!(
                    "thumb_{}_{}_{}.jpg",
                    media.uid, media.file_size, media.modified_at
                );
                let output = thumbnail_dir.join(&filename);
                let seek = media
                    .duration
                    .filter(|duration| duration.is_finite() && *duration > 0.0)
                    .map(|duration| (duration * 0.1).min(10.0))
                    .unwrap_or(0.0);
                if let Some(parent) = output.parent() {
                    if let Err(error) = std::fs::create_dir_all(parent) {
                        report.warnings.push(format!(
                            "media {} thumbnail directory failed: {error}",
                            media.id
                        ));
                        continue;
                    }
                }
                let thumbnail_result = match processing {
                    Some(slot) => match slot.acquire(ProcessingOperation::Thumbnail) {
                        Ok(provider) => {
                            provider.thumbnail(&MediaInput::path(&path), &output, seek, 480, cancel)
                        }
                        Err(error) => {
                            Err(localreel_kernel::error::KernelError::Media(error.message))
                        }
                    },
                    None => {
                        media_ops.thumbnail(&MediaInput::path(&path), &output, seek, 480, cancel)
                    }
                };
                match thumbnail_result {
                    Ok(()) => {
                        let size = std::fs::metadata(&output)
                            .map(|metadata| i64::try_from(metadata.len()).unwrap_or(i64::MAX))
                            .unwrap_or(0);
                        if let Err(error) = service.set_thumbnail_for_media(&media, &filename) {
                            report.warnings.push(format!(
                                "media {} thumbnail path update failed: {error}",
                                media.id
                            ));
                        } else if let Err(error) = service.record_variant_for_media(
                            &media,
                            "thumbnail",
                            "default",
                            &filename,
                            size,
                        ) {
                            report.warnings.push(format!(
                                "media {} thumbnail record failed: {error}",
                                media.id
                            ));
                        } else {
                            report.thumbnails += 1;
                        }
                    }
                    Err(error) => report
                        .warnings
                        .push(format!("media {} thumbnail failed: {error}", media.id)),
                }
            }
        }
        progress(
            0.05 + 0.8 * ((source_index + 1) as f32 / source_count as f32),
            "scan complete",
        );
    }

    if cancel.load(Ordering::Relaxed) {
        report.canceled = true;
        return Ok(report);
    }
    progress(0.9, "replaying states");
    let second = import_backup(db, backup, false)?;
    report.states_imported = second.imported;
    report.missing = second.missing;
    report.warnings.extend(second.warnings);
    progress(1.0, "restore complete");
    Ok(report)
}
