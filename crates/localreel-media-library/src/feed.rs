//! Feed ranking, folder grouping and series grouping helpers.
//!
//! Moved verbatim from `localreel-media/src/service.rs` in 18b so the library
//! read model owns the algorithms and the compatibility facade only delegates.
//! The `playback` string of a [`FeedItem`] is computed by the shared pure
//! [`localreel_media_playback`] strategy (the same implementation re-exported by
//! the legacy `playback::playback_mode` path); there is no private policy copy.
//!
//! No SQL and no `media_state` writes live here; [`crate::read`] feeds this
//! module the rows it read through [`crate::state_read`].

use std::collections::{HashMap, HashSet};

use localreel_media_contract::v1::{FeedItem, SeriesSummary};
use localreel_media_playback::{
    BuiltinPlaybackStrategy, PlaybackFacts, PlaybackStrategy, PlaybackUnavailable,
};
use localreel_storage_local::storage::normalize_local_path;
use localreel_storage_local::MediaUri;

use crate::series::series_id;

/// One row considered for the feed, before ranking.
#[derive(Debug, Clone)]
pub struct FeedCandidate {
    pub id: i64,
    pub title: Option<String>,
    pub filename: String,
    pub series_key: Option<String>,
    pub series_title: Option<String>,
    pub episode: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub duration: f64,
    pub position: f64,
    pub state_updated_at: i64,
    pub favorite: bool,
    pub liked: bool,
    pub created_at: i64,
    pub thumbnail_path: Option<String>,
}

impl FeedCandidate {
    fn finished(&self) -> bool {
        self.position > 0.0 && self.duration > 0.0 && self.position >= self.duration - 15.0
    }
}

/// One folder of the library, as the person filed it.
#[derive(Debug, Clone, PartialEq)]
pub struct LibraryFolder {
    /// Directory path below the source root, with `/` separators.
    pub path: String,
    pub count: i64,
    pub duration: f64,
}

/// Rank candidates and keep at most `limit` items.
///
/// Order: continue-watching (most recently resumed first), then unwatched
/// episodes grouped by series (newest series first, episodes ascending), then
/// unwatched single items (newest first), then finished items.
pub fn rank_feed(
    candidates: Vec<FeedCandidate>,
    limit: usize,
    offset: usize,
) -> (Vec<FeedItem>, i64) {
    rank_feed_with_strategy(candidates, limit, offset, Some(&BuiltinPlaybackStrategy))
        .expect("the built-in playback strategy is infallible")
}

