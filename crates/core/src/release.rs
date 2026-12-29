//! Torrent releases offered for a title.

use serde::{Deserialize, Serialize};

use crate::{ReleaseChoiceUpdate, TitleSummary};

/// A torrent release offered for a title.
///
/// Comes from the indexer (Jackett), or from [`demo_releases`] when none is configured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseOption {
    /// BitTorrent info-hash (40 lowercase hex chars) when the indexer gave one.
    /// Otherwise a 40-char key starting with `u`, which the server turns into the
    /// real info-hash when the release is chosen (it downloads the `.torrent`).
    pub infohash: String,
    pub title: String,
    /// "2160p", "1080p", "720p".
    pub quality: String,
    pub size_bytes: u64,
    pub seeders: u32,
    /// Voice-over / translation, e.g. "LostFilm" or "Дубляж".
    pub voice: String,
    /// Audio language, e.g. "Русский".
    pub language: String,
    /// Where the release was found, e.g. "RuTracker".
    pub tracker: String,
    /// Upload date, `YYYY-MM-DD`.
    pub added: String,
    /// Release year of the video.
    pub year: Option<i32>,
    /// Season of a series pack.
    pub season: Option<i32>,
    /// First episode included in this release when stated in the release title.
    #[serde(default)]
    pub episode_start: Option<i32>,
    /// Last episode included in this release (equals `episode_start` for a single episode).
    #[serde(default)]
    pub episode_end: Option<i32>,
    pub hdr: bool,
    pub dolby_vision: bool,
    pub subtitles: bool,
    /// Whether a browser can play it as-is (H.264/AAC); otherwise the server transcodes.
    pub direct_play: bool,
    /// Video codec when known, e.g. "HEVC" or "H.264".
    #[serde(default)]
    pub codec: Option<String>,
    /// Bitrate in kbit/s: as written in the release name, else worked out from
    /// the size and the running time.
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    /// `bitrate_kbps` is an estimate (size ÷ running time, so it includes the sound).
    #[serde(default)]
    pub bitrate_approx: bool,
    /// Display names of participants who manually chose this release for this title/scope.
    #[serde(default)]
    pub picked_by: Vec<String>,
    /// True when this infohash is already downloaded and ready on the server's disk.
    #[serde(default)]
    pub preloaded: bool,
    /// True when this release contains multiple films (a collection/anthology) rather than one film.
    #[serde(default)]
    pub collection: bool,
    /// True when this release is a theater copy (TS / TeleSync / CamRip / Screener / Экранка).
    #[serde(default)]
    pub theater_copy: bool,
}

/// Minimum seeders needed for mobile auto-selection to pick `720p` over `SD`.
pub const MOBILE_720P_MIN_SEEDERS: u32 = 7;

/// Maps raw tracker quality labels into canonical storage buckets (`2160p`, `1080p`, `720p`, `SD`).
pub fn normalize_quality_key(q: &str) -> &'static str {
    let digits: u32 = q.trim().trim_end_matches(['p', 'P']).parse().unwrap_or(0);
    if digits >= 2160 || q.eq_ignore_ascii_case("4k") || q.eq_ignore_ascii_case("uhd") {
        "2160p"
    } else if digits >= 1080 {
        "1080p"
    } else if digits >= 720 {
        "720p"
    } else {
        "SD"
    }
}

/// Average bitrate of a file of `size_bytes` that runs `minutes`, in kbit/s.
pub fn estimate_bitrate_kbps(size_bytes: u64, minutes: f64) -> Option<u32> {
    if size_bytes == 0 || minutes < 1.0 {
        return None;
    }
    let kbps = size_bytes as f64 * 8.0 / 1000.0 / (minutes * 60.0);
    (kbps >= 1.0 && kbps < f64::from(u32::MAX)).then_some(kbps.round() as u32)
}

/// "8.4 Мбит/с", "12 Мбит/с", "640 Кбит/с".
pub fn format_bitrate(kbps: u32) -> String {
    let mbps = f64::from(kbps) / 1000.0;
    if kbps < 1000 {
        format!("{kbps} Кбит/с")
    } else if mbps >= 10.0 {
        format!("{mbps:.0} Мбит/с")
    } else {
        format!("{mbps:.1} Мбит/с")
    }
}

impl ReleaseOption {
    /// Short label for the title page, e.g. "LostFilm · 1080p · RuTracker".
    pub fn label(&self) -> String {
        format!("{} · {} · {}", self.voice, self.quality, self.tracker)
    }

