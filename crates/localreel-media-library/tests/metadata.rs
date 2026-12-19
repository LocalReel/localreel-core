//! Pure metadata matching tests moved from `localreel-media/src/metadata.rs`
//! (3 of the 8 legacy tests; the TMDB adapter tests stay in the compat layer).

use localreel_media_library::metadata::{clean_title, confidence};

#[test]
fn scene_names_become_titles_and_years() {
    assert_eq!(
        clean_title("The.Matrix.1999.1080p.BluRay.x264-GROUP.mkv"),
        ("The Matrix".to_string(), Some(1999))
    );
    assert_eq!(
        clean_title("Blade_Runner_2049_2017_2160p_HDR_10bit_x265.mkv"),
        // The last year token is the release year; 2049 is part of the title.
        ("Blade Runner 2049".to_string(), Some(2017))
    );
    assert_eq!(
        clean_title("Some Movie (2003) [1080p].mp4"),
        ("Some Movie".to_string(), Some(2003))
    );
    // A name with no year keeps its whole title.
    assert_eq!(
        clean_title("Holiday.Tape.mkv"),
        ("Holiday Tape".to_string(), None)
    );
}

#[test]
fn release_tags_are_dropped() {
    let (title, _) = clean_title("Show.S01E02.1080p.WEB-DL.AAC2.0.H.264.mkv");
    assert_eq!(title, "Show S01E02");
    assert!(!title.contains("1080p"));
    assert!(!title.to_ascii_lowercase().contains("web"));
}

#[test]
fn confidence_rejects_a_different_film_in_the_same_series() {
    assert_eq!(confidence("The Matrix", "The Matrix"), 1.0);
    assert_eq!(confidence("the matrix", "The Matrix"), 1.0);
    assert_eq!(confidence("Alien", "Alien Resurrection"), 0.5);
    assert_eq!(confidence("Dune", "Dune"), 1.0);
    assert_eq!(confidence("", "Dune"), 0.0);
    assert_eq!(confidence("Completely Different", "Dune"), 0.0);
}
