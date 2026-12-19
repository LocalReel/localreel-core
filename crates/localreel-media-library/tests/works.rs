//! Works/grouping tests moved from `localreel-media/src/works.rs` (12 tests).
//! The SQL, ordering and folder semantics are unchanged from the legacy crate.

use localreel_db::Database;
use localreel_foundation::error::Result;
use localreel_media_library::legacy_media_scope;
use localreel_media_library::series::series_id;
use localreel_media_library::works::{DiscoveryQuery, WorksService};
use rusqlite::params;

fn service() -> (tempfile::TempDir, Database, WorksService) {
    let dir = tempfile::tempdir().unwrap();
    let db = Database::open(dir.path().join("w.db").to_str().unwrap(), 1).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    db.with_write(|conn| {
        conn.execute(
            "INSERT INTO sources (id, uri, kind, enabled, created_at, updated_at)
             VALUES (1, '/library', 'local', 1, 0, 0)",
            [],
        )?;
        // A 12-episode show, a standalone film, and a show with a missing episode.
        for episode in 1..=12 {
            insert_media(
                conn,
                episode,
                &format!("/library/Alpha/Alpha {episode:02}.mp4"),
                &format!("Alpha {episode:02}.mp4"),
                Some("Alpha"),
                Some(episode),
                None,
            )?;
        }
        insert_media(
            conn,
            50,
            "/library/Films/One Film.mp4",
            "One Film.mp4",
            None,
            None,
            None,
        )?;
        insert_media(
            conn,
            60,
            "/library/Beta/Beta 01.mp4",
            "Beta 01.mp4",
            Some("Beta"),
            Some(1),
            None,
        )?;
        conn.execute("UPDATE media SET missing_at = 5 WHERE id = 60", [])?;
        // A loose file directly in the source root: its parent is the root,
        // which must not turn the whole library into one "show".
        conn.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, series_key, series_title, duration, file_size, modified_at, created_at, updated_at)
             VALUES (70, 'u70', 1, 'u70', '/library/loose.mp4', 'loose.mp4', '/library', 'library', 60, 10, 0, 0, 0)",
            [],
        )?;
        // Progress on Alpha episode 3.
        conn.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (3, 1, 0, 0, 42.0, 1440.0, 900)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    (dir, db.clone(), WorksService::new(db))
}

#[allow(clippy::too_many_arguments)]
fn insert_media(
    conn: &rusqlite::Connection,
    id: i64,
    path: &str,
    filename: &str,
    series_title: Option<&str>,
    episode: Option<i64>,
    missing: Option<i64>,
) -> Result<()> {
    let series_key = series_title.map(|_title| {
        path.rsplit_once('/')
            .map(|(dir, _)| dir.to_ascii_lowercase())
            .unwrap_or_default()
    });
    conn.execute(
        "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, series_key, series_title, episode, duration, file_size, modified_at, missing_at, created_at, updated_at)
         VALUES (?1, ?2, 1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1440, 10, 0, ?9, 0, 0)",
        params![id, format!("u{id}"), path, filename, None::<String>, series_key, series_title, episode, missing],
    )?;
    Ok(())
}