    /// What to remember when the user picks this release.
    pub fn to_choice(&self, title: &TitleSummary, season: i32) -> ReleaseChoiceUpdate {
        self.to_scoped_choice(title, season, 0)
    }

    /// What to remember at a specific `(season, episode)` scope (and normalized quality bucket).
    pub fn to_scoped_choice(&self, title: &TitleSummary, season: i32, episode: i32) -> ReleaseChoiceUpdate {
        ReleaseChoiceUpdate {
            kind: title.kind,
            tmdb_id: title.tmdb_id,
            season,
            episode,
            infohash: self.infohash.clone(),
            title: Some(self.title.clone()),
            quality: Some(self.quality.clone()),
            quality_key: Some(normalize_quality_key(&self.quality).to_owned()),
            voice: Some(self.voice.clone()),
        }
    }
}

impl ReleaseOption {
    /// Whether [`ReleaseOption::infohash`] is a real info-hash, not a placeholder key.
    pub fn has_infohash(&self) -> bool {
        is_infohash(&self.infohash)
    }

    /// Inclusive episode range `(start, end)` when stated in the release name.
    pub fn episode_range(&self) -> Option<(i32, i32)> {
        match (self.episode_start, self.episode_end) {
            (Some(a), Some(b)) if a > 0 && b >= a => Some((a, b)),
            (Some(a), None) if a > 0 => Some((a, a)),
            (None, Some(b)) if b > 0 => Some((1, b)),
            _ => None,
        }
    }

    /// True if this release covers `episode`. Releases without an explicit episode
    /// range (e.g. full season packs like `[S1]`) match any episode.
    pub fn matches_episode(&self, episode: i32) -> bool {
        if episode <= 0 {
            return true;
        }
        match self.episode_range() {
            Some((start, end)) => (start..=end).contains(&episode),
            None => true,
        }
    }

    /// Compact episode label for release rows, e.g. `"1–7 серии"` or `"8 серия"`.
    pub fn episode_tag(&self) -> Option<String> {
        match self.episode_range()? {
            (a, b) if a == b => Some(format!("{a} серия")),
            (a, b) => Some(format!("{a}–{b} серии")),
        }
    }
}

