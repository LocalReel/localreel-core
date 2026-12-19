//! Series and episode derivation for the feed.
//!
//! Real libraries are not tidy: an episode can be `[Group] Title [12][1080p]`,
//! `Title - 01v2`, `Title 02话`, `Title S02E05`, `Title EP05` or even
//! `01 更多资源关注公众号.mp4`. The only signal that survives all of them is
//! the **parent directory** — `SPs` folders and season folders included. The
//! parser is therefore directory-first:
//!
//! * `series_key`  — normalized parent directory (lowercase, forward slashes);
//! * `series_title` — the directory name cleaned of tags; a season folder
//!   (`第二季`, `S2`, `Season 2`) is prefixed with its parent, so the feed can
//!   label it "Series · 第二季" instead of a bare "第二季";
//! * `episode`     — parsed from the filename when a pattern matches;
//! * `is_extra`    — SP/OVA/NCOP/NCED/Menu/CM/MV/PV/sample clips, and anything
//!   inside an `SPs`/`Extras`/`OVA` directory.
//!
//! It is deliberately conservative: no `episode` is better than a wrong one,
//! because the feed uses it to decide "next episode". Release CRC tags like
//! `[E4437ED5]` must never become episode 443.
//!
//! Moved verbatim from `localreel-media/src/series.rs` in 18b; the legacy path
//! `localreel_media::series` re-exports this module.

use regex::Regex;
use std::sync::LazyLock;

/// Episode numbers above this are almost always resolution or bit-depth noise.
const MAX_EPISODE: i64 = 999;

/// Derived series metadata for one file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeriesInfo {
    pub key: String,
    pub title: String,
    pub episode: Option<i64>,
    pub is_extra: bool,
}

