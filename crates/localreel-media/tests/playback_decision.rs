//! T04/04a: pure playback decision layer and bypass comparison tests.
//!
//! Every test here is pure (no files, jobs, network or clocks). The old
//! helpers and their tests stay untouched in `src/playback.rs`; these tests
//! pin the new decision layer, the S02/J03 matrices and the old-versus-new
//! comparison helper.

use localreel_media::playback::{
    compare_legacy_playback, decide_playback, direct_play_supported, is_hls,
    legacy_browser_backends, legacy_browser_capabilities, legacy_browser_input,
    media_facts_from_media, playback_mode, preferred_preset, preset_by_name, transcode_variant_key,
    AudioTrackFacts, BackendState, ClientPlaybackCapabilities, DeclaredLimit, DegradeAcceptance,
    DegradeConstraint, DeliveryPreference, HdrFormat, LegacyPreset, MediaFacts, NetworkConditions,
    PlaybackAction, PlaybackDecision, PlaybackDecisionInput, PlaybackEnvironment, PlaybackMode,
    PlaybackPreferences, PlaybackStatus, PlaybackTarget, ProcessingBackends, ReasonCode,
    SubtitleDelivery, SubtitlePreference, SubtitleSource, SubtitleTrackFacts, Support, SupportList,
    UnknownDimension, STREAM_COPY,
};
use localreel_media::Media;
use serde_json::Value;

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

fn media_row(
    id: i64,
    uri: &str,
    filename: &str,
    video: Option<&str>,
    audio: Option<&str>,
) -> Media {
    Media {
        id,
        uid: format!("u{id}"),
        source_id: 1,
        uri: uri.into(),
        canonical_path: uri.into(),
        filename: filename.into(),
        title: None,
        duration: Some(10.0),
        width: Some(1280),
        height: Some(720),
        file_size: 1,
        modified_at: 1,
        video_codec: video.map(str::to_string),
        audio_codec: audio.map(str::to_string),
        bitrate: None,
        thumbnail_path: None,
        missing_at: None,
        created_at: 1,
        updated_at: 1,
        series_key: None,
        series_title: None,
        episode: None,
        series_id: None,
    }
}

fn s02_rows() -> Vec<(&'static str, Media)> {
    vec![
        (
            "mp4-h264-aac",
            media_row(1, "file:///D:/a.mp4", "a.mp4", Some("h264"), Some("aac")),
        ),
        (
            "mkv-h264-aac",
            media_row(2, "file:///D:/a.mkv", "a.mkv", Some("h264"), Some("aac")),
        ),
        (
            "mkv-hevc-aac",
            media_row(3, "file:///D:/b.mkv", "b.mkv", Some("hevc"), Some("aac")),
        ),
        (
            "mkv-unknown",
            media_row(4, "file:///D:/c.mkv", "c.mkv", None, None),
        ),
    ]
}

fn reason_names(decision: &PlaybackDecision) -> Vec<&'static str> {
    decision
        .reasons
        .iter()
        .map(|reason| reason.as_str())
        .collect()
}

fn unknown_names(decision: &PlaybackDecision) -> Vec<&'static str> {
    decision
        .unknowns
        .iter()
        .map(|dimension| dimension.as_str())
        .collect()
}

fn assert_reasons(decision: &PlaybackDecision, expected: &[&str]) {
    assert_eq!(
        reason_names(decision),
        expected,
        "unexpected reasons for {decision:#?}"
    );
}

fn assert_unknowns(decision: &PlaybackDecision, expected: &[&str]) {
    assert_eq!(
        unknown_names(decision),
        expected,
        "unexpected unknowns for {decision:#?}"
    );
}

fn decision_invariant_violations(decision: &PlaybackDecision) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |condition: bool, message: &str| {
        if condition {
            out.push(message.to_string());
        }
    };
    let reasons = reason_names(decision);
    let sorted_reasons = {
        let mut copy = reasons.clone();
        copy.sort_unstable();
        copy.dedup();
        copy
    };
    push(reasons != sorted_reasons, "reasons not sorted/deduplicated");

    let unknowns = unknown_names(decision);
    let sorted_unknowns = {
        let mut copy = unknowns.clone();
        copy.sort_unstable();
        copy.dedup();
        copy
    };
    push(
        unknowns != sorted_unknowns,
        "unknowns not sorted/deduplicated",
    );

    let constraints = decision.constraints.clone();
    let sorted_constraints = {
        let mut copy = constraints.clone();
        copy.sort();
        copy.dedup();
        copy
    };
    push(
        constraints != sorted_constraints,
        "constraints not sorted/deduplicated",
    );

    push(
        decision.requires_authorization != (decision.status == PlaybackStatus::NeedsAuthorization),
        "only NeedsAuthorization requires authorization",
    );
    if decision.requires_new_job {
        push(
            decision.status != PlaybackStatus::Executable,
            "requires_new_job without Executable",
        );
        push(
            decision.action == PlaybackAction::Direct,
            "Direct plan requires a new job",
        );
    }
    if decision.status != PlaybackStatus::Executable && decision.requires_new_job {
        push(true, "non-executable decision requires a new job");
    }
    if decision.action == PlaybackAction::Direct {
        push(decision.target.is_some(), "Direct plan has a target");
        push(
            !decision.constraints.is_empty(),
            "Direct plan has constraints",
        );
        push(
            decision.legacy_preset.is_some(),
            "Direct plan has a legacy preset",
        );
        push(decision.requires_new_job, "Direct plan requires a new job");
    }
    if decision.action == PlaybackAction::Degrade && decision.constraints.is_empty() {
        push(true, "Degrade plan without constraints");
    }
    out
}

fn assert_decision_invariants(decision: &PlaybackDecision) {
    let violations = decision_invariant_violations(decision);
    assert!(
        violations.is_empty(),
        "decision invariant violations: {violations:?}\n{decision:#?}"
    );
}

fn full_client() -> ClientPlaybackCapabilities {
    ClientPlaybackCapabilities {
        containers: SupportList::Supported(vec!["mp4".into(), "mkv".into()]),
        video_codecs: SupportList::Supported(vec!["h264".into(), "hevc".into()]),
        audio_codecs: SupportList::Supported(vec!["aac".into(), "mp3".into()]),
        hdr: SupportList::Supported(vec!["sdr".into()]),
        max_width: DeclaredLimit::Known(3840),
        max_height: DeclaredLimit::Known(2160),
        max_bit_depth: DeclaredLimit::Known(10),
        max_bitrate_bps: DeclaredLimit::Unlimited,
        embedded_subtitles: Support::Supported,
        sidecar_subtitles: Support::Supported,
        hls: Support::Supported,
    }
}

fn j03_backends() -> ProcessingBackends {
    ProcessingBackends {
        remux: BackendState::Available,
        audio_encoders: SupportList::Supported(vec!["aac".into(), "mp3".into()]),
        video_encoders: SupportList::Supported(vec!["h264".into(), "hevc".into()]),
        hardware_acceleration: BackendState::Available,
        subtitle_burn_in: BackendState::Available,
        hls_packaging: BackendState::Available,
    }
}

