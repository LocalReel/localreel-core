//! Optional external metadata: network adapter half (compatibility layer).
//!
//! 18b splits the old module:
//!
//! * pure matching (`clean_title`, `confidence`, the `MetadataProvider` trait
//!   and its DTOs) moved to `localreel-media-library::metadata` and is
//!   re-exported here, so every old path still resolves;
//! * the network adapter (`TmdbProvider`, `provider_from_config`,
//!   `parse_tmdb_search`) stays in the compatibility layer so the library has
//!   no HTTP dependency and the server keeps constructing the configured
//!   provider exactly as before;
//! * the metadata *store* (`media_metadata`) moved with the library.
//!
//! A usable library does not need this: filenames, thumbnails and the series
//! parser already give a complete experience. Adding posters and descriptions
//! is opt-in (`[metadata] provider = "tmdb"`), and a failed lookup must never
//! make a scan or a playback worse — every error here is a warning.

use std::io::Read;
use std::time::Duration;

use localreel_kernel::config::{MetadataConfig, MetadataProvider as ConfiguredProvider};

pub use localreel_media_library::metadata::{
    clean_title, confidence, MetadataCandidate, MetadataProvider, MetadataQuery,
    CONFIDENCE_THRESHOLD,
};

const TMDB_API: &str = "https://api.themoviedb.org/3";
const TMDB_IMAGE: &str = "https://image.tmdb.org/t/p/w500";
const NETWORK_TIMEOUT: Duration = Duration::from_secs(15);

/// Build the provider the configuration asks for.
///
/// `tmdb` without an API key degrades to "no provider" instead of failing at
/// startup: a missing key is a configuration mistake, not a reason to stop.
pub fn provider_from_config(config: &MetadataConfig) -> Option<Box<dyn MetadataProvider>> {
    match config.provider {
        ConfiguredProvider::None => None,
        ConfiguredProvider::Tmdb => {
            let key = config.api_key.as_deref()?.trim();
            if key.is_empty() {
                return None;
            }
            Some(Box::new(TmdbProvider::new(
                key.to_string(),
                config.language.clone(),
            )))
        }
    }
}

/// The TMDB client.
pub struct TmdbProvider {
    api_key: String,
    language: String,
    agent: ureq::Agent,
}

impl TmdbProvider {
    pub fn new(api_key: String, language: String) -> Self {
        Self {
            api_key,
            language,
            agent: ureq::AgentBuilder::new().timeout(NETWORK_TIMEOUT).build(),
        }
    }

    fn search_path(&self, query: &MetadataQuery) -> String {
        let kind = if query.series { "tv" } else { "movie" };
        let mut path = format!(
            "{TMDB_API}/search/{kind}?api_key={}&language={}&query={}",
            self.api_key,
            urlencode(&self.language),
            urlencode(&query.title)
        );
        if !query.series {
            if let Some(year) = query.year {
                path.push_str(&format!("&year={year}"));
            }
        }
        path
    }
}

impl MetadataProvider for TmdbProvider {
    fn name(&self) -> &'static str {
        "tmdb"
    }

    fn search(&self, query: &MetadataQuery) -> Result<Option<MetadataCandidate>, String> {
        let path = self.search_path(query);
        let response = self
            .agent
            .get(&path)
            .call()
            .map_err(|error| format!("TMDB request failed: {error}"))?;
        let mut body = String::new();
        response
            .into_reader()
            .take(4 * 1024 * 1024)
            .read_to_string(&mut body)
            .map_err(|error| format!("TMDB response could not be read: {error}"))?;

        let Some(mut candidate) = parse_tmdb_search(&body)? else {
            return Ok(None);
        };
        candidate.confidence = confidence(&query.title, &candidate.title);
        if candidate.confidence < CONFIDENCE_THRESHOLD {
            return Ok(None);
        }
        Ok(Some(candidate))
    }

    fn download(&self, url: &str) -> Result<Vec<u8>, String> {
        if !url.starts_with("https://image.tmdb.org/") {
            return Err("refusing to download a poster from an unexpected host".to_string());
        }
        let response = self
            .agent
            .get(url)
            .call()
            .map_err(|error| format!("poster download failed: {error}"))?;
        let mut bytes = Vec::new();
        response
            .into_reader()
            .take(8 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|error| format!("poster could not be read: {error}"))?;
        Ok(bytes)
    }
}

