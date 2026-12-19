//! Read model / source / metadata tests for the library, including the
//! read-only `media_state` boundary and remap semantics carried over from the
//! legacy `MediaService`.

use localreel_db::Database;
use localreel_foundation::error::KernelError;
use localreel_media_contract::v1::{
    DiscoveryBatch, DiscoveryCandidate, MediaFilter, Source, TraversalCompleteness,
};
use localreel_media_library::discovery::DiscoveryApply;
use localreel_media_library::metadata::MetadataCandidate;
use localreel_media_library::state_read::{
    state_left_join, STATE_READ_COLUMNS, STATE_READ_CONTRACT, STATE_READ_FORMAT, STATE_READ_OWNER,
    STATE_READ_VERSION,
};
use localreel_media_library::works::{DiscoveryQuery, WorksService};
use localreel_media_library::{legacy_media_scope, MediaLibrary, MediaPageQuery};
use localreel_storage_local::MediaUri;
use rusqlite::params;

fn setup() -> (
    tempfile::TempDir,
    Database,
    MediaLibrary,
    Source,
    std::path::PathBuf,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("media");
    std::fs::create_dir_all(root.join("Show")).unwrap();
    std::fs::create_dir_all(root.join("Season 1").join("Show")).unwrap();
    let root = root.canonicalize().unwrap();
    let db = Database::open(dir.path().join("r.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    let library = MediaLibrary::new(db.clone());
    let source = library
        .insert_source(&MediaUri::Local(root.clone()).to_uri(), "local")
        .unwrap();
    (dir, db, library, source, root)
}

fn state_rows(db: &Database) -> Vec<(i64, i64, i64, i64, f64, f64, i64)> {
    db.with_read(|connection| {
        let mut statement = connection.prepare(
            "SELECT media_id, user_id, liked, favorite, position, duration, updated_at
             FROM media_state ORDER BY media_id, user_id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    })
    .unwrap()
}

#[allow(clippy::too_many_arguments)]
fn insert_episode(
    db: &Database,
    source_id: i64,
    uid: &str,
    path: &str,
    series_key: Option<&str>,
    series_title: Option<&str>,
    episode: Option<i64>,
    duration: Option<f64>,
    thumbnail_path: Option<&str>,
    updated_at: i64,
) -> i64 {
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (
                 uid, source_id, uri, canonical_path, filename, title, duration,
                 thumbnail_path, series_key, series_title, episode, file_size,
                 modified_at, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, 0, ?12, ?12)",
            params![
                uid,
                source_id,
                format!("file:///series/{uid}.mp4"),
                path,
                format!("{uid}.mp4"),
                None::<String>,
                duration,
                thumbnail_path,
                series_key,
                series_title,
                episode,
                updated_at,
            ],
        )?;
        Ok(connection.last_insert_rowid())
    })
    .unwrap()
}

#[test]
fn state_read_contract_is_the_frozen_legacy_columns() {
    assert_eq!(STATE_READ_OWNER, "account.state");
    assert_eq!(STATE_READ_FORMAT, "localreel.media-state");
    assert_eq!(STATE_READ_VERSION, 1);
    assert_eq!(STATE_READ_CONTRACT.owner, "account.state");
    assert_eq!(
        localreel_media_library::contracts::READ_ONLY_TABLES,
        &["media_state"],
        "18br F2: scanner tables are not library read dependencies"
    );
    assert_eq!(
        localreel_media_library::contracts::BOUNDARY.read_only_tables,
        &["media_state"]
    );
    assert_eq!(
        STATE_READ_COLUMNS,
        &[
            "media_id",
            "user_id",
            "liked",
            "favorite",
            "position",
            "duration",
            "updated_at"
        ]
    );
    let join = state_left_join("s", "?1");
    assert!(join.starts_with("LEFT JOIN media_state s ON s.media_id = m.id AND s.user_id = ?1"));
    assert!(!join.to_ascii_uppercase().contains("INSERT"));
    assert!(!join.to_ascii_uppercase().contains("UPDATE"));
    assert!(!join.to_ascii_uppercase().contains("DELETE"));
}

