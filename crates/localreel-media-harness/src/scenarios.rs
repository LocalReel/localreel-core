//! H0-H7 scenarios. Every scenario builds its own temporary DB/files, asserts
//! with a non-panicking [`Checker`] and returns a [`ScenarioReport`].

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use localreel_db::Database;
use localreel_media::{MediaFilter, MediaPageQuery, MediaService, MediaState, WorksService};
use localreel_media_contract::v1::{ProbeSnapshot, ProbeTrack};
use localreel_media_library::legacy_media_scope;
use localreel_media_library::MediaLibrary;
use localreel_media_scanner::{MediaScanner, Scanner};
use localreel_storage_local::{LocalStorage, MediaUri, Storage};
use serde_json::Value;

use crate::support::{
    add_source, apply_batch, candidate, candidate_for, candidate_scan, env, facade_scan,
    id_by_filename, jobs_of_kind, media_jobs, media_plan, media_rows, metadata_rows,
    migration_rows, raw_bytes, read_page, run_job, run_scan_job, scan_issue_rows, scan_run_rows,
    schema_rows, seed_state, seed_track, seed_variant, source_rows, spy_candidate, state_rows,
    storage_read_bytes, table_counts, track_rows, variant_rows, works_service, Checker, JobRun,
    MediaRow, MockEntry, MockStorage, Profile, SpyScanner,
};

// ---------------------------------------------------------------------------
// H0: selected profile smoke
// ---------------------------------------------------------------------------

pub fn h0_profile(profile: Profile) -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let detail = match profile {
        Profile::Facade => {
            let e = env(
                &files(&[("movie.mp4", b"movie"), ("Show/ep01.mp4", b"episode-1")]),
                false,
            );
            let source = MediaService::new(e.db.clone())
                .add_source(e.root.to_str().unwrap())
                .expect("add source");
            let scan = facade_scan(&e.db, &source);
            c.eq(&scan.status.as_str(), &"completed", "facade scan status");
            c.eq(&scan.added, &2, "facade added");
            c.eq(
                &read_page(&e.db, MediaFilter::All).1,
                &2,
                "facade reads media",
            );
            c.eq(
                &works_service(&e.db).list_works(1, None).unwrap().len(),
                &2,
                "facade works",
            );
            format!(
                "profile=facade added={} page_total={} works={} scan_runs={}",
                scan.added,
                read_page(&e.db, MediaFilter::All).1,
                works_service(&e.db).list_works(1, None).unwrap().len(),
                scan_run_rows(&e.db).len()
            )
        }
        Profile::Candidate => {
            let e = env(
                &files(&[("movie.mp4", b"movie"), ("Show/ep01.mp4", b"episode-1")]),
                false,
            );
            let source = add_source(&e.db, &e.root);
            let scan = candidate_scan(&e.db, &source, &e.root);
            c.eq(&scan.status.as_str(), &"completed", "candidate scan status");
            c.eq(&scan.added, &2, "candidate added");
            c.eq(&media_rows(&e.db).len(), &2, "candidate media rows");
            c.eq(
                &read_page(&e.db, MediaFilter::All).1,
                &2,
                "library reads media",
            );
            c.eq(
                &works_service(&e.db).list_works(1, None).unwrap().len(),
                &2,
                "candidate works",
            );
            format!(
                "profile=candidate added={} media_rows={} page_total={} works={}",
                scan.added,
                media_rows(&e.db).len(),
                read_page(&e.db, MediaFilter::All).1,
                works_service(&e.db).list_works(1, None).unwrap().len()
            )
        }
        Profile::Alt => {
            let e = env(
                &files(&[("movie.mp4", b"movie"), ("Show/ep01.mp4", b"episode-1")]),
                false,
            );
            let source = add_source(&e.db, &e.root);
            let baseline = candidate_scan(&e.db, &source, &e.root);
            c.eq(&baseline.added, &2, "alt baseline added");
            let before = media_rows(&e.db);
            let (library, _) = candidate(&e.db);
            let (spy, alt_scanner) = spy_candidate(&e.db, library);
            let counting = Arc::new(SpyScanner::new(Arc::new(alt_scanner) as Arc<dyn Scanner>));
            let storage = LocalStorage::new([e.root.clone()]).unwrap();
            let scan = counting
                .scan_source(&source, &storage, &AtomicBool::new(false))
                .unwrap();
            c.eq(&scan.unchanged, &2, "alt scan unchanged");
            c.eq(
                &counting.scan_calls.load(Ordering::Relaxed),
                &1,
                "alt provider called once",
            );
            c.eq(
                &spy.apply_calls(),
                &1,
                "alt applied via library DiscoveryApply once",
            );
            c.eq(
                &media_rows(&e.db),
                &before,
                "alt scan kept media rows identical",
            );
            format!(
                "profile=alt baseline_added={} alt_scan_calls={} apply_batches={} media_rows={}",
                baseline.added,
                counting.scan_calls.load(Ordering::Relaxed),
                spy.apply_calls(),
                media_rows(&e.db).len()
            )
        }
        Profile::NoScanner => {
            let e = env(
                &files(&[("movie.mp4", b"movie"), ("Show/ep01.mp4", b"episode-1")]),
                true,
            );
            let source = add_source(&e.db, &e.root);
            let baseline = candidate_scan(&e.db, &source, &e.root);
            c.eq(&baseline.added, &2, "no-scanner baseline added");
            let jobs = media_jobs(&e, None);
            let run = run_scan_job(&e, &jobs, source.id, false);
            let result = job_result(&run);
            c.eq(
                &result["code"].as_str(),
                &Some("media_scanner_unavailable"),
                "no-scanner job code",
            );
            c.eq(
                &read_page(&e.db, MediaFilter::All).1,
                &2,
                "no-scanner reads old entries",
            );
            format!(
                "profile=no-scanner baseline_added={} job_status={} job_code={} media_rows={}",
                baseline.added,
                result["status"].as_str().unwrap_or("?"),
                result["code"].as_str().unwrap_or("?"),
                media_rows(&e.db).len()
            )
        }
        Profile::NoLibrary => {
            let e = env(&files(&[("a.mp4", b"direct-bytes")]), false);
            let _source = add_source(&e.db, &e.root);
            let before = table_counts(&e.db);
            let error = MediaScanner::assemble(e.db.clone(), None).unwrap_err();
            c.eq(
                &error.code,
                &"media_library_unavailable",
                "no-library assembly code",
            );
            c.eq(
                &table_counts(&e.db),
                &before,
                "no-library assembly writes nothing",
            );
            c.eq(
                &storage_read_bytes(&e.root, "a.mp4"),
                &b"direct-bytes".to_vec(),
                "direct read works without a library",
            );
            format!(
                "profile=no-library code={} direct_read_bytes={} db_writes=0",
                error.code,
                storage_read_bytes(&e.root, "a.mp4").len()
            )
        }
    };
    c.finish("H0-profile", detail)
}

// ---------------------------------------------------------------------------
// H1: facade vs candidate scan/apply field parity
// ---------------------------------------------------------------------------

fn files<'a>(items: &'a [(&'a str, &'a [u8])]) -> Vec<(&'a str, &'a [u8])> {
    items.to_vec()
}

fn normalized_media(rows: &[MediaRow]) -> Vec<MediaRow> {
    rows.iter()
        .map(|row| {
            let mut row = row.clone();
            row.uid.clear();
            row.created_at = 0;
            row.updated_at = 0;
            row
        })
        .collect()
}

fn job_result(run: &JobRun) -> Value {
    serde_json::from_str(run.job.result.as_deref().unwrap_or("null")).unwrap_or(Value::Null)
}

type ScanRunSummary = (i64, String, String, i64, i64, i64, i64, i64, i64);

