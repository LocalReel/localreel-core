//! `media.scanner@1.0.0` — walks a source through the [`Storage`] trait and
//! applies the discovered facts through the media library's
//! [`DiscoveryApply`](localreel_media_library::DiscoveryApply) contract.
//!
//! The scanner is deliberately thin:
//!
//! * it resolves nothing about the source provider (the caller passes the
//!   already-resolved `Storage`; provider lookup stays in the compatibility
//!   layer);
//! * it runs **zero SQL** against `media`, `media_fts`, `media_state`,
//!   `media_variants` or `media_tracks` — its only statements are the
//!   `scan_runs`/`scan_issues` writes in [`crate::store`];
//! * it never derives series/title, never upserts media rows and never decides
//!   whether a traversal is complete: it reports the facts and lets the library
//!   apply them transactionally.
//!
//! Behaviour carried over from `localreel-media/src/scan.rs`:
//!
//! * root URI parse errors, a missing source row, or a source URI mismatch fail
//!   **before** a run row is created;
//! * `stat` failure / non-directory root / `walk` failure create a `failed` run
//!   with one issue and never touch media;
//! * cancellation before or during the walk records a `canceled` run with the
//!   candidates/issues collected so far and never calls the library apply;
//! * a walk entry error marks the traversal `Incomplete`, records an issue and
//!   still applies the candidates seen so far;
//! * conflicts returned by the library become issues (same message text and
//!   order) and count as `failed`;
//! * an apply error propagates and leaves the run `running` (legacy behaviour).
//!
//! It has no kernel, jobs, HTTP client, `notify` or FFmpeg dependency.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use localreel_db::Database;
use localreel_foundation::error::{KernelError, Result};
use localreel_media_contract::contracts::{MEDIA_SCANNER_PROVIDER, MEDIA_SCANNER_VERSION};
use localreel_media_contract::v1::{
    DiscoveryBatch, DiscoveryCandidate, ScanDiscovery, ScanIssue, ScanRun, Source,
    TraversalCompleteness, MEDIA_LIBRARY_UNAVAILABLE,
};
use localreel_media_library::LibraryForScanner;
use localreel_storage_local::{MediaUri, Storage};

use crate::store::{ScanCounts, ScanStore};

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "3gp", "ts", "mts", "m2ts",
];

/// Audit tag stored on the batch (`provider@version`); optional, never used for
/// behaviour.
pub fn scanner_tag() -> String {
    format!("{MEDIA_SCANNER_PROVIDER}@{MEDIA_SCANNER_VERSION}")
}

/// The scanner contract the job adapter and the harness consume.
///
/// Read-only scan history does **not** require an active scanner provider:
/// [`ScanStore`] reads the tables directly and the compatibility facade
/// delegates to it even when the scanner component is removed.
pub trait Scanner: Send + Sync {
    fn scan_source(
        &self,
        source: &Source,
        storage: &dyn Storage,
        cancel: &AtomicBool,
    ) -> Result<ScanDiscovery>;
    fn list_scan_runs(&self, limit: i64) -> Result<Vec<ScanRun>>;
    fn list_scan_issues(&self, limit: i64) -> Result<Vec<ScanIssue>>;
}

/// Structured failure when the scanner cannot be assembled because the library
/// is missing (`media_library_unavailable`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScannerUnavailable {
    pub code: &'static str,
    pub message: String,
}

impl ScannerUnavailable {
    pub fn library_unavailable() -> Self {
        Self {
            code: MEDIA_LIBRARY_UNAVAILABLE,
            message: "the media library component is unavailable; the scanner cannot run".into(),
        }
    }
}

impl fmt::Display for ScannerUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ScannerUnavailable {}

/// The in-process scanner candidate.
#[derive(Clone)]
pub struct MediaScanner {
    db: Database,
    library: Arc<dyn LibraryForScanner>,
    store: ScanStore,
}