fn hevc_mkv_facts() -> MediaFacts {
    MediaFacts {
        container: Some("mkv".into()),
        filename: Some("episode.mkv".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(10),
        hdr: HdrFormat::Sdr,
        video_bitrate_bps: Some(7_000_000),
        total_bitrate_bps: Some(8_000_000),
        audio_tracks: vec![AudioTrackFacts {
            stream_index: 1,
            codec: Some("aac".into()),
            channels: Some(2),
            is_default: true,
            is_forced: false,
            language: Some("en".into()),
            title: None,
        }],
        ..MediaFacts::default()
    }
}

fn h264_mkv_facts() -> MediaFacts {
    MediaFacts {
        container: Some("mkv".into()),
        filename: Some("episode.mkv".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        audio_tracks: vec![AudioTrackFacts {
            stream_index: 1,
            codec: Some("aac".into()),
            channels: Some(2),
            is_default: true,
            is_forced: false,
            language: Some("en".into()),
            title: None,
        }],
        ..MediaFacts::default()
    }
}

fn mp4_h264_aac_facts() -> MediaFacts {
    MediaFacts {
        container: Some("mp4".into()),
        filename: Some("video.mp4".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    }
}

fn base_input(facts: MediaFacts) -> PlaybackDecisionInput {
    PlaybackDecisionInput {
        media: facts,
        client: full_client(),
        backends: j03_backends(),
        network: NetworkConditions::default(),
        preferences: PlaybackPreferences::default(),
        environment: PlaybackEnvironment::default(),
    }
}

fn j03_input() -> PlaybackDecisionInput {
    base_input(hevc_mkv_facts())
}

fn mp4_target(video: Option<&str>, audio: Option<&str>) -> PlaybackTarget {
    PlaybackTarget {
        container: Some("mp4".into()),
        video_codec: video.map(str::to_string),
        audio_codec: audio.map(str::to_string),
        ..PlaybackTarget::default()
    }
}

fn video_encode_count(decision: &PlaybackDecision) -> u8 {
    match decision
        .target
        .as_ref()
        .and_then(|target| target.video_codec.as_deref())
    {
        Some(codec) if codec != STREAM_COPY => 1,
        _ => 0,
    }
}

fn is_user_prohibition(reason: ReasonCode) -> bool {
    matches!(
        reason,
        ReasonCode::DirectDisallowedByUser
            | ReasonCode::RemuxDisallowedByUser
            | ReasonCode::AudioTranscodeDisallowedByUser
            | ReasonCode::VideoTranscodeDisallowedByUser
            | ReasonCode::DegradeDisallowedByUser
            | ReasonCode::SubtitleBurnInDisallowedByUser
    )
}

/// Executable plans must never report a user prohibition as one of their own
/// premises: prohibitions explain blocked/needs-* outcomes only.
fn assert_no_user_prohibition_reason(decision: &PlaybackDecision) {
    assert!(
        !decision.reasons.iter().copied().any(is_user_prohibition),
        "executable plan carries a user-prohibition reason: {decision:#?}"
    );
}

/// Check that an executable plan honours every explicit user prohibition and
/// only schedules confirmed backends. Returns human-readable violations so the
/// combined sweep can report all of them at once.
fn user_gate_violations(input: &PlaybackDecisionInput, decision: &PlaybackDecision) -> Vec<String> {
    let mut out = Vec::new();
    if decision.status != PlaybackStatus::Executable {
        return out;
    }
    let mut push = |condition: bool, message: String| {
        if condition {
            out.push(message);
        }
    };
    let prefs = &input.preferences;
    let client = &input.client;
    let backends = &input.backends;

    for reason in decision
        .reasons
        .iter()
        .copied()
        .filter(|r| is_user_prohibition(*r))
    {
        push(
            true,
            format!("executable plan reports user prohibition {reason:?}"),
        );
    }
    push(
        !prefs.allow_direct && decision.action == PlaybackAction::Direct,
        "Direct executable while allow_direct=false".into(),
    );
    if prefs.degrade_acceptance != DegradeAcceptance::AllowAudioOnly {
        push(
            decision.constraints.contains(&DegradeConstraint::AudioOnly),
            "AudioOnly executable without AllowAudioOnly".into(),
        );
    }
    if prefs.degrade_acceptance == DegradeAcceptance::Never {
        push(
            decision.action == PlaybackAction::Degrade,
            "Degrade executable while degrade_acceptance=Never".into(),
        );
    }
    if !prefs.allow_burn_in {
        push(
            decision.subtitle == SubtitleDelivery::BurnIn,
            "burn-in executable while allow_burn_in=false".into(),
        );
    }
    if !prefs.allow_remux {
        push(
            matches!(
                decision.action,
                PlaybackAction::Remux | PlaybackAction::AudioTranscodeOnly
            ),
            format!("{:?} executable while allow_remux=false", decision.action),
        );
        push(
            decision.constraints.contains(&DegradeConstraint::AudioOnly),
            "AudioOnly (written through the remux backend) executable while allow_remux=false"
                .into(),
        );
    }

    let Some(target) = decision.target.as_ref() else {
        push(
            decision.action != PlaybackAction::Direct,
            "executable processing plan without a target".into(),
        );
        return out;
    };
    let hls_package = target.container.as_deref() == Some("hls");
    let encoded_video = target
        .video_codec
        .as_deref()
        .filter(|codec| *codec != STREAM_COPY);
    let encoded_audio = target
        .audio_codec
        .as_deref()
        .filter(|codec| *codec != STREAM_COPY);

    if let Some(codec) = encoded_video {
        push(
            !prefs.allow_video_transcode,
            format!("video encode ({codec}) executable while allow_video_transcode=false"),
        );
        push(
            client.video_codecs.supports(codec) != Support::Supported,
            format!("video target {codec} not confirmed by the client"),
        );
        if hls_package {
            push(
                codec != "h264",
                format!("HLS package video target is {codec}, not h264"),
            );
        } else {
            push(
                backends.video_encoders.supports(codec) != Support::Supported,
                format!("video target {codec} not confirmed by the video encoders"),
            );
        }
    }
    if let Some(codec) = encoded_audio {
        push(
            !prefs.allow_audio_transcode,
            format!("audio encode ({codec}) executable while allow_audio_transcode=false"),
        );
        push(
            client.audio_codecs.supports(codec) != Support::Supported,
            format!("audio target {codec} not confirmed by the client"),
        );
        if hls_package {
            push(
                codec != "aac",
                format!("HLS package audio target is {codec}, not aac"),
            );
        } else {
            push(
                backends.audio_encoders.supports(codec) != Support::Supported,
                format!("audio target {codec} not confirmed by the audio encoders"),
            );
        }
    }

    match decision.action {
        PlaybackAction::Direct => push(
            encoded_video.is_some() || encoded_audio.is_some(),
            "Direct plan with an encoded target".into(),
        ),
        PlaybackAction::Remux => {
            push(
                !prefs.allow_remux,
                "Remux executable while allow_remux=false".into(),
            );
            push(
                backends.remux != BackendState::Available,
                "Remux executable with remux != Available".into(),
            );
            push(
                target.video_codec.as_deref() != Some(STREAM_COPY),
                "Remux target video is not copy".into(),
            );
            push(
                !matches!(target.audio_codec.as_deref(), None | Some(STREAM_COPY)),
                "Remux target audio is not copy/none".into(),
            );
        }
        PlaybackAction::AudioTranscodeOnly => {
            push(
                !prefs.allow_remux,
                "AudioTranscodeOnly (copy video) executable while allow_remux=false".into(),
            );
            push(
                backends.remux != BackendState::Available,
                "AudioTranscodeOnly executable with remux != Available".into(),
            );
            push(
                target.video_codec.as_deref() != Some(STREAM_COPY),
                "AudioTranscodeOnly target video is not copy".into(),
            );
            push(
                encoded_audio.is_none(),
                "AudioTranscodeOnly without an encoded audio target".into(),
            );
        }
        PlaybackAction::VideoTranscode | PlaybackAction::Degrade => {
            let audio_only = decision.constraints.contains(&DegradeConstraint::AudioOnly);
            if audio_only {
                push(
                    !prefs.allow_remux,
                    "AudioOnly executable while allow_remux=false".into(),
                );
                push(
                    backends.remux != BackendState::Available,
                    "AudioOnly executable with remux != Available".into(),
                );
                push(
                    target.video_codec.is_some(),
                    "AudioOnly target still carries a video codec".into(),
                );
                push(
                    target.audio_codec.is_none(),
                    "AudioOnly target without audio".into(),
                );
            } else {
                push(
                    encoded_video.is_none(),
                    "VideoTranscode/Degrade without an encoded video target".into(),
                );
            }
            if hls_package {
                push(
                    backends.hls_packaging != BackendState::Available,
                    "HLS package executable with hls_packaging != Available".into(),
                );
                push(
                    client.hls != Support::Supported,
                    "HLS package executable while client HLS is not confirmed".into(),
                );
            }
        }
    }
    out
}

fn assert_user_gates_and_backends(input: &PlaybackDecisionInput, decision: &PlaybackDecision) {
    let violations = user_gate_violations(input, decision);
    assert!(
        violations.is_empty(),
        "user-gate/backend violations: {violations:?}\ninput={input:#?}\ndecision={decision:#?}"
    );
}

/// Unknown capability facts must never be reported as confirmed unsupported
/// facts, and Missing/Unknown backend states must not be confused.
fn unknown_is_not_unsupported_violations(
    input: &PlaybackDecisionInput,
    decision: &PlaybackDecision,
) -> Vec<String> {
    let mut out = Vec::new();
    let has = |reason: ReasonCode| decision.reasons.contains(&reason);
    let mut push = |condition: bool, message: &str| {
        if condition {
            out.push(message.to_string());
        }
    };
    push(
        input.client.containers == SupportList::Unknown
            && (has(ReasonCode::ContainerUnsupportedByClient)
                || has(ReasonCode::NoSupportedTargetContainer)),
        "client containers Unknown reported as unsupported",
    );
    push(
        input.client.video_codecs == SupportList::Unknown
            && has(ReasonCode::VideoCodecUnsupportedByClient),
        "client video codecs Unknown reported as unsupported",
    );
    push(
        input.client.audio_codecs == SupportList::Unknown
            && has(ReasonCode::AudioCodecUnsupportedByClient),
        "client audio codecs Unknown reported as unsupported",
    );
    push(
        input.client.hls == Support::Unknown && has(ReasonCode::HlsUnsupportedByClient),
        "client HLS Unknown reported as unsupported",
    );
    push(
        input.client.max_bit_depth == DeclaredLimit::Unknown
            && has(ReasonCode::BitDepthCapFromClientLimit),
        "unknown bit-depth limit produced a client cap",
    );
    push(
        input.client.max_bitrate_bps == DeclaredLimit::Unknown
            && has(ReasonCode::BitrateCapFromClientLimit),
        "unknown bitrate limit produced a client cap",
    );
    push(
        (input.client.max_width == DeclaredLimit::Unknown
            || input.client.max_height == DeclaredLimit::Unknown)
            && has(ReasonCode::ResolutionCapFromClientLimit),
        "unknown resolution limit produced a client cap",
    );
    push(
        input.backends.remux == BackendState::Unknown && has(ReasonCode::RemuxBackendMissing),
        "remux Unknown reported as missing",
    );
    push(
        input.backends.remux == BackendState::Missing && has(ReasonCode::RemuxBackendUnknown),
        "remux Missing reported as unknown",
    );
    push(
        input.backends.video_encoders == SupportList::Unknown
            && has(ReasonCode::VideoEncoderMissing),
        "video encoders Unknown reported as missing",
    );
    push(
        input.backends.audio_encoders == SupportList::Unknown
            && has(ReasonCode::AudioEncoderMissing),
        "audio encoders Unknown reported as missing",
    );
    push(
        input.backends.hls_packaging == BackendState::Unknown
            && has(ReasonCode::HlsPackagingBackendMissing),
        "HLS packaging Unknown reported as missing",
    );
    push(
        input.backends.hls_packaging == BackendState::Missing
            && has(ReasonCode::HlsPackagingBackendUnknown),
        "HLS packaging Missing reported as unknown",
    );
    out
}

fn assert_unknown_is_not_unsupported(input: &PlaybackDecisionInput, decision: &PlaybackDecision) {
    let violations = unknown_is_not_unsupported_violations(input, decision);
    assert!(
        violations.is_empty(),
        "unknown-vs-unsupported violations: {violations:?}\ninput={input:#?}\ndecision={decision:#?}"
    );
}

// ---------------------------------------------------------------------------
// S02: old helpers versus new decision under the legacy default-browser profile
// ---------------------------------------------------------------------------

#[test]
fn s02_legacy_profile_matches_old_helpers() {
    let rows = s02_rows();
    let mp4 = &rows[0].1;
    let mkv_h264 = &rows[1].1;
    let mkv_hevc = &rows[2].1;
    let mkv_unknown = &rows[3].1;

    // --- old helpers (baseline unchanged) ---------------------------------
    assert!(!is_hls(mp4));
    assert!(direct_play_supported(mp4));
    assert_eq!(preferred_preset(mp4), "h264_aac");
    assert_eq!(
        playback_mode(Some("h264"), Some("aac"), "a.mp4"),
        PlaybackMode::Direct
    );

    assert!(!direct_play_supported(mkv_h264));
    assert_eq!(preferred_preset(mkv_h264), "remux_h264");
    assert_eq!(
        playback_mode(Some("h264"), Some("aac"), "a.mkv"),
        PlaybackMode::Remux
    );

    assert!(!direct_play_supported(mkv_hevc));
    assert_eq!(preferred_preset(mkv_hevc), "h264_aac");
    assert_eq!(
        playback_mode(Some("hevc"), Some("aac"), "a.mkv"),
        PlaybackMode::Transcode
    );

    assert!(!direct_play_supported(mkv_unknown));
    assert_eq!(preferred_preset(mkv_unknown), "h264_aac");
    assert_eq!(playback_mode(None, None, "a.mkv"), PlaybackMode::Transcode);

    // --- new decision under the legacy profile ----------------------------
    let mp4_cmp = compare_legacy_playback(mp4);
    assert!(!mp4_cmp.old_hls);
    assert!(mp4_cmp.old_direct_play_supported);
    assert_eq!(mp4_cmp.old_effective_action(), "direct");
    assert_eq!(mp4_cmp.old_effective_preset(), None);
    let decision = &mp4_cmp.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert!(decision.legacy_preset.is_none());
    assert!(!decision.requires_new_job);
    assert!(!decision.requires_authorization);
    assert_reasons(decision, &["direct_compatible"]);
    assert_unknowns(decision, &[]);
    assert_decision_invariants(decision);

    let mkv_h264_cmp = compare_legacy_playback(mkv_h264);
    assert_eq!(mkv_h264_cmp.old_effective_action(), "remux");
    assert_eq!(mkv_h264_cmp.old_effective_preset(), Some("remux_h264"));
    let decision = &mkv_h264_cmp.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert_eq!(
        decision.legacy_preset.unwrap().as_preset_name(),
        "remux_h264"
    );
    assert!(decision.requires_new_job);
    assert_reasons(
        decision,
        &[
            "container_unsupported_by_client",
            "remux_required_for_container",
        ],
    );
    assert_unknowns(decision, &[]);
    assert_eq!(video_encode_count(decision), 0);
    assert_decision_invariants(decision);

    let mkv_hevc_cmp = compare_legacy_playback(mkv_hevc);
    assert_eq!(mkv_hevc_cmp.old_effective_action(), "transcode");
    assert_eq!(mkv_hevc_cmp.old_effective_preset(), Some("h264_aac"));
    let decision = &mkv_hevc_cmp.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = false;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_eq!(decision.legacy_preset.unwrap().as_preset_name(), "h264_aac");
    assert!(decision.requires_new_job);
    assert_reasons(
        decision,
        &[
            "container_unsupported_by_client",
            "video_codec_unsupported_by_client",
            "video_transcode_required",
        ],
    );
    assert_unknowns(decision, &[]);
    assert_eq!(video_encode_count(decision), 1);
    assert_decision_invariants(decision);

    let mkv_unknown_cmp = compare_legacy_playback(mkv_unknown);
    assert_eq!(mkv_unknown_cmp.old_effective_action(), "transcode");
    assert_eq!(mkv_unknown_cmp.old_effective_preset(), Some("h264_aac"));
    let decision = &mkv_unknown_cmp.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), None);
    expected.hardware_acceleration = false;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_reasons(
        decision,
        &[
            "container_unsupported_by_client",
            "media_video_codec_unknown",
            "video_transcode_required",
        ],
    );
    // The source video codec really is unknown; the conservative transcode is
    // explicit about it instead of pretending the fact is known.
    assert_unknowns(decision, &["media_video_codec"]);
    assert_eq!(video_encode_count(decision), 1);
    assert_decision_invariants(decision);
}

#[test]
fn s02_hls_row_is_direct_passthrough() {
    let hls_row = media_row(
        5,
        "https://example.com/live/index.m3u8?token=x",
        "index.m3u8",
        None,
        None,
    );
    assert!(is_hls(&hls_row));
    assert!(!direct_play_supported(&hls_row));
    // Old `playback_mode` only knows extensions, so it says Transcode while
    // `prepare_playback` checks HLS first and returns direct play.
    assert_eq!(
        playback_mode(None, None, "index.m3u8"),
        PlaybackMode::Transcode
    );
    assert_eq!(preferred_preset(&hls_row), "h264_aac");

    let comparison = compare_legacy_playback(&hls_row);
    assert!(comparison.old_hls);
    assert_eq!(comparison.old_effective_action(), "direct");
    assert_eq!(comparison.old_effective_preset(), None);
    let decision = &comparison.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert!(decision.legacy_preset.is_none());
    assert!(!decision.requires_new_job);
    assert_reasons(decision, &["hls_passthrough"]);
    assert_unknowns(decision, &[]);
    assert_decision_invariants(decision);
}

#[test]
fn s02_extra_codec_rows_record_explicit_differences() {
    // Extra rows beyond the four S02 samples; differences are recorded here
    // and in the evidence matrix rather than hidden.
    let mkv_ac3 = media_row(6, "file:///D:/d.mkv", "d.mkv", Some("h264"), Some("ac3"));
    assert!(!direct_play_supported(&mkv_ac3));
    assert_eq!(preferred_preset(&mkv_ac3), "remux_h264_aac");
    assert_eq!(
        playback_mode(Some("h264"), Some("ac3"), "d.mkv"),
        PlaybackMode::Transcode
    );
    let comparison = compare_legacy_playback(&mkv_ac3);
    assert_eq!(comparison.old_effective_action(), "transcode");
    assert_eq!(comparison.old_effective_preset(), Some("remux_h264_aac"));
    let decision = &comparison.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some("aac")))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264Aac));
    assert_eq!(video_encode_count(decision), 0);
    assert_reasons(
        decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_transcode_required",
            "container_unsupported_by_client",
        ],
    );
    assert_unknowns(decision, &[]);
    assert_decision_invariants(decision);

    // MP4 H.264/AC-3: the old preset re-encodes the video too (h264_aac)
    // because `preferred_preset` only remuxes non-MP4 containers. The new
    // policy copies H.264 and transcodes only audio, landing on the
    // `remux_h264_aac` shape. This is a policy improvement, not a profile,
    // backend or limit input.
    let mp4_ac3 = media_row(7, "file:///D:/e.mp4", "e.mp4", Some("h264"), Some("ac3"));
    assert!(!direct_play_supported(&mp4_ac3));
    assert_eq!(preferred_preset(&mp4_ac3), "h264_aac");
    assert_eq!(
        playback_mode(Some("h264"), Some("ac3"), "e.mp4"),
        PlaybackMode::Transcode
    );
    let comparison = compare_legacy_playback(&mp4_ac3);
    assert_eq!(comparison.old_effective_action(), "transcode");
    assert_eq!(comparison.old_effective_preset(), Some("h264_aac"));
    let decision = &comparison.decision;
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some("aac")))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264Aac));
    assert_eq!(video_encode_count(decision), 0);
    assert_reasons(
        decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_transcode_required",
        ],
    );
    assert_decision_invariants(decision);
}

// ---------------------------------------------------------------------------
// J03: six client/network profiles against the same HEVC/AAC MKV
// ---------------------------------------------------------------------------

#[test]
fn j03_full_support_is_direct() {
    let decision = decide_playback(&j03_input());
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert!(decision.legacy_preset.is_none());
    assert!(!decision.requires_new_job);
    assert_reasons(&decision, &["direct_compatible"]);
    assert_unknowns(&decision, &[]);
    assert_eq!(video_encode_count(&decision), 0);
    assert_decision_invariants(&decision);
}

#[test]
fn j03_only_container_missing_is_remux() {
    let mut input = j03_input();
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "remux_required_for_container",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_eq!(video_encode_count(&decision), 0);
    assert_decision_invariants(&decision);
}

#[test]
fn j03_missing_audio_is_audio_transcode_only() {
    let mut input = j03_input();
    input.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.container.as_deref(), Some("mp4"));
    assert_eq!(target.video_codec.as_deref(), Some(STREAM_COPY));
    assert_eq!(target.audio_codec.as_deref(), Some("mp3"));
    assert_eq!(target.audio_stream, None);
    assert_eq!(decision.legacy_preset, None);
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_transcode_required",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_eq!(video_encode_count(&decision), 0);
    assert_decision_invariants(&decision);
}

#[test]
fn j03_missing_video_is_video_transcode() {
    let mut input = j03_input();
    input.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "video_codec_unsupported_by_client",
            "video_transcode_required",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_eq!(video_encode_count(&decision), 1);
    assert_decision_invariants(&decision);
}

#[test]
fn j03_low_bandwidth_is_bitrate_degrade() {
    let mut input = j03_input();
    input.network.bandwidth_bps = Some(2_000_000);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.video_bitrate_bps = Some(1_400_000);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 1_400_000 }]
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &["bitrate_cap_from_bandwidth", "video_transcode_required"],
    );
    assert_unknowns(&decision, &[]);
    assert_eq!(video_encode_count(&decision), 1);
    assert_decision_invariants(&decision);
}