fn scan_run_summary(db: &Database) -> Vec<ScanRunSummary> {
    scan_run_rows(db)
        .into_iter()
        .map(|row| {
            (
                row.1, row.2, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
            )
        })
        .collect()
}

pub fn h1_parity() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("library");
    std::fs::create_dir_all(root.join("Show")).unwrap();
    std::fs::write(root.join("movie.mp4"), b"movie").unwrap();
    std::fs::write(root.join("Show/ep01.mp4"), b"episode-1").unwrap();
    std::fs::write(root.join("Show/ep02.mkv"), b"episode-2").unwrap();
    std::fs::write(root.join("notes.txt"), b"notes").unwrap();
    let root = root.canonicalize().unwrap();

    let dir_a = tempfile::tempdir().unwrap();
    let db_a = Database::open(dir_a.path().join("facade.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db_a, "media", legacy_media_scope::list()).unwrap();
    let source_a = add_source(&db_a, &root);

    let dir_b = tempfile::tempdir().unwrap();
    let db_b = Database::open(dir_b.path().join("candidate.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db_b, "media", legacy_media_scope::list()).unwrap();
    let source_b = add_source(&db_b, &root);

    c.eq(&source_a.id, &source_b.id, "same source id");
    c.eq(&source_a.uri, &source_b.uri, "same source uri");

    let facade = facade_scan(&db_a, &source_a);
    let candidate = candidate_scan(&db_b, &source_b, &root);
    c.eq(
        &facade.clone(),
        &candidate.clone(),
        "ScanDiscovery fields match",
    );
    c.eq(&facade.status.as_str(), &"completed", "H1 facade status");
    c.eq(&facade.added, &3, "H1 added=3 (txt filtered)");
    c.eq(&facade.discovered, &3, "H1 discovered=3");

    let rows_a = media_rows(&db_a);
    let rows_b = media_rows(&db_b);
    c.eq(&rows_a.len(), &3, "H1 facade media rows");
    c.eq(&rows_b.len(), &3, "H1 candidate media rows");
    c.eq(
        &normalized_media(&rows_a),
        &normalized_media(&rows_b),
        "H1 media rows match on all fields except uid/created_at/updated_at",
    );
    for (a, b) in rows_a.iter().zip(rows_b.iter()) {
        c.check(!a.uid.is_empty() && !b.uid.is_empty(), "H1 uid non-empty");
        c.check(
            (a.created_at - b.created_at).abs() <= 2,
            "H1 created_at within 2s",
        );
        c.check(
            (a.updated_at - b.updated_at).abs() <= 2,
            "H1 updated_at within 2s",
        );
    }
    let ids_a = id_by_filename(&db_a);
    let ids_b = id_by_filename(&db_b);
    c.eq(&ids_a, &ids_b, "H1 ids follow the same traversal order");
    c.eq(
        &ids_a.keys().cloned().collect::<BTreeSet<_>>(),
        &["ep01.mp4", "ep02.mkv", "movie.mp4"]
            .into_iter()
            .map(str::to_string)
            .collect::<BTreeSet<_>>(),
        "H1 all three candidates got ids",
    );
    c.eq(
        &scan_run_summary(&db_a),
        &scan_run_summary(&db_b),
        "H1 scan_runs counts/status match",
    );
    let runs_a = scan_run_rows(&db_a);
    let runs_b = scan_run_rows(&db_b);
    c.check(
        (runs_a[0].3.unwrap_or(0) - runs_b[0].3.unwrap_or(0)).abs() <= 2,
        "H1 finished_at within 2s",
    );
    // Field-level spot checks on the derived series columns.
    let ep01 = rows_b
        .iter()
        .find(|row| row.filename == "ep01.mp4")
        .unwrap();
    c.eq(
        &ep01.series_title.as_deref(),
        &Some("Show"),
        "H1 series title",
    );
    c.eq(&ep01.episode, &Some(1), "H1 episode");
    c.eq(&ep01.series_rev, &2, "H1 series_rev");
    let movie = rows_b
        .iter()
        .find(|row| row.filename == "movie.mp4")
        .unwrap();
    c.eq(&movie.series_key, &None, "H1 root file is not a show");
    c.eq(&movie.title.as_deref(), &Some("movie"), "H1 derive_title");

    // Second scan on both: unchanged, no new rows, ids/uids stable.
    let ids_before = id_by_filename(&db_b);
    let uids_before: Vec<(i64, String)> = rows_b.iter().map(|r| (r.id, r.uid.clone())).collect();
    let facade2 = facade_scan(&db_a, &source_a);
    let candidate2 = candidate_scan(&db_b, &source_b, &root);
    c.eq(&facade2.added, &0, "H1 facade rescan added=0");
    c.eq(&candidate2.added, &0, "H1 candidate rescan added=0");
    c.eq(&facade2.unchanged, &3, "H1 facade rescan unchanged");
    c.eq(&candidate2.unchanged, &3, "H1 candidate rescan unchanged");
    c.eq(&candidate2.missing, &0, "H1 candidate rescan missing=0");
    c.eq(&media_rows(&db_b).len(), &3, "H1 rescan adds no rows");
    c.eq(&id_by_filename(&db_b), &ids_before, "H1 rescan keeps ids");
    c.eq(
        &media_rows(&db_b)
            .iter()
            .map(|r| (r.id, r.uid.clone()))
            .collect::<Vec<_>>(),
        &uids_before,
        "H1 rescan keeps uids",
    );

    c.finish(
        "H1-scan-apply-parity",
        format!(
            "facade_added={} candidate_added={} ids_equal=true unchanged_rescan=3 media_rows=3",
            facade.added, candidate.added
        ),
    )
}

// ---------------------------------------------------------------------------
// H2: stop-scanning still reads old entries; structured job failure; re-enable
// ---------------------------------------------------------------------------

pub fn h2_stop_scanning() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let e = env(
        &files(&[("ep.mp4", b"episode-one"), ("Show/s02.mp4", b"episode-two")]),
        true,
    );
    let source = add_source(&e.db, &e.root);
    let baseline = candidate_scan(&e.db, &source, &e.root);
    c.eq(&baseline.added, &2, "H2 baseline added");
    let ids = id_by_filename(&e.db);
    let ep_id = ids["ep.mp4"];
    let show_id = ids["s02.mp4"];

    // The T19 owner writes user state; the library only reads it.
    MediaService::new(e.db.clone())
        .save_state(&MediaState {
            user_id: 1,
            media_id: ep_id,
            liked: true,
            favorite: true,
            position: 42.0,
            duration: 100.0,
            updated_at: 0,
        })
        .unwrap();
    let media_before = media_rows(&e.db);
    let state_before = state_rows(&e.db);
    let runs_before = scan_run_rows(&e.db);
    let sources_before = source_rows(&e.db);

    // --- scanner removed from the assembly: scan_source returns structured failure
    let jobs = media_jobs(&e, None);
    let run = run_scan_job(&e, &jobs, source.id, false);
    let result = job_result(&run);
    c.eq(&run.job.kind.as_str(), &"scan_source", "H2 job kind");
    c.eq(
        &run.job.status.as_str(),
        &"succeeded",
        "H2 job succeeds with a structured failed outcome",
    );
    c.eq(
        &result["status"].as_str(),
        &Some("failed"),
        "H2 result status=failed",
    );
    c.eq(
        &result["code"].as_str(),
        &Some("media_scanner_unavailable"),
        "H2 result code=media_scanner_unavailable",
    );
    c.eq(
        &result["source_id"].as_i64(),
        &Some(source.id),
        "H2 result names the source",
    );
    c.check(
        result["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "H2 result carries a message",
    );
    c.check(
        jobs_of_kind(&run.jobs, "probe_media").is_empty(),
        "H2 no probe jobs enqueued",
    );
    c.eq(&media_rows(&e.db), &media_before, "H2 job writes no media");
    c.eq(
        &scan_run_rows(&e.db),
        &runs_before,
        "H2 job writes no scan_runs",
    );
    c.eq(
        &scan_issue_rows(&e.db),
        &Vec::new(),
        "H2 job writes no scan_issues",
    );
    c.eq(&state_rows(&e.db), &state_before, "H2 job writes no state");
    c.eq(
        &source_rows(&e.db),
        &sources_before,
        "H2 job writes no sources",
    );

    // --- old entries stay readable through the facade/library read models
    let (all, total) = read_page(&e.db, MediaFilter::All);
    c.eq(&total, &2, "H2 page total");
    c.eq(&all.len(), &2, "H2 page items");
    c.check(all.iter().any(|m| m.id == ep_id), "H2 page has old ep id");
    c.eq(
        &read_page(&e.db, MediaFilter::Favorites).1,
        &1,
        "H2 favorites filter reads old state",
    );
    c.eq(
        &read_page(&e.db, MediaFilter::Continue).1,
        &1,
        "H2 continue filter reads old state",
    );
    let service = MediaService::new(e.db.clone());
    let (feed, feed_total) = service.feed(1, 10, 0).unwrap();
    c.eq(&feed_total, &2, "H2 feed total");
    c.check(
        feed.iter().any(|item| item.id == ep_id),
        "H2 feed has old ep",
    );
    c.check(
        feed.iter().any(|item| item.favorite),
        "H2 feed reads favorite",
    );
    let series = service.list_series(1).unwrap();
    c.eq(&series.len(), &1, "H2 series still listed");
    c.eq(&series[0].title.as_str(), &"Show", "H2 series title");
    let detail = service.series_detail(1, &series[0].id).unwrap().unwrap();
    c.eq(&detail.1.len(), &1, "H2 series detail");
    let (folders, clips, _) = service.library_folders(1).unwrap();
    c.eq(&clips, &2, "H2 folder clips");
    c.check(
        folders.iter().any(|folder| folder.path == "Show"),
        "H2 Show folder present",
    );
    let works = WorksService::new(e.db.clone()).list_works(1, None).unwrap();
    c.eq(&works.len(), &2, "H2 works readable");
    c.eq(
        &service.get_media(ep_id).unwrap().unwrap().id,
        &ep_id,
        "H2 get_media",
    );
    let history = service.list_scan_runs(10).unwrap();
    c.eq(
        &history.len(),
        &1,
        "H2 scan history readable without a scanner",
    );
    c.eq(
        &history[0].id,
        &baseline.run_id,
        "H2 history is the baseline run",
    );
    c.eq(
        &state_rows(&e.db),
        &state_before,
        "H2 reads never write state",
    );
    c.eq(
        &media_rows(&e.db),
        &media_before,
        "H2 reads never write media",
    );

    // --- re-enabling the scanner: the real job path restores a false missing
    std::fs::remove_file(e.root.join("ep.mp4")).unwrap();
    let (_library, scanner) = candidate(&e.db);
    let jobs_on = media_jobs(&e, Some(Arc::new(scanner) as Arc<dyn Scanner>));
    let removed = run_scan_job(&e, &jobs_on, source.id, false);
    let removed_result = job_result(&removed);
    c.eq(
        &removed.job.status.as_str(),
        &"succeeded",
        "H2 re-enabled scan job succeeded",
    );
    c.eq(
        &removed_result["status"].as_str(),
        &Some("completed"),
        "H2 re-enabled result completed",
    );
    c.eq(
        &removed_result["missing"].as_u64(),
        &Some(1),
        "H2 removed file marked missing",
    );
    c.eq(
        &removed_result["added"].as_u64(),
        &Some(0),
        "H2 re-enabled scan adds nothing",
    );
    c.check(
        service
            .get_media(ep_id)
            .unwrap()
            .unwrap()
            .missing_at
            .is_some(),
        "H2 ep row marked missing",
    );
    c.eq(
        &service.get_media(show_id).unwrap().unwrap().missing_at,
        &None,
        "H2 seen row stays present",
    );

    // Put the file back (same bytes; mtime may differ and cause an update).
    std::fs::write(e.root.join("ep.mp4"), b"episode-one").unwrap();
    let restored = run_scan_job(&e, &jobs_on, source.id, false);
    let restored_result = job_result(&restored);
    c.eq(
        &restored_result["missing"].as_u64(),
        &Some(0),
        "H2 restoring scan missing=0",
    );
    let restored_row = service.get_media(ep_id).unwrap().unwrap();
    c.eq(&restored_row.id, &ep_id, "H2 restored row keeps id");
    c.eq(
        &restored_row.missing_at,
        &None,
        "H2 restored row clears missing",
    );
    let state_after = state_rows(&e.db);
    c.eq(&state_after.len(), &1, "H2 state row still present");
    c.eq(
        &(
            state_after[0].0,
            state_after[0].1,
            state_after[0].3,
            state_after[0].4,
        ),
        &(ep_id, 1, 1, 42.0),
        "H2 favorite/progress preserved",
    );
    c.eq(
        &scan_run_rows(&e.db).len(),
        &(runs_before.len() + 2),
        "H2 two enabled scan job runs recorded (removed + restored)",
    );

    c.finish(
        "H2-stop-scanning",
        format!(
            "job_code=media_scanner_unavailable probe_jobs=0 page_total={} feed_total={} works={} restored_missing=0 state_preserved=true",
            total, feed_total, works.len()
        ),
    )
}

// ---------------------------------------------------------------------------
// H3: replace scanner provider; single active provider; no duplicate tasks/rows
// ---------------------------------------------------------------------------

pub fn h3_provider_replacement() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let e = env(&files(&[("a.mp4", b"aaaa"), ("Show/b.mp4", b"bbbb")]), true);
    let source = add_source(&e.db, &e.root);
    let baseline = candidate_scan(&e.db, &source, &e.root);
    c.eq(&baseline.added, &2, "H3 candidate baseline added");
    let rows_before = media_rows(&e.db);
    let ids_before = id_by_filename(&e.db);
    let runs_before = scan_run_rows(&e.db).len();

    // Alt provider: a counting scanner whose discovery still applies through the
    // library's DiscoveryApply (spy records exactly one batch).
    let (library, _) = candidate(&e.db);
    let (spy_library, alt_scanner) = spy_candidate(&e.db, library);
    let counting = Arc::new(SpyScanner::new(Arc::new(alt_scanner) as Arc<dyn Scanner>));
    let jobs = media_jobs(&e, Some(counting.clone() as Arc<dyn Scanner>));
    let run = run_scan_job(&e, &jobs, source.id, true);

    c.check(
        run.deduped_same_id,
        "H3 duplicate enqueue dedupes to the same job id",
    );
    c.eq(
        &run.active_before_run,
        &1,
        "H3 exactly one active scan job before the worker runs",
    );
    c.eq(
        &run.kinds
            .iter()
            .filter(|kind| kind.as_str() == "scan_source")
            .count(),
        &1,
        "H3 scan_source registered once",
    );
    c.eq(
        &run.job.status.as_str(),
        &"succeeded",
        "H3 alt scan job succeeded",
    );
    let result = job_result(&run);
    c.eq(
        &result["status"].as_str(),
        &Some("completed"),
        "H3 alt scan result completed",
    );
    c.eq(
        &result["unchanged"].as_u64(),
        &Some(2),
        "H3 alt scan unchanged=2",
    );
    c.eq(&result["added"].as_u64(), &Some(0), "H3 alt scan added=0");
    c.eq(
        &result["missing"].as_u64(),
        &Some(0),
        "H3 alt scan missing=0",
    );
    c.eq(
        &counting.scan_calls.load(Ordering::Relaxed),
        &1,
        "H3 only the active alt provider ran",
    );
    c.eq(
        &spy_library.apply_calls(),
        &1,
        "H3 alt applied through the library once",
    );
    c.eq(
        &spy_library.batches.lock().unwrap()[0].candidates.len(),
        &2,
        "H3 batch carried both candidates",
    );
    c.check(
        spy_library.get_source_calls.load(Ordering::Relaxed) >= 1,
        "H3 scanner validated the source through the library",
    );
    let scan_jobs = jobs_of_kind(&run.jobs, "scan_source");
    c.eq(&scan_jobs.len(), &1, "H3 one scan_source job row remains");
    c.eq(
        &media_rows(&e.db),
        &rows_before,
        "H3 media rows/ids/uids unchanged",
    );
    c.eq(&id_by_filename(&e.db), &ids_before, "H3 ids unchanged");
    c.eq(
        &scan_run_rows(&e.db).len(),
        &(runs_before + 1),
        "H3 one new run row",
    );
    c.eq(&scan_issue_rows(&e.db), &Vec::new(), "H3 no issues");
    c.eq(&state_rows(&e.db), &Vec::new(), "H3 no state writes");

    // Switch back to the candidate provider: idempotent, nothing duplicated.
    let back = candidate_scan(&e.db, &source, &e.root);
    c.eq(&back.unchanged, &2, "H3 back-to-candidate unchanged=2");
    c.eq(&back.added, &0, "H3 back-to-candidate added=0");
    c.eq(
        &media_rows(&e.db),
        &rows_before,
        "H3 back-to-candidate keeps rows identical",
    );
    c.eq(
        &scan_run_rows(&e.db).len(),
        &(runs_before + 2),
        "H3 back-to-candidate adds one run",
    );

    c.finish(
        "H3-provider-replacement",
        format!(
            "dedupe_same_id=true active_scan_jobs=1 alt_scan_calls={} apply_batches={} media_rows={}",
            counting.scan_calls.load(Ordering::Relaxed),
            spy_library.apply_calls(),
            rows_before.len()
        ),
    )
}

// ---------------------------------------------------------------------------
// H4: library removed -> structured unavailable, no writes, direct storage read
// ---------------------------------------------------------------------------

pub fn h4_library_removed() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let payload: &[u8] = b"direct-bytes-123";
    let e = env(&files(&[("a.mp4", payload)]), false);
    let source = add_source(&e.db, &e.root);
    let baseline = candidate_scan(&e.db, &source, &e.root);
    c.eq(&baseline.added, &1, "H4 baseline added");
    let media_id = media_rows(&e.db)[0].id;
    seed_state(&e.db, media_id, 1, true, 12.0);
    seed_variant(&e.db, media_id, "transcode", "default", "old.mp4");
    seed_track(&e.db, media_id, 1, "aac");

    let counts_before = table_counts(&e.db);
    let media_before = media_rows(&e.db);
    let state_before = state_rows(&e.db);
    let variants_before = variant_rows(&e.db);
    let tracks_before = track_rows(&e.db);
    let sources_before = source_rows(&e.db);
    let runs_before = scan_run_rows(&e.db);
    let raw_before = raw_bytes(&e.root, "a.mp4");
    let storage_before = storage_read_bytes(&e.root, "a.mp4");

    // With the library removed there is no way to construct a scanner from the
    // assembly; the structured failure code is `media_library_unavailable`.
    let error = MediaScanner::assemble(e.db.clone(), None).unwrap_err();
    c.eq(
        &error.code,
        &"media_library_unavailable",
        "H4 assembly error code",
    );
    c.check(
        error.to_string().contains("media_library_unavailable"),
        "H4 error text carries the code",
    );
    c.eq(
        &table_counts(&e.db),
        &counts_before,
        "H4 assembly attempt writes nothing",
    );
    c.eq(&media_rows(&e.db), &media_before, "H4 media rows untouched");
    c.eq(&state_rows(&e.db), &state_before, "H4 state rows untouched");
    c.eq(
        &variant_rows(&e.db),
        &variants_before,
        "H4 variant rows untouched",
    );
    c.eq(
        &track_rows(&e.db),
        &tracks_before,
        "H4 track rows untouched",
    );
    c.eq(&source_rows(&e.db), &sources_before, "H4 sources untouched");
    c.eq(
        &scan_run_rows(&e.db),
        &runs_before,
        "H4 scan history untouched",
    );

    // T03 / storage-local direct read still works without any database use.
    let local = LocalStorage::new([e.root.clone()]).unwrap();
    let stat = local.stat(&MediaUri::Local(e.root.join("a.mp4"))).unwrap();
    c.eq(
        &(stat.size as usize),
        &payload.len(),
        "H4 storage stat works without a DB",
    );
    c.eq(
        &storage_read_bytes(&e.root, "a.mp4"),
        &raw_before.clone(),
        "H4 storage-local bytes unchanged",
    );
    c.eq(
        &raw_bytes(&e.root, "a.mp4"),
        &payload.to_vec(),
        "H4 raw file bytes unchanged",
    );
    c.eq(&raw_before, &payload.to_vec(), "H4 payload matches");
    c.eq(
        &storage_before,
        &payload.to_vec(),
        "H4 pre-attempt read matches",
    );

    c.finish(
        "H4-library-removed",
        format!(
            "code=media_library_unavailable direct_read_bytes={} media_rows={} writes=0",
            raw_before.len(),
            media_before.len()
        ),
    )
}

// ---------------------------------------------------------------------------
// H5: T02 invariants
// ---------------------------------------------------------------------------

fn probe_of(duration: f64, tracks: usize) -> ProbeSnapshot {
    ProbeSnapshot {
        duration: Some(duration),
        width: Some(1920),
        height: Some(1080),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        bitrate: Some(1_000_000),
        tracks: (0..tracks)
            .map(|index| ProbeTrack {
                stream_index: index as i64 + 1,
                format: Some("aac".into()),
                language: Some("eng".into()),
                title: None,
                channels: Some(2),
                is_default: index == 0,
                is_forced: false,
            })
            .collect(),
    }
}

fn local_mock_entry(root: &Path, relative: &str, size: u64, modified: i64) -> MockEntry {
    let path = root.join(relative);
    MockEntry::Entry(localreel_storage_local::StorageEntry {
        uri: MediaUri::Local(path.clone()).to_uri(),
        name: path.file_name().unwrap().to_string_lossy().into_owned(),
        is_dir: false,
        size,
        modified: Some(modified),
    })
}

pub fn h5_t02_invariants() -> crate::support::ScenarioReport {
    let mut c = Checker::new();

    // (a) A probe failure (missing input) never writes missing_at/deletes rows.
    {
        let e = env(&[], true);
        let source = add_source(&e.db, &e.root);
        let ghost = candidate_for(&e.root, "ghost.mp4", 5, 10);
        apply_batch(&e.db, &source, vec![ghost]);
        let media_id = media_rows(&e.db)[0].id;
        let before = media_rows(&e.db);
        let jobs = media_jobs(&e, None);
        let run = run_job(
            &e.db,
            &jobs,
            "probe_media",
            &serde_json::json!({ "media_id": media_id }),
            Some(&format!("probe:{media_id}")),
            false,
        );
        c.eq(
            &run.job.status.as_str(),
            &"failed",
            "H5 probe failure job failed",
        );
        c.check(
            run.job
                .error
                .as_deref()
                .is_some_and(|error| error.contains("media file is missing")),
            "H5 probe failure error mentions the missing input",
        );
        c.eq(
            &media_rows(&e.db),
            &before,
            "H5 probe failure writes nothing (no missing_at)",
        );
        c.eq(
            &media_rows(&e.db)[0].missing_at,
            &None,
            "H5 probe failure keeps row present",
        );
        c.eq(
            &media_rows(&e.db).len(),
            &1,
            "H5 probe failure deletes no row",
        );
    }

    // (b) Cancellation never upserts or marks missing.
    {
        let e = env(&files(&[("a.mp4", b"aaaa")]), false);
        let source = add_source(&e.db, &e.root);
        let (_library, scanner) = candidate(&e.db);
        // cancel before the walk
        let cancel = AtomicBool::new(true);
        let storage = MockStorage::new(vec![local_mock_entry(&e.root, "a.mp4", 4, 10)]);
        let discovery = scanner.scan_source(&source, &storage, &cancel).unwrap();
        c.eq(
            &discovery.status.as_str(),
            &"canceled",
            "H5 cancel-before status",
        );
        c.eq(&discovery.added, &0, "H5 cancel-before adds nothing");
        c.eq(
            &media_rows(&e.db).len(),
            &0,
            "H5 cancel-before writes no media",
        );
        // cancel after the first entry
        let cancel = Arc::new(AtomicBool::new(false));
        let mut storage = MockStorage::new(vec![
            local_mock_entry(&e.root, "a.mp4", 4, 10),
            local_mock_entry(&e.root, "b.mp4", 4, 10),
        ]);
        storage.cancel_after_first = Some(cancel.clone());
        let discovery = scanner
            .scan_source(&source, &storage, cancel.as_ref())
            .unwrap();
        c.eq(
            &discovery.status.as_str(),
            &"canceled",
            "H5 cancel-mid status",
        );
        c.eq(
            &discovery.discovered,
            &1,
            "H5 cancel-mid reports collected candidates",
        );
        c.eq(&discovery.added, &0, "H5 cancel-mid adds nothing");
        c.eq(
            &media_rows(&e.db).len(),
            &0,
            "H5 cancel-mid writes no media",
        );
        c.eq(&scan_run_rows(&e.db).len(), &2, "H5 canceled runs recorded");
        c.check(
            scan_run_rows(&e.db).iter().all(|run| run.4 == "canceled"),
            "H5 both runs canceled",
        );
    }

    // (c) Incomplete traversal: seen candidates upsert, nothing marked missing.
    {
        let e = env(&files(&[("a.mp4", b"aaaa"), ("b.mp4", b"bbbb")]), false);
        let source = add_source(&e.db, &e.root);
        let seeded = candidate_for(&e.root, "c.mp4", 4, 10);
        apply_batch(&e.db, &source, vec![seeded]);
        let (_library, scanner) = candidate(&e.db);
        let storage = MockStorage::new(vec![
            local_mock_entry(&e.root, "a.mp4", 4, 10),
            MockEntry::Error("cannot read directory entry: denied".into()),
            local_mock_entry(&e.root, "b.mp4", 4, 10),
        ]);
        let discovery = scanner
            .scan_source(&source, &storage, &AtomicBool::new(false))
            .unwrap();
        c.eq(
            &discovery.status.as_str(),
            &"completed_with_errors",
            "H5 incomplete status",
        );
        c.eq(&discovery.discovered, &2, "H5 incomplete discovered");
        c.eq(
            &discovery.added,
            &2,
            "H5 incomplete upserts seen candidates",
        );
        c.eq(
            &discovery.missing,
            &0,
            "H5 incomplete marks nothing missing",
        );
        c.eq(&discovery.failed, &1, "H5 incomplete records one issue");
        let rows = media_rows(&e.db);
        c.eq(&rows.len(), &3, "H5 incomplete keeps unseen seeded row");
        c.check(
            rows.iter().all(|row| row.missing_at.is_none()),
            "H5 no row missing after incomplete walk",
        );
        let issues = scan_issue_rows(&e.db);
        c.eq(&issues.len(), &1, "H5 one issue row");
        c.eq(
            &issues[0].3,
            &source.uri.clone(),
            "H5 issue path is the source uri",
        );
        c.check(
            issues[0].4.contains("failed to read directory entry"),
            "H5 issue message preserves the legacy text",
        );
    }

    // (d)+(e)+(f) late probe, missing/restore, fingerprint invalidation.
    {
        let e = env(&[], true);
        let source = add_source(&e.db, &e.root);
        let library = MediaLibrary::new(e.db.clone())
            .with_derived_state(Arc::new(localreel_media::MediaDerivedState));
        let (_library2, scanner) = candidate(&e.db);
        let entry_100 = local_mock_entry(&e.root, "Show/ep.mp4", 10, 100);
        let storage = MockStorage::new(vec![entry_100.clone()]);
        let first = scanner
            .scan_source(&source, &storage, &AtomicBool::new(false))
            .unwrap();
        c.eq(&first.added, &1, "H5 seed scan added");
        let media_id = media_rows(&e.db)[0].id;
        let current = library.get_media(media_id).unwrap().unwrap();
        let applied = library
            .apply_probe_report(&current, &probe_of(60.0, 2))
            .unwrap();
        c.check(applied.applied, "H5 probe applied");
        c.eq(
            &applied.tracks_written,
            &2,
            "H5 probe wrote two embedded tracks",
        );
        library.set_thumbnail(media_id, "thumb.jpg").unwrap();
        seed_variant(&e.db, media_id, "transcode", "default", "old.mp4");
        seed_state(&e.db, media_id, 1, true, 30.0);

        // Late probe after a complete empty scan marked the row missing.
        let empty = MockStorage::new(Vec::new());
        let removed = scanner
            .scan_source(&source, &empty, &AtomicBool::new(false))
            .unwrap();
        c.eq(&removed.missing, &1, "H5 true removal marks missing");
        c.eq(
            &media_rows(&e.db)[0].missing_at.is_some(),
            &true,
            "H5 row carries missing_at",
        );
        let tracks_before = track_rows(&e.db);
        let late = library
            .apply_probe_report(&current, &probe_of(9.0, 5))
            .unwrap();
        c.check(!late.applied, "H5 late probe rejected");
        c.eq(&late.tracks_written, &0, "H5 late probe writes no tracks");
        c.eq(
            &track_rows(&e.db),
            &tracks_before,
            "H5 late probe leaves tracks untouched",
        );
        let after_late = library.get_media(media_id).unwrap().unwrap();
        c.eq(
            &after_late.duration,
            &Some(60.0),
            "H5 late probe cannot overwrite metadata",
        );
        c.check(
            after_late.missing_at.is_some(),
            "H5 late probe keeps missing marker",
        );
        c.eq(
            &library.probe_candidate_ids(source.id).unwrap(),
            &Vec::<i64>::new(),
            "H5 missing rows are not probe candidates",
        );
        // Missing rows keep state/variants/tracks.
        c.eq(&state_rows(&e.db).len(), &1, "H5 removal keeps state");
        c.eq(&variant_rows(&e.db).len(), &1, "H5 removal keeps variants");
        c.eq(&track_rows(&e.db).len(), &2, "H5 removal keeps tracks");

        // Restoring the same fingerprint clears missing and keeps everything.
        let restored = scanner
            .scan_source(&source, &storage, &AtomicBool::new(false))
            .unwrap();
        c.eq(&restored.missing, &0, "H5 restore missing=0");
        c.eq(&restored.unchanged, &1, "H5 restore unchanged");
        let restored_row = library.get_media(media_id).unwrap().unwrap();
        c.eq(&restored_row.id, &media_id, "H5 restore keeps id");
        c.eq(&restored_row.missing_at, &None, "H5 restore clears missing");
        c.eq(
            &restored_row.duration,
            &Some(60.0),
            "H5 restore keeps probe metadata",
        );
        c.eq(&state_rows(&e.db).len(), &1, "H5 restore keeps state");
        c.eq(&variant_rows(&e.db).len(), &1, "H5 restore keeps variants");
        c.eq(&track_rows(&e.db).len(), &2, "H5 restore keeps tracks");
        c.eq(
            &library.probe_candidate_ids(source.id).unwrap(),
            &Vec::<i64>::new(),
            "H5 restored probed row needs no more probe",
        );

        // Fingerprint change invalidates variants/tracks and resets probe fields.
        let changed = local_mock_entry(&e.root, "Show/ep.mp4", 11, 101);
        let changed_storage = MockStorage::new(vec![changed]);
        let report = scanner
            .scan_source(&source, &changed_storage, &AtomicBool::new(false))
            .unwrap();
        c.eq(&report.updated, &1, "H5 fingerprint change updated=1");
        c.eq(&report.missing, &0, "H5 fingerprint change missing=0");
        let changed_row = library.get_media(media_id).unwrap().unwrap();
        c.eq(&changed_row.file_size, &11, "H5 fingerprint stored");
        c.eq(&changed_row.duration, &None, "H5 probe fields reset");
        c.eq(&changed_row.video_codec, &None, "H5 codec reset");
        c.check(
            variant_rows(&e.db).is_empty(),
            "H5 fingerprint change invalidated variants via the port",
        );
        c.check(
            track_rows(&e.db).is_empty(),
            "H5 fingerprint change invalidated embedded tracks via the port",
        );
        c.eq(
            &state_rows(&e.db).len(),
            &1,
            "H5 fingerprint change keeps user state",
        );
        c.eq(
            &media_rows(&e.db)[0].id,
            &media_id,
            "H5 fingerprint change keeps id",
        );
    }

    c.finish(
        "H5-t02-invariants",
        "probe_failure_no_missing=true cancel_no_upsert=true incomplete_no_missing=true late_probe_rejected=true missing_preserves_state=true fingerprint_invalidation=true",
    )
}

// ---------------------------------------------------------------------------
// H6: legacy database migration / ID / state reconciliation
// ---------------------------------------------------------------------------

fn seed_paths(root: &Path, relative: &str) -> (String, String) {
    let uri = MediaUri::Local(root.join(relative)).to_uri();
    let canonical = match MediaUri::parse(&uri).unwrap() {
        MediaUri::Local(path) => path.to_string_lossy().into_owned(),
        _ => unreachable!(),
    };
    (uri, canonical)
}

fn fingerprint(root: &Path, relative: &str) -> (i64, i64) {
    let metadata = std::fs::metadata(root.join(relative)).unwrap();
    let modified = metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    (i64::try_from(metadata.len()).unwrap_or(i64::MAX), modified)
}

pub fn h6_legacy_migration() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path().join("library");
    std::fs::create_dir_all(root.join("Show")).unwrap();
    std::fs::write(root.join("movie.mp4"), b"movie").unwrap();
    std::fs::write(root.join("Show/ep01.mp4"), b"episode-1").unwrap();
    let root = root.canonicalize().unwrap();

    let old_dir = tempfile::tempdir().unwrap();
    let db = Database::open(old_dir.path().join("old.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "kernel", localreel_jobs::jobs::migrations()).unwrap();
    localreel_db::migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    let source = add_source(&db, &root);

    // Seed an old library: rows with ids 10/11, legacy uids, state, variant,
    // tracks, metadata, and an old scan run/issue.
    let movie_fp = fingerprint(&root, "movie.mp4");
    let ep_fp = fingerprint(&root, "Show/ep01.mp4");
    let (movie_uri, movie_path) = seed_paths(&root, "movie.mp4");
    let (ep_uri, ep_path) = seed_paths(&root, "Show/ep01.mp4");
    let ep_series = localreel_media::series::derive(&ep_path, "ep01.mp4");
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, width, height, file_size, modified_at, video_codec, audio_codec, bitrate, thumbnail_path, missing_at, created_at, updated_at, series_key, series_title, episode, is_extra, series_rev)
             VALUES (10, 'old-uid-10', ?1, ?2, ?3, 'movie.mp4', 'movie', NULL, NULL, NULL, ?4, ?5, NULL, NULL, NULL, NULL, NULL, 5, 7, NULL, NULL, NULL, 0, 2)",
            rusqlite::params![source.id, movie_uri, movie_path, movie_fp.0, movie_fp.1],
        )?;
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, width, height, file_size, modified_at, video_codec, audio_codec, bitrate, thumbnail_path, missing_at, created_at, updated_at, series_key, series_title, episode, is_extra, series_rev)
             VALUES (11, 'old-uid-11', ?1, ?2, ?3, 'ep01.mp4', 'ep01', NULL, NULL, NULL, ?4, ?5, NULL, NULL, NULL, NULL, NULL, 5, 7, ?6, ?7, ?8, 0, 2)",
            rusqlite::params![source.id, ep_uri, ep_path, ep_fp.0, ep_fp.1, ep_series.key, ep_series.title, ep_series.episode],
        )?;
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (10, 1, 1, 1, 42.0, 100.0, 50)",
            [],
        )?;
        connection.execute(
            "INSERT INTO media_variants (media_id, kind, preset, path, size, created_at, last_used_at)
             VALUES (10, 'transcode', 'default', 'old.mp4', 10, 1, 1)",
            [],
        )?;
        connection.execute(
            "INSERT INTO media_tracks (media_id, kind, source, stream_index, path, format, language, title, channels, is_default, is_forced, created_at)
             VALUES (10, 'audio', 'embedded', 1, NULL, 'aac', 'en', NULL, 2, 1, 0, 1)",
            [],
        )?;
        connection.execute(
            "INSERT INTO media_metadata (media_id, provider, provider_id, title, overview, poster_path, backdrop_path, release_date, vote_average, confidence, fetched_at)
             VALUES (10, 'tmdb', '603', 'Old Movie', NULL, '603.jpg', NULL, NULL, NULL, 1.0, 5)",
            [],
        )?;
        connection.execute(
            "INSERT INTO scan_runs (id, source_id, source_uri, started_at, finished_at, status, discovered, added, updated, unchanged, removed, failed)
             VALUES (1, ?1, ?2, 5, 6, 'completed', 2, 2, 0, 0, 0, 0)",
            rusqlite::params![source.id, source.uri],
        )?;
        connection.execute(
            "INSERT INTO scan_issues (id, run_id, source_id, path, message, created_at)
             VALUES (1, 1, ?1, ?2, 'legacy issue', 6)",
            rusqlite::params![source.id, source.uri],
        )?;
        Ok(())
    })
    .unwrap();

    let migrations_before = migration_rows(&db);
    let schema_before = schema_rows(&db);
    let media_before = media_rows(&db);
    let state_before = state_rows(&db);
    let variants_before = variant_rows(&db);
    let tracks_before = track_rows(&db);
    let metadata_before = metadata_rows(&db);
    let runs_before = scan_run_rows(&db);
    let issues_before = scan_issue_rows(&db);
    let sources_before = source_rows(&db);
    c.eq(&media_before.len(), &2, "H6 seeded media rows");
    c.eq(&runs_before.len(), &1, "H6 seeded scan run");

    // Unified plan on the old database: 0 migrations re-applied, nothing changes.
    let plan = media_plan();
    localreel_db::plan::validate_plan(&plan).unwrap();
    let report = plan.apply(&db).unwrap();
    c.eq(&report.applied(), &0, "H6 old DB re-applies 0 migrations");
    let kernel = report.streams.iter().find(|s| s.scope == "kernel").unwrap();
    let media = report.streams.iter().find(|s| s.scope == "media").unwrap();
    c.eq(
        &(kernel.before, kernel.after),
        &(1, 1),
        "H6 kernel/1 unchanged",
    );
    c.eq(
        &(media.before, media.after),
        &(12, 12),
        "H6 media/1..12 unchanged",
    );
    c.eq(
        &migration_rows(&db),
        &migrations_before,
        "H6 sys_migrations rows unchanged",
    );
    c.eq(&schema_rows(&db), &schema_before, "H6 schema unchanged");
    let second = plan.apply(&db).unwrap();
    c.eq(&second.applied(), &0, "H6 second plan run still 0");
    // The legacy re-export path applies nothing as well.
    localreel_db::migrations::apply(&db, "media", localreel_media::migrations::list()).unwrap();
    c.eq(
        &migration_rows(&db),
        &migrations_before,
        "H6 legacy list() re-export is a no-op",
    );

    // A fresh DB gets the same 13 migrations and the identical schema.
    let fresh_dir = tempfile::tempdir().unwrap();
    let fresh_db = Database::open(fresh_dir.path().join("fresh.db").to_str().unwrap(), 2).unwrap();
    let fresh_report = plan.apply(&fresh_db).unwrap();
    c.eq(
        &fresh_report.applied(),
        &13,
        "H6 fresh DB applies kernel/1 + media/12",
    );
    c.eq(
        &schema_rows(&fresh_db),
        &schema_before,
        "H6 fresh DB schema equals old DB schema",
    );

    // Candidate scan + reads on the old DB keep IDs, uids, state, variants,
    // tracks, metadata and the old history untouched.
    let scan = candidate_scan(&db, &source, &root);
    c.eq(
        &scan.status.as_str(),
        &"completed",
        "H6 candidate scan on old DB",
    );
    c.eq(&scan.unchanged, &2, "H6 old rows unchanged");
    c.eq(&scan.added, &0, "H6 no new rows");
    c.eq(&scan.missing, &0, "H6 no false missing");
    c.eq(
        &media_rows(&db),
        &media_before,
        "H6 media rows byte-identical after scan",
    );
    c.eq(
        &state_rows(&db),
        &state_before,
        "H6 state rows unchanged after scan",
    );
    c.eq(
        &variant_rows(&db),
        &variants_before,
        "H6 variant rows unchanged after scan",
    );
    c.eq(
        &track_rows(&db),
        &tracks_before,
        "H6 track rows unchanged after scan",
    );
    c.eq(
        &metadata_rows(&db),
        &metadata_before,
        "H6 metadata rows unchanged after scan",
    );
    c.eq(
        &source_rows(&db),
        &sources_before,
        "H6 sources unchanged after scan",
    );
    c.eq(
        &scan_issue_rows(&db),
        &issues_before,
        "H6 old issues unchanged",
    );
    let runs_after = scan_run_rows(&db);
    c.eq(&runs_after.len(), &2, "H6 scan appended one run row");
    c.eq(
        &runs_after[0],
        &runs_before[0],
        "H6 old scan run row identical",
    );
    c.eq(
        &runs_after[1].4.as_str(),
        &"completed",
        "H6 appended run completed",
    );
    c.eq(&runs_after[1].5, &2, "H6 appended run discovered=2");
    c.eq(&runs_after[1].8, &2, "H6 appended run unchanged=2");

    // Read models reconcile against the old IDs and state.
    let service = MediaService::new(db.clone());
    let (page, total) = service
        .list_media_page(MediaPageQuery {
            user_id: 1,
            limit: 50,
            offset: 0,
            source_id: None,
            query: None,
            filter: MediaFilter::All,
            include_archived_sources: false,
            folder: None,
        })
        .unwrap();
    c.eq(&total, &2, "H6 page total");
    c.check(
        page.iter()
            .any(|media| media.id == 10 && media.uid == "old-uid-10"),
        "H6 page returns old id/uid",
    );
    c.eq(
        &read_page(&db, MediaFilter::Favorites).1,
        &1,
        "H6 favorites reads old state",
    );
    let (feed, feed_total) = service.feed(1, 10, 0).unwrap();
    c.eq(&feed_total, &2, "H6 feed total");
    c.check(
        feed.iter().any(|item| item.id == 10 && item.favorite),
        "H6 feed reads old favorite",
    );
    let series = service.list_series(1).unwrap();
    c.eq(&series.len(), &1, "H6 series from old rows");
    c.eq(&series[0].last_media_id, &11, "H6 series episode id");
    let works = WorksService::new(db.clone()).list_works(1, None).unwrap();
    c.eq(&works.len(), &2, "H6 works from old rows");
    c.eq(
        &state_rows(&db),
        &state_before,
        "H6 reads keep media_state read-only",
    );
    c.eq(
        &variant_rows(&db),
        &variants_before,
        "H6 reads keep variants read-only",
    );
    c.eq(
        &track_rows(&db),
        &tracks_before,
        "H6 reads keep tracks read-only",
    );
    c.eq(
        &metadata_rows(&db),
        &metadata_before,
        "H6 reads keep metadata read-only",
    );
    c.eq(
        &media_rows(&db),
        &media_before,
        "H6 reads keep media rows identical",
    );

    c.finish(
        "H6-legacy-migration",
        format!(
            "plan_applied_old=0 fresh_applied=13 old_scope=12 schema_equal=true media_rows_preserved={} old_scan_run_preserved=true",
            media_rows(&db).len()
        ),
    )
}

