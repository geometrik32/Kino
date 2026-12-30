//! Talks to the Kino server. The app is served by the same server, so URLs are relative.

use std::sync::LazyLock;

use kino_core::{
    ApiError, AuthResponse, CalendarEntry, CatalogRow, ContinueItem, DismissReleaseAlert, EpisodeRatingUpdate,
    HistoryEntry, HomeFeed, LoginLink, LoginLinkRequest, LoginLinkStatus, MarkWatched, Me, MediaKind, MediaSegment,
    PersonDetails, PlayInfo, PlayProbe, PlayProbeRequest, PlayRequest, PreloadItem, PreloadRequest, Progress,
    ProgressUpdate, RatingUpdate, ReleaseAlert, ReleaseChoice, ReleaseChoiceUpdate, ReleaseList, ResolveReleaseRequest,
    ResolveReleaseResponse, SearchResults, SearchSourcesSettings, SearchSourcesUpdate, Season, SeasonRatingUpdate,
    ShelfPage, StatusUpdate, StreamProgress, StreamStartMeta, SyncJoinRequest, SyncJoinResponse, SyncLeaveRequest,
    TitleDetails, TitleExtras, TitleState, TitleStatus, TracksUpdate, UserPrefs, UserPublicProfile, UserSocialLibrary,
    VideoScale, WebAppAuthRequest, WidgetAuthRequest,
};
use reqwest::{Client, RequestBuilder, Response};
use serde::de::DeserializeOwned;

use crate::platform;

const TOKEN_KEY: &str = "kino.token";
const PENDING_PROGRESS_KEY: &str = "kino.pending_progress.v1";

type ExitFlushFn = Box<dyn Fn()>;
thread_local! {
    static EXIT_FLUSH_HOOK: std::cell::RefCell<Option<ExitFlushFn>> = std::cell::RefCell::new(None);
}

pub fn set_exit_flush_hook(hook: Option<ExitFlushFn>) {
    EXIT_FLUSH_HOOK.with(|slot| {
        *slot.borrow_mut() = hook;
    });
}

#[cfg_attr(not(all(feature = "desktop", not(feature = "mobile"))), allow(dead_code))]
pub fn run_exit_flush_hook() {
    let hook = EXIT_FLUSH_HOOK.with(|slot| slot.borrow_mut().take());
    if let Some(f) = hook {
        f();
    }
}
#[cfg(target_arch = "wasm32")]
const RELOADED_WEB_ASSET_KEY: &str = "kino.web_reloaded_to";

#[cfg(any(test, target_arch = "wasm32"))]
fn extract_release_web_asset(src: &str) -> Option<&str> {
    let start = src.find("kino-app-dxh")?;
    let rest = &src[start..];
    let end = rest.find(".js")?;
    let tag = &rest[..end + 3];
    (tag.len() <= 96
        && tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')))
    .then_some(tag)
}

#[cfg(target_arch = "wasm32")]
static PENDING_WEB_ASSET: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(target_arch = "wasm32")]
fn current_web_asset() -> Option<&'static str> {
    static CURRENT: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CURRENT
        .get_or_init(|| {
            let doc = web_sys::window()?.document()?;
            let el = doc.query_selector("script[src*='kino-app-dxh']").ok().flatten()?;
            let src = el.get_attribute("src")?;
            extract_release_web_asset(&src).map(str::to_owned)
        })
        .as_deref()
}