#[test]
fn j03_unknown_capability_needs_authorization_then_trial() {
    let mut input = j03_input();
    input.client = ClientPlaybackCapabilities::default();
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.requires_authorization);
    assert!(!decision.requires_new_job);
    assert!(decision.target.is_none());
    assert!(decision.legacy_preset.is_none());
    assert!(decision.constraints.is_empty());
    assert_eq!(decision.subtitle, SubtitleDelivery::None);
    assert_trial_reasons(&decision, "try_original_requires_authorization");
    assert_unknowns(
        &decision,
        &[
            "client_audio_codec",
            "client_bit_depth_limit",
            "client_bitrate_limit",
            "client_container",
            "client_resolution_limit",
            "client_video_codec",
        ],
    );
    assert_decision_invariants(&decision);

    // Authorizing the trial turns the same input into Direct play without a
    // processing job, while the unknowns stay explicit.
    input.preferences.allow_try_original_on_unknown = true;
    let trial = decide_playback(&input);
    assert_eq!(trial.status, PlaybackStatus::Executable);
    assert_eq!(trial.action, PlaybackAction::Direct);
    assert!(!trial.requires_authorization);
    assert!(!trial.requires_new_job);
    assert!(trial.target.is_none());
    assert_trial_reasons(&trial, "try_original_authorized");
    assert_unknowns(
        &trial,
        &[
            "client_audio_codec",
            "client_bit_depth_limit",
            "client_bitrate_limit",
            "client_container",
            "client_resolution_limit",
            "client_video_codec",
        ],
    );
    assert_decision_invariants(&trial);
}

fn assert_trial_reasons(decision: &PlaybackDecision, final_reason: &str) {
    let expected = [
        "client_audio_codec_unknown",
        "client_bit_depth_limit_unknown",
        "client_bitrate_limit_unknown",
        "client_container_unknown",
        "client_resolution_limit_unknown",
        "client_video_codec_unknown",
        final_reason,
    ];
    assert_eq!(reason_names(decision), expected, "{decision:#?}");
}

#[test]
fn j03_old_helpers_ignore_client_profiles() {
    // The old helpers only see the row; every profile keeps the same old
    // results while the new decision changes.
    let row = media_row(
        10,
        "file:///D:/j03.mkv",
        "j03.mkv",
        Some("hevc"),
        Some("aac"),
    );
    let old_direct = direct_play_supported(&row);
    let old_preset = preferred_preset(&row);
    let old_mode = playback_mode(Some("hevc"), Some("aac"), "j03.mkv");
    assert!(!old_direct);
    assert_eq!(old_preset, "h264_aac");
    assert_eq!(old_mode, PlaybackMode::Transcode);

    let mut profiles: Vec<PlaybackDecisionInput> = Vec::new();
    let full = j03_input();
    profiles.push(full.clone());

    let mut only_container = j03_input();
    only_container.client.containers = SupportList::Supported(vec!["mp4".into()]);
    profiles.push(only_container);

    let mut missing_audio = j03_input();
    missing_audio.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    profiles.push(missing_audio);

    let mut missing_video = j03_input();
    missing_video.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    profiles.push(missing_video);

    let mut low_bandwidth = j03_input();
    low_bandwidth.network.bandwidth_bps = Some(2_000_000);
    profiles.push(low_bandwidth);

    let mut unknown = j03_input();
    unknown.client = ClientPlaybackCapabilities::default();
    profiles.push(unknown);

    let mut actions = Vec::new();
    for input in &profiles {
        let decision = decide_playback(input);
        actions.push(decision.action);
        assert_decision_invariants(&decision);
        // Old functions are recomputed for every profile and never change.
        assert!(!is_hls(&row));
        assert_eq!(direct_play_supported(&row), old_direct);
        assert_eq!(preferred_preset(&row), old_preset);
        assert_eq!(
            playback_mode(Some("hevc"), Some("aac"), "j03.mkv"),
            old_mode
        );
    }
    assert_eq!(
        actions,
        vec![
            PlaybackAction::Direct,
            PlaybackAction::Remux,
            PlaybackAction::AudioTranscodeOnly,
            PlaybackAction::VideoTranscode,
            PlaybackAction::Degrade,
            PlaybackAction::Direct, // needs authorization (trial target)
        ]
    );
}

// ---------------------------------------------------------------------------
// unknown versus unsupported
// ---------------------------------------------------------------------------

#[test]
fn unknown_client_video_capability_is_not_unsupported() {
    let mut input = j03_input();
    input.client.video_codecs = SupportList::Unknown;

    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.requires_authorization);
    assert!(decision.target.is_none());
    assert_reasons(
        &decision,
        &[
            "client_video_codec_unknown",
            "try_original_requires_authorization",
        ],
    );
    assert_unknowns(&decision, &["client_video_codec"]);
    assert_decision_invariants(&decision);

    let mut authorized = input.clone();
    authorized.preferences.allow_try_original_on_unknown = true;
    let trial = decide_playback(&authorized);
    assert_eq!(trial.status, PlaybackStatus::Executable);
    assert_eq!(trial.action, PlaybackAction::Direct);
    assert!(!trial.requires_new_job);
    assert_reasons(
        &trial,
        &["client_video_codec_unknown", "try_original_authorized"],
    );
    assert_unknowns(&trial, &["client_video_codec"]);
    assert_decision_invariants(&trial);

    // Confirmed unsupported is a different story: transcode video.
    let mut unsupported = j03_input();
    unsupported.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    let decision = decide_playback(&unsupported);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert!(decision
        .reasons
        .contains(&ReasonCode::VideoCodecUnsupportedByClient));
    assert!(!decision
        .reasons
        .contains(&ReasonCode::ClientVideoCodecUnknown));
    assert!(!decision
        .reasons
        .contains(&ReasonCode::TryOriginalRequiresAuthorization));
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// backends: missing or unknown capabilities are never scheduled
// ---------------------------------------------------------------------------

#[test]
fn missing_remux_backend_falls_back_to_video_transcode_not_fake_remux() {
    let mut input = j03_input();
    input.media = h264_mkv_facts();
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    input.backends.remux = BackendState::Missing;

    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert!(decision.reasons.contains(&ReasonCode::RemuxBackendMissing));
    assert!(decision.requires_new_job);
    assert_eq!(video_encode_count(&decision), 1);
    assert_decision_invariants(&decision);

    // With no video encoder either, there is no plan at all: no fake Remux,
    // no fake success.
    let mut no_encoder = input.clone();
    no_encoder.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&no_encoder);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "remux_backend_missing",
            "video_encoder_missing",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);
}