// ---------------------------------------------------------------------------
// H7: static + runtime write boundary
// ---------------------------------------------------------------------------

const SCANNER_SOURCES: &[(&str, &str)] = &[
    (
        "scanner.rs",
        include_str!("../../localreel-media-scanner/src/scanner.rs"),
    ),
    (
        "store.rs",
        include_str!("../../localreel-media-scanner/src/store.rs"),
    ),
    (
        "lib.rs",
        include_str!("../../localreel-media-scanner/src/lib.rs"),
    ),
    (
        "contracts.rs",
        include_str!("../../localreel-media-scanner/src/contracts.rs"),
    ),
];

const LIBRARY_SOURCES: &[(&str, &str)] = &[
    (
        "lib.rs",
        include_str!("../../localreel-media-library/src/lib.rs"),
    ),
    (
        "library.rs",
        include_str!("../../localreel-media-library/src/library.rs"),
    ),
    (
        "discovery.rs",
        include_str!("../../localreel-media-library/src/discovery.rs"),
    ),
    (
        "read.rs",
        include_str!("../../localreel-media-library/src/read.rs"),
    ),
    (
        "works.rs",
        include_str!("../../localreel-media-library/src/works.rs"),
    ),
    (
        "state_read.rs",
        include_str!("../../localreel-media-library/src/state_read.rs"),
    ),
    (
        "feed.rs",
        include_str!("../../localreel-media-library/src/feed.rs"),
    ),
    (
        "metadata.rs",
        include_str!("../../localreel-media-library/src/metadata.rs"),
    ),
    (
        "ports.rs",
        include_str!("../../localreel-media-library/src/ports.rs"),
    ),
    (
        "series.rs",
        include_str!("../../localreel-media-library/src/series.rs"),
    ),
    (
        "contracts.rs",
        include_str!("../../localreel-media-library/src/contracts.rs"),
    ),
];

