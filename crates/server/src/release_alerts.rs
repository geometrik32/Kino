//! Home-page release & new-episode alerts verified against tracker quality rules.
//!
//! - For waited TV series (`waiting_episode`), prioritizes updates to the
//!   user's own chosen Russian season-pack release (automatically refreshing its `infohash`
//!   when a new episode is appended to the pack), and falls back to any other verified
//!   1080p+ Russian-voiced release if the user's pack has not updated or was abandoned.
//! - For waited unreleased movies and TV series (`waiting_release`), verifies that a proper
//!   1080p+ Russian-voiced non-camrip release with enough seeders is actually available on
//!   trackers before surfacing a `"Релиз"` / `"На торрентах"` card in «Продолжить просмотр»
//!   and queueing a Telegram notification.

use std::{
    collections::{HashMap, HashSet},
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

use chrono::{DateTime, FixedOffset, NaiveDate, Utc};
use futures_util::stream::{self, StreamExt};
use kino_core::{
    episode_code, normalize_quality_key, DismissReleaseAlert, MediaKind, ReleaseAlert, ReleaseChoice,
    ReleaseChoiceUpdate, ReleaseOption, TitleDetails, TitleStatus,
};
use sqlx::{PgPool, Row};

use crate::{api::AppState, db, social, userdata};

const MIN_MOVIE_SEEDERS: u32 = 7;
const MIN_PRIMARY_PACK_SEEDERS: u32 = 2;
const MIN_FALLBACK_TV_SEEDERS: u32 = 5;
const EARLY_RELEASE_LOOKAHEAD_DAYS: i64 = 60;
const USER_REFRESH_COOLDOWN: Duration = Duration::from_secs(12 * 60);
const BATCH_PAUSE: Duration = Duration::from_secs(3);

/// Playback position (in seconds) after which an episode's release badge is automatically dismissed.
pub const WATCH_DISMISS_SEC: f64 = 10.0;

fn today_msk_ymd() -> String {
    let msk = FixedOffset::east_opt(3 * 3600).expect("UTC+3");
    Utc::now().with_timezone(&msk).format("%Y-%m-%d").to_string()
}

/// True when the official TMDB release/air date is strictly later than `today_ymd`.
pub fn is_official_date_future(official_date: Option<&str>, today_ymd: &str) -> bool {
    let today = if today_ymd.len() >= 10 {
        &today_ymd[..10]
    } else {
        today_ymd
    };
    official_date.is_some_and(|d| d.len() >= 10 && &d[..10] > today)
}

/// Formats the Home alert badge distinguishing early torrent releases from official releases.
pub fn format_alert_badge(is_early: bool, season: i32, episode: i32, episode_end: i32) -> String {
    let prefix = if is_early {
        "На торрентах"
    } else {
        "Релиз"
    };
    if season > 0 && episode > 0 {
        if episode_end > episode {
            format!("{prefix} · {}–E{:02}", episode_code(season, episode), episode_end)
        } else {
            format!("{prefix} · {}", episode_code(season, episode))
        }
    } else {
        prefix.to_owned()
    }
}

fn is_too_far_future(release_date: Option<&str>, today_ymd: &str) -> bool {
    let Some(rel_raw) = release_date else {
        return false;
    };
    if rel_raw.len() < 10 || today_ymd.len() < 10 {
        return false;
    }
    NaiveDate::parse_from_str(&rel_raw[..10], "%Y-%m-%d")
        .ok()
        .zip(NaiveDate::parse_from_str(&today_ymd[..10], "%Y-%m-%d").ok())
        .is_some_and(|(rel, today)| (rel - today).num_days() > EARLY_RELEASE_LOOKAHEAD_DAYS)
}

static LAST_USER_CHECK: LazyLock<Mutex<HashMap<i64, Instant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn short_quality_label(q: &str) -> &'static str {
    match normalize_quality_key(q) {
        "2160p" => "4K",
        "1080p" => "1080p",
        "720p" => "720p",
        _ => "SD",
    }
}