#[test]
fn media_page_filters_sorts_and_folders_match_the_legacy_service_without_writing_state() {
    let (_dir, db, library, source, root) = setup();
    // Rows whose canonical paths sit in the real folders.
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, file_size, modified_at, created_at, updated_at)
             VALUES (1, 'top', ?1, 'file:///top', ?2, 'top.mp4', 'Top', 60, 0, 0, 10, 10)",
            params![source.id, root.join("top.mp4").to_string_lossy()],
        )?;
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, file_size, modified_at, created_at, updated_at)
             VALUES (2, 'show', ?1, 'file:///show', ?2, 'ep1.mp4', 'Show Ep', 120, 0, 0, 20, 20)",
            params![source.id, root.join("Show").join("ep1.mp4").to_string_lossy()],
        )?;
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, file_size, modified_at, created_at, updated_at)
             VALUES (3, 'nested', ?1, 'file:///nested', ?2, 'ep1.mp4', 'Nested Ep', 90, 0, 0, 30, 30)",
            params![source.id, root.join("Season 1").join("Show").join("ep1.mp4").to_string_lossy()],
        )?;
        connection.execute(
            "INSERT INTO media (id, uid, source_id, uri, canonical_path, filename, title, duration, file_size, modified_at, created_at, updated_at)
             VALUES (4, 'favourite', ?1, 'file:///fav', ?2, 'fav.mp4', 'Favourite', 300, 0, 0, 40, 40)",
            params![source.id, root.join("Show").join("fav.mp4").to_string_lossy()],
        )?;
        Ok(())
    })
    .unwrap();
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (2, 1, 0, 1, 30, 120, 900), (1, 1, 1, 0, 0, 60, 800), (3, 1, 0, 0, 90, 90, 700)",
            [],
        )?;
        Ok(())
    })
    .unwrap();
    let before = state_rows(&db);

    let page = |filter, sort, folder| {
        library
            .list_media_page_sorted(
                MediaPageQuery {
                    user_id: 1,
                    limit: 50,
                    offset: 0,
                    source_id: None,
                    query: None,
                    filter,
                    include_archived_sources: false,
                    folder,
                },
                sort,
            )
            .unwrap()
    };
    let all_ids: Vec<i64> = page(MediaFilter::All, None, None)
        .0
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(all_ids, vec![4, 3, 2, 1], "newest first");
    assert_eq!(page(MediaFilter::All, None, None).1, 4);
    assert_eq!(
        page(MediaFilter::Favorites, None, None)
            .0
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(
        page(MediaFilter::Liked, None, None)
            .0
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![1]
    );
    assert_eq!(
        page(MediaFilter::Continue, None, None)
            .0
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![2]
    );
    assert_eq!(
        page(MediaFilter::All, Some("title:asc"), None)
            .0
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![4, 3, 2, 1]
    );
    assert_eq!(
        page(MediaFilter::All, Some("duration:desc"), None)
            .0
            .iter()
            .map(|m| m.id)
            .collect::<Vec<_>>(),
        vec![4, 2, 3, 1]
    );
    let error = library
        .list_media_page_sorted(
            MediaPageQuery {
                user_id: 1,
                limit: 10,
                offset: 0,
                source_id: None,
                query: None,
                filter: MediaFilter::All,
                include_archived_sources: false,
                folder: None,
            },
            Some("bogus"),
        )
        .unwrap_err();
    assert!(matches!(error, KernelError::InvalidInput(_)));

    let search = library
        .list_media_page_sorted(
            MediaPageQuery {
                user_id: 1,
                limit: 10,
                offset: 0,
                source_id: None,
                query: Some("Nested"),
                filter: MediaFilter::All,
                include_archived_sources: false,
                folder: None,
            },
            None,
        )
        .unwrap();
    assert_eq!(search.1, 1);

    // Folder filters are relative to the source root; same-named folders at
    // different depths stay distinct.
    let show: Vec<i64> = page(MediaFilter::All, None, Some("Show"))
        .0
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(show, vec![4, 2]);
    let nested: Vec<i64> = page(MediaFilter::All, None, Some("Season 1/Show"))
        .0
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(nested, vec![3]);
    let top: Vec<i64> = page(MediaFilter::All, None, Some(""))
        .0
        .iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(top, vec![1]);
    assert_eq!(page(MediaFilter::All, None, Some("Show")).1, 2);

    // The read model never writes user state.
    assert_eq!(state_rows(&db), before);
}

