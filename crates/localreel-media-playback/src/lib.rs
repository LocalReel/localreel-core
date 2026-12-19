//! Pure playback policy shared by the library feed, the compatibility facade
//! and independent consumers.
//!
//! The legacy `localreel_media::playback::playback_mode` rule lives here as the
//! single implementation. This crate has no database, filesystem, kernel,
//! job-queue, network, tokio or FFmpeg dependency: callers provide the few
//! probe facts and receive a `direct | remux | transcode` mode.
//!
//! `PlaybackStrategy` is the replaceable seam around that rule. A default
//! `BuiltinPlaybackStrategy` is always available to legacy callers; a caller may
//! install an alternative provider or observe a missing provider (fail-closed
//! with [`PLAYBACK_STRATEGY_UNAVAILABLE`], never a silent direct-play fallback).

use std::fmt;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub mod session;
pub use session::{DisplacedJob, PlaybackSession, PlaybackSessionManager};

/// Capability name of the replaceable playback-strategy provider.
pub const PLAYBACK_STRATEGY_CAPABILITY: &str = "playback.strategy";
/// Frozen v1 contract version of this crate's strategy seam.
pub const PLAYBACK_STRATEGY_VERSION: &str = "1.0.0";
/// Provider id of the built-in compatibility strategy.
pub const BUILTIN_STRATEGY_PROVIDER: &str = "playback.strategy.builtin";
/// Exclusive slot held by the active strategy provider.
pub const PLAYBACK_STRATEGY_SLOT: &str = "playback-strategy";
/// Stable capability-missing code when no strategy provider is installed.
pub const PLAYBACK_STRATEGY_UNAVAILABLE: &str = "playback_strategy_unavailable";

/// The three playback modes of the legacy policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlaybackMode {
    Direct,
    Remux,
    Transcode,
}

impl PlaybackMode {
    /// Wire string used by `FeedItem.playback` and the legacy API.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Remux => "remux",
            Self::Transcode => "transcode",
        }
    }

    /// Parse the wire string; unknown values are rejected rather than guessed.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "direct" => Some(Self::Direct),
            "remux" => Some(Self::Remux),
            "transcode" => Some(Self::Transcode),
            _ => None,
        }
    }
}

impl fmt::Display for PlaybackMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// The probe facts needed by the mode policy.
///
/// Unknown or missing codecs stay `None` and are treated conservatively (a
/// transcode unless the container/codec combination is explicitly direct).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaybackFacts<'a> {
    pub video_codec: Option<&'a str>,
    pub audio_codec: Option<&'a str>,
    pub filename: &'a str,
}

impl<'a> PlaybackFacts<'a> {
    pub const fn new(
        video_codec: Option<&'a str>,
        audio_codec: Option<&'a str>,
        filename: &'a str,
    ) -> Self {
        Self {
            video_codec,
            audio_codec,
            filename,
        }
    }

    /// Built-in rule shared with the legacy API helper.
    pub fn mode(&self) -> PlaybackMode {
        builtin_mode(self)
    }
}

fn remux_container(extension: Option<&str>) -> bool {
    matches!(
        extension,
        Some("mkv") | Some("mov") | Some("ts") | Some("m2ts") | Some("flv") | Some("avi")
    )
}

fn builtin_mode(facts: &PlaybackFacts<'_>) -> PlaybackMode {
    let extension = Path::new(facts.filename)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase());
    let video = facts.video_codec.unwrap_or("").to_ascii_lowercase();
    let audio = facts.audio_codec.unwrap_or("none").to_ascii_lowercase();
    let video_is_h264 = matches!(video.as_str(), "h264" | "avc" | "avc1");
    let audio_is_safe = matches!(audio.as_str(), "aac" | "mp3" | "none");

    let direct = match extension.as_deref() {
        Some("mp4") | Some("m4v") => {
            video_is_h264 && matches!(audio.as_str(), "aac" | "mp3" | "none")
        }
        Some("webm") => {
            matches!(video.as_str(), "vp8" | "vp9")
                && matches!(audio.as_str(), "opus" | "vorbis" | "none")
        }
        _ => false,
    };
    if direct {
        return PlaybackMode::Direct;
    }
    if remux_container(extension.as_deref()) && video_is_h264 && audio_is_safe {
        return PlaybackMode::Remux;
    }
    PlaybackMode::Transcode
}

/// Legacy `playback_mode` rule, now owned by this pure crate.
pub fn playback_mode(
    video_codec: Option<&str>,
    audio_codec: Option<&str>,
    filename: &str,
) -> PlaybackMode {
    builtin_mode(&PlaybackFacts::new(video_codec, audio_codec, filename))
}