#[cfg(target_arch = "wasm32")]
fn note_web_asset_header(resp: &Response) {
    let Some(cur) = current_web_asset() else { return };
    let Some(server) = resp
        .headers()
        .get("x-kino-web-asset")
        .and_then(|v| v.to_str().ok())
        .and_then(extract_release_web_asset)
    else {
        return;
    };
    if server != cur {
        if let Ok(mut pending) = PENDING_WEB_ASSET.lock() {
            *pending = Some(server.to_owned());
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn note_web_asset_header(_resp: &Response) {}

/// If the running WASM bundle is older than the server's deployed web bundle, triggers a clean
/// page reload (at most once per target asset hash) and returns `true` so callers abort old work.
#[cfg(target_arch = "wasm32")]
pub fn reload_for_web_update(autoplay_title: bool) -> bool {
    let target = PENDING_WEB_ASSET.lock().ok().and_then(|mut g| g.take());
    let Some(target) = target else {
        return false;
    };
    let Some(win) = web_sys::window() else {
        return false;
    };
    if let Ok(Some(ss)) = win.session_storage() {
        if ss.get_item(RELOADED_WEB_ASSET_KEY).ok().flatten().as_deref() == Some(target.as_str()) {
            return false;
        }
        let _ = ss.set_item(RELOADED_WEB_ASSET_KEY, &target);
    }
    let loc = win.location();
    if autoplay_title && !crate::telegram::is_telegram() {
        if let (Ok(path), Ok(search), Ok(hash)) = (loc.pathname(), loc.search(), loc.hash()) {
            if search.contains("open=") && !search.contains("play=") {
                let next = format!("{path}{search}&play=1{hash}");
                if loc.replace(&next).is_ok() {
                    return true;
                }
            }
        }
    }
    loc.reload().is_ok()
}

/// If the running WASM bundle is older than the server's deployed web bundle, triggers a clean
/// page reload and returns `true`. Always `false` on native apps.
#[cfg(not(target_arch = "wasm32"))]
pub fn reload_for_web_update(_autoplay_title: bool) -> bool {
    false
}

pub async fn saved_token() -> Option<String> {
    platform::storage_get(TOKEN_KEY).await
}

pub fn save_token(token: &str) {
    platform::storage_set(TOKEN_KEY, token);
}

pub fn forget_token() {
    platform::storage_remove(TOKEN_KEY);
}

#[cfg(not(target_arch = "wasm32"))]
static CLIENT: LazyLock<Client> = LazyLock::new(|| {
    Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(95))
        .build()
        .expect("HTTP client")
});

#[cfg(target_arch = "wasm32")]
static CLIENT: LazyLock<Client> = LazyLock::new(Client::new);

/// A request to `path` (e.g. `/api/me`), with the user's token when there is one.
fn request(method: reqwest::Method, path: &str, token: Option<&str>) -> RequestBuilder {
    let r = CLIENT.request(method, platform::abs(path));
    match token {
        Some(t) => r.bearer_auth(t),
        None => r,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn with_timeout(req: RequestBuilder, secs: u64) -> RequestBuilder {
    req.timeout(std::time::Duration::from_secs(secs))
}

#[cfg(target_arch = "wasm32")]
fn with_timeout(req: RequestBuilder, _secs: u64) -> RequestBuilder {
    req
}

/// An API failure, with the server's code (`not_invited`, `unauthorized`, ...) when there is one.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub code: String,
    pub message: String,
    pub available_episodes: Vec<(i32, i32)>,
}

impl Failure {
    fn network(e: impl std::fmt::Display) -> Self {
        Self {
            code: "network".into(),
            message: format!("Нет связи с сервером: {e}"),
            available_episodes: Vec::new(),
        }
    }
}

async fn decode<T: DeserializeOwned>(resp: Response) -> Result<T, Failure> {
    let status = resp.status();
    if status.is_success() {
        note_web_asset_header(&resp);
        return resp.json().await.map_err(Failure::network);
    }
    match resp.json::<ApiError>().await {
        Ok(e) => Err(Failure {
            code: e.code,
            message: e.message,
            available_episodes: e.available_episodes,
        }),
        Err(_) => Err(Failure {
            code: "http".into(),
            message: format!("HTTP {}", status.as_u16()),
            available_episodes: Vec::new(),
        }),
    }
}

async fn get<T: DeserializeOwned>(path: &str, token: &str) -> Result<T, Failure> {
    let resp = request(reqwest::Method::GET, path, Some(token))
        .send()
        .await
        .map_err(Failure::network)?;
    decode(resp).await
}

pub async fn login_webapp(init_data: String, invite: Option<String>) -> Result<AuthResponse, Failure> {
    let req = request(reqwest::Method::POST, "/api/auth/webapp", None).json(&WebAppAuthRequest { init_data, invite });
    decode(req.send().await.map_err(Failure::network)?).await
}

pub async fn login_widget(req: WidgetAuthRequest) -> Result<AuthResponse, Failure> {
    let req = request(reqwest::Method::POST, "/api/auth/widget", None).json(&req);
    decode(req.send().await.map_err(Failure::network)?).await
}

/// Starts logging in through the Telegram app.
pub async fn start_login_link(invite: Option<String>) -> Result<LoginLink, Failure> {
    let req = request(reqwest::Method::POST, "/api/auth/link", None).json(&LoginLinkRequest { invite });
    decode(req.send().await.map_err(Failure::network)?).await
}

pub async fn poll_login_link(token: &str) -> Result<LoginLinkStatus, Failure> {
    let resp = request(reqwest::Method::GET, &format!("/api/auth/link/{token}"), None)
        .send()
        .await
        .map_err(Failure::network)?;
    decode(resp).await
}

pub async fn me(token: &str) -> Result<Me, Failure> {
    get("/api/me", token).await
}

pub async fn logout(token: &str) -> Result<(), Failure> {
    send("POST", "/api/auth/logout", token, None::<&()>).await
}

pub async fn continue_watching(token: &str) -> Result<Vec<ContinueItem>, Failure> {
    flush_pending_progress(token).await;
    get("/api/continue", token).await
}

pub async fn release_alerts(token: &str) -> Result<Vec<ReleaseAlert>, Failure> {
    get("/api/release-alerts", token).await
}

pub async fn dismiss_release_alert(token: &str, req: &DismissReleaseAlert) -> Result<(), Failure> {
    send("POST", "/api/release-alerts/dismiss", token, Some(req)).await
}

pub async fn stream_start_meta(url_or_path: &str) -> Result<StreamStartMeta, Failure> {
    let full = if url_or_path.starts_with("http://") || url_or_path.starts_with("https://") {
        url_or_path.to_owned()
    } else {
        platform::abs(url_or_path)
    };
    let req = with_timeout(CLIENT.get(full), 10);
    let resp = req.send().await.map_err(Failure::network)?;
    decode(resp).await
}

pub async fn hide_continue_title(token: &str, kind: MediaKind, id: i64) -> Result<(), Failure> {
    send(
        "DELETE",
        &format!("/api/continue/{}/{id}", kind.as_str()),
        token,
        None::<&()>,
    )
    .await
}

pub async fn home(token: &str) -> Result<HomeFeed, Failure> {
    get("/api/catalog/home?separate_preloaded=true", token).await
}

pub async fn home_preloaded(token: &str) -> Result<Option<CatalogRow>, Failure> {
    match shelf_page(token, "preloaded", 1).await {
        Ok(page) if !page.items.is_empty() => Ok(Some(CatalogRow {
            id: page.id,
            title: page.title,
            subtitle: page.subtitle,
            categories: vec!["for_you".into(), "preloaded".into()],
            loaded: true,
            has_more: page.has_more,
            page: page.page,
            items: page.items,
        })),
        Ok(_) => Ok(None),
        Err(err) if err.code == "not_found" => Ok(None),
        Err(err) => Err(err),
    }
}

pub async fn home_shelves(token: &str, ids: &[String]) -> Result<Vec<CatalogRow>, Failure> {
    let joined = ids.join(",");
    let encoded = urlencoding::encode(&joined);
    get(&format!("/api/catalog/home/shelves?ids={encoded}"), token).await
}

pub async fn shelf_page(token: &str, id: &str, page: u32) -> Result<ShelfPage, Failure> {
    let encoded = urlencoding::encode(id);
    get(&format!("/api/catalog/shelf/{encoded}?page={page}"), token).await
}

pub async fn search(token: &str, q: &str) -> Result<SearchResults, Failure> {
    let q = urlencoding::encode(q);
    get(&format!("/api/catalog/search?q={q}"), token).await
}

pub async fn details(token: &str, kind: MediaKind, id: i64) -> Result<TitleDetails, Failure> {
    get(&format!("/api/catalog/{}/{id}", kind.as_str()), token).await
}

/// Cast, recommendations and similar titles; loaded apart so the page shows at once.
pub async fn extras(token: &str, kind: MediaKind, id: i64) -> Result<TitleExtras, Failure> {
    get(&format!("/api/catalog/{}/{id}/extras", kind.as_str()), token).await
}

/// An actor and their films and series.
pub async fn person(token: &str, id: i64) -> Result<PersonDetails, Failure> {
    get(&format!("/api/person/{id}"), token).await
}

pub async fn season(token: &str, id: i64, number: i32) -> Result<Season, Failure> {
    get(&format!("/api/catalog/tv/{id}/season/{number}"), token).await
}

pub async fn title_progress(token: &str, kind: MediaKind, id: i64) -> Result<Vec<Progress>, Failure> {
    get(&format!("/api/progress/{}/{id}", kind.as_str()), token).await
}

pub async fn release_choices(token: &str, kind: MediaKind, id: i64) -> Result<Vec<ReleaseChoice>, Failure> {
    get(&format!("/api/release-choice/{}/{id}", kind.as_str()), token).await
}

/// Remembers the release picked for a film or a season.
pub async fn save_release_choice(token: &str, choice: &ReleaseChoiceUpdate) -> Result<ReleaseChoice, Failure> {
    let req = request(reqwest::Method::PUT, "/api/release-choice", Some(token)).json(choice);
    decode(req.send().await.map_err(Failure::network)?).await
}

pub async fn save_release_and_quality(
    token: &str,
    choice: &ReleaseChoiceUpdate,
    is_mobile: bool,
) -> Result<ReleaseChoice, Failure> {
    send(
        "PUT",
        &format!("/api/release-choice?is_mobile={is_mobile}"),
        token,
        Some(choice),
    )
    .await
}

/// PUT/POST/DELETE with an optional JSON body; the response body is decoded.
async fn send<T: DeserializeOwned>(
    method: &str,
    path: &str,
    token: &str,
    body: Option<&impl serde::Serialize>,
) -> Result<T, Failure> {
    send_timeout(method, path, token, body, None).await
}

async fn send_timeout<T: DeserializeOwned>(
    method: &str,
    path: &str,
    token: &str,
    body: Option<&impl serde::Serialize>,
    timeout_secs: Option<u64>,
) -> Result<T, Failure> {
    let method = match method {
        "PUT" => reqwest::Method::PUT,
        "POST" => reqwest::Method::POST,
        _ => reqwest::Method::DELETE,
    };
    let mut builder = request(method, path, Some(token));
    if let Some(secs) = timeout_secs {
        builder = with_timeout(builder, secs);
    }
    let req = match body {
        Some(b) => builder.json(b),
        None => builder,
    };
    let resp = req.send().await.map_err(Failure::network)?;
    if resp.status().as_u16() == 204 {
        note_web_asset_header(&resp);
        // No body: decode `null` into `()` (or any type that accepts it).
        return serde_json::from_str("null").map_err(Failure::network);
    }
    decode(resp).await
}

pub async fn title_state(token: &str, kind: MediaKind, id: i64) -> Result<TitleState, Failure> {
    get(&format!("/api/title/{}/{id}/state", kind.as_str()), token).await
}

pub async fn set_status(
    token: &str,
    kind: MediaKind,
    id: i64,
    status: Option<TitleStatus>,
) -> Result<TitleState, Failure> {
    let path = format!("/api/title/{}/{id}/status", kind.as_str());
    send("PUT", &path, token, Some(&StatusUpdate { status })).await
}

pub async fn set_rating(token: &str, kind: MediaKind, id: i64, rating: Option<i16>) -> Result<TitleState, Failure> {
    let path = format!("/api/title/{}/{id}/rating", kind.as_str());
    send("PUT", &path, token, Some(&RatingUpdate { rating })).await
}

pub async fn set_season_rating(
    token: &str,
    tmdb_id: i64,
    season: i32,
    rating: Option<i16>,
) -> Result<TitleState, Failure> {
    let path = format!("/api/title/tv/{tmdb_id}/season/{season}/rating");
    send("PUT", &path, token, Some(&SeasonRatingUpdate { rating })).await
}

pub async fn set_episode_rating(
    token: &str,
    tmdb_id: i64,
    season: i32,
    episode: i32,
    rating: Option<i16>,
) -> Result<TitleState, Failure> {
    let path = format!("/api/title/tv/{tmdb_id}/season/{season}/episode/{episode}/rating");
    send("PUT", &path, token, Some(&EpisodeRatingUpdate { rating })).await
}

pub async fn mark(token: &str, m: &MarkWatched) -> Result<(), Failure> {
    send("POST", "/api/marks", token, Some(m)).await
}

pub async fn my(token: &str) -> Result<Vec<TitleState>, Failure> {
    get("/api/my", token).await
}

pub async fn calendar(token: &str) -> Result<Vec<CalendarEntry>, Failure> {
    get("/api/calendar", token).await
}

pub async fn users(token: &str) -> Result<Vec<UserPublicProfile>, Failure> {
    get("/api/users", token).await
}

pub async fn user_titles(token: &str, user_id: i64) -> Result<UserSocialLibrary, Failure> {
    get(&format!("/api/users/{user_id}/titles"), token).await
}

pub async fn history(token: &str) -> Result<Vec<HistoryEntry>, Failure> {
    get("/api/history?limit=100", token).await
}

pub async fn prefs(token: &str) -> Result<UserPrefs, Failure> {
    get("/api/prefs", token).await
}

pub async fn save_prefs(token: &str, p: &UserPrefs) -> Result<UserPrefs, Failure> {
    send("PUT", "/api/prefs", token, Some(p)).await
}

pub async fn playback_diagnostics(token: &str) -> Result<Vec<kino_core::PlaybackDiagnostics>, Failure> {
    get("/api/admin/playback", token).await
}

pub async fn admin_search_sources(token: &str) -> Result<Option<SearchSourcesSettings>, Failure> {
    match get::<SearchSourcesSettings>("/api/admin/search-sources", token).await {
        Ok(s) => Ok(Some(s)),
        Err(e) if e.code == "admin_only" => Ok(None),
        Err(e) => Err(e),
    }
}

pub async fn save_admin_search_sources(token: &str, jackett_parallel: bool) -> Result<SearchSourcesSettings, Failure> {
    send(
        "PUT",
        "/api/admin/search-sources",
        token,
        Some(&SearchSourcesUpdate { jackett_parallel }),
    )
    .await
}

pub async fn preloads(token: &str) -> Result<Vec<PreloadItem>, Failure> {
    get("/api/preload", token).await
}

pub async fn add_preload(token: &str, r: &PreloadRequest) -> Result<PreloadItem, Failure> {
    send("POST", "/api/preload", token, Some(r)).await
}

pub async fn delete_preload(token: &str, id: i64) -> Result<(), Failure> {
    send("DELETE", &format!("/api/preload/{id}"), token, None::<&()>).await
}

pub async fn delete_preload_episode(token: &str, id: i64, season: i32, episode: i32) -> Result<(), Failure> {
    send(
        "DELETE",
        &format!("/api/preload/{id}/episode/{season}/{episode}"),
        token,
        None::<&()>,
    )
    .await
}

pub async fn releases(token: &str, kind: MediaKind, id: i64, season: i32) -> Result<ReleaseList, Failure> {
    get(&format!("/api/releases/{}/{id}?season={season}", kind.as_str()), token).await
}

pub async fn resolve_release(
    token: &str,
    kind: MediaKind,
    id: i64,
    req: &ResolveReleaseRequest,
) -> Result<ResolveReleaseResponse, Failure> {
    let path = format!("/api/releases/{}/{id}/resolve", kind.as_str());
    send_timeout("POST", &path, token, Some(req), Some(60)).await
}

pub async fn play(token: &str, r: &PlayRequest) -> Result<PlayInfo, Failure> {
    let mut info: PlayInfo = send("POST", "/api/play", token, Some(r)).await?;
    // The server answers with a path; the player needs a full address in the apps.
    info.stream = platform::abs(&info.stream);
    Ok(info)
}

/// Retries `ffprobe` for an active stream whose metadata was unavailable at start.
pub async fn play_probe(token: &str, r: &PlayProbeRequest) -> Result<PlayProbe, Failure> {
    let mut probe: PlayProbe = send("POST", "/api/play/probe", token, Some(r)).await?;
    if let Some(s) = &mut probe.stream {
        *s = platform::abs(s);
    }
    Ok(probe)
}

/// How far connecting to a release has got.
pub async fn play_progress(token: &str, release: &str) -> Result<StreamProgress, Failure> {
    get(&format!("/api/play/progress/{release}"), token).await
}

/// Fetches intro / recap / credits timestamps (DB cache + IntroDB / AniSkip).
pub async fn segments(
    token: &str,
    kind: MediaKind,
    tmdb_id: i64,
    season: i32,
    episode: i32,
    release: &str,
    duration: Option<f64>,
) -> Result<Vec<MediaSegment>, Failure> {
    let mut path = format!(
        "/api/segments/{}/{tmdb_id}?season={season}&episode={episode}&release={release}",
        kind.as_str()
    );
    if let Some(d) = duration.filter(|d| d.is_finite() && *d > 0.0) {
        path.push_str(&format!("&duration={d:.1}"));
    }
    get(&path, token).await
}

#[cfg(not(target_arch = "wasm32"))]
fn pending_progress_file_path() -> std::path::PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        return std::path::PathBuf::from(local)
            .join("Orel Kino")
            .join("pending_progress.json");
    }
    std::env::temp_dir().join("orel_kino_pending_progress.json")
}

static PENDING_MEM: LazyLock<std::sync::Mutex<Vec<ProgressUpdate>>> =
    LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

fn same_progress_slot(a: &ProgressUpdate, b: &ProgressUpdate) -> bool {
    a.kind == b.kind && a.tmdb_id == b.tmdb_id && a.season == b.season && a.episode == b.episode
}

fn persist_pending_snapshot(list: &[ProgressUpdate]) {
    if list.is_empty() {
        platform::storage_remove(PENDING_PROGRESS_KEY);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = std::fs::remove_file(pending_progress_file_path());
        }
        return;
    }
    if let Ok(json) = serde_json::to_string(list) {
        platform::storage_set(PENDING_PROGRESS_KEY, &json);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let path = pending_progress_file_path();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(path, json);
        }
    }
}

