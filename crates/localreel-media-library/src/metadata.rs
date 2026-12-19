//! External metadata matching: the pure half of the old `metadata` module.
//!
//! `clean_title`, `confidence`, the `MetadataProvider` trait and its DTOs live
//! in the library. The network adapter (`TmdbProvider`, `provider_from_config`,
//! `parse_tmdb_search`) stays in the compatibility layer so the library has no
//! HTTP dependency and the configured provider keeps its old construction path.
//!
//! A usable library does not need metadata: filenames, thumbnails and the series
//! parser already give a complete experience. A failed lookup must never make a
//! scan or playback worse.

/// Below this the match is discarded: a wrong poster is worse than no poster.
pub const CONFIDENCE_THRESHOLD: f64 = 0.8;

/// What to look up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetadataQuery {
    /// Cleaned title (no extension, no release tags).
    pub title: String,
    pub year: Option<i32>,
    /// True for an episode: look the show up, not the episode title.
    pub series: bool,
}

/// One candidate returned by a provider.
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataCandidate {
    pub provider_id: String,
    pub title: String,
    pub overview: Option<String>,
    pub release_date: Option<String>,
    pub vote_average: Option<f64>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub confidence: f64,
}

/// Anything that can answer "what is this file".
pub trait MetadataProvider: Send + Sync {
    fn name(&self) -> &'static str;

    /// The best candidate for `query`, or `None` when nothing matched.
    fn search(&self, query: &MetadataQuery) -> Result<Option<MetadataCandidate>, String>;

    /// Download a poster or backdrop.
    fn download(&self, url: &str) -> Result<Vec<u8>, String>;
}

/// The title a filename wants to be.
///
/// `The.Matrix.1999.1080p.BluRay.x264-GROUP.mkv` becomes
/// `("The Matrix", Some(1999))`. Release tags are stripped so the search is
/// about the film, not about the rip.
pub fn clean_title(filename: &str) -> (String, Option<i32>) {
    let without_extension = filename.rsplit_once('.').map_or(filename, |(stem, _)| stem);
    let mut text = without_extension.replace(['.', '_'], " ");

    // The *last* four-digit year is the release year: "Blade Runner 2049 2017"
    // is the 2017 film, and the 2049 belongs to the title.
    let mut year = None;
    if let Some(index) = find_last_year(&text) {
        year = text[index..index + 4].parse::<i32>().ok();
        text.truncate(index);
    }

    let mut words: Vec<&str> = text.split_whitespace().collect();
    // Release junk always trails the title, so the first strong marker ends it.
    // Only unambiguous markers qualify: a film called "Web of Lies" must keep
    // its title.
    if let Some(index) = words
        .iter()
        .position(|word| is_release_marker(&word.to_ascii_lowercase()))
    {
        words.truncate(index);
    }
    let cleaned: Vec<&str> = words
        .into_iter()
        .filter(|word| !is_release_tag(&word.to_ascii_lowercase()))
        .collect();
    let title = cleaned.join(" ").trim().to_string();
    (
        title
            .trim_end_matches(['(', '[', '{', '-', ' '])
            .trim()
            .to_string(),
        year,
    )
}

/// Tokens that only ever appear in a scene name's tail.
fn is_release_marker(word: &str) -> bool {
    const MARKERS: &[&str] = &[
        "2160p", "1080p", "720p", "480p", "4k", "uhd", "hdr", "hdr10", "remux", "bluray",
        "blu-ray", "brrip", "bdrip", "webrip", "web-dl", "webdl", "hdtv", "dvdrip", "x264", "x265",
        "h264", "h265", "hevc", "avc", "10bit", "8bit", "truehd", "atmos", "dtshd",
    ];
    MARKERS.contains(&word)
        || word.starts_with("x264-")
        || word.starts_with("x265-")
        || word.starts_with("h264-")
        || word.starts_with("h265-")
        || word.starts_with("hevc-")
}

fn find_last_year(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut found = None;
    let mut index = 0;
    while index + 4 <= bytes.len() {
        let candidate = &text[index..index + 4];
        let looks_like_a_year = candidate.starts_with("19") || candidate.starts_with("20");
        let is_word_start = index == 0 || !bytes[index - 1].is_ascii_alphanumeric();
        let is_word_end = index + 4 == bytes.len() || !bytes[index + 4].is_ascii_alphanumeric();
        if looks_like_a_year
            && is_word_start
            && is_word_end
            && candidate.chars().all(|ch| ch.is_ascii_digit())
        {
            found = Some(index);
            index += 4;
            continue;
        }
        index += 1;
    }
    found
}

fn is_release_tag(word: &str) -> bool {
    const TAGS: &[&str] = &[
        "2160p", "1080p", "720p", "480p", "4k", "uhd", "hdr", "hdr10", "dv", "remux", "bluray",
        "blu-ray", "brrip", "bdrip", "webrip", "web-dl", "webdl", "web", "hdtv", "dvdrip", "dvd",
        "x264", "x265", "h264", "h265", "hevc", "avc", "10bit", "8bit", "aac", "ac3", "dts",
        "dtshd", "truehd", "atmos", "flac", "mp3", "proper", "repack", "extended", "uncut",
        "internal", "limited", "multi", "dual", "subs", "sub", "eng", "chi", "chs", "cht",
    ];
    TAGS.contains(&word)
        // Scene groups are glued to the codec (`x264-GROUP`): the first half is
        // already a tag, so drop the whole word.
        || word.starts_with("x264-")
        || word.starts_with("x265-")
        || word.starts_with("h264-")
        || word.starts_with("h265-")
        || word.starts_with("hevc-")
}

/// How sure the match is, in 0..1.
///
/// Deliberately strict: an exact title is 1.0, a title the candidate merely
/// contains is 0.8, anything looser is discarded.
pub fn confidence(requested: &str, candidate: &str) -> f64 {
    let requested = normalize(requested);
    let candidate = normalize(candidate);
    if requested.is_empty() || candidate.is_empty() {
        return 0.0;
    }
    if requested == candidate {
        return 1.0;
    }
    // "The Matrix" vs "The Matrix Reloaded" must not count as a match.
    if candidate.starts_with(&requested) || requested.starts_with(&candidate) {
        let (longer, shorter) = if candidate.len() >= requested.len() {
            (&candidate, &requested)
        } else {
            (&requested, &candidate)
        };
        let ratio = shorter.len() as f64 / longer.len() as f64;
        return if ratio >= 0.75 { 0.8 } else { 0.5 };
    }
    0.0
}

fn normalize(value: &str) -> String {
    value
        .chars()
        .filter(|ch| ch.is_alphanumeric())
        .flat_map(|ch| ch.to_lowercase())
        .collect()
}