/// Stable 16-hex-char id for a series key (FNV-1a 64-bit).
///
/// A show is addressed by its derived key, not by a database id, so the id has
/// to survive rescans and a rebuilt database. FNV-1a gives that without a
/// hashing dependency; the output is an identifier, not a security primitive.
pub fn series_id(key: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in key.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// Derive series metadata from a canonical file path and its file name.
pub fn derive(canonical_path: &str, filename: &str) -> SeriesInfo {
    let normalized = canonical_path.replace('\\', "/");
    let normalized = normalized.strip_prefix("//?/").unwrap_or(&normalized);
    let parent = normalized
        .rsplit_once('/')
        .map(|(dir, _)| dir)
        .unwrap_or_default();
    let key = parent.to_ascii_lowercase();
    let dir_name = parent.rsplit('/').next().unwrap_or_default();
    let grandparent = parent
        .rsplit_once('/')
        .map(|(dir, _)| dir.rsplit('/').next().unwrap_or_default())
        .unwrap_or_default();

    let mut title = clean_title(dir_name);
    if is_season_dir(dir_name) {
        // `Series/Season 2/ep` -> "Series · Season 2".
        let parent_title = clean_title(grandparent);
        if !parent_title.is_empty() {
            title = format!("{parent_title} · {title}");
        }
    } else if is_season_dir(grandparent) {
        // `Season 2/Series/ep` is the same show with the season one level up.
        // Without the suffix that season derives the very same title as the
        // plain `Series/ep` folder, and the library shows indistinguishable
        // duplicates.
        let season = clean_title(grandparent);
        if !season.is_empty() {
            title = format!("{title} · {season}");
        }
    }
    if title.is_empty() {
        title = clean_title(
            filename
                .rsplit_once('.')
                .map(|(stem, _)| stem)
                .unwrap_or(filename),
        );
    }

    SeriesInfo {
        key,
        title,
        episode: parse_episode(filename),
        is_extra: is_extra(filename, dir_name),
    }
}

/// Parse an episode number from a release-style file name.
pub fn parse_episode(filename: &str) -> Option<i64> {
    let stem = filename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(filename);
    // Technical tokens would otherwise look like episode numbers (`1080p`).
    let stem = RESOLUTION.replace_all(stem, " ");
    let stem = stem.as_ref();
    if let Some(episode) = number_from(stem, &SXXEXX, 1) {
        return Some(episode);
    }
    if let Some(episode) = number_from(stem, &EPISODE_TAG, 1) {
        return Some(episode);
    }
    if let Some(episode) = number_from(stem, &CJK_EPISODE, 1) {
        return Some(episode);
    }
    if let Some(episode) = number_from(stem, &DASH_EPISODE, 1) {
        return Some(episode);
    }
    if let Some(episode) = number_from(stem, &LEADING_EPISODE, 1) {
        return Some(episode);
    }
    if let Some(episode) = number_from(stem, &BRACKET_EPISODE, 1) {
        return Some(episode);
    }
    number_from(stem, &TRAILING_EPISODE, 1)
}

fn number_from(text: &str, regex: &Regex, group: usize) -> Option<i64> {
    regex
        .captures(text)
        .and_then(|captures| captures.get(group))
        .and_then(|value| value.as_str().parse::<i64>().ok())
        .filter(|value| (1..=MAX_EPISODE).contains(value))
}

fn is_extra(filename: &str, dir_name: &str) -> bool {
    let stem = filename
        .rsplit_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(filename);
    EXTRA_DIR.is_match(dir_name.trim()) || EXTRA_MARKER.is_match(stem)
}

fn is_season_dir(dir_name: &str) -> bool {
    SEASON_DIR.is_match(dir_name.trim())
}

/// Trim release tags and technical noise from a directory or file stem.
pub fn clean_title(raw: &str) -> String {
    let mut text = raw.replace(['_', '.'], " ");
    loop {
        let mut next = String::with_capacity(text.len());
        let mut depth = 0i32;
        for character in text.chars() {
            match character {
                '[' | '(' | '【' => depth += 1,
                ']' | ')' | '】' => depth = (depth - 1).max(0),
                _ if depth == 0 => next.push(character),
                _ => {}
            }
        }
        let stable = next.trim() == text.trim();
        text = next;
        if stable {
            break;
        }
    }
    for noise in [
        "1080p", "720p", "2160p", "4k", "8bit", "10bit", "x264", "x265", "h264", "h265", "hevc",
        "aac", "flac", "bluray", "bdrip", "web-dl", "webrip",
    ] {
        text = text
            .split_whitespace()
            .filter(|word| !word.eq_ignore_ascii_case(noise))
            .collect::<Vec<_>>()
            .join(" ");
    }
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['-', ' ', '·'])
        .to_string()
}

static RESOLUTION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b\d{3,4}[pi]\b|\b\d{3,4}x\d{3,4}\b").unwrap());
static SXXEXX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)s\d{1,2}\s*e(\d{1,3})").unwrap());
static EPISODE_TAG: LazyLock<Regex> = LazyLock::new(|| {
    // The trailing boundary keeps CRCs like `[E4437ED5]` out: `443` is followed
    // by a hex digit, not by a separator or the end of the name.
    Regex::new(r"(?i)(?:^|[\s._\-])e(?:p|pisode)?[ ._-]?(\d{1,3})(?:v\d)?(?:[^0-9a-z]|$)").unwrap()
});
static CJK_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:第\s*)?(\d{1,3})\s*[集话話]").unwrap());
static DASH_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[-–]\s*(\d{1,3})(?:v\d)?(?:[^0-9]|$)").unwrap());
static LEADING_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(\d{1,3})(?:v\d)?[\s._\-]").unwrap());
static BRACKET_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\[\(【](\d{1,3})(?:v\d)?[\]\)】]").unwrap());
static TRAILING_EPISODE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s_\-])(\d{1,3})(?:v\d)?$").unwrap());
static EXTRA_MARKER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(sp|ova|ncop|nced|special|menu|cm|mv|pv|sample|trailer)[\s._-]?\d{0,3}\b")
        .unwrap()
});
static EXTRA_DIR: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(sps?|specials?|extras?|ova|bonus|menus?)$").unwrap());
static SEASON_DIR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(第\s*[一二三四五六七八九十0-9]+\s*[季部篇]|s\d{1,2}|season\s*\d{1,2})$")
        .unwrap()
});