/// Rank candidates and compute each item's playback string through the
/// installed strategy. `None` fails closed with `playback_strategy_unavailable`
/// before a mode is guessed; it never falls back to `direct`.
pub fn rank_feed_with_strategy(
    candidates: Vec<FeedCandidate>,
    limit: usize,
    offset: usize,
    strategy: Option<&dyn PlaybackStrategy>,
) -> Result<(Vec<FeedItem>, i64), PlaybackUnavailable> {
    use std::cmp::Ordering;

    let total = candidates.len() as i64;

    // Next episode per series, for autoplay.
    let mut series_episodes: HashMap<&str, Vec<(i64, i64)>> = HashMap::new();
    for candidate in &candidates {
        if let (Some(key), Some(episode)) = (candidate.series_key.as_deref(), candidate.episode) {
            series_episodes
                .entry(key)
                .or_default()
                .push((episode, candidate.id));
        }
    }
    for episodes in series_episodes.values_mut() {
        episodes.sort_unstable();
    }
    let mut next_by_id: HashMap<i64, i64> = HashMap::new();
    for episodes in series_episodes.values() {
        for window in episodes.windows(2) {
            next_by_id.insert(window[0].1, window[1].1);
        }
    }

    let mut ordered: Vec<&FeedCandidate> = Vec::with_capacity(candidates.len());
    let mut seen: HashSet<i64> = HashSet::new();
    fn push<'a>(
        ordered: &mut Vec<&'a FeedCandidate>,
        seen: &mut HashSet<i64>,
        candidate: &'a FeedCandidate,
    ) {
        if seen.insert(candidate.id) {
            ordered.push(candidate);
        }
    }

    let mut resume: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.position > 0.0 && !candidate.finished())
        .collect();
    resume.sort_by(|left, right| {
        right
            .state_updated_at
            .cmp(&left.state_updated_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in resume {
        push(&mut ordered, &mut seen, candidate);
    }

    let mut groups: HashMap<&str, Vec<&FeedCandidate>> = HashMap::new();
    for candidate in &candidates {
        if candidate.position > 0.0 {
            continue;
        }
        if let Some(key) = candidate.series_key.as_deref() {
            groups.entry(key).or_default().push(candidate);
        }
    }
    let mut groups: Vec<(&str, Vec<&FeedCandidate>)> = groups.into_iter().collect();
    groups.sort_by(|left, right| {
        let newest = |episodes: &[&FeedCandidate]| {
            episodes
                .iter()
                .map(|candidate| candidate.created_at)
                .max()
                .unwrap_or(0)
        };
        newest(&right.1)
            .cmp(&newest(&left.1))
            .then_with(|| left.0.cmp(right.0))
    });
    for (_, mut episodes) in groups {
        episodes.sort_by(|left, right| match (left.episode, right.episode) {
            (Some(a), Some(b)) => a.cmp(&b),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => left.filename.cmp(&right.filename),
        });
        for candidate in episodes {
            push(&mut ordered, &mut seen, candidate);
        }
    }

    let mut singles: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.position <= 0.0 && candidate.series_key.is_none())
        .collect();
    singles.sort_by(|left, right| {
        right
            .created_at
            .cmp(&left.created_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in singles {
        push(&mut ordered, &mut seen, candidate);
    }

    let mut finished: Vec<&FeedCandidate> = candidates
        .iter()
        .filter(|candidate| candidate.finished())
        .collect();
    finished.sort_by(|left, right| {
        right
            .state_updated_at
            .cmp(&left.state_updated_at)
            .then(right.id.cmp(&left.id))
    });
    for candidate in finished {
        push(&mut ordered, &mut seen, candidate);
    }

    let items = ordered
        .into_iter()
        .skip(offset)
        .take(limit)
        .map(|candidate| -> Result<FeedItem, PlaybackUnavailable> {
            let provider = strategy.ok_or_else(PlaybackUnavailable::strategy_unavailable)?;
            let facts = PlaybackFacts::new(
                candidate.video_codec.as_deref(),
                candidate.audio_codec.as_deref(),
                &candidate.filename,
            );
            let mode = provider.mode(&facts)?;
            Ok(FeedItem {
                id: candidate.id,
                title: candidate.title.clone(),
                filename: candidate.filename.clone(),
                series_key: candidate.series_key.clone(),
                series_title: candidate.series_title.clone(),
                episode: candidate.episode,
                width: candidate.width,
                height: candidate.height,
                duration: candidate.duration,
                position: candidate.position,
                finished: candidate.finished(),
                favorite: candidate.favorite,
                liked: candidate.liked,
                playback: mode.as_str().to_string(),
                next_id: next_by_id.get(&candidate.id).copied(),
                created_at: candidate.created_at,
                thumbnail_path: candidate.thumbnail_path.clone(),
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok((items, total))
}

// ---------------------------------------------------------------------------
// Folder keys
// ---------------------------------------------------------------------------

/// A path with `/` separators and without Windows' verbatim prefix, so a
/// `file:///` source URI and a media row's plain path compare the same way.
fn slashed(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('\\', "/")
}

/// The directory a file sits in, relative to its source root.
///
/// Files directly in the root all land in `""`, which the UI shows as the name
/// of the source itself rather than as a blank row.
pub fn folder_of(root: &str, path: &str) -> String {
    let root = slashed(root);
    let root = root.trim_end_matches('/');
    let path = slashed(path);
    let relative = path
        .strip_prefix(root)
        .unwrap_or(&path)
        .trim_start_matches('/');
    match relative.rfind('/') {
        Some(index) => relative[..index].to_string(),
        None => String::new(),
    }
}

/// The folder key for a file in the source at `root_uri`.
///
/// Sources are stored as `file:///…` URIs while `media.canonical_path` keeps the
/// plain path, so both sides go through [`slashed`] first. A source that is not
/// local has no directory structure we can see, so its files all sit in the
/// root key rather than being left out of the folders and the counts.
pub fn folder_key(root_uri: &str, path: &str) -> String {
    match MediaUri::parse(root_uri) {
        Ok(MediaUri::Local(root)) => {
            folder_of(&normalize_local_path(&root).to_string_lossy(), path)
        }
        _ => String::new(),
    }
}

// ---------------------------------------------------------------------------
// Series grouping
// ---------------------------------------------------------------------------

/// One episode row as seen by the series grouping.
pub struct SeriesEpisode {
    pub key: String,
    pub series_title: Option<String>,
    pub episode: Option<i64>,
    pub media_id: i64,
    pub media_duration: Option<f64>,
    pub thumbnail_path: Option<String>,
    pub media_updated_at: i64,
    pub position: Option<f64>,
    pub state_duration: Option<f64>,
    pub state_updated_at: Option<i64>,
}

/// Group one account's episode rows into show summaries.
pub fn group_series(episodes: Vec<SeriesEpisode>) -> Vec<SeriesSummary> {
    let mut groups: HashMap<String, Vec<SeriesEpisode>> = HashMap::new();
    for episode in episodes {
        groups.entry(episode.key.clone()).or_default().push(episode);
    }
    let mut summaries: Vec<SeriesSummary> = groups
        .into_iter()
        .map(|(key, mut episodes)| build_series_summary(&key, &mut episodes))
        .collect();
    // Newest activity first, then title; the key only breaks exact ties so the
    // order stays stable across calls.
    summaries.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.title.cmp(&right.title))
            .then_with(|| left.key.cmp(&right.key))
    });
    summaries
}

fn build_series_summary(key: &str, episodes: &mut [SeriesEpisode]) -> SeriesSummary {
    debug_assert!(!episodes.is_empty(), "a series group is never empty");
    // `episode IS NULL` sorts first in SQLite, which would put specials before
    // the show, so order explicitly: numbered episodes ascending, then
    // specials/movies by id.
    episodes.sort_by_key(|episode| {
        (
            episode.episode.is_none(),
            episode.episode.unwrap_or(0),
            episode.media_id,
        )
    });
    let title = episodes
        .iter()
        .find_map(|episode| {
            episode
                .series_title
                .as_deref()
                .map(str::trim)
                .filter(|title| !title.is_empty())
        })
        .map(str::to_string)
        .unwrap_or_else(|| series_title_from_key(key));
    let watched_count = episodes
        .iter()
        .filter(|episode| {
            let Some(position) = episode.position else {
                return false;
            };
            let duration = episode.state_duration.unwrap_or(0.0);
            position > 0.0 && (duration <= 0.0 || position / duration >= 0.95)
        })
        .count() as i64;
    // The most recently touched episode; the episode number only breaks a tie
    // between two states written in the same second.
    let latest_state = episodes
        .iter()
        .filter_map(|episode| {
            episode
                .state_updated_at
                .map(|updated_at| (updated_at, episode))
        })
        .min_by_key(|(updated_at, episode)| {
            (
                std::cmp::Reverse(*updated_at),
                episode.episode.is_none(),
                episode.episode.unwrap_or(0),
                episode.media_id,
            )
        });
    let (last_media_id, last_position, last_duration) = match latest_state {
        Some((_, episode)) => (
            episode.media_id,
            episode.position.unwrap_or(0.0),
            episode.state_duration.unwrap_or(0.0),
        ),
        None => {
            // Nothing watched yet: point at the first episode with the media
            // row's duration so the client can render a progress bar.
            let first = &episodes[0];
            (first.media_id, 0.0, first.media_duration.unwrap_or(0.0))
        }
    };
    let poster = episodes
        .iter()
        .find(|episode| {
            episode
                .thumbnail_path
                .as_deref()
                .is_some_and(|path| !path.is_empty())
        })
        .unwrap_or(&episodes[0]);
    SeriesSummary {
        id: series_id(key),
        key: key.to_string(),
        title,
        episode_count: episodes.len() as i64,
        watched_count,
        last_media_id,
        last_position,
        last_duration,
        poster_media_id: poster.media_id,
        thumbnail_path: poster.thumbnail_path.clone(),
        updated_at: episodes
            .iter()
            .map(|episode| episode.media_updated_at)
            .max()
            .unwrap_or(0),
    }
}

/// Fallback title: the last segment of the normalized directory key.
fn series_title_from_key(key: &str) -> String {
    key.rsplit(['/', '\\'])
        .next()
        .unwrap_or(key)
        .trim()
        .to_string()
}
