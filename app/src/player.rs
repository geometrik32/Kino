//! Drives the `<video>` of [`PlayerView`]: starts playback on the server,
//! seeks, switches tracks, saves the position, moves to the next episode and
//! keeps multiple devices of the same account synchronized in real time.

use dioxus::prelude::*;
use kino_core::{
    episode_code, next_prefetch_start, normalize_quality_key, EpisodeRating, MediaKind, MediaSegment, MediaTrack,
    PlayInfo, PlayProbeRequest, PlayRequest, PreloadItem, PreloadPhase, PreloadRequest, PreloadState, ProgressUpdate,
    ReleaseChoiceUpdate, ReleaseRef, ResolveReleaseRequest, ResolveReleaseResponse, RewatchMode, StreamPhase,
    SyncClientMsg, SyncEventKind, SyncJoinRequest, SyncLeaveRequest, SyncServerMsg, SyncState, TracksUpdate,
};
use kino_ui::{
    DiskReadyPrompt, PlayerEpisode, PlayerMenu, PlayerState, PlayerView, ReleaseOption, VideoScale, WindowChrome,
};

use crate::{
    api, native, platform,
    platform::video::{video, PlayOutcome, VideoErrorKind},
    sync, telegram,
};

/// Keep paused transcoded streams alive up to 8 minutes before forcing a clean reload.
const TRANSCODE_PAUSE_RELOAD_MS: i64 = 480_000;
/// Reload transcoded/shared streams after 1 minute in background so Play resumes cleanly.
const TRANSCODE_BACKGROUND_RELOAD_MS: i64 = 60_000;
/// Ignore spurious OS/WebView `pause` events fired right after Play while playback starts.
const EXTERNAL_PAUSE_GRACE_MS: i64 = 2_500;
/// Ignore spurious OS/WebView `play` events fired while hidden or right after returning from background.
const EXTERNAL_PLAY_BG_GRACE_MS: i64 = 5_000;
/// Number of quick retries for transient early native open errors before falling back to the server stream.
const MAX_NATIVE_EARLY_RETRIES: u32 = 2;

/// What to play.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayStart {
    pub kind: MediaKind,
    pub tmdb_id: i64,
    pub title: String,
    pub poster: Option<String>,
    pub season: i32,
    pub episode: i32,
    /// Remembered releases per season (for the next season).
    pub choices: Vec<ReleaseChoiceUpdate>,
    /// Release of this season.
    pub release: ReleaseChoiceUpdate,
    /// True when the user explicitly tapped a specific episode instead of Resume.
    pub explicit_episode: bool,
    /// True when the user explicitly picked a release in `ReleasePicker`.
    pub explicit_release: bool,
    /// Remembered picture scaling mode for this title from the server DB.
    pub video_scale: Option<VideoScale>,
    /// Episode filter active while rewatching favorites (`All` normally).
    pub rewatch_mode: RewatchMode,
    /// User's manual 1–5 rating for a movie (`None` when unrated or TV).
    pub my_rating: Option<i16>,
    /// User's manual 1–5 ratings per episode (used by `RewatchMode::Only5` / `FourPlus`).
    pub episode_ratings: Vec<EpisodeRating>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PartyStart {
    pub request: kino_core::WatchPartyJoin,
    pub response: kino_core::SyncJoinResponse,
}

fn next_target_episode(
    cur_season: i32,
    cur_ep: i32,
    server_next: Option<(i32, i32)>,
    mode: RewatchMode,
    ratings: &[EpisodeRating],
) -> Option<(i32, i32)> {
    if mode == RewatchMode::All {
        return server_next;
    }
    let mut matching: Vec<(i32, i32)> = ratings
        .iter()
        .filter(|e| e.season > 0 && mode.matches(Some(e.rating)) && (e.season, e.episode) > (cur_season, cur_ep))
        .map(|e| (e.season, e.episode))
        .collect();
    matching.sort_unstable();
    matching.into_iter().next()
}

/// How long a background-prepared stream for the next episode stays warm in TorrServer.
const PREFETCH_TORR_TTL_MS: i64 = 240_000;
/// Refresh background-prepared live streams if older than this when reaching the prefetch window again.
const PREFETCH_REFRESH_MS: i64 = 180_000;
/// Wait until the current HTML `<video>` has at least this many seconds buffered ahead (unless near the very end).
const PREFETCH_MIN_BUFFER_SEC: f64 = 5.0;
const PREFETCH_FORCE_REMAINING_SEC: f64 = 25.0;

#[derive(Debug, Clone, PartialEq)]
enum NextPrefetchStatus {
    InFlight,
    Ready { info: Box<PlayInfo>, prepared_at_ms: i64 },
    NeedsPicker,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
struct NextPrefetch {
    gen: u32,
    from_season: i32,
    from_episode: i32,
    from_infohash: String,
    next_season: i32,
    next_episode: i32,
    resolved_choice: Option<ReleaseChoiceUpdate>,
    status: NextPrefetchStatus,
}

impl NextPrefetch {
    fn matches_source(&self, season: i32, episode: i32, infohash: &str, ns: i32, ne: i32) -> bool {
        self.from_season == season
            && self.from_episode == episode
            && self.from_infohash.eq_ignore_ascii_case(infohash)
            && self.next_season == ns
            && self.next_episode == ne
    }