/// 40 lowercase hex characters.
pub fn is_infohash(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// A real info-hash, or the `u…` placeholder key of a release not downloaded yet.
pub fn is_release_key(s: &str) -> bool {
    is_infohash(s)
        || (s.len() == 40
            && s.starts_with('u')
            && s[1..].bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Answer of `GET /api/releases/{kind}/{id}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReleaseList {
    pub releases: Vec<ReleaseOption>,
    /// False when no indexer is configured and the list is demo data.
    pub configured: bool,
}

/// Request of `POST /api/releases/{kind}/{id}/resolve` to pick a release automatically
/// using saved choices (including other users') and the current device's quality rules.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResolveReleaseRequest {
    #[serde(default)]
    pub season: i32,
    #[serde(default)]
    pub episode: i32,
    #[serde(default)]
    pub is_mobile: bool,
}

/// Outcome of automatic release resolution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ResolveReleaseResponse {
    Ready {
        choice: ReleaseChoiceUpdate,
        #[serde(default)]
        from_peer: Option<String>,
    },
    NeedsPicker {
        target_quality: String,
        releases: ReleaseList,
    },
    PreloadQualityMismatch {
        preloaded: ReleaseChoiceUpdate,
        preloaded_quality: String,
        target_quality: String,
        fallback: Box<ResolveReleaseResponse>,
    },
}

/// Sample releases, used when no indexer is configured and for screenshots.
pub fn demo_releases(title: &TitleSummary, season: Option<i32>) -> Vec<ReleaseOption> {
    let original = title.original_title.clone().unwrap_or_else(|| title.title.clone());
    let year = title.year;
    let tv = season.is_some();
    #[allow(clippy::type_complexity)]
    let rows: &[(
        char,
        &str,
        &str,
        f64,
        u32,
        &str,
        &str,
        &str,
        &str,
        i32,
        bool,
        bool,
        bool,
        bool,
    )] = &[
        // hash, quality, rip, GB, seeds, voice, language, tracker, added, season offset, hdr, dv, subs, direct
        (
            'a',
            "1080p",
            "WEB-DL",
            28.4,
            214,
            "LostFilm",
            "Русский",
            "RuTracker",
            "2024-03-08",
            0,
            false,
            false,
            true,
            true,
        ),
        (
            'b',
            "2160p",
            "WEB-DL HDR | HEVC",
            96.1,
            41,
            "Дубляж",
            "Русский",
            "Kinozal",
            "2025-01-19",
            0,
            true,
            false,
            true,
            false,
        ),
        (
            'c',
            "1080p",
            "BDRip | x264",
            21.7,
            87,
            "NewStudio",
            "Русский",
            "RuTor",
            "2023-11-02",
            0,
            false,
            false,
            false,
            true,
        ),
        (
            'd',
            "720p",
            "HDTVRip",
            11.0,
            3,
            "Кубик в Кубе",
            "Русский",
            "NNM-Club",
            "2019-06-14",
            0,
            false,
            false,
            false,
            true,
        ),
        (
            'e',
            "2160p",
            "BDRemux | DV | Atmos",
            214.0,
            2,
            "Оригинал",
            "Английский",
            "RuTracker",
            "2025-06-30",
            0,
            true,
            true,
            true,
            false,
        ),
        (
            'f',
            "1080p",
            "WEB-DL",
            26.9,
            56,
            "LostFilm",
            "Русский",
            "RuTor",
            "2024-02-11",
            0,
            false,
            false,
            false,
            true,
        ),
        (
            'g',
            "2160p",
            "WEB-DL SDR",
            64.3,
            19,
            "Дубляж",
            "Русский",
            "RuTracker",
            "2024-09-21",
            0,
            false,
            false,
            true,
            false,
        ),
        (
            'h',
            "1080p",
            "WEB-DLRip",
            14.2,
            128,
            "Дубляж",
            "Русский",
            "Kinozal",
            "2024-05-05",
            -1,
            false,
            false,
            false,
            true,
        ),
        (
            'i',
            "1080p",
            "WEB-DL",
            23.0,
            9,
            "Ozz",
            "Украинский",
            "Toloka",
            "2023-08-17",
            0,
            false,
            false,
            true,
            true,
        ),
        (
            'j',
            "720p",
            "WEB-DL",
            6.8,
            33,
            "Оригинал",
            "Английский",
            "RuTracker",
            "2022-12-01",
            1,
            false,
            false,
            true,
            true,
        ),
    ];
    rows.iter()
        .map(
            |&(h, q, rip, gb, seeds, voice, lang, tracker, added, ds, hdr, dv, subs, direct)| {
                let s = season.map(|s| (s + ds).max(1));
                let what = match s {
                    Some(s) => format!("S{s:02}"),
                    None => year.map(|y| y.to_string()).unwrap_or_default(),
                };
                let size_bytes = ((if tv { gb } else { gb / 2.6 }) * crate::GIB_BYTES as f64) as u64;
                ReleaseOption {
                    infohash: h.to_string().repeat(40),
                    title: format!("{} / {original} ({what}) {q} {rip} | {voice}", title.title),
                    quality: q.into(),
                    size_bytes,
                    seeders: seeds,
                    voice: voice.into(),
                    language: lang.into(),
                    tracker: tracker.into(),
                    added: added.into(),
                    year,
                    season: s,
                    episode_start: None,
                    episode_end: None,
                    hdr,
                    dolby_vision: dv,
                    subtitles: subs,
                    direct_play: direct,
                    codec: Some(if direct { "H.264" } else { "HEVC" }.into()),
                    // A film runs about 140 minutes, a season about ten 50-minute episodes.
                    bitrate_kbps: estimate_bitrate_kbps(size_bytes, if tv { 500.0 } else { 140.0 }),
                    // A few releases state the bitrate in their name; the rest are estimated.
                    bitrate_approx: !matches!(h, 'b' | 'g'),
                    picked_by: Vec::new(),
                    preloaded: false,
                    collection: false,
                    theater_copy: false,
                }
            },
        )
        .collect()
}

/// Body of `POST /api/play`: start (or resume) playing a release.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayRequest {
    pub kind: crate::MediaKind,
    pub tmdb_id: i64,
    /// 0 for films.
    #[serde(default)]
    pub season: i32,
    /// 0 for films.
    #[serde(default)]
    pub episode: i32,
    /// [`ReleaseOption::infohash`] of the chosen release.
    pub release: String,
    /// Client uses a native player (ExoPlayer / libmpv) that decodes MKV/HEVC/AC3/DTS directly.
    #[serde(default)]
    pub native: bool,
}

/// An audio or subtitle track of the video file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaTrack {
    /// Position among tracks of the same type, from 0.
    pub index: i32,
    /// ISO 639-2 code, e.g. "rus".
    pub language: Option<String>,
    /// Track name from the file, e.g. "LostFilm".
    pub title: Option<String>,
    pub codec: String,
    pub channels: Option<i32>,
    pub default: bool,
}

impl MediaTrack {
    /// "LostFilm · rus · 5.1".
    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(t) = self.title.as_ref().filter(|t| !t.trim().is_empty()) {
            parts.push(t.trim().to_owned());
        }
        if let Some(l) = &self.language {
            parts.push(language_name(l).to_owned());
        }
        match self.channels {
            Some(6) => parts.push("5.1".into()),
            Some(8) => parts.push("7.1".into()),
            _ => {}
        }
        if parts.is_empty() {
            format!("Дорожка {}", self.index + 1)
        } else {
            parts.join(" · ")
        }
    }
}

/// "rus" → "Русский"; unknown codes are shown as they are.
pub fn language_name(code: &str) -> &str {
    match code {
        "rus" | "ru" => "Русский",
        "eng" | "en" => "Английский",
        "ukr" | "uk" => "Украинский",
        "jpn" | "ja" => "Японский",
        "ger" | "deu" | "de" => "Немецкий",
        "fre" | "fra" | "fr" => "Французский",
        "spa" | "es" => "Испанский",
        "ita" | "it" => "Итальянский",
        "kor" | "ko" => "Корейский",
        "chi" | "zho" | "zh" => "Китайский",
        other => other,
    }
}

/// Answer of `POST /api/play`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayInfo {
    pub infohash: String,
    pub file_index: i32,
    pub file_name: String,
    /// Stream path, e.g. `/api/stream/<token>`. Add `?audio=N&start=S` to get a
    /// version the browser can play (re-encoded on the fly) from second `S`.
    pub stream: String,
    /// Whether the browser plays the file as it is (no `audio`/`start` needed).
    pub direct: bool,
    /// Seconds, when known.
    pub duration: Option<f64>,
    pub audio: Vec<MediaTrack>,
    pub subtitles: Vec<MediaTrack>,
    /// Remembered or preferred tracks.
    pub audio_track: Option<i32>,
    pub subtitle_track: Option<i32>,
    /// Where to resume, seconds.
    pub start_at: i32,
    #[serde(default)]
    pub playback_started_at_ms: Option<i64>,
    /// The episode after this one, `(season, episode)`.
    pub next: Option<(i32, i32)>,
    /// Played from the server's disk (downloaded in advance).
    pub preloaded: bool,
    /// Client requested native direct playback (MKV/HEVC/AC3/DTS without server transcoding).
    #[serde(default)]
    pub native: bool,
    /// True when the server can copy the video track as-is (remuxing container/audio only)
    /// without re-encoding video frames.
    #[serde(default)]
    pub copy_video: bool,
    /// Actual start timestamp (seconds) of a pre-transcoded ready segment when `-noaccurate_seek`
    /// snapped backward to an earlier keyframe, if known.
    #[serde(default)]
    pub stream_start_at: Option<f64>,
    /// Detected or community-sourced intro / recap / credits segments for this video.
    #[serde(default)]
    pub segments: Vec<MediaSegment>,
}

/// Kind of skippable or cue-bearing segment within an episode or film.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentKind {
    Intro,
    Recap,
    Outro,
    PostCredits,
}

impl SegmentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SegmentKind::Intro => "intro",
            SegmentKind::Recap => "recap",
            SegmentKind::Outro => "outro",
            SegmentKind::PostCredits => "post_credits",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "intro" => Some(SegmentKind::Intro),
            "recap" => Some(SegmentKind::Recap),
            "outro" => Some(SegmentKind::Outro),
            "post_credits" => Some(SegmentKind::PostCredits),
            _ => None,
        }
    }

    pub fn skip_label(self) -> &'static str {
        match self {
            SegmentKind::Intro => "Пропустить заставку",
            SegmentKind::Recap => "Пропустить повтор",
            SegmentKind::Outro => "Пропустить титры",
            SegmentKind::PostCredits => "К сцене после титров",
        }
    }
}

/// Origin of a [`MediaSegment`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SegmentSource {
    LocalAnalysis,
    Chapters,
    IntroDb,
    AniSkip,
}

impl SegmentSource {
    pub fn as_str(self) -> &'static str {
        match self {
            SegmentSource::LocalAnalysis => "local_analysis",
            SegmentSource::Chapters => "chapters",
            SegmentSource::IntroDb => "intro_db",
            SegmentSource::AniSkip => "ani_skip",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "local_analysis" => Some(SegmentSource::LocalAnalysis),
            "chapters" => Some(SegmentSource::Chapters),
            "intro_db" => Some(SegmentSource::IntroDb),
            "ani_skip" => Some(SegmentSource::AniSkip),
            _ => None,
        }
    }
}

/// Time interval (seconds) inside a video that can be skipped or used to trigger "Next episode".
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MediaSegment {
    pub kind: SegmentKind,
    pub start_sec: f64,
    pub end_sec: f64,
    pub source: SegmentSource,
    /// Confidence in `0.0..=1.0`.
    #[serde(default)]
    pub confidence: f32,
}

/// Fraction of total episode duration from the end used to trigger "Next episode"
/// when no credits segment (`Outro`) is known (3%).
pub const NEXT_PROMPT_END_RATIO: f64 = 0.03;
/// Minimum lead time from the end of short videos when using [`NEXT_PROMPT_END_RATIO`].
pub const NEXT_PROMPT_MIN_SEC: f64 = 5.0;
/// Seconds before a known credits (`Outro`) start when "Next episode" banner appears.
pub const NEXT_CREDITS_LEAD_SEC: f64 = 5.0;
/// Seconds before a known credits (`Outro`) start when background preparation of the next episode begins.
pub const NEXT_PREFETCH_CREDITS_LEAD_SEC: f64 = 60.0;
/// Fallback lead time (3.5 minutes) before the end of an episode when no credits (`Outro`) timestamp is known.
pub const NEXT_PREFETCH_FALLBACK_LEAD_SEC: f64 = 210.0;

/// Playback timestamp (seconds) from which the "Next episode" prompt should appear.
/// Uses the known credits start (`Outro`) with a brief lead time, or falls back to
/// [`NEXT_PROMPT_END_RATIO`] of total duration when credits timestamps are unavailable.
pub fn next_prompt_start(duration: f64, segments: &[MediaSegment]) -> Option<f64> {
    if !duration.is_finite() || duration <= 12.0 {
        return None;
    }
    if let Some(outro) = segments.iter().find(|s| {
        s.kind == SegmentKind::Outro
            && s.start_sec.is_finite()
            && s.start_sec > duration * 0.45
            && s.start_sec < duration - 2.0
    }) {
        let start = (outro.start_sec - NEXT_CREDITS_LEAD_SEC).clamp(duration * 0.50, duration - NEXT_PROMPT_MIN_SEC);
        return Some(start);
    }
    let lead = (duration * NEXT_PROMPT_END_RATIO)
        .max(NEXT_PROMPT_MIN_SEC)
        .min(duration * 0.25);
    Some((duration - lead).max(duration * 0.50))
}

/// Playback timestamp (seconds) from which background preparation of the next episode should begin.
/// Starts [`NEXT_PREFETCH_CREDITS_LEAD_SEC`] (60s) before `Outro` when credits are known, or
/// [`NEXT_PREFETCH_FALLBACK_LEAD_SEC`] (3.5 min) before the end of the episode otherwise.
pub fn next_prefetch_start(duration: f64, segments: &[MediaSegment]) -> Option<f64> {
    if !duration.is_finite() || duration <= 20.0 {
        return None;
    }
    if let Some(outro) = segments.iter().find(|s| {
        s.kind == SegmentKind::Outro
            && s.start_sec.is_finite()
            && s.start_sec > duration * 0.45
            && s.start_sec < duration - 2.0
    }) {
        let start =
            (outro.start_sec - NEXT_PREFETCH_CREDITS_LEAD_SEC).clamp(duration * 0.40, duration - NEXT_PROMPT_MIN_SEC);
        return Some(start);
    }
    let lead = NEXT_PREFETCH_FALLBACK_LEAD_SEC
        .min(duration * 0.30)
        .max(NEXT_PROMPT_MIN_SEC);
    Some((duration - lead).max(duration * 0.45))
}

/// Returns the intro/recap (or skippable outro) segment currently active at playback position `pos`.
pub fn active_skip_segment(
    pos: f64,
    duration: f64,
    segments: &[MediaSegment],
    has_next_episode: bool,
) -> Option<&MediaSegment> {
    if !pos.is_finite() || duration <= 0.0 {
        return None;
    }
    // Prioritize Intro / Recap while playback is within them (allowing 1s pre-cue).
    for kind in [SegmentKind::Intro, SegmentKind::Recap] {
        if let Some(seg) = segments.iter().find(|s| s.kind == kind) {
            if seg.end_sec > seg.start_sec + 3.0
                && seg.start_sec < duration - 5.0
                && pos >= (seg.start_sec - 1.0).max(0.0)
                && pos < (seg.end_sec - 1.5).min(duration)
            {
                return Some(seg);
            }
        }
    }
    // Offer "Пропустить титры" only when skipping leads somewhere useful inside the current file
    // (post-credits scene exists / outro ends well before EOF) or when there is no next episode.
    if let Some(outro) = segments.iter().find(|s| s.kind == SegmentKind::Outro) {
        let has_post_credits = segments
            .iter()
            .any(|s| s.kind == SegmentKind::PostCredits && s.start_sec >= outro.end_sec - 2.0)
            || outro.end_sec + 12.0 < duration;
        let show_skip = !has_next_episode || has_post_credits;
        if show_skip
            && outro.end_sec > outro.start_sec + 3.0
            && pos >= (outro.start_sec - 1.0).max(0.0)
            && pos < (outro.end_sec - 1.5).min(duration)
        {
            return Some(outro);
        }
    }
    None
}

/// Body of `POST /api/play/probe`: retries probing an active stream when
/// metadata was not yet ready at playback start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlayProbeRequest {
    pub kind: crate::MediaKind,
    pub tmdb_id: i64,
    /// Stream path or full URL (`/api/stream/<token>`).
    pub stream: String,
    #[serde(default)]
    pub native: bool,
}

/// Answer of `POST /api/play/probe`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PlayProbe {
    /// Updated stream path when probing discovered e.g. copyable H.264 video.
    pub stream: Option<String>,
    pub direct: bool,
    pub duration: Option<f64>,
    pub audio: Vec<MediaTrack>,
    pub subtitles: Vec<MediaTrack>,
    pub audio_track: Option<i32>,
    pub subtitle_track: Option<i32>,
}

/// Exact source timestamp metadata for a transcoded stream start (`GET /api/stream/{token}/meta`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamStartMeta {
    pub requested_start_sec: u64,
    pub actual_start_sec: f64,
    #[serde(default)]
    pub shared: bool,
}

impl PlayInfo {
    /// Whether the client can play the file as it is with this audio track.
    pub fn plays_directly(&self, audio: Option<i32>) -> bool {
        if self.native {
            return true;
        }
        let default_audio = match audio {
            None => true,
            Some(a) => {
                self.audio.len() <= 1
                    || self.audio.iter().any(|t| t.index == a && t.default)
                    || (!self.audio.iter().any(|t| t.default) && self.audio.first().is_some_and(|t| t.index == a))
            }
        };
        self.direct && default_audio
    }

    /// Re-encoded stream with this audio track, starting at second `start`.
    pub fn transcoded_url(&self, audio: Option<i32>, start: f64) -> String {
        self.shared_transcoded_url(audio, start, None)
    }

    /// Re-encoded stream optionally bound to a shared Watch Party room buffer (`room_id`).
    pub fn shared_transcoded_url(&self, audio: Option<i32>, start: f64, room_id: Option<&str>) -> String {
        self.shared_transcoded_url_with_client(audio, start, room_id, None)
    }

    /// Re-encoded stream bound to a shared Watch Party room buffer and optional `client_id`
    /// so the server can deduplicate stale connections from the same browser tab.
    pub fn shared_transcoded_url_with_client(
        &self,
        audio: Option<i32>,
        start: f64,
        room_id: Option<&str>,
        client_id: Option<&str>,
    ) -> String {
        let start_int = start.max(0.0).floor() as i64;
        let a = audio.unwrap_or(0);
        match room_id.filter(|r| !r.is_empty()) {
            Some(room) => match client_id.filter(|c| !c.is_empty()) {
                Some(cid) => format!("{}?audio={a}&start={start_int}&room={room}&cid={cid}", self.stream),
                None => format!("{}?audio={a}&start={start_int}&room={room}", self.stream),
            },
            None => format!("{}?audio={a}&start={start_int}", self.stream),
        }
    }

    /// Endpoint returning the exact source keyframe timestamp (`actual_start_sec`) of a transcoded stream.
    pub fn transcoded_meta_url(&self, audio: Option<i32>, start: f64, room_id: Option<&str>) -> String {
        self.transcoded_meta_url_with_client(audio, start, room_id, None)
    }

    /// Endpoint returning the exact source keyframe timestamp (`actual_start_sec`) for a client's stream.
    pub fn transcoded_meta_url_with_client(
        &self,
        audio: Option<i32>,
        start: f64,
        room_id: Option<&str>,
        client_id: Option<&str>,
    ) -> String {
        let start_int = start.max(0.0).floor() as i64;
        let a = audio.unwrap_or(0);
        match room_id.filter(|r| !r.is_empty()) {
            Some(room) => match client_id.filter(|c| !c.is_empty()) {
                Some(cid) => format!("{}/meta?audio={a}&start={start_int}&room={room}&cid={cid}", self.stream),
                None => format!("{}/meta?audio={a}&start={start_int}&room={room}", self.stream),
            },
            None => format!("{}/meta?audio={a}&start={start_int}", self.stream),
        }
    }

    /// Segmented fMP4 HLS JSON manifest URL for shared Watch Party playback (MSE browsers & desktop WebView).
    pub fn shared_hls_manifest_url(
        &self,
        audio: Option<i32>,
        start: f64,
        room_id: &str,
        client_id: Option<&str>,
    ) -> String {
        let start_int = start.max(0.0).floor() as i64;
        let a = audio.unwrap_or(0);
        match client_id.filter(|c| !c.is_empty()) {
            Some(cid) => format!(
                "{}/hls/manifest.json?audio={a}&start={start_int}&room={room_id}&cid={cid}",
                self.stream
            ),
            None => format!(
                "{}/hls/manifest.json?audio={a}&start={start_int}&room={room_id}",
                self.stream
            ),
        }
    }

    /// Standard HLS v7 fMP4 playlist URL (`.m3u8`) for Safari / iOS native fallback.
    pub fn shared_hls_playlist_url(
        &self,
        audio: Option<i32>,
        start: f64,
        room_id: &str,
        client_id: Option<&str>,
    ) -> String {
        let start_int = start.max(0.0).floor() as i64;
        let a = audio.unwrap_or(0);
        match client_id.filter(|c| !c.is_empty()) {
            Some(cid) => format!(
                "{}/hls/playlist.m3u8?audio={a}&start={start_int}&room={room_id}&cid={cid}",
                self.stream
            ),
            None => format!(
                "{}/hls/playlist.m3u8?audio={a}&start={start_int}&room={room_id}",
                self.stream
            ),
        }
    }

    /// WebVTT URL of a subtitle track; `start` must match the video's (0 when direct).
    pub fn subtitle_url(&self, index: i32, start: f64) -> String {
        let start = start.max(0.0).floor() as i64;
        if start > 0 {
            format!("{}/sub/{index}.vtt?start={start}", self.stream)
        } else {
            format!("{}/sub/{index}.vtt", self.stream)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: i32, default: bool) -> MediaTrack {
        MediaTrack {
            index,
            language: None,
            title: None,
            codec: "aac".into(),
            channels: None,
            default,
        }
    }

    #[test]
    fn play_urls() {
        let mut info = PlayInfo {
            infohash: "a".repeat(40),
            file_index: 1,
            file_name: "f.mp4".into(),
            stream: "/api/stream/T".into(),
            direct: true,
            duration: Some(100.0),
            audio: vec![track(0, true), track(1, false)],
            subtitles: vec![],
            audio_track: Some(0),
            subtitle_track: None,
            start_at: 0,
            playback_started_at_ms: None,
            next: None,
            preloaded: false,
            native: false,
            copy_video: false,
            stream_start_at: None,
            segments: Vec::new(),
        };
        assert!(info.plays_directly(Some(0)));
        assert!(!info.plays_directly(Some(1)), "another dub needs re-encoding");
        assert_eq!(info.transcoded_url(Some(1), 61.7), "/api/stream/T?audio=1&start=61");
        assert_eq!(info.subtitle_url(2, 61.7), "/api/stream/T/sub/2.vtt?start=61");
        assert_eq!(info.subtitle_url(2, 0.0), "/api/stream/T/sub/2.vtt");
        info.direct = false;
        assert!(!info.plays_directly(None));
        info.native = true;
        assert!(info.plays_directly(Some(1)), "native players switch tracks directly");
        assert!(is_release_key(&format!("u{}", "0".repeat(39))));
        assert!(!is_release_key("x"));
    }

    #[test]
    fn release_episode_matching_and_tags() {
        let mut r = ReleaseOption {
            infohash: "a".repeat(40),
            title: "Аутсорс S1E1-7 of 8".into(),
            quality: "1080p".into(),
            size_bytes: 1_000,
            seeders: 10,
            voice: "Русский".into(),
            language: "Русский".into(),
            tracker: "RuTracker".into(),
            added: "2025-02-01".into(),
            year: Some(2025),
            season: Some(1),
            episode_start: None,
            episode_end: None,
            hdr: false,
            dolby_vision: false,
            subtitles: false,
            direct_play: true,
            codec: Some("H.264".into()),
            bitrate_kbps: None,
            bitrate_approx: false,
            picked_by: Vec::new(),
            preloaded: false,
            collection: false,
            theater_copy: false,
        };
        assert!(r.matches_episode(8));
        assert_eq!(r.episode_tag(), None);

        r.episode_start = Some(1);
        r.episode_end = Some(7);
        assert!(r.matches_episode(1));
        assert!(r.matches_episode(7));
        assert!(!r.matches_episode(8));
        assert_eq!(r.episode_tag().as_deref(), Some("1–7 серии"));

        r.episode_start = Some(8);
        r.episode_end = Some(8);
        assert!(!r.matches_episode(7));
        assert!(r.matches_episode(8));
        assert_eq!(r.episode_tag().as_deref(), Some("8 серия"));
    }

    #[test]
    fn next_prompt_and_skip_segments() {
        // Without segments: proportional 3% fallback scales with episode duration.
        assert_eq!(next_prompt_start(360.0, &[]), Some(360.0 - 10.8));
        assert_eq!(next_prompt_start(3500.0, &[]), Some(3500.0 - 105.0));
        // Short 60s clip clamps to at least 5s lead time.
        assert_eq!(next_prompt_start(60.0, &[]), Some(55.0));

        // With Outro segment: triggers NEXT_CREDITS_LEAD_SEC before outro start.
        let segs = vec![
            MediaSegment {
                kind: SegmentKind::Intro,
                start_sec: 15.0,
                end_sec: 75.0,
                source: SegmentSource::LocalAnalysis,
                confidence: 0.9,
            },
            MediaSegment {
                kind: SegmentKind::Outro,
                start_sec: 3428.0,
                end_sec: 3510.0,
                source: SegmentSource::LocalAnalysis,
                confidence: 0.9,
            },
        ];
        assert_eq!(next_prompt_start(3510.0, &segs), Some(3423.0));
        assert_eq!(
            active_skip_segment(20.0, 3510.0, &segs, true).map(|s| s.kind),
            Some(SegmentKind::Intro)
        );
        // After intro ends, no skip button; during credits with next episode & no post-credits, Next card suffices.
        assert_eq!(active_skip_segment(80.0, 3510.0, &segs, true), None);
        assert_eq!(active_skip_segment(3440.0, 3510.0, &segs, true), None);
        // Without next episode (finale / movie), credits skip button appears.
        assert_eq!(
            active_skip_segment(3440.0, 3510.0, &segs, false).map(|s| s.kind),
            Some(SegmentKind::Outro)
        );
    }
}

#[cfg(test)]
mod bitrate_tests {
    use super::*;

    #[test]
    fn estimates_and_formats() {
        // 10 GB in two hours is about 11.1 Мбит/с.
        assert_eq!(estimate_bitrate_kbps(10_000_000_000, 120.0), Some(11_111));
        assert_eq!(estimate_bitrate_kbps(0, 120.0), None);
        assert_eq!(estimate_bitrate_kbps(1_000_000, 0.0), None);
        assert_eq!(format_bitrate(11_111), "11 Мбит/с");
        assert_eq!(format_bitrate(8_400), "8.4 Мбит/с");
        assert_eq!(format_bitrate(640), "640 Кбит/с");
    }
}