/// Structured reason a strategy could not produce a mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackUnavailable {
    pub code: &'static str,
    pub message: String,
}

impl PlaybackUnavailable {
    pub fn strategy_unavailable() -> Self {
        Self {
            code: PLAYBACK_STRATEGY_UNAVAILABLE,
            message: "no active playback strategy provider is installed".to_string(),
        }
    }
}

impl fmt::Display for PlaybackUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for PlaybackUnavailable {}

/// Replaceable strategy provider seam.
pub trait PlaybackStrategy: Send + Sync {
    /// Provider id such as `playback.strategy.builtin`.
    fn provider(&self) -> &'static str;
    /// Decide the mode for one item; an error must be fail-closed.
    fn mode(&self, facts: &PlaybackFacts<'_>) -> Result<PlaybackMode, PlaybackUnavailable>;
}

/// The built-in compatibility strategy. It is the only implementation used by
/// the legacy default path and exactly mirrors the pre-18c rule.
#[derive(Debug, Default, Clone, Copy)]
pub struct BuiltinPlaybackStrategy;

impl PlaybackStrategy for BuiltinPlaybackStrategy {
    fn provider(&self) -> &'static str {
        BUILTIN_STRATEGY_PROVIDER
    }

    fn mode(&self, facts: &PlaybackFacts<'_>) -> Result<PlaybackMode, PlaybackUnavailable> {
        Ok(builtin_mode(facts))
    }
}

/// Frozen v1 descriptor of a playback strategy provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct PlaybackStrategyDescriptor {
    pub capability: &'static str,
    pub version: &'static str,
    pub provider: &'static str,
    pub slot: &'static str,
    pub pure: bool,
}

/// Descriptor of the built-in compatibility provider.
pub const BUILTIN_STRATEGY: PlaybackStrategyDescriptor = PlaybackStrategyDescriptor {
    capability: PLAYBACK_STRATEGY_CAPABILITY,
    version: PLAYBACK_STRATEGY_VERSION,
    provider: BUILTIN_STRATEGY_PROVIDER,
    slot: PLAYBACK_STRATEGY_SLOT,
    pure: true,
};

/// Single-active strategy registry used by candidate assemblies and the
/// library. Replacing a provider swaps the one active Arc; no fan-out exists.
#[derive(Clone, Default)]
pub struct PlaybackStrategyRegistry {
    active: Option<Arc<dyn PlaybackStrategy>>,
}

impl fmt::Debug for PlaybackStrategyRegistry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PlaybackStrategyRegistry")
            .field("active", &self.active_provider())
            .finish()
    }
}

impl PlaybackStrategyRegistry {
    /// Built-in strategy as used by legacy callers.
    pub fn builtin() -> Self {
        Self {
            active: Some(Arc::new(BuiltinPlaybackStrategy)),
        }
    }

    /// No strategy installed: every decision fails closed with
    /// `playback_strategy_unavailable`.
    pub fn missing() -> Self {
        Self { active: None }
    }

    /// Assemble from an optional provider.
    pub fn from_provider(active: Option<Arc<dyn PlaybackStrategy>>) -> Self {
        Self { active }
    }