const FORBIDDEN_WRITES: &[&str] = &[
    "insert into media_state",
    "update media_state",
    "delete from media_state",
    "insert into media_variants",
    "update media_variants",
    "delete from media_variants",
    "insert into media_tracks",
    "update media_tracks",
    "delete from media_tracks",
    "insert into scan_runs",
    "update scan_runs",
    "delete from scan_runs",
    "insert into scan_issues",
    "update scan_issues",
    "delete from scan_issues",
];

const SCANNER_FORBIDDEN: &[&str] = &[
    "insert into media",
    "update media",
    "delete from media",
    "insert into media_fts",
    "update media_fts",
    "delete from media_fts",
    "insert into media_state",
    "update media_state",
    "delete from media_state",
    "insert into media_variants",
    "update media_variants",
    "delete from media_variants",
    "insert into media_tracks",
    "update media_tracks",
    "delete from media_tracks",
    "from media ",
    "from media_fts",
    "from media_state",
    "from media_variants",
    "from media_tracks",
    "join media",
];

fn static_audit(c: &mut Checker) -> bool {
    let mut scanner_ok = true;
    for (name, source) in SCANNER_SOURCES {
        let lower = source.to_ascii_lowercase();
        for forbidden in SCANNER_FORBIDDEN {
            if lower.contains(forbidden) {
                scanner_ok = false;
                c.check(false, format!("H7 scanner {name} contains `{forbidden}`"));
            }
        }
    }
    let scanner_store = SCANNER_SOURCES
        .iter()
        .find(|(name, _)| *name == "store.rs")
        .unwrap()
        .1
        .to_ascii_lowercase();
    for expected in [
        "insert into scan_runs",
        "insert into scan_issues",
        "update scan_runs set",
        "from scan_runs",
        "from scan_issues",
    ] {
        if !scanner_store.contains(expected) {
            scanner_ok = false;
            c.check(false, format!("H7 scanner store missing `{expected}`"));
        }
    }
    let mut library_ok = true;
    for (name, source) in LIBRARY_SOURCES {
        let lower = source.to_ascii_lowercase();
        // The frozen migration SQL is excluded by construction; these modules
        // must not write any other owner's table.
        for forbidden in FORBIDDEN_WRITES {
            if lower.contains(forbidden) {
                library_ok = false;
                c.check(false, format!("H7 library {name} contains `{forbidden}`"));
            }
        }
        if *name != "state_read.rs" && lower.contains("left join media_state") {
            library_ok = false;
            c.check(
                false,
                format!("H7 library {name} joins media_state directly"),
            );
        }
        if lower.contains("delete from media") {
            library_ok = false;
            c.check(false, format!("H7 library {name} deletes media"));
        }
    }
    let state_read = LIBRARY_SOURCES
        .iter()
        .find(|(name, _)| *name == "state_read.rs")
        .unwrap()
        .1
        .to_ascii_lowercase();
    if !state_read.contains("left join media_state") {
        library_ok = false;
        c.check(false, "H7 state_read missing the read-only join");
    }
    let discovery = LIBRARY_SOURCES
        .iter()
        .find(|(name, _)| *name == "discovery.rs")
        .unwrap()
        .1
        .to_ascii_lowercase();
    if !discovery.contains("insert into media (") || !discovery.contains("apply_discovery") {
        library_ok = false;
        c.check(false, "H7 discovery missing the library-owned media write");
    }
    c.check(scanner_ok, "H7 static scanner audit");
    c.check(library_ok, "H7 static library audit");
    scanner_ok && library_ok
}