/// Parse the first result of a TMDB search.
///
/// Pure, so the JSON contract is tested without a network. `title` and
/// `first_air_date` are the TV spellings of `name`/`release_date`.
pub fn parse_tmdb_search(body: &str) -> Result<Option<MetadataCandidate>, String> {
    let value: serde_json::Value =
        serde_json::from_str(body).map_err(|error| format!("invalid TMDB JSON: {error}"))?;
    let Some(first) = value["results"]
        .as_array()
        .and_then(|results| results.first())
    else {
        return Ok(None);
    };
    let Some(id) = first["id"].as_i64() else {
        return Ok(None);
    };
    let title = first["title"]
        .as_str()
        .or_else(|| first["name"].as_str())
        .unwrap_or_default()
        .to_string();
    if title.is_empty() {
        return Ok(None);
    }
    let image = |key: &str| {
        first[key]
            .as_str()
            .filter(|path| !path.is_empty())
            .map(|path| format!("{TMDB_IMAGE}{path}"))
    };
    Ok(Some(MetadataCandidate {
        provider_id: id.to_string(),
        title,
        overview: first["overview"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        release_date: first["release_date"]
            .as_str()
            .or_else(|| first["first_air_date"].as_str())
            .filter(|text| !text.is_empty())
            .map(str::to_string),
        vote_average: first["vote_average"].as_f64(),
        poster_url: image("poster_path"),
        backdrop_url: image("backdrop_path"),
        confidence: 0.0,
    }))
}

/// Minimal percent-encoding for query values (space, `&`, `=`, non-ASCII).
fn urlencode(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    for byte in value.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                output.push(*byte as char)
            }
            _ => output.push_str(&format!("%{byte:02X}")),
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_movie_result_parses_into_a_candidate() {
        let body = r#"{
            "results": [
                {"id": 603, "title": "The Matrix", "overview": "A hacker learns the truth.",
                 "release_date": "1999-03-31", "vote_average": 8.2,
                 "poster_path": "/abc.jpg", "backdrop_path": "/bg.jpg"}
            ]
        }"#;
        let candidate = parse_tmdb_search(body).unwrap().unwrap();
        assert_eq!(candidate.provider_id, "603");
        assert_eq!(candidate.title, "The Matrix");
        assert_eq!(
            candidate.poster_url.as_deref(),
            Some("https://image.tmdb.org/t/p/w500/abc.jpg")
        );
        assert_eq!(candidate.release_date.as_deref(), Some("1999-03-31"));
        assert_eq!(candidate.vote_average, Some(8.2));
    }

    #[test]
    fn a_tv_result_uses_its_own_field_names() {
        let body = r#"{"results": [{"id": 1399, "name": "Game of Thrones",
            "first_air_date": "2011-04-17"}]}"#;
        let candidate = parse_tmdb_search(body).unwrap().unwrap();
        assert_eq!(candidate.title, "Game of Thrones");
        assert_eq!(candidate.release_date.as_deref(), Some("2011-04-17"));
        assert_eq!(candidate.poster_url, None);
    }

    #[test]
    fn an_empty_or_malformed_result_is_not_an_error() {
        assert!(parse_tmdb_search(r#"{"results": []}"#).unwrap().is_none());
        assert!(parse_tmdb_search(r#"{"results": [{"overview": "x"}]}"#)
            .unwrap()
            .is_none());
        assert!(parse_tmdb_search("not json").is_err());
    }

    #[test]
    fn the_query_is_url_encoded() {
        assert_eq!(urlencode("The Matrix"), "The%20Matrix");
        assert_eq!(urlencode("你好"), "%E4%BD%A0%E5%A5%BD");
        assert_eq!(urlencode("a&b=c"), "a%26b%3Dc");
    }

    #[test]
    fn a_provider_without_a_key_is_not_built() {
        let mut config = MetadataConfig {
            provider: ConfiguredProvider::Tmdb,
            api_key: None,
            language: "en-US".into(),
        };
        assert!(provider_from_config(&config).is_none());
        config.api_key = Some("  ".into());
        assert!(provider_from_config(&config).is_none());
        config.api_key = Some("secret".into());
        assert!(provider_from_config(&config).is_some());
    }
}