    fn matches_play(&self, season: i32, episode: i32, infohash: &str) -> bool {
        self.next_season == season
            && self.next_episode == episode
            && self
                .resolved_choice
                .as_ref()
                .is_some_and(|c| c.infohash.eq_ignore_ascii_case(infohash))
    }
}

fn resolve_response_to_choice(res: ResolveReleaseResponse) -> Option<ReleaseChoiceUpdate> {
    match res {
        ResolveReleaseResponse::Ready { choice, .. } => Some(choice),
        ResolveReleaseResponse::PreloadQualityMismatch {
            preloaded, fallback, ..
        } => match *fallback {
            ResolveReleaseResponse::Ready { choice, .. } => Some(choice),
            _ => Some(preloaded),
        },
        ResolveReleaseResponse::NeedsPicker { .. } => None,
    }
}

fn upsert_choice(choices: &mut Vec<ReleaseChoiceUpdate>, choice: ReleaseChoiceUpdate) {
    choices
        .retain(|c| !(c.season == choice.season && c.episode == choice.episode && c.quality_key == choice.quality_key));
    choices.insert(0, choice);
}

fn prefetch_is_fresh(info: &PlayInfo, prepared_at_ms: i64, now_ms: i64, ttl_ms: i64) -> bool {
    info.preloaded || now_ms.saturating_sub(prepared_at_ms) <= ttl_ms
}

fn can_prefetch_next(pos: f64, dur: f64, buffered_ahead: Option<f64>, segments: &[MediaSegment]) -> bool {
    if !pos.is_finite() || !dur.is_finite() || dur <= 20.0 || pos < 5.0 {
        return false;
    }
    let Some(prefetch_at) = next_prefetch_start(dur, segments) else {
        return false;
    };
    let remaining = dur - pos;
    if pos < prefetch_at || remaining > 420.0 {
        return false;
    }
    match buffered_ahead {
        Some(buf) if remaining > PREFETCH_FORCE_REMAINING_SEC => {
            buf >= PREFETCH_MIN_BUFFER_SEC || pos + buf >= dur - 2.0
        }
        _ => true,
    }
}

fn needs_prefetch_refresh(
    existing: Option<&NextPrefetch>,
    season: i32,
    ep: i32,
    infohash: &str,
    ns: i32,
    ne: i32,
    now_ms: i64,
) -> bool {
    let Some(p) = existing.filter(|p| p.matches_source(season, ep, infohash, ns, ne)) else {
        return true;
    };
    match &p.status {
        NextPrefetchStatus::InFlight | NextPrefetchStatus::NeedsPicker | NextPrefetchStatus::Failed => false,
        NextPrefetchStatus::Ready { info, prepared_at_ms } => {
            !prefetch_is_fresh(info, *prepared_at_ms, now_ms, PREFETCH_REFRESH_MS)
        }
    }
}

fn best_per_quality(
    list: &[ReleaseOption],
    choices: &[ReleaseChoiceUpdate],
    active: &ReleaseChoiceUpdate,
    kind: MediaKind,
    season: i32,
    episode: i32,
    preloads: &[PreloadItem],
) -> Vec<ReleaseOption> {
    let mut out = Vec::<ReleaseOption>::new();
    let active_q = active.quality.as_deref().map(normalize_quality_key);
    let active_voice = active.voice.as_deref().unwrap_or("");
    let is_ready = |hash: &str, r_preloaded: bool| {
        r_preloaded
            || preloads
                .iter()
                .any(|p| p.infohash.eq_ignore_ascii_case(hash) && p.is_ready_for(kind, season, episode))
    };
    let is_downloading = |hash: &str| {
        preloads.iter().any(|p| {
            p.infohash.eq_ignore_ascii_case(hash)
                && if kind == MediaKind::Tv && season > 0 && episode > 0 && !p.whole_torrent {
                    p.episode_for(season, episode)
                        .is_some_and(|e| matches!(e.state, PreloadState::Queued | PreloadState::Downloading))
                } else {
                    matches!(p.state, PreloadState::Queued | PreloadState::Downloading)
                }
        })
    };
    let push_unique = |out: &mut Vec<ReleaseOption>, mut item: ReleaseOption| {
        if out.iter().any(|x| x.infohash.eq_ignore_ascii_case(&item.infohash)) {
            return;
        }
        if is_ready(&item.infohash, item.preloaded) {
            item.preloaded = true;
        }
        out.push(item);
    };

    for bucket in ["2160p", "1080p", "720p", "SD"] {
        let user_hash = choices
            .iter()
            .filter(|c| {
                c.quality_key
                    .as_deref()
                    .or(c.quality.as_deref())
                    .map(normalize_quality_key)
                    == Some(bucket)
            })
            .find(|c| c.season == season)
            .or_else(|| {
                choices.iter().find(|c| {
                    c.season == 0
                        && c.quality_key
                            .as_deref()
                            .or(c.quality.as_deref())
                            .map(normalize_quality_key)
                            == Some(bucket)
                })
            })
            .map(|c| c.infohash.as_str());

        let primary = if active_q == Some(bucket) {
            list.iter().find(|r| r.infohash.eq_ignore_ascii_case(&active.infohash))
        } else {
            None
        }
        .or_else(|| {
            list.iter()
                .filter(|r| normalize_quality_key(&r.quality) == bucket)
                .max_by_key(|r| {
                    let is_user = user_hash.is_some_and(|h| h.eq_ignore_ascii_case(&r.infohash));
                    let peer_picks = r.picked_by.len();
                    let same_voice = !active_voice.is_empty() && r.voice.eq_ignore_ascii_case(active_voice);
                    (
                        is_ready(&r.infohash, r.preloaded),
                        is_downloading(&r.infohash),
                        is_user,
                        peer_picks,
                        same_voice,
                        r.seeders,
                        r.size_bytes,
                    )
                })
        });

        if let Some(rep) = primary {
            push_unique(&mut out, rep.clone());
        }

        let mut extras: Vec<&ReleaseOption> = list
            .iter()
            .filter(|r| {
                normalize_quality_key(&r.quality) == bucket
                    && (is_ready(&r.infohash, r.preloaded) || is_downloading(&r.infohash))
                    && !out.iter().any(|x| x.infohash.eq_ignore_ascii_case(&r.infohash))
            })
            .collect();
        extras.sort_by_key(|r| {
            let same_voice = !active_voice.is_empty() && r.voice.eq_ignore_ascii_case(active_voice);
            std::cmp::Reverse((
                is_ready(&r.infohash, r.preloaded),
                is_downloading(&r.infohash),
                same_voice,
                r.seeders,
                r.size_bytes,
            ))
        });
        for r in extras {
            push_unique(&mut out, r.clone());
        }
    }

    // Also keep any active/ready preloads whose hash is not present in the release list
    // (for example, after upstream search omissions) so their status and switch/cancel controls remain reachable.
    for p in preloads {
        if p.state == PreloadState::Deleted || out.iter().any(|x| x.infohash.eq_ignore_ascii_case(&p.infohash)) {
            continue;
        }
        let bucket = p.quality_short().unwrap_or("1080p");
        let stub = ReleaseOption {
            infohash: p.infohash.clone(),
            title: p
                .title
                .as_deref()
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .unwrap_or("Загрузка")
                .to_owned(),
            quality: bucket.to_owned(),
            size_bytes: u64::try_from(p.size_bytes.unwrap_or(0)).unwrap_or(0),
            seeders: 0,
            voice: p.voice.clone().unwrap_or_default(),
            language: String::new(),
            tracker: String::new(),
            added: String::new(),
            year: None,
            season: (p.season > 0).then_some(p.season),
            episode_start: None,
            episode_end: None,
            hdr: false,
            dolby_vision: false,
            subtitles: false,
            direct_play: false,
            codec: None,
            bitrate_kbps: None,
            bitrate_approx: false,
            picked_by: Vec::new(),
            preloaded: p.is_ready_for(kind, season, episode),
            collection: false,
            theater_copy: false,
        };
        let insert_at = out
            .iter()
            .rposition(|r| normalize_quality_key(&r.quality) == bucket)
            .map_or(out.len(), |i| i + 1);
        out.insert(insert_at, stub);
    }

    out
}

/// How often the position is saved while playing, seconds of video.
const SAVE_EVERY: f64 = 10.0;

/// Single-frame step duration (24 fps cinema standard) for keyboard frame stepping.
const FRAME_STEP_SEC: f64 = 1.0 / 24.0;

fn frame_step_target(current_pos: f64, duration: Option<f64>, forward: bool) -> f64 {
    let delta = if forward { FRAME_STEP_SEC } else { -FRAME_STEP_SEC };
    let next = (current_pos + delta).max(0.0);
    match duration {
        Some(d) if d.is_finite() && d > 0.0 => next.min((d - 0.05).max(0.0)),
        _ => next,
    }
}

/// How often the player sends a sync heartbeat & checks drift, milliseconds.
const SYNC_TICK_MS: u32 = 2_000;
const SYNC_MAX_MISSED_PONGS: u32 = 10;

/// How long the controls stay on screen during playback after user activity, milliseconds.
const CONTROLS_MS: u32 = 3_500;

const SCALE_STORAGE_KEY: &str = "kino.player.scale";
const MAX_SAVED_SCALES: usize = 200;

fn scale_title_key(kind: MediaKind, tmdb_id: i64) -> String {
    format!("{}:{tmdb_id}", kind.as_str())
}

fn scale_code(scale: VideoScale) -> u8 {
    match scale {
        VideoScale::FitWidth => 1,
        VideoScale::FitHeight => 2,
    }
}

fn scale_from_code(code: u8) -> VideoScale {
    if code == 2 {
        VideoScale::FitHeight
    } else {
        VideoScale::FitWidth
    }
}

/// Only treat HTML5 `stalled` as buffering when `<video>` actually lacks buffered frames to play.
fn should_show_stalled_overlay(paused: bool, ready_state: u16, buffered_ahead: Option<f64>) -> bool {
    !paused && ready_state < 3 && buffered_ahead.is_none_or(|b| b <= 0.5)
}

/// Only poll/display TorrServer's 0..32 MB start-preload card during initial startup, not mid-episode buffering.
fn should_poll_stream_progress(connecting: bool, played: bool, position_sec: f64, preloaded: bool) -> bool {
    !preloaded && (connecting || (!played && position_sec < 5.0))
}

/// Clear a stale local buffering overlay once active playback advances again.
fn should_clear_buffering_on_time(
    paused: bool,
    desired_paused: bool,
    waiting_for_peer: bool,
    ui_waiting: bool,
    has_status: bool,
    has_progress: bool,
) -> bool {
    !paused && !desired_paused && !waiting_for_peer && (ui_waiting || has_status || has_progress)
}

/// Computes `(hold_playback, ui_paused)` when a server `SyncState` arrives so stale
/// non-play broadcasts (`Members`/`Snapshot`/`Seek`) cannot silently cancel a local pause.
fn resolve_pause_on_state(desired_paused: bool, st: &SyncState, local_client_id: &str) -> (bool, bool) {
    let remote = st.updated_by.as_deref() != Some(local_client_id);
    let allow_unpause = remote
        && (matches!(
            st.event,
            SyncEventKind::Play | SyncEventKind::Resumed | SyncEventKind::Episode | SyncEventKind::Release
        ) || (st.members.len() > 1 && st.event == SyncEventKind::Snapshot));
    let paused = if allow_unpause {
        st.paused
    } else {
        st.paused || desired_paused
    };
    (paused || st.waiting, paused)
}

/// Solo viewers (and unstarted multi-device rooms where no peer is ready yet) should resume
/// directly from `start_at` instead of adding TorrServer/ffprobe connect time via `ClockSync`.
fn should_align_start_to_sync(st: &SyncState, kind: MediaKind, season: i32, episode: i32) -> bool {
    (kind != MediaKind::Tv || (st.season == season && st.episode == episode))
        && (st.paused || (st.members.len() > 1 && st.members.iter().any(|m| m.ready)))
}

/// Returns `(url_start_sec, stream_offset_sec, display_position_sec)` for transcoded playback,
/// aligning a solo user's timeline to a snapped `ready.mp4` keyframe `k0` when available.
fn transcode_stream_target(
    i: &PlayInfo,
    at: f64,
    force_reload: bool,
    members_len: usize,
    audio: Option<i32>,
) -> (f64, f64, f64) {
    if !force_reload && members_len <= 1 && audio == i.audio_track && (at.floor() - f64::from(i.start_at)).abs() <= 2.0
    {
        if let Some(k0) = i.stream_start_at.filter(|s| s.is_finite() && *s >= 0.0) {
            return (at, k0, k0);
        }
    }
    (at, at.floor(), at)
}

fn decode_saved_scales(raw: &str) -> Vec<(String, String)> {
    serde_json::from_str::<Vec<(String, String)>>(raw).unwrap_or_default()
}

fn lookup_saved_scale(entries: &[(String, String)], key: &str) -> Option<VideoScale> {
    entries
        .iter()
        .rev()
        .find(|(k, _)| k == key)
        .and_then(|(_, v)| VideoScale::parse(v))
}

fn upsert_saved_scale(entries: &mut Vec<(String, String)>, key: &str, scale: VideoScale) -> String {
    entries.retain(|(k, _)| k != key);
    entries.push((key.to_owned(), scale.as_str().to_owned()));
    if entries.len() > MAX_SAVED_SCALES {
        let drop_n = entries.len() - MAX_SAVED_SCALES;
        entries.drain(..drop_n);
    }
    serde_json::to_string(entries).unwrap_or_else(|_| "[]".into())
}

fn apply_web_scale(saved: Option<VideoScale>) {
    let mode = match saved {
        Some(VideoScale::FitWidth) => "width",
        Some(VideoScale::FitHeight) => "height",
        None => "auto",
    };
    let _ = dioxus::document::eval(&format!(
        "window.__kinoVideoScaleMode = '{mode}'; if (window.__kinoSyncVideoScale) window.__kinoSyncVideoScale();"
    ));
}

pub use crate::platform::device_name;

fn sync_audio_index(sync_state: &Option<SyncState>, tracks: &[MediaTrack], fallback: Option<i32>) -> Option<i32> {
    sync_state
        .as_ref()
        .and_then(|st| st.audio_track.as_deref())
        .and_then(|lbl| tracks.iter().find(|a| a.label() == lbl))
        .map(|a| a.index)
        .or(fallback)
}

fn release_label(r: &ReleaseChoiceUpdate) -> String {
    match (&r.voice, &r.quality) {
        (Some(v), Some(q)) => format!("{v} · {q}"),
        _ => r.title.clone().unwrap_or_default(),
    }
}

const RESUME_NOTICE_DELAY_MS: u32 = 2_000;

fn hide_resume_notice(preparing: Option<u64>, elapsed: Option<u64>, room: &SyncState, status: Option<&str>) -> bool {
    preparing.is_some()
        && preparing != elapsed
        && room.waiting
        && !room.paused
        && status.is_none_or(|text| text == waiting_label(room))
}

fn waiting_label(st: &SyncState) -> String {
    if st.waiting_for.is_empty() {
        "Ждём синхронизацию с другим устройством…".into()
    } else {
        format!("Ждём синхронизацию: {}…", st.waiting_for.join(", "))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamCheckOutcome {
    Preloaded,
    AliveWithPeers { peers: u32, seeders: u32, speed_bps: u64 },
    NoPeers,
    CheckFailed,
}

fn should_ignore_external_pause(now_ms: i64, last_play_cmd_ms: i64, waiting: bool, tab_hidden: bool) -> bool {
    tab_hidden || waiting || (last_play_cmd_ms > 0 && now_ms - last_play_cmd_ms < EXTERNAL_PAUSE_GRACE_MS)
}

fn can_align_join(pos: f64, target: f64, ahead: Option<f64>) -> bool {
    let gap = target - pos;
    gap > 0.35 && ahead.is_some_and(|s| s.is_finite() && s >= gap + 1.0)
}

fn ready_for_room_start(pos: f64, target: f64, duration: Option<f64>, state: u16, ahead: Option<f64>) -> bool {
    let need = duration
        .filter(|d| d.is_finite() && *d > 0.0)
        .map_or(3.0, |d| (d - pos).clamp(0.0, 3.0));
    (pos - target).abs() <= 0.15 && state >= 3 && ahead.is_some_and(|b| b.is_finite() && b >= need)
}

fn should_ignore_external_play(
    now_ms: i64,
    last_visible_ms: i64,
    tab_hidden: bool,
    native_video: bool,
    in_party: bool,
) -> bool {
    tab_hidden
        || (!native_video && in_party)
        || (last_visible_ms > 0 && now_ms - last_visible_ms < EXTERNAL_PLAY_BG_GRACE_MS)
}

fn should_retry_native_on_error(
    native_video: bool,
    err_kind: VideoErrorKind,
    already_played: bool,
    auto_reloads: u32,
    early_retries: u32,
) -> bool {
    if !native_video {
        return false;
    }
    if already_played {
        auto_reloads < 3
    } else {
        !matches!(err_kind, VideoErrorKind::NotSupported | VideoErrorKind::Decode)
            && early_retries < MAX_NATIVE_EARLY_RETRIES
    }
}

fn status_on_open(
    transcode: bool,
    remux_only: bool,
    at_sec: f64,
    preloaded: bool,
    force_reload: bool,
    attempt: u32,
    max_attempts: u32,
) -> String {
    if force_reload && attempt > 0 {
        return if transcode && preloaded {
            format!("Поток прервался — переподключаемся к файлу на сервере (попытка {attempt} из {max_attempts})…")
        } else if transcode && remux_only {
            format!("Поток прервался — переподключаем общий поток (попытка {attempt} из {max_attempts})…")
        } else if transcode {
            format!("Поток прервался — перезапускаем перекодирование (попытка {attempt} из {max_attempts})…")
        } else if preloaded {
            format!("Связь с файлом прервалась — переподключаемся (попытка {attempt} из {max_attempts})…")
        } else {
            format!("Поток прервался — переподключаемся к раздаче (попытка {attempt} из {max_attempts})…")
        };
    }
    if transcode && remux_only {
        if at_sec >= 1.0 {
            "Готовим общий поток с нужной минуты…".into()
        } else {
            "Запускаем общий поток…".into()
        }
    } else if transcode {
        if at_sec >= 1.0 {
            "Готовим видео с нужной минуты (перекодирование)…".into()
        } else {
            "Запускаем перекодирование видео…".into()
        }
    } else if preloaded {
        "Открываем скачанный файл с сервера…".into()
    } else {
        "Запускаем прямой видеопоток с раздачи…".into()
    }
}

fn buffering_status_text(
    stalled_event: bool,
    already_played: bool,
    preloaded: bool,
    transcoded: bool,
    remux_only: bool,
) -> &'static str {
    if !already_played {
        return if transcoded && remux_only {
            "Запускаем общий поток…"
        } else if transcoded {
            "Запускаем перекодирование видео…"
        } else if preloaded {
            "Открываем скачанный файл с сервера…"
        } else {
            "Запускаем видеопоток с раздачи…"
        };
    }
    if transcoded && remux_only {
        if preloaded {
            "Ждём кадры: сервер отдаёт общий поток…"
        } else {
            "Подгружаем общий поток с раздачи…"
        }
    } else if transcoded && preloaded {
        "Ждём кадры: сервер перекодирует скачанный файл…"
    } else if transcoded {
        "Подгружаем видео: сервер перекодирует поток с раздачи…"
    } else if preloaded {
        "Подгружаем данные с сервера — проверьте скорость сети…"
    } else if stalled_event {
        "Подгрузка остановилась — ждём данные от раздачи…"
    } else {
        "Буфер опустел — подгружаем видео с раздачи…"
    }
}

fn seek_status_text(preloaded: bool, transcoded: bool, remux_only: bool) -> &'static str {
    if transcoded && remux_only {
        "Перематываем и готовим общий поток…"
    } else if transcoded {
        "Перематываем и готовим видео (перекодирование)…"
    } else if preloaded {
        "Перематываем видео с сервера…"
    } else {
        "Перематываем и подгружаем видео с раздачи…"
    }
}

fn freeze_wait_status_text(
    seeking: bool,
    already_played: bool,
    preloaded: bool,
    transcoded: bool,
    remux_only: bool,
    stuck_secs: u64,
) -> String {
    if seeking {
        if transcoded && remux_only {
            format!("Перематываем и готовим общий поток ({stuck_secs} с)…")
        } else if transcoded {
            format!("Перематываем и перекодируем видео ({stuck_secs} с)…")
        } else if preloaded {
            format!("Перематываем видео с сервера ({stuck_secs} с)…")
        } else {
            format!("Перематываем и ждём данные с раздачи ({stuck_secs} с)…")
        }
    } else if !already_played {
        if transcoded && remux_only {
            format!("Запускаем видео — ждём общий поток ({stuck_secs} с)…")
        } else if transcoded {
            format!("Запускаем видео — ждём перекодирование ({stuck_secs} с)…")
        } else if preloaded {
            format!("Запускаем видео — ждём данные с сервера ({stuck_secs} с)…")
        } else {
            format!("Запускаем видео — ждём первые данные с раздачи ({stuck_secs} с)…")
        }
    } else if transcoded && remux_only {
        format!("Видео остановилось — ждём общий поток ({stuck_secs} с)…")
    } else if transcoded {
        format!("Видео остановилось — ждём перекодирование ({stuck_secs} с)…")
    } else if preloaded {
        format!("Видео остановилось — ждём данные с сервера ({stuck_secs} с)…")
    } else {
        format!("Видео остановилось — ждём данные с раздачи ({stuck_secs} с)…")
    }
}

fn stall_wait_status(p: &kino_core::StreamProgress, secs: u32) -> String {
    if p.seeders == 0 && p.peers == 0 {
        format!("Раздающих пока нет — ждём ответа ({secs} с)…")
    } else if p.seeders == 0 && p.peers > 0 {
        format!(
            "Подключено пиров: {}, но сидов нет — данные не поступают ({secs} с)…",
            p.peers
        )
    } else {
        format!("Данные с раздачи не поступают ({secs} с) — ждём ответа…")
    }
}

fn frozen_error_message(
    premature_eof: bool,
    silent_freeze: bool,
    preloaded: bool,
    transcoded: bool,
    attempts: u32,
) -> String {
    if premature_eof {
        return if preloaded {
            format!("Воспроизведение оборвалось раньше конца после {attempts} попыток переподключения. Попробуйте запустить видео снова или проверить соединение с сервером.")
        } else {
            format!("Поток оборвался раньше конца серии после {attempts} попыток переподключения. Попробуйте перезапустить или выбрать другую раздачу.")
        };
    }
    if silent_freeze {
        return if preloaded {
            format!("Видео перестало двигаться, даже после {attempts} попыток переподключения к файлу на сервере. Проверьте сеть или попробуйте запустить ещё раз.")
        } else if transcoded {
            format!("Видео зависло при перекодировании после {attempts} попыток перезапуска. Попробуйте перезапустить или выбрать другую раздачу.")
        } else {
            format!("Видеопоток завис после {attempts} попыток переподключения. Попробуйте перезапустить или выбрать другую раздачу.")
        };
    }
    if preloaded {
        format!("Сервер долго не присылал новые кадры после {attempts} попыток переподключения. Попробуйте перезапустить видео или зайти чуть позже.")
    } else if transcoded {
        format!("Не дождались ответа от перекодирования после {attempts} попыток. Возможно, сервер занят — попробуйте ещё раз или выберите другую раздачу.")
    } else {
        format!("Раздача долго не присылала данные после {attempts} попыток. Попробуйте другую раздачу или «Скачать заранее».")
    }
}

fn playback_error_message(
    err_kind: VideoErrorKind,
    preloaded: bool,
    transcoded: bool,
    check: StreamCheckOutcome,
) -> String {
    if preloaded {
        return match err_kind {
            VideoErrorKind::Network => {
                "Потеряна связь с сервером при воспроизведении скачанного файла. Проверьте интернет и попробуйте снова."
                    .into()
            }
            VideoErrorKind::Decode => {
                "Сбой декодирования скачанного файла на этом устройстве. Попробуйте перезапустить видео.".into()
            }
            VideoErrorKind::NotSupported => {
                "Это устройство не смогло воспроизвести формат скачанного файла даже с перекодированием.".into()
            }
            VideoErrorKind::Aborted => {
                "Загрузка видео была прервана устройством или браузером. Попробуйте запустить ещё раз.".into()
            }
            VideoErrorKind::Unknown => {
                "Не удалось воспроизвести скачанный файл (сервер мог быть занят или связь кратковременно прервалась). Попробуйте обновить или запустить ещё раз."
                    .into()
            }
        };
    }
    match (check, err_kind) {
        (StreamCheckOutcome::NoPeers, _) => {
            "Видео не загружается: у этой раздачи не осталось раздающих (сидов). Выберите другую раздачу или нажмите «Скачать заранее».".into()
        }
        (StreamCheckOutcome::CheckFailed, _) => {
            "Не удалось связаться с сервером для проверки потока. Проверьте интернет-соединение и попробуйте снова.".into()
        }
        (
            StreamCheckOutcome::AliveWithPeers {
                seeders: 0,
                peers,
                speed_bps: 0,
            },
            _,
        ) => {
            format!("Подключено пиров: {peers}, но нет ни одного сида и скорость нулевая. Попробуйте другую раздачу или «Скачать заранее».")
        }
        (StreamCheckOutcome::AliveWithPeers { speed_bps: 0, .. }, _) => {
            "Участники раздачи найдены, но сейчас не отдают данные (скорость 0). Попробуйте другую раздачу или подождите немного.".into()
        }
        (_, VideoErrorKind::Network) => {
            "Соединение с видеопотоком прервалось. Проверьте интернет или попробуйте запустить ещё раз.".into()
        }
        (_, VideoErrorKind::NotSupported) if transcoded => {
            "Устройство не смогло воспроизвести поток даже после перекодирования. Попробуйте другую раздачу или другой браузер.".into()
        }
        (_, VideoErrorKind::Decode) if transcoded => {
            "Произошёл сбой декодирования видеопотока. Попробуйте перезапустить или выбрать другую раздачу.".into()
        }
        (_, VideoErrorKind::Aborted) => {
            "Загрузка потока была прервана. Попробуйте запустить видео ещё раз.".into()
        }
        _ => {
            "Видеопоток не запустился или был прерван (сервер занят перекодированием или поток не ответил вовремя). Попробуйте обновить или выбрать другую раздачу.".into()
        }
    }
}

/// Replaces or appends the cache-busting `r=` query parameter so `<video>` reloads cleanly.
fn bust_cache_url(src: &str, nonce: i64) -> String {
    let base = src
        .split_once("&r=")
        .or_else(|| src.split_once("?r="))
        .map_or(src, |(head, _)| head);
    let sep = if base.contains('?') { '&' } else { '?' };
    format!("{base}{sep}r={nonce}")
}

fn attach_native_canvas() {
    let Some(port) = platform::video::frame_stream_port() else {
        return;
    };
    let js = format!(
        "(function(){{\
           document.documentElement.classList.add('native-canvas');\
           var gen=(window.__kinoWsGen||0)+1;\
           window.__kinoWsGen=gen;\
           if(window.__kinoWsTimer){{clearTimeout(window.__kinoWsTimer);window.__kinoWsTimer=null;}}\
           if(window.__kinoWs){{try{{window.__kinoWs.close();}}catch(_){{}}window.__kinoWs=null;}}\
           var tries=0;\
           var retryMs=100;\
           function active(){{\
             return window.__kinoWsGen===gen&&document.documentElement.classList.contains('native-canvas');\
           }}\
           function scheduleReconnect(){{\
             if(!active()||window.__kinoWsTimer)return;\
             var delay=retryMs;\
             retryMs=Math.min(retryMs*2,1000);\
             window.__kinoWsTimer=setTimeout(function(){{\
               window.__kinoWsTimer=null;\
               connect();\
             }},delay);\
           }}\
           function ensureCanvas(){{\
             var slot=document.getElementById('kino-video');\
             if(!slot||slot.tagName!=='DIV')return null;\
             var c=document.getElementById('kino-native-canvas');\
             if(!c){{\
               c=document.createElement('canvas');\
               c.id='kino-native-canvas';\
               c.style.cssText='width:100%;height:100%;display:block;background:#000;';\
             }}\
             if(!slot.contains(c))slot.appendChild(c);\
             return c;\
           }}\
           function connect(){{\
             if(!active())return;\
             var c=ensureCanvas();\
             if(!c){{\
               if(++tries<60)window.__kinoWsTimer=setTimeout(function(){{window.__kinoWsTimer=null;connect();}},25);\
               return;\
             }}\
             tries=0;\
             if(window.__kinoWs){{try{{window.__kinoWs.close();}}catch(_){{}}window.__kinoWs=null;}}\
             var ctx=c.getContext('2d',{{alpha:false}});\
             var ws;\
             try{{ws=new WebSocket('ws://127.0.0.1:{port}');}}catch(_){{scheduleReconnect();return;}}\
             ws.binaryType='arraybuffer';\
             ws.onopen=function(){{\
               if(!active()){{try{{ws.close();}}catch(_){{}}return;}}\
               retryMs=100;\
             }};\
             ws.onmessage=function(e){{\
               if(!active())return;\
               var buf=e.data;if(!buf||buf.byteLength<8)return;\
               var v=new DataView(buf);var w=v.getUint32(0,true);var h=v.getUint32(4,true);\
               if(w<=0||h<=0||buf.byteLength<8+w*h*4)return;\
               var cur=ensureCanvas();if(!cur)return;\
               if(cur!==c){{c=cur;ctx=c.getContext('2d',{{alpha:false}});}}\
               if(!ctx)return;\
               if(c.width!==w||c.height!==h){{c.width=w;c.height=h;}}\
               try{{ctx.putImageData(new ImageData(new Uint8ClampedArray(buf,8,w*h*4),w,h),0,0);}}catch(_){{}}\
             }};\
             ws.onclose=function(){{\
               if(window.__kinoWs===ws)window.__kinoWs=null;\
               scheduleReconnect();\
             }};\
             ws.onerror=function(){{\
               try{{ws.close();}}catch(_){{}}\
             }};\
             window.__kinoWs=ws;\
           }}\
           connect();\
         }})();"
    );
    let _ = dioxus::document::eval(&js);
}

fn detach_native_canvas() {
    let _ = dioxus::document::eval(
        "document.documentElement.classList.remove('native-canvas');\
         window.__kinoWsGen=(window.__kinoWsGen||0)+1;\
         if(window.__kinoWsTimer){clearTimeout(window.__kinoWsTimer);window.__kinoWsTimer=null;}\
         if(window.__kinoWs){try{window.__kinoWs.close();}catch(_){}window.__kinoWs=null;}\
         var c=document.getElementById('kino-native-canvas');if(c)c.remove();",
    );
}

/// Aborts the `<video>` element's open network fetch and stops any active native/HLS player immediately.
fn stop_video_element() {
    platform::video::detach_hls();
    platform::video::native_close();
    detach_native_canvas();
    let _ = dioxus::document::eval(
        "document.documentElement.classList.remove('native-video'); \
         var v = document.getElementById('kino-video'); \
         if (v && typeof v.pause === 'function') { v.pause(); v.removeAttribute('src'); v.load(); }",
    );
}

/// Gives the screen back (rotation, system bars) when the player goes away.
struct PlayerModeGuard;

impl Drop for PlayerModeGuard {
    fn drop(&mut self) {
        platform::player_mode(false);
    }
}

/// Leaves Telegram's full screen when the player goes away.
struct FullscreenGuard;

impl Drop for FullscreenGuard {
    fn drop(&mut self) {
        if telegram::is_fullscreen() {
            telegram::set_fullscreen(false);
        }
    }
}

/// Removes the player's keyboard listener when the player unmounts.
struct KeyGuard;

impl Drop for KeyGuard {
    fn drop(&mut self) {
        let _ = dioxus::document::eval(
            "if (window.__kinoPlayerKeysStop) { try { window.__kinoPlayerKeysStop(); } catch (e) {} }",
        );
    }
}

/// Only Space and Left/Right arrow keys stay active while the player screen is locked.
fn key_cmd_allowed_while_locked(cmd: &str) -> bool {
    matches!(cmd, "space" | "arrow_left" | "arrow_right")
}

/// Removes the player's video scaling observer when the player unmounts.
struct ScaleGuard;

impl Drop for ScaleGuard {
    fn drop(&mut self) {
        let _ = dioxus::document::eval(
            "if (window.__kinoPlayerScaleStop) { try { window.__kinoPlayerScaleStop(); } catch (e) {} }",
        );
    }
}

/// Removes the player's page-visibility listener when the player unmounts.
struct VisibilityGuard;

impl Drop for VisibilityGuard {
    fn drop(&mut self) {
        let _ = dioxus::document::eval(
            "if (window.__kinoPlayerVisibilityStop) { try { window.__kinoPlayerVisibilityStop(); } catch (e) {} }",
        );
    }
}

/// Removes the player's fullscreen-state listener when the player unmounts.
#[cfg(not(target_os = "android"))]
struct FsGuard;

#[cfg(not(target_os = "android"))]
impl Drop for FsGuard {
    fn drop(&mut self) {
        let _ = dioxus::document::eval(
            "if (window.__kinoPlayerFsStop) { try { window.__kinoPlayerFsStop(); } catch (e) {} }",
        );
    }
}

/// Clears the registered window-close progress flush hook when `Player` unmounts.
struct ExitFlushGuard;

impl Drop for ExitFlushGuard {
    fn drop(&mut self) {
        api::set_exit_flush_hook(None);
    }
}

/// Ensures the sync WebSocket closes cleanly if `Player` is unmounted directly.
struct SyncGuard;

impl Drop for SyncGuard {
    fn drop(&mut self) {
        sync::stop(None);
    }
}

/// Stops the Android ExoPlayer surface if `Player` is unmounted directly.
struct NativePlayerGuard;

impl Drop for NativePlayerGuard {
    fn drop(&mut self) {
        platform::video::detach_hls();
        platform::video::native_close();
        detach_native_canvas();
        let _ = dioxus::document::eval("document.documentElement.classList.remove('native-video');");
    }
}

#[component]
pub fn Player(
    token: String,
    start: PlayStart,
    #[props(default)] party: Option<PartyStart>,
    #[props(default)] window_chrome: Option<WindowChrome>,
    on_scale: EventHandler<VideoScale>,
    on_close: EventHandler<bool>,
    on_title: EventHandler<()>,
    /// The next season/episode needs a release picked: `(season, episode, resume_position_sec)`.
    on_need_release: EventHandler<(i32, i32, f64)>,
    #[props(default)] on_preloads_changed: Option<EventHandler<()>>,
) -> Element {
    let kind = start.kind;
    let id = start.tmdb_id;
    let joining_party = party.is_some();
    let client_id = use_hook(|| {
        party
            .as_ref()
            .map(|p| p.request.client_id.clone())
            .unwrap_or_else(platform::random_id)
    });
    let device = use_hook(device_name);

    let rewatch_mode = start.rewatch_mode;
    let ep_ratings = start.episode_ratings.clone();
    let mut player_film_rating = use_signal(|| start.my_rating);
    let mut player_ep_ratings = use_signal(|| start.episode_ratings.clone());
    let mut choices = use_signal(|| start.choices.clone());
    let mut target = use_signal(|| (start.season, start.episode));
    let mut release = use_signal(|| start.release.clone());
    let mut info = use_signal(|| None::<PlayInfo>);
    let mut quality_cache = use_signal(|| None::<(i32, Vec<ReleaseOption>)>);
    let mut quality_loading = use_signal(|| false);
    let mut override_seek = use_signal(|| None::<f64>);
    let mut ui = use_signal(|| PlayerState {
        title: start.title.clone(),
        poster: start.poster.clone(),
        status: Some("Подключаемся к раздаче…".into()),
        sync_client_id: client_id.clone(),
        active_infohash: Some(start.release.infohash.clone()),
        rewatch_label: (rewatch_mode != RewatchMode::All).then(|| rewatch_mode.label().to_owned()),
        ..PlayerState::default()
    });

    // Start of the current source within the file (re-encoded streams start at `offset`).
    let mut offset = use_signal(|| 0.0_f64);
    // Where to jump once a direct source has its metadata.
    let mut pending_seek = use_signal(|| None::<f64>);
    // Active direct seek target awaiting `seeked`.
    let mut seeking_target = use_signal(|| None::<f64>);
    let mut seek_guard_gen = use_signal(|| 0u32);
    let mut meta_fetch_gen = use_signal(|| 0u32);
    let mut active_meta_url = use_signal(|| None::<String>);
    let mut hls_active = use_signal(|| false);
    let mut pause_catchup_target = use_signal(|| None::<f64>);
    let mut pause_catchup_gen = use_signal(|| 0u32);
    let mut force_transcode = use_signal(|| false);
    let mut last_saved = use_signal(|| 0.0_f64);
    let mut viewing_meter = use_signal(crate::viewing::ViewingMeter::default);

    platform::video::use_bridge();
    // Finger or mouse: a tap on the picture shows the controls on a phone, pauses on a computer.
    let touch = use_resource(platform::touch_screen);
    // Tracks the last user interaction timestamp and whether the hide timer loop is active.
    let mut last_activity_ms = use_signal(|| 0_i64);
    let mut controls_timer = use_signal(|| false);
    let mut flash_gen = use_signal(|| 0u32);
    let mut play_gen = use_signal(|| 0u32);
    let mut stall_secs = use_signal(|| 0u32);
    let mut connecting = use_signal(|| true);
    let mut played = use_signal(|| false);
    let mut first_join = use_signal(move || joining_party);
    let mut rate = use_signal(|| 1.0_f32);
    let mut volume = use_signal(|| 1.0_f32);
    let mut muted = use_signal(|| false);
    let mut locked = use_signal(|| false);
    #[cfg_attr(target_os = "android", allow(unused_mut))]
    let mut fullscreen = use_signal(|| false);
    let title_scale_key = scale_title_key(kind, id);
    let db_scale = start.video_scale;
    let mut saved_scale = use_signal(|| db_scale);
    let mut active_scale = use_signal(|| db_scale.unwrap_or_default());
    let mut scales_cache = use_signal(Vec::<(String, String)>::new);
    let mut user_touched_scale = use_signal(|| false);

    // Synchronization state.
    let mut personal_audio = use_signal(|| false);
    let mut preparing_play = use_signal(|| None::<u64>);
    let mut resume_notice_elapsed = use_signal(|| None::<u64>);
    let mut lag_sec = use_signal(|| None::<u32>);
    let mut sync_state = use_signal(|| None::<SyncState>);
    let mut sync_connected = use_signal(|| false);
    let mut last_sync_rx_ms = use_signal(|| 0_i64);
    let mut last_revision = use_signal(|| 0_u64);
    let mut clock = use_signal(sync::ClockSync::default);
    let mut desired_paused = use_signal(|| false);
    let mut close_requested = use_signal(|| false);
    let mut awaiting_ready = use_signal(|| true);
    let mut canplay_seen = use_signal(|| false);
    let mut last_seek_cmd_ms = use_signal(|| 0_i64);
    let mut last_reload_ms = use_signal(|| 0_i64);
    let mut waiting_gen = use_signal(|| 0u32);
    let mut ws_gen = use_signal(|| 0u32);
    let mut closing = use_signal(|| false);
    let mut sync_init_done = use_signal(|| false);
    let mut auto_muted = use_signal(|| false);
    let mut last_prog_pause_ms = use_signal(|| 0_i64);
    let mut last_sound_cmd_ms = use_signal(|| 0_i64);
    let mut last_sync_unmute_ms = use_signal(|| 0_i64);
    let mut prefetch_gen = use_signal(|| 0u32);
    let mut next_prefetch = use_signal(|| None::<NextPrefetch>);
    let mut invalidate_prefetch = move || {
        prefetch_gen.set(prefetch_gen() + 1);
        if next_prefetch.peek().is_some() {
            next_prefetch.set(None);
        }
    };
    let mut paused_since_ms = use_signal(|| None::<i64>);
    let mut backgrounded_at_ms = use_signal(|| None::<i64>);
    let mut last_visible_ms = use_signal(|| 0_i64);
    let mut last_play_cmd_ms = use_signal(|| 0_i64);
    let mut last_advance = use_signal(|| (0.0_f64, 0_i64));
    let mut tab_hidden = use_signal(|| false);
    let mut auto_reloads = use_signal(|| 0_u32);
    let mut native_open_retries = use_signal(|| 0_u32);
    let mut last_fallback_reason = use_signal(|| None::<String>);
    let mut raw_releases_cache = use_signal(|| None::<(i32, Vec<ReleaseOption>)>);
    let mut player_preloads = use_signal(Vec::<PreloadItem>::new);
    let mut prompted_hashes = use_signal(Vec::<String>::new);
    let mut poll_dl_gen = use_signal(|| 0_u32);

    let mut pause_video = move || {
        last_prog_pause_ms.set(platform::now_ms());
        if let Some(v) = video() {
            v.pause();
        }
    };

    let mut unmute_auto = move || {
        if !auto_muted() {
            return;
        }
        auto_muted.set(false);
        if let Some(v) = video() {
            v.set_muted(muted() || ui.peek().is_sync_muted());
        }
        ui.with_mut(|s| s.auto_muted = false);
    };

    // Shows the controls and hides them again after `CONTROLS_MS` of playback inactivity (never while paused).
    let mut show_controls = move || {
        last_activity_ms.set(platform::now_ms());
        if !ui.peek().controls {
            ui.with_mut(|s| s.controls = true);
        }
        if ui.peek().paused || ui.peek().menu.is_some() {
            return;
        }
        if *controls_timer.peek() {
            return;
        }
        controls_timer.set(true);
        spawn(async move {
            loop {
                if closing() || ui.peek().paused || !ui.peek().controls || ui.peek().menu.is_some() {
                    controls_timer.set(false);
                    break;
                }
                let elapsed = (platform::now_ms() - *last_activity_ms.peek()).max(0);
                let remain = i64::from(CONTROLS_MS) - elapsed;
                if remain <= 25 {
                    if !ui.peek().paused && ui.peek().menu.is_none() && ui.peek().controls {
                        ui.with_mut(|s| s.controls = false);
                    }
                    controls_timer.set(false);
                    break;
                }
                platform::sleep(remain as u32).await;
                if closing() || ui.peek().paused || !ui.peek().controls || ui.peek().menu.is_some() {
                    controls_timer.set(false);
                    break;
                }
            }
        });
    };

    let switch_sync_sound = {
        let self_cid = client_id.clone();
        move |target_cid: String| {
            if !ui
                .peek()
                .sync_members
                .iter()
                .any(|m| m.same_account && m.client_id == target_cid)
            {
                return;
            }
            last_sound_cmd_ms.set(platform::now_ms());
            let target_is_self = target_cid == self_cid;
            if target_is_self {
                auto_muted.set(false);
                muted.set(false);
                if volume() <= 0.001 {
                    volume.set(0.7);
                    if let Some(v) = video() {
                        v.set_volume(0.7);
                    }
                }
            }
            ui.with_mut(|s| {
                s.sync_sound_client_id = Some(target_cid.clone());
                if target_is_self {
                    s.auto_muted = false;
                }
            });
            if let Some(v) = video() {
                let should_mute = if target_is_self {
                    false
                } else {
                    ui.peek().is_sync_muted()
                };
                v.set_muted(should_mute);
            }
            sync::send(&SyncClientMsg::Sound { client_id: target_cid });
            show_controls();
        }
    };

    let mut attempt_play = move |expected_gen: u32, from_user: bool| {
        let Some(v) = video() else { return };
        if from_user && auto_muted() {
            auto_muted.set(false);
            v.set_muted(muted() || ui.peek().is_sync_muted());
            ui.with_mut(|s| s.auto_muted = false);
        }
        v.play_checked(move |outcome| {
            if closing.try_peek().ok().is_none_or(|c| *c) || play_gen() != expected_gen || desired_paused() {
                return;
            }
            if outcome == PlayOutcome::NotAllowed {
                // Keep audio unmuted and let the user start cleanly with one tap on Play.
                auto_muted.set(false);
                let alone = sync_state.peek().as_ref().is_none_or(|st| st.members.len() <= 1);
                if alone {
                    desired_paused.set(true);
                    paused_since_ms.set(Some(platform::now_ms()));
                    sync::send(&SyncClientMsg::Pause {
                        position_sec: ui.peek().position,
                    });
                }
                ui.with_mut(|s| {
                    s.auto_muted = false;
                    s.paused = true;
                    s.waiting = false;
                    s.status = None;
                    s.progress = None;
                });
                show_controls();
            }
        });
    };

    let mut arm_seeking_target = move |target_sec: Option<f64>| {
        let next_g = *seek_guard_gen.peek() + 1;
        seek_guard_gen.set(next_g);
        seeking_target.set(target_sec);
        if target_sec.is_some() {
            spawn(async move {
                platform::sleep(3_500).await;
                if *seek_guard_gen.peek() == next_g && seeking_target.peek().is_some() {
                    seeking_target.set(None);
                    pending_seek.set(None);
                    if awaiting_ready() {
                        awaiting_ready.set(false);
                        ui.with_mut(|s| {
                            s.waiting = false;
                            s.status = None;
                        });
                    }
                }
            });
        }
    };

    use_hook(|| std::rc::Rc::new(SyncGuard));
    use_hook(|| std::rc::Rc::new(NativePlayerGuard));
    use_hook(|| std::rc::Rc::new(ExitFlushGuard));

    // The episodes of the season being watched, with the ones already seen.
    let season_list = {
        let token = token.clone();
        use_resource(move || {
            let token = token.clone();
            let (season, _) = target();
            async move {
                if kind != MediaKind::Tv {
                    return Vec::new();
                }
                let Ok(list) = api::season(&token, id, season).await else {
                    return Vec::new();
                };
                let seen: Vec<i32> = api::title_progress(&token, kind, id)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .filter(|p| p.season == season && p.finished)
                    .map(|p| p.episode)
                    .collect();
                list.episodes
                    .iter()
                    .map(|e| PlayerEpisode {
                        number: e.number,
                        title: e.name.clone(),
                        watched: seen.contains(&e.number),
                    })
                    .collect()
            }
        })
    };

    // Points the video at the right source for the given audio track and second.
    let mut open_source = move |at: f64, force_reload: bool| {
        let Some(i) = info() else { return };
        let audio = ui.peek().audio_track;
        let (cur_s, cur_e) = *target.peek();
        let scoped_sync = sync_state
            .peek()
            .as_ref()
            .filter(|st| kind != MediaKind::Tv || (st.season == cur_s && st.episode == cur_e))
            .cloned();
        let room_force_tc = scoped_sync
            .as_ref()
            .is_some_and(|st| st.force_transcode && st.members.len() > 1);
        let shared_room = scoped_sync
            .as_ref()
            .and_then(|st| st.shared_room_id.clone())
            .filter(|_| room_force_tc);
        let native = platform::video::supports_native() && !force_transcode();
        let transcode = !native && (force_transcode() || room_force_tc || !i.plays_directly(audio));
        let use_hls = transcode && shared_room.is_some();
        let members_len = scoped_sync.as_ref().map_or(0, |st| st.members.len());
        let (url_at, off, effective_at) = if use_hls {
            let clamped = at.max(0.0);
            (clamped, 0.0, clamped)
        } else if transcode {
            transcode_stream_target(&i, at, force_reload, members_len, audio)
        } else {
            (at, 0.0, at)
        };
        let sync_cid = ui.peek().sync_client_id.clone();
        pause_catchup_target.set(None);
        let mut hls_playlist_url = None::<String>;
        let (mut src, off) = if use_hls {
            last_reload_ms.set(platform::now_ms());
            pending_seek.set(None);
            arm_seeking_target(None);
            let room_id = shared_room.as_deref().unwrap_or("");
            hls_playlist_url = Some(i.shared_hls_playlist_url(audio, url_at, room_id, Some(&sync_cid)));
            (i.shared_hls_manifest_url(audio, url_at, room_id, Some(&sync_cid)), 0.0)
        } else if transcode {
            last_reload_ms.set(platform::now_ms());
            pending_seek.set(None);
            arm_seeking_target(None);
            (
                i.shared_transcoded_url_with_client(audio, url_at, shared_room.as_deref(), Some(&sync_cid)),
                off,
            )
        } else {
            pending_seek.set((!native && at > 0.0).then_some(at));
            arm_seeking_target(None);
            (i.stream.clone(), 0.0)
        };
        if force_reload {
            if !native {
                let nonce = platform::now_ms();
                src = bust_cache_url(&src, nonce);
                if let Some(pl) = hls_playlist_url.as_mut() {
                    *pl = bust_cache_url(pl, nonce);
                }
            }
            if transcode {
                last_reload_ms.set(platform::now_ms());
            }
        } else if transcode && ui.peek().src == src && (!use_hls || hls_active()) {
            if (ui.peek().position - effective_at).abs() <= 1.5 {
                offset.set(off);
                sync::set_stream_offset(off);
                ui.with_mut(|s| s.position = effective_at);
                if !awaiting_ready() {
                    let fi = info.peek().as_ref().map(|x| x.file_index);
                    sync::send(&SyncClientMsg::Ready {
                        position_sec: effective_at,
                        duration_sec: ui.peek().duration,
                        file_index: fi,
                    });
                }
                return;
            }
            // Seeking back to the same start second (e.g. 0:00): bust identical URL so `<video>` actually reloads.
            let nonce = platform::now_ms();
            src = bust_cache_url(&src, nonce);
            if let Some(pl) = hls_playlist_url.as_mut() {
                *pl = bust_cache_url(pl, nonce);
            }
        } else if !native && !transcode && ui.peek().src == src {
            if (ui.peek().position - at).abs() > 1.5 {
                if let Some(v) = video() {
                    if v.ready_state() >= 1 {
                        awaiting_ready.set(true);
                        canplay_seen.set(false);
                        arm_seeking_target(Some(at));
                        v.set_current_time(at);
                        ui.with_mut(|s| s.position = at);
                    } else {
                        pending_seek.set(Some(at));
                        ui.with_mut(|s| s.position = at);
                    }
                }
            } else if !awaiting_ready() {
                let fi = info.peek().as_ref().map(|x| x.file_index);
                sync::send(&SyncClientMsg::Ready {
                    position_sec: ui.peek().position,
                    duration_sec: ui.peek().duration,
                    file_index: fi,
                });
            }
            return;
        }
        if !force_reload && native && ui.peek().native_video && ui.peek().src == src {
            platform::video::native_set_audio(audio);
            if (ui.peek().position - at).abs() > 1.5 {
                if let Some(v) = video() {
                    awaiting_ready.set(true);
                    arm_seeking_target(Some(at));
                    v.set_current_time(at);
                    ui.with_mut(|s| s.position = at);
                }
            } else if !awaiting_ready() {
                let fi = info.peek().as_ref().map(|x| x.file_index);
                sync::send(&SyncClientMsg::Ready {
                    position_sec: ui.peek().position,
                    duration_sec: ui.peek().duration,
                    file_index: fi,
                });
            }
            return;
        }
        let waiting_peer = scoped_sync.as_ref().is_some_and(|st| st.waiting);
        let hold = if force_reload {
            *desired_paused.peek() || waiting_peer
        } else {
            *desired_paused.peek() || scoped_sync.as_ref().is_some_and(|st| st.paused || st.waiting)
        };
        desired_paused.set(hold);
        if hold {
            paused_since_ms.set(Some(platform::now_ms()));
        } else {
            paused_since_ms.set(None);
        }
        last_advance.set((effective_at, platform::now_ms()));
        awaiting_ready.set(true);
        canplay_seen.set(false);
        let remux_only = transcode && i.copy_video;
        let status = status_on_open(
            transcode,
            remux_only,
            at,
            i.preloaded,
            force_reload,
            auto_reloads(),
            if native { 3 } else { 2 },
        );
        offset.set(off);
        sync::set_stream_offset(off);
        sync::set_playback_state(effective_at, ui.peek().duration, false);
        let my_meta_gen = *meta_fetch_gen.peek() + 1;
        meta_fetch_gen.set(my_meta_gen);
        if transcode && !use_hls && url_at >= 1.0 {
            let meta_url = i.transcoded_meta_url_with_client(audio, url_at, shared_room.as_deref(), Some(&sync_cid));
            active_meta_url.set(None);
            let expected_play_gen = play_gen();
            spawn(async move {
                if let Ok(meta) = api::stream_start_meta(&meta_url).await {
                    if !closing()
                        && play_gen() == expected_play_gen
                        && *meta_fetch_gen.peek() == my_meta_gen
                        && ui.peek().transcoded
                        && !hls_active()
                        && meta.actual_start_sec.is_finite()
                        && meta.actual_start_sec >= 0.0
                        && (meta.actual_start_sec - offset()).abs() > 0.02
                    {
                        offset.set(meta.actual_start_sec);
                        sync::set_stream_offset(meta.actual_start_sec);
                        if let Some(v) = video() {
                            let exact_pos = meta.actual_start_sec + v.current_time();
                            ui.with_mut(|s| s.position = exact_pos);
                        }
                    }
                }
            });
        } else {
            active_meta_url.set(None);
        }
        stall_secs.set(0);
        played.set(false);
        let sub_track = if i.preloaded || native {
            ui.peek().subtitle_track
        } else {
            None
        };
        platform::video::detach_hls();
        hls_active.set(use_hls);
        if native {
            let mode = saved_scale.peek().map_or(0, scale_code);
            let native_title = if kind == MediaKind::Tv {
                format!("{} · {}", ui.peek().title, episode_code(cur_s, cur_e))
            } else {
                ui.peek().title.clone()
            };
            let native_next = ui.peek().next.clone();
            platform::video::native_open(
                &src,
                &native_title,
                native_next.as_deref(),
                at,
                f64::from(rate()),
                audio,
                sub_track,
                !hold,
                mode,
            );
            if let Some(v) = video() {
                v.set_volume(f64::from(volume()));
                v.set_muted(muted() || auto_muted() || ui.peek().is_sync_muted());
            }
            if native {
                let _ = dioxus::document::eval("document.documentElement.classList.add('native-video');");
                attach_native_canvas();
            }
        } else {
            platform::video::native_close();
            detach_native_canvas();
            // Clear mirrored WebView state synchronously before attaching `<video>` so stale
            // timestamps from native libmpv or a previous stream can never double-add with `offset`.
            platform::video::reset_web_snapshot(if transcode && !use_hls { 0.0 } else { effective_at });
            let _ = dioxus::document::eval("document.documentElement.classList.remove('native-video');");
        }
        let hls_attach = use_hls.then(|| (src.clone(), hls_playlist_url.unwrap_or_else(|| src.clone())));
        ui.with_mut(|s| {
            s.autoplay = !hold;
            s.src = src;
            s.native_video = native;
            s.transcoded = transcode;
            s.remux_only = remux_only;
            s.position = effective_at;
            s.waiting = true;
            s.status = Some(status);
            s.progress = None;
            s.subtitles_src = if !native && i.preloaded {
                s.subtitle_track.map(|t| i.subtitle_url(t, off))
            } else {
                None
            };
        });
        if let Some((manifest_url, playlist_url)) = hls_attach {
            platform::video::attach_hls(&manifest_url, &playlist_url, effective_at, !hold);
        }
    };
    let mut load_source = move |at: f64| open_source(at, false);

    let build_progress_update = {
        let device = device.clone();
        move |finished: bool, pos_override: Option<f64>| -> Option<ProgressUpdate> {
            let (Some(i), s) = (info.peek().clone(), ui.peek().clone()) else {
                return None;
            };
            let pos = pos_override.unwrap_or(s.position).max(0.0);
            let duration = s.duration.unwrap_or(0.0).max(0.0);
            if !finished && duration <= 0.0 && pos < 1.0 {
                return None;
            }
            let (season, episode) = *target.peek();
            let rel = release.peek().clone();
            Some(ProgressUpdate {
                kind,
                tmdb_id: id,
                season: if kind == MediaKind::Tv { season } else { 0 },
                episode: if kind == MediaKind::Tv { episode } else { 0 },
                position_sec: if finished && duration > 0.0 { duration } else { pos },
                duration_sec: duration,
                release: Some(ReleaseRef {
                    infohash: i.infohash.clone(),
                    file_index: i.file_index,
                    title: rel.title.clone(),
                }),
                device: Some(device.clone()),
                playback_started_at_ms: i.playback_started_at_ms,
                watched_sec: Some(viewing_meter.peek().total(i.playback_started_at_ms)),
            })
        }
    };

    {
        let exit_token = token.clone();
        let exit_build = build_progress_update.clone();
        use_hook(move || {
            api::set_exit_flush_hook(Some(Box::new(move || {
                if closing() {
                    return;
                }
                let live_pos = if !connecting()
                    && !awaiting_ready()
                    && pending_seek.peek().is_none()
                    && seeking_target.peek().is_none()
                {
                    video().map_or_else(|| ui.peek().position, |v| offset() + v.current_time())
                } else {
                    ui.peek().position
                };
                if let Some(u) = exit_build(false, Some(live_pos)) {
                    api::save_progress_urgent(&exit_token, &u);
                    sync::stop(Some(&SyncClientMsg::Leave {
                        position_sec: u.position_sec,
                        duration_sec: Some(u.duration_sec).filter(|d| *d > 0.0),
                        finished: false,
                    }));
                }
            })));
        });
    }

    let save = {
        let token = token.clone();
        let build_progress_update = build_progress_update.clone();
        move |finished: bool| {
            let Some(u) = build_progress_update(finished, None) else {
                return;
            };
            last_saved.set(u.position_sec);
            let t = token.clone();
            // Closing the player unmounts this component before a pending save may finish.
            dioxus::core::spawn_forever(async move {
                let _ = api::save_progress(&t, &u).await;
            });
        }
    };

    let mut mark_media_ready = move || {
        awaiting_ready.set(false);
        stall_secs.set(0);
        waiting_gen.set(waiting_gen() + 1);
        let (cur_s, cur_e) = *target.peek();
        let st_opt = sync_state
            .peek()
            .as_ref()
            .filter(|st| kind != MediaKind::Tv || (st.season == cur_s && st.episode == cur_e))
            .cloned();
        let paused_by_user = *desired_paused.peek() || st_opt.as_ref().is_some_and(|st| st.paused);
        let waiting_peer = st_opt.as_ref().is_some_and(|st| st.waiting);
        let hold = paused_by_user || waiting_peer;
        // Consume once, even on a paused join. Never chase drift during playback.
        if first_join.with_mut(std::mem::take) && !hold && !played() {
            if let (Some(st), Some(v)) = (st_opt.as_ref().filter(|s| s.members.len() > 1), video()) {
                let at = clock.peek().expected_position(st, platform::now_ms());
                if can_align_join(offset() + v.current_time(), at, v.buffered_ahead()) {
                    if !ui.peek().transcoded {
                        v.set_current_time(at);
                    } else if hls_active() && v.buffered_contains(at) {
                        platform::video::seek_hls_buffered(at);
                    }
                }
            }
        }
        desired_paused.set(hold);
        if hold {
            paused_since_ms.set(Some(platform::now_ms()));
        } else {
            paused_since_ms.set(None);
            last_advance.set((ui.peek().position, platform::now_ms()));
        }
        if hold {
            pause_video();
            let msg = if waiting_peer {
                st_opt.as_ref().map(waiting_label)
            } else {
                None
            };
            ui.with_mut(|s| {
                s.paused = paused_by_user;
                s.waiting = waiting_peer;
                s.progress = None;
                s.status = msg;
            });
            if paused_by_user {
                show_controls();
            }
        } else {
            let was_paused = ui.peek().paused;
            ui.with_mut(|s| {
                s.waiting = false;
                s.paused = false;
                s.progress = None;
                s.status = None;
            });
            if was_paused && ui.peek().controls {
                show_controls();
            }
            if video().is_some_and(|v| v.paused()) {
                attempt_play(play_gen(), false);
            }
        }
        // During coordinated Play only the buffer check below may confirm readiness.
        if waiting_peer && preparing_play.peek().is_some() {
            return;
        }
        let s = ui.peek();
        let file_index = info.peek().as_ref().map(|i| i.file_index);
        sync::send(&SyncClientMsg::Ready {
            position_sec: s.position,
            duration_sec: s.duration,
            file_index,
        });
    };

    // Applies a resolved `PlayInfo` (fresh or background-prefetched) to the player.
    let apply_play_result = {
        let save = save.clone();
        let ep_ratings_ctx = start.episode_ratings.clone();
        move |season: i32, episode: i32, my_gen: u32, t: String, res: Result<PlayInfo, api::Failure>| {
            let mut save_after_probe = save.clone();
            let ep_ratings_fetch = ep_ratings_ctx.clone();
            connecting.set(false);
            match res {
                Ok(i) => {
                    let resolved_hash = i.infohash.clone();
                    let cur_rel_hash = release.peek().infohash.clone();
                    if !resolved_hash.is_empty() && !cur_rel_hash.eq_ignore_ascii_case(&resolved_hash) {
                        release.with_mut(|r| r.infohash = resolved_hash.clone());
                        choices.with_mut(|list| {
                            for c in list.iter_mut() {
                                if c.infohash.eq_ignore_ascii_case(&cur_rel_hash) {
                                    c.infohash = resolved_hash.clone();
                                }
                            }
                        });
                        raw_releases_cache.with_mut(|rc| {
                            if let Some((_, ref mut list)) = rc.as_mut() {
                                for r in list.iter_mut() {
                                    if r.infohash.eq_ignore_ascii_case(&cur_rel_hash) {
                                        r.infohash = resolved_hash.clone();
                                    }
                                }
                            }
                        });
                        quality_cache.with_mut(|qc| {
                            if let Some((_, ref mut list)) = qc.as_mut() {
                                for r in list.iter_mut() {
                                    if r.infohash.eq_ignore_ascii_case(&cur_rel_hash) {
                                        r.infohash = resolved_hash.clone();
                                    }
                                }
                            }
                        });
                    }
                    let synced_audio = if personal_audio() && i.native {
                        i.audio_track
                    } else {
                        sync_audio_index(&sync_state.peek(), &i.audio, i.audio_track)
                    };
                    let should_probe = i.duration.is_none();
                    let probe_stream = i.stream.clone();
                    let probe_native = i.native;
                    let seg_empty = i.segments.is_empty();
                    let seg_dur = i.duration;
                    let seg_hash = resolved_hash.clone();
                    let seg_tok = t.clone();
                    let computed_next = next_target_episode(season, episode, i.next, rewatch_mode, &ep_ratings_fetch);
                    ui.with_mut(|s| {
                        s.duration = i.duration;
                        s.audio = i.audio.clone();
                        s.subtitle_tracks = i.subtitles.clone();
                        s.audio_track = synced_audio;
                        s.subtitle_track = if i.preloaded || i.native {
                            i.subtitle_track
                        } else {
                            None
                        };
                        s.next = computed_next.map(|(s, e)| episode_code(s, e));
                        s.preloaded = i.preloaded;
                        s.segments = i.segments.clone();
                        if !resolved_hash.is_empty() {
                            s.active_infohash = Some(resolved_hash.clone());
                        }
                    });
                    let at = override_seek
                        .with_mut(|o| o.take())
                        .or_else(|| {
                            sync_state
                                .peek()
                                .as_ref()
                                .filter(|st| {
                                    should_align_start_to_sync(st, kind, season, episode)
                                        || (joining_party
                                            && (kind == MediaKind::Movie
                                                || (st.season, st.episode) == (season, episode)))
                                })
                                .map(|st| clock.peek().expected_position(st, platform::now_ms()))
                        })
                        .unwrap_or_else(|| f64::from(i.start_at));
                    last_saved.set(at);
                    info.set(Some(i));
                    load_source(at);

                    if seg_empty {
                        spawn(async move {
                            if let Ok(segs) =
                                api::segments(&seg_tok, kind, id, season, episode, &seg_hash, seg_dur).await
                            {
                                if play_gen() != my_gen || closing() || segs.is_empty() {
                                    return;
                                }
                                info.with_mut(|cur| {
                                    if let Some(cur) = cur.as_mut() {
                                        if cur.segments.is_empty() {
                                            cur.segments = segs.clone();
                                        }
                                    }
                                });
                                ui.with_mut(|s| {
                                    if s.segments.is_empty() {
                                        s.segments = segs;
                                    }
                                });
                            }
                        });
                    }

                    if should_probe {
                        let probe_token = t;
                        spawn(async move {
                            for delay in [5_000_u32, 8_000, 12_000, 15_000, 20_000, 30_000] {
                                platform::sleep(delay).await;
                                if play_gen() != my_gen || closing() || ui.peek().duration.is_some() {
                                    break;
                                }
                                let probe_req = PlayProbeRequest {
                                    kind,
                                    tmdb_id: id,
                                    stream: probe_stream.clone(),
                                    native: probe_native,
                                };
                                let Ok(p) = api::play_probe(&probe_token, &probe_req).await else {
                                    continue;
                                };
                                if play_gen() != my_gen || closing() {
                                    break;
                                }
                                if p.duration.is_none() && p.audio.is_empty() && p.subtitles.is_empty() {
                                    continue;
                                }
                                // Playback already started with track 0 (or default when direct),
                                // so display the active track in the menu without jarring mid-stream reloads.
                                let fallback_audio = if ui.peek().transcoded {
                                    p.audio
                                        .iter()
                                        .find(|a| a.index == 0)
                                        .or(p.audio.first())
                                        .map(|a| a.index)
                                } else {
                                    p.audio.iter().find(|a| a.default).or(p.audio.first()).map(|a| a.index)
                                };
                                let synced_audio = if personal_audio() && ui.peek().native_video {
                                    fallback_audio
                                } else {
                                    sync_audio_index(&sync_state.peek(), &p.audio, fallback_audio)
                                };
                                info.with_mut(|cur| {
                                    if let Some(cur) = cur.as_mut() {
                                        if cur.duration.is_none() {
                                            cur.duration = p.duration;
                                        }
                                        cur.direct = p.direct;
                                        if let Some(s) = p.stream.clone() {
                                            cur.stream = s;
                                        }
                                        if cur.audio.is_empty() && !p.audio.is_empty() {
                                            cur.audio = p.audio.clone();
                                        }
                                        if cur.subtitles.is_empty() && !p.subtitles.is_empty() {
                                            cur.subtitles = p.subtitles.clone();
                                        }
                                    }
                                });
                                ui.with_mut(|s| {
                                    if s.duration.is_none() {
                                        s.duration = p.duration;
                                    }
                                    if s.audio.is_empty() && !p.audio.is_empty() {
                                        s.audio = p.audio.clone();
                                        if s.audio_track.is_none() {
                                            s.audio_track = synced_audio;
                                        }
                                    }
                                    if s.subtitle_tracks.is_empty() && !p.subtitles.is_empty() {
                                        s.subtitle_tracks = p.subtitles.clone();
                                        if (probe_native || s.preloaded) && s.subtitle_track.is_none() {
                                            s.subtitle_track = p.subtitle_track;
                                        }
                                    }
                                });
                                if ui.peek().duration.is_some() {
                                    let s = ui.peek().clone();
                                    if sync_connected() && played() && !awaiting_ready() {
                                        sync::send(&SyncClientMsg::Report {
                                            position_sec: s.position,
                                            duration_sec: s.duration,
                                            paused: desired_paused(),
                                            rate: rate(),
                                        });
                                    }
                                    if s.position >= 1.0 {
                                        save_after_probe(false);
                                    }
                                    break;
                                }
                            }
                        });
                    }
                }
                Err(e) => {
                    // Do not keep another peer blocked if this device failed to load the stream.
                    sync::send(&SyncClientMsg::Ready {
                        position_sec: 0.0,
                        duration_sec: None,
                        file_index: None,
                    });
                    let next_avail = if e.code == "no_file" && !e.available_episodes.is_empty() {
                        e.available_episodes
                            .iter()
                            .copied()
                            .find(|&(s, ep)| s == season && ep > episode)
                            .or_else(|| {
                                e.available_episodes
                                    .iter()
                                    .copied()
                                    .find(|&(s, ep)| (s, ep) > (season, episode))
                            })
                    } else {
                        None
                    };
                    ui.with_mut(|s| {
                        s.status = None;
                        s.progress = None;
                        s.next_available = next_avail;
                        s.error = Some(e.message);
                    });
                }
            }
        }
    };

    // Syncs `player_preloads` download states into `ui.release_downloads` and `quality_cache`.
    let mut sync_preloads_ui = move || {
        let items = player_preloads.peek().clone();
        let (cur_season, cur_episode) = if kind == MediaKind::Tv {
            let (s, e) = *target.peek();
            (s, e)
        } else {
            (0, 0)
        };
        let raw_relevant: Vec<PreloadItem> = items
            .iter()
            .filter(|p| {
                p.kind == kind
                    && p.tmdb_id == id
                    && p.state != PreloadState::Deleted
                    && (kind == MediaKind::Movie || p.season == 0 || p.season == cur_season)
            })
            .cloned()
            .collect();
        let ui_downloads: Vec<PreloadItem> = if kind == MediaKind::Tv && cur_season > 0 && cur_episode > 0 {
            raw_relevant
                .iter()
                .filter_map(|p| {
                    if p.whole_torrent {
                        Some(p.clone())
                    } else {
                        let ep = p.episode_for(cur_season, cur_episode)?;
                        let mut proj = p.clone();
                        proj.state = ep.state;
                        proj.progress = ep.progress;
                        if let Some(sz) = ep.size_bytes {
                            proj.size_bytes = Some(sz);
                        }
                        if ep.state == PreloadState::Ready {
                            proj.dl_phase = PreloadPhase::Ready;
                            proj.speed_bps = 0;
                        }
                        Some(proj)
                    }
                })
                .collect()
        } else {
            raw_relevant.clone()
        };
        ui.with_mut(|s| s.release_downloads = ui_downloads);
        if let Some((rs, raw)) = raw_releases_cache.peek().clone() {
            if rs == cur_season {
                let cur_rel = release.peek().clone();
                let cur_choices = choices.peek().clone();
                let rebuilt = best_per_quality(
                    &raw,
                    &cur_choices,
                    &cur_rel,
                    kind,
                    cur_season,
                    cur_episode,
                    &raw_relevant,
                );
                quality_cache.set(Some((cur_season, rebuilt)));
                return;
            }
        }
        quality_cache.with_mut(|qc| {
            if let Some((_, ref mut list)) = qc.as_mut() {
                for r in list.iter_mut() {
                    if raw_relevant.iter().any(|p| {
                        p.infohash.eq_ignore_ascii_case(&r.infohash) && p.is_ready_for(kind, cur_season, cur_episode)
                    }) {
                        r.preloaded = true;
                    }
                }
            }
        });
    };

    let mut clear_disk_ready_prompt = move || {
        if ui.peek().disk_ready_prompt.is_some() {
            ui.with_mut(|s| s.disk_ready_prompt = None);
        }
    };

    let maybe_trigger_disk_ready_prompt = move |prompt: DiskReadyPrompt| {
        if closing() || ui.peek().error.is_some() || info.peek().is_none() || ui.peek().disk_ready_prompt.is_some() {
            return;
        }
        if kind == MediaKind::Tv && prompt.season != 0 && prompt.season != target.peek().0 {
            return;
        }
        if ui.peek().preloaded
            && ui
                .peek()
                .active_infohash
                .as_deref()
                .is_some_and(|h| h.eq_ignore_ascii_case(&prompt.infohash))
        {
            return;
        }
        let lc = prompt.infohash.to_ascii_lowercase();
        if prompted_hashes.peek().iter().any(|h| h == &lc) {
            return;
        }
        prompted_hashes.with_mut(|v| v.push(lc));
        ui.with_mut(|s| s.disk_ready_prompt = Some(prompt));
    };

    let apply_preloads_list = {
        let mut maybe_trigger = maybe_trigger_disk_ready_prompt;
        move |items: Vec<PreloadItem>, check_prompt: bool| {
            player_preloads.set(items.clone());
            sync_preloads_ui();
            if check_prompt {
                let (cur_s, cur_e) = if kind == MediaKind::Tv { *target.peek() } else { (0, 0) };
                let active_hash = ui.peek().active_infohash.clone();
                let already_on_disk = ui.peek().preloaded;
                let prompted = prompted_hashes.peek().clone();
                if let Some(hit) = items.iter().find(|p| {
                    p.kind == kind
                        && p.tmdb_id == id
                        && p.is_ready_for(kind, cur_s, cur_e)
                        && !(already_on_disk
                            && active_hash
                                .as_deref()
                                .is_some_and(|h| h.eq_ignore_ascii_case(&p.infohash)))
                        && !prompted.iter().any(|h| h.eq_ignore_ascii_case(&p.infohash))
                }) {
                    maybe_trigger(DiskReadyPrompt {
                        infohash: hit.infohash.clone(),
                        season: hit.season,
                        title: hit.title.clone(),
                        quality: hit.quality.clone(),
                        voice: hit.voice.clone(),
                    });
                }
            }
        }
    };

    let start_download_poll = {
        let apply_list = apply_preloads_list;
        move |tok: String| {
            let my_poll = *poll_dl_gen.peek() + 1;
            poll_dl_gen.set(my_poll);
            let mut apply_list = apply_list;
            spawn(async move {
                loop {
                    platform::sleep(4_000).await;
                    if closing() || *poll_dl_gen.peek() != my_poll {
                        break;
                    }
                    let has_active = player_preloads.peek().iter().any(|p| {
                        p.kind == kind
                            && p.tmdb_id == id
                            && matches!(p.state, PreloadState::Queued | PreloadState::Downloading)
                    });
                    if !has_active {
                        break;
                    }
                    let Ok(items) = api::preloads(&tok).await else {
                        continue;
                    };
                    if closing() || *poll_dl_gen.peek() != my_poll {
                        break;
                    }
                    apply_list(items, true);
                }
                if *poll_dl_gen.peek() == my_poll {
                    poll_dl_gen.set(0);
                }
            });
        }
    };

    let refresh_preloads = {
        let apply_list = apply_preloads_list;
        let mut start_poll = start_download_poll;
        move |tok: String, check_prompt: bool| {
            let mut apply_list = apply_list;
            spawn(async move {
                let Ok(items) = api::preloads(&tok).await else {
                    return;
                };
                if closing() {
                    return;
                }
                let has_active = items.iter().any(|p| {
                    p.kind == kind
                        && p.tmdb_id == id
                        && matches!(p.state, PreloadState::Queued | PreloadState::Downloading)
                });
                apply_list(items, check_prompt);
                if has_active && *poll_dl_gen.peek() == 0 {
                    start_poll(tok);
                }
            });
        }
    };

    // Fetches `/api/play` for `(season, episode, rel)` (or uses a warm background prefetch) and loads the stream.
    let start_play_fetch = {
        let token = token.clone();
        let mut apply_play_result = apply_play_result.clone();
        move |season: i32, episode: i32, rel: ReleaseChoiceUpdate, initial_pos: f64, my_gen: u32| {
            let t = token.clone();
            let now_ms = platform::now_ms();
            enum PrefetchHit {
                Ready(Box<PlayInfo>),
                InFlight(u32),
                Miss,
            }
            let hit = match next_prefetch
                .peek()
                .as_ref()
                .filter(|p| p.matches_play(season, episode, &rel.infohash))
            {
                Some(p) => match &p.status {
                    NextPrefetchStatus::Ready { info, prepared_at_ms }
                        if prefetch_is_fresh(info, *prepared_at_ms, now_ms, PREFETCH_TORR_TTL_MS) =>
                    {
                        PrefetchHit::Ready(info.clone())
                    }
                    NextPrefetchStatus::InFlight => PrefetchHit::InFlight(p.gen),
                    _ => PrefetchHit::Miss,
                },
                None => PrefetchHit::Miss,
            };

            if let PrefetchHit::Ready(prefetched) = hit {
                invalidate_prefetch();
                stall_secs.set(0);
                auto_reloads.set(0);
                last_advance.set((0.0, now_ms));
                connecting.set(false);
                played.set(false);
                awaiting_ready.set(true);
                canplay_seen.set(false);
                pending_seek.set(None);
                seeking_target.set(None);
                info.set(None);
                force_transcode.set(false);
                native_open_retries.set(0);
                last_fallback_reason.set(None);
                ui.with_mut(|s| {
                    s.subtitles_src = None;
                    s.error = None;
                    s.next_available = None;
                    s.menu = None;
                    s.position = initial_pos;
                    s.duration = None;
                    s.segments.clear();
                    s.waiting = false;
                    s.release = release_label(&rel);
                    s.active_infohash = Some(rel.infohash.clone());
                    s.subtitle = (kind == MediaKind::Tv).then(|| episode_code(season, episode));
                    s.status = None;
                    s.progress = None;
                });
                apply_play_result(season, episode, my_gen, t, Ok(*prefetched));
                return;
            }

            let wait_pf_gen = match hit {
                PrefetchHit::InFlight(g) => Some(g),
                _ => {
                    invalidate_prefetch();
                    None
                }
            };

            spawn(async move {
                platform::sleep(95_000).await;
                if play_gen() != my_gen || closing() {
                    return;
                }
                let still_connecting = connecting() && ui.peek().error.is_none();
                if still_connecting {
                    connecting.set(false);
                    ui.with_mut(|s| {
                        s.status = None;
                        s.waiting = false;
                        s.progress = None;
                        s.error =
                            Some("Сервер не ответил вовремя. Попробуйте другую раздачу или «Скачать заранее».".into());
                    });
                }
            });

            clear_disk_ready_prompt();
            stall_secs.set(0);
            auto_reloads.set(0);
            last_advance.set((0.0, now_ms));
            connecting.set(true);
            played.set(false);
            awaiting_ready.set(true);
            canplay_seen.set(false);
            pending_seek.set(None);
            arm_seeking_target(None);
            pause_catchup_target.set(None);
            info.set(None);
            force_transcode.set(false);
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.error = None;
                s.next_available = None;
                s.download_note = None;
                s.menu = None;
                s.position = initial_pos;
                s.duration = None;
                s.segments.clear();
                s.waiting = false;
                s.release = release_label(&rel);
                s.active_infohash = Some(rel.infohash.clone());
                s.subtitle = (kind == MediaKind::Tv).then(|| episode_code(season, episode));
                s.status = Some("Подключаемся к раздаче…".into());
                s.progress = None;
            });
            stop_video_element();

            let mut apply_async = apply_play_result.clone();
            spawn(async move {
                if let Some(pf_gen) = wait_pf_gen {
                    loop {
                        if play_gen() != my_gen || closing() {
                            return;
                        }
                        let state = next_prefetch
                            .peek()
                            .as_ref()
                            .filter(|p| p.gen == pf_gen)
                            .map(|p| p.status.clone());
                        match state {
                            Some(NextPrefetchStatus::InFlight) => {
                                platform::sleep(100).await;
                            }
                            Some(NextPrefetchStatus::Ready { info, prepared_at_ms })
                                if prefetch_is_fresh(
                                    &info,
                                    prepared_at_ms,
                                    platform::now_ms(),
                                    PREFETCH_TORR_TTL_MS,
                                ) =>
                            {
                                invalidate_prefetch();
                                apply_async(season, episode, my_gen, t, Ok(*info));
                                return;
                            }
                            _ => {
                                invalidate_prefetch();
                                break;
                            }
                        }
                    }
                }
                let req = PlayRequest {
                    kind,
                    tmdb_id: id,
                    season: if kind == MediaKind::Tv { season } else { 0 },
                    episode: if kind == MediaKind::Tv { episode } else { 0 },
                    release: rel.infohash.clone(),
                    native: platform::video::supports_native(),
                };
                let res = api::play(&t, &req).await;
                if play_gen() != my_gen || closing() {
                    return;
                }
                apply_async(season, episode, my_gen, t, res);
            });
        }
    };

    // Asks the server for the stream of the current target (optionally joining sync first).
    let begin_playback = {
        let token = token.clone();
        let client_id = client_id.clone();
        let device = device.clone();
        let explicit_ep_initial = start.explicit_episode;
        let explicit_rel_initial = start.explicit_release;
        let party = party.clone();
        let bg_save = save.clone();
        let mut start_play_fetch = start_play_fetch.clone();
        move |join_sync: bool| {
            let (season, episode) = *target.peek();
            let rel = release.peek().clone();
            let my_gen = play_gen() + 1;
            play_gen.set(my_gen);

            if !join_sync || sync_init_done() {
                start_play_fetch(season, episode, rel, 0.0, my_gen);
                return;
            }

            stall_secs.set(0);
            auto_reloads.set(0);
            last_advance.set((0.0, platform::now_ms()));
            connecting.set(true);
            played.set(false);
            awaiting_ready.set(true);
            canplay_seen.set(false);
            pending_seek.set(None);
            arm_seeking_target(None);
            pause_catchup_target.set(None);
            info.set(None);
            force_transcode.set(false);
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.error = None;
                s.next_available = None;
                s.menu = None;
                s.position = 0.0;
                s.duration = None;
                s.segments.clear();
                s.waiting = false;
                s.release = release_label(&rel);
                s.subtitle = (kind == MediaKind::Tv).then(|| episode_code(season, episode));
                s.status = Some("Подключаемся к раздаче…".into());
                s.progress = None;
            });
            stop_video_element();

            let t = token.clone();
            let cid = client_id.clone();
            let dev = device.clone();
            let mut start_play_fetch = start_play_fetch.clone();
            let party = party.clone();
            let save = bg_save.clone();
            spawn(async move {
                let mut cur_season = season;
                let mut cur_episode = episode;
                let mut cur_rel = rel;
                let mut initial_pos = 0.0;

                let join_req = SyncJoinRequest {
                    client_id: cid.clone(),
                    device: dev.clone(),
                    kind,
                    tmdb_id: id,
                    season: if kind == MediaKind::Tv { cur_season } else { 0 },
                    episode: if kind == MediaKind::Tv { cur_episode } else { 0 },
                    release: cur_rel.clone(),
                    explicit_episode: explicit_ep_initial,
                    explicit_release: explicit_rel_initial,
                    reconnect_pos: None,
                    paused: (*desired_paused.peek()).then_some(true),
                    native: platform::video::supports_native(),
                };
                let joined = if let Some(party) = &party {
                    Ok(party.response.clone())
                } else {
                    api::sync_join(&t, &join_req).await
                };
                let joined = match joined {
                    Ok(resp) => Some(resp),
                    Err(e) if matches!(e.code.as_str(), "watch_party_4k_native_only" | "browser_4k_native_only") => {
                        if play_gen() != my_gen || closing() {
                            return;
                        }
                        connecting.set(false);
                        desired_paused.set(true);
                        ui.with_mut(|s| {
                            s.src.clear();
                            s.native_video = false;
                            s.waiting = false;
                            s.paused = true;
                            s.status = None;
                            s.progress = None;
                            s.error = Some(e.message);
                        });
                        return;
                    }
                    Err(_) => None,
                };
                if let Some(resp) = joined {
                    if play_gen() != my_gen || closing() {
                        return;
                    }
                    sync_init_done.set(true);
                    clock.with_mut(|c| c.seed_from_server(resp.state.server_now_ms, platform::now_ms()));
                    last_revision.set(resp.state.revision);
                    sync_state.set(Some(resp.state.clone()));

                    if kind == MediaKind::Tv {
                        cur_season = resp.state.season;
                        cur_episode = resp.state.episode;
                        target.set((cur_season, cur_episode));
                    }
                    cur_rel = resp.state.release.clone();
                    release.set(cur_rel.clone());
                    rate.set(resp.state.rate);
                    initial_pos = resp.state.position_sec;
                    let hold = resp.state.paused || resp.state.waiting;
                    desired_paused.set(hold);
                    ui.with_mut(|s| {
                        s.paused = resp.state.paused;
                        s.autoplay = !hold;
                        s.release = release_label(&cur_rel);
                        s.subtitle = (kind == MediaKind::Tv).then(|| episode_code(cur_season, cur_episode));
                        s.sync_members = resp.state.members.clone();
                        s.sync_waiting_for = resp.state.waiting_for.clone();
                        s.sync_sound_client_id = resp.state.sound_client_id.clone();
                    });

                    // Start WebSocket bridge loop with automatic reconnect while Player is open.
                    let my_ws = ws_gen() + 1;
                    ws_gen.set(my_ws);
                    let ws_token = t.clone();
                    let ws_cid = cid.clone();
                    let ws_dev = dev.clone();
                    let initial_ticket = resp.ticket;
                    let mut ws_start_fetch = start_play_fetch.clone();
                    let ws_refresh_preloads = refresh_preloads;
                    let mut ws_trigger_ready = maybe_trigger_disk_ready_prompt;
                    let mut ws_save = save.clone();
                    spawn(async move {
                        let mut ticket = initial_ticket;
                        let mut backoff_ms: u32 = 1_500;
                        let mut party_closed_fallback = false;
                        let mut room_explicitly_closed = false;
                        loop {
                            if ws_gen() != my_ws || closing() || room_explicitly_closed {
                                break;
                            }
                            let mut bridge = sync::start_bridge(&ticket, &ws_token, &ws_cid, kind, id);
                            while let Ok(raw) = bridge.recv::<String>().await {
                                if ws_gen() != my_ws || closing() {
                                    break;
                                }
                                let Ok(ev) = serde_json::from_str::<sync::WsBridgeEvent>(&raw) else {
                                    continue;
                                };
                                match ev {
                                    sync::WsBridgeEvent::Open => {
                                        backoff_ms = 1_500;
                                        sync_connected.set(true);
                                        last_sync_rx_ms.set(platform::now_ms());
                                        sync::send(&SyncClientMsg::Ping {
                                            client_ms: platform::now_ms(),
                                        });
                                        if !awaiting_ready() && info.peek().is_some() {
                                            let s = ui.peek();
                                            let fi = info.peek().as_ref().map(|i| i.file_index);
                                            let live_pos =
                                                if pending_seek.peek().is_none() && seeking_target.peek().is_none() {
                                                    video().map_or(s.position, |v| offset() + v.current_time()).max(0.0)
                                                } else {
                                                    s.position
                                                };
                                            sync::send(&SyncClientMsg::Ready {
                                                position_sec: live_pos,
                                                duration_sec: s.duration,
                                                file_index: fi,
                                            });
                                        }
                                        if *desired_paused.peek()
                                            && sync_state.peek().as_ref().is_none_or(|st| !st.paused && !st.waiting)
                                        {
                                            sync::send(&SyncClientMsg::Pause {
                                                position_sec: ui.peek().position,
                                            });
                                        }
                                        ws_refresh_preloads(
                                            ws_token.clone(),
                                            !awaiting_ready() && info.peek().is_some(),
                                        );
                                    }
                                    sync::WsBridgeEvent::Msg { data } => {
                                        last_sync_rx_ms.set(platform::now_ms());
                                        let Some(msg) = sync::parse_server_msg(&data) else {
                                            continue;
                                        };
                                        match msg {
                                            SyncServerMsg::Pong {
                                                client_ms,
                                                server_ms,
                                                lag_sec: gap,
                                            } => {
                                                if *lag_sec.peek() != gap {
                                                    lag_sec.set(gap);
                                                }
                                                let now_ms = platform::now_ms();
                                                clock.with_mut(|c| {
                                                    c.on_pong(client_ms, server_ms, now_ms);
                                                });
                                                let rtt_ms = clock.peek().last_rtt_ms;
                                                let buffered_sec = video()
                                                    .and_then(|v| v.buffered_ahead())
                                                    .filter(|b| b.is_finite() && *b >= 0.0)
                                                    .map(|b| b as f32);
                                                sync::send(&SyncClientMsg::Telemetry {
                                                    cache: video().map(|v| v.cache_details()),
                                                    rtt_ms,
                                                    buffered_sec,
                                                    transcoded: Some(ui.peek().transcoded),
                                                    reason: last_fallback_reason.peek().clone(),
                                                });
                                            }
                                            SyncServerMsg::RoomClosed { reason } => {
                                                room_explicitly_closed = true;
                                                sync_connected.set(false);
                                                pause_catchup_target.set(None);
                                                ws_save(false);
                                                pause_video();
                                                stop_video_element();
                                                sync::stop(None);
                                                play_gen.set(play_gen() + 1);
                                                desired_paused.set(true);
                                                connecting.set(false);
                                                ui.with_mut(|s| {
                                                    s.src.clear();
                                                    s.native_video = false;
                                                    s.waiting = false;
                                                    s.paused = true;
                                                    s.status = None;
                                                    s.progress = None;
                                                    s.error = Some(reason);
                                                });
                                                break;
                                            }
                                            SyncServerMsg::State(st) => {
                                                let st = *st;
                                                if st.revision < last_revision() {
                                                    continue;
                                                }
                                                let is_self = st.updated_by.as_deref() == Some(ws_cid.as_str());
                                                let now_ms = platform::now_ms();
                                                let apply_sound = st.event == SyncEventKind::Sound
                                                    || now_ms - last_sound_cmd_ms() > 1_500
                                                    || st.sound_client_id == ui.peek().sync_sound_client_id;
                                                let was_sync_muted = ui.peek().is_sync_muted();
                                                ui.with_mut(|s| {
                                                    s.sync_members = st.members.clone();
                                                    s.sync_waiting_for = st.waiting_for.clone();
                                                    if apply_sound {
                                                        s.sync_sound_client_id = st.sound_client_id.clone();
                                                    }
                                                    if st.members.len() <= 1 && s.menu == Some(PlayerMenu::Sync) {
                                                        s.menu = None;
                                                    }
                                                });
                                                let now_sync_muted = ui.peek().is_sync_muted();
                                                if apply_sound {
                                                    if now_sync_muted {
                                                        if let Some(v) = video() {
                                                            v.set_muted(true);
                                                        }
                                                    } else if was_sync_muted {
                                                        if st.event == SyncEventKind::Sound
                                                            && st.sound_client_id.as_deref() == Some(ws_cid.as_str())
                                                        {
                                                            muted.set(false);
                                                            auto_muted.set(false);
                                                            if volume() <= 0.001 {
                                                                volume.set(0.7);
                                                                if let Some(v) = video() {
                                                                    v.set_volume(0.7);
                                                                }
                                                            }
                                                            ui.with_mut(|s| s.auto_muted = false);
                                                        }
                                                        if !is_self
                                                            && !ui.peek().native_video
                                                            && !muted()
                                                            && !auto_muted()
                                                        {
                                                            last_sync_unmute_ms.set(now_ms);
                                                        }
                                                        if let Some(v) = video() {
                                                            v.set_muted(muted() || auto_muted());
                                                        }
                                                    }
                                                }
                                                if st.paused || st.waiting || st.members.len() < 2 {
                                                    lag_sec.set(None);
                                                }
                                                if !st.waiting || st.paused || st.event == SyncEventKind::Seek {
                                                    preparing_play.set(None);
                                                }
                                                last_revision.set(st.revision);
                                                sync_state.set(Some(st.clone()));

                                                // Only devices that require prepared video follow the shared stream.
                                                let want_shared_tc = st.force_transcode
                                                    && st.members.len() > 1
                                                    && (!platform::video::supports_native() || force_transcode());
                                                let switch_to_shared = want_shared_tc
                                                    && !ui.peek().transcoded
                                                    && info.peek().is_some()
                                                    && !connecting();
                                                let switch_back_native = !want_shared_tc
                                                    && ui.peek().transcoded
                                                    && platform::video::supports_native()
                                                    && !force_transcode()
                                                    && info.peek().is_some()
                                                    && !connecting();
                                                if switch_to_shared || switch_back_native {
                                                    let at = clock.peek().expected_position(&st, now_ms);
                                                    open_source(at, true);
                                                    continue;
                                                }

                                                let (hold, ui_paused) =
                                                    resolve_pause_on_state(*desired_paused.peek(), &st, &ws_cid);
                                                let was_paused = ui.peek().paused;
                                                desired_paused.set(hold);

                                                // Check whether a slightly lagging viewer should smoothly finish playing up to the remote pause frame.
                                                let mut catching_up_to_pause = false;
                                                if hold
                                                    && !is_self
                                                    && st.event == SyncEventKind::Pause
                                                    && st.pause_catchup
                                                    && !st.waiting
                                                    && info.peek().is_some()
                                                    && !connecting()
                                                    && !awaiting_ready()
                                                {
                                                    if let Some(v) = video() {
                                                        let local_pos = offset() + v.current_time();
                                                        let pause_pos = st.position_sec.max(0.0);
                                                        let gap = pause_pos - local_pos;
                                                        let max_gap = 1.0;
                                                        if !v.paused() && gap > 0.20 && gap <= max_gap {
                                                            catching_up_to_pause = true;
                                                            let cg = *pause_catchup_gen.peek() + 1;
                                                            pause_catchup_gen.set(cg);
                                                            pause_catchup_target.set(Some(pause_pos));
                                                            ui.with_mut(|s| {
                                                                s.paused = true;
                                                                s.status = Some("Догоняем точку паузы…".into());
                                                            });
                                                            let max_ticks =
                                                                (((gap + 1.5) * 1000.0) / 60.0).ceil() as u32;
                                                            spawn(async move {
                                                                for _ in 0..max_ticks.clamp(4, 240) {
                                                                    platform::sleep(60).await;
                                                                    if closing()
                                                                        || *pause_catchup_gen.peek() != cg
                                                                        || pause_catchup_target.peek().is_none()
                                                                        || !*desired_paused.peek()
                                                                    {
                                                                        return;
                                                                    }
                                                                    let Some(v) = video() else { break };
                                                                    let cur = offset() + v.current_time();
                                                                    if v.paused() || cur >= pause_pos - 0.04 {
                                                                        break;
                                                                    }
                                                                }
                                                                if *pause_catchup_gen.peek() == cg
                                                                    && pause_catchup_target.peek().is_some()
                                                                    && *desired_paused.peek()
                                                                {
                                                                    pause_catchup_target.set(None);
                                                                    pause_video();
                                                                    if let Some(v) = video() {
                                                                        if ui.peek().transcoded {
                                                                            if hls_active()
                                                                                && v.buffered_contains(pause_pos)
                                                                            {
                                                                                platform::video::seek_hls_buffered(
                                                                                    pause_pos,
                                                                                );
                                                                            }
                                                                            // Never call `v.set_current_time` on raw continuous fMP4 streams
                                                                            // (`!hls_active`) — Chromium resets `currentTime` to 0 and aborts HTTP.
                                                                        } else {
                                                                            v.set_current_time(pause_pos);
                                                                        }
                                                                    }
                                                                    ui.with_mut(|s| {
                                                                        s.position = pause_pos;
                                                                        s.paused = true;
                                                                        if !sync_state
                                                                            .peek()
                                                                            .as_ref()
                                                                            .is_some_and(|x| x.waiting)
                                                                        {
                                                                            s.status = None;
                                                                        }
                                                                    });
                                                                }
                                                            });
                                                        }
                                                    }
                                                }
                                                if !catching_up_to_pause && pause_catchup_target.peek().is_some() {
                                                    pause_catchup_gen.with_mut(|g| *g += 1);
                                                    pause_catchup_target.set(None);
                                                }

                                                ui.with_mut(|s| {
                                                    s.paused = ui_paused;
                                                    if st.waiting {
                                                        s.waiting = true;
                                                        if !connecting() && s.progress.is_none() {
                                                            s.status = Some(waiting_label(&st));
                                                        }
                                                    } else if !awaiting_ready()
                                                        && !connecting()
                                                        && !catching_up_to_pause
                                                    {
                                                        s.waiting = false;
                                                        s.status = None;
                                                    }
                                                });
                                                if (!is_self && ui_paused != was_paused)
                                                    || (was_paused && !ui_paused && ui.peek().controls)
                                                {
                                                    show_controls();
                                                }
                                                if hold && paused_since_ms().is_none() {
                                                    paused_since_ms.set(Some(now_ms));
                                                }

                                                if let Some(v) = video() {
                                                    if hold {
                                                        if !catching_up_to_pause {
                                                            pause_video();
                                                        }
                                                    } else if !awaiting_ready() && info.peek().is_some() && v.paused() {
                                                        let paused_ms = paused_since_ms().map_or(0, |t| now_ms - t);
                                                        paused_since_ms.set(None);
                                                        if ui.peek().transcoded
                                                            && (v.ended() || paused_ms >= TRANSCODE_PAUSE_RELOAD_MS)
                                                        {
                                                            let target_pos = if st.members.len() > 1 {
                                                                clock.peek().expected_position(&st, now_ms)
                                                            } else {
                                                                offset() + v.current_time()
                                                            };
                                                            open_source(target_pos, true);
                                                        } else {
                                                            let delay_ms = st.start_at_server_ms.map_or(0, |srv_ms| {
                                                                clock.peek().delay_until_server_ms(srv_ms, now_ms)
                                                            });
                                                            let expected_gen = play_gen();
                                                            if delay_ms > 20 {
                                                                spawn(async move {
                                                                    platform::sleep(delay_ms).await;
                                                                    if !closing()
                                                                        && play_gen() == expected_gen
                                                                        && !*desired_paused.peek()
                                                                    {
                                                                        last_play_cmd_ms.set(platform::now_ms());
                                                                        attempt_play(expected_gen, false);
                                                                    }
                                                                });
                                                            } else {
                                                                last_play_cmd_ms.set(platform::now_ms());
                                                                attempt_play(expected_gen, false);
                                                            }
                                                        }
                                                    } else if !hold {
                                                        paused_since_ms.set(None);
                                                    }
                                                } else if !hold {
                                                    paused_since_ms.set(None);
                                                }

                                                if st.event == SyncEventKind::Play && st.waiting {
                                                    let preparing_revision = st.revision;
                                                    preparing_play.set(Some(preparing_revision));
                                                    resume_notice_elapsed.set(None);
                                                    spawn(async move {
                                                        platform::sleep(RESUME_NOTICE_DELAY_MS).await;
                                                        if !closing()
                                                            && *preparing_play.peek() == Some(preparing_revision)
                                                        {
                                                            resume_notice_elapsed.set(Some(preparing_revision));
                                                        }
                                                    });
                                                    let target_pos = st.position_sec;
                                                    if let Some(v) = video() {
                                                        let diff = (offset() + v.current_time() - target_pos).abs();
                                                        if diff > 0.1 && !connecting() && !awaiting_ready() {
                                                            if !ui.peek().transcoded {
                                                                v.set_current_time(target_pos);
                                                            } else if hls_active() && v.buffered_contains(target_pos) {
                                                                platform::video::seek_hls_buffered(target_pos);
                                                            } else {
                                                                load_source(target_pos);
                                                            }
                                                        }
                                                    }
                                                    spawn(async move {
                                                        for _ in 0..24 {
                                                            platform::sleep(50).await;
                                                            if closing()
                                                                || *preparing_play.peek() != Some(preparing_revision)
                                                                || sync_state.peek().as_ref().is_none_or(|s| {
                                                                    !s.waiting
                                                                        || s.paused
                                                                        || (s.position_sec - target_pos).abs() > 0.1
                                                                })
                                                            {
                                                                return;
                                                            }
                                                            if connecting() || awaiting_ready() {
                                                                continue;
                                                            }
                                                            let Some(v) = video() else { continue };
                                                            let pos = offset() + v.current_time();
                                                            let duration = ui.peek().duration;
                                                            if ready_for_room_start(
                                                                pos,
                                                                target_pos,
                                                                duration,
                                                                v.ready_state(),
                                                                v.buffered_ahead(),
                                                            ) {
                                                                sync::send(&SyncClientMsg::Ready {
                                                                    position_sec: pos,
                                                                    duration_sec: duration,
                                                                    file_index: info
                                                                        .peek()
                                                                        .as_ref()
                                                                        .map(|i| i.file_index),
                                                                });
                                                                return;
                                                            }
                                                        }
                                                    });
                                                    continue;
                                                }
                                                if is_self {
                                                    continue;
                                                }

                                                // Remote episode or release switch: reload stream without tearing down WS.
                                                let diff_ep =
                                                    kind == MediaKind::Tv && (st.season, st.episode) != *target.peek();
                                                let diff_rel = st.release.infohash != release.peek().infohash;
                                                if diff_ep || diff_rel {
                                                    target.set((st.season, st.episode));
                                                    release.set(st.release.clone());
                                                    rate.set(st.rate);
                                                    let n_gen = play_gen() + 1;
                                                    play_gen.set(n_gen);
                                                    ws_start_fetch(
                                                        st.season,
                                                        st.episode,
                                                        st.release.clone(),
                                                        st.position_sec,
                                                        n_gen,
                                                    );
                                                    continue;
                                                }

                                                // Remote audio track switch.
                                                if st.event == SyncEventKind::Audio
                                                    && (!personal_audio() || !ui.peek().native_video)
                                                {
                                                    if let Some(i) = info.peek().clone() {
                                                        let target_idx = st
                                                            .audio_track
                                                            .as_deref()
                                                            .and_then(|lbl| i.audio.iter().find(|a| a.label() == lbl))
                                                            .map(|a| a.index);
                                                        if target_idx.is_some() && target_idx != ui.peek().audio_track {
                                                            let at =
                                                                clock.peek().expected_position(&st, platform::now_ms());
                                                            invalidate_prefetch();
                                                            ui.with_mut(|s| s.audio_track = target_idx);
                                                            load_source(at);
                                                            continue;
                                                        }
                                                        if !awaiting_ready() {
                                                            sync::send(&SyncClientMsg::Ready {
                                                                position_sec: ui.peek().position,
                                                                duration_sec: ui.peek().duration,
                                                                file_index: Some(i.file_index),
                                                            });
                                                        }
                                                    }
                                                }

                                                // Remote playback rate switch.
                                                if (rate() - st.rate).abs() > 0.001 {
                                                    rate.set(st.rate);
                                                    if let Some(v) = video() {
                                                        v.set_rate(f64::from(st.rate));
                                                    }
                                                }

                                                // Remote position alignment (Seek / Resumed / Pause).
                                                if info.peek().is_some()
                                                    && !connecting()
                                                    && pause_catchup_target.peek().is_none()
                                                {
                                                    let target_pos =
                                                        clock.peek().expected_position(&st, platform::now_ms());
                                                    let local_pos = video()
                                                        .map(|v| offset() + v.current_time())
                                                        .unwrap_or_else(|| ui.peek().position);
                                                    let diff = (local_pos - target_pos).abs();
                                                    let is_seek = st.event == SyncEventKind::Seek;
                                                    let is_pause = st.event == SyncEventKind::Pause;
                                                    let ack_ready = is_seek;
                                                    let is_align = matches!(
                                                        st.event,
                                                        SyncEventKind::Seek
                                                            | SyncEventKind::Resumed
                                                            | SyncEventKind::Play
                                                            | SyncEventKind::Pause
                                                    );
                                                    if is_align {
                                                        let exact_event = is_pause || is_seek;
                                                        if ui.peek().transcoded {
                                                            let in_hls_buf = hls_active()
                                                                && diff > 0.04
                                                                && (exact_event || diff > 2.5)
                                                                && video()
                                                                    .is_some_and(|v| v.buffered_contains(target_pos));
                                                            // On shared stream, only reload FFmpeg/ring-buffer on explicit seeks or large >10s divergence.
                                                            let min_diff = if exact_event { 0.1 } else { 10.0 };
                                                            if in_hls_buf {
                                                                last_seek_cmd_ms.set(platform::now_ms());
                                                                platform::video::seek_hls_buffered(target_pos);
                                                                ui.with_mut(|s| s.position = target_pos);
                                                                if ack_ready && !awaiting_ready() {
                                                                    let fi = info.peek().as_ref().map(|i| i.file_index);
                                                                    sync::send(&SyncClientMsg::Ready {
                                                                        position_sec: target_pos,
                                                                        duration_sec: ui.peek().duration,
                                                                        file_index: fi,
                                                                    });
                                                                }
                                                            } else if diff > min_diff {
                                                                last_seek_cmd_ms.set(platform::now_ms());
                                                                load_source(target_pos);
                                                            } else if ack_ready && !awaiting_ready() {
                                                                let fi = info.peek().as_ref().map(|i| i.file_index);
                                                                sync::send(&SyncClientMsg::Ready {
                                                                    position_sec: local_pos,
                                                                    duration_sec: ui.peek().duration,
                                                                    file_index: fi,
                                                                });
                                                            }
                                                        } else {
                                                            let min_diff = if exact_event { 0.04 } else { 1.5 };
                                                            if diff > (if exact_event { 0.3 } else { 2.5 }) {
                                                                if let Some(v) = video() {
                                                                    last_seek_cmd_ms.set(platform::now_ms());
                                                                    awaiting_ready.set(true);
                                                                    canplay_seen.set(false);
                                                                    arm_seeking_target(Some(target_pos));
                                                                    v.set_current_time(target_pos);
                                                                    ui.with_mut(|s| s.position = target_pos);
                                                                }
                                                            } else if diff > min_diff {
                                                                if let Some(v) = video() {
                                                                    last_seek_cmd_ms.set(platform::now_ms());
                                                                    v.set_current_time(target_pos);
                                                                    ui.with_mut(|s| s.position = target_pos);
                                                                }
                                                                if ack_ready && !awaiting_ready() {
                                                                    let fi = info.peek().as_ref().map(|i| i.file_index);
                                                                    sync::send(&SyncClientMsg::Ready {
                                                                        position_sec: target_pos,
                                                                        duration_sec: ui.peek().duration,
                                                                        file_index: fi,
                                                                    });
                                                                }
                                                            } else if ack_ready && !awaiting_ready() {
                                                                let fi = info.peek().as_ref().map(|i| i.file_index);
                                                                sync::send(&SyncClientMsg::Ready {
                                                                    position_sec: local_pos,
                                                                    duration_sec: ui.peek().duration,
                                                                    file_index: fi,
                                                                });
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                            SyncServerMsg::PreloadReady {
                                                kind: pk,
                                                tmdb_id: pid,
                                                season: pseason,
                                                episode: pepisode,
                                                infohash,
                                                title,
                                                quality,
                                                voice,
                                            } => {
                                                if pk == kind && pid == id {
                                                    let fallback_title = ui.peek().title.clone();
                                                    let item_title = title.clone().or(Some(fallback_title));
                                                    let now_utc = chrono::Utc::now();
                                                    player_preloads.with_mut(|list| {
                                                        if let Some(existing) = list
                                                            .iter_mut()
                                                            .find(|p| p.infohash.eq_ignore_ascii_case(&infohash))
                                                        {
                                                            if pepisode > 0 && kind == MediaKind::Tv {
                                                                let s_num = pseason.max(1);
                                                                if let Some(ep) =
                                                                    existing.episodes.iter_mut().find(|e| {
                                                                        e.season == s_num && e.episode == pepisode
                                                                    })
                                                                {
                                                                    ep.state = PreloadState::Ready;
                                                                    ep.progress = 1.0;
                                                                    if ep.ready_at.is_none() {
                                                                        ep.ready_at = Some(now_utc);
                                                                    }
                                                                } else {
                                                                    existing.episodes.push(
                                                                        kino_core::PreloadEpisodeItem {
                                                                            season: s_num,
                                                                            episode: pepisode,
                                                                            state: PreloadState::Ready,
                                                                            progress: 1.0,
                                                                            size_bytes: None,
                                                                            episode_name: None,
                                                                            ready_at: Some(now_utc),
                                                                            delete_after: None,
                                                                            watched: false,
                                                                        },
                                                                    );
                                                                }
                                                            } else {
                                                                existing.state = PreloadState::Ready;
                                                                existing.progress = 1.0;
                                                                existing.speed_bps = 0;
                                                                existing.dl_phase = PreloadPhase::Ready;
                                                            }
                                                            if existing
                                                                .title
                                                                .as_deref()
                                                                .is_none_or(|t| t.trim().is_empty())
                                                            {
                                                                existing.title = item_title.clone();
                                                            }
                                                            if existing.quality.is_none() {
                                                                existing.quality = quality.clone();
                                                            }
                                                            if existing.voice.is_none() {
                                                                existing.voice = voice.clone();
                                                            }
                                                        } else {
                                                            let eps = if pepisode > 0 && kind == MediaKind::Tv {
                                                                vec![kino_core::PreloadEpisodeItem {
                                                                    season: pseason.max(1),
                                                                    episode: pepisode,
                                                                    state: PreloadState::Ready,
                                                                    progress: 1.0,
                                                                    size_bytes: None,
                                                                    episode_name: None,
                                                                    ready_at: Some(now_utc),
                                                                    delete_after: None,
                                                                    watched: false,
                                                                }]
                                                            } else {
                                                                Vec::new()
                                                            };
                                                            list.insert(
                                                                0,
                                                                PreloadItem {
                                                                    id: 0,
                                                                    kind,
                                                                    tmdb_id: id,
                                                                    season: pseason,
                                                                    infohash: infohash.clone(),
                                                                    title: item_title.clone(),
                                                                    media_title: None,
                                                                    quality: quality.clone(),
                                                                    voice: voice.clone(),
                                                                    state: PreloadState::Ready,
                                                                    progress: 1.0,
                                                                    speed_bps: 0,
                                                                    dl_phase: PreloadPhase::Ready,
                                                                    size_bytes: None,
                                                                    requested_at: now_utc,
                                                                    ready_at: Some(now_utc),
                                                                    delete_after: None,
                                                                    watched: false,
                                                                    poster_path: None,
                                                                    whole_torrent: pepisode <= 0,
                                                                    episodes: eps,
                                                                    requested_by: None,
                                                                    can_delete: false,
                                                                },
                                                            );
                                                        }
                                                    });
                                                    sync_preloads_ui();
                                                    let matches_ep = kind == MediaKind::Movie
                                                        || pepisode <= 0
                                                        || pepisode == target.peek().1;
                                                    if matches_ep {
                                                        ws_trigger_ready(DiskReadyPrompt {
                                                            infohash: infohash.clone(),
                                                            season: pseason,
                                                            title: item_title,
                                                            quality,
                                                            voice,
                                                        });
                                                    }
                                                }
                                            }
                                            SyncServerMsg::Error { message } => {
                                                ui.with_mut(|s| {
                                                    s.download_note = Some(message);
                                                });
                                            }
                                        }
                                    }
                                    sync::WsBridgeEvent::Error | sync::WsBridgeEvent::Closed => {
                                        sync_connected.set(false);
                                        break;
                                    }
                                }
                            }

                            // Reconnect cleanly with exponential backoff until a fresh ticket arrives.
                            sync_connected.set(false);
                            if room_explicitly_closed {
                                break;
                            }
                            let mut reconnected = false;
                            while ws_gen() == my_ws && !closing() && !room_explicitly_closed {
                                let wait_ms = if tab_hidden() {
                                    backoff_ms.max(4_000)
                                } else {
                                    backoff_ms
                                };
                                platform::sleep(wait_ms).await;
                                if ws_gen() != my_ws || closing() || room_explicitly_closed {
                                    break;
                                }
                                let (rs, re) = *target.peek();
                                let rrel = release.peek().clone();
                                let cur_pos = if !awaiting_ready()
                                    && pending_seek.peek().is_none()
                                    && seeking_target.peek().is_none()
                                {
                                    video()
                                        .map_or_else(|| ui.peek().position, |v| offset() + v.current_time())
                                        .max(0.0)
                                } else {
                                    ui.peek().position
                                };
                                let rejoin_req = SyncJoinRequest {
                                    client_id: ws_cid.clone(),
                                    device: ws_dev.clone(),
                                    kind,
                                    tmdb_id: id,
                                    season: if kind == MediaKind::Tv { rs } else { 0 },
                                    episode: if kind == MediaKind::Tv { re } else { 0 },
                                    release: rrel,
                                    explicit_episode: false,
                                    explicit_release: false,
                                    reconnect_pos: Some(cur_pos),
                                    paused: Some(*desired_paused.peek()),
                                    native: platform::video::supports_native(),
                                };
                                let rejoined = if let (Some(party), false) = (&party, party_closed_fallback) {
                                    match api::join_watch_party(&ws_token, &party.request).await {
                                        Err(e) if e.code == "watch_party_closed" => {
                                            party_closed_fallback = true;
                                            api::sync_join(&ws_token, &rejoin_req).await
                                        }
                                        other => other,
                                    }
                                } else {
                                    api::sync_join(&ws_token, &rejoin_req).await
                                };
                                match rejoined {
                                    Ok(rejoin) => {
                                        clock.with_mut(|c| {
                                            c.seed_from_server(rejoin.state.server_now_ms, platform::now_ms());
                                        });
                                        last_revision.set(rejoin.state.revision);
                                        sync_state.set(Some(rejoin.state.clone()));
                                        let was_sync_muted = ui.peek().is_sync_muted();
                                        ui.with_mut(|s| {
                                            s.sync_members = rejoin.state.members.clone();
                                            s.sync_waiting_for = rejoin.state.waiting_for.clone();
                                            s.sync_sound_client_id = rejoin.state.sound_client_id.clone();
                                        });
                                        let now_sync_muted = ui.peek().is_sync_muted();
                                        if now_sync_muted != was_sync_muted {
                                            if let Some(v) = video() {
                                                v.set_muted(now_sync_muted || muted() || auto_muted());
                                            }
                                        }
                                        let diff_ep = kind == MediaKind::Tv
                                            && (rejoin.state.season, rejoin.state.episode) != *target.peek();
                                        let diff_rel = rejoin.state.release.infohash != release.peek().infohash;
                                        if diff_ep || diff_rel {
                                            target.set((rejoin.state.season, rejoin.state.episode));
                                            release.set(rejoin.state.release.clone());
                                            rate.set(rejoin.state.rate);
                                            let n_gen = play_gen() + 1;
                                            play_gen.set(n_gen);
                                            ws_start_fetch(
                                                rejoin.state.season,
                                                rejoin.state.episode,
                                                rejoin.state.release.clone(),
                                                rejoin.state.position_sec,
                                                n_gen,
                                            );
                                        } else {
                                            let paused_ui = if rejoin.state.members.len() > 1 {
                                                rejoin.state.paused
                                            } else {
                                                *desired_paused.peek() || rejoin.state.paused
                                            };
                                            let hold = paused_ui || rejoin.state.waiting;
                                            desired_paused.set(hold);
                                            ui.with_mut(|s| s.paused = paused_ui);
                                            if hold {
                                                pause_video();
                                            }
                                        }
                                        ticket = rejoin.ticket;
                                        reconnected = true;
                                        break;
                                    }
                                    Err(e)
                                        if (party.is_some() && e.code == "watch_party_closed")
                                            || matches!(
                                                e.code.as_str(),
                                                "watch_party_4k_native_only" | "browser_4k_native_only"
                                            ) =>
                                    {
                                        pause_video();
                                        stop_video_element();
                                        play_gen.set(play_gen() + 1);
                                        desired_paused.set(true);
                                        connecting.set(false);
                                        ui.with_mut(|s| {
                                            s.src.clear();
                                            s.native_video = false;
                                            s.waiting = false;
                                            s.paused = true;
                                            s.status = None;
                                            s.error = Some(e.message);
                                        });
                                        break;
                                    }
                                    Err(_) => {
                                        backoff_ms = (backoff_ms.saturating_mul(2)).min(15_000);
                                    }
                                }
                            }
                            if !reconnected {
                                break;
                            }
                        }
                    });
                }

                start_play_fetch(cur_season, cur_episode, cur_rel, initial_pos, my_gen);
            });
        }
    };
    use_hook({
        let mut begin_playback = begin_playback.clone();
        let refresh_init = refresh_preloads;
        let init_token = token.clone();
        move || {
            begin_playback(true);
            refresh_init(init_token.clone(), false);
        }
    });

    // While connecting or buffering, shows how far the torrent has got instead of a bare spinner;
    // also detects silent `<video>` stalls (e.g. a closed chunked transcode stream) and auto-reloads from the current second.
    {
        let token = token.clone();
        use_future(move || {
            let token = token.clone();
            async move {
                loop {
                    platform::sleep(1_000).await;
                    if closing() {
                        break;
                    }
                    if tab_hidden() {
                        continue;
                    }
                    let (busy, preloaded, is_transcoded, is_native, is_paused, has_err, has_info, cur_pos) = {
                        let s = ui.peek();
                        let waiting_for_peer = sync_state
                            .peek()
                            .as_ref()
                            .is_some_and(|st| st.waiting && !awaiting_ready() && !connecting());
                        (
                            s.error.is_none() && (connecting() || (s.waiting && !waiting_for_peer)),
                            s.preloaded,
                            s.transcoded,
                            s.native_video,
                            s.paused || desired_paused() || waiting_for_peer,
                            s.error.is_some(),
                            info.peek().is_some(),
                            s.position,
                        )
                    };
                    if has_info && !has_err && !connecting() && !is_paused && pending_seek.peek().is_none() {
                        if let Some(v) = video() {
                            let cur_t = offset() + v.current_time();
                            let now_ms = platform::now_ms();
                            let (prev_t, prev_ms) = last_advance();
                            let dur = ui.peek().duration;
                            let is_seeking = seeking_target.peek().is_some();
                            let premature_eof =
                                !is_native && v.ended() && dur.is_some_and(|d| d > 30.0 && cur_t + 12.0 < d);
                            if !premature_eof && (cur_t - prev_t).abs() > 0.15 {
                                last_advance.set((cur_t, now_ms));
                                if auto_reloads() > 0 && now_ms - last_reload_ms() > 3_500 {
                                    auto_reloads.set(0);
                                }
                                let s = ui.peek();
                                let waiting_for_peer = sync_state.peek().as_ref().is_some_and(|st| st.waiting);
                                if !awaiting_ready()
                                    && !v.paused()
                                    && should_clear_buffering_on_time(
                                        s.paused,
                                        desired_paused(),
                                        waiting_for_peer,
                                        s.waiting,
                                        s.status.is_some(),
                                        s.progress.is_some(),
                                    )
                                {
                                    drop(s);
                                    played.set(true);
                                    canplay_seen.set(true);
                                    mark_media_ready();
                                }
                            } else {
                                let stuck_ms = now_ms - prev_ms;
                                let stuck_secs = (stuck_ms / 1000).max(1) as u64;
                                if stuck_ms >= 2_500 && !ui.peek().paused {
                                    let wait_msg = freeze_wait_status_text(
                                        is_seeking,
                                        played(),
                                        preloaded,
                                        is_transcoded,
                                        ui.peek().remux_only,
                                        stuck_secs,
                                    );
                                    ui.with_mut(|s| {
                                        s.waiting = true;
                                        s.status = Some(wait_msg);
                                    });
                                }
                                let max_attempts = if is_native { 3 } else { 2 };
                                let tc_freeze_ms = if hls_active() { 8_000 } else { 4_500 };
                                let silent_freeze = !is_seeking
                                    && !awaiting_ready()
                                    && !ui.peek().waiting
                                    && ((is_transcoded && stuck_ms >= tc_freeze_ms)
                                        || (!is_transcoded && preloaded && stuck_ms >= 6_000));
                                let waiting_stuck = if is_native {
                                    stuck_ms >= if is_seeking { 18_000 } else { 15_000 }
                                } else {
                                    !is_seeking
                                        && (awaiting_ready() || ui.peek().waiting)
                                        && (is_transcoded || preloaded)
                                        && stuck_ms >= 15_000
                                };
                                if premature_eof || silent_freeze || waiting_stuck {
                                    if auto_reloads() < max_attempts {
                                        auto_reloads.set(auto_reloads() + 1);
                                        // Always reconnect at the actual stopped playback position rather than
                                        // jumping forward to a running room clock that drifted ahead during the stall.
                                        let reload_at = if cur_t.is_finite() && cur_t >= 0.0 {
                                            cur_t
                                        } else {
                                            ui.peek().position.max(0.0)
                                        };
                                        last_advance.set((reload_at, now_ms));
                                        arm_seeking_target(None);
                                        open_source(reload_at, true);
                                        continue;
                                    } else {
                                        let msg = frozen_error_message(
                                            premature_eof,
                                            silent_freeze || (is_native && !is_seeking),
                                            preloaded,
                                            is_transcoded,
                                            auto_reloads(),
                                        );
                                        ui.with_mut(|s| {
                                            s.src.clear();
                                            s.native_video = false;
                                            s.subtitles_src = None;
                                            s.status = None;
                                            s.waiting = false;
                                            s.progress = None;
                                            s.error = Some(msg);
                                        });
                                        stop_video_element();
                                        continue;
                                    }
                                }
                            }
                        }
                    }
                    if !busy || !should_poll_stream_progress(connecting(), played(), cur_pos, preloaded) {
                        stall_secs.set(0);
                        if ui.peek().progress.is_some() {
                            ui.with_mut(|s| s.progress = None);
                        }
                        continue;
                    }
                    let key = release.peek().infohash.clone();
                    if let Ok(p) = api::play_progress(&token, &key).await {
                        // The answer may arrive after playback began.
                        let (is_conn, waiting, has_err) = {
                            let s = ui.peek();
                            (connecting(), s.waiting, s.error.is_some())
                        };
                        if !has_err && (is_conn || waiting) {
                            // Fail cleanly instead of spinning forever when no data is arriving after `/api/play`.
                            if !is_conn && waiting && p.loaded_bytes == 0 && p.speed_bps == 0 {
                                let secs = stall_secs() + 1;
                                stall_secs.set(secs);
                                let limit = if p.phase == StreamPhase::Connecting && p.peers == 0 {
                                    45
                                } else {
                                    60
                                };
                                if secs >= limit {
                                    let err_msg = if p.seeders == 0 && p.peers == 0 {
                                        "Не удалось найти раздающих (0 сидов, 0 пиров). Попробуйте другую раздачу или «Скачать заранее».".to_owned()
                                    } else if p.seeders == 0 && p.peers > 0 {
                                        format!("Подключено пиров: {}, но нет сидов с полным файлом и скорость нулевая. Выберите другую раздачу или «Скачать заранее».", p.peers)
                                    } else {
                                        "Раздача не передаёт данные (скорость 0). Попробуйте другую раздачу или «Скачать заранее».".to_owned()
                                    };
                                    sync::send(&SyncClientMsg::Ready {
                                        position_sec: ui.peek().position,
                                        duration_sec: ui.peek().duration,
                                        file_index: info.peek().as_ref().map(|i| i.file_index),
                                    });
                                    ui.with_mut(|s| {
                                        s.src.clear();
                                        s.native_video = false;
                                        s.status = None;
                                        s.waiting = false;
                                        s.progress = None;
                                        s.error = Some(err_msg);
                                    });
                                    stop_video_element();
                                    continue;
                                }
                                if secs >= 10 {
                                    let wait_msg = stall_wait_status(&p, secs);
                                    ui.with_mut(|s| s.status = Some(wait_msg));
                                }
                            } else {
                                stall_secs.set(0);
                            }
                            let shown = (is_conn || p.phase != StreamPhase::Ready).then_some(p);
                            ui.with_mut(|s| s.progress = shown);
                        }
                    }
                }
            }
        });
    }

    // Periodic sync heartbeat + telemetry across devices (without speed/pitch nudging).
    use_future(move || async move {
        let mut last_sync_rate: Option<f64> = None;
        let mut last_seen_rx: i64 = 0;
        let mut missed_pongs: u32 = 0;
        loop {
            platform::sleep(SYNC_TICK_MS).await;
            if closing() {
                break;
            }
            if !sync_connected() {
                last_sync_rate = None;
                last_seen_rx = 0;
                missed_pongs = 0;
                continue;
            }
            if tab_hidden() {
                sync::send(&SyncClientMsg::Ping {
                    client_ms: platform::now_ms(),
                });
                continue;
            }
            let cur_rx = *last_sync_rx_ms.peek();
            if cur_rx != last_seen_rx {
                last_seen_rx = cur_rx;
                missed_pongs = 0;
            } else {
                missed_pongs = missed_pongs.saturating_add(1);
                if missed_pongs >= SYNC_MAX_MISSED_PONGS {
                    sync_connected.set(false);
                    missed_pongs = 0;
                    sync::force_reconnect();
                    continue;
                }
            }
            let now_ms = platform::now_ms();
            sync::send(&SyncClientMsg::Ping { client_ms: now_ms });
            if info.peek().is_none()
                || connecting()
                || awaiting_ready()
                || seeking_target.peek().is_some()
                || pending_seek.peek().is_some()
                || pause_catchup_target.peek().is_some()
                || !played()
                || ui.peek().waiting
            {
                last_sync_rate = None;
                continue;
            }
            let Some(v) = video() else { continue };
            let local_pos = offset() + v.current_time();
            let dur = ui.peek().duration;
            let buffered_sec = v
                .buffered_ahead()
                .filter(|b| b.is_finite() && *b >= 0.0)
                .map(|b| b as f32);
            sync::send(&SyncClientMsg::Telemetry {
                cache: video().map(|v| v.cache_details()),
                rtt_ms: clock.peek().last_rtt_ms,
                buffered_sec,
                transcoded: Some(ui.peek().transcoded),
                reason: last_fallback_reason.peek().clone(),
            });
            sync::send(&SyncClientMsg::Report {
                position_sec: local_pos,
                duration_sec: dur,
                paused: desired_paused(),
                rate: rate(),
            });

            let Some(st) = sync_state.peek().clone() else {
                continue;
            };
            let target_rate = f64::from(st.rate).clamp(0.25, 4.0);
            if last_sync_rate.is_none_or(|r| (r - target_rate).abs() > 0.001) {
                v.set_rate(target_rate);
                last_sync_rate = Some(target_rate);
            }
            if st.members.len() <= 1 || st.waiting || awaiting_ready() || ui.peek().waiting {
                continue;
            }
            if pause_catchup_target.peek().is_some()
                || now_ms - last_seek_cmd_ms() < 5_000
                || now_ms - last_reload_ms() < 10_000
            {
                continue;
            }

            // Only align a paused room. A running room never silently seeks on drift.
            if st.paused {
                let target = st.position_sec.max(0.0);
                if (local_pos - target).abs() > 0.1 {
                    last_seek_cmd_ms.set(now_ms);
                    if !ui.peek().transcoded {
                        v.set_current_time(target);
                    } else if hls_active() && v.buffered_contains(target) {
                        platform::video::seek_hls_buffered(target);
                    }
                }
            }
        }
    });

    let maybe_prefetch_next = {
        let prefetch_token = token.clone();
        let ep_ratings_pf = ep_ratings.clone();
        move |pos: f64, dur: f64, buffered_ahead: Option<f64>| {
            if closing() || kind != MediaKind::Tv || connecting() || awaiting_ready() || !played() || desired_paused() {
                return;
            }
            let can_pf = {
                let s = ui.peek();
                !s.paused && !s.waiting && s.error.is_none() && can_prefetch_next(pos, dur, buffered_ahead, &s.segments)
            };
            if !can_pf {
                return;
            }
            let (season, cur_ep) = *target.peek();
            let server_next = info.peek().as_ref().and_then(|i| i.next);
            let Some((ns, ne)) = next_target_episode(season, cur_ep, server_next, rewatch_mode, &ep_ratings_pf) else {
                return;
            };
            let cur_rel = release.peek().clone();
            let now_ms = platform::now_ms();
            if !needs_prefetch_refresh(
                next_prefetch.peek().as_ref(),
                season,
                cur_ep,
                &cur_rel.infohash,
                ns,
                ne,
                now_ms,
            ) {
                return;
            }

            let need_switch = ns != season || cur_rel.episode > 0;
            let pf_gen = *prefetch_gen.peek() + 1;
            prefetch_gen.set(pf_gen);
            let initial_choice = (!need_switch).then(|| cur_rel.clone());
            next_prefetch.set(Some(NextPrefetch {
                gen: pf_gen,
                from_season: season,
                from_episode: cur_ep,
                from_infohash: cur_rel.infohash,
                next_season: ns,
                next_episode: ne,
                resolved_choice: initial_choice.clone(),
                status: NextPrefetchStatus::InFlight,
            }));

            let tok = prefetch_token.clone();
            let is_mobile = telegram::is_mobile();
            let native = platform::video::supports_native();
            spawn(async move {
                let target_choice = match initial_choice {
                    Some(c) => c,
                    None => {
                        let req = ResolveReleaseRequest {
                            season: ns,
                            episode: ne,
                            is_mobile,
                        };
                        let Ok(res) = api::resolve_release(&tok, kind, id, &req).await else {
                            if !closing() && *prefetch_gen.peek() == pf_gen {
                                next_prefetch.with_mut(|p| {
                                    if let Some(p) = p.as_mut().filter(|p| p.gen == pf_gen) {
                                        p.status = NextPrefetchStatus::Failed;
                                    }
                                });
                            }
                            return;
                        };
                        if closing() || *prefetch_gen.peek() != pf_gen {
                            return;
                        }
                        match resolve_response_to_choice(res) {
                            Some(c) => {
                                next_prefetch.with_mut(|p| {
                                    if let Some(p) = p.as_mut().filter(|p| p.gen == pf_gen) {
                                        p.resolved_choice = Some(c.clone());
                                    }
                                });
                                c
                            }
                            None => {
                                next_prefetch.with_mut(|p| {
                                    if let Some(p) = p.as_mut().filter(|p| p.gen == pf_gen) {
                                        p.status = NextPrefetchStatus::NeedsPicker;
                                    }
                                });
                                return;
                            }
                        }
                    }
                };
                let req = PlayRequest {
                    kind,
                    tmdb_id: id,
                    season: ns,
                    episode: ne,
                    release: target_choice.infohash.clone(),
                    native,
                };
                let res = api::play(&tok, &req).await;
                if closing() || *prefetch_gen.peek() != pf_gen {
                    return;
                }
                next_prefetch.with_mut(|p| {
                    if let Some(p) = p.as_mut().filter(|p| p.gen == pf_gen) {
                        p.status = match res {
                            Ok(play_info) => NextPrefetchStatus::Ready {
                                info: Box::new(play_info),
                                prepared_at_ms: platform::now_ms(),
                            },
                            Err(_) => NextPrefetchStatus::Failed,
                        };
                    }
                });
            });
        }
    };

    let leave_for_release = Callback::new({
        let mut save = save.clone();
        let token = token.clone();
        let client_id = client_id.clone();
        move |(season, episode, position_sec): (i32, i32, f64)| {
            if closing() {
                return;
            }
            closing.set(true);
            clear_disk_ready_prompt();
            invalidate_prefetch();
            ws_gen.set(ws_gen() + 1);
            let mut s = ui.peek().clone();
            if !connecting() && pending_seek.peek().is_none() && seeking_target.peek().is_none() {
                let live_pos = video().map_or(s.position, |v| offset() + v.current_time());
                let party_pos = sync_state
                    .peek()
                    .as_ref()
                    .filter(|st| st.members.len() > 1)
                    .map(|st| clock.peek().expected_position(st, platform::now_ms()));
                let best_pos = if awaiting_ready() {
                    party_pos
                        .into_iter()
                        .chain(Some(live_pos))
                        .filter(|p| p.is_finite() && *p >= 0.0)
                        .fold(s.position, f64::max)
                } else {
                    live_pos
                };
                if best_pos.is_finite() && best_pos >= 0.0 && (played() || best_pos >= 1.0) {
                    s.position = best_pos;
                    ui.with_mut(|st| st.position = best_pos);
                }
            }
            save(false);
            pause_video();
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.waiting = false;
                s.status = None;
            });
            stop_video_element();
            sync::stop(Some(&SyncClientMsg::Leave {
                position_sec: s.position,
                duration_sec: s.duration,
                finished: false,
            }));
            let leave_req = SyncLeaveRequest {
                client_id: client_id.clone(),
                kind,
                tmdb_id: id,
                position_sec: s.position,
                duration_sec: s.duration,
                finished: false,
            };
            let t = token.clone();
            dioxus::core::spawn_forever(async move {
                let _ = api::sync_leave(&t, &leave_req).await;
            });
            on_need_release.call((season, episode, position_sec));
        }
    });

    let mut go_next = {
        let mut save = save.clone();
        let mut begin_playback = begin_playback.clone();
        let start_fetch_next = start_play_fetch.clone();
        let tok_next = token.clone();
        let ep_ratings_next = ep_ratings.clone();
        move || {
            let (season, cur_ep) = *target.peek();
            let server_next = info.peek().as_ref().and_then(|i| i.next);
            let Some((ns, ne)) = next_target_episode(season, cur_ep, server_next, rewatch_mode, &ep_ratings_next)
            else {
                return;
            };
            save(true);
            let was_paused = ui.peek().paused;
            desired_paused.set(false);
            paused_since_ms.set(None);
            ui.with_mut(|s| s.paused = false);
            if was_paused && ui.peek().controls {
                show_controls();
            }
            let cur_rel = release.peek().clone();
            let need_switch = ns != season || cur_rel.episode > 0;
            if !need_switch {
                target.set((ns, ne));
                sync::send(&SyncClientMsg::Episode {
                    season: ns,
                    episode: ne,
                    release: None,
                });
                begin_playback(false);
                return;
            }

            let pf_hit = next_prefetch
                .peek()
                .as_ref()
                .filter(|p| p.matches_source(season, cur_ep, &cur_rel.infohash, ns, ne))
                .cloned();
            if let Some(pf) = &pf_hit {
                if let Some(choice) = pf.resolved_choice.clone() {
                    choices.with_mut(|v| upsert_choice(v, choice.clone()));
                    release.set(choice.clone());
                    target.set((ns, ne));
                    sync::send(&SyncClientMsg::Episode {
                        season: ns,
                        episode: ne,
                        release: Some(choice),
                    });
                    begin_playback(false);
                    return;
                }
                if pf.status == NextPrefetchStatus::NeedsPicker {
                    invalidate_prefetch();
                    leave_for_release.call((ns, ne, 0.0));
                    return;
                }
            }

            let wait_pf_gen = pf_hit
                .filter(|p| p.status == NextPrefetchStatus::InFlight)
                .map(|p| p.gen);
            let my_gen = play_gen() + 1;
            play_gen.set(my_gen);
            connecting.set(true);
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.error = None;
                s.next_available = None;
                s.menu = None;
                s.waiting = false;
                s.progress = None;
                s.status = Some("Подключаемся к раздаче…".into());
            });
            stop_video_element();

            let tok = tok_next.clone();
            let req = ResolveReleaseRequest {
                season: ns,
                episode: ne,
                is_mobile: telegram::is_mobile(),
            };
            let mut start_async = start_fetch_next.clone();
            spawn(async move {
                let mut pre_resolved: Option<Option<ReleaseChoiceUpdate>> = None;
                if let Some(pf_gen) = wait_pf_gen {
                    loop {
                        if play_gen() != my_gen || closing() {
                            return;
                        }
                        let snap = next_prefetch.peek().as_ref().filter(|p| p.gen == pf_gen).cloned();
                        match snap {
                            Some(p) if p.resolved_choice.is_some() => {
                                pre_resolved = Some(p.resolved_choice);
                                break;
                            }
                            Some(p) if p.status == NextPrefetchStatus::NeedsPicker => {
                                pre_resolved = Some(None);
                                break;
                            }
                            Some(p) if p.status == NextPrefetchStatus::InFlight => {
                                platform::sleep(100).await;
                            }
                            _ => break,
                        }
                    }
                }
                let resolved = match pre_resolved {
                    Some(v) => v,
                    None => api::resolve_release(&tok, kind, id, &req)
                        .await
                        .ok()
                        .and_then(resolve_response_to_choice),
                };
                if play_gen() != my_gen || closing() {
                    return;
                }
                if let Some(choice) = resolved {
                    choices.with_mut(|v| upsert_choice(v, choice.clone()));
                    release.set(choice.clone());
                    target.set((ns, ne));
                    sync::send(&SyncClientMsg::Episode {
                        season: ns,
                        episode: ne,
                        release: Some(choice.clone()),
                    });
                    start_async(ns, ne, choice, 0.0, my_gen);
                } else {
                    connecting.set(false);
                    ui.with_mut(|s| s.status = None);
                    leave_for_release.call((ns, ne, 0.0));
                }
            });
        }
    };

    let tracks_token = token.clone();
    let save_tracks = move || {
        let s = ui.peek().clone();
        let label = |list: &[kino_core::MediaTrack], i: Option<i32>| {
            i.and_then(|i| list.iter().find(|t| t.index == i)).map(|t| t.label())
        };
        let t = TracksUpdate {
            audio_track: label(&s.audio, s.audio_track),
            subtitle_track: Some(label(&s.subtitle_tracks, s.subtitle_track).unwrap_or_else(|| "off".into())),
        };
        let token = tracks_token.clone();
        spawn(async move {
            let _ = api::set_tracks(&token, kind, id, &t).await;
        });
    };

    let mut toggle_play = {
        let mut save = save.clone();
        move || {
            let Some(v) = video() else { return };
            let cur_pos = if awaiting_ready() || pending_seek.peek().is_some() {
                ui.peek().position
            } else {
                offset() + v.current_time()
            };
            let (cur_s, cur_e) = *target.peek();
            let st_opt = sync_state
                .peek()
                .as_ref()
                .filter(|st| kind != MediaKind::Tv || (st.season == cur_s && st.episode == cur_e))
                .cloned();
            let waiting_peer = st_opt.as_ref().is_some_and(|st| st.waiting);
            let is_paused_now = ui.peek().paused || (!waiting_peer && (desired_paused() || v.paused()));
            if is_paused_now {
                let now_ms = platform::now_ms();
                let paused_ms = paused_since_ms().map_or(0, |t| now_ms - t);
                let bg_ms = backgrounded_at_ms().map_or(0, |t| now_ms - t);
                let was_hidden = tab_hidden();
                let server_thinks_bg = st_opt.as_ref().is_some_and(|st| {
                    let cid = ui.peek().sync_client_id.clone();
                    st.members.iter().any(|m| m.client_id == cid && m.backgrounded)
                });
                tab_hidden.set(false);
                backgrounded_at_ms.set(None);
                last_play_cmd_ms.set(now_ms);
                pause_catchup_gen.with_mut(|g| *g += 1);
                pause_catchup_target.set(None);
                desired_paused.set(false);
                paused_since_ms.set(None);
                last_advance.set((cur_pos, now_ms));
                auto_reloads.set(0);
                sync_state.with_mut(|st| {
                    if let Some(s) = st.as_mut() {
                        s.paused = false;
                    }
                });
                if was_hidden || server_thinks_bg {
                    sync::send(&SyncClientMsg::Background {
                        backgrounded: false,
                        position_sec: cur_pos,
                    });
                }
                if st_opt.as_ref().is_none_or(|st| st.paused || st.waiting) {
                    sync::send(&SyncClientMsg::Play {
                        position_sec: cur_pos,
                        source: Some("coordinated".into()),
                    });
                }
                if st_opt
                    .as_ref()
                    .is_some_and(|st| st.members.len() > 1 && (st.paused || st.waiting))
                {
                    show_controls();
                    return;
                }
                if !waiting_peer {
                    let sync_expected = st_opt
                        .as_ref()
                        .filter(|st| st.members.len() > 1 && !st.paused && !st.waiting)
                        .map(|st| clock.peek().expected_position(st, now_ms));
                    let hls_can_align_locally = hls_active()
                        && sync_expected.is_some_and(|exp| (cur_pos - exp).abs() > 2.0 && v.buffered_contains(exp));
                    let need_transcode_reload = ui.peek().transcoded
                        && (v.ended()
                            || paused_ms >= TRANSCODE_PAUSE_RELOAD_MS
                            || bg_ms >= TRANSCODE_BACKGROUND_RELOAD_MS
                            || (!hls_can_align_locally
                                && sync_expected.is_some_and(|exp| (cur_pos - exp).abs() > 2.0)));
                    if need_transcode_reload {
                        ui.with_mut(|s| s.paused = false);
                        open_source(sync_expected.unwrap_or(cur_pos), true);
                    } else {
                        if let Some(expected) = sync_expected {
                            if (cur_pos - expected).abs() > 1.5 {
                                if !ui.peek().transcoded {
                                    v.set_current_time(expected);
                                    ui.with_mut(|s| s.position = expected);
                                } else if hls_can_align_locally {
                                    platform::video::seek_hls_buffered(expected);
                                    ui.with_mut(|s| s.position = expected);
                                }
                            }
                        }
                        ui.with_mut(|s| s.paused = false);
                        attempt_play(play_gen(), true);
                    }
                }
                show_controls();
            } else {
                pause_catchup_gen.with_mut(|g| *g += 1);
                pause_catchup_target.set(None);
                desired_paused.set(true);
                paused_since_ms.set(Some(platform::now_ms()));
                sync_state.with_mut(|st| {
                    if let Some(s) = st.as_mut() {
                        s.paused = true;
                    }
                });
                pause_video();
                ui.with_mut(|s| s.paused = true);
                show_controls();
                sync::send(&SyncClientMsg::Pause { position_sec: cur_pos });
                save(false);
            }
        }
    };

    let mut seek_to = move |at: f64| {
        if ui.peek().controls {
            show_controls();
        }
        let s = ui.peek().clone();
        let at = match s.duration {
            Some(d) => at.clamp(0.0, (d - 1.0).max(0.0)),
            None => at.max(0.0),
        };
        auto_reloads.set(0);
        pause_catchup_gen.with_mut(|g| *g += 1);
        pause_catchup_target.set(None);
        last_advance.set((at, platform::now_ms()));
        last_seek_cmd_ms.set(platform::now_ms());
        sync::send(&SyncClientMsg::Seek { position_sec: at });
        if s.transcoded {
            if hls_active() && video().is_some_and(|v| v.buffered_contains(at)) {
                platform::video::seek_hls_buffered(at);
                ui.with_mut(|st| st.position = at);
                sync::set_playback_state(at, ui.peek().duration, played());
            } else {
                load_source(at);
            }
        } else if let Some(v) = video() {
            if !s.native_video && v.ready_state() < 1 {
                let msg = seek_status_text(s.preloaded, s.transcoded, s.remux_only);
                pending_seek.set(Some(at));
                ui.with_mut(|s| {
                    s.position = at;
                    s.waiting = true;
                    s.status = Some(msg.into());
                });
                sync::set_playback_state(at, ui.peek().duration, played());
            } else if (v.current_time() - at).abs() > 0.25 {
                let msg = seek_status_text(s.preloaded, s.transcoded, s.remux_only);
                stall_secs.set(0);
                awaiting_ready.set(true);
                canplay_seen.set(false);
                arm_seeking_target(Some(at));
                v.set_current_time(at);
                ui.with_mut(|s| {
                    s.position = at;
                    s.waiting = true;
                    s.status = Some(msg.into());
                });
                sync::set_playback_state(at, ui.peek().duration, played());
            } else {
                arm_seeking_target(None);
                ui.with_mut(|s| s.position = at);
                sync::set_playback_state(at, ui.peek().duration, played());
                if canplay_seen() || v.ready_state() >= 2 {
                    mark_media_ready();
                }
            }
        }
    };

    let on_video = {
        let mut save = save.clone();
        let mut go_next = go_next.clone();
        let mut maybe_prefetch_next = maybe_prefetch_next.clone();
        let err_token = token.clone();
        let mut mark_media_ready = mark_media_ready;
        let ep_ratings_ev = ep_ratings.clone();
        move |ev: &'static str| {
            let Some(v) = video() else { return };
            let playback = info.peek().as_ref().and_then(|i| i.playback_started_at_ms);
            let running = ev == "time"
                && !v.paused()
                && !ui.peek().waiting
                && !ui.peek().is_sync_muted()
                && !desired_paused()
                && pending_seek.peek().is_none()
                && seeking_target.peek().is_none();
            viewing_meter.with_mut(|meter| {
                meter.observe(
                    playback,
                    platform::now_ms(),
                    offset() + v.current_time(),
                    f64::from(rate()),
                    running,
                )
            });
            match ev {
                "time" => {
                    if pending_seek.peek().is_some() || seeking_target.peek().is_some() {
                        return;
                    }
                    let active_catchup = *pause_catchup_target.peek();
                    if let Some(catchup_pos) = active_catchup {
                        let cur = offset() + v.current_time();
                        if cur >= catchup_pos - 0.04 {
                            pause_catchup_gen.with_mut(|g| *g += 1);
                            pause_catchup_target.set(None);
                            pause_video();
                            ui.with_mut(|s| {
                                s.position = catchup_pos;
                                s.paused = true;
                                if !sync_state.peek().as_ref().is_some_and(|x| x.waiting) {
                                    s.status = None;
                                }
                            });
                            sync::set_playback_state(catchup_pos, ui.peek().duration, played());
                            return;
                        }
                    }
                    if awaiting_ready() {
                        if !desired_paused() && !v.paused() && v.ready_state() >= 2 && v.current_time() > 0.1 {
                            played.set(true);
                            canplay_seen.set(true);
                            mark_media_ready();
                        } else {
                            return;
                        }
                    }
                    let pos = offset() + v.current_time();
                    if (pos - last_advance.peek().0).abs() > 0.12 || ui.peek().waiting || ui.peek().status.is_some() {
                        last_advance.set((pos, platform::now_ms()));
                        let waiting_for_peer = sync_state.peek().as_ref().is_some_and(|st| st.waiting);
                        let s = ui.peek();
                        if !connecting()
                            && !v.paused()
                            && should_clear_buffering_on_time(
                                s.paused,
                                desired_paused(),
                                waiting_for_peer,
                                s.waiting,
                                s.status.is_some(),
                                s.progress.is_some(),
                            )
                        {
                            drop(s);
                            played.set(true);
                            canplay_seen.set(true);
                            mark_media_ready();
                        }
                    }
                    let direct_len = (!ui.peek().transcoded && v.duration().is_finite()).then(|| v.duration());
                    let mut eff_dur = ui.peek().duration;
                    ui.with_mut(|s| {
                        s.position = pos;
                        if s.duration.is_none() {
                            s.duration = direct_len;
                            eff_dur = s.duration;
                        }
                    });
                    sync::set_playback_state(pos, eff_dur, played());
                    if (pos - last_saved()).abs() >= SAVE_EVERY {
                        save(false);
                    }
                    if let Some(dur) = eff_dur {
                        maybe_prefetch_next(pos, dur, v.buffered_ahead());
                    }
                }
                "metadata" => {
                    if !ui.peek().native_video {
                        apply_web_scale(*saved_scale.peek());
                    }
                    // For shared room streams, refresh exact start offset right after `<video>` receives
                    // the stream init box so `offset` matches the exact fragment delivered by the server.
                    if ui.peek().transcoded {
                        if let Some(meta_url) = active_meta_url.peek().clone() {
                            let expected_play_gen = play_gen();
                            let expected_meta_gen = *meta_fetch_gen.peek();
                            spawn(async move {
                                if let Ok(meta) = api::stream_start_meta(&meta_url).await {
                                    if !closing()
                                        && play_gen() == expected_play_gen
                                        && *meta_fetch_gen.peek() == expected_meta_gen
                                        && ui.peek().transcoded
                                        && meta.actual_start_sec.is_finite()
                                        && meta.actual_start_sec >= 0.0
                                        && (meta.actual_start_sec - offset()).abs() > 0.02
                                    {
                                        offset.set(meta.actual_start_sec);
                                        sync::set_stream_offset(meta.actual_start_sec);
                                        if let Some(v) = video() {
                                            let exact_pos = meta.actual_start_sec + v.current_time();
                                            ui.with_mut(|s| s.position = exact_pos);
                                        }
                                    }
                                }
                            });
                        }
                    }
                    if let Some(at) = pending_seek.take() {
                        if (v.current_time() - at).abs() > 0.25 {
                            canplay_seen.set(false);
                            arm_seeking_target(Some(at));
                            v.set_current_time(at);
                        } else {
                            arm_seeking_target(None);
                        }
                    }
                    // A new source starts at normal speed and full volume.
                    if (rate() - 1.0).abs() > 0.001 {
                        v.set_rate(f64::from(rate()));
                    }
                    v.set_volume(f64::from(volume()));
                    v.set_muted(muted() || auto_muted() || ui.peek().is_sync_muted());
                    if desired_paused() {
                        pause_video();
                    }
                    if pending_seek.peek().is_none()
                        && seeking_target.peek().is_none()
                        && (canplay_seen() || v.ready_state() >= 2)
                    {
                        mark_media_ready();
                    }
                }
                "seeked" => {
                    arm_seeking_target(None);
                    if pending_seek.peek().is_none() && (canplay_seen() || v.ready_state() >= 2) {
                        mark_media_ready();
                    }
                }
                "canplay" => {
                    canplay_seen.set(true);
                    if let Some(tgt) = seeking_target() {
                        if (v.current_time() - tgt).abs() < 2.5 {
                            arm_seeking_target(None);
                        }
                    }
                    if pending_seek.peek().is_none() && seeking_target.peek().is_none() {
                        mark_media_ready();
                    }
                }
                "stalled" => {
                    if !desired_paused()
                        && !closing()
                        && !awaiting_ready()
                        && should_show_stalled_overlay(v.paused(), v.ready_state(), v.buffered_ahead())
                    {
                        let already_played = played();
                        ui.with_mut(|s| {
                            s.waiting = true;
                            if s.status.is_none() {
                                let msg = buffering_status_text(
                                    true,
                                    already_played,
                                    s.preloaded,
                                    s.transcoded,
                                    s.remux_only,
                                );
                                s.status = Some(msg.into());
                            }
                        });
                    }
                }
                "waiting" => {
                    let already_played = played();
                    ui.with_mut(|s| {
                        s.waiting = true;
                        if s.status.is_none() {
                            let msg =
                                buffering_status_text(false, already_played, s.preloaded, s.transcoded, s.remux_only);
                            s.status = Some(msg.into());
                        }
                    });
                    if !awaiting_ready()
                        && already_played
                        && !desired_paused()
                        && sync_state.peek().as_ref().is_some_and(|st| st.members.len() > 1)
                    {
                        let my_wgen = waiting_gen() + 1;
                        waiting_gen.set(my_wgen);
                        spawn(async move {
                            platform::sleep(600).await;
                            if waiting_gen() == my_wgen
                                && ui.peek().waiting
                                && !awaiting_ready()
                                && !desired_paused()
                                && !closing()
                            {
                                sync::send(&SyncClientMsg::Buffering {
                                    position_sec: ui.peek().position,
                                });
                            }
                        });
                    }
                }
                "playing" => {
                    if !ui.peek().native_video {
                        apply_web_scale(*saved_scale.peek());
                    }
                    last_advance.set((offset() + v.current_time(), platform::now_ms()));
                    played.set(true);
                    native_open_retries.set(0);
                    canplay_seen.set(true);
                    arm_seeking_target(None);
                    pending_seek.set(None);
                    mark_media_ready();
                }
                "play" => {
                    if closing() || awaiting_ready() {
                        return;
                    }
                    if desired_paused() {
                        let waiting_peer = sync_state.peek().as_ref().is_some_and(|st| st.waiting);
                        if waiting_peer {
                            pause_video();
                            return;
                        }
                        if sync_state.peek().as_ref().is_some_and(|st| st.paused) {
                            let now_ms = platform::now_ms();
                            let in_party = sync_state.peek().as_ref().is_some_and(|st| st.members.len() > 1);
                            if should_ignore_external_play(
                                now_ms,
                                last_visible_ms(),
                                tab_hidden(),
                                ui.peek().native_video,
                                in_party,
                            ) {
                                pause_video();
                                ui.with_mut(|s| s.paused = true);
                                return;
                            }
                            // External play trigger (e.g. MediaSession / headphone button).
                            desired_paused.set(false);
                            sync::send(&SyncClientMsg::Play {
                                position_sec: offset() + v.current_time(),
                                source: Some(if in_party { "coordinated" } else { "media_event" }.into()),
                            });
                            if in_party {
                                pause_video();
                                return;
                            }
                        }
                    }
                    let was_paused = ui.peek().paused;
                    ui.with_mut(|s| s.paused = false);
                    if was_paused {
                        show_controls();
                    }
                }
                "pause" => {
                    if closing()
                        || v.ended()
                        || awaiting_ready()
                        || seeking_target.peek().is_some()
                        || pending_seek.peek().is_some()
                    {
                        return;
                    }
                    let pos = offset() + v.current_time();
                    if let Some(d) = ui.peek().duration {
                        if d > 0.0 && d - pos < 0.8 {
                            return;
                        }
                    }
                    if desired_paused() {
                        let paused_state = sync_state.peek().as_ref().is_none_or(|st| st.paused);
                        ui.with_mut(|s| s.paused = paused_state);
                        return;
                    }
                    if platform::now_ms() - last_sync_unmute_ms() < 800 {
                        // Browser blocked unmuting without a local user gesture: keep playing muted
                        // with the "Включить звук" prompt instead of pausing synchronized peers.
                        auto_muted.set(true);
                        v.set_muted(true);
                        ui.with_mut(|s| s.auto_muted = true);
                        attempt_play(play_gen(), false);
                        return;
                    }
                    if !v.paused()
                        || platform::now_ms() - last_prog_pause_ms() < 600
                        || should_ignore_external_pause(
                            platform::now_ms(),
                            last_play_cmd_ms(),
                            ui.peek().waiting,
                            tab_hidden(),
                        )
                    {
                        return;
                    }
                    // External pause trigger (e.g. MediaSession / headphone disconnect).
                    desired_paused.set(true);
                    paused_since_ms.set(Some(platform::now_ms()));
                    sync_state.with_mut(|st| {
                        if let Some(s) = st.as_mut() {
                            s.paused = true;
                        }
                    });
                    ui.with_mut(|s| s.paused = true);
                    show_controls();
                    sync::send(&SyncClientMsg::Pause { position_sec: pos });
                    save(false);
                }
                "ended" => {
                    arm_seeking_target(None);
                    pending_seek.set(None);
                    pause_catchup_target.set(None);
                    let pos = offset() + v.current_time();
                    if ui.peek().transcoded
                        && ui.peek().duration.is_some_and(|d| d > 30.0 && pos + 12.0 < d)
                        && auto_reloads() < 2
                    {
                        auto_reloads.set(auto_reloads() + 1);
                        let now_ms = platform::now_ms();
                        let reload_at = sync_state
                            .peek()
                            .as_ref()
                            .filter(|st| st.members.len() > 1)
                            .map_or(pos, |st| clock.peek().expected_position(st, now_ms));
                        last_advance.set((reload_at, now_ms));
                        open_source(reload_at, true);
                        return;
                    }
                    save(true);
                    let (cur_s, cur_e) = *target.peek();
                    let s_next = info.peek().as_ref().and_then(|i| i.next);
                    if next_target_episode(cur_s, cur_e, s_next, rewatch_mode, &ep_ratings_ev).is_some() {
                        go_next();
                    } else {
                        desired_paused.set(true);
                        ui.with_mut(|s| s.paused = true);
                        show_controls();
                    }
                }
                "scale" => {
                    if saved_scale.peek().is_none() {
                        active_scale.set(scale_from_code(platform::video::native_scale_mode()));
                    }
                }
                "next" => {
                    let (cur_s, cur_e) = *target.peek();
                    let s_next = info.peek().as_ref().and_then(|i| i.next);
                    if next_target_episode(cur_s, cur_e, s_next, rewatch_mode, &ep_ratings_ev).is_some() {
                        go_next();
                    }
                }
                "closed" => {
                    close_requested.set(true);
                }
                "error" => {
                    arm_seeking_target(None);
                    pending_seek.set(None);
                    pause_catchup_target.set(None);
                    let err_kind = video().map_or(VideoErrorKind::Unknown, |v| v.error_kind());
                    let s = ui.peek().clone();
                    if s.src.is_empty() {
                        return;
                    }
                    if !s.transcoded {
                        let already_played = played();
                        if should_retry_native_on_error(
                            s.native_video,
                            err_kind,
                            already_played,
                            auto_reloads(),
                            native_open_retries(),
                        ) {
                            if already_played {
                                // Native player already decoded frames earlier (codec is supported);
                                // recover from dropped idle/post-background HTTP stream natively without forcing transcode.
                                auto_reloads.set(auto_reloads() + 1);
                                last_advance.set((s.position, platform::now_ms()));
                                open_source(s.position, true);
                            } else {
                                // Transient early error while opening the direct stream: retry briefly
                                // before escalating the entire Watch Party room to server streaming.
                                let attempt = native_open_retries() + 1;
                                native_open_retries.set(attempt);
                                let expected_gen = play_gen();
                                let retry_pos = s.position;
                                ui.with_mut(|st| {
                                    st.waiting = true;
                                    st.status = Some(format!(
                                        "Повторяем подключение к прямому потоку (попытка {attempt} из {MAX_NATIVE_EARLY_RETRIES})…"
                                    ));
                                });
                                spawn(async move {
                                    platform::sleep(600 * attempt).await;
                                    if !closing()
                                        && play_gen() == expected_gen
                                        && ui.peek().native_video
                                        && !ui.peek().transcoded
                                    {
                                        last_advance.set((retry_pos, platform::now_ms()));
                                        open_source(retry_pos, true);
                                    }
                                });
                            }
                        } else {
                            // The client could not decode or open the file after retries: let the server handle it.
                            let reason = format!(
                                "native_fallback:{err_kind:?}:played={already_played}:retries={}",
                                native_open_retries()
                            );
                            let remux_only = info.peek().as_ref().is_some_and(|i| i.copy_video);
                            let fallback_msg = if remux_only {
                                match err_kind {
                                    VideoErrorKind::Decode => {
                                        "Сбой декодирования на устройстве — переключаем на общий поток…"
                                    }
                                    VideoErrorKind::NotSupported => {
                                        "Устройство не поддерживает формат видео — переключаем на общий поток…"
                                    }
                                    _ => "Не удалось открыть прямой поток — переключаем на общий поток…",
                                }
                            } else {
                                match err_kind {
                                    VideoErrorKind::Decode => {
                                        "Сбой декодирования на устройстве — включаем перекодирование…"
                                    }
                                    VideoErrorKind::NotSupported => {
                                        "Устройство не поддерживает формат видео — включаем перекодирование…"
                                    }
                                    _ => "Не удалось открыть прямой поток — пробуем перекодирование…",
                                }
                            };
                            last_fallback_reason.set(Some(reason.clone()));
                            force_transcode.set(true);
                            sync::send(&SyncClientMsg::Telemetry {
                                cache: video().map(|v| v.cache_details()),
                                rtt_ms: clock.peek().last_rtt_ms,
                                buffered_sec: None,
                                transcoded: Some(true),
                                reason: Some(reason),
                            });
                            load_source(s.position);
                            ui.with_mut(|st| st.status = Some(fallback_msg.into()));
                        }
                    } else {
                        let my_gen = play_gen();
                        let t = err_token.clone();
                        let key = release.peek().infohash.clone();
                        let preloaded = s.preloaded;
                        let transcoded = s.transcoded;
                        sync::send(&SyncClientMsg::Ready {
                            position_sec: s.position,
                            duration_sec: s.duration,
                            file_index: info.peek().as_ref().map(|i| i.file_index),
                        });
                        ui.with_mut(|s| {
                            s.src.clear();
                            s.native_video = false;
                            s.subtitles_src = None;
                            s.waiting = false;
                            s.progress = None;
                            s.status = Some("Проверяем состояние потока и раздачи…".into());
                        });
                        stop_video_element();
                        spawn(async move {
                            let check = if preloaded {
                                StreamCheckOutcome::Preloaded
                            } else {
                                match api::play_progress(&t, &key).await {
                                    Ok(p) if p.peers > 0 || p.loaded_bytes > 0 => StreamCheckOutcome::AliveWithPeers {
                                        peers: p.peers,
                                        seeders: p.seeders,
                                        speed_bps: p.speed_bps,
                                    },
                                    Ok(_) => StreamCheckOutcome::NoPeers,
                                    Err(_) => StreamCheckOutcome::CheckFailed,
                                }
                            };
                            if play_gen() != my_gen || closing() {
                                return;
                            }
                            let msg = playback_error_message(err_kind, preloaded, transcoded, check);
                            ui.with_mut(|s| {
                                s.status = None;
                                s.error = Some(msg);
                            });
                        });
                    }
                }
                _ => {}
            }
        }
    };
    let on_video = use_callback(on_video);
    platform::video::use_native_events(on_video);

    let finish_close = Callback::new({
        let mut save = save.clone();
        let token = token.clone();
        let client_id = client_id.clone();
        move |to_title: bool| {
            if closing() {
                return;
            }
            let from_pop = !to_title && telegram::in_popstate();
            closing.set(true);
            clear_disk_ready_prompt();
            invalidate_prefetch();
            ws_gen.set(ws_gen() + 1);
            let mut s = ui.peek().clone();
            if !connecting() && pending_seek.peek().is_none() && seeking_target.peek().is_none() {
                let live_pos = video().map_or(s.position, |v| offset() + v.current_time());
                let party_pos = sync_state
                    .peek()
                    .as_ref()
                    .filter(|st| st.members.len() > 1)
                    .map(|st| clock.peek().expected_position(st, platform::now_ms()));
                let best_pos = if awaiting_ready() {
                    party_pos
                        .into_iter()
                        .chain(Some(live_pos))
                        .filter(|p| p.is_finite() && *p >= 0.0)
                        .fold(s.position, f64::max)
                } else {
                    live_pos
                };
                if best_pos.is_finite() && best_pos >= 0.0 && (played() || best_pos >= 1.0) {
                    s.position = best_pos;
                    ui.with_mut(|st| st.position = best_pos);
                }
            }
            save(false);
            pause_video();
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.waiting = false;
                s.status = None;
            });
            stop_video_element();
            sync::stop(Some(&SyncClientMsg::Leave {
                position_sec: s.position,
                duration_sec: s.duration,
                finished: false,
            }));
            let leave_req = SyncLeaveRequest {
                client_id: client_id.clone(),
                kind,
                tmdb_id: id,
                position_sec: s.position,
                duration_sec: s.duration,
                finished: false,
            };
            let t = token.clone();
            // Detach HTTP leave so a slow/offline network never traps the user on a black screen.
            dioxus::core::spawn_forever(async move {
                let _ = api::sync_leave(&t, &leave_req).await;
            });
            if to_title {
                on_title.call(());
            } else {
                on_close.call(from_pop);
            }
        }
    });
    let close = Callback::new(move |_: ()| finish_close.call(false));
    use_effect(move || {
        if close_requested() {
            close_requested.set(false);
            finish_close.call(false);
        }
    });
    let open_title = Callback::new(move |_: ()| finish_close.call(true));

    // On a phone in Telegram the film takes the whole screen, and Telegram's Back closes it.
    use_hook(|| {
        if telegram::is_mobile() {
            telegram::set_fullscreen(true);
        }
        std::rc::Rc::new(FullscreenGuard)
    });
    // Films are watched sideways: the phone turns, the bars go.
    use_hook(|| {
        platform::player_mode(true);
        std::rc::Rc::new(PlayerModeGuard)
    });
    use_hook(show_controls);

    let step_frame = move |forward: bool| {
        if info.peek().is_none() || connecting() {
            return;
        }
        let s = ui.peek().clone();
        let cur_pos = if !awaiting_ready() && pending_seek.peek().is_none() && seeking_target.peek().is_none() {
            video().map_or(s.position, |v| offset() + v.current_time()).max(0.0)
        } else {
            s.position.max(0.0)
        };
        let now_ms = platform::now_ms();
        if !desired_paused() {
            desired_paused.set(true);
            paused_since_ms.set(Some(now_ms));
            sync_state.with_mut(|st| {
                if let Some(st) = st.as_mut() {
                    st.paused = true;
                }
            });
            pause_video();
            ui.with_mut(|st| st.paused = true);
            sync::send(&SyncClientMsg::Pause { position_sec: cur_pos });
        }
        let at = frame_step_target(cur_pos, s.duration, forward);
        last_advance.set((at, now_ms));
        last_seek_cmd_ms.set(now_ms);
        sync::send(&SyncClientMsg::Seek { position_sec: at });
        if s.transcoded {
            if hls_active() && video().is_some_and(|v| v.buffered_contains(at)) {
                platform::video::seek_hls_buffered(at);
                ui.with_mut(|st| st.position = at);
                sync::set_playback_state(at, ui.peek().duration, played());
            } else {
                load_source(at);
            }
        } else if let Some(v) = video() {
            if !s.native_video && v.ready_state() < 1 {
                pending_seek.set(Some(at));
            } else {
                v.set_current_time(at);
            }
            ui.with_mut(|st| st.position = at);
            sync::set_playback_state(at, ui.peek().duration, played());
        }
    };

    // Jump by seconds from the current place (double tap, buttons, keyboard).
    let mut flash_jump = move |forward: bool| {
        let cur =
            if !connecting() && !awaiting_ready() && pending_seek.peek().is_none() && seeking_target.peek().is_none() {
                video()
                    .map_or_else(|| ui.peek().position, |v| offset() + v.current_time())
                    .max(0.0)
            } else {
                ui.peek().position.max(0.0)
            };
        seek_to(cur + if forward { 10.0 } else { -10.0 });
        let n = flash_gen() + 1;
        flash_gen.set(n);
        ui.with_mut(|s| {
            let total = match s.flash {
                Some((f, secs)) if f == forward => secs + 10,
                _ => 10,
            };
            s.flash = Some((forward, total));
        });
        spawn(async move {
            platform::sleep(700).await;
            if flash_gen() == n {
                ui.with_mut(|s| s.flash = None);
            }
        });
    };

    let mut set_vol = {
        let mut switch_sync_sound = switch_sync_sound.clone();
        let self_cid = client_id.clone();
        move |v: f32| {
            let clamped = v.clamp(0.0, 1.0);
            volume.set(clamped);
            let is_muted = clamped <= 0.001;
            muted.set(is_muted);
            let reclaim_sync = !is_muted && ui.peek().is_sync_muted();
            if reclaim_sync {
                switch_sync_sound(self_cid.clone());
            }
            if let Some(vid) = video() {
                vid.set_volume(f64::from(clamped));
                vid.set_muted(is_muted || (!reclaim_sync && ui.peek().is_sync_muted()));
            }
            show_controls();
        }
    };
    let mut toggle_mute = {
        let mut switch_sync_sound = switch_sync_sound.clone();
        let self_cid = client_id.clone();
        move || {
            if ui.peek().is_sync_muted() {
                switch_sync_sound(self_cid.clone());
                return;
            }
            if auto_muted() {
                unmute_auto();
                show_controls();
                return;
            }
            let next = !muted();
            muted.set(next);
            if !next && volume() <= 0.001 {
                volume.set(0.7);
                if let Some(vid) = video() {
                    vid.set_volume(0.7);
                }
            }
            if let Some(vid) = video() {
                vid.set_muted(next);
            }
            show_controls();
        }
    };
    let mut toggle_fullscreen = move || {
        platform::toggle_fullscreen();
        if ui.peek().controls {
            show_controls();
        }
    };
    let mut toggle_scale = {
        let key = title_scale_key.clone();
        move || {
            let current = match saved_scale() {
                Some(s) => s,
                None => active_scale(),
            };
            let next = current.toggle();
            user_touched_scale.set(true);
            saved_scale.set(Some(next));
            active_scale.set(next);
            if platform::video::supports_native() {
                platform::video::native_set_scale(scale_code(next));
            }
            apply_web_scale(Some(next));
            let encoded = scales_cache.with_mut(|entries| upsert_saved_scale(entries, &key, next));
            platform::storage_set(SCALE_STORAGE_KEY, &encoded);
            on_scale.call(next);
            show_controls();
        }
    };

    // Load per-title video scale (DB takes precedence; localStorage acts as fallback/cache)
    // and track HTML `<video>` aspect fit.
    {
        let key = title_scale_key.clone();
        use_hook(move || {
            spawn(async move {
                let mut entries = platform::storage_get(SCALE_STORAGE_KEY)
                    .await
                    .map(|raw| decode_saved_scales(&raw))
                    .unwrap_or_default();
                if user_touched_scale() {
                    if let Some(picked) = *saved_scale.peek() {
                        let encoded = upsert_saved_scale(&mut entries, &key, picked);
                        scales_cache.set(entries);
                        platform::storage_set(SCALE_STORAGE_KEY, &encoded);
                    } else {
                        scales_cache.set(entries);
                    }
                    return;
                }
                if let Some(s) = db_scale {
                    let encoded = upsert_saved_scale(&mut entries, &key, s);
                    scales_cache.set(entries);
                    platform::storage_set(SCALE_STORAGE_KEY, &encoded);
                    return;
                }
                let loaded = lookup_saved_scale(&entries, &key);
                scales_cache.set(entries);
                if let Some(s) = loaded {
                    saved_scale.set(Some(s));
                    active_scale.set(s);
                    if platform::video::supports_native() {
                        platform::video::native_set_scale(scale_code(s));
                    }
                    apply_web_scale(Some(s));
                }
            });
        });
    }
    use_hook(move || {
        let initial_js_mode = match db_scale {
            Some(VideoScale::FitWidth) => "width",
            Some(VideoScale::FitHeight) => "height",
            None => "auto",
        };
        spawn(async move {
            let track_window_aspect = cfg!(all(target_os = "windows", feature = "desktop", not(feature = "mobile")));
            let mut bridge = dioxus::document::eval(&format!(
                "if (window.__kinoPlayerScaleStop) {{ try {{ window.__kinoPlayerScaleStop(); }} catch (e) {{}} }}
                 window.__kinoVideoScaleMode = window.__kinoVideoScaleMode || '{initial_js_mode}';
                 var lastSent = '';
                 var lastAspect = 0;
                 var aspectVideo = null;
                 var ro = null;
                 var observed = false;
                 var ensureObs = function() {{
                   if (ro && !observed) {{
                     var p = document.querySelector('.player');
                     if (p) {{ ro.observe(p); observed = true; }}
                   }}
                 }};
                 var sync = function() {{
                   ensureObs();
                   var mode = window.__kinoVideoScaleMode || 'auto';
                   var v = document.getElementById('kino-video');
                   if (aspectVideo !== v) {{
                     aspectVideo = v;
                     lastAspect = 0;
                   }}
                   if (!v || v.tagName !== 'VIDEO') return;
                   var vw = v.videoWidth || 0;
                   var vh = v.videoHeight || 0;
                   var cw = v.clientWidth || 0;
                   var ch = v.clientHeight || 0;
                   var fit = 'contain';
                   var eff = mode === 'height' ? 'height' : 'width';
                   if (vw > 0 && vh > 0 && cw > 0 && ch > 0) {{
                     var vr = vw / vh;
                     var cr = cw / ch;
                     if (mode === 'width') {{
                       eff = 'width';
                       fit = (vr < cr - 0.01) ? 'cover' : 'contain';
                     }} else if (mode === 'height') {{
                       eff = 'height';
                       fit = (vr > cr + 0.01) ? 'cover' : 'contain';
                     }} else {{
                       eff = (vr >= cr) ? 'width' : 'height';
                       fit = 'contain';
                     }}
                   }}
                   if (v.style.objectFit !== fit) v.style.objectFit = fit;
                   var scale = mode === 'auto' && eff !== lastSent ? eff : null;
                   var aspect = {track_window_aspect} && vw > 0 && vh > 0 ? vw / vh : 0;
                   if (scale || aspect !== lastAspect) {{
                     if (scale) lastSent = scale;
                     lastAspect = aspect;
                     dioxus.send([scale, aspect]);
                   }}
                 }};
                 window.__kinoSyncVideoScale = sync;
                 var onMeta = function(e) {{
                   if (e && e.target && e.target.id === 'kino-video') sync();
                 }};
                 var onResize = function() {{
                   sync();
                   if (typeof requestAnimationFrame === 'function') requestAnimationFrame(sync);
                 }};
                 var onOrientation = function() {{
                   onResize();
                   setTimeout(sync, 120);
                 }};
                 document.addEventListener('loadedmetadata', onMeta, true);
                 document.addEventListener('loadeddata', onMeta, true);
                 document.addEventListener('resize', onMeta, true);
                 document.addEventListener('fullscreenchange', onOrientation);
                 document.addEventListener('webkitfullscreenchange', onOrientation);
                 window.addEventListener('resize', onResize);
                 window.addEventListener('orientationchange', onOrientation);
                 if (window.visualViewport) window.visualViewport.addEventListener('resize', onResize);
                 if (typeof ResizeObserver === 'function') {{
                   ro = new ResizeObserver(function() {{ sync(); }});
                 }}
                 sync();
                 if (typeof requestAnimationFrame === 'function') requestAnimationFrame(sync);
                 window.__kinoPlayerScaleStop = function() {{
                   document.removeEventListener('loadedmetadata', onMeta, true);
                   document.removeEventListener('loadeddata', onMeta, true);
                   document.removeEventListener('resize', onMeta, true);
                   document.removeEventListener('fullscreenchange', onOrientation);
                   document.removeEventListener('webkitfullscreenchange', onOrientation);
                   window.removeEventListener('resize', onResize);
                   window.removeEventListener('orientationchange', onOrientation);
                   if (window.visualViewport) window.visualViewport.removeEventListener('resize', onResize);
                   if (ro) ro.disconnect();
                   delete window.__kinoSyncVideoScale;
                   delete window.__kinoVideoScaleMode;
                 }};"
            ));
            while let Ok((eff, _aspect)) = bridge.recv::<(Option<String>, f64)>().await {
                #[cfg(all(target_os = "windows", feature = "desktop", not(feature = "mobile")))]
                if !ui.peek().native_video {
                    platform::player_window::set_aspect(_aspect);
                }
                if saved_scale.peek().is_none() {
                    if let Some(s) = eff.as_deref().and_then(VideoScale::parse) {
                        active_scale.set(s);
                    }
                }
            }
        });
        std::rc::Rc::new(ScaleGuard)
    });

    // Preserve exact playback position when the browser tab/app goes to background, keep Watch Party
    // membership alive while minimized, and recover cleanly on returning to foreground.
    {
        let vis_token = token.clone();
        let vis_build = build_progress_update.clone();
        let mut vis_mark_ready = mark_media_ready;
        use_hook(move || {
            spawn(async move {
                let mut bridge = dioxus::document::eval(
                    "if (window.__kinoPlayerVisibilityStop) { try { window.__kinoPlayerVisibilityStop(); } catch (e) {} }
                     var last = document.hidden ? 'hidden' : 'visible';
                     var onVis = function() {
                       var cur = document.hidden ? 'hidden' : 'visible';
                       if (cur !== last) {
                         last = cur;
                         dioxus.send(cur);
                       }
                     };
                     var onHide = function() {
                       if (last !== 'hidden') {
                         last = 'hidden';
                         dioxus.send('hidden');
                       }
                     };
                     document.addEventListener('visibilitychange', onVis);
                     window.addEventListener('pagehide', onHide);
                     window.__kinoPlayerVisibilityStop = function() {
                       document.removeEventListener('visibilitychange', onVis);
                       window.removeEventListener('pagehide', onHide);
                       delete window.__kinoPlayerVisibilityStop;
                     };
                     if (document.hidden) dioxus.send('hidden');",
                );
                while let Ok(state) = bridge.recv::<String>().await {
                    if closing() {
                        break;
                    }
                    match state.as_str() {
                        "hidden" => {
                            tab_hidden.set(true);
                            if backgrounded_at_ms().is_none() {
                                backgrounded_at_ms.set(Some(platform::now_ms()));
                            }
                            if info.peek().is_some() && !connecting() {
                                let pos = pending_seek.peek().or(*seeking_target.peek()).unwrap_or_else(|| {
                                    if awaiting_ready() {
                                        ui.peek().position
                                    } else {
                                        video().map_or_else(|| ui.peek().position, |v| offset() + v.current_time())
                                    }
                                });
                                if pos.is_finite() && (played() || pos >= 1.0) {
                                    ui.with_mut(|s| s.position = pos);
                                    sync::set_playback_state(pos, ui.peek().duration, played());
                                    if sync_connected() {
                                        sync::send(&SyncClientMsg::Background {
                                            backgrounded: true,
                                            position_sec: pos,
                                        });
                                        sync::send(&SyncClientMsg::Report {
                                            position_sec: pos,
                                            duration_sec: ui.peek().duration,
                                            paused: desired_paused() || video().is_some_and(|v| v.paused()),
                                            rate: rate(),
                                        });
                                    }
                                    if let Some(u) = vis_build(false, Some(pos)) {
                                        last_saved.set(u.position_sec);
                                        api::save_progress_urgent(&vis_token, &u);
                                    }
                                } else if sync_connected() {
                                    sync::send(&SyncClientMsg::Background {
                                        backgrounded: true,
                                        position_sec: ui.peek().position.max(0.0),
                                    });
                                }
                            } else if sync_connected() {
                                sync::send(&SyncClientMsg::Background {
                                    backgrounded: true,
                                    position_sec: ui.peek().position.max(0.0),
                                });
                            }
                        }
                        "visible" => {
                            let now_ms = platform::now_ms();
                            let bg_ms = backgrounded_at_ms().map_or(0, |t| now_ms - t);
                            tab_hidden.set(false);
                            backgrounded_at_ms.set(None);
                            last_visible_ms.set(now_ms);
                            stall_secs.set(0);
                            auto_reloads.set(0);
                            let pos_ready = info.peek().is_some()
                                && !connecting()
                                && !awaiting_ready()
                                && pending_seek.peek().is_none()
                                && seeking_target.peek().is_none();
                            let cur_t = if pos_ready {
                                video().map_or_else(|| ui.peek().position, |v| offset() + v.current_time())
                            } else {
                                ui.peek().position
                            };
                            last_advance.set((cur_t, now_ms));
                            if sync_connected() {
                                sync::send(&SyncClientMsg::Background {
                                    backgrounded: false,
                                    position_sec: cur_t.max(0.0),
                                });
                                sync::send(&SyncClientMsg::Ping { client_ms: now_ms });
                            } else {
                                sync::force_reconnect();
                            }
                            if pos_ready && !desired_paused() {
                                let waiting_peer = sync_state.peek().as_ref().is_some_and(|st| st.waiting);
                                if !waiting_peer {
                                    if let Some(v) = video() {
                                        let sync_expected = sync_state
                                            .peek()
                                            .as_ref()
                                            .filter(|st| st.members.len() > 1 && !st.paused && !st.waiting)
                                            .map(|st| clock.peek().expected_position(st, now_ms));
                                        let hls_vis_buffered = hls_active()
                                            && !v.ended()
                                            && sync_expected.is_some_and(|exp| v.buffered_contains(exp));
                                        if ui.peek().transcoded
                                            && (v.ended()
                                                || bg_ms >= TRANSCODE_BACKGROUND_RELOAD_MS
                                                || (!hls_vis_buffered
                                                    && sync_expected.is_some_and(|exp| (cur_t - exp).abs() > 8.0)))
                                        {
                                            open_source(sync_expected.unwrap_or(cur_t), true);
                                        } else {
                                            if let Some(exp) = sync_expected {
                                                if !ui.peek().transcoded
                                                    && ((cur_t - exp).abs() > 2.0
                                                        || (v.paused()
                                                            && can_align_join(cur_t, exp, v.buffered_ahead())))
                                                {
                                                    v.set_current_time(exp);
                                                    ui.with_mut(|s| s.position = exp);
                                                } else if hls_vis_buffered && (cur_t - exp).abs() > 2.5 {
                                                    platform::video::seek_hls_buffered(exp);
                                                    ui.with_mut(|s| s.position = exp);
                                                }
                                            }
                                            let has_buf =
                                                v.ready_state() >= 3 || v.buffered_ahead().is_some_and(|b| b > 0.5);
                                            let s = ui.peek();
                                            let has_overlay = s.waiting || s.status.is_some() || s.progress.is_some();
                                            drop(s);
                                            if !v.paused() && has_buf && has_overlay {
                                                played.set(true);
                                                canplay_seen.set(true);
                                                vis_mark_ready();
                                            } else if v.paused() && !v.ended() {
                                                attempt_play(play_gen(), false);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            });
            std::rc::Rc::new(VisibilityGuard)
        });
    }

    // Track fullscreen state across standard DOM, iOS Safari `<video>`, and Telegram Mini App.
    #[cfg(not(target_os = "android"))]
    use_hook(move || {
        spawn(async move {
            let mut bridge = dioxus::document::eval(
                "if (window.__kinoPlayerFsStop) { try { window.__kinoPlayerFsStop(); } catch (e) {} }
                 var last = null;
                 var readFs = function() {
                   var vid = document.getElementById('kino-video');
                   var tg = window.Telegram && window.Telegram.WebApp;
                   var root = document.documentElement;
                   var inTg = root.classList.contains('tg') || !!(tg && tg.initData);
                   if (inTg && tg && typeof tg.isFullscreen === 'boolean') return !!tg.isFullscreen;
                   if (typeof window.__kinoDesktopFs === 'boolean') return window.__kinoDesktopFs;
                   return !!(document.fullscreenElement || document.webkitFullscreenElement || (vid && vid.webkitDisplayingFullscreen));
                 };
                 var emit = function() {
                   var cur = readFs();
                   if (cur !== last) { last = cur; dioxus.send(cur); }
                 };
                 document.addEventListener('fullscreenchange', emit);
                 document.addEventListener('webkitfullscreenchange', emit);
                 document.addEventListener('webkitbeginfullscreen', emit, true);
                 document.addEventListener('webkitendfullscreen', emit, true);
                 window.addEventListener('kino-fs', emit);
                 var tg = window.Telegram && window.Telegram.WebApp;
                 if (tg && tg.onEvent) { tg.onEvent('fullscreenChanged', emit); }
                 emit();
                 window.__kinoPlayerFsStop = function() {
                   document.removeEventListener('fullscreenchange', emit);
                   document.removeEventListener('webkitfullscreenchange', emit);
                   document.removeEventListener('webkitbeginfullscreen', emit, true);
                   document.removeEventListener('webkitendfullscreen', emit, true);
                   window.removeEventListener('kino-fs', emit);
                   if (tg && tg.offEvent) { tg.offEvent('fullscreenChanged', emit); }
                   delete window.__kinoPlayerFsStop;
                 };",
            );
            while let Ok(is_fs) = bridge.recv::<bool>().await {
                if closing() {
                    break;
                }
                fullscreen.set(is_fs);
            }
        });
        std::rc::Rc::new(FsGuard)
    });

    // Desktop keyboard shortcuts (Space/K, ←/→/J/L, ,/. frame step, ↑/↓ volume, M mute, F fullscreen, Esc).
    {
        let mut flash_jump = flash_jump;
        let mut step_frame = step_frame;
        let mut set_vol = set_vol.clone();
        let mut toggle_mute = toggle_mute.clone();
        let mut show_controls = show_controls;
        let mut toggle_play = toggle_play.clone();
        use_hook(move || {
            spawn(async move {
                let mut bridge = dioxus::document::eval(
                    "if (window.__kinoPlayerKeysStop) { try { window.__kinoPlayerKeysStop(); } catch (e) {} }
                     var handler = function(e) {
                       var tag = e.target && e.target.tagName;
                       var isText = (tag === 'INPUT' && e.target.type !== 'range') || tag === 'TEXTAREA' || (e.target && e.target.isContentEditable);
                       if (isText || e.ctrlKey || e.metaKey || e.altKey) return;
                       var code = e.code;
                       if (code === 'Space') { e.preventDefault(); dioxus.send('space'); }
                       else if (code === 'KeyK') { e.preventDefault(); dioxus.send('toggle'); }
                       else if (code === 'ArrowLeft') { e.preventDefault(); dioxus.send('arrow_left'); }
                       else if (code === 'KeyJ') { e.preventDefault(); dioxus.send('back'); }
                       else if (code === 'ArrowRight') { e.preventDefault(); dioxus.send('arrow_right'); }
                       else if (code === 'KeyL') { e.preventDefault(); dioxus.send('fwd'); }
                       else if (code === 'Comma') { e.preventDefault(); dioxus.send('frame_back'); }
                       else if (code === 'Period') { e.preventDefault(); dioxus.send('frame_fwd'); }
                       else if (code === 'ArrowUp') { e.preventDefault(); dioxus.send('vol_up'); }
                       else if (code === 'ArrowDown') { e.preventDefault(); dioxus.send('vol_dn'); }
                       else if (code === 'KeyM') { e.preventDefault(); dioxus.send('mute'); }
                       else if (code === 'KeyF') { e.preventDefault(); dioxus.send('full'); }
                       else if (code === 'Escape') {
                         if (document.fullscreenElement && document.exitFullscreen) {
                           e.preventDefault();
                           document.exitFullscreen().catch(function(){});
                         } else {
                           e.preventDefault();
                           dioxus.send('esc');
                         }
                       }
                     };
                     window.addEventListener('keydown', handler);
                     window.__kinoPlayerKeysStop = function() { window.removeEventListener('keydown', handler); };",
                );
                while let Ok(cmd) = bridge.recv::<String>().await {
                    let is_locked = *locked.peek();
                    if is_locked && !key_cmd_allowed_while_locked(cmd.as_str()) {
                        continue;
                    }
                    match cmd.as_str() {
                        "space" | "toggle" => {
                            toggle_play();
                            if !is_locked {
                                show_controls();
                            }
                        }
                        "arrow_left" | "back" => {
                            flash_jump(false);
                            if !is_locked {
                                show_controls();
                            }
                        }
                        "arrow_right" | "fwd" => {
                            flash_jump(true);
                            if !is_locked {
                                show_controls();
                            }
                        }
                        "frame_back" => step_frame(false),
                        "frame_fwd" => step_frame(true),
                        "vol_up" => {
                            let current = *volume.peek();
                            set_vol(current + 0.1);
                        }
                        "vol_dn" => {
                            let current = *volume.peek();
                            set_vol(current - 0.1);
                        }
                        "mute" => {
                            toggle_mute();
                            show_controls();
                        }
                        "full" => toggle_fullscreen(),
                        "esc" => {
                            if *fullscreen.peek() && cfg!(all(feature = "desktop", not(feature = "mobile"))) {
                                toggle_fullscreen();
                                show_controls();
                            } else if ui.peek().menu.is_some() {
                                ui.with_mut(|s| s.menu = None);
                                show_controls();
                            } else {
                                close.call(());
                            }
                        }
                        _ => {}
                    }
                }
            });
            std::rc::Rc::new(KeyGuard)
        });
    }

    // Plays episode `n` of the current season.
    let mut play_episode = {
        let mut save = save.clone();
        let mut begin_playback = begin_playback.clone();
        let start_fetch_ep = start_play_fetch.clone();
        let tok_ep = token.clone();
        move |n: i32| {
            let (season, current) = target();
            if n == current {
                ui.with_mut(|s| s.menu = None);
                show_controls();
                return;
            }
            save(false);
            invalidate_prefetch();
            if release.peek().episode <= 0 {
                target.set((season, n));
                sync::send(&SyncClientMsg::Episode {
                    season,
                    episode: n,
                    release: None,
                });
                begin_playback(false);
                return;
            }
            // Current release was chosen for a single episode: resolve the proper release for episode `n`.
            let my_gen = play_gen() + 1;
            play_gen.set(my_gen);
            connecting.set(true);
            ui.with_mut(|s| {
                s.src.clear();
                s.native_video = false;
                s.subtitles_src = None;
                s.error = None;
                s.next_available = None;
                s.menu = None;
                s.waiting = false;
                s.progress = None;
                s.status = Some("Подключаемся к раздаче…".into());
            });
            stop_video_element();
            let tok = tok_ep.clone();
            let req = ResolveReleaseRequest {
                season,
                episode: n,
                is_mobile: telegram::is_mobile(),
            };
            let mut start_async = start_fetch_ep.clone();
            spawn(async move {
                let resolved = api::resolve_release(&tok, kind, id, &req)
                    .await
                    .ok()
                    .and_then(resolve_response_to_choice);
                if play_gen() != my_gen || closing() {
                    return;
                }
                if let Some(choice) = resolved {
                    choices.with_mut(|v| upsert_choice(v, choice.clone()));
                    release.set(choice.clone());
                    target.set((season, n));
                    sync::send(&SyncClientMsg::Episode {
                        season,
                        episode: n,
                        release: Some(choice.clone()),
                    });
                    start_async(season, n, choice, 0.0, my_gen);
                } else {
                    connecting.set(false);
                    ui.with_mut(|s| s.status = None);
                    leave_for_release.call((season, n, 0.0));
                }
            });
        }
    };

    let finger = touch.read().unwrap_or(false);
    // What the view shows: our state plus the episode list, volume and current episode.
    let shown = {
        let mut st = ui();
        let (season, episode) = target();
        st.season = season;
        st.episode = episode;
        st.rate = rate();
        st.scale = match saved_scale() {
            Some(s) => s,
            None => active_scale(),
        };
        st.volume = volume();
        st.muted = muted();
        st.show_volume = !finger;
        st.show_fullscreen = !cfg!(target_os = "android");
        st.fullscreen = fullscreen();
        st.touch_controls = finger;
        st.episodes = season_list.read().clone().unwrap_or_default();
        let scope_s = if kind == MediaKind::Tv { season } else { 0 };
        if let Some((qs, qlist)) = quality_cache() {
            if qs == scope_s {
                st.available_qualities = qlist;
                st.qualities_loaded = true;
            }
        }
        st.active_infohash = Some(release().infohash);
        st.my_rating = if kind == MediaKind::Tv {
            player_ep_ratings()
                .iter()
                .find(|e| e.season == season && e.episode == episode)
                .map(|e| e.rating)
        } else {
            player_film_rating()
        };
        st
    };

    let menu_token = token.clone();
    let menu_refresh_preloads = refresh_preloads;
    let mut menu_start_poll = start_download_poll;
    let dl_token = token.clone();
    let dl_start_poll = start_download_poll;
    let dl_trigger_ready = maybe_trigger_disk_ready_prompt;
    let dl_on_changed = on_preloads_changed;
    let cancel_token = token.clone();
    let cancel_on_changed = on_preloads_changed;
    let mut switch_save = save.clone();
    let mut switch_fetch = start_play_fetch.clone();
    let switch_save_tracks = save_tracks.clone();
    let switch_token = token.clone();
    let qual_token = token.clone();
    let mut saving_quality = use_signal(|| false);
    let start_fetch_qual = start_play_fetch.clone();
    let save_qual = save.clone();

    let quiet_resume = shown.waiting
        && shown.progress.is_none()
        && shown.error.is_none()
        && sync_state.peek().as_ref().is_some_and(|room| {
            hide_resume_notice(preparing_play(), resume_notice_elapsed(), room, shown.status.as_deref())
        });
    rsx! {
        native::BackButton {
            on_back: move |_| {
                if ui.peek().menu.is_some() {
                    ui.with_mut(|s| {
                        s.menu = None;
                        s.download_note = None;
                    });
                    show_controls();
                } else {
                    close.call(());
                }
            }
        }
        PlayerView {
            state: shown,
            quiet_resume,
            window_chrome,
            on_tap: {
                let mut toggle_play = toggle_play.clone();
                move |_| {
                    if auto_muted() {
                        unmute_auto();
                        if finger {
                            show_controls();
                        }
                        return;
                    }
                    if ui.peek().menu.is_some() {
                        ui.with_mut(|s| s.menu = None);
                        show_controls();
                    } else if finger {
                        if ui.peek().paused {
                            show_controls();
                        } else if ui.peek().controls {
                            ui.with_mut(|s| s.controls = false);
                        } else {
                            show_controls();
                        }
                    } else {
                        // Mouse: a click on the picture pauses or resumes.
                        toggle_play();
                    }
                }
            },
            on_double_tap: move |forward: bool| flash_jump(forward),
            on_speed: move |r: f32| {
                rate.set(r);
                ui.with_mut(|s| s.menu = None);
                show_controls();
                if let Some(v) = video() {
                    v.set_rate(f64::from(r));
                }
                sync::send(&SyncClientMsg::Rate {
                    rate: r,
                    position_sec: ui.peek().position,
                });
            },
            on_episode: move |n: i32| play_episode(n),
            on_pick_release: move |_| {
                let (season, episode) = target();
                let pos = ui.peek().position;
                leave_for_release.call((season, episode, pos));
            },
            on_toggle: move |_| toggle_play(),
            on_seek: move |at: f64| seek_to(at),
            on_menu: move |m: Option<PlayerMenu>| {
                ui.with_mut(|s| {
                    s.menu = m;
                    s.download_note = None;
                });
                show_controls();
                if m == Some(PlayerMenu::Episodes) {
                    // The list is long: bring the current episode into view.
                    spawn(async move {
                        platform::sleep(50).await;
                        let _ = dioxus::document::eval(
                            "var e = document.querySelector('.p-popover .p-opt.on'); if (e) { e.scrollIntoView({ block: 'center' }); }",
                        );
                    });
                } else if m == Some(PlayerMenu::Quality) {
                    menu_refresh_preloads(menu_token.clone(), !awaiting_ready() && info.peek().is_some());
                    menu_start_poll(menu_token.clone());
                    let scope_s = if kind == MediaKind::Tv { target.peek().0 } else { 0 };
                    if quality_cache.peek().as_ref().map(|(s, _)| *s) != Some(scope_s) && !*quality_loading.peek() {
                        quality_loading.set(true);
                        let tok = menu_token.clone();
                        let cur_rel = release.peek().clone();
                        let cur_choices = choices.peek().clone();
                        spawn(async move {
                            let res = api::releases(&tok, kind, id, scope_s).await;
                            quality_loading.set(false);
                            let raw = res.map(|l| l.releases).unwrap_or_default();
                            raw_releases_cache.set(Some((scope_s, raw.clone())));
                            let cur_preloads = player_preloads.peek().clone();
                            let cur_ep = if kind == MediaKind::Tv { target.peek().1 } else { 0 };
                            let items =
                                best_per_quality(&raw, &cur_choices, &cur_rel, kind, scope_s, cur_ep, &cur_preloads);
                            quality_cache.set(Some((scope_s, items)));
                            sync_preloads_ui();
                        });
                    }
                }
            },
            on_download_release: Some(Callback::new(move |rel: ReleaseOption| {
                let orig_key = rel.infohash.clone();
                let dl_season = if kind == MediaKind::Tv { target.peek().0 } else { 0 };
                let req = PreloadRequest {
                    kind,
                    tmdb_id: id,
                    season: dl_season,
                    episode: 0,
                    infohash: orig_key.clone(),
                    title: (!rel.title.is_empty()).then(|| rel.title.clone()),
                };
                ui.with_mut(|s| s.download_note = None);
                let tok = dl_token.clone();
                let changed_cb = dl_on_changed;
                let mut start_poll = dl_start_poll;
                let mut trigger_ready = dl_trigger_ready;
                spawn(async move {
                    match api::add_preload(&tok, &req).await {
                        Ok(item) => {
                            if let Some(cb) = changed_cb {
                                cb.call(());
                            }
                            let resolved_hash = item.infohash.clone();
                            if !resolved_hash.eq_ignore_ascii_case(&orig_key) {
                                raw_releases_cache.with_mut(|rc| {
                                    if let Some((_, ref mut list)) = rc.as_mut() {
                                        for r in list.iter_mut() {
                                            if r.infohash == orig_key {
                                                r.infohash = resolved_hash.clone();
                                            }
                                        }
                                    }
                                });
                                quality_cache.with_mut(|qc| {
                                    if let Some((_, ref mut list)) = qc.as_mut() {
                                        for r in list.iter_mut() {
                                            if r.infohash == orig_key {
                                                r.infohash = resolved_hash.clone();
                                            }
                                        }
                                    }
                                });
                            }
                            player_preloads.with_mut(|list| {
                                list.retain(|p| !p.infohash.eq_ignore_ascii_case(&item.infohash));
                                list.insert(0, item.clone());
                            });
                            sync_preloads_ui();
                            let cur_ep = if kind == MediaKind::Tv { target.peek().1 } else { 0 };
                            if item.is_ready_for(kind, dl_season, cur_ep) {
                                trigger_ready(DiskReadyPrompt {
                                    infohash: item.infohash.clone(),
                                    season: item.season,
                                    title: item.title.clone(),
                                    quality: item.quality.clone(),
                                    voice: item.voice.clone(),
                                });
                            } else {
                                start_poll(tok);
                            }
                        }
                        Err(e) => {
                            ui.with_mut(|s| {
                                s.download_note = Some(format!("Не удалось скачать: {}", e.message));
                            });
                        }
                    }
                });
            })),
            on_cancel_download: Some(Callback::new(move |preload_id: i64| {
                let tok = cancel_token.clone();
                let changed_cb = cancel_on_changed;
                ui.with_mut(|s| s.download_note = None);
                spawn(async move {
                    match api::delete_preload(&tok, preload_id).await {
                        Ok(()) => {
                            player_preloads.with_mut(|list| list.retain(|p| p.id != preload_id));
                            sync_preloads_ui();
                            if let Some(cb) = changed_cb {
                                cb.call(());
                            }
                        }
                        Err(e) => {
                            ui.with_mut(|s| {
                                s.download_note = Some(format!("Не удалось отменить загрузку: {}", e.message));
                            });
                        }
                    }
                });
            })),
            on_switch_to_disk: Some(Callback::new(move |_| {
                let prompt = ui.peek().disk_ready_prompt.clone();
                clear_disk_ready_prompt();
                let cur_pos = ui.peek().position;
                let stay_paused = sync_state.peek().as_ref().map_or(*desired_paused.peek(), |s| s.paused);
                let rewind_at = sync_state.peek().as_ref().filter(|s| s.paused).map_or(cur_pos, |s|s.position_sec);
                switch_save(false);
                switch_save_tracks();
                invalidate_prefetch();
                override_seek.set(Some(rewind_at));
                desired_paused.set(stay_paused);
                let (cur_s, cur_e) = *target.peek();
                let mut target_rel = release.peek().clone();
                let mut switched_release = false;
                if let Some(p) = prompt {
                    if !p.infohash.is_empty() && !target_rel.infohash.eq_ignore_ascii_case(&p.infohash) {
                        switched_release = true;
                        let (scope_s, scope_e) = if kind == MediaKind::Movie {
                            (0, 0)
                        } else if target_rel.episode > 0 {
                            (cur_s, cur_e)
                        } else {
                            (cur_s, 0)
                        };
                        let matched = quality_cache
                            .peek()
                            .as_ref()
                            .and_then(|(_, list)| {
                                list.iter()
                                    .find(|r| r.infohash.eq_ignore_ascii_case(&p.infohash))
                                    .cloned()
                            })
                            .or_else(|| {
                                raw_releases_cache.peek().as_ref().and_then(|(_, list)| {
                                    list.iter()
                                        .find(|r| r.infohash.eq_ignore_ascii_case(&p.infohash))
                                        .cloned()
                                })
                            });
                        target_rel = if let Some(rel_opt) = matched {
                            ReleaseChoiceUpdate {
                                kind,
                                tmdb_id: id,
                                season: scope_s,
                                episode: scope_e,
                                infohash: rel_opt.infohash,
                                title: Some(rel_opt.title),
                                quality: Some(rel_opt.quality.clone()),
                                quality_key: Some(normalize_quality_key(&rel_opt.quality).to_owned()),
                                voice: (!rel_opt.voice.is_empty()).then_some(rel_opt.voice),
                            }
                        } else {
                            ReleaseChoiceUpdate {
                                kind,
                                tmdb_id: id,
                                season: scope_s,
                                episode: scope_e,
                                infohash: p.infohash.clone(),
                                title: p.title.clone(),
                                quality: p.quality.clone(),
                                quality_key: p.quality.as_deref().map(|q| normalize_quality_key(q).to_owned()),
                                voice: p.voice.clone(),
                            }
                        };
                        release.set(target_rel.clone());
                    }
                }
                ui.with_mut(|s| {
                    s.paused = stay_paused;
                    s.menu = None;
                    if switched_release {
                        s.release = release_label(&target_rel);
                        s.active_infohash = Some(target_rel.infohash.clone());
                    }
                });
                if switched_release {
                    choices.with_mut(|v| upsert_choice(v, target_rel.clone()));
                    let tok = switch_token.clone();
                    let saved_rel = target_rel.clone();
                    spawn(async move {
                        let _ = api::save_release_choice(&tok, &saved_rel).await;
                    });
                    sync::send(&SyncClientMsg::Episode {
                        season: cur_s,
                        episode: cur_e,
                        release: Some(target_rel.clone()),
                    });
                }
                if switched_release {
                    sync::send(&SyncClientMsg::Seek { position_sec: rewind_at });
                    if stay_paused {
                        sync::send(&SyncClientMsg::Pause { position_sec: rewind_at });
                    }
                }
                let my_gen = play_gen() + 1;
                play_gen.set(my_gen);
                switch_fetch(cur_s, cur_e, target_rel, rewind_at, my_gen);
            })),
            lag_sec: lag_sec(),
            on_dismiss_disk_prompt: Some(Callback::new(move |_| {
                clear_disk_ready_prompt();
            })),
            on_pick_quality: Some(Callback::new(move |rel: ReleaseOption| {
                if *saving_quality.peek() {
                    return;
                }
                let (cur_s, cur_e) = *target.peek();
                let (scope_s, scope_e) = if kind == MediaKind::Movie {
                    (0, 0)
                } else if release.peek().episode > 0 {
                    (cur_s, cur_e)
                } else {
                    (cur_s, 0)
                };
                let qk = normalize_quality_key(&rel.quality).to_owned();
                if qk == "2160p" {
                    let room_has_browser = sync_state
                        .peek()
                        .as_ref()
                        .is_some_and(|st| st.members.iter().any(|m| !m.native));
                    if !platform::video::supports_native() {
                        ui.with_mut(|s| {
                            s.download_note = Some(
                                "4K-видео недоступно в браузере. Откройте его в нативном приложении или выберите 1080p."
                                    .to_owned(),
                            );
                        });
                        return;
                    }
                    if room_has_browser {
                        ui.with_mut(|s| {
                            s.download_note = Some(
                                "4K-видео недоступно в браузере. Чтобы смотреть 4K, все участники должны подключиться через нативное приложение."
                                    .to_owned(),
                            );
                        });
                        return;
                    }
                }
                let new_choice = ReleaseChoiceUpdate {
                    kind,
                    tmdb_id: id,
                    season: scope_s,
                    episode: scope_e,
                    infohash: rel.infohash.clone(),
                    title: Some(rel.title.clone()),
                    quality: Some(rel.quality.clone()),
                    quality_key: Some(qk),
                    voice: (!rel.voice.is_empty()).then(|| rel.voice.clone()),
                };
                let tok = qual_token.clone();
                let is_mobile = telegram::is_mobile();
                let requested_gen = *play_gen.peek();
                let mut save_qual = save_qual.clone();
                let mut start_fetch_qual = start_fetch_qual.clone();
                saving_quality.set(true);
                ui.with_mut(|s| s.download_note = None);
                spawn(async move {
                    let result = api::save_release_and_quality(&tok, &new_choice, is_mobile).await;
                    saving_quality.set(false);
                    if *play_gen.peek() != requested_gen {
                        return;
                    }
                    let new_choice = match result {
                        Ok(saved) => saved.release,
                        Err(e) => {
                            ui.with_mut(|s| s.download_note = Some(format!("Не удалось запомнить качество. {}", e.message)));
                            return;
                        }
                    };
                    let cur_pos = ui.peek().position;
                    save_qual(false);
                    override_seek.set(Some(cur_pos));
                    choices.with_mut(|v| upsert_choice(v, new_choice.clone()));
                    release.set(new_choice.clone());
                    invalidate_prefetch();
                    let my_gen = requested_gen + 1;
                    play_gen.set(my_gen);
                    ui.with_mut(|s| {
                        s.menu = None;
                        s.active_infohash = Some(new_choice.infohash.clone());
                    });
                    sync::send(&SyncClientMsg::Episode {
                        season: cur_s,
                        episode: cur_e,
                        release: Some(new_choice.clone()),
                    });
                    start_fetch_qual(cur_s, cur_e, new_choice, cur_pos, my_gen);
                });
            })),
            on_jump_episode: Some(Callback::new({
                let mut jump_fetch = start_play_fetch.clone();
                move |(ns, ne): (i32, i32)| {
                    let rel = release.peek().clone();
                    invalidate_prefetch();
                    let my_gen = play_gen() + 1;
                    play_gen.set(my_gen);
                    target.set((ns, ne));
                    sync::send(&SyncClientMsg::Episode {
                        season: ns,
                        episode: ne,
                        release: None,
                    });
                    jump_fetch(ns, ne, rel, 0.0, my_gen);
                }
            })),
            on_lock: Some(Callback::new(move |v: bool| {
                locked.set(v);
            })),
            on_rate: Some(Callback::new({
                let rate_token = token.clone();
                move |r: Option<i16>| {
                    telegram::haptic(telegram::Haptic::Select);
                    let tok = rate_token.clone();
                    if kind == MediaKind::Tv {
                        let (s_num, ep_num) = *target.peek();
                        player_ep_ratings.with_mut(|list| {
                            list.retain(|e| !(e.season == s_num && e.episode == ep_num));
                            if let Some(val) = r {
                                list.push(EpisodeRating {
                                    season: s_num,
                                    episode: ep_num,
                                    rating: val,
                                });
                            }
                        });
                        spawn(async move {
                            let _ = api::set_episode_rating(&tok, id, s_num, ep_num, r).await;
                        });
                    } else {
                        player_film_rating.set(r);
                        spawn(async move {
                            let _ = api::set_rating(&tok, kind, id, r).await;
                        });
                    }
                }
            })),
            personal_audio: personal_audio(),
            on_personal_audio: Some(Callback::new(move |personal:bool| {
                personal_audio.set(personal);
                if !personal && ui.peek().native_video {
                    let track = sync_audio_index(&sync_state.peek(), &ui.peek().audio, ui.peek().audio_track);
                    platform::video::native_set_audio(track);
                    ui.with_mut(|s| s.audio_track=track);
                }
            })),
            on_audio: {
                let save_tracks = save_tracks.clone();
                move |a: i32| {
                    if ui.peek().audio_track == Some(a) {
                        ui.with_mut(|s| s.menu = None);
                        show_controls();
                        return;
                    }
                    let at = ui.peek().position;
                    let label = ui
                        .peek()
                        .audio
                        .iter()
                        .find(|t| t.index == a)
                        .map(|t| t.label());
                    ui.with_mut(|s| {
                        s.audio_track = Some(a);
                        s.menu = None;
                    });
                    invalidate_prefetch();
                    show_controls();
                    if !personal_audio() || !ui.peek().native_video || ui.peek().sync_members.len()<=1 {
                        sync::send(&SyncClientMsg::Audio {
                            audio_track: label,
                            position_sec: at,
                        });
                    }
                    if ui.peek().native_video {
                        platform::video::native_set_audio(Some(a));
                    } else {
                        load_source(at);
                    }
                    save_tracks();
                }
            },
            on_subtitle: {
                let save_tracks = save_tracks.clone();
                move |t: Option<i32>| {
                    let native = ui.peek().native_video;
                    if native {
                        platform::video::native_set_subtitle(t);
                    }
                    let off = offset();
                    let url = (!native)
                        .then(|| {
                            info.peek()
                                .as_ref()
                                .filter(|i| i.preloaded)
                                .and_then(|i| t.map(|t| i.subtitle_url(t, off)))
                        })
                        .flatten();
                    ui.with_mut(|s| {
                        s.subtitle_track = t;
                        s.subtitles_src = url;
                        s.menu = None;
                    });
                    invalidate_prefetch();
                    show_controls();
                    save_tracks();
                }
            },
            on_next: move |_| go_next(),
            on_scale: move |_| toggle_scale(),
            on_fullscreen: move |_| toggle_fullscreen(),
            on_close: close,
            on_title: open_title,
            on_video,
            on_volume: move |v: f32| set_vol(v),
            on_mute: move |_| toggle_mute(),
            on_unmute: move |_| unmute_auto(),
            on_sync_sound: {
                let mut switch_sync_sound = switch_sync_sound;
                move |cid: String| switch_sync_sound(cid)
            },
            on_activity: move |_| show_controls(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_storage_round_trips_and_evicts_oldest() {
        let k1 = scale_title_key(MediaKind::Movie, 27205);
        let k2 = scale_title_key(MediaKind::Tv, 1396);
        assert_eq!(k1, "movie:27205");
        assert_eq!(k2, "tv:1396");

        let mut entries = decode_saved_scales("not json");
        assert!(entries.is_empty());

        let raw = upsert_saved_scale(&mut entries, &k1, VideoScale::FitHeight);
        let raw = {
            let mut e = decode_saved_scales(&raw);
            upsert_saved_scale(&mut e, &k2, VideoScale::FitWidth)
        };
        let mut parsed = decode_saved_scales(&raw);
        assert_eq!(lookup_saved_scale(&parsed, &k1), Some(VideoScale::FitHeight));
        assert_eq!(lookup_saved_scale(&parsed, &k2), Some(VideoScale::FitWidth));
        assert_eq!(lookup_saved_scale(&parsed, "movie:999"), None);

        // Updating an existing key refreshes its value without duplicating it.
        let updated = upsert_saved_scale(&mut parsed, &k1, VideoScale::FitWidth);
        let parsed = decode_saved_scales(&updated);
        assert_eq!(parsed.iter().filter(|(k, _)| k == &k1).count(), 1);
        assert_eq!(lookup_saved_scale(&parsed, &k1), Some(VideoScale::FitWidth));

        // Capacity stays bounded to MAX_SAVED_SCALES.
        let mut many = Vec::new();
        for i in 0..(MAX_SAVED_SCALES + 5) {
            upsert_saved_scale(&mut many, &format!("movie:{i}"), VideoScale::FitHeight);
        }
        assert_eq!(many.len(), MAX_SAVED_SCALES);
        assert_eq!(lookup_saved_scale(&many, "movie:0"), None);
        assert_eq!(
            lookup_saved_scale(&many, &format!("movie:{}", MAX_SAVED_SCALES + 4)),
            Some(VideoScale::FitHeight)
        );
    }

    #[test]
    fn scale_codes_map_between_native_and_ui() {
        assert_eq!(scale_code(VideoScale::FitWidth), 1);
        assert_eq!(scale_code(VideoScale::FitHeight), 2);
        assert_eq!(scale_from_code(1), VideoScale::FitWidth);
        assert_eq!(scale_from_code(2), VideoScale::FitHeight);
        assert_eq!(serde_json::to_string(&VideoScale::FitHeight).unwrap(), "\"height\"");
        assert_eq!(
            serde_json::from_str::<VideoScale>("\"width\"").unwrap(),
            VideoScale::FitWidth
        );
        assert_eq!(
            bust_cache_url("/api/stream/tok?audio=0&start=15", 101),
            "/api/stream/tok?audio=0&start=15&r=101"
        );
        assert_eq!(
            bust_cache_url("/api/stream/tok?audio=0&start=15&r=101", 202),
            "/api/stream/tok?audio=0&start=15&r=202"
        );
        assert_eq!(bust_cache_url("/api/stream/tok?r=101", 303), "/api/stream/tok?r=303");
    }

    fn sample_play_info(preloaded: bool) -> PlayInfo {
        PlayInfo {
            infohash: "a".repeat(40),
            file_index: 2,
            file_name: "ep2.mkv".into(),
            stream: "/api/stream/tok".into(),
            direct: true,
            duration: Some(1200.0),
            audio: Vec::new(),
            subtitles: Vec::new(),
            audio_track: Some(0),
            subtitle_track: None,
            start_at: 0,
            playback_started_at_ms: None,
            next: Some((1, 3)),
            preloaded,
            native: false,
            copy_video: false,
            stream_start_at: None,
            segments: Vec::new(),
        }
    }

    fn sample_choice(hash_char: char, season: i32) -> ReleaseChoiceUpdate {
        ReleaseChoiceUpdate {
            kind: MediaKind::Tv,
            tmdb_id: 1396,
            season,
            episode: 0,
            infohash: hash_char.to_string().repeat(40),
            title: Some("Release".into()),
            quality: Some("1080p".into()),
            quality_key: Some("1080p".into()),
            voice: Some("LostFilm".into()),
        }
    }

    #[test]
    fn next_prefetch_timing_and_buffer_guards() {
        // Too early or invalid durations never prefetch.
        assert!(!can_prefetch_next(100.0, 600.0, Some(30.0), &[]));
        assert!(!can_prefetch_next(3.0, 35.0, Some(30.0), &[]));
        assert!(!can_prefetch_next(10.0, 15.0, Some(15.0), &[]));

        // Without known Outro, prefetches ~210s (3.5 min) before episode end (1000s -> >= 790s),
        // requiring >= 5s buffered ahead unless <= 25s remaining.
        assert!(!can_prefetch_next(780.0, 1000.0, Some(10.0), &[]));
        assert!(!can_prefetch_next(800.0, 1000.0, Some(2.0), &[]));
        assert!(can_prefetch_next(800.0, 1000.0, Some(6.0), &[]));
        assert!(can_prefetch_next(981.0, 1000.0, Some(1.0), &[]));
        assert!(can_prefetch_next(998.5, 1000.0, Some(1.5), &[]));
        // Native player without JS buffer telemetry triggers right in the prefetch window.
        assert!(can_prefetch_next(800.0, 1000.0, None, &[]));

        // Known Outro triggers 60s before credits start (`3428 - 60 = 3368s`) so skipping credits is instant.
        let segs = [MediaSegment {
            kind: kino_core::SegmentKind::Outro,
            start_sec: 3428.0,
            end_sec: 3510.0,
            source: kino_core::SegmentSource::LocalAnalysis,
            confidence: 0.9,
        }];
        assert!(!can_prefetch_next(3360.0, 3510.0, Some(10.0), &segs));
        assert!(can_prefetch_next(3370.0, 3510.0, Some(10.0), &segs));
    }

    #[test]
    fn next_prefetch_freshness_and_refresh_rules() {
        let hash_a = "a".repeat(40);
        let live_info = sample_play_info(false);
        assert!(prefetch_is_fresh(
            &live_info,
            1_000,
            1_000 + PREFETCH_TORR_TTL_MS,
            PREFETCH_TORR_TTL_MS
        ));
        assert!(!prefetch_is_fresh(
            &live_info,
            1_000,
            1_000 + PREFETCH_TORR_TTL_MS + 1,
            PREFETCH_TORR_TTL_MS
        ));
        let disk_info = sample_play_info(true);
        assert!(prefetch_is_fresh(&disk_info, 1_000, 10_000_000, PREFETCH_TORR_TTL_MS));

        let pf = NextPrefetch {
            gen: 1,
            from_season: 1,
            from_episode: 1,
            from_infohash: hash_a.clone(),
            next_season: 1,
            next_episode: 2,
            resolved_choice: Some(sample_choice('a', 1)),
            status: NextPrefetchStatus::Ready {
                info: Box::new(live_info),
                prepared_at_ms: 10_000,
            },
        };
        assert!(!needs_prefetch_refresh(Some(&pf), 1, 1, &hash_a, 1, 2, 10_000 + 30_000));
        assert!(needs_prefetch_refresh(
            Some(&pf),
            1,
            1,
            &hash_a,
            1,
            2,
            10_000 + PREFETCH_REFRESH_MS + 1
        ));
        assert!(needs_prefetch_refresh(Some(&pf), 1, 2, &hash_a, 1, 3, 10_000));
    }

    #[test]
    fn resolves_and_upserts_next_season_choices() {
        let c1 = sample_choice('a', 1);
        let c2 = sample_choice('b', 2);
        let c2_new = sample_choice('c', 2);
        let mut list = vec![c1.clone(), c2.clone()];
        upsert_choice(&mut list, c2_new.clone());
        assert_eq!(list.len(), 2);
        assert_eq!(list[0], c2_new);
        assert_eq!(list[1], c1);

        let ready = ResolveReleaseResponse::Ready {
            choice: c2.clone(),
            from_peer: None,
        };
        assert_eq!(resolve_response_to_choice(ready), Some(c2.clone()));

        let mismatch = ResolveReleaseResponse::PreloadQualityMismatch {
            preloaded: c1.clone(),
            preloaded_quality: "720p".into(),
            target_quality: "1080p".into(),
            fallback: Box::new(ResolveReleaseResponse::Ready {
                choice: c2.clone(),
                from_peer: None,
            }),
        };
        assert_eq!(resolve_response_to_choice(mismatch), Some(c2));

        let picker = ResolveReleaseResponse::NeedsPicker {
            target_quality: "1080p".into(),
            releases: kino_core::ReleaseList {
                releases: Vec::new(),
                configured: true,
            },
        };
        assert_eq!(resolve_response_to_choice(picker), None);
    }

    #[test]
    fn buffering_overlay_and_progress_guards() {
        // `stalled` must not show an overlay when the player is paused or still has buffered frames.
        assert!(!should_show_stalled_overlay(true, 1, Some(0.0)));
        assert!(!should_show_stalled_overlay(false, 3, Some(0.0)));
        assert!(!should_show_stalled_overlay(false, 2, Some(2.5)));
        assert!(should_show_stalled_overlay(false, 2, Some(0.2)));
        assert!(should_show_stalled_overlay(false, 1, None));

        // TorrServer's 0..32 MB start-preload bar is only relevant during initial startup.
        assert!(should_poll_stream_progress(true, false, 0.0, false));
        assert!(should_poll_stream_progress(true, true, 300.0, false));
        assert!(should_poll_stream_progress(false, false, 1.0, false));
        assert!(!should_poll_stream_progress(false, true, 1.0, false));
        assert!(!should_poll_stream_progress(false, false, 313.0, false));
        assert!(!should_poll_stream_progress(true, false, 0.0, true));

        // Active playback advancement clears stale buffering overlays, unless paused or waiting on a peer.
        assert!(should_clear_buffering_on_time(false, false, false, true, false, false));
        assert!(should_clear_buffering_on_time(false, false, false, false, true, false));
        assert!(should_clear_buffering_on_time(false, false, false, false, false, true));
        assert!(!should_clear_buffering_on_time(true, false, false, true, true, true));
        assert!(!should_clear_buffering_on_time(false, true, false, true, true, true));
        assert!(!should_clear_buffering_on_time(false, false, true, true, true, true));
        assert!(!should_clear_buffering_on_time(
            false, false, false, false, false, false
        ));
    }

    fn sample_sync_state(paused: bool, members: usize, event: SyncEventKind, updated_by: Option<&str>) -> SyncState {
        SyncState {
            revision: 1,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            release: ReleaseChoiceUpdate {
                kind: MediaKind::Movie,
                tmdb_id: 603,
                season: 0,
                episode: 0,
                infohash: "a".repeat(40),
                title: None,
                quality: None,
                quality_key: None,
                voice: None,
            },
            position_sec: 120.0,
            duration_sec: Some(3600.0),
            paused,
            waiting: false,
            waiting_for: Vec::new(),
            rate: 1.0,
            audio_track: None,
            sound_client_id: Some("c1".into()),
            server_now_ms: 1_000_000,
            updated_by: updated_by.map(str::to_owned),
            event,
            force_transcode: false,
            shared_room_id: None,
            start_at_server_ms: None,
            weakest_client_id: None,
            pause_catchup: false,
            members: (0..members)
                .map(|idx| kino_core::SyncMemberInfo {
                    client_id: format!("c{}", idx + 1),
                    device: format!("D{}", idx + 1),
                    ready: true,
                    buffering: false,
                    same_account: true,
                    native: false,
                    rtt_ms: None,
                    buffered_sec: None,
                    backgrounded: false,
                    weakest_link: false,
                })
                .collect(),
        }
    }

    #[test]
    fn pause_and_startup_jump_guards() {
        // Stale non-play broadcasts (`Members`/`Snapshot`/`Seek`) must not cancel local pause.
        let members_st = sample_sync_state(false, 1, SyncEventKind::Members, Some("c1"));
        assert_eq!(resolve_pause_on_state(true, &members_st, "c1"), (true, true));
        assert_eq!(resolve_pause_on_state(false, &members_st, "c1"), (false, false));

        // Remote peer hitting Play legitimately unpauses; self-originated events must not.
        let remote_play = sample_sync_state(false, 2, SyncEventKind::Play, Some("c2"));
        assert_eq!(resolve_pause_on_state(true, &remote_play, "c1"), (false, false));
        let self_play = sample_sync_state(false, 1, SyncEventKind::Play, Some("c1"));
        assert_eq!(resolve_pause_on_state(true, &self_play, "c1"), (true, true));

        // Solo initial open must NOT add startup load latency onto `start_at`.
        let solo_init = sample_sync_state(false, 1, SyncEventKind::Snapshot, None);
        assert!(!should_align_start_to_sync(&solo_init, MediaKind::Movie, 0, 0));
        let solo_paused = sample_sync_state(true, 1, SyncEventKind::Snapshot, None);
        assert!(should_align_start_to_sync(&solo_paused, MediaKind::Movie, 0, 0));
        let mut multi_cold = sample_sync_state(false, 2, SyncEventKind::Members, None);
        for m in &mut multi_cold.members {
            m.ready = false;
        }
        assert!(!should_align_start_to_sync(&multi_cold, MediaKind::Movie, 0, 0));
        let multi = sample_sync_state(false, 2, SyncEventKind::Snapshot, None);
        assert!(should_align_start_to_sync(&multi, MediaKind::Movie, 0, 0));

        // Solo ready.mp4 with snapped keyframe `k0` aligns offset/display while preserving `?start=`.
        let mut info = sample_play_info(false);
        info.start_at = 50;
        info.audio_track = Some(0);
        info.stream_start_at = Some(41.0);
        assert_eq!(
            transcode_stream_target(&info, 50.7, false, 1, Some(0)),
            (50.7, 41.0, 41.0)
        );
        assert_eq!(
            transcode_stream_target(&info, 50.7, false, 2, Some(0)),
            (50.7, 50.0, 50.7)
        );
        assert_eq!(
            transcode_stream_target(&info, 50.7, true, 1, Some(0)),
            (50.7, 50.0, 50.7)
        );

        assert!((frame_step_target(10.0, Some(100.0), true) - (10.0 + FRAME_STEP_SEC)).abs() < 1e-6);
        assert!((frame_step_target(10.0, Some(100.0), false) - (10.0 - FRAME_STEP_SEC)).abs() < 1e-6);
        assert_eq!(frame_step_target(0.01, Some(100.0), false), 0.0);
        assert_eq!(frame_step_target(99.98, Some(100.0), true), 99.95);
    }

    #[test]
    fn informative_status_and_error_messages() {
        assert!(status_on_open(true, false, 120.0, false, true, 1, 2).contains("попытка 1 из 2"));
        assert!(status_on_open(true, true, 120.0, false, false, 0, 2).contains("общий поток"));
        assert!(status_on_open(false, false, 0.0, true, false, 0, 2).contains("скачанный файл"));
        assert!(status_on_open(false, false, 0.0, false, false, 0, 2).contains("прямой видеопоток"));

        assert!(buffering_status_text(true, true, false, false, false).contains("остановилась"));
        assert!(buffering_status_text(false, true, true, false, false).contains("с сервера"));
        assert!(buffering_status_text(false, true, false, true, false).contains("перекодирует"));
        assert!(buffering_status_text(false, true, false, true, true).contains("общий поток"));
        assert!(buffering_status_text(false, true, false, false, false).contains("Буфер опустел"));

        let no_seed = kino_core::StreamProgress {
            phase: StreamPhase::Connecting,
            loaded_bytes: 0,
            needed_bytes: 0,
            peers: 3,
            seeders: 0,
            speed_bps: 0,
        };
        assert!(stall_wait_status(&no_seed, 15).contains("сидов нет"));

        let pre_err = playback_error_message(VideoErrorKind::Network, true, true, StreamCheckOutcome::Preloaded);
        assert!(pre_err.contains("скачанного файла"));
        assert!(!pre_err.contains("сид"));

        let no_peer_err = playback_error_message(VideoErrorKind::Unknown, false, true, StreamCheckOutcome::NoPeers);
        assert!(no_peer_err.contains("сидов"));

        let zero_speed_err = playback_error_message(
            VideoErrorKind::Unknown,
            false,
            true,
            StreamCheckOutcome::AliveWithPeers {
                peers: 4,
                seeders: 0,
                speed_bps: 0,
            },
        );
        assert!(zero_speed_err.contains("пиров: 4"));

        let freeze_msg = frozen_error_message(false, true, true, false, 2);
        assert!(freeze_msg.contains("2 попыток"));
        assert!(freeze_msg.contains("сервере"));

        assert!(seek_status_text(false, false, false).contains("разд"));
        assert!(seek_status_text(true, false, false).contains("сервера"));
        assert!(seek_status_text(false, true, false).contains("перекодирование"));
        assert!(seek_status_text(false, true, true).contains("общий поток"));

        let native_seek = freeze_wait_status_text(true, true, false, false, false, 5);
        assert!(native_seek.contains("Перематываем"));
        assert!(native_seek.contains("5 с"));

        let initial_wait = freeze_wait_status_text(false, false, false, false, false, 4);
        assert!(initial_wait.contains("Запускаем"));
        assert!(!initial_wait.contains("остановилось"));
        assert!(initial_wait.contains("4 с"));

        let initial_server = freeze_wait_status_text(false, false, true, false, false, 3);
        assert!(initial_server.contains("Запускаем"));
        assert!(initial_server.contains("сервера"));

        let initial_transcode = freeze_wait_status_text(false, false, false, true, false, 6);
        assert!(initial_transcode.contains("Запускаем"));
        assert!(initial_transcode.contains("перекодирование"));

        let initial_remux = freeze_wait_status_text(false, false, false, true, true, 6);
        assert!(initial_remux.contains("общий поток"));
        assert!(!initial_remux.contains("перекодирование"));

        let native_stall = freeze_wait_status_text(false, true, true, false, false, 7);
        assert!(native_stall.contains("остановилось"));
        assert!(native_stall.contains("сервера"));
        assert!(native_stall.contains("7 с"));
    }

    #[test]
    fn resume_notice_is_delayed_only_for_the_current_play() {
        let mut room = sample_sync_state(false, 2, SyncEventKind::Play, None);
        room.waiting = true;
        let label = waiting_label(&room);
        assert!(hide_resume_notice(Some(1), None, &room, Some(&label)));
        assert!(!hide_resume_notice(Some(1), Some(1), &room, Some(&label)));
        assert!(hide_resume_notice(Some(2), Some(1), &room, None));
        assert!(!hide_resume_notice(None, None, &room, Some(&label)));
        assert!(!hide_resume_notice(Some(1), None, &room, Some("Загрузка видео")));
        room.waiting = false;
        assert!(!hide_resume_notice(Some(1), None, &room, None));
    }

    #[test]
    fn join_only_advances_with_playable_reserve() {
        assert!(can_align_join(10., 18.2, Some(16.)));
        assert!(!can_align_join(10., 18.2, Some(8.3)));
        assert!(!can_align_join(10., 9., Some(20.)));
        assert!(!can_align_join(10., 10.2, Some(20.)));
        assert!(!can_align_join(10., 12., None));
    }

    #[test]
    fn coordinated_start_checks_position_and_playable_time() {
        assert!(!ready_for_room_start(10., 10., None, 4, None));
        assert!(!ready_for_room_start(10., 10., None, 4, Some(0.1)));
        assert!(!ready_for_room_start(11., 10., None, 4, Some(10.)));
        assert!(!ready_for_room_start(10., 10., None, 1, Some(10.)));
        assert!(ready_for_room_start(10., 10., None, 4, Some(3.)));
        assert!(ready_for_room_start(10., 10., Some(11.), 4, Some(1.)));
    }

    #[test]
    fn external_pause_and_native_early_retry_guards() {
        assert!(should_ignore_external_pause(10_000, 9_200, false, false));
        assert!(should_ignore_external_pause(10_000, 1_000, true, false));
        assert!(should_ignore_external_pause(10_000, 1_000, false, true));
        assert!(!should_ignore_external_pause(10_000, 5_000, false, false));

        assert!(should_ignore_external_play(10_000, 0, true, true, false));
        assert!(should_ignore_external_play(10_000, 7_000, false, true, false));
        assert!(should_ignore_external_play(10_000, 0, false, false, true));
        assert!(!should_ignore_external_play(10_000, 4_000, false, true, true));
        assert!(!should_ignore_external_play(10_000, 4_000, false, false, false));

        assert!(should_retry_native_on_error(true, VideoErrorKind::Unknown, false, 0, 0));
        assert!(should_retry_native_on_error(true, VideoErrorKind::Network, false, 0, 1));
        assert!(!should_retry_native_on_error(
            true,
            VideoErrorKind::Unknown,
            false,
            0,
            2
        ));
        assert!(!should_retry_native_on_error(
            true,
            VideoErrorKind::NotSupported,
            false,
            0,
            0
        ));
        assert!(should_retry_native_on_error(true, VideoErrorKind::Decode, true, 2, 0));
        assert!(!should_retry_native_on_error(
            false,
            VideoErrorKind::Unknown,
            false,
            0,
            0
        ));
    }

    #[test]
    fn screen_lock_allows_only_space_and_arrows() {
        for allowed in ["space", "arrow_left", "arrow_right"] {
            assert!(
                key_cmd_allowed_while_locked(allowed),
                "{allowed} should work while locked"
            );
        }
        for blocked in [
            "toggle",
            "back",
            "fwd",
            "frame_back",
            "frame_fwd",
            "vol_up",
            "vol_dn",
            "mute",
            "full",
            "esc",
        ] {
            assert!(
                !key_cmd_allowed_while_locked(blocked),
                "{blocked} should remain blocked while locked"
            );
        }
    }
}