/// Synchronously records a progress update locally so even an abrupt app close,
/// phone background kill, or dropped connection never loses the viewer's timestamp.
pub fn queue_pending_progress(u: &ProgressUpdate) {
    if !u.position_sec.is_finite() || u.position_sec < 0.0 || !u.duration_sec.is_finite() || u.duration_sec <= 0.0 {
        return;
    }
    let snapshot = if let Ok(mut list) = PENDING_MEM.lock() {
        if let Some(existing) = list.iter_mut().find(|item| same_progress_slot(item, u)) {
            let add_watched = u.watched_sec.unwrap_or(0.0);
            let prev_watched = existing.watched_sec.unwrap_or(0.0);
            *existing = u.clone();
            let combined = prev_watched.max(add_watched);
            existing.watched_sec = (combined > 0.0).then_some(combined);
        } else {
            if list.len() >= 24 {
                list.remove(0);
            }
            list.push(u.clone());
        }
        list.clone()
    } else {
        return;
    };
    persist_pending_snapshot(&snapshot);
}

fn clear_pending_slot(u: &ProgressUpdate) {
    let snapshot = if let Ok(mut list) = PENDING_MEM.lock() {
        let before = list.len();
        list.retain(|item| !same_progress_slot(item, u));
        if list.len() == before {
            return;
        }
        list.clone()
    } else {
        return;
    };
    persist_pending_snapshot(&snapshot);
}