fn format_release_meta(r: &ReleaseOption) -> Option<String> {
    let mut parts = Vec::new();
    let q = r.quality.trim();
    if !q.is_empty() {
        parts.push(short_quality_label(q).to_owned());
    }
    let v = r.voice.trim();
    if !v.is_empty() && v != "—" {
        parts.push(v.to_owned());
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// True when a movie release satisfies the project's strict quality bar:
/// Russian voice-over (not subs-only), 1080p+, not a theater camrip, not a multi-movie collection, >= 7 seeders.
pub fn suitable_movie_release(r: &ReleaseOption) -> bool {
    if r.seeders < MIN_MOVIE_SEEDERS || r.theater_copy || r.collection {
        return false;
    }
    if !matches!(r.quality.as_str(), "1080p" | "1440p" | "2160p") {
        return false;
    }
    let parsed = crate::torrent::title::parse_title(&r.title);
    let explicit_rus = parsed.has_explicit_audio && parsed.language == "Русский";
    (explicit_rus || r.language == "Русский" && !r.voice.is_empty() && r.voice != "Оригинал") && r.language == "Русский"
}

/// Checks whether a TV `ReleaseOption` explicitly covers `(target_season, target_episode)`.
pub fn tv_release_covers_episode(
    r: &ReleaseOption,
    details: &TitleDetails,
    target_season: i32,
    target_ep: i32,
) -> bool {
    let regular_seasons = details.seasons.iter().filter(|s| s.number > 0).count();
    let season_matches = match r.season {
        Some(s) => s == target_season,
        None => regular_seasons <= 1 && target_season == 1,
    };
    if !season_matches {
        return false;
    }
    match (r.episode_start, r.episode_end) {
        (Some(start), Some(end)) => target_ep >= start && target_ep <= end,
        (None, Some(end)) => target_ep <= end,
        // A whole-season pack without an episode range counts as covering `target_ep`
        // if it explicitly names `target_season` and we are checking Episode 1 (any season pack
        // includes its first episode), or if the season itself has already finished airing on TMDB.
        (None, None) => {
            if target_ep == 1 && r.season == Some(target_season) {
                true
            } else {
                !details.is_ongoing_series()
                    && details
                        .seasons
                        .iter()
                        .any(|s| s.number == target_season && s.episode_count >= target_ep)
            }
        }
        (Some(start), None) => target_ep == start,
    }
}

#[derive(Debug, Clone)]
pub struct MatchedTvEpisodeRelease {
    pub episode_end: i32,
    pub release: ReleaseOption,
    pub from_user_pack: bool,
}

/// Picks the best verified release for `next_ep = (season, episode)`:
/// 1. First checks updated versions of the user's own chosen season pack (matching voice + quality).
/// 2. Falls back to any other 1080p+ Russian-voiced non-camrip release with >= 5 seeders.
pub fn pick_tv_episode_release(
    releases: &[ReleaseOption],
    details: &TitleDetails,
    choices: &[ReleaseChoice],
    season: i32,
    next_ep: i32,
) -> Option<MatchedTvEpisodeRelease> {
    let active_choice = choices
        .iter()
        .find(|c| c.release.season == season && c.release.episode == 0)
        .or_else(|| choices.iter().find(|c| c.release.season == 0 && c.release.episode == 0))
        .or_else(|| choices.iter().find(|c| c.release.season == season));

    if let Some(choice) = active_choice {
        let want_voice = choice.release.voice.as_deref().map(str::trim).unwrap_or("");
        let want_q = choice
            .release
            .quality_key
            .as_deref()
            .or(choice.release.quality.as_deref())
            .map(normalize_quality_key)
            .unwrap_or("1080p");

        let primary = releases
            .iter()
            .filter(|r| {
                !r.theater_copy
                    && r.seeders >= MIN_PRIMARY_PACK_SEEDERS
                    && r.language == "Русский"
                    && tv_release_covers_episode(r, details, season, next_ep)
                    && (!want_voice.is_empty() && r.voice.eq_ignore_ascii_case(want_voice))
                    && (normalize_quality_key(&r.quality) == want_q
                        || matches!(r.quality.as_str(), "1080p" | "1440p" | "2160p"))
            })
            .max_by_key(|r| {
                let exact_q = normalize_quality_key(&r.quality) == want_q;
                let ep_end = r.episode_end.unwrap_or(next_ep);
                (exact_q, ep_end, r.seeders, r.size_bytes)
            });

        if let Some(best) = primary {
            let ep_end = best.episode_end.unwrap_or(next_ep).max(next_ep);
            return Some(MatchedTvEpisodeRelease {
                episode_end: ep_end,
                release: best.clone(),
                from_user_pack: true,
            });
        }
    }

    // Fallback: another studio/pack already released the episode in 1080p+ Russian audio.
    let fallback = releases
        .iter()
        .filter(|r| {
            !r.theater_copy
                && r.seeders >= MIN_FALLBACK_TV_SEEDERS
                && r.language == "Русский"
                && !r.voice.is_empty()
                && r.voice != "Оригинал"
                && matches!(r.quality.as_str(), "1080p" | "1440p" | "2160p")
                && tv_release_covers_episode(r, details, season, next_ep)
        })
        .max_by_key(|r| {
            let is_1080 = normalize_quality_key(&r.quality) == "1080p";
            let ep_end = r.episode_end.unwrap_or(next_ep);
            (ep_end, is_1080, r.seeders, r.size_bytes)
        })?;

    let ep_end = fallback.episode_end.unwrap_or(next_ep).max(next_ep);
    Some(MatchedTvEpisodeRelease {
        episode_end: ep_end,
        release: fallback.clone(),
        from_user_pack: false,
    })
}

/// Lists non-dismissed release alerts for `user_id`, enriched with catalog summaries.
pub async fn list_active_alerts(state: &AppState, user_id: i64) -> Result<Vec<ReleaseAlert>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT a.media_kind, a.tmdb_id, a.season, a.episode, a.badge, a.is_early, a.release_meta, a.infohash, a.detected_at
         FROM release_alert a
         WHERE a.user_id = $1
           AND NOT a.dismissed
           AND NOT EXISTS (
               SELECT 1 FROM watch_progress p
               WHERE p.user_id = a.user_id
                 AND p.media_kind = a.media_kind
                 AND p.tmdb_id = a.tmdb_id
                 AND p.season = a.season
                 AND p.episode = a.episode
                 AND (p.finished OR p.position_sec >= $2)
           )
         ORDER BY a.detected_at DESC
         LIMIT 24",
    )
    .bind(user_id)
    .bind(WATCH_DISMISS_SEC)
    .fetch_all(&state.pool)
    .await?;

    let mut items = Vec::with_capacity(rows.len());
    for r in rows {
        let kind_raw: String = r.try_get("media_kind")?;
        let Some(kind) = MediaKind::parse(&kind_raw) else {
            continue;
        };
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        let season: i32 = r.try_get("season")?;
        let episode: i32 = r.try_get("episode")?;
        let badge: String = r.try_get("badge")?;
        let is_early: bool = r.try_get("is_early").unwrap_or(false);
        let release_meta: Option<String> = r.try_get("release_meta")?;
        let infohash: Option<String> = r.try_get("infohash")?;
        let detected_at: DateTime<Utc> = r.try_get("detected_at")?;
        items.push(ReleaseAlert {
            kind,
            tmdb_id,
            season,
            episode,
            badge,
            is_early,
            release_meta,
            infohash,
            title: None,
            detected_at,
        });
    }

    if items.is_empty() {
        return Ok(items);
    }

    let keys: Vec<(usize, MediaKind, i64)> = items
        .iter()
        .enumerate()
        .map(|(idx, it)| (idx, it.kind, it.tmdb_id))
        .collect();
    let fetched = stream::iter(keys.into_iter().map(|(idx, kind, id)| async move {
        let details = state.catalog.details(kind, id).await.ok();
        (idx, details)
    }))
    .buffer_unordered(6)
    .collect::<Vec<_>>()
    .await;

    let today_ymd = today_msk_ymd();
    let mut summaries = Vec::new();
    for (idx, details_opt) in fetched {
        if let Some(d) = details_opt {
            if items[idx].is_early {
                let it = &mut items[idx];
                let still_early = match it.kind {
                    MediaKind::Movie => is_official_date_future(d.release_date.as_deref(), &today_ymd),
                    MediaKind::Tv => {
                        if d.last_episode.is_some_and(|last| last >= (it.season, it.episode)) {
                            false
                        } else if let Some(next) = d
                            .next_episode
                            .as_ref()
                            .filter(|n| n.season == it.season && n.episode == it.episode)
                        {
                            is_official_date_future(next.air_date.as_deref(), &today_ymd)
                        } else if it.season == 1 && it.episode == 1 {
                            is_official_date_future(d.release_date.as_deref(), &today_ymd)
                        } else {
                            true
                        }
                    }
                };
                if !still_early {
                    it.is_early = false;
                    it.badge = it.badge.replacen("На торрентах", "Релиз", 1);
                    let _ = sqlx::query(
                        "UPDATE release_alert SET is_early = FALSE, badge = $6
                         WHERE user_id = $1 AND media_kind = $2 AND tmdb_id = $3 AND season = $4 AND episode = $5",
                    )
                    .bind(user_id)
                    .bind(it.kind.as_str())
                    .bind(it.tmdb_id)
                    .bind(it.season)
                    .bind(it.episode)
                    .bind(&it.badge)
                    .execute(&state.pool)
                    .await;
                }
            }
            summaries.push(d.summary.clone());
            items[idx].title = Some(d.summary);
        }
    }
    social::enrich_summaries(
        &state.pool,
        &state.config.session_secret,
        &state.sync,
        user_id,
        &mut summaries,
    )
    .await;
    let enriched: HashMap<(MediaKind, i64), _> = summaries.into_iter().map(|s| ((s.kind, s.tmdb_id), s)).collect();
    for it in &mut items {
        if let Some(s) = enriched.get(&(it.kind, it.tmdb_id)) {
            it.title = Some(s.clone());
        }
    }
    Ok(items)
}