#[test]
fn series_feed_and_works_read_through_the_state_join_without_writing_it() {
    let (_dir, db, library, source, _root) = setup();
    let alpha1 = insert_episode(
        &db,
        source.id,
        "alpha-1",
        "/library/alpha/ep1.mp4",
        Some("d:/library/alpha"),
        Some("Alpha"),
        Some(1),
        Some(100.0),
        None,
        300,
    );
    let alpha2 = insert_episode(
        &db,
        source.id,
        "alpha-2",
        "/library/alpha/ep2.mp4",
        Some("d:/library/alpha"),
        Some("Alpha"),
        Some(2),
        Some(100.0),
        Some("alpha-2.jpg"),
        300,
    );
    let beta1 = insert_episode(
        &db,
        source.id,
        "beta-1",
        "/library/beta/ep1.mp4",
        Some("d:/library/beta"),
        None,
        Some(1),
        Some(50.0),
        None,
        200,
    );
    insert_episode(
        &db,
        source.id,
        "movie",
        "/library/movie.mp4",
        None,
        None,
        None,
        Some(120.0),
        None,
        999,
    );
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (?1, 1, 0, 0, 95, 100, 10), (?2, 1, 0, 0, 40, 100, 20)",
            params![alpha1, alpha2],
        )?;
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (?1, 1, 1, 1, 0, 0, 5)",
            params![beta1],
        )?;
        Ok(())
    })
    .unwrap();
    let before = state_rows(&db);

    let series = library.list_series(1).unwrap();
    assert_eq!(series.len(), 2, "movies are not shows");
    let alpha = &series[0];
    assert_eq!(alpha.key, "d:/library/alpha");
    assert_eq!(alpha.title, "Alpha");
    assert_eq!(alpha.episode_count, 2);
    assert_eq!(alpha.watched_count, 1);
    assert_eq!(alpha.last_media_id, alpha2);
    assert_eq!(alpha.last_position, 40.0);
    assert_eq!(alpha.poster_media_id, alpha2);
    assert_eq!(alpha.thumbnail_path.as_deref(), Some("alpha-2.jpg"));
    let (summary, episodes) = library.series_detail(1, &alpha.id).unwrap().unwrap();
    assert_eq!(summary.episode_count, 2);
    assert_eq!(
        episodes.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![alpha1, alpha2]
    );
    assert!(library
        .series_detail(1, "0000000000000000")
        .unwrap()
        .is_none());

    // Feed: continue-watching (alpha2) first, then the unwatched series, then
    // the movie; the 95%-watched alpha1 is finished and comes last.
    let (feed, total) = library.feed(1, 10, 0).unwrap();
    assert_eq!(total, 4);
    let ids: Vec<i64> = feed.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![alpha2, beta1, 4, alpha1]);
    let alpha2_item = feed.iter().find(|item| item.id == alpha2).unwrap();
    assert_eq!(alpha2_item.playback, "transcode");
    assert_eq!(alpha2_item.next_id, None);
    assert!(feed.iter().find(|item| item.id == beta1).unwrap().favorite);
    // Paging never repeats or loses an item.
    let mut paged = Vec::new();
    for offset in [0, 2] {
        paged.extend(
            library
                .feed(1, 2, offset)
                .unwrap()
                .0
                .into_iter()
                .map(|i| i.id),
        );
    }
    assert_eq!(paged, ids);

    // Works service uses the same state join.
    let works = WorksService::new(db.clone());
    let listed = works.list_works(1, None).unwrap();
    assert_eq!(listed.len(), 3, "Alpha, Beta and the standalone movie");
    let alpha_work = listed
        .iter()
        .find(|work| work.series_title.as_deref() == Some("Alpha"))
        .unwrap();
    assert_eq!(alpha_work.media_id, alpha2);
    assert_eq!(alpha_work.episode_count, 2);
    let page = works
        .discovery_page(DiscoveryQuery {
            user_id: 1,
            seed: 7,
            offset: 0,
            limit: 60,
            folder: None,
        })
        .unwrap();
    assert_eq!(page.0.len(), 3);
    assert!(!page.1);

    // library_folders groups by source-root-relative directory.
    let (folders, clips, _) = library.library_folders(1).unwrap();
    assert_eq!(clips, 4);
    let mut keys: Vec<String> = folders.into_iter().map(|folder| folder.path).collect();
    keys.sort();
    assert_eq!(keys, vec!["library", "library/alpha", "library/beta"]);

    assert_eq!(state_rows(&db), before, "reads never write media_state");
}