/// Fires a browser `keepalive: true` request (on WebAssembly) or detached background save (on native)
/// alongside synchronous local storage persistence for minimize / tab close / window close events.
pub fn save_progress_urgent(token: &str, u: &ProgressUpdate) {
    queue_pending_progress(u);
    #[cfg(target_arch = "wasm32")]
    {
        if let (Ok(url), Ok(tok), Ok(body)) = (
            serde_json::to_string(&platform::abs("/api/progress")),
            serde_json::to_string(&format!("Bearer {token}")),
            serde_json::to_string(u),
        ) {
            if let Ok(body_str) = serde_json::to_string(&body) {
                let js = format!(
                    "try {{ fetch({url}, {{ method: 'PUT', headers: {{ 'Content-Type': 'application/json', 'Authorization': {tok} }}, body: {body_str}, keepalive: true }}).catch(function(){{}}); }} catch(e) {{}}"
                );
                let _ = dioxus::document::eval(&js);
            }
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let token = token.to_owned();
        let u = u.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = save_progress(&token, &u).await;
            });
        }
    }
}

/// Flushes any unsent progress updates from previous sessions or offline periods.
pub async fn flush_pending_progress(token: &str) {
    let mut merged: Vec<ProgressUpdate> = Vec::new();
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(raw) = std::fs::read_to_string(pending_progress_file_path()) {
            if let Ok(items) = serde_json::from_str::<Vec<ProgressUpdate>>(&raw) {
                merged.extend(items);
            }
        }
    }
    if let Some(raw) = platform::storage_get(PENDING_PROGRESS_KEY).await {
        if let Ok(items) = serde_json::from_str::<Vec<ProgressUpdate>>(&raw) {
            for item in items {
                if let Some(ex) = merged.iter_mut().find(|m| same_progress_slot(m, &item)) {
                    *ex = item;
                } else {
                    merged.push(item);
                }
            }
        }
    }
    if let Ok(mem) = PENDING_MEM.lock() {
        for item in mem.iter() {
            if let Some(ex) = merged.iter_mut().find(|m| same_progress_slot(m, item)) {
                *ex = item.clone();
            } else {
                merged.push(item.clone());
            }
        }
    }
    if merged.is_empty() {
        return;
    }
    let mut remaining = Vec::new();
    for item in merged {
        match send_timeout::<Progress>("PUT", "/api/progress", token, Some(&item), Some(6)).await {
            Ok(_) => {}
            Err(f) if f.code == "network" => remaining.push(item),
            Err(_) => {}
        }
    }
    if let Ok(mut mem) = PENDING_MEM.lock() {
        *mem = remaining.clone();
    }
    persist_pending_snapshot(&remaining);
}