impl fmt::Debug for MediaScanner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("MediaScanner(media.scanner.local@1.0.0)")
    }
}

impl MediaScanner {
    /// Build a scanner over `db` and the library it applies discovery through.
    pub fn new(db: Database, library: Arc<dyn LibraryForScanner>) -> Self {
        Self {
            store: ScanStore::new(db.clone()),
            db,
            library,
        }
    }

    /// Assemble a scanner when a library is available; when the library
    /// component is removed from the assembly, return the structured
    /// `media_library_unavailable` failure instead of a half-built scanner.
    /// No database row is written in that case.
    pub fn assemble(
        db: Database,
        library: Option<Arc<dyn LibraryForScanner>>,
    ) -> std::result::Result<Self, ScannerUnavailable> {
        let Some(library) = library else {
            return Err(ScannerUnavailable::library_unavailable());
        };
        Ok(Self::new(db, library))
    }

    pub fn database(&self) -> &Database {
        &self.db
    }

    pub fn scan_source(
        &self,
        source: &Source,
        storage: &dyn Storage,
        cancel: &AtomicBool,
    ) -> Result<ScanDiscovery> {
        // Validate the source snapshot through the library before any run row
        // or media write exists. The scanner trusts the library for `sources`.
        match self.library.get_source(source.id)? {
            None => return Err(KernelError::NotFound(format!("source {}", source.id))),
            Some(stored) if stored.uri != source.uri => {
                return Err(KernelError::Conflict(format!(
                    "source {} uri changed from {} to {}",
                    source.id, source.uri, stored.uri
                )))
            }
            Some(_) => {}
        }
        let root = MediaUri::parse(&source.uri)?;
        let root_stat = match storage.stat(&root) {
            Ok(stat) => stat,
            Err(error) => {
                return self.failed_run(source, format!("source root is unavailable: {error}"))
            }
        };
        if !root_stat.is_dir {
            return self.failed_run(source, "source root is not a directory".to_string());
        }

        let run_id = self.store.start_run(source)?;
        let walker = match storage.walk(&root) {
            Ok(walker) => walker,
            Err(error) => {
                return self.finish_failed_run(
                    source,
                    run_id,
                    format!("cannot walk source root: {error}"),
                )
            }
        };

        let mut seen: HashSet<String> = HashSet::new();
        let mut candidates: Vec<DiscoveryCandidate> = Vec::new();
        let mut issues: Vec<(String, String)> = Vec::new();
        let mut traversal_incomplete = false;

        for entry in walker {
            if cancel.load(Ordering::Relaxed) {
                return self.finish_canceled_run(source, run_id, candidates.len(), issues);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    traversal_incomplete = true;
                    issues.push((
                        source.uri.clone(),
                        format!("failed to read directory entry: {error}"),
                    ));
                    continue;
                }
            };
            if entry.is_dir {
                continue;
            }
            let (canonical_path, filename) = match MediaUri::parse(&entry.uri) {
                Ok(MediaUri::Local(path)) => {
                    if !is_video_path(&path) {
                        continue;
                    }
                    let filename = path
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| entry.name.clone());
                    (path.to_string_lossy().into_owned(), filename)
                }
                Ok(_) => {
                    // Remote entry: the URI is the identity and the provider
                    // knows how to reach the bytes. The extension comes from the
                    // name.
                    if !is_video_path(Path::new(&entry.name)) {
                        continue;
                    }
                    (entry.uri.clone(), entry.name.clone())
                }
                Err(error) => {
                    issues.push((entry.uri.clone(), format!("invalid media uri: {error}")));
                    continue;
                }
            };
            if !seen.insert(entry.uri.clone()) {
                continue;
            }
            candidates.push(DiscoveryCandidate {
                uri: entry.uri,
                canonical_path,
                filename,
                file_size: i64::try_from(entry.size).unwrap_or(i64::MAX),
                modified_at: entry.modified.unwrap_or(0),
            });
        }

        if cancel.load(Ordering::Relaxed) {
            return self.finish_canceled_run(source, run_id, candidates.len(), issues);
        }

        let traversal = if traversal_incomplete {
            TraversalCompleteness::Incomplete
        } else {
            TraversalCompleteness::Complete
        };
        let batch = DiscoveryBatch {
            source_id: source.id,
            source_uri: source.uri.clone(),
            candidates,
            traversal,
            scanner: Some(scanner_tag()),
        };
        // The library owns the single transaction for media rows; an apply
        // error propagates and leaves the run `running`, as before.
        let report = self.library.apply_discovery(batch)?;
        for conflict in report.conflicts {
            issues.push((conflict.uri, conflict.message));
        }
        let counts = ScanCounts {
            discovered: report.discovered,
            added: report.added,
            updated: report.updated,
            unchanged: report.unchanged,
            removed: report.missing,
            failed: issues.len(),
        };
        let status = if issues.is_empty() {
            "completed"
        } else {
            "completed_with_errors"
        };
        self.store.finish_run(run_id, status, counts, &issues)?;
        Ok(ScanDiscovery {
            run_id,
            source_id: source.id,
            status: status.to_string(),
            discovered: report.discovered,
            added: report.added,
            updated: report.updated,
            unchanged: report.unchanged,
            missing: report.missing,
            failed: issues.len(),
        })
    }

    pub fn list_scan_runs(&self, limit: i64) -> Result<Vec<ScanRun>> {
        self.store.list_runs(limit)
    }

    pub fn list_scan_issues(&self, limit: i64) -> Result<Vec<ScanIssue>> {
        self.store.list_issues(limit)
    }

    fn failed_run(&self, source: &Source, message: String) -> Result<ScanDiscovery> {
        let run_id = self.store.start_run(source)?;
        self.finish_failed_run(source, run_id, message)
    }

    fn finish_failed_run(
        &self,
        source: &Source,
        run_id: i64,
        message: String,
    ) -> Result<ScanDiscovery> {
        let counts = ScanCounts {
            failed: 1,
            ..ScanCounts::default()
        };
        self.store
            .finish_run(run_id, "failed", counts, &[(source.uri.clone(), message)])?;
        Ok(failed_discovery(source.id, run_id))
    }

    fn finish_canceled_run(
        &self,
        source: &Source,
        run_id: i64,
        discovered: usize,
        issues: Vec<(String, String)>,
    ) -> Result<ScanDiscovery> {
        let counts = ScanCounts {
            discovered,
            failed: issues.len(),
            ..ScanCounts::default()
        };
        self.store.finish_run(run_id, "canceled", counts, &issues)?;
        Ok(ScanDiscovery {
            run_id,
            source_id: source.id,
            status: "canceled".to_string(),
            discovered,
            added: 0,
            updated: 0,
            unchanged: 0,
            missing: 0,
            failed: issues.len(),
        })
    }
}

impl Scanner for MediaScanner {
    fn scan_source(
        &self,
        source: &Source,
        storage: &dyn Storage,
        cancel: &AtomicBool,
    ) -> Result<ScanDiscovery> {
        MediaScanner::scan_source(self, source, storage, cancel)
    }

    fn list_scan_runs(&self, limit: i64) -> Result<Vec<ScanRun>> {
        MediaScanner::list_scan_runs(self, limit)
    }

    fn list_scan_issues(&self, limit: i64) -> Result<Vec<ScanIssue>> {
        MediaScanner::list_scan_issues(self, limit)
    }
}

fn failed_discovery(source_id: i64, run_id: i64) -> ScanDiscovery {
    ScanDiscovery {
        run_id,
        source_id,
        status: "failed".to_string(),
        discovered: 0,
        added: 0,
        updated: 0,
        unchanged: 0,
        missing: 0,
        failed: 1,
    }
}

fn is_video_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| VIDEO_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}