#[test]
fn missing_or_unknown_video_encoder_is_not_scheduled() {
    // Missing encoder: blocked, reasons say why, no job.
    let mut input = j03_input();
    input.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    input.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert!(decision.target.is_none());
    assert_reasons(
        &decision,
        &["video_codec_unsupported_by_client", "video_encoder_missing"],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Unknown encoder: not confirmed, so needs a probe instead of a job.
    let mut unknown = j03_input();
    unknown.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    unknown.backends.video_encoders = SupportList::Unknown;
    let decision = decide_playback(&unknown);
    assert_eq!(decision.status, PlaybackStatus::NeedsProbe);
    assert!(!decision.requires_new_job);
    assert!(!decision.requires_authorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_eq!(
        reason_names(&decision),
        vec![
            "probe_required",
            "video_codec_unsupported_by_client",
            "video_encoder_unknown",
        ]
    );
    assert_unknowns(&decision, &["backend_video_encoders"]);
    assert_decision_invariants(&decision);
}

#[test]
fn missing_or_unknown_audio_encoder_is_not_scheduled() {
    let mut input = j03_input();
    input.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);

    // Missing audio encoder: audio transcode cannot run and video transcode
    // would need the same encoder, so the decision is blocked.
    let mut missing = input.clone();
    missing.backends.audio_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&missing);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert!(decision.target.is_none());
    assert_reasons(
        &decision,
        &["audio_codec_unsupported_by_client", "audio_encoder_missing"],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Unknown audio encoder: probe first.
    let mut unknown = input;
    unknown.backends.audio_encoders = SupportList::Unknown;
    let decision = decide_playback(&unknown);
    assert_eq!(decision.status, PlaybackStatus::NeedsProbe);
    assert!(!decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_encoder_unknown",
            "probe_required",
        ],
    );
    assert_unknowns(&decision, &["backend_audio_encoders"]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// quality limits and explicit degradation
// ---------------------------------------------------------------------------

#[test]
fn low_bandwidth_and_explicit_bitrate_caps() {
    let full = j03_input();

    // Measured bandwidth: 70% cap.
    let mut bandwidth = full.clone();
    bandwidth.network.bandwidth_bps = Some(2_000_000);
    let decision = decide_playback(&bandwidth);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 1_400_000 }]
    );
    assert_eq!(
        decision
            .target
            .as_ref()
            .and_then(|target| target.video_bitrate_bps),
        Some(1_400_000)
    );

    // Save-data cap (1.5 Mbps) applies without bandwidth data.
    let mut save_data = full.clone();
    save_data.preferences.save_data = true;
    let decision = decide_playback(&save_data);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 1_500_000 }]
    );
    assert_reasons(
        &decision,
        &["bitrate_cap_from_save_data", "video_transcode_required"],
    );
    assert_decision_invariants(&decision);

    // User bitrate limit.
    let mut user_cap = full.clone();
    user_cap.preferences.max_video_bitrate_bps = Some(4_000_000);
    let decision = decide_playback(&user_cap);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 4_000_000 }]
    );
    assert_reasons(
        &decision,
        &["bitrate_cap_from_user_limit", "video_transcode_required"],
    );
    assert_decision_invariants(&decision);

    // Client-declared bitrate ceiling.
    let mut client_cap = full.clone();
    client_cap.client.max_bitrate_bps = DeclaredLimit::Known(5_000_000);
    let decision = decide_playback(&client_cap);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 5_000_000 }]
    );
    assert_reasons(
        &decision,
        &["bitrate_cap_from_client_limit", "video_transcode_required"],
    );
    assert_decision_invariants(&decision);

    // Plenty of bandwidth: no cap, direct play.
    let mut fast = full.clone();
    fast.network.bandwidth_bps = Some(20_000_000);
    let decision = decide_playback(&fast);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.constraints.is_empty());
    assert_decision_invariants(&decision);

    // Unknown media bitrate under a known cap: cap conservatively and say so.
    let mut unknown_bitrate = bandwidth.clone();
    unknown_bitrate.media.video_bitrate_bps = None;
    unknown_bitrate.media.total_bitrate_bps = None;
    let decision = decide_playback(&unknown_bitrate);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 1_400_000 }]
    );
    assert_reasons(
        &decision,
        &[
            "bitrate_cap_from_bandwidth",
            "media_bitrate_unknown",
            "video_transcode_required",
        ],
    );
    assert_decision_invariants(&decision);

    // Never degrading is honoured: blocked with the cap reason, no job.
    let mut never = bandwidth.clone();
    never.preferences.degrade_acceptance = DegradeAcceptance::Never;
    let decision = decide_playback(&never);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxVideoBitrate { max_bps: 1_400_000 }]
    );
    assert_reasons(
        &decision,
        &["bitrate_cap_from_bandwidth", "degrade_disallowed_by_user"],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn hdr_resolution_and_bit_depth_limits() {
    let hdr_facts = MediaFacts {
        container: Some("mp4".into()),
        filename: Some("hdr.mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(3840),
        height: Some(2160),
        bit_depth: Some(10),
        hdr: HdrFormat::Hdr10,
        ..MediaFacts::default()
    };

    // SDR-only client with 1080p/8-bit limits: every limit becomes an explicit
    // constraint on one Degrade plan.
    let mut sdr_client = full_client();
    sdr_client.hdr = SupportList::Supported(vec!["sdr".into()]);
    sdr_client.max_width = DeclaredLimit::Known(1920);
    sdr_client.max_height = DeclaredLimit::Known(1080);
    sdr_client.max_bit_depth = DeclaredLimit::Known(8);
    let mut input = base_input(hdr_facts.clone());
    input.client = sdr_client;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.max_width = Some(1920);
    expected.max_height = Some(1080);
    expected.max_bit_depth = Some(8);
    expected.hdr = Some(HdrFormat::Sdr);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![
            DegradeConstraint::MaxResolution {
                max_width: Some(1920),
                max_height: Some(1080),
            },
            DegradeConstraint::MaxBitDepth { max_bit_depth: 8 },
            DegradeConstraint::ToneMapToSdr,
        ]
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_reasons(
        &decision,
        &[
            "bit_depth_cap_from_client_limit",
            "hdr_tone_mapped_to_sdr",
            "resolution_cap_from_client_limit",
            "video_transcode_required",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // HDR10-capable client with matching resolution/bit depth: direct play.
    let mut capable = full_client();
    capable.hdr = SupportList::Supported(vec!["sdr".into(), "hdr10".into()]);
    let mut input = base_input(hdr_facts.clone());
    input.client = capable;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(&decision, &["direct_compatible"]);
    assert_decision_invariants(&decision);

    // 10-bit media with an 8-bit client: only bit depth is constrained.
    let bit_depth_facts = MediaFacts {
        container: Some("mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(10),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };
    let mut bit_client = full_client();
    bit_client.max_bit_depth = DeclaredLimit::Known(8);
    let mut input = base_input(bit_depth_facts);
    input.client = bit_client;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.max_bit_depth = Some(8);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxBitDepth { max_bit_depth: 8 }]
    );
    assert_reasons(
        &decision,
        &[
            "bit_depth_cap_from_client_limit",
            "video_transcode_required",
        ],
    );
    assert_decision_invariants(&decision);

    // 4K media on a 1080p client: resolution only, aspect ratio preserved.
    let uhd_facts = MediaFacts {
        container: Some("mp4".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(3840),
        height: Some(2160),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };
    let mut res_client = full_client();
    res_client.max_width = DeclaredLimit::Known(1920);
    res_client.max_height = DeclaredLimit::Known(1080);
    let mut input = base_input(uhd_facts);
    input.client = res_client;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.max_width = Some(1920);
    expected.max_height = Some(1080);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxResolution {
            max_width: Some(1920),
            max_height: Some(1080),
        }]
    );
    assert_reasons(
        &decision,
        &[
            "resolution_cap_from_client_limit",
            "video_transcode_required",
        ],
    );
    assert_decision_invariants(&decision);

    // Non-16:9 source: fit inside the box while preserving aspect ratio.
    let wide_facts = MediaFacts {
        container: Some("mp4".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(3840),
        height: Some(1600),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };
    let mut wide_client = full_client();
    wide_client.max_width = DeclaredLimit::Known(1920);
    wide_client.max_height = DeclaredLimit::Known(1080);
    let mut input = base_input(wide_facts);
    input.client = wide_client;
    let decision = decide_playback(&input);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.max_width, Some(1920));
    assert_eq!(target.max_height, Some(800));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxResolution {
            max_width: Some(1920),
            max_height: Some(800),
        }]
    );

    // User resolution cap, independent of the client declaration.
    let mut input = base_input(mp4_h264_aac_facts());
    input.preferences.max_width = Some(1280);
    input.preferences.max_height = Some(720);
    let decision = decide_playback(&input);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.max_width = Some(1280);
    expected.max_height = Some(720);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxResolution {
            max_width: Some(1280),
            max_height: Some(720),
        }]
    );
    assert_reasons(
        &decision,
        &["resolution_cap_from_user_limit", "video_transcode_required"],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn unknown_hdr_capability_supports_trial_or_sdr_fallback() {
    let hdr_facts = MediaFacts {
        container: Some("mp4".into()),
        filename: Some("hdr.mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(10),
        hdr: HdrFormat::Hdr10,
        ..MediaFacts::default()
    };
    let mut input = base_input(hdr_facts);
    input.client.hdr = SupportList::Unknown;

    // Not authorized: the confirmed fallback is a tone-mapped SDR degrade.
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hdr = Some(HdrFormat::Sdr);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.constraints, vec![DegradeConstraint::ToneMapToSdr]);
    assert_reasons(
        &decision,
        &["hdr_tone_mapped_to_sdr", "video_transcode_required"],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Authorized: try the original instead of tone-mapping.
    input.preferences.allow_try_original_on_unknown = true;
    let trial = decide_playback(&input);
    assert_eq!(trial.status, PlaybackStatus::Executable);
    assert_eq!(trial.action, PlaybackAction::Direct);
    assert!(!trial.requires_authorization);
    assert!(!trial.requires_new_job);
    assert_reasons(&trial, &["client_hdr_unknown", "try_original_authorized"]);
    assert_unknowns(&trial, &["client_hdr"]);
    assert_decision_invariants(&trial);

    // Without a confirmed video encoder the SDR fallback cannot run either:
    // the trial is the only remaining answer, so ask for authorization.
    let mut no_fallback = base_input(MediaFacts {
        container: Some("mp4".into()),
        filename: Some("hdr.mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(10),
        hdr: HdrFormat::Hdr10,
        ..MediaFacts::default()
    });
    no_fallback.client.hdr = SupportList::Unknown;
    no_fallback.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&no_fallback);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert!(decision.requires_authorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(
        &decision,
        &["client_hdr_unknown", "try_original_requires_authorization"],
    );
    assert_unknowns(&decision, &["client_hdr"]);
    assert_decision_invariants(&decision);

    // SDR media does not consult the HDR capability at all.
    let mut sdr = base_input(mp4_h264_aac_facts());
    sdr.client.hdr = SupportList::Unknown;
    let decision = decide_playback(&sdr);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(&decision, &["direct_compatible"]);
    assert_decision_invariants(&decision);
}

#[test]
fn unknown_client_limits_need_authorization_not_silent_direct() {
    // Unknown bit-depth limit + known 10-bit media.
    let mut depth = base_input(MediaFacts {
        container: Some("mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(10),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    });
    depth.client.max_bit_depth = DeclaredLimit::Unknown;
    let decision = decide_playback(&depth);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(
        &decision,
        &[
            "client_bit_depth_limit_unknown",
            "try_original_requires_authorization",
        ],
    );
    assert_unknowns(&decision, &["client_bit_depth_limit"]);
    assert_decision_invariants(&decision);

    // Unknown resolution limit + known 4K media.
    let mut resolution = base_input(MediaFacts {
        container: Some("mp4".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(3840),
        height: Some(2160),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    });
    resolution.client.max_width = DeclaredLimit::Unknown;
    resolution.client.max_height = DeclaredLimit::Unknown;
    let decision = decide_playback(&resolution);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert_reasons(
        &decision,
        &[
            "client_resolution_limit_unknown",
            "try_original_requires_authorization",
        ],
    );
    assert_unknowns(&decision, &["client_resolution_limit"]);
    assert_decision_invariants(&decision);

    // Unknown bitrate limit + known media bitrate.
    let mut bitrate = j03_input();
    bitrate.client.max_bitrate_bps = DeclaredLimit::Unknown;
    let decision = decide_playback(&bitrate);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert_reasons(
        &decision,
        &[
            "client_bitrate_limit_unknown",
            "try_original_requires_authorization",
        ],
    );
    assert_unknowns(&decision, &["client_bitrate_limit"]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// audio track selection, language preference and preferred audio language
// ---------------------------------------------------------------------------

fn multi_audio_mkv_facts() -> MediaFacts {
    MediaFacts {
        container: Some("mkv".into()),
        filename: Some("multi.mkv".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        audio_tracks: vec![
            AudioTrackFacts {
                stream_index: 1,
                codec: Some("aac".into()),
                channels: Some(2),
                is_default: true,
                is_forced: false,
                language: Some("en".into()),
                title: Some("English".into()),
            },
            AudioTrackFacts {
                stream_index: 2,
                codec: Some("ac3".into()),
                channels: Some(6),
                is_default: false,
                is_forced: false,
                language: Some("chi".into()),
                title: Some("中文".into()),
            },
            AudioTrackFacts {
                stream_index: 3,
                codec: Some("aac".into()),
                channels: Some(2),
                is_default: false,
                is_forced: false,
                language: Some("ja".into()),
                title: Some("日本語".into()),
            },
        ],
        ..MediaFacts::default()
    }
}

#[test]
fn audio_language_preference_selects_tracks() {
    // Preferred language matches the default track: direct play, no switch.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.preferred_audio_languages = vec!["en".into()];
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(
        &decision,
        &["audio_language_preference_applied", "direct_compatible"],
    );
    assert!(decision.target.is_none());
    assert_decision_invariants(&decision);

    // Preferred language matches a non-default AAC track: switching audio
    // forces processing; video and the selected audio stream are copied.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.preferred_audio_languages = vec!["ja".into()];
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    let mut expected = mp4_target(Some(STREAM_COPY), Some(STREAM_COPY));
    expected.audio_stream = Some(3);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert_reasons(
        &decision,
        &[
            "audio_language_preference_applied",
            "audio_track_switch_requires_processing",
        ],
    );
    assert_decision_invariants(&decision);

    // Preferred language "zh" matches the track tagged "chi" (normalized),
    // whose AC-3 codec the client cannot play: only audio is transcoded.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.preferred_audio_languages = vec!["zh".into()];
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    let mut expected = mp4_target(Some(STREAM_COPY), Some("aac"));
    expected.audio_stream = Some(2);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264Aac));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_language_preference_applied",
            "audio_track_switch_requires_processing",
            "audio_transcode_required",
        ],
    );
    assert_eq!(video_encode_count(&decision), 0);
    assert_decision_invariants(&decision);

    // Unmatched preference falls back to the default track and says so.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.preferred_audio_languages = vec!["fr".into()];
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(
        &decision,
        &["audio_language_preference_unmatched", "direct_compatible"],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn requested_audio_track_selection_and_missing_track() {
    // Explicit non-default track: same audio-only transcode as above but no
    // language-preference reason.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.requested_audio_track = Some(2);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    let mut expected = mp4_target(Some(STREAM_COPY), Some("aac"));
    expected.audio_stream = Some(2);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_track_switch_requires_processing",
            "audio_transcode_required",
        ],
    );
    assert_decision_invariants(&decision);

    // Explicit default track: direct play is still possible.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.requested_audio_track = Some(1);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_reasons(&decision, &["direct_compatible"]);
    assert_decision_invariants(&decision);

    // Unknown track index with a known track list: explicit block, no panic.
    let mut input = base_input(multi_audio_mkv_facts());
    input.preferences.requested_audio_track = Some(99);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert_reasons(&decision, &["requested_audio_track_missing"]);
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// subtitles: embedded vs sidecar vs burn-in
// ---------------------------------------------------------------------------

fn subtitle_track(
    stream_index: usize,
    source: SubtitleSource,
    language: &str,
    required: bool,
) -> SubtitleTrackFacts {
    SubtitleTrackFacts {
        stream_index,
        format: Some("srt".into()),
        source,
        is_default: true,
        is_forced: required,
        is_required: required,
        is_preferred: true,
        language: Some(language.into()),
    }
}

#[test]
fn embedded_subtitles_native_and_burn_in() {
    // Client can display embedded subtitles: direct play with the track.
    let mut facts = mp4_h264_aac_facts();
    facts.subtitle_tracks = vec![subtitle_track(5, SubtitleSource::Embedded, "zh", true)];
    let input = base_input(facts.clone());
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_eq!(decision.subtitle, SubtitleDelivery::Embedded);
    assert_eq!(decision.subtitle_stream, Some(5));
    assert_reasons(
        &decision,
        &["direct_compatible", "subtitle_native_delivery"],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Client cannot display embedded subtitles but burn-in is allowed and
    // available: a video re-encode with the subtitle burned in.
    let mut input = base_input(facts.clone());
    input.client.embedded_subtitles = Support::Unsupported;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_eq!(decision.subtitle, SubtitleDelivery::BurnIn);
    assert_eq!(decision.subtitle_stream, Some(5));
    assert_reasons(
        &decision,
        &["subtitle_burn_in_required", "video_transcode_required"],
    );
    assert_decision_invariants(&decision);

    // Burn-in disallowed: required subtitle cannot be delivered, block.
    let mut input = base_input(facts.clone());
    input.client.embedded_subtitles = Support::Unsupported;
    input.preferences.allow_burn_in = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert_eq!(decision.subtitle, SubtitleDelivery::None);
    assert_eq!(decision.subtitle_stream, None);
    assert_reasons(
        &decision,
        &[
            "subtitle_burn_in_disallowed_by_user",
            "subtitle_delivery_unavailable",
        ],
    );
    assert_decision_invariants(&decision);

    // Unknown embedded-subtitle support with no burn-in backend: unknown is
    // not unsupported, so ask for authorization to try the original.
    let mut input = base_input(facts);
    input.client.embedded_subtitles = Support::Unknown;
    input.backends.subtitle_burn_in = BackendState::Missing;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert!(decision.requires_authorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_eq!(decision.subtitle, SubtitleDelivery::Embedded);
    assert_eq!(decision.subtitle_stream, Some(5));
    assert_reasons(
        &decision,
        &[
            "client_subtitle_support_unknown",
            "try_original_requires_authorization",
        ],
    );
    assert_unknowns(&decision, &["client_subtitle_display"]);
    assert_decision_invariants(&decision);

    let mut authorized = input;
    authorized.preferences.allow_try_original_on_unknown = true;
    let trial = decide_playback(&authorized);
    assert_eq!(trial.status, PlaybackStatus::Executable);
    assert_eq!(trial.action, PlaybackAction::Direct);
    assert_eq!(trial.subtitle, SubtitleDelivery::Embedded);
    assert_eq!(trial.subtitle_stream, Some(5));
    assert_reasons(
        &trial,
        &["client_subtitle_support_unknown", "try_original_authorized"],
    );
    assert_decision_invariants(&trial);
}

#[test]
fn sidecar_subtitles_mux_optional_skip_and_missing_required() {
    // Sidecar subtitle required, client only displays embedded subtitles:
    // mux the sidecar into the container with a remux.
    let mut facts = mp4_h264_aac_facts();
    facts.subtitle_tracks = vec![subtitle_track(7, SubtitleSource::Sidecar, "zh", true)];

    // Client displays sidecar subtitles natively: direct play with the sidecar.
    let native = decide_playback(&base_input(facts.clone()));
    assert_eq!(native.status, PlaybackStatus::Executable);
    assert_eq!(native.action, PlaybackAction::Direct);
    assert_eq!(native.subtitle, SubtitleDelivery::Sidecar);
    assert_eq!(native.subtitle_stream, Some(7));
    assert_reasons(&native, &["direct_compatible", "subtitle_native_delivery"]);
    assert_unknowns(&native, &[]);
    assert_decision_invariants(&native);

    let mut input = base_input(facts.clone());
    input.client.sidecar_subtitles = Support::Unsupported;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert_eq!(decision.subtitle, SubtitleDelivery::Embedded);
    assert_eq!(decision.subtitle_stream, Some(7));
    assert_reasons(&decision, &["subtitle_mux_into_container_required"]);
    assert_decision_invariants(&decision);

    // Optional sidecar subtitle the client cannot display: skip it and play
    // direct rather than forcing a re-encode.
    let mut optional_facts = mp4_h264_aac_facts();
    optional_facts.subtitle_tracks = vec![subtitle_track(7, SubtitleSource::Sidecar, "zh", false)];
    let mut input = base_input(optional_facts);
    input.client.sidecar_subtitles = Support::Unsupported;
    input.preferences.subtitle = SubtitlePreference::preferred(&["zh"]);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_eq!(decision.subtitle, SubtitleDelivery::None);
    assert_eq!(decision.subtitle_stream, None);
    assert_reasons(
        &decision,
        &["direct_compatible", "subtitle_optional_skipped"],
    );
    assert_decision_invariants(&decision);

    // Required subtitles with no matching language: blocked, explicit reason.
    let mut lang_facts = mp4_h264_aac_facts();
    lang_facts.subtitle_tracks = vec![subtitle_track(7, SubtitleSource::Embedded, "zh", false)];
    let mut input = base_input(lang_facts);
    input.preferences.subtitle = SubtitlePreference::required(&["fr"]);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert_reasons(&decision, &["subtitle_required_unavailable"]);
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// user preferences and action gates
// ---------------------------------------------------------------------------

#[test]
fn user_action_gates_and_limits_are_honoured() {
    // Disallow video transcode on the missing-video profile: blocked, the
    // intended target is reported but no job is requested.
    let mut input = j03_input();
    input.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    input.preferences.allow_video_transcode = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "video_codec_unsupported_by_client",
            "video_transcode_disallowed_by_user",
        ],
    );
    assert_decision_invariants(&decision);

    // Disallow remux on the only-container-missing profile: a real video
    // transcode (whose backend includes muxing) is still allowed and becomes
    // the fallback. It uses no remux resource, so its reasons must not carry
    // `remux_disallowed_by_user`; prohibitions explain blocked outcomes only.
    let mut input = j03_input();
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    input.preferences.allow_remux = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "video_transcode_required",
        ],
    );
    assert_no_user_prohibition_reason(&decision);
    assert_user_gates_and_backends(&input, &decision);
    assert_decision_invariants(&decision);

    // Disallow direct only: for an MKV that needs a container rewrite, remux
    // still runs.
    let mut input = base_input(h264_mkv_facts());
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    input.preferences.allow_direct = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "remux_required_for_container",
        ],
    );
    assert_decision_invariants(&decision);

    // Disallow direct when nothing needs processing: blocked.
    let mut input = base_input(mp4_h264_aac_facts());
    input.preferences.allow_direct = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert_reasons(&decision, &["direct_disallowed_by_user"]);
    assert_decision_invariants(&decision);

    // Disallow audio transcode on the missing-audio profile: the audio-only
    // plan is reported as blocked and no job is requested.
    let mut input = j03_input();
    input.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    input.preferences.allow_audio_transcode = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    let expected = mp4_target(Some(STREAM_COPY), Some("mp3"));
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_transcode_disallowed_by_user",
        ],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn audio_only_degrade_requires_acceptance_and_audio() {
    // Missing video encoder with AllowAudioOnly: drop video and keep audio.
    let mut input = j03_input();
    input.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    input.backends.video_encoders = SupportList::Supported(Vec::new());
    input.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.container.as_deref(), Some("mp4"));
    assert_eq!(target.video_codec, None);
    assert_eq!(target.audio_codec.as_deref(), Some(STREAM_COPY));
    assert_eq!(decision.constraints, vec![DegradeConstraint::AudioOnly]);
    assert_eq!(decision.legacy_preset, None);
    assert!(decision.requires_new_job);
    assert!(decision.reasons.contains(&ReasonCode::AudioOnlyDegrade));
    assert!(decision.reasons.contains(&ReasonCode::VideoEncoderMissing));
    assert!(decision
        .reasons
        .contains(&ReasonCode::VideoCodecUnsupportedByClient));
    assert_decision_invariants(&decision);

    // QualityOnly (the default) does not allow dropping video: blocked.
    let mut no_audio_only = input;
    no_audio_only.preferences.degrade_acceptance = DegradeAcceptance::QualityOnly;
    let decision = decide_playback(&no_audio_only);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert!(!decision.reasons.contains(&ReasonCode::AudioOnlyDegrade));
    assert_decision_invariants(&decision);

    // AllowAudioOnly never drops video when the video plan works.
    let mut full = j03_input();
    full.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    let decision = decide_playback(&full);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_decision_invariants(&decision);

    // Audio-only attempt that fails before a target can be built (unsupported
    // audio, no audio encoder, limits forcing degradation): blocked as a
    // Degrade plan that still declares the AudioOnly constraint.
    let mut blocked = base_input(mkv_ac3_facts());
    blocked.client.max_width = DeclaredLimit::Known(1280);
    blocked.client.max_height = DeclaredLimit::Known(720);
    blocked.client.max_bitrate_bps = DeclaredLimit::Known(4_000_000);
    blocked.backends.audio_encoders = SupportList::Supported(Vec::new());
    blocked.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    let decision = decide_playback(&blocked);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert!(decision.target.is_none());
    assert_eq!(decision.constraints, vec![DegradeConstraint::AudioOnly]);
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_encoder_missing",
            "bitrate_cap_from_client_limit",
            "media_bitrate_unknown",
            "resolution_cap_from_client_limit",
        ],
    );
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// HLS: direct passthrough, unknown capability, unsupported fallback, packaging
// ---------------------------------------------------------------------------

fn hls_facts() -> MediaFacts {
    MediaFacts {
        container: Some("m3u8".into()),
        filename: Some("index.m3u8".into()),
        is_hls: true,
        width: Some(1920),
        height: Some(1080),
        hdr: HdrFormat::Sdr,
        bit_depth: Some(8),
        ..MediaFacts::default()
    }
}

#[test]
fn hls_direct_and_unknown_capability() {
    // Legacy comparison row: HLS passthrough is direct play.
    let row = media_row(
        20,
        "https://example.com/live/index.m3u8?token=x",
        "index.m3u8",
        None,
        None,
    );
    let comparison = compare_legacy_playback(&row);
    assert!(comparison.old_hls);
    assert_eq!(comparison.old_effective_action(), "direct");
    assert_eq!(comparison.old_effective_preset(), None);
    assert_eq!(comparison.decision.status, PlaybackStatus::Executable);
    assert_eq!(comparison.decision.action, PlaybackAction::Direct);
    assert_reasons(&comparison.decision, &["hls_passthrough"]);
    assert_decision_invariants(&comparison.decision);

    // Known HLS support: direct passthrough with no job.
    let input = base_input(hls_facts());
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(!decision.requires_new_job);
    assert_reasons(&decision, &["hls_passthrough"]);
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Unknown HLS support, authorized: try the original HLS directly.
    let mut unknown = base_input(hls_facts());
    unknown.client.hls = Support::Unknown;
    let mut authorized = unknown.clone();
    authorized.preferences.allow_try_original_on_unknown = true;
    let trial = decide_playback(&authorized);
    assert_eq!(trial.status, PlaybackStatus::Executable);
    assert_eq!(trial.action, PlaybackAction::Direct);
    assert_reasons(&trial, &["client_hls_unknown", "try_original_authorized"]);
    assert_unknowns(&trial, &["client_hls"]);
    assert_decision_invariants(&trial);

    // Unknown HLS support, not authorized, with a confirmed transcode
    // fallback: the fallback runs (no silent direct commitment).
    let decision = decide_playback(&unknown);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert!(decision.requires_new_job);
    assert!(decision.reasons.contains(&ReasonCode::ClientHlsUnknown));
    assert!(decision
        .reasons
        .contains(&ReasonCode::VideoTranscodeRequired));
    assert!(!decision.reasons.contains(&ReasonCode::HlsPassthrough));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_unknowns(&decision, &["media_video_codec"]);
    assert_decision_invariants(&decision);

    // Unknown HLS support with no transcode fallback: ask for authorization.
    let mut no_fallback = base_input(hls_facts());
    no_fallback.client.hls = Support::Unknown;
    no_fallback.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&no_fallback);
    assert_eq!(decision.status, PlaybackStatus::NeedsAuthorization);
    assert!(decision.requires_authorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(!decision.requires_new_job);
    assert_reasons(
        &decision,
        &["client_hls_unknown", "try_original_requires_authorization"],
    );
    assert_unknowns(&decision, &["client_hls"]);
    assert_decision_invariants(&decision);

    // Confirmed unsupported HLS: never direct; a transcode fallback may run.
    let mut unsupported = base_input(hls_facts());
    unsupported.client.hls = Support::Unsupported;
    let decision = decide_playback(&unsupported);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert!(decision
        .reasons
        .contains(&ReasonCode::HlsUnsupportedByClient));
    assert!(!decision.reasons.contains(&ReasonCode::HlsPassthrough));
    assert_decision_invariants(&decision);
}

#[test]
fn hls_audio_switch_requires_reprocessing() {
    let mut facts = MediaFacts {
        container: Some("m3u8".into()),
        filename: Some("index.m3u8".into()),
        is_hls: true,
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        video_bitrate_bps: None,
        total_bitrate_bps: None,
        hdr: HdrFormat::Sdr,
        bit_depth: Some(8),
        audio_tracks: vec![
            AudioTrackFacts {
                stream_index: 1,
                codec: Some("aac".into()),
                channels: Some(2),
                is_default: true,
                is_forced: false,
                language: Some("en".into()),
                title: None,
            },
            AudioTrackFacts {
                stream_index: 2,
                codec: Some("aac".into()),
                channels: Some(2),
                is_default: false,
                is_forced: false,
                language: Some("zh".into()),
                title: None,
            },
        ],
        ..MediaFacts::default()
    };
    let mut input = base_input(std::mem::take(&mut facts));
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    input.preferences.requested_audio_track = Some(2);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.container.as_deref(), Some("mp4"));
    assert_eq!(target.video_codec.as_deref(), Some("h264"));
    assert_eq!(target.audio_codec.as_deref(), Some(STREAM_COPY));
    assert_eq!(target.audio_stream, Some(2));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_reasons(
        &decision,
        &[
            "audio_track_switch_requires_processing",
            "video_transcode_required",
        ],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn hls_packaging_uses_backend_and_limits() {
    let mut input = base_input(hls_facts());
    input.media.video_codec = Some("hevc".into());
    input.media.audio_codec = Some("aac".into());
    input.media.width = Some(1920);
    input.media.height = Some(1080);
    input.preferences.delivery = DeliveryPreference::HlsPackage;

    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = PlaybackTarget {
        container: Some("hls".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        hdr: Some(HdrFormat::Sdr),
        ..PlaybackTarget::default()
    };
    expected.hardware_acceleration = false;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, None);
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "audio_transcode_required",
            "hls_packaging_required",
            "video_transcode_required",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Missing packaging backend: blocked, no job.
    let mut missing = input.clone();
    missing.backends.hls_packaging = BackendState::Missing;
    let decision = decide_playback(&missing);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_reasons(&decision, &["hls_packaging_backend_missing"]);
    assert_decision_invariants(&decision);

    // Unknown packaging backend: probe first.
    let mut unknown = input.clone();
    unknown.backends.hls_packaging = BackendState::Unknown;
    let decision = decide_playback(&unknown);
    assert_eq!(decision.status, PlaybackStatus::NeedsProbe);
    assert!(!decision.requires_new_job);
    assert_reasons(
        &decision,
        &["hls_packaging_backend_unknown", "probe_required"],
    );
    assert_unknowns(&decision, &["backend_hls_packaging"]);
    assert_decision_invariants(&decision);

    // Client cannot decode H.264: packaging to H.264/AAC would not help.
    let mut no_h264 = input.clone();
    no_h264.client.video_codecs = SupportList::Supported(vec!["vp9".into()]);
    let decision = decide_playback(&no_h264);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert_reasons(&decision, &["video_codec_unsupported_by_client"]);
    assert_decision_invariants(&decision);

    // Client cannot play HLS at all.
    let mut no_hls = input.clone();
    no_hls.client.hls = Support::Unsupported;
    let decision = decide_playback(&no_hls);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert_reasons(&decision, &["hls_unsupported_by_client"]);
    assert_decision_invariants(&decision);

    // HDR media packaged to SDR H.264: explicit tone-map constraint. With
    // Never-degrade it is blocked instead of quietly tone-mapping.
    let mut hdr = input.clone();
    hdr.media.hdr = HdrFormat::Hdr10;
    hdr.preferences.degrade_acceptance = DegradeAcceptance::Never;
    let decision = decide_playback(&hdr);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(decision.constraints, vec![DegradeConstraint::ToneMapToSdr]);
    assert_reasons(
        &decision,
        &["degrade_disallowed_by_user", "hdr_tone_mapped_to_sdr"],
    );
    assert_decision_invariants(&decision);

    hdr.preferences.degrade_acceptance = DegradeAcceptance::QualityOnly;
    let decision = decide_playback(&hdr);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(decision.constraints, vec![DegradeConstraint::ToneMapToSdr]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// 04b review fixes: reason accuracy (F1) and absolute user gates (F2a/F2b/F2c)
// ---------------------------------------------------------------------------

fn mkv_ac3_facts() -> MediaFacts {
    MediaFacts {
        container: Some("mkv".into()),
        filename: Some("d.mkv".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("ac3".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    }
}

fn hls_package_input() -> PlaybackDecisionInput {
    let mut input = base_input(hls_facts());
    input.media.video_codec = Some("hevc".into());
    input.media.audio_codec = Some("aac".into());
    input.preferences.delivery = DeliveryPreference::HlsPackage;
    input
}

#[test]
fn non_hls_unknown_container_reports_media_reason_not_hls() {
    // Review F1: only an HLS source may be blamed on the client's HLS
    // capability. Plain media with an unknown container is a media fact
    // (`media_container_unknown`), whatever `client.hls` says.
    let unknown_container = MediaFacts {
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };

    // No video encoder: blocked. No HLS reason appears for either client HLS
    // declaration (Unsupported or Unknown).
    for client_hls in [Support::Unsupported, Support::Unknown] {
        let mut input = base_input(unknown_container.clone());
        input.client.hls = client_hls;
        input.backends.video_encoders = SupportList::Supported(Vec::new());
        let decision = decide_playback(&input);
        assert_eq!(decision.status, PlaybackStatus::Blocked);
        assert_eq!(decision.action, PlaybackAction::VideoTranscode);
        assert_reasons(
            &decision,
            &["media_container_unknown", "video_encoder_missing"],
        );
        assert_unknowns(&decision, &["media_container"]);
        assert!(!decision
            .reasons
            .contains(&ReasonCode::HlsUnsupportedByClient));
        assert!(!decision.reasons.contains(&ReasonCode::ClientHlsUnknown));
        assert_decision_invariants(&decision);
    }

    // Confirmed video encoder: the conservative transcode runs and the HLS
    // capability is still not consulted for plain media.
    let mut input = base_input(unknown_container);
    input.client.hls = Support::Unsupported;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_reasons(
        &decision,
        &["media_container_unknown", "video_transcode_required"],
    );
    assert_unknowns(&decision, &["media_container"]);
    assert_unknown_is_not_unsupported(&input, &decision);
    assert_user_gates_and_backends(&input, &decision);
    assert_decision_invariants(&decision);

    // An HLS source without a plain container still reports the HLS reason.
    let mut hls = base_input(hls_facts());
    hls.client.hls = Support::Unsupported;
    hls.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&hls);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_reasons(
        &decision,
        &["hls_unsupported_by_client", "video_encoder_missing"],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn allow_remux_false_blocks_audio_only_and_remux_backed_fallbacks() {
    // Review F2a: MKV -> MP4 client, no video encoder, AllowAudioOnly, remux
    // forbidden. AudioOnly copies audio through the remux backend, so it must
    // not be executable and an executable plan can no longer carry the
    // contradictory `remux_disallowed_by_user` reason.
    let mut input = base_input(h264_mkv_facts());
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);
    input.backends.video_encoders = SupportList::Supported(Vec::new());
    input.preferences.allow_remux = false;
    input.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    // The highest-priority blocked plan is the remux itself; the audio-only
    // fallback is blocked for the same reason (it also needs the remux backend).
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264));
    assert!(decision.constraints.is_empty());
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "remux_disallowed_by_user",
            "video_encoder_missing",
        ],
    );
    assert!(!decision.reasons.contains(&ReasonCode::AudioOnlyDegrade));
    assert_decision_invariants(&decision);

    // When a real video transcode is available it is a compliant non-remux
    // fallback and runs; AllowAudioOnly never forces dropping video while the
    // video plan works.
    let mut fallback = input.clone();
    fallback.backends.video_encoders = SupportList::Supported(vec!["h264".into()]);
    let decision = decide_playback(&fallback);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "video_transcode_required",
        ],
    );
    assert_no_user_prohibition_reason(&decision);
    assert_user_gates_and_backends(&fallback, &decision);
    assert_decision_invariants(&decision);

    // Audio-only with audio re-encoding is still written through the remux/mux
    // backend, so forbidding remux blocks it even though audio encoding is
    // allowed and video encoding is unavailable.
    let mut ac3 = base_input(mkv_ac3_facts());
    ac3.backends.video_encoders = SupportList::Supported(Vec::new());
    ac3.preferences.allow_remux = false;
    ac3.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    let decision = decide_playback(&ac3);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some("aac")))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264Aac));
    assert!(!decision.constraints.contains(&DegradeConstraint::AudioOnly));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "remux_disallowed_by_user",
            "video_encoder_missing",
        ],
    );
    assert_decision_invariants(&decision);
}