pub async fn save_progress(token: &str, u: &ProgressUpdate) -> Result<Progress, Failure> {
    queue_pending_progress(u);
    let res: Result<Progress, Failure> = send("PUT", "/api/progress", token, Some(u)).await;
    if res.is_ok() {
        clear_pending_slot(u);
    }
    res
}

pub async fn set_tracks(token: &str, kind: MediaKind, id: i64, t: &TracksUpdate) -> Result<TitleState, Failure> {
    let path = format!("/api/title/{}/{id}/tracks", kind.as_str());
    send("PUT", &path, token, Some(t)).await
}

pub async fn set_scale(
    token: &str,
    kind: MediaKind,
    id: i64,
    video_scale: Option<VideoScale>,
) -> Result<TitleState, Failure> {
    let path = format!("/api/title/{}/{id}/scale", kind.as_str());
    send("PUT", &path, token, Some(&kino_core::ScaleUpdate { video_scale })).await
}

pub async fn sync_join(token: &str, req: &SyncJoinRequest) -> Result<SyncJoinResponse, Failure> {
    send_timeout("POST", "/api/sync/join", token, Some(req), Some(15)).await
}

pub async fn watch_parties(token: &str) -> Result<Vec<kino_core::WatchParty>, Failure> {
    get("/api/sync/parties", token).await
}

pub async fn join_watch_party(token: &str, req: &kino_core::WatchPartyJoin) -> Result<SyncJoinResponse, Failure> {
    send_timeout("POST", "/api/sync/parties/join", token, Some(req), Some(15)).await
}

pub async fn sync_leave(token: &str, req: &SyncLeaveRequest) -> Result<(), Failure> {
    send_timeout("POST", "/api/sync/leave", token, Some(req), Some(5)).await
}

#[cfg(test)]
mod tests {
    use super::extract_release_web_asset;

    #[test]
    fn parses_release_web_asset_tag() {
        assert_eq!(
            extract_release_web_asset("/./assets/kino-app-dxheea1653c226931e5.js"),
            Some("kino-app-dxheea1653c226931e5.js")
        );
        assert_eq!(extract_release_web_asset("/assets/kino-app.js"), None);
    }
}
