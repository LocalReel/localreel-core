//! Series parser tests moved from `localreel-media/src/series.rs` (9 tests).
//! Behaviour must stay identical to the legacy parser.

use localreel_media_library::series::{clean_title, derive, parse_episode, series_id};

fn episode(name: &str) -> Option<i64> {
    parse_episode(name)
}

#[test]
fn parses_release_style_names() {
    assert_eq!(
        episode("[VCB-Studio] Netoge no Yome [12][Ma10p_1080p][x265_flac_aac].mkv"),
        Some(12)
    );
    assert_eq!(
        episode("[FFF] Love Live! Sunshine!! - 01v2 [ED76D13C].mkv"),
        Some(1)
    );
    assert_eq!(
        episode("[Lilith-Raws] Title - 07 [Baha][WEB-DL][1080p][AVC AAC].mp4"),
        Some(7)
    );
    assert_eq!(episode("FLIP FLAPPERS 02话.mp4"), Some(2));
    assert_eq!(episode("Title 第 5 话.mp4"), Some(5));
    assert_eq!(episode("Title S02E05.mkv"), Some(5));
    assert_eq!(episode("Title EP05.mp4"), Some(5));
    assert_eq!(episode("Title - 12.mkv"), Some(12));
    assert_eq!(episode("Title 12v2.mkv"), Some(12));
    // Spam-suffixed downloads keep a leading episode number.
    assert_eq!(episode("01 更多资源关注公众号：娃娃电影.mp4"), Some(1));
}

#[test]
fn rejects_technical_numbers() {
    assert_eq!(episode("[Group] Movie [1080p][x264].mp4"), None);
    assert_eq!(episode("Title 2160p HDR.mkv"), None);
    assert_eq!(episode("Title - 1080p.mkv"), None);
    assert_eq!(episode("Title [1920x1080].mkv"), None);
    assert_eq!(episode("plain.mp4"), None);
    assert_eq!(episode("中文 名字 带空格.mp4"), None);
}

#[test]
fn crc_tags_are_not_episodes() {
    assert_eq!(
        episode("[FFF] Love Live! Sunshine!! - 06v2 [E4437ED5].mkv"),
        Some(6)
    );
    assert_eq!(episode("[Group] Title [12][A1B2C3D4].mkv"), Some(12));
    assert_eq!(episode("[Group] Title [A1B2C3D4].mkv"), None);
}

#[test]
fn derives_series_from_the_directory() {
    let info = derive(
        r"\\?\D:\library\flip flapper\FLIP FLAPPERS 02话.mp4",
        "FLIP FLAPPERS 02话.mp4",
    );
    assert_eq!(info.key, "d:/library/flip flapper");
    assert_eq!(info.title, "flip flapper");
    assert_eq!(info.episode, Some(2));
    assert!(!info.is_extra);
}

#[test]
fn season_folders_get_their_parent_in_the_title() {
    let info = derive(
        r"\\?\D:\library\某动画\第二季\01 更多资源关注公众号.mp4",
        "01 更多资源关注公众号.mp4",
    );
    assert_eq!(info.title, "某动画 · 第二季");
    assert_eq!(info.episode, Some(1));
}

#[test]
fn a_season_above_the_show_still_gets_a_distinct_title() {
    let plain = derive(r"D:\library\Show\ep1.mkv", "ep1.mkv");
    let season = derive(r"D:\library\Season 2\Show\ep4.mkv", "ep4.mkv");
    assert_eq!(plain.title, "Show");
    assert_eq!(season.title, "Show · Season 2");
    assert_ne!(plain.key, season.key);
}

#[test]
fn flags_specials() {
    let extra = |dir: &str, name: &str| derive(&format!("/library/{dir}/{name}"), name).is_extra;
    assert!(extra("Title", "[Group] Title NCOP.mkv"));
    assert!(extra("Title", "Title SP01.mkv"));
    assert!(extra("Title", "OVA - Title.mkv"));
    assert!(extra("SPs", "CM.mkv"));
    assert!(extra("SPs", "Menu.mkv"));
    assert!(!extra("Title", "[VCB-Studio] Title [12][1080p].mkv"));
}

#[test]
fn series_ids_are_stable_and_distinct() {
    let id = series_id("d:/library/flip flapper");
    assert_eq!(id, series_id("d:/library/flip flapper"));
    assert_eq!(id.len(), 16);
    assert!(id
        .chars()
        .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase()));
    assert_ne!(id, series_id("d:/library/another show"));
}

#[test]
fn cleans_release_titles() {
    assert_eq!(
        clean_title("[VCB-Studio] Netoge no Yome [Ma10p_1080p]"),
        "Netoge no Yome"
    );
    assert_eq!(clean_title("flip flapper"), "flip flapper");
    assert_eq!(clean_title("【风车动漫】Title"), "Title");
}