#[test]
fn metadata_store_round_trips_and_goes_stale() {
    let (_dir, db, library, source, _root) = setup();
    let media_id = insert_episode(
        &db,
        source.id,
        "meta",
        "/library/meta.mp4",
        None,
        None,
        None,
        None,
        None,
        100,
    );
    assert!(library.get_metadata(media_id).unwrap().is_none());
    assert!(library.metadata_is_stale(media_id, 60).unwrap());
    let candidate = MetadataCandidate {
        provider_id: "603".into(),
        title: "The Matrix".into(),
        overview: Some("A hacker learns the truth.".into()),
        release_date: Some("1999-03-31".into()),
        vote_average: Some(8.2),
        poster_url: Some("https://image.tmdb.org/t/p/w500/abc.jpg".into()),
        backdrop_url: None,
        confidence: 1.0,
    };
    library
        .upsert_metadata(media_id, "tmdb", &candidate, Some("603.jpg"))
        .unwrap();
    let stored = library.get_metadata(media_id).unwrap().unwrap();
    assert_eq!(stored.provider, "tmdb");
    assert_eq!(stored.title.as_deref(), Some("The Matrix"));
    assert_eq!(stored.poster_path.as_deref(), Some("603.jpg"));
    assert!(!library.metadata_is_stale(media_id, 60).unwrap());
    assert!(!library.poster_paths(&[media_id]).unwrap().is_empty());
    let updated = MetadataCandidate {
        title: "The Matrix (Remastered)".into(),
        ..candidate
    };
    library
        .upsert_metadata(media_id, "tmdb", &updated, None)
        .unwrap();
    let stored = library.get_metadata(media_id).unwrap().unwrap();
    assert_eq!(stored.title.as_deref(), Some("The Matrix (Remastered)"));
    assert_eq!(stored.poster_path, None);
    assert!(library.poster_paths(&[media_id]).unwrap().is_empty());
    assert!(library.poster_paths(&[]).unwrap().is_empty());
}