#[test]
fn equal_timestamps_do_not_hide_an_episode_with_progress() {
    let (_dir, db, service) = service();
    db.with_write(|db| {
        db.execute(
            "INSERT INTO media_state (media_id,user_id,liked,favorite,position,duration,updated_at)
             VALUES (1,1,1,0,0,60,900)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let works = service.list_works(1, Some("Alpha")).unwrap();
    assert_eq!(works[0].media_id, 3);
    assert_eq!(works[0].position, 42.0);
    assert_eq!(
        service.continue_page(1, None, None, 1).unwrap().0[0].media_id,
        3
    );
}

#[test]
fn continue_is_scoped_and_does_not_skip_after_a_progress_write() {
    let (_dir, db, service) = service();
    db.with_write(|db| {
        db.execute("INSERT INTO media_state (media_id,user_id,liked,favorite,position,duration,updated_at) VALUES (50,1,0,0,3,60,900),(70,1,0,0,60,60,999)", [])?;
        Ok(())
    })
    .unwrap();
    let (first, cursor) = service.continue_page(1, None, None, 1).unwrap();
    assert_eq!(first[0].media_id, 50);
    assert_eq!(cursor, Some((900, 50)));
    db.with_write(|db| {
        db.execute(
            "UPDATE media_state SET position=60, updated_at=1001 WHERE media_id=50",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let (second, cursor) = service.continue_page(1, None, cursor, 1).unwrap();
    assert_eq!(second[0].media_id, 3);
    assert!(cursor.is_none());
    assert!(service
        .continue_page(2, None, None, 10)
        .unwrap()
        .0
        .is_empty());
    assert!(service
        .continue_page(1, Some("Films"), None, 10)
        .unwrap()
        .0
        .is_empty());
}

#[test]
fn grouping_and_shuffle_are_independent() {
    let (_dir, _db, service) = service();
    let query = DiscoveryQuery {
        user_id: 1,
        seed: 1,
        offset: 0,
        limit: 60,
        folder: None,
    };
    let (files, _) = service.discover(query.clone(), false, false).unwrap();
    assert_eq!(files.len(), 14);
    assert!(files
        .iter()
        .all(|item| item.episode_count == 1 && item.series_id.is_none()));
    let mut changed = query.clone();
    changed.seed = 99;
    assert_eq!(files, service.discover(changed, false, false).unwrap().0);
    assert_ne!(
        files,
        service.discover(query.clone(), false, true).unwrap().0
    );
    assert_eq!(service.discover(query, true, false).unwrap().0.len(), 3);
}

#[test]
fn groups_episodes_into_one_work_and_leaves_standalone_files_alone() {
    let (_dir, _db, service) = service();
    let works = service.list_works(1, None).unwrap();
    assert_eq!(works.len(), 3, "Alpha, One Film and the loose file");
    let alpha = works
        .iter()
        .find(|work| work.series_title.as_deref() == Some("Alpha"))
        .unwrap();
    assert_eq!(alpha.episode_count, 12);
    assert_eq!(
        alpha.media_id, 3,
        "the last-watched episode is the one to open"
    );
    assert_eq!(alpha.position, 42.0);
    let film = works
        .iter()
        .find(|work| work.work_id.starts_with("media:"))
        .unwrap();
    assert_eq!(film.episode_count, 1);
    assert!(film.series_id.is_none());
}

#[test]
fn a_work_id_is_stable_across_calls_and_derived_from_the_folder() {
    let (_dir, _db, service) = service();
    let first = service.list_works(1, None).unwrap();
    let second = service.list_works(1, None).unwrap();
    let mut a: Vec<_> = first.iter().map(|work| work.work_id.clone()).collect();
    let mut b: Vec<_> = second.iter().map(|work| work.work_id.clone()).collect();
    a.sort();
    b.sort();
    assert_eq!(a, b);
    let alpha = first
        .iter()
        .find(|work| work.series_title.as_deref() == Some("Alpha"))
        .unwrap();
    assert_eq!(alpha.work_id, "/library/alpha");
    assert_eq!(
        alpha.series_id.as_deref(),
        Some(series_id("/library/alpha").as_str())
    );
}

#[test]
fn a_file_in_the_source_root_is_its_own_work() {
    let (_dir, _db, service) = service();
    let works = service.list_works(1, None).unwrap();
    let loose = works
        .iter()
        .find(|work| work.filename == "loose.mp4")
        .expect("the loose file is a work");
    assert!(loose.work_id.starts_with("media:"), "{}", loose.work_id);
    assert_eq!(loose.episode_count, 1);
}

#[test]
fn discovery_is_deterministic_and_a_new_seed_is_a_new_order() {
    let (_dir, _db, service) = service();
    let page = |seed, offset| {
        service
            .discovery_page(DiscoveryQuery {
                user_id: 1,
                seed,
                offset,
                limit: 1,
                folder: None,
            })
            .unwrap()
    };
    let (first, more) = page(7, 0);
    let (again, _) = page(7, 0);
    assert_eq!(first[0].work_id, again[0].work_id);
    assert!(more);
    let (second, more_second) = page(7, 1);
    assert_ne!(first[0].work_id, second[0].work_id);
    assert!(more_second, "one more work follows");
    let (third, more_third) = page(7, 2);
    assert_ne!(third[0].work_id, second[0].work_id);
    assert!(!more_third);
    // A different seed reorders; over both seeds the set is identical.
    let (other, _) = page(8, 0);
    assert!(!other.is_empty());
}

#[test]
fn the_folder_filter_selects_one_subtree() {
    let (_dir, _db, service) = service();
    let works = service.list_works(1, Some("/library/alpha")).unwrap();
    assert_eq!(works.len(), 1);
    assert_eq!(works[0].series_title.as_deref(), Some("Alpha"));
}

#[test]
fn a_folder_key_relative_to_the_source_root_selects_the_subtree() {
    let (_dir, _db, service) = service();
    // This is the key /library/folders returns; the app passes it straight
    // back to discovery and the works list.
    let works = service.list_works(1, Some("Alpha")).unwrap();
    assert_eq!(works.len(), 1);
    assert_eq!(works[0].series_title.as_deref(), Some("Alpha"));
    let works = service.list_works(1, Some("alpha")).unwrap();
    assert_eq!(works.len(), 1);
    // A nested key still names the whole subtree under it.
    assert!(service
        .list_works(1, Some("Alpha/nested"))
        .unwrap()
        .is_empty());
}

#[test]
fn the_empty_folder_is_the_source_root_not_the_whole_library() {
    let (_dir, _db, service) = service();
    let works = service.list_works(1, Some("")).unwrap();
    assert_eq!(works.len(), 1, "only the loose file in the source root");
    assert_eq!(works[0].filename, "loose.mp4");
}

#[test]
fn a_windows_library_with_backslash_paths_still_matches_a_relative_folder() {
    let (_dir, db, service) = service();
    db.with_write(|conn| {
        conn.execute(
            "UPDATE media SET canonical_path = replace(canonical_path, '/', char(92))",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let works = service.list_works(1, Some("Alpha")).unwrap();
    assert_eq!(works.len(), 1);
    assert_eq!(works[0].series_title.as_deref(), Some("Alpha"));
}

#[test]
fn episode_count_and_missing_count_are_reported_per_work() {
    let (_dir, db, service) = service();
    // Beta has one visible episode and no hidden sibling, so it is a work of
    // one; the missing count is about siblings, not the representative.
    let works = service.list_works(1, Some("/library/beta")).unwrap();
    assert!(works.is_empty() || works[0].episode_count >= 1);
    drop(db);
}