#[test]
fn hls_packaging_respects_transcode_prohibitions() {
    // Review F2b: explicit HLS packaging must not silently re-encode against
    // the user's transcode switches. This model has no no-transcode packaging
    // path, so either prohibition blocks the plan instead of overriding it.
    let expected = PlaybackTarget {
        container: Some("hls".into()),
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        hdr: Some(HdrFormat::Sdr),
        ..PlaybackTarget::default()
    };

    let mut video_off = hls_package_input();
    video_off.preferences.allow_video_transcode = false;
    let decision = decide_playback(&video_off);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(&decision, &["video_transcode_disallowed_by_user"]);
    assert_decision_invariants(&decision);

    let mut audio_off = hls_package_input();
    audio_off.preferences.allow_audio_transcode = false;
    let decision = decide_playback(&audio_off);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(&decision, &["audio_transcode_disallowed_by_user"]);
    assert_decision_invariants(&decision);

    let mut both_off = hls_package_input();
    both_off.preferences.allow_video_transcode = false;
    both_off.preferences.allow_audio_transcode = false;
    let decision = decide_playback(&both_off);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "audio_transcode_disallowed_by_user",
            "video_transcode_disallowed_by_user",
        ],
    );
    assert_decision_invariants(&decision);

    // No audio track: packaging only encodes video, so a silent audio
    // prohibition does not block it.
    let mut silent = hls_package_input();
    silent.media.audio_codec = None;
    silent.media.audio_tracks.clear();
    silent.preferences.allow_audio_transcode = false;
    let decision = decide_playback(&silent);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.audio_codec, None);
    assert_reasons(
        &decision,
        &["hls_packaging_required", "video_transcode_required"],
    );
    assert_user_gates_and_backends(&silent, &decision);
    assert_decision_invariants(&decision);

    // `allow_remux` gates plans that use the remux/mux backend (Remux,
    // AudioTranscodeOnly, AudioOnly). HLS packaging is a separate backend that
    // re-encodes, so it is governed by the transcode switches only. Pinned
    // here so the boundary is explicit rather than accidental.
    let mut no_remux = hls_package_input();
    no_remux.preferences.allow_remux = false;
    let decision = decide_playback(&no_remux);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_reasons(
        &decision,
        &[
            "audio_transcode_required",
            "hls_packaging_required",
            "video_transcode_required",
        ],
    );
    assert_no_user_prohibition_reason(&decision);
    assert_user_gates_and_backends(&no_remux, &decision);
    assert_decision_invariants(&decision);
}