pub async fn dismiss_alert(pool: &PgPool, user_id: i64, req: &DismissReleaseAlert) -> Result<(), sqlx::Error> {
    if req.kind == MediaKind::Tv && req.season > 0 && req.episode > 0 {
        sqlx::query(
            "UPDATE release_alert SET dismissed = TRUE
             WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2
               AND (season < $3 OR (season = $3 AND episode <= $4))",
        )
        .bind(user_id)
        .bind(req.tmdb_id)
        .bind(req.season)
        .bind(req.episode)
        .execute(pool)
        .await?;
    } else {
        sqlx::query(
            "UPDATE release_alert SET dismissed = TRUE
             WHERE user_id = $1 AND media_kind = $2 AND tmdb_id = $3",
        )
        .bind(user_id)
        .bind(req.kind.as_str())
        .bind(req.tmdb_id)
        .execute(pool)
        .await?;
    }
    Ok(())
}

/// Automatically dismisses matching alerts once the user starts watching or marks watched.
pub async fn dismiss_on_watch(
    pool: &PgPool,
    user_id: i64,
    kind: MediaKind,
    tmdb_id: i64,
    season: i32,
    episode: i32,
) -> Result<(), sqlx::Error> {
    dismiss_alert(
        pool,
        user_id,
        &DismissReleaseAlert {
            kind,
            tmdb_id,
            season,
            episode,
        },
    )
    .await
}

/// Highest episode `(season, episode)` already detected in `release_alert` for `(user_id, tmdb_id)`.
pub async fn highest_detected_tv_episode(
    pool: &PgPool,
    user_id: i64,
    tmdb_id: i64,
) -> Result<Option<(i32, i32)>, sqlx::Error> {
    let row = sqlx::query(
        "SELECT season, episode FROM release_alert
         WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2 AND season > 0 AND episode > 0
         ORDER BY season DESC, episode DESC LIMIT 1",
    )
    .bind(user_id)
    .bind(tmdb_id)
    .fetch_optional(pool)
    .await?;
    Ok(row.and_then(|r| Some((r.try_get("season").ok()?, r.try_get("episode").ok()?))))
}