pub fn h7_write_boundary() -> crate::support::ScenarioReport {
    let mut c = Checker::new();
    let static_ok = static_audit(&mut c);

    // Runtime part 1: a fresh scan changes only library `media`/`media_fts` and
    // scanner `scan_runs`/`scan_issues`; sources/state/variants/tracks stay.
    let e = env(&files(&[("a.mp4", b"a")]), true);
    let source = add_source(&e.db, &e.root);
    let sources_before = source_rows(&e.db);
    let counts_before = table_counts(&e.db);
    let scan = candidate_scan(&e.db, &source, &e.root);
    c.eq(&scan.added, &1, "H7 fresh scan added");
    let counts_after = table_counts(&e.db);
    c.eq(
        &counts_after["sources"],
        &counts_before["sources"],
        "H7 sources unchanged",
    );
    c.eq(
        &counts_after["media"],
        &(counts_before["media"] + 1),
        "H7 media grows by the scan",
    );
    c.eq(
        &counts_after["media_fts"],
        &(counts_before["media_fts"] + 1),
        "H7 media_fts grows via trigger",
    );
    c.eq(
        &counts_after["scan_runs"],
        &(counts_before["scan_runs"] + 1),
        "H7 scan_runs grows by the scanner",
    );
    c.eq(
        &counts_after["scan_issues"],
        &counts_before["scan_issues"],
        "H7 no issues",
    );
    c.eq(&counts_after["media_state"], &0, "H7 no state writes");
    c.eq(&counts_after["media_variants"], &0, "H7 no variant writes");
    c.eq(&counts_after["media_tracks"], &0, "H7 no track writes");
    c.eq(
        &source_rows(&e.db),
        &sources_before,
        "H7 source row byte-identical",
    );
    let changed_tables: BTreeSet<&str> = counts_after
        .iter()
        .filter(|(table, count)| **count != counts_before[**table] && **table != "sys_jobs")
        .map(|(table, _)| *table)
        .collect();
    c.eq(
        &changed_tables,
        &["media", "media_fts", "scan_runs"]
            .into_iter()
            .collect::<BTreeSet<_>>(),
        "H7 fresh scan changes exactly library media/media_fts + scanner scan_runs",
    );

    // Runtime part 2: a fingerprint change invalidates only that row's derived
    // artifacts through the port; user state and sources stay untouched.
    let media_id = media_rows(&e.db)[0].id;
    seed_state(&e.db, media_id, 1, true, 20.0);
    let state_before = state_rows(&e.db);
    seed_variant(&e.db, media_id, "transcode", "default", "old.mp4");
    seed_track(&e.db, media_id, 1, "aac");
    let runs_before = scan_run_rows(&e.db).len();
    std::fs::write(e.root.join("a.mp4"), b"aa").unwrap();
    let changed = candidate_scan(&e.db, &source, &e.root);
    c.eq(&changed.updated, &1, "H7 changed scan updated=1");
    c.eq(&changed.missing, &0, "H7 changed scan missing=0");
    let row = media_rows(&e.db)[0].clone();
    c.eq(&row.file_size, &2, "H7 fingerprint updated");
    c.eq(&row.duration, &None, "H7 probe fields reset");
    c.eq(
        &variant_rows(&e.db),
        &Vec::new(),
        "H7 changed row variants invalidated",
    );
    c.eq(
        &track_rows(&e.db),
        &Vec::new(),
        "H7 changed row tracks invalidated",
    );
    c.eq(
        &state_rows(&e.db),
        &state_before,
        "H7 user state untouched by invalidation",
    );
    c.eq(
        &source_rows(&e.db),
        &sources_before,
        "H7 sources untouched by invalidation",
    );
    c.eq(
        &scan_run_rows(&e.db).len(),
        &(runs_before + 1),
        "H7 changed scan adds one run",
    );

    c.finish(
        "H7-write-boundary",
        format!(
            "static_audit={} fresh_scan_changed=[media,media_fts,scan_runs] state_rows={} variants_deleted=true tracks_deleted=true sources_stable=true",
            if static_ok { "ok" } else { "failed" },
            state_rows(&e.db).len()
        ),
    )
}

/// Run every scenario. `H1-H7` always run; `H0` exercises the selected
/// `--profile` assembly.
pub fn run_all(profile: Profile) -> Vec<crate::support::ScenarioReport> {
    vec![
        h0_profile(profile),
        h1_parity(),
        h2_stop_scanning(),
        h3_provider_replacement(),
        h4_library_removed(),
        h5_t02_invariants(),
        h6_legacy_migration(),
        h7_write_boundary(),
    ]
}

/// Parse an unsupported `--profile` value message.
pub fn parse_profile(value: &str) -> Option<Profile> {
    Profile::parse(value)
}