#[test]
fn allow_remux_false_audio_transcode_only_falls_back_or_blocks() {
    // Review F2c: unsupported audio would normally copy the video into a new
    // container through the remux backend. With remux forbidden that backend
    // must not be used; a real video transcode is the compliant fallback.
    let mut input = base_input(mkv_ac3_facts());
    input.preferences.allow_remux = false;
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::VideoTranscode);
    let mut expected = mp4_target(Some("h264"), Some("aac"));
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert!(decision.requires_new_job);
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "audio_transcode_required",
            "video_transcode_required",
        ],
    );
    assert_no_user_prohibition_reason(&decision);
    assert_user_gates_and_backends(&input, &decision);
    assert_decision_invariants(&decision);

    // No video encoder: neither the remux-backed AudioTranscodeOnly nor the
    // video transcode can run, so the plan is blocked and the prohibition
    // reason appears only on the non-executable outcome.
    let mut no_encoder = input.clone();
    no_encoder.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&no_encoder);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some("aac")))
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::RemuxH264Aac));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "remux_disallowed_by_user",
            "video_encoder_missing",
        ],
    );
    assert!(!decision.constraints.contains(&DegradeConstraint::AudioOnly));
    assert_decision_invariants(&decision);

    // Also forbidding video transcode removes the last compliant fallback.
    let mut no_video = input.clone();
    no_video.preferences.allow_video_transcode = false;
    let decision = decide_playback(&no_video);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some("aac")))
    );
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "remux_disallowed_by_user",
            "video_transcode_disallowed_by_user",
        ],
    );
    assert_decision_invariants(&decision);

    // AllowAudioOnly does not rescue audio-only when remux is forbidden: the
    // audio-only output is written through the remux backend, whether the audio
    // is copied or re-encoded. Here audio re-encoding is allowed and video
    // encoding is unavailable.
    let mut audio_only = input.clone();
    audio_only.preferences.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
    audio_only.preferences.allow_video_transcode = false;
    audio_only.backends.video_encoders = SupportList::Supported(Vec::new());
    let decision = decide_playback(&audio_only);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::AudioTranscodeOnly);
    assert!(!decision.constraints.contains(&DegradeConstraint::AudioOnly));
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "remux_disallowed_by_user",
            "video_encoder_missing",
        ],
    );
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// prepared/pending/environment: no duplicate jobs
// ---------------------------------------------------------------------------