#[test]
fn source_lifecycle_remap_and_archive_preserve_ids_and_state() {
    let dir = tempfile::tempdir().unwrap();
    let old_root = dir.path().join("old");
    let new_root = dir.path().join("new");
    std::fs::create_dir_all(&old_root).unwrap();
    std::fs::create_dir_all(&new_root).unwrap();
    std::fs::write(old_root.join("episode.mp4"), b"video").unwrap();
    std::fs::copy(old_root.join("episode.mp4"), new_root.join("episode.mp4")).unwrap();
    let old_root = old_root.canonicalize().unwrap();
    let new_root = new_root.canonicalize().unwrap();
    let db = Database::open(dir.path().join("s.db").to_str().unwrap(), 2).unwrap();
    localreel_db::migrations::apply(&db, "media", legacy_media_scope::list()).unwrap();
    let library = MediaLibrary::new(db.clone());
    let source = library
        .insert_source(&MediaUri::Local(old_root.clone()).to_uri(), "local")
        .unwrap();
    // Adding the same local source twice is idempotent (same row).
    let again = library
        .insert_source(&MediaUri::Local(old_root.clone()).to_uri(), "local")
        .unwrap();
    assert_eq!(again.id, source.id);
    // Discovery through the library gives us a media row and a state row.
    let candidate = DiscoveryCandidate {
        uri: MediaUri::Local(old_root.join("episode.mp4")).to_uri(),
        canonical_path: old_root.join("episode.mp4").to_string_lossy().into_owned(),
        filename: "episode.mp4".into(),
        file_size: 5,
        modified_at: 10,
    };
    library
        .apply_discovery(DiscoveryBatch {
            source_id: source.id,
            source_uri: source.uri.clone(),
            candidates: vec![candidate],
            traversal: TraversalCompleteness::Complete,
            scanner: None,
        })
        .unwrap();
    let media = library.list_media(10, 0).unwrap().pop().unwrap();
    db.with_write(|connection| {
        connection.execute(
            "INSERT INTO media_state (media_id, user_id, liked, favorite, position, duration, updated_at)
             VALUES (?1, 1, 1, 1, 42.0, 100.0, 5)",
            [media.id],
        )?;
        Ok(())
    })
    .unwrap();

    let preview = library
        .remap_source(source.id, new_root.to_str().unwrap(), true)
        .unwrap();
    assert_eq!(preview.remapped, 1);
    assert_eq!(preview.missing, 0);
    assert!(library
        .get_media(media.id)
        .unwrap()
        .unwrap()
        .uri
        .contains("/old/"));

    let report = library
        .remap_source(source.id, new_root.to_str().unwrap(), false)
        .unwrap();
    assert_eq!(report.remapped, 1);
    let moved = library.get_media(media.id).unwrap().unwrap();
    assert!(moved.uri.contains("/new/"));
    assert!(moved.canonical_path.contains("new"));
    assert_eq!(moved.id, media.id);
    let state: (i64, i64, f64) = db
        .with_read(|connection| {
            Ok(connection.query_row(
                "SELECT liked, favorite, position FROM media_state WHERE media_id = ?1 AND user_id = 1",
                [media.id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(state, (1, 1, 42.0));

    // Archiving hides the source (and its media) from reads; restoring brings
    // it back.
    let archived = library.set_source_archived(source.id, true).unwrap();
    assert!(archived.archived_at.is_some());
    assert!(!archived.enabled);
    assert!(library.list_sources().unwrap().is_empty());
    assert_eq!(library.list_sources_with_archived(true).unwrap().len(), 1);
    let page = library
        .list_media_page(MediaPageQuery {
            user_id: 1,
            limit: 10,
            offset: 0,
            source_id: None,
            query: None,
            filter: MediaFilter::All,
            include_archived_sources: false,
            folder: None,
        })
        .unwrap();
    assert_eq!(page.1, 0);
    assert_eq!(library.list_series(1).unwrap().len(), 0);
    assert_eq!(library.feed(1, 10, 0).unwrap().1, 0);
    let restored = library.set_source_archived(source.id, false).unwrap();
    assert!(restored.archived_at.is_none());
    assert!(restored.enabled);
    assert_eq!(
        library
            .list_media_page(MediaPageQuery {
                user_id: 1,
                limit: 10,
                offset: 0,
                source_id: None,
                query: None,
                filter: MediaFilter::All,
                include_archived_sources: false,
                folder: None,
            })
            .unwrap()
            .1,
        1
    );
    let toggled = library.set_source_enabled(source.id, false).unwrap();
    assert!(!toggled.enabled);
    let toggled = library.set_source_enabled(source.id, true).unwrap();
    assert!(toggled.enabled);
    assert!(matches!(
        library.set_source_enabled(999, true),
        Err(KernelError::NotFound(_))
    ));

    // Remap to a directory owned by another source is a conflict.
    let other_root = dir.path().join("other");
    std::fs::create_dir_all(&other_root).unwrap();
    let other = library
        .insert_source(
            &MediaUri::Local(other_root.canonicalize().unwrap()).to_uri(),
            "local",
        )
        .unwrap();
    let error = library
        .remap_source(source.id, other_root.to_str().unwrap(), true)
        .unwrap_err();
    assert!(matches!(error, KernelError::Conflict(_)));
    assert_ne!(other.id, source.id);

    // `delete_source` stays a compatibility-layer operation (D2): the library
    // exposes the report DTO but no cross-owner delete.
}