    pub fn active_provider(&self) -> Option<&'static str> {
        self.active.as_deref().map(PlaybackStrategy::provider)
    }

    /// Clone the currently installed single provider for a consumer that
    /// stores its own active strategy (for example `MediaLibrary`). `None`
    /// means the registry is deliberately missing and callers must fail
    /// closed rather than install a builtin fallback.
    pub fn active_strategy(&self) -> Option<Arc<dyn PlaybackStrategy>> {
        self.active.clone()
    }

    pub fn is_available(&self) -> bool {
        self.active.is_some()
    }

    /// Replace the single active provider. The old provider is dropped; no
    /// parallel registry or fan-out is retained.
    pub fn replace(&mut self, provider: Option<Arc<dyn PlaybackStrategy>>) {
        self.active = provider;
    }

    /// Ask the active provider; missing is a structured error, never a silent
    /// direct-play fallback.
    pub fn mode(&self, facts: &PlaybackFacts<'_>) -> Result<PlaybackMode, PlaybackUnavailable> {
        match &self.active {
            Some(strategy) => strategy.mode(facts),
            None => Err(PlaybackUnavailable::strategy_unavailable()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expect(video: Option<&str>, audio: Option<&str>, filename: &str, mode: PlaybackMode) {
        assert_eq!(playback_mode(video, audio, filename), mode);
        assert_eq!(
            PlaybackFacts::new(video, audio, filename).mode(),
            mode,
            "{filename}"
        );
        assert_eq!(mode.as_str(), mode.to_string());
        assert_eq!(PlaybackMode::parse(mode.as_str()), Some(mode));
    }

    #[test]
    fn legacy_policy_matrix_is_preserved() {
        expect(Some("h264"), Some("aac"), "movie.mp4", PlaybackMode::Direct);
        expect(Some("avc1"), Some("mp3"), "movie.m4v", PlaybackMode::Direct);
        expect(Some("vp9"), Some("opus"), "clip.webm", PlaybackMode::Direct);
        expect(Some("h264"), Some("aac"), "movie.MKV", PlaybackMode::Remux);
        expect(Some("avc"), Some("mp3"), "movie.mov", PlaybackMode::Remux);
        expect(Some("h264"), None, "movie.ts", PlaybackMode::Remux);
        expect(
            Some("h264"),
            Some("aac"),
            "notes.txt",
            PlaybackMode::Transcode,
        );
        expect(
            Some("hevc"),
            Some("aac"),
            "movie.mkv",
            PlaybackMode::Transcode,
        );
        expect(
            Some("h264"),
            Some("ac3"),
            "movie.mkv",
            PlaybackMode::Transcode,
        );
        expect(None, None, "unknown", PlaybackMode::Transcode);
        expect(None, None, "movie.mp4", PlaybackMode::Transcode);
        expect(
            Some("vp8"),
            Some("vorbis"),
            "movie.webm",
            PlaybackMode::Direct,
        );
        expect(
            Some("vp8"),
            Some("aac"),
            "movie.webm",
            PlaybackMode::Transcode,
        );
        expect(
            Some("h264"),
            Some("aac"),
            "movie.mkv?download=1",
            PlaybackMode::Transcode,
        );
    }

    #[test]
    fn builtin_provider_descriptor_and_registry_are_single_active() {
        assert_eq!(BUILTIN_STRATEGY.provider, BUILTIN_STRATEGY_PROVIDER);
        assert_eq!(BUILTIN_STRATEGY.capability, "playback.strategy");
        assert_eq!(BUILTIN_STRATEGY.version, "1.0.0");
        assert_eq!(BUILTIN_STRATEGY.slot, "playback-strategy");

        let registry = PlaybackStrategyRegistry::builtin();
        assert_eq!(
            registry.active_provider(),
            Some("playback.strategy.builtin")
        );
        let facts = PlaybackFacts::new(Some("h264"), Some("aac"), "movie.mkv");
        assert_eq!(registry.mode(&facts), Ok(PlaybackMode::Remux));
    }

    #[test]
    fn missing_strategy_fails_closed_and_never_guesses_direct() {
        let mut registry = PlaybackStrategyRegistry::missing();
        assert!(!registry.is_available());
        let facts = PlaybackFacts::new(Some("h264"), Some("aac"), "movie.mp4");
        let error = registry.mode(&facts).unwrap_err();
        assert_eq!(error.code, PLAYBACK_STRATEGY_UNAVAILABLE);
        assert!(error.to_string().contains(PLAYBACK_STRATEGY_UNAVAILABLE));

        // Installing a strategy is explicit; replacing swaps the only provider.
        registry.replace(Some(Arc::new(BuiltinPlaybackStrategy)));
        assert_eq!(registry.mode(&facts), Ok(PlaybackMode::Direct));
        registry.replace(None);
        assert!(registry.mode(&facts).is_err());
    }

    #[test]
    fn an_alternative_provider_is_authoritative() {
        #[derive(Debug)]
        struct AlwaysRemux;
        impl PlaybackStrategy for AlwaysRemux {
            fn provider(&self) -> &'static str {
                "playback.strategy.test-alt"
            }
            fn mode(
                &self,
                _facts: &PlaybackFacts<'_>,
            ) -> Result<PlaybackMode, PlaybackUnavailable> {
                Ok(PlaybackMode::Remux)
            }
        }

        let registry = PlaybackStrategyRegistry::from_provider(Some(Arc::new(AlwaysRemux)));
        assert_eq!(
            registry.active_provider(),
            Some("playback.strategy.test-alt")
        );
        let facts = PlaybackFacts::new(Some("h264"), Some("aac"), "movie.mp4");
        assert_eq!(registry.mode(&facts), Ok(PlaybackMode::Remux));
        // The free built-in policy is unaffected by an assembly-level choice.
        assert_eq!(facts.mode(), PlaybackMode::Direct);
    }
}