#[test]
fn prepared_pending_and_environment_facts_prevent_duplicate_jobs() {
    let mut input = j03_input();
    input.client.containers = SupportList::Supported(vec!["mp4".into()]);

    // Fresh: one new job for the remux.
    let fresh = decide_playback(&input);
    assert_eq!(fresh.status, PlaybackStatus::Executable);
    assert_eq!(fresh.action, PlaybackAction::Remux);
    assert!(fresh.requires_new_job);
    assert_eq!(
        fresh.target,
        Some(mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );

    // Prepared variant: same 计划, no new job.
    let mut prepared = input.clone();
    prepared.environment.prepared_variant = true;
    let decision = decide_playback(&prepared);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(decision.target, fresh.target);
    assert_eq!(decision.legacy_preset, fresh.legacy_preset);
    assert!(!decision.requires_new_job);
    assert!(decision
        .reasons
        .contains(&ReasonCode::PreparedVariantReused));
    assert_decision_invariants(&decision);

    // Pending job for the same target: do not enqueue a duplicate.
    let mut pending = input.clone();
    pending.environment.pending_job_for_target = true;
    let decision = decide_playback(&pending);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(decision.target, fresh.target);
    assert!(!decision.requires_new_job);
    assert!(decision.reasons.contains(&ReasonCode::PendingJobReused));
    assert_decision_invariants(&decision);

    // Prepared wins over pending and over environment limits.
    let mut prepared_under_pressure = input.clone();
    prepared_under_pressure.environment.prepared_variant = true;
    prepared_under_pressure.environment.pending_job_for_target = true;
    prepared_under_pressure.environment.processing_allowed = false;
    let decision = decide_playback(&prepared_under_pressure);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert!(!decision.requires_new_job);
    assert!(decision
        .reasons
        .contains(&ReasonCode::PreparedVariantReused));
    assert!(!decision.reasons.contains(&ReasonCode::PendingJobReused));
    assert_decision_invariants(&decision);

    // Processing disallowed: blocked, no job, intended target reported.
    let mut disallowed = input.clone();
    disallowed.environment.processing_allowed = false;
    let decision = decide_playback(&disallowed);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert_eq!(decision.action, PlaybackAction::Remux);
    assert_eq!(
        decision.target.as_ref(),
        Some(&mp4_target(Some(STREAM_COPY), Some(STREAM_COPY)))
    );
    assert_reasons(
        &decision,
        &[
            "container_unsupported_by_client",
            "processing_disallowed_by_environment",
        ],
    );
    assert_decision_invariants(&decision);

    // Concurrency cap: at the cap -> blocked; below the cap -> allowed.
    let mut at_cap = input.clone();
    at_cap.environment.max_concurrent_jobs = Some(2);
    at_cap.environment.active_jobs_for_media = 2;
    let decision = decide_playback(&at_cap);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert!(decision
        .reasons
        .contains(&ReasonCode::ProcessingConcurrencyLimitReached));
    assert_decision_invariants(&decision);

    let mut below_cap = input.clone();
    below_cap.environment.max_concurrent_jobs = Some(2);
    below_cap.environment.active_jobs_for_media = 1;
    let decision = decide_playback(&below_cap);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert!(decision.requires_new_job);
    assert_decision_invariants(&decision);

    // Zero cap means nothing may be scheduled.
    let mut zero_cap = input;
    zero_cap.environment.max_concurrent_jobs = Some(0);
    let decision = decide_playback(&zero_cap);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert!(decision
        .reasons
        .contains(&ReasonCode::ProcessingConcurrencyLimitReached));
    assert_decision_invariants(&decision);

    // Direct play never needs a processing job, even when processing is
    // disabled.
    let mut direct = base_input(mp4_h264_aac_facts());
    direct.environment.processing_allowed = false;
    direct.environment.max_concurrent_jobs = Some(0);
    let decision = decide_playback(&direct);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(!decision.requires_new_job);
    assert_reasons(&decision, &["direct_compatible"]);
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// empty, missing and contradictory inputs never panic
// ---------------------------------------------------------------------------

#[test]
fn empty_and_missing_facts_are_handled_explicitly() {
    // Entirely default input: nothing is declared anywhere. The decision must
    // say what is missing instead of pretending something is playable.
    let decision = decide_playback(&PlaybackDecisionInput::default());
    assert_eq!(decision.status, PlaybackStatus::NeedsProbe);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(!decision.requires_new_job);
    assert!(!decision.requires_authorization);
    assert!(decision.target.is_none());
    assert!(decision.reasons.contains(&ReasonCode::ProbeRequired));
    assert!(decision
        .reasons
        .contains(&ReasonCode::MediaContainerUnknown));
    assert!(decision
        .reasons
        .contains(&ReasonCode::MediaVideoCodecUnknown));
    assert!(decision
        .reasons
        .contains(&ReasonCode::ClientContainerUnknown));
    assert!(decision
        .reasons
        .contains(&ReasonCode::ClientVideoCodecUnknown));
    assert!(decision
        .unknowns
        .contains(&UnknownDimension::MediaContainer));
    assert!(decision
        .unknowns
        .contains(&UnknownDimension::MediaVideoCodec));
    assert!(decision
        .unknowns
        .contains(&UnknownDimension::ClientContainer));
    assert_decision_invariants(&decision);

    // Empty media facts with known client/backends: conservative transcode
    // with explicit constraints instead of a guess.
    let input = base_input(MediaFacts::default());
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert!(decision.requires_new_job);
    let target = decision.target.as_ref().expect("target");
    assert_eq!(target.container.as_deref(), Some("mp4"));
    assert_eq!(target.video_codec.as_deref(), Some("h264"));
    assert_eq!(target.audio_codec, None);
    assert_eq!(target.max_width, Some(3840));
    assert_eq!(target.max_height, Some(2160));
    assert_eq!(target.max_bit_depth, Some(10));
    assert_eq!(target.hdr, Some(HdrFormat::Sdr));
    assert_eq!(
        decision.constraints,
        vec![
            DegradeConstraint::MaxResolution {
                max_width: Some(3840),
                max_height: Some(2160),
            },
            DegradeConstraint::MaxBitDepth { max_bit_depth: 10 },
            DegradeConstraint::ToneMapToSdr,
        ]
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_reasons(
        &decision,
        &[
            "bit_depth_cap_from_client_limit",
            "hdr_tone_mapped_to_sdr",
            "media_bit_depth_unknown",
            "media_container_unknown",
            "media_hdr_unknown",
            "media_resolution_unknown",
            "media_video_codec_unknown",
            "resolution_cap_from_client_limit",
            "video_transcode_required",
        ],
    );
    assert_unknowns(&decision, &["media_container", "media_video_codec"]);
    assert_decision_invariants(&decision);

    // Missing filename and container but a usable codec pair: the unknown
    // container forces a conservative transcode, and the unknown resolution
    // is resolved conservatively against the client's declared limit.
    let facts = MediaFacts {
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        hdr: HdrFormat::Sdr,
        bit_depth: Some(8),
        ..MediaFacts::default()
    };
    let decision = decide_playback(&base_input(facts));
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    let mut expected = mp4_target(Some("h264"), Some(STREAM_COPY));
    expected.max_width = Some(3840);
    expected.max_height = Some(2160);
    expected.hardware_acceleration = true;
    assert_eq!(decision.target.as_ref(), Some(&expected));
    assert_eq!(
        decision.constraints,
        vec![DegradeConstraint::MaxResolution {
            max_width: Some(3840),
            max_height: Some(2160),
        }]
    );
    assert_eq!(decision.legacy_preset, Some(LegacyPreset::H264Aac));
    assert_reasons(
        &decision,
        &[
            "media_container_unknown",
            "media_resolution_unknown",
            "resolution_cap_from_client_limit",
            "video_transcode_required",
        ],
    );
    assert_unknowns(&decision, &["media_container"]);
    assert_decision_invariants(&decision);
}

#[test]
fn contradictory_and_extreme_inputs_do_not_panic() {
    // Zero bandwidth: the cap is clamped to 1 bps, never a panic.
    let mut input = j03_input();
    input.network.bandwidth_bps = Some(0);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Degrade);
    assert_eq!(
        decision
            .target
            .as_ref()
            .and_then(|target| target.video_bitrate_bps),
        Some(1)
    );
    assert_decision_invariants(&decision);

    // Huge bandwidth: saturating arithmetic, no cap, direct play.
    let mut input = j03_input();
    input.network.bandwidth_bps = Some(u64::MAX);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert_decision_invariants(&decision);

    // Zero client limits: clamped to 1 pixel; no division by zero.
    let mut input = base_input(mp4_h264_aac_facts());
    input.client.max_width = DeclaredLimit::Known(0);
    input.client.max_height = DeclaredLimit::Known(0);
    let decision = decide_playback(&input);
    assert!(!decision.requires_new_job || decision.status == PlaybackStatus::Executable);
    assert_decision_invariants(&decision);

    // Zero-sized media with a limit: still no panic.
    let mut facts = mp4_h264_aac_facts();
    facts.width = Some(0);
    facts.height = Some(0);
    let decision = decide_playback(&base_input(facts));
    assert_decision_invariants(&decision);

    // Everything unsupported: blocked with explicit reasons, no panic and no
    // plan; nothing is falsely promised.
    let mut input = j03_input();
    input.client.containers = SupportList::Unsupported;
    input.client.video_codecs = SupportList::Unsupported;
    input.client.audio_codecs = SupportList::Unsupported;
    input.client.hdr = SupportList::Unsupported;
    input.backends = ProcessingBackends::default();
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert!(!decision.requires_authorization);
    assert_eq!(decision.action, PlaybackAction::Direct);
    assert!(decision.target.is_none());
    assert_reasons(
        &decision,
        &[
            "audio_codec_unsupported_by_client",
            "container_unsupported_by_client",
            "no_supported_target_container",
            "video_codec_unsupported_by_client",
        ],
    );
    assert_unknowns(&decision, &[]);
    assert_decision_invariants(&decision);

    // Empty containers list: no target container, blocked, not a panic.
    let mut input = base_input(h264_mkv_facts());
    input.client.containers = SupportList::Supported(Vec::new());
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Blocked);
    assert!(!decision.requires_new_job);
    assert!(decision
        .reasons
        .contains(&ReasonCode::NoSupportedTargetContainer));
    assert_decision_invariants(&decision);

    // Requested audio track with no track list: cannot verify the default, so
    // the switch is treated conservatively as processing.
    let mut input = base_input(mp4_h264_aac_facts());
    input.preferences.requested_audio_track = Some(2);
    let decision = decide_playback(&input);
    assert_eq!(decision.status, PlaybackStatus::Executable);
    assert!(decision
        .reasons
        .contains(&ReasonCode::RequestedAudioTrackUnverified));
    assert_decision_invariants(&decision);
}

// ---------------------------------------------------------------------------
// determinism, serialization and invariants across the matrix
// ---------------------------------------------------------------------------

#[test]
fn decisions_are_deterministic_and_serializable() {
    // Same input -> identical output, repeatedly.
    let mut inputs: Vec<PlaybackDecisionInput> = Vec::new();
    for (_, row) in s02_rows() {
        inputs.push(legacy_browser_input(&row));
    }
    let mut full = j03_input();
    full.client.containers = SupportList::Supported(vec!["mp4".into()]);
    inputs.push(full);
    let mut missing_audio = j03_input();
    missing_audio.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    inputs.push(missing_audio);
    let mut missing_video = j03_input();
    missing_video.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    inputs.push(missing_video);
    inputs.push(j03_input());
    let mut unknown = j03_input();
    unknown.client = ClientPlaybackCapabilities::default();
    inputs.push(unknown);

    for input in &inputs {
        let first = decide_playback(input);
        let second = decide_playback(input);
        assert_eq!(first, second, "decision must be deterministic");
        assert_decision_invariants(&first);

        // Input and decision round-trip through JSON.
        let input_json = serde_json::to_string(input).expect("serialize input");
        let input_back: PlaybackDecisionInput =
            serde_json::from_str(&input_json).expect("deserialize input");
        assert_eq!(&input_back, input);
        let decision_json = serde_json::to_string(&first).expect("serialize decision");
        let decision_back: PlaybackDecision =
            serde_json::from_str(&decision_json).expect("deserialize decision");
        assert_eq!(decision_back, first);
    }

    // Pin the serialized shape of a Degrade decision.
    let mut low = j03_input();
    low.network.bandwidth_bps = Some(2_000_000);
    let decision = decide_playback(&low);
    let value: Value = serde_json::to_value(&decision).expect("decision json");
    assert_eq!(value["status"], "executable");
    assert_eq!(value["action"], "degrade");
    assert_eq!(value["legacy_preset"], "h264_aac");
    assert_eq!(value["requires_authorization"], false);
    assert_eq!(value["requires_new_job"], true);
    assert_eq!(value["subtitle"], "none");
    assert_eq!(value["target"]["container"], "mp4");
    assert_eq!(value["target"]["video_codec"], "h264");
    assert_eq!(value["target"]["audio_codec"], "copy");
    assert_eq!(value["target"]["video_bitrate_bps"], 1_400_000);
    assert_eq!(value["target"]["hardware_acceleration"], true);
    assert_eq!(
        value["constraints"],
        serde_json::json!([
            {"kind": "max_video_bitrate", "value": {"max_bps": 1_400_000}}
        ])
    );
    let serialized_reasons = value["reasons"]
        .as_array()
        .expect("reasons array")
        .iter()
        .map(|value| value.as_str().expect("string"))
        .collect::<Vec<_>>();
    assert_eq!(
        serialized_reasons,
        vec!["bitrate_cap_from_bandwidth", "video_transcode_required"]
    );

    // The legacy comparison helper is deterministic too.
    for (_, row) in s02_rows() {
        assert_eq!(compare_legacy_playback(&row), compare_legacy_playback(&row));
    }
}

// ---------------------------------------------------------------------------
// combined gate matrix: user prohibitions, backends and unknown-vs-unsupported
// ---------------------------------------------------------------------------

fn sweep_track() -> AudioTrackFacts {
    AudioTrackFacts {
        stream_index: 1,
        codec: Some("aac".into()),
        channels: Some(2),
        is_default: true,
        is_forced: false,
        language: Some("en".into()),
        title: None,
    }
}

fn sweep_media_variants() -> Vec<(&'static str, MediaFacts)> {
    let mut mp4 = mp4_h264_aac_facts();
    mp4.audio_tracks = vec![sweep_track()];
    let mut mkv_h264 = h264_mkv_facts();
    mkv_h264.audio_tracks = vec![sweep_track()];
    let mkv_hevc = hevc_mkv_facts();
    let mkv_unknown = MediaFacts {
        container: Some("mkv".into()),
        filename: Some("c.mkv".into()),
        ..MediaFacts::default()
    };
    let hls = MediaFacts {
        is_hls: true,
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };
    let mkv_ac3 = mkv_ac3_facts();
    let hdr4k = MediaFacts {
        container: Some("mp4".into()),
        filename: Some("hdr.mp4".into()),
        video_codec: Some("hevc".into()),
        audio_codec: Some("aac".into()),
        width: Some(3840),
        height: Some(2160),
        bit_depth: Some(10),
        hdr: HdrFormat::Hdr10,
        video_bitrate_bps: Some(20_000_000),
        ..MediaFacts::default()
    };
    let no_container = MediaFacts {
        video_codec: Some("h264".into()),
        audio_codec: Some("aac".into()),
        width: Some(1920),
        height: Some(1080),
        bit_depth: Some(8),
        hdr: HdrFormat::Sdr,
        ..MediaFacts::default()
    };
    let mut subtitled = mp4.clone();
    subtitled.subtitle_tracks = vec![
        SubtitleTrackFacts {
            stream_index: 3,
            format: Some("ass".into()),
            source: SubtitleSource::Sidecar,
            is_default: false,
            is_forced: false,
            is_required: true,
            is_preferred: true,
            language: Some("zh".into()),
        },
        SubtitleTrackFacts {
            stream_index: 4,
            format: Some("srt".into()),
            source: SubtitleSource::Sidecar,
            is_default: false,
            is_forced: false,
            is_required: false,
            is_preferred: false,
            language: Some("en".into()),
        },
    ];
    vec![
        ("mp4-h264-aac", mp4),
        ("mkv-h264-aac", mkv_h264),
        ("mkv-hevc-aac", mkv_hevc),
        ("mkv-unknown", mkv_unknown),
        ("hls-h264-aac", hls),
        ("mkv-h264-ac3", mkv_ac3),
        ("mp4-hdr10-4k", hdr4k),
        ("no-container", no_container),
        ("mp4-subtitled", subtitled),
    ]
}

fn sweep_client_variants() -> Vec<(&'static str, ClientPlaybackCapabilities)> {
    let mut only_mp4 = full_client();
    only_mp4.containers = SupportList::Supported(vec!["mp4".into()]);
    let mut audio_mp3 = full_client();
    audio_mp3.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    let mut video_h264 = full_client();
    video_h264.video_codecs = SupportList::Supported(vec!["h264".into()]);
    let mut hdr_unknown = full_client();
    hdr_unknown.hdr = SupportList::Unknown;
    let mut limits = full_client();
    limits.max_width = DeclaredLimit::Known(1280);
    limits.max_height = DeclaredLimit::Known(720);
    limits.max_bit_depth = DeclaredLimit::Known(8);
    limits.max_bitrate_bps = DeclaredLimit::Known(4_000_000);
    let mut no_hls = full_client();
    no_hls.hls = Support::Unsupported;
    let mut unknown_container = full_client();
    unknown_container.containers = SupportList::Unknown;
    let mut hls_unknown = full_client();
    hls_unknown.hls = Support::Unknown;
    vec![
        ("full", full_client()),
        ("only-mp4", only_mp4),
        ("audio-mp3", audio_mp3),
        ("video-h264", video_h264),
        ("all-unknown", ClientPlaybackCapabilities::default()),
        ("hdr-unknown", hdr_unknown),
        ("limits", limits),
        ("no-hls", no_hls),
        ("container-unknown", unknown_container),
        ("hls-unknown", hls_unknown),
    ]
}

fn sweep_backend_variants() -> Vec<(&'static str, ProcessingBackends)> {
    let mut remux_missing = j03_backends();
    remux_missing.remux = BackendState::Missing;
    let mut video_missing = j03_backends();
    video_missing.video_encoders = SupportList::Supported(Vec::new());
    let mut video_unknown = j03_backends();
    video_unknown.video_encoders = SupportList::Unknown;
    let mut audio_missing = j03_backends();
    audio_missing.audio_encoders = SupportList::Supported(Vec::new());
    let mut audio_unknown = j03_backends();
    audio_unknown.audio_encoders = SupportList::Unknown;
    let all_unknown = ProcessingBackends::default();
    let mut burn_missing = j03_backends();
    burn_missing.subtitle_burn_in = BackendState::Missing;
    let mut packaging_missing = j03_backends();
    packaging_missing.hls_packaging = BackendState::Missing;
    vec![
        ("all-available", j03_backends()),
        ("remux-missing", remux_missing),
        ("video-enc-missing", video_missing),
        ("video-enc-unknown", video_unknown),
        ("audio-enc-missing", audio_missing),
        ("audio-enc-unknown", audio_unknown),
        ("all-unknown", all_unknown),
        ("burn-in-missing", burn_missing),
        ("packaging-missing", packaging_missing),
    ]
}

const SWEEP_PREFS: [&str; 16] = [
    "default",
    "no-direct",
    "no-remux",
    "no-audio-transcode",
    "no-video-transcode",
    "degrade-never",
    "audio-only",
    "no-remux-audio-only",
    "save-data",
    "low-bandwidth",
    "hls-package",
    "hls-package-gated",
    "try-original",
    "switch-track",
    "subtitle-required-no-burn",
    "subtitle-required-burn",
];

fn sweep_preferences(name: &str) -> PlaybackPreferences {
    let mut prefs = PlaybackPreferences::default();
    match name {
        "default" => {}
        "no-direct" => prefs.allow_direct = false,
        "no-remux" => prefs.allow_remux = false,
        "no-audio-transcode" => prefs.allow_audio_transcode = false,
        "no-video-transcode" => prefs.allow_video_transcode = false,
        "degrade-never" => prefs.degrade_acceptance = DegradeAcceptance::Never,
        "audio-only" => prefs.degrade_acceptance = DegradeAcceptance::AllowAudioOnly,
        "no-remux-audio-only" => {
            prefs.allow_remux = false;
            prefs.degrade_acceptance = DegradeAcceptance::AllowAudioOnly;
        }
        "save-data" => prefs.save_data = true,
        "low-bandwidth" => {}
        "hls-package" => prefs.delivery = DeliveryPreference::HlsPackage,
        "hls-package-gated" => {
            prefs.delivery = DeliveryPreference::HlsPackage;
            prefs.allow_video_transcode = false;
            prefs.allow_audio_transcode = false;
        }
        "try-original" => prefs.allow_try_original_on_unknown = true,
        "switch-track" => prefs.requested_audio_track = Some(2),
        "subtitle-required-no-burn" => {
            prefs.subtitle = SubtitlePreference::required(&["zh"]);
            prefs.allow_burn_in = false;
        }
        "subtitle-required-burn" => {
            prefs.subtitle = SubtitlePreference::required(&["zh"]);
            prefs.allow_burn_in = true;
        }
        _ => unreachable!("unknown sweep preference {name}"),
    }
    prefs
}

/// Plain (non-HLS) container resolution mirroring the pure layer's rules: an
/// empty container/filename must be treated as unknown, not as HLS.
fn sweep_container_known(media: &MediaFacts) -> bool {
    if let Some(container) = media.container.as_deref() {
        let token = container
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if !token.is_empty() {
            return true;
        }
    }
    if let Some(filename) = media.filename.as_deref() {
        let without_query = filename.split('?').next().unwrap_or(filename);
        let base = without_query
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(without_query);
        if let Some((_, extension)) = base.rsplit_once('.') {
            if !extension.trim().is_empty() {
                return true;
            }
        }
    }
    false
}

#[test]
fn combined_gate_matrix_keeps_executable_plans_compliant() {
    let mut outcomes: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut violations: Vec<String> = Vec::new();
    let mut total = 0usize;
    let mut gap_f2a = 0usize;
    let mut gap_f2b = 0usize;
    let mut gap_f2c = 0usize;

    for (media_label, media) in sweep_media_variants() {
        for (client_label, client) in sweep_client_variants() {
            for (backend_label, backends) in sweep_backend_variants() {
                for pref in SWEEP_PREFS {
                    let mut input = PlaybackDecisionInput {
                        media: media.clone(),
                        client: client.clone(),
                        backends: backends.clone(),
                        network: NetworkConditions::default(),
                        preferences: sweep_preferences(pref),
                        environment: PlaybackEnvironment::default(),
                    };
                    if pref == "low-bandwidth" {
                        input.network.bandwidth_bps = Some(2_000_000);
                    }
                    let tag = format!("{media_label}/{client_label}/{backend_label}/{pref}");
                    total += 1;
                    let decision = decide_playback(&input);
                    if decision != decide_playback(&input) {
                        violations.push(format!("{tag}: nondeterministic decision"));
                    }
                    for violation in decision_invariant_violations(&decision) {
                        violations.push(format!("{tag}: {violation}"));
                    }
                    for violation in user_gate_violations(&input, &decision) {
                        violations.push(format!("{tag}: {violation}"));
                    }
                    for violation in unknown_is_not_unsupported_violations(&input, &decision) {
                        violations.push(format!("{tag}: {violation}"));
                    }
                    // Review F1: plain media with an unknown container must
                    // never be blamed on HLS client support. Explicit HLS
                    // packaging is the exception: there the client's HLS
                    // support is a genuine prerequisite, not a misdiagnosis.
                    if !input.media.is_hls
                        && !sweep_container_known(&input.media)
                        && input.preferences.delivery != DeliveryPreference::HlsPackage
                        && (decision
                            .reasons
                            .contains(&ReasonCode::HlsUnsupportedByClient)
                            || decision.reasons.contains(&ReasonCode::ClientHlsUnknown))
                    {
                        violations.push(format!(
                            "{tag}: non-HLS unknown container reports HLS reason"
                        ));
                    }
                    *outcomes
                        .entry(format!(
                            "{}/{}",
                            decision.status.as_str(),
                            decision.action.as_str()
                        ))
                        .or_insert(0) += 1;

                    // Must stay at zero: the three gaps found by the 04a review.
                    if decision.status == PlaybackStatus::Executable
                        && decision.action == PlaybackAction::Degrade
                        && decision.constraints.contains(&DegradeConstraint::AudioOnly)
                        && !input.preferences.allow_remux
                    {
                        gap_f2a += 1;
                    }
                    if decision.status == PlaybackStatus::Executable
                        && decision.action != PlaybackAction::Direct
                        && input.preferences.delivery == DeliveryPreference::HlsPackage
                        && (!input.preferences.allow_video_transcode
                            || !input.preferences.allow_audio_transcode)
                    {
                        gap_f2b += 1;
                    }
                    if decision.status == PlaybackStatus::Executable
                        && decision.action == PlaybackAction::AudioTranscodeOnly
                        && !input.preferences.allow_remux
                    {
                        gap_f2c += 1;
                    }
                }
            }
        }
    }

    assert_eq!(
        total, 12_960,
        "9 media x 10 clients x 9 backends x 16 prefs"
    );
    assert_eq!(
        (gap_f2a, gap_f2b, gap_f2c),
        (0, 0, 0),
        "04a policy gaps must not be reachable from executable plans"
    );
    if !violations.is_empty() {
        for violation in violations.iter().take(40) {
            println!("VIOLATION {violation}");
        }
    }
    assert!(
        violations.is_empty(),
        "combined matrix invariant violations: {}",
        violations.len()
    );
    let mut outcome_line = String::new();
    for (label, count) in &outcomes {
        outcome_line.push_str(&format!("{label}={count} "));
    }
    println!("SWEEP total={total} outcomes: {outcome_line}");
    println!("POLICY-GAP f2a={gap_f2a} f2b={gap_f2b} f2c={gap_f2c}");
}

// ---------------------------------------------------------------------------
// structural guarantees: pure core, old path untouched, no I/O or tasks
// ---------------------------------------------------------------------------

fn extract_between<'a>(source: &'a str, begin: &str, end: &str) -> &'a str {
    let start = source
        .find(begin)
        .unwrap_or_else(|| panic!("missing marker {begin}"))
        + begin.len();
    let rest = &source[start..];
    let stop = rest
        .find(end)
        .unwrap_or_else(|| panic!("missing marker {end}"));
    &rest[..stop]
}