/// Returns tracker-verified release alerts for `user_id` keyed by `(kind, tmdb_id, season, episode)`.
/// Includes dismissed alerts because availability on trackers remains a Calendar fact.
pub async fn alerts_for_calendar(
    pool: &PgPool,
    user_id: i64,
) -> Result<HashMap<(MediaKind, i64, i32, i32), Option<String>>, sqlx::Error> {
    let rows = sqlx::query(
        "SELECT media_kind, tmdb_id, season, episode, release_meta
         FROM release_alert
         WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await?;
    let mut map = HashMap::with_capacity(rows.len());
    for r in rows {
        let kind_raw: String = r.try_get("media_kind")?;
        let Some(kind) = MediaKind::parse(&kind_raw) else {
            continue;
        };
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        let season: i32 = r.try_get("season")?;
        let episode: i32 = r.try_get("episode")?;
        let meta: Option<String> = r.try_get("release_meta")?;
        map.insert((kind, tmdb_id, season, episode), meta);
    }
    Ok(map)
}

#[allow(clippy::too_many_arguments)]
async fn upsert_alert(
    pool: &PgPool,
    user_id: i64,
    kind: MediaKind,
    tmdb_id: i64,
    season: i32,
    episode: i32,
    badge: &str,
    is_early: bool,
    release_meta: Option<&str>,
    infohash: Option<&str>,
) -> Result<bool, sqlx::Error> {
    // Supersede older undismissed episode alerts on the same series so the Home shelf shows one clean card per series.
    if kind == MediaKind::Tv && season > 0 && episode > 0 {
        let _ = sqlx::query(
            "UPDATE release_alert SET dismissed = TRUE
             WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2
               AND NOT dismissed
               AND (season < $3 OR (season = $3 AND episode < $4))",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .bind(season)
        .bind(episode)
        .execute(pool)
        .await;
    }
    let inserted: Option<bool> = sqlx::query_scalar(
        "INSERT INTO release_alert (user_id, media_kind, tmdb_id, season, episode, badge, is_early, release_meta, infohash)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
         ON CONFLICT (user_id, media_kind, tmdb_id, season, episode) DO UPDATE SET
           badge = EXCLUDED.badge,
           is_early = EXCLUDED.is_early,
           release_meta = COALESCE(EXCLUDED.release_meta, release_alert.release_meta),
           infohash = COALESCE(EXCLUDED.infohash, release_alert.infohash)
         RETURNING (xmax = 0)",
    )
    .bind(user_id)
    .bind(kind.as_str())
    .bind(tmdb_id)
    .bind(season)
    .bind(episode)
    .bind(badge)
    .bind(is_early)
    .bind(release_meta)
    .bind(infohash)
    .fetch_optional(pool)
    .await?;
    Ok(inserted.unwrap_or(false))
}

/// Triggers an asynchronous, rate-limited refresh of `user_id`'s followed series & waited movies.
pub fn trigger_background_user_refresh(state: &AppState, user_id: i64, force: bool) {
    if !state.media.has_indexers() {
        return;
    }
    {
        let mut map = LAST_USER_CHECK.lock().unwrap_or_else(|e| e.into_inner());
        if !force && map.get(&user_id).is_some_and(|t| t.elapsed() < USER_REFRESH_COOLDOWN) {
            return;
        }
        map.insert(user_id, Instant::now());
    }
    let st = state.clone();
    tokio::spawn(async move {
        if let Err(e) = refresh_for_user(&st, user_id, false).await {
            tracing::debug!(user_id, error = %e, "background user release alert check failed");
        }
    });
}

/// Checks one specific TV series immediately (e.g. when opening its page while in `waiting_episode` or `waiting_release`).
pub async fn check_single_series_for_user(state: &AppState, user_id: i64, tmdb_id: i64) -> anyhow::Result<bool> {
    let cur = userdata::get_state(&state.pool, user_id, MediaKind::Tv, tmdb_id).await?;
    let Some(status) = cur.status else {
        return Ok(false);
    };
    let today = today_msk_ymd();
    match status {
        TitleStatus::WaitingEpisode => check_one_tv_series(state, user_id, 0, tmdb_id, status, &today, false).await,
        TitleStatus::WaitingRelease => check_one_waited_tv(state, user_id, 0, tmdb_id, &today, false).await,
        _ => Ok(false),
    }
}

pub async fn refresh_for_user(state: &AppState, user_id: i64, queue_telegram: bool) -> anyhow::Result<usize> {
    let mut created = 0usize;
    let tg_id: i64 = if queue_telegram {
        sqlx::query_scalar("SELECT telegram_id FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&state.pool)
            .await?
            .unwrap_or(0)
    } else {
        0
    };
    let today = today_msk_ymd();

    // 1. Check ONLY waited TV series (`waiting_episode`) — never mid-season `watching` series.
    let tv_rows = sqlx::query(
        "SELECT tmdb_id, status FROM title_state
         WHERE user_id = $1 AND media_kind = 'tv' AND status = 'waiting_episode'
         ORDER BY updated_at DESC
         LIMIT 25",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;

    for (idx, r) in tv_rows.into_iter().enumerate() {
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        let st_raw: String = r.try_get("status")?;
        let Some(st) = TitleStatus::parse(&st_raw) else {
            continue;
        };
        if check_one_tv_series(state, user_id, tg_id, tmdb_id, st, &today, queue_telegram)
            .await
            .unwrap_or(false)
        {
            created += 1;
        }
        if idx + 1 < 25 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }

    // 2. Check waited unreleased TV series (`waiting_release`).
    let waited_tv_rows = sqlx::query(
        "SELECT tmdb_id FROM title_state
         WHERE user_id = $1 AND media_kind = 'tv' AND status = 'waiting_release'
         ORDER BY updated_at DESC LIMIT 20",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;

    for r in waited_tv_rows {
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        if check_one_waited_tv(state, user_id, tg_id, tmdb_id, &today, queue_telegram)
            .await
            .unwrap_or(false)
        {
            created += 1;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    // 3. Check waited movies (`waiting_release`).
    let movie_rows = sqlx::query(
        "SELECT tmdb_id FROM title_state
         WHERE user_id = $1 AND media_kind = 'movie' AND status = 'waiting_release'
         ORDER BY updated_at DESC LIMIT 20",
    )
    .bind(user_id)
    .fetch_all(&state.pool)
    .await?;

    for r in movie_rows {
        let tmdb_id: i64 = r.try_get("tmdb_id")?;
        if check_one_waited_movie(state, user_id, tg_id, tmdb_id, &today, queue_telegram)
            .await
            .unwrap_or(false)
        {
            created += 1;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    Ok(created)
}

/// Periodic background sweep across all users (invoked hourly from `jobs::spawn`).
pub async fn check_all_users(state: &AppState) -> anyhow::Result<usize> {
    if !state.media.has_indexers() {
        return Ok(0);
    }
    let user_ids: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT user_id FROM title_state
         WHERE status IN ('waiting_episode', 'waiting_release')
         ORDER BY user_id",
    )
    .fetch_all(&state.pool)
    .await?;

    let mut total = 0usize;
    let mut seen_users = HashSet::new();
    for uid in user_ids {
        if !seen_users.insert(uid) {
            continue;
        }
        total += refresh_for_user(state, uid, true).await.unwrap_or(0);
        tokio::time::sleep(BATCH_PAUSE).await;
    }
    Ok(total)
}

async fn check_one_tv_series(
    state: &AppState,
    user_id: i64,
    telegram_id: i64,
    tmdb_id: i64,
    current_status: TitleStatus,
    today_ymd: &str,
    queue_telegram: bool,
) -> anyhow::Result<bool> {
    let progress = db::title_progress(&state.pool, user_id, MediaKind::Tv, tmdb_id).await?;
    let max_finished = progress
        .iter()
        .filter(|p| p.finished && p.season > 0 && p.episode > 0)
        .map(|p| (p.season, p.episode))
        .max();
    let Some((cur_s, cur_e)) = max_finished else {
        return Ok(false);
    };

    let details = state.catalog.details(MediaKind::Tv, tmdb_id).await?;
    let next_same_season = (cur_s, cur_e + 1);

    // If user already started watching `next_same_season`, no alert needed.
    if progress
        .iter()
        .any(|p| (p.season, p.episode) >= next_same_season && (p.finished || p.position_sec >= WATCH_DISMISS_SEC))
    {
        return Ok(false);
    }

    if !state.media.has_indexers() {
        // Without indexers (e.g. demo mode), rely on catalog's `last_episode`.
        if details.last_episode.is_some_and(|last| last >= next_same_season)
            && current_status == TitleStatus::WaitingEpisode
        {
            userdata::set_status(
                &state.pool,
                user_id,
                MediaKind::Tv,
                tmdb_id,
                Some(TitleStatus::Watching),
            )
            .await?;
            return Ok(true);
        }
        return Ok(false);
    }

    let choices = db::release_choices(&state.pool, user_id, MediaKind::Tv, tmdb_id).await?;
    let list = crate::play::fetch_release_list(state, &details, Some(cur_s))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;

    // Check next episode in current season first; if current season finished airing, also check `(cur_s + 1, 1)`.
    let mut candidate =
        pick_tv_episode_release(&list.releases, &details, &choices, cur_s, cur_e + 1).map(|m| (cur_s, cur_e + 1, m));
    if candidate.is_none()
        && details
            .seasons
            .iter()
            .any(|s| s.number == cur_s + 1 && s.episode_count > 0)
    {
        if let Ok(next_s_list) = crate::play::fetch_release_list(state, &details, Some(cur_s + 1)).await {
            candidate = pick_tv_episode_release(&next_s_list.releases, &details, &choices, cur_s + 1, 1)
                .map(|m| (cur_s + 1, 1, m));
        }
    }

    let Some((found_s, found_e, matched)) = candidate else {
        return Ok(false);
    };

    // If the user's own Russian season pack updated its infohash on the tracker with the new episode,
    // automatically refresh `release_choice` so 1-click Play opens the updated pack seamlessly!
    if matched.from_user_pack && kino_core::is_release_key(&matched.release.infohash) {
        let existing_same = choices.iter().any(|c| {
            (c.release.season == found_s || c.release.season == 0)
                && c.release.infohash.eq_ignore_ascii_case(&matched.release.infohash)
        });
        if !existing_same {
            let qkey = normalize_quality_key(&matched.release.quality).to_owned();
            let update = ReleaseChoiceUpdate {
                kind: MediaKind::Tv,
                tmdb_id,
                season: found_s,
                episode: 0,
                infohash: matched.release.infohash.to_ascii_lowercase(),
                title: Some(matched.release.title.clone()),
                quality: Some(matched.release.quality.clone()),
                quality_key: Some(qkey),
                voice: Some(matched.release.voice.clone()),
            };
            let _ = db::save_release_choice(&state.pool, user_id, &update).await;
            tracing::info!(
                user_id,
                tmdb_id,
                season = found_s,
                new_episode = found_e,
                episode_end = matched.episode_end,
                voice = %matched.release.voice,
                infohash = %matched.release.infohash,
                "auto-updated user season-pack release choice with new episode"
            );
        }
    }

    if matches!(current_status, TitleStatus::WaitingEpisode | TitleStatus::Watched) {
        userdata::set_status(
            &state.pool,
            user_id,
            MediaKind::Tv,
            tmdb_id,
            Some(TitleStatus::Watching),
        )
        .await?;
        tracing::info!(
            user_id,
            tmdb_id,
            season = found_s,
            episode = found_e,
            from_user_pack = matched.from_user_pack,
            "flipped series status to watching after verifying new episode on trackers"
        );
    }

    let official_air_date = if let Some(next) = details
        .next_episode
        .as_ref()
        .filter(|n| n.season == found_s && n.episode == found_e)
    {
        next.air_date.clone()
    } else {
        state
            .catalog
            .season(tmdb_id, found_s)
            .await
            .ok()
            .and_then(|s| s.episodes.into_iter().find(|ep| ep.number == found_e))
            .and_then(|ep| ep.air_date)
    };
    let is_early = is_official_date_future(official_air_date.as_deref(), today_ymd);
    let badge = format_alert_badge(is_early, found_s, found_e, matched.episode_end);
    let meta = format_release_meta(&matched.release);
    let hash_opt = kino_core::is_infohash(&matched.release.infohash).then_some(matched.release.infohash.as_str());
    let is_new = upsert_alert(
        &state.pool,
        user_id,
        MediaKind::Tv,
        tmdb_id,
        found_s,
        found_e,
        &badge,
        is_early,
        meta.as_deref(),
        hash_opt,
    )
    .await?;

    if is_new && queue_telegram && telegram_id > 0 {
        let prev_notified: Option<(i32, i32)> = sqlx::query(
            "SELECT notified_season, notified_episode FROM title_state
             WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .fetch_optional(&state.pool)
        .await?
        .and_then(|r| {
            let s: Option<i32> = r.try_get("notified_season").ok()?;
            let e: Option<i32> = r.try_get("notified_episode").ok()?;
            s.zip(e)
        });
        let latest_ep = (found_s, matched.episode_end);
        if prev_notified.is_none_or(|seen| latest_ep > seen) {
            userdata::set_notified(&state.pool, user_id, tmdb_id, latest_ep).await?;
        }
    }

    Ok(is_new)
}

/// Finds a verified 1080p+ Russian-voiced release covering S01E01 for a waited unreleased TV series.
pub async fn find_tv_premiere_release(
    state: &AppState,
    details: &TitleDetails,
    today_ymd: &str,
) -> anyhow::Result<Option<MatchedTvEpisodeRelease>> {
    let premiere_date = details
        .next_episode
        .as_ref()
        .filter(|n| n.season == 1 && n.episode == 1)
        .and_then(|n| n.air_date.as_deref())
        .or(details.release_date.as_deref());
    if is_too_far_future(premiere_date, today_ymd) {
        return Ok(None);
    }
    let list = crate::play::fetch_release_list(state, details, Some(1))
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    Ok(pick_tv_episode_release(&list.releases, details, &[], 1, 1))
}

/// Inserts or updates a S01E01 release alert card for a newly released TV series.
pub async fn record_waited_tv_alert(
    state: &AppState,
    user_id: i64,
    details: &TitleDetails,
    matched: &MatchedTvEpisodeRelease,
    today_ymd: &str,
) -> anyhow::Result<bool> {
    let is_early = if details.last_episode.is_some_and(|last| last >= (1, 1)) {
        false
    } else {
        let official_air_date = details
            .next_episode
            .as_ref()
            .filter(|n| n.season == 1 && n.episode == 1)
            .and_then(|n| n.air_date.clone())
            .or_else(|| details.release_date.clone());
        is_official_date_future(official_air_date.as_deref(), today_ymd)
    };
    let badge = format_alert_badge(is_early, 1, 1, matched.episode_end);
    let meta = format_release_meta(&matched.release);
    let hash_opt = kino_core::is_infohash(&matched.release.infohash).then_some(matched.release.infohash.as_str());
    let is_new = upsert_alert(
        &state.pool,
        user_id,
        MediaKind::Tv,
        details.summary.tmdb_id,
        1,
        1,
        &badge,
        is_early,
        meta.as_deref(),
        hash_opt,
    )
    .await?;
    Ok(is_new)
}

async fn check_one_waited_tv(
    state: &AppState,
    user_id: i64,
    telegram_id: i64,
    tmdb_id: i64,
    today_ymd: &str,
    queue_telegram: bool,
) -> anyhow::Result<bool> {
    let progress = db::title_progress(&state.pool, user_id, MediaKind::Tv, tmdb_id).await?;
    if progress
        .iter()
        .any(|p| p.finished || p.position_sec >= WATCH_DISMISS_SEC)
    {
        return Ok(false);
    }

    let details = state.catalog.details(MediaKind::Tv, tmdb_id).await?;
    let Some(matched) = find_tv_premiere_release(state, &details, today_ymd).await? else {
        return Ok(false);
    };

    if queue_telegram && telegram_id > 0 {
        let _ = sqlx::query(
            "WITH moved AS (
                UPDATE title_state SET status = 'want', updated_at = now()
                WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2 AND status = 'waiting_release'
                RETURNING user_id
            )
            INSERT INTO telegram_notification (telegram_id, media_kind, tmdb_id, title)
             SELECT $3::bigint, 'tv', $2, $4 FROM moved WHERE $3::bigint > 0",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .bind(telegram_id)
        .bind(&details.summary.title)
        .execute(&state.pool)
        .await;
    } else {
        let _ = sqlx::query(
            "UPDATE title_state SET status = 'want', updated_at = now()
             WHERE user_id = $1 AND media_kind = 'tv' AND tmdb_id = $2 AND status = 'waiting_release'",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .execute(&state.pool)
        .await;
    }

    record_waited_tv_alert(state, user_id, &details, &matched, today_ymd).await
}

async fn check_one_waited_movie(
    state: &AppState,
    user_id: i64,
    telegram_id: i64,
    tmdb_id: i64,
    today_ymd: &str,
    queue_telegram: bool,
) -> anyhow::Result<bool> {
    let details = state.catalog.details(MediaKind::Movie, tmdb_id).await?;
    if is_too_far_future(details.release_date.as_deref(), today_ymd) {
        return Ok(false);
    }
    let list = crate::play::fetch_release_list(state, &details, None)
        .await
        .map_err(|e| anyhow::anyhow!(e.message))?;
    let Some(best) = list
        .releases
        .iter()
        .filter(|r| suitable_movie_release(r))
        .max_by_key(|r| {
            let is_1080_or_4k = matches!(r.quality.as_str(), "2160p" | "1080p");
            (is_1080_or_4k, r.seeders, r.size_bytes)
        })
    else {
        return Ok(false);
    };

    let _ = sqlx::query(
        "INSERT INTO verified_movie (tmdb_id, has_release, checked_at)
         VALUES ($1, TRUE, now())
         ON CONFLICT (tmdb_id) DO UPDATE SET has_release = TRUE, checked_at = now()",
    )
    .bind(tmdb_id)
    .execute(&state.pool)
    .await;

    if queue_telegram && telegram_id > 0 {
        let _ = sqlx::query(
            "WITH moved AS (
                UPDATE title_state SET status = 'want', updated_at = now()
                WHERE user_id = $1 AND media_kind = 'movie' AND tmdb_id = $2 AND status = 'waiting_release'
                RETURNING user_id
            )
            INSERT INTO telegram_notification (telegram_id, media_kind, tmdb_id, title)
             SELECT $3::bigint, 'movie', $2, $4 FROM moved WHERE $3::bigint > 0",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .bind(telegram_id)
        .bind(&details.summary.title)
        .execute(&state.pool)
        .await;
    } else {
        let _ = sqlx::query(
            "UPDATE title_state SET status = 'want', updated_at = now()
             WHERE user_id = $1 AND media_kind = 'movie' AND tmdb_id = $2 AND status = 'waiting_release'",
        )
        .bind(user_id)
        .bind(tmdb_id)
        .execute(&state.pool)
        .await;
    }

    let is_early = is_official_date_future(details.release_date.as_deref(), today_ymd);
    let badge = format_alert_badge(is_early, 0, 0, 0);
    let meta = format_release_meta(best);
    let hash_opt = kino_core::is_infohash(&best.infohash).then_some(best.infohash.as_str());
    let is_new = upsert_alert(
        &state.pool,
        user_id,
        MediaKind::Movie,
        tmdb_id,
        0,
        0,
        &badge,
        is_early,
        meta.as_deref(),
        hash_opt,
    )
    .await?;
    Ok(is_new)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use kino_core::{SeasonSummary, TitleSummary};

    fn sample_series() -> TitleDetails {
        TitleDetails {
            summary: TitleSummary {
                kind: MediaKind::Tv,
                tmdb_id: 259909,
                title: "Декстер: Воскрешение".into(),
                original_title: Some("Dexter: Resurrection".into()),
                year: Some(2025),
                poster_path: None,
                backdrop_path: None,
                rating: Some(8.5),
                overview: None,
                user_rating: None,
                user_status: None,
                peers: Vec::new(),
                preloaded: false,
            },
            genres: Vec::new(),
            runtime_min: Some(52),
            tagline: None,
            seasons: vec![
                SeasonSummary {
                    number: 1,
                    name: "Сезон 1".into(),
                    episode_count: 10,
                    year: Some(2025),
                },
                SeasonSummary {
                    number: 2,
                    name: "Сезон 2".into(),
                    episode_count: 10,
                    year: Some(2026),
                },
            ],
            imdb_id: None,
            last_episode: Some((2, 7)),
            series_status: Some("Returning Series".into()),
            release_date: Some("2025-07-11".into()),
            next_episode: None,
            alternative_titles: Vec::new(),
            trailer_key: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_tv_rel(
        hash: char,
        title: &str,
        voice: &str,
        lang: &str,
        quality: &str,
        season: i32,
        ep_end: i32,
        seeders: u32,
    ) -> ReleaseOption {
        ReleaseOption {
            infohash: hash.to_string().repeat(40),
            title: title.into(),
            quality: quality.into(),
            size_bytes: 12_000_000_000,
            seeders,
            voice: voice.into(),
            language: lang.into(),
            tracker: "RuTracker".into(),
            added: "2026-12-20".into(),
            year: Some(2026),
            season: Some(season),
            episode_start: Some(1),
            episode_end: Some(ep_end),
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
        }
    }

    #[test]
    fn prefers_updated_user_season_pack_and_falls_back_when_abandoned() {
        let details = sample_series();
        let user_choice = vec![ReleaseChoice {
            release: ReleaseChoiceUpdate {
                kind: MediaKind::Tv,
                tmdb_id: 259909,
                season: 2,
                episode: 0,
                infohash: "a".repeat(40),
                title: Some("Декстер: Воскрешение [S02] (1-7 из 10) [1080p] LE-Production".into()),
                quality: Some("1080p".into()),
                quality_key: Some("1080p".into()),
                voice: Some("LE-Production".into()),
            },
            chosen_at: Utc::now(),
            picked_by: None,
            manual: true,
        }];

        // Case 1: Both LE-Production (updated to ep 8, new hash 'b') and LostFilm (ep 8, more seeders) exist -> picks LE-Production!
        let releases = vec![
            make_tv_rel(
                'b',
                "Декстер: Воскрешение [S02] (1-8 из 10) [1080p] LE-Production",
                "LE-Production",
                "Русский",
                "1080p",
                2,
                8,
                12,
            ),
            make_tv_rel(
                'c',
                "Декстер: Воскрешение [S02] (1-8 из 10) [1080p] LostFilm",
                "LostFilm",
                "Русский",
                "1080p",
                2,
                8,
                95,
            ),
        ];
        let hit = pick_tv_episode_release(&releases, &details, &user_choice, 2, 8).expect("matched pack");
        assert!(hit.from_user_pack);
        assert_eq!(hit.release.voice, "LE-Production");
        assert_eq!(hit.release.infohash, "b".repeat(40));

        // Case 2: LE-Production stuck on ep 7 (abandoned/delayed), LostFilm has ep 8 in 1080p RUS -> falls back to LostFilm!
        let abandoned = vec![
            make_tv_rel(
                'a',
                "Декстер: Воскрешение [S02] (1-7 из 10) [1080p] LE-Production",
                "LE-Production",
                "Русский",
                "1080p",
                2,
                7,
                25,
            ),
            make_tv_rel(
                'e',
                "Dexter Resurrection S02E08 1080p ENG",
                "Оригинал",
                "Английский",
                "1080p",
                2,
                8,
                200,
            ),
            make_tv_rel(
                'c',
                "Декстер: Воскрешение [S02] (1-8 из 10) [1080p] LostFilm",
                "LostFilm",
                "Русский",
                "1080p",
                2,
                8,
                40,
            ),
        ];
        let fb = pick_tv_episode_release(&abandoned, &details, &user_choice, 2, 8).expect("fallback pack");
        assert!(!fb.from_user_pack);
        assert_eq!(fb.release.voice, "LostFilm");
    }

    #[test]
    fn movie_quality_gate_rejects_camrip_720p_and_subs_only() {
        let mut good = make_tv_rel(
            'm',
            "Фильм / Movie (2026) WEB-DL 1080p | Дубляж",
            "Дубляж",
            "Русский",
            "1080p",
            0,
            0,
            15,
        );
        good.season = None;
        good.episode_start = None;
        good.episode_end = None;
        assert!(suitable_movie_release(&good));

        let mut cam = good.clone();
        cam.theater_copy = true;
        assert!(!suitable_movie_release(&cam));

        let mut low_res = good.clone();
        low_res.quality = "720p".into();
        assert!(!suitable_movie_release(&low_res));

        let mut subs_only = good.clone();
        subs_only.title = "Movie (2026) WEB-DL 1080p ENG Sub Rus".into();
        subs_only.language = "Оригинал".into();
        subs_only.voice = "Оригинал".into();
        assert!(!suitable_movie_release(&subs_only));
    }

    #[test]
    fn distinguishes_early_torrent_and_official_release_badges() {
        assert!(is_official_date_future(Some("2026-12-27"), "2026-12-21"));
        assert!(!is_official_date_future(Some("2026-12-21"), "2026-12-21"));
        assert!(!is_official_date_future(Some("2026-12-20"), "2026-12-21"));
        assert!(!is_official_date_future(None, "2026-12-21"));

        assert_eq!(format_alert_badge(true, 2, 9, 9), "На торрентах · S02E09");
        assert_eq!(format_alert_badge(false, 2, 9, 9), "Релиз · S02E09");
        assert_eq!(format_alert_badge(true, 2, 9, 10), "На торрентах · S02E09–E10");
        assert_eq!(format_alert_badge(true, 0, 0, 0), "На торрентах");
        assert_eq!(format_alert_badge(false, 0, 0, 0), "Релиз");

        assert!(is_too_far_future(Some("2027-06-01"), "2026-12-21"));
        assert!(!is_too_far_future(Some("2027-01-15"), "2026-12-21"));
        assert!(!is_too_far_future(None, "2026-12-21"));
    }

    #[test]
    fn season_pack_without_episode_range_covers_premiere_ep1_only_when_season_matches() {
        let mut details = sample_series();
        details.last_episode = None;
        details.series_status = Some("Returning Series".into());

        let mut season1_pack = make_tv_rel(
            'p',
            "Гарри Поттер / Сезон 1 [2026, WEB-DL 1080p] Дубляж",
            "Дубляж",
            "Русский",
            "1080p",
            1,
            1,
            25,
        );
        season1_pack.episode_start = None;
        season1_pack.episode_end = None;
        assert!(tv_release_covers_episode(&season1_pack, &details, 1, 1));
        assert!(!tv_release_covers_episode(&season1_pack, &details, 1, 2));

        let mut unseasoned = season1_pack.clone();
        unseasoned.season = None;
        assert!(!tv_release_covers_episode(&unseasoned, &details, 1, 1));
    }
}