fn contains_word(text: &str, word: &str) -> bool {
    let bytes = text.as_bytes();
    let mut offset = 0;
    while let Some(found) = text[offset..].find(word) {
        let start = offset + found;
        let end = start + word.len();
        let before_ok =
            start == 0 || !(bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_');
        let after_ok =
            end == bytes.len() || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

const PURE_BEGIN: &str = "// >>> T04/04a pure decision layer begin";
const PURE_END: &str = "// <<< T04/04a pure decision layer end";
const ADAPTER_BEGIN: &str = "// >>> T04/04a bypass adapter begin";
const ADAPTER_END: &str = "// <<< T04/04a bypass adapter end";

#[test]
fn pure_core_has_no_io_clock_task_or_media_row_dependency() {
    let source = include_str!("../src/playback.rs");
    let pure = extract_between(source, PURE_BEGIN, PURE_END);
    let adapter = extract_between(source, ADAPTER_BEGIN, ADAPTER_END);

    assert!(
        pure.contains("pub fn decide_playback(input: &PlaybackDecisionInput) -> PlaybackDecision"),
        "decision signature must take plain facts and return a decision"
    );
    // The pure layer does not depend on the legacy row type.
    assert!(
        !contains_word(pure, "Media"),
        "pure layer must not mention the legacy row type"
    );
    assert!(
        !pure.contains("crate::model"),
        "no row module in the pure layer"
    );
    assert!(
        !pure.contains("crate::jobs"),
        "no job module in the pure layer"
    );
    assert!(
        !pure.contains("crate::service"),
        "no service module in the pure layer"
    );

    // No I/O, process, clock, environment, network, threading, randomness or
    // nondeterministic collections inside the pure layer.
    for forbidden in [
        "std::fs",
        "std::process",
        "std::time",
        "std::env",
        "std::net",
        "std::thread",
        "std::path",
        "std::collections",
        "HashMap",
        "HashSet",
        "Command",
        "tokio",
        "ureq",
        "rusqlite",
        "notify",
        "walkdir",
        "sha2",
        "argon2",
        "spawn",
        "sleep",
        "Instant",
        "SystemTime",
        "rand::",
        "File::",
        "TcpStream",
        "enqueue",
        "spawn_blocking",
    ] {
        assert!(
            !pure.contains(forbidden),
            "pure layer must not contain `{forbidden}`"
        );
    }

    // The bypass adapter may translate the legacy row and call the old pure
    // helpers, but it must not start work or touch routes/jobs either.
    for forbidden in [
        "enqueue",
        "tokio",
        "std::fs",
        "std::process",
        "std::thread",
        "Command",
        "prepare_playback",
        "spawn",
        "sleep",
        "Instant",
        "SystemTime",
        "TcpStream",
        "ureq",
    ] {
        assert!(
            !adapter.contains(forbidden),
            "bypass adapter must not contain `{forbidden}`"
        );
    }
    assert!(adapter.contains("pub fn compare_legacy_playback"));
    assert!(adapter.contains("is_hls"));
    assert!(adapter.contains("direct_play_supported"));
    assert!(adapter.contains("preferred_preset"));
    assert!(adapter.contains("playback_mode"));
}

#[test]
fn old_helpers_and_old_tests_are_preserved() {
    let source = include_str!("../src/playback.rs");
    let old_section = source
        .split(PURE_BEGIN)
        .next()
        .expect("old section before the pure layer");

    // The old path is still the default: no old caller or route is touched,
    // and nothing in the old section calls the new decision layer.
    assert!(!old_section.contains("decide_playback"));
    assert!(!old_section.contains("PlaybackDecision"));
    assert!(!old_section.contains("compare_legacy_playback"));

    // Old public items stay in place.
    for item in [
        "pub const DEFAULT_TRANSCODE_PRESET",
        "pub const REMUX_PRESET",
        "pub const REMUX_PRESET_AAC",
        "pub fn transcode_variant_key",
        "pub fn is_hls",
        "pub fn preferred_preset",
        "pub fn preset_by_name",
        "pub enum PlaybackMode",
        "pub fn playback_mode",
        "pub fn direct_play_supported",
    ] {
        assert!(old_section.contains(item), "missing old item: {item}");
    }
    // Old unit tests stay in place.
    for test in [
        "fn mp4_h264_aac_is_direct",
        "fn mkv_and_unknown_codecs_are_not_direct",
        "fn hls_is_passthrough",
        "fn mkv_h264_aac_is_remuxed",
        "fn remux_transcodes_only_the_audio_when_needed",
        "fn non_h264_or_unknown_needs_a_full_reencode",
        "fn presets_are_typed_and_reject_unknown_names",
        "fn playback_mode_matches_the_api_policy",
    ] {
        assert!(old_section.contains(test), "missing old test: {test}");
    }
}

#[test]
fn old_helper_semantics_are_unchanged() {
    // Baseline assertions duplicated from the old unit tests so a regression
    // is visible from the integration suite too.
    let mp4 = media_row(1, "file:///D:/a.mp4", "a.mp4", Some("h264"), Some("aac"));
    assert!(direct_play_supported(&mp4));
    assert_eq!(preferred_preset(&mp4), "h264_aac");

    let webm = media_row(2, "file:///D:/a.webm", "a.webm", Some("vp9"), Some("opus"));
    assert!(direct_play_supported(&webm));
    assert_eq!(
        playback_mode(Some("vp9"), Some("opus"), "a.webm"),
        PlaybackMode::Direct
    );
    assert_eq!(preferred_preset(&webm), "h264_aac");

    let flv = media_row(3, "file:///D:/a.flv", "a.flv", Some("avc1"), Some("mp3"));
    assert!(!direct_play_supported(&flv));
    assert_eq!(preferred_preset(&flv), "remux_h264");
    assert_eq!(
        playback_mode(Some("avc1"), Some("mp3"), "a.flv"),
        PlaybackMode::Remux
    );

    let mkv_ac3 = media_row(4, "file:///D:/a.mkv", "a.mkv", Some("h264"), Some("ac3"));
    assert_eq!(preferred_preset(&mkv_ac3), "remux_h264_aac");
    assert_eq!(
        playback_mode(Some("h264"), Some("ac3"), "a.mkv"),
        PlaybackMode::Transcode
    );

    assert_eq!(transcode_variant_key("h264_aac", None), "h264_aac");
    assert_eq!(transcode_variant_key("h264_aac", Some(2)), "h264_aac_a2");
    assert_eq!(
        transcode_variant_key("remux_h264", Some(0)),
        "remux_h264_a0"
    );
    for preset in ["h264_aac", "remux_h264", "remux_h264_aac"] {
        assert!(preset_by_name(preset).is_some(), "preset {preset}");
    }
    assert!(preset_by_name("unknown_preset").is_none());

    // Legacy comparison helpers expose the old preset names and the legacy
    // capability profile used for bypass comparison.
    let capabilities = legacy_browser_capabilities();
    assert_eq!(capabilities.hls, Support::Supported);
    assert_eq!(
        capabilities.containers.supports("mkv"),
        Support::Unsupported
    );
    assert_eq!(
        capabilities.video_codecs.supports("h264"),
        Support::Supported
    );
    assert_eq!(
        capabilities.audio_codecs.supports("aac"),
        Support::Supported
    );
    let backends = legacy_browser_backends();
    assert_eq!(backends.remux, BackendState::Available);
    assert_eq!(backends.video_encoders.supports("h264"), Support::Supported);

    let facts = media_facts_from_media(&mp4);
    assert_eq!(facts.container.as_deref(), Some("mp4"));
    assert_eq!(facts.hdr, HdrFormat::Sdr);
    assert_eq!(facts.bit_depth, Some(8));
    assert!(!facts.is_hls);

    // Every legacy-mapped preset resolves through the untouched old resolver.
    for preset in [
        LegacyPreset::H264Aac,
        LegacyPreset::RemuxH264,
        LegacyPreset::RemuxH264Aac,
    ] {
        assert!(preset_by_name(preset.as_preset_name()).is_some());
    }
}

/// Emit the actual S02 + J03 comparison matrix as JSON lines for the evidence
/// record (`cargo test ... matrix_dump_for_evidence -- --nocapture`). The
/// assertions pin the row count and the headline actions; the other tests pin
/// every field.
#[test]
fn matrix_dump_for_evidence() {
    let mut rows: Vec<Value> = Vec::new();

    let old_baseline = |row: &Media| {
        let comparison = compare_legacy_playback(row);
        serde_json::json!({
            "hls": comparison.old_hls,
            "direct_play_supported": comparison.old_direct_play_supported,
            "effective_action": comparison.old_effective_action(),
            "effective_preset": comparison.old_effective_preset(),
            "preferred_preset": comparison.old_preferred_preset,
            "playback_mode": comparison.old_playback_mode_str,
        })
    };

    for (label, row) in s02_rows() {
        let comparison = compare_legacy_playback(&row);
        rows.push(serde_json::json!({
            "matrix": "S02",
            "label": label,
            "legacy_profile": "legacy_browser",
            "old": old_baseline(&row),
            "new": comparison.decision,
        }));
    }
    let hls_row = media_row(
        5,
        "https://example.com/live/index.m3u8?token=x",
        "index.m3u8",
        None,
        None,
    );
    let hls_comparison = compare_legacy_playback(&hls_row);
    rows.push(serde_json::json!({
        "matrix": "S02",
        "label": "hls-m3u8",
        "legacy_profile": "legacy_browser",
        "old": old_baseline(&hls_row),
        "new": hls_comparison.decision,
    }));
    let mkv_ac3 = media_row(6, "file:///D:/d.mkv", "d.mkv", Some("h264"), Some("ac3"));
    rows.push(serde_json::json!({
        "matrix": "S02-extra",
        "label": "mkv-h264-ac3",
        "legacy_profile": "legacy_browser",
        "old": old_baseline(&mkv_ac3),
        "new": compare_legacy_playback(&mkv_ac3).decision,
    }));
    let mp4_ac3 = media_row(7, "file:///D:/e.mp4", "e.mp4", Some("h264"), Some("ac3"));
    rows.push(serde_json::json!({
        "matrix": "S02-extra",
        "label": "mp4-h264-ac3",
        "legacy_profile": "legacy_browser",
        "old": old_baseline(&mp4_ac3),
        "new": compare_legacy_playback(&mp4_ac3).decision,
    }));

    let j03_old = old_baseline(&media_row(
        10,
        "file:///D:/j03.mkv",
        "j03.mkv",
        Some("hevc"),
        Some("aac"),
    ));
    let mut j03_profiles: Vec<(&str, PlaybackDecisionInput)> = Vec::new();
    j03_profiles.push(("full-support", j03_input()));
    let mut only_container = j03_input();
    only_container.client.containers = SupportList::Supported(vec!["mp4".into()]);
    j03_profiles.push(("only-container-missing", only_container));
    let mut missing_audio = j03_input();
    missing_audio.client.audio_codecs = SupportList::Supported(vec!["mp3".into()]);
    j03_profiles.push(("missing-audio", missing_audio));
    let mut missing_video = j03_input();
    missing_video.client.video_codecs = SupportList::Supported(vec!["h264".into()]);
    j03_profiles.push(("missing-video", missing_video));
    let mut low_bandwidth = j03_input();
    low_bandwidth.network.bandwidth_bps = Some(2_000_000);
    j03_profiles.push(("low-bandwidth", low_bandwidth));
    let mut unknown = j03_input();
    unknown.client = ClientPlaybackCapabilities::default();
    j03_profiles.push(("unknown-capability", unknown));

    for (label, input) in &j03_profiles {
        rows.push(serde_json::json!({
            "matrix": "J03",
            "label": label,
            "legacy_profile": "j03",
            "old": j03_old.clone(),
            "new": decide_playback(input),
        }));
    }

    assert_eq!(rows.len(), 13);
    for row in &rows {
        println!("{}", serde_json::to_string(row).expect("matrix json"));
    }
}
