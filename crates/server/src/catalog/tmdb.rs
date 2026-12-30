//! TMDB client (<https://developer.themoviedb.org/reference>), with a small
//! in-memory cache so repeated page views don't hit the API.
//!
//! Requests honour `HTTPS_PROXY`, which helps where TMDB is blocked.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime},
};

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use futures_util::{future::join_all, StreamExt};
use kino_core::{
    CastMember, CatalogRow, Episode, HomeFeed, MediaKind, NextEpisodeInfo, PersonDetails, SearchResults, Season,
    SeasonSummary, ShelfPage, TitleDetails, TitleExtras, TitleSummary,
};
use rand::Rng;
use serde::{de::DeserializeOwned, Deserialize};

use super::{
    anchor_word_query, matches_normalized_query, normalize_search_text,
    personalize::{
        because_shelf_page, because_shelf_row, categories_for, deferred_stub, filter_excluded, parse_because_id,
        rank_shelves, ShelfMeta, UserTaste, INITIAL_HOME_ROWS,
    },
    split_query_year, year_of, yo_query_variants, Catalog, CatalogError, RandomMovieFilter, RandomMoviePick,
    POPULAR_MOVIES_SHELF,
};

const API: &str = "https://api.themoviedb.org/3";
const IMAGES: &str = "https://image.tmdb.org/t/p";
const CACHE_TTL: Duration = Duration::from_secs(6 * 3600);
/// Hard bounds on the in-memory JSON cache (stores compact UTF-8 bytes, not Value ASTs).
const CACHE_MAX: usize = 1000;
const CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
const MAX_SHELF_PAGE: u32 = 20;
const ALLOWED_SIZES: [&str; 5] = ["w185", "w300", "w342", "w780", "w1280"];
/// Maximum poster/backdrop size accepted from TMDB to prevent OOM on malformed/chunked responses.
const MAX_IMAGE_BYTES: usize = 10 * 1024 * 1024;

/// A network error without the request URL, which carries the API key.
fn net_error(e: reqwest::Error) -> CatalogError {
    let mut causes = String::new();
    let mut source = std::error::Error::source(&e);
    while let Some(s) = source {
        causes.push_str(": ");
        causes.push_str(&s.to_string());
        source = s.source();
    }
    CatalogError::Upstream(format!("{}{causes}", e.without_url()))
}

type InflightMap = Mutex<HashMap<String, Arc<tokio::sync::Notify>>>;

struct InflightGuard<'a> {
    map: &'a InflightMap,
    key: String,
    notify: Arc<tokio::sync::Notify>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        self.notify.notify_waiters();
    }
}

enum InflightSlot<'a> {
    Leader(InflightGuard<'a>),
    Wait(tokio::sync::futures::OwnedNotified),
}

fn acquire_inflight<'a>(map: &'a InflightMap, key: String) -> InflightSlot<'a> {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = guard.get(&key) {
        InflightSlot::Wait(Arc::clone(n).notified_owned())
    } else {
        let n = Arc::new(tokio::sync::Notify::new());
        guard.insert(key.clone(), Arc::clone(&n));
        InflightSlot::Leader(InflightGuard { map, key, notify: n })
    }
}

struct CacheEntry {
    inserted_at: Instant,
    last_used: u64,
    bytes: Arc<Vec<u8>>,
}

#[derive(Default)]
struct JsonCache {
    entries: HashMap<String, CacheEntry>,
    total_bytes: usize,
    tick: u64,
}

impl JsonCache {
    fn get(&mut self, key: &str, ttl: Duration) -> Option<Arc<Vec<u8>>> {
        let expired = self.entries.get(key).is_some_and(|e| e.inserted_at.elapsed() >= ttl);
        if expired {
            if let Some(old) = self.entries.remove(key) {
                self.total_bytes = self.total_bytes.saturating_sub(key.len() + old.bytes.len());
            }
            return None;
        }
        let entry = self.entries.get_mut(key)?;
        self.tick = self.tick.wrapping_add(1);
        entry.last_used = self.tick;
        Some(Arc::clone(&entry.bytes))
    }

    fn insert(&mut self, key: String, bytes: Arc<Vec<u8>>, ttl: Duration, max_entries: usize, max_bytes: usize) {
        let cost = key.len() + bytes.len();
        if cost > max_bytes || max_entries == 0 {
            return;
        }
        if let Some(old) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(key.len() + old.bytes.len());
        }
        if self.entries.len() >= max_entries || self.total_bytes + cost > max_bytes {
            let mut dropped = 0usize;
            self.entries.retain(|k, e| {
                let keep = e.inserted_at.elapsed() < ttl;
                if !keep {
                    dropped = dropped.saturating_add(k.len() + e.bytes.len());
                }
                keep
            });
            self.total_bytes = self.total_bytes.saturating_sub(dropped);
        }
        while self.entries.len() >= max_entries || self.total_bytes + cost > max_bytes {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(old) = self.entries.remove(&victim) {
                self.total_bytes = self.total_bytes.saturating_sub(victim.len() + old.bytes.len());
            }
        }
        self.tick = self.tick.wrapping_add(1);
        self.total_bytes = self.total_bytes.saturating_add(cost);
        self.entries.insert(
            key,
            CacheEntry {
                inserted_at: Instant::now(),
                last_used: self.tick,
                bytes,
            },
        );
    }
}

struct ImageDiskCache {
    dir: PathBuf,
    max_bytes: u64,
    writes: AtomicU64,
    pruning: Arc<AtomicBool>,
    warned: AtomicBool,
}

impl ImageDiskCache {
    fn new(dir: PathBuf, max_bytes: u64) -> Self {
        Self {
            dir,
            max_bytes,
            writes: AtomicU64::new(0),
            pruning: Arc::new(AtomicBool::new(false)),
            warned: AtomicBool::new(false),
        }
    }

    async fn read(&self, size: &str, file: &str) -> Option<Vec<u8>> {
        let path = self.dir.join(size).join(file);
        tokio::fs::read(path).await.ok().filter(|b| !b.is_empty())
    }

    async fn write(&self, size: &str, file: &str, data: &[u8]) {
        let sub = self.dir.join(size);
        if let Err(e) = tokio::fs::create_dir_all(&sub).await {
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(dir = %self.dir.display(), error = %e, "image disk cache is not writable");
            }
            return;
        }
        let seq = self.writes.fetch_add(1, Ordering::Relaxed);
        let tmp = sub.join(format!(".tmp-{}-{seq}", std::process::id()));
        let dst = sub.join(file);
        if let Err(e) = tokio::fs::write(&tmp, data).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(dir = %self.dir.display(), error = %e, "writing to image disk cache failed");
            }
            return;
        }
        if let Err(e) = tokio::fs::rename(&tmp, &dst).await {
            let _ = tokio::fs::remove_file(&tmp).await;
            if !self.warned.swap(true, Ordering::Relaxed) {
                tracing::warn!(dir = %self.dir.display(), error = %e, "committing image disk cache file failed");
            }
            return;
        }
        if seq.is_multiple_of(64) && !self.pruning.swap(true, Ordering::AcqRel) {
            let dir = self.dir.clone();
            let max_bytes = self.max_bytes;
            let flag = Arc::clone(&self.pruning);
            tokio::spawn(async move {
                prune_image_dir(dir, max_bytes).await;
                flag.store(false, Ordering::Release);
            });
        }
    }
}

async fn prune_image_dir(dir: PathBuf, max_bytes: u64) {
    let mut files: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
    let mut total = 0u64;
    let Ok(mut sizes) = tokio::fs::read_dir(&dir).await else {
        return;
    };
    while let Ok(Some(sub)) = sizes.next_entry().await {
        let Ok(mut entries) = tokio::fs::read_dir(sub.path()).await else {
            continue;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            if let Ok(meta) = entry.metadata().await {
                if meta.is_file() {
                    let len = meta.len();
                    let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                    total = total.saturating_add(len);
                    files.push((path, len, mtime));
                }
            }
        }
    }
    if total <= max_bytes {
        return;
    }
    let target = (max_bytes.saturating_mul(85)) / 100;
    files.sort_by_key(|(_, _, mtime)| *mtime);
    for (path, len, _) in files {
        if total <= target {
            break;
        }
        if tokio::fs::remove_file(&path).await.is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

pub struct TmdbCatalog {
    http: reqwest::Client,
    /// v3 API key or v4 read access token (starts with `eyJ`).
    key: String,
    language: String,
    cache: Mutex<JsonCache>,
    inflight: InflightMap,
    image_cache: Option<Arc<ImageDiskCache>>,
    image_inflight: InflightMap,
}

impl TmdbCatalog {
    /// `proxy`, when given, carries all TMDB traffic (API and images).
    pub fn new(key: String, language: String, proxy: Option<&str>) -> anyhow::Result<Self> {
        let http = crate::config::http_client(proxy, Duration::from_secs(15))?;
        Ok(Self {
            http,
            key,
            language,
            cache: Mutex::default(),
            inflight: Mutex::default(),
            image_cache: None,
            image_inflight: Mutex::default(),
        })
    }

    pub fn with_image_cache(mut self, dir: PathBuf, max_bytes: u64) -> Self {
        self.image_cache = Some(Arc::new(ImageDiskCache::new(dir, max_bytes)));
        self
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, query: &[(&str, &str)]) -> Result<T, CatalogError> {
        let mut params: Vec<(&str, &str)> = vec![("language", self.language.as_str())];
        params.extend_from_slice(query);
        let cache_key = format!("{path}?{params:?}");

        for attempt in 0..2 {
            let hit = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&cache_key, CACHE_TTL);
            if let Some(raw) = hit {
                return serde_json::from_slice(&raw).map_err(|e| CatalogError::Upstream(e.to_string()));
            }

            match acquire_inflight(&self.inflight, cache_key.clone()) {
                InflightSlot::Leader(_guard) => {
                    return self.fetch_and_cache(path, &params, cache_key).await;
                }
                InflightSlot::Wait(notified) => {
                    notified.await;
                    if attempt == 1 {
                        let hit = self
                            .cache
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .get(&cache_key, CACHE_TTL);
                        if let Some(raw) = hit {
                            return serde_json::from_slice(&raw).map_err(|e| CatalogError::Upstream(e.to_string()));
                        }
                    }
                }
            }
        }
        self.fetch_and_cache(path, &params, cache_key).await
    }

    async fn fetch_and_cache<T: DeserializeOwned>(
        &self,
        path: &str,
        params: &[(&str, &str)],
        cache_key: String,
    ) -> Result<T, CatalogError> {
        let mut req = self.http.get(format!("{API}{path}")).query(params);
        req = if self.key.starts_with("eyJ") {
            req.bearer_auth(&self.key)
        } else {
            req.query(&[("api_key", &self.key)])
        };
        let resp = req.send().await.map_err(net_error)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(CatalogError::NotFound);
        }
        if !resp.status().is_success() {
            return Err(CatalogError::Upstream(format!("TMDB answered {}", resp.status())));
        }
        if resp.content_length().is_some_and(|n| n > MAX_JSON_BYTES as u64) {
            return Err(CatalogError::Upstream("TMDB response exceeded size limit".into()));
        }
        let mut raw = Vec::with_capacity(resp.content_length().unwrap_or(0).min(64 * 1024) as usize);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(net_error)?;
            if raw.len().saturating_add(chunk.len()) > MAX_JSON_BYTES {
                return Err(CatalogError::Upstream("TMDB response exceeded size limit".into()));
            }
            raw.extend_from_slice(&chunk);
        }
        let parsed: T = serde_json::from_slice(&raw).map_err(|e| CatalogError::Upstream(e.to_string()))?;
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).insert(
            cache_key,
            Arc::new(raw),
            CACHE_TTL,
            CACHE_MAX,
            CACHE_MAX_BYTES,
        );
        Ok(parsed)
    }

    async fn fetch_shelf_raw(&self, spec: &TmdbShelf, page: u32) -> Result<(Vec<TitleSummary>, bool), CatalogError> {
        let page_num = page.clamp(1, MAX_SHELF_PAGE);
        let page_str = page_num.to_string();
        let mut owned: Vec<(&str, String)> = Vec::new();
        owned.push(("page", page_str));
        if let Some(days) = spec.recent_days {
            let today = Utc::now().date_naive();
            let since = today - ChronoDuration::days(days);
            let date_field = match spec.meta.kind {
                Some(MediaKind::Tv) => ("first_air_date.gte", "first_air_date.lte"),
                _ => ("primary_release_date.gte", "primary_release_date.lte"),
            };
            owned.push((date_field.0, since.format("%Y-%m-%d").to_string()));
            owned.push((date_field.1, today.format("%Y-%m-%d").to_string()));
        }
        let mut query: Vec<(&str, &str)> = spec.query.to_vec();
        for (k, v) in &owned {
            query.push((k, v.as_str()));
        }
        let res: DiscoverPage = self.get(spec.path, &query).await?;
        let items = res
            .results
            .into_iter()
            .filter_map(|r| r.into_summary(spec.meta.kind))
            .filter(|t| t.poster_path.is_some())
            .collect();
        let total = res.total_pages.clamp(1, MAX_SHELF_PAGE);
        Ok((items, page_num < total))
    }

    async fn fetch_shelf_filtered(
        &self,
        spec: &TmdbShelf,
        page: u32,
        taste: &UserTaste,
    ) -> Result<(Vec<TitleSummary>, u32, bool), CatalogError> {
        if spec.meta.id == POPULAR_MOVIES_SHELF {
            if let Some(movies) = &taste.popular_movies {
                return Ok(crate::popular_movies::page(
                    movies,
                    &taste.excluded,
                    page.clamp(1, MAX_SHELF_PAGE),
                ));
            }
        }
        let mut page_num = page.clamp(1, MAX_SHELF_PAGE);
        let (raw, mut has_more) = self.fetch_shelf_raw(spec, page_num).await?;
        let mut items = filter_excluded(raw, &taste.excluded);
        // If exclusions trimmed page 1 aggressively, top up once from page 2.
        if page == 1 && items.len() < 8 && has_more {
            if let Ok((more, next_has_more)) = self.fetch_shelf_raw(spec, 2).await {
                merge_unique(&mut items, filter_excluded(more, &taste.excluded));
                page_num = 2;
                has_more = next_has_more;
            }
        }
        Ok((items, page_num, has_more))
    }

    async fn search_page(&self, query: &str) -> Result<Vec<TitleSummary>, CatalogError> {
        let page: Page = self
            .get("/search/multi", &[("query", query), ("include_adult", "false")])
            .await?;
        Ok(page.results.into_iter().filter_map(|r| r.into_summary(None)).collect())
    }

    async fn search_typed_with_year(&self, query: &str, year: i32) -> Vec<TitleSummary> {
        let y = year.to_string();
        let movie_params = [("query", query), ("year", y.as_str()), ("include_adult", "false")];
        let tv_params = [
            ("query", query),
            ("first_air_date_year", y.as_str()),
            ("include_adult", "false"),
        ];
        let (movies, tv) = tokio::join!(
            self.get::<Page>("/search/movie", &movie_params),
            self.get::<Page>("/search/tv", &tv_params),
        );
        let mut out = Vec::new();
        if let Ok(p) = movies {
            merge_unique(
                &mut out,
                p.results
                    .into_iter()
                    .filter_map(|r| r.into_summary(Some(MediaKind::Movie)))
                    .collect(),
            );
        }
        if let Ok(p) = tv {
            merge_unique(
                &mut out,
                p.results
                    .into_iter()
                    .filter_map(|r| r.into_summary(Some(MediaKind::Tv)))
                    .collect(),
            );
        }
        out
    }

    async fn search_with_yo_fallback(&self, trimmed: &str, norm_q: &str, items: &mut Vec<TitleSummary>) {
        let has_match = |list: &[TitleSummary]| {
            list.iter()
                .any(|i| matches_normalized_query(&i.title, i.original_title.as_deref(), norm_q))
        };
        let variants = yo_query_variants(trimmed);
        if !variants.is_empty() {
            let pages = join_all(variants.iter().map(|v| self.search_page(v))).await;
            for page in pages.into_iter().flatten() {
                merge_unique(items, page);
            }
        }
        if !has_match(items) {
            if let Some(anchor) = anchor_word_query(trimmed) {
                if let Ok(page) = self.search_page(&anchor).await {
                    let filtered: Vec<_> = page
                        .into_iter()
                        .filter(|i| matches_normalized_query(&i.title, i.original_title.as_deref(), norm_q))
                        .collect();
                    merge_unique(items, filtered);
                }
            }
        }
        prioritize_normalized_matches(items, norm_q);
    }

    async fn search_by_year(&self, title_q: &str, year: i32) -> Vec<TitleSummary> {
        let mut year_hits = self.search_typed_with_year(title_q, year).await;
        if year_hits.is_empty() {
            let variants = yo_query_variants(title_q);
            if !variants.is_empty() {
                let pages = join_all(variants.iter().map(|v| self.search_typed_with_year(v, year))).await;
                for page in pages {
                    merge_unique(&mut year_hits, page);
                }
            }
        }
        if year_hits.is_empty() {
            if let Ok(page) = self.search_page(title_q).await {
                let near: Vec<_> = page
                    .into_iter()
                    .filter(|i| i.year.is_some_and(|y| (y - year).abs() <= 1))
                    .collect();
                merge_unique(&mut year_hits, near);
            }
        }
        prioritize_normalized_matches(&mut year_hits, &normalize_search_text(title_q));
        year_hits
    }

    async fn discover_movie_page(
        &self,
        genre_id: Option<i32>,
        runtime: Option<(i32, i32)>,
        min_rating: Option<f32>,
        page: u32,
    ) -> Result<(Vec<TitleSummary>, u32), CatalogError> {
        let mut params = vec![
            ("include_adult", "false".to_owned()),
            ("include_video", "false".to_owned()),
            ("sort_by", "popularity.desc".to_owned()),
            ("vote_count.gte", "50".to_owned()),
            ("page", page.to_string()),
        ];
        if let Some(g) = genre_id {
            params.push(("with_genres", g.to_string()));
        }
        if let Some((lo, hi)) = runtime {
            params.push(("with_runtime.gte", lo.to_string()));
            params.push(("with_runtime.lte", hi.to_string()));
        }
        if let Some(r) = min_rating {
            params.push(("vote_average.gte", format!("{r:.1}")));
        }
        let refs: Vec<(&str, &str)> = params.iter().map(|(k, v)| (*k, v.as_str())).collect();
        let page: DiscoverPage = self.get("/discover/movie", &refs).await?;
        let items = page
            .results
            .into_iter()
            .filter_map(|r| r.into_summary(Some(MediaKind::Movie)))
            .collect();
        Ok((items, page.total_pages))
    }
}

fn merge_unique(dst: &mut Vec<TitleSummary>, src: Vec<TitleSummary>) {
    for item in src {
        if !dst
            .iter()
            .any(|existing| existing.kind == item.kind && existing.tmdb_id == item.tmdb_id)
        {
            dst.push(item);
        }
    }
}

fn prioritize_normalized_matches(items: &mut [TitleSummary], norm_query: &str) {
    items.sort_by_key(|item| !matches_normalized_query(&item.title, item.original_title.as_deref(), norm_query));
}

#[derive(Deserialize)]
struct Page {
    results: Vec<ListItem>,
}

#[derive(Deserialize)]
struct DiscoverPage {
    results: Vec<ListItem>,
    #[serde(default)]
    total_pages: u32,
}

/// A movie or TV result; TMDB uses different field names for each.
#[derive(Deserialize)]
pub(crate) struct ListItem {
    id: i64,
    media_type: Option<String>,
    title: Option<String>,
    name: Option<String>,
    original_title: Option<String>,
    original_name: Option<String>,
    release_date: Option<String>,
    first_air_date: Option<String>,
    poster_path: Option<String>,
    backdrop_path: Option<String>,
    vote_average: Option<f32>,
    overview: Option<String>,
}

impl ListItem {
    /// `kind` is known for typed lists; mixed lists carry `media_type`.
    pub(crate) fn into_summary(self, kind: Option<MediaKind>) -> Option<TitleSummary> {
        let kind = kind.or_else(|| self.media_type.as_deref().and_then(MediaKind::parse))?;
        let title = self.title.or(self.name)?;
        let date = self.release_date.or(self.first_air_date);
        Some(TitleSummary {
            kind,
            tmdb_id: self.id,
            title,
            original_title: self.original_title.or(self.original_name),
            year: year_of(date.as_deref()),
            poster_path: self.poster_path,
            backdrop_path: self.backdrop_path,
            rating: self.vote_average.filter(|r| *r > 0.0),
            overview: self.overview.filter(|o| !o.is_empty()),
            user_rating: None,
            user_status: None,
            peers: Vec::new(),
            preloaded: false,
        })
    }
}

#[derive(Deserialize)]
struct Named {
    name: String,
}

#[derive(Deserialize)]
struct Details {
    #[serde(flatten)]
    item: ListItem,
    #[serde(default)]
    genres: Vec<Named>,
    runtime: Option<i32>,
    #[serde(default)]
    episode_run_time: Vec<i32>,
    tagline: Option<String>,
    imdb_id: Option<String>,
    status: Option<String>,
    #[serde(default)]
    seasons: Vec<RawSeason>,
    external_ids: Option<ExternalIds>,
    alternative_titles: Option<RawAlternativeTitles>,
    translations: Option<RawTranslations>,
    last_episode_to_air: Option<RawEpisodeRef>,
    next_episode_to_air: Option<RawEpisodeRef>,
    videos: Option<RawVideos>,
}

#[derive(Deserialize)]
struct RawVideos {
    #[serde(default)]
    results: Vec<RawVideo>,
}

#[derive(Deserialize)]
struct RawVideo {
    #[serde(default)]
    site: String,
    #[serde(rename = "type", default)]
    kind: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    iso_639_1: String,
    #[serde(default)]
    official: bool,
}

fn pick_youtube_trailer(videos: Option<RawVideos>) -> Option<String> {
    let items = videos?.results;
    let best = items
        .into_iter()
        .filter(|v| v.site.eq_ignore_ascii_case("YouTube"))
        .filter(|v| kino_core::is_valid_youtube_key(v.key.trim()))
        .filter_map(|v| {
            let kind_rank = match v.kind.as_str() {
                "Trailer" => 0u8,
                "Teaser" => 1u8,
                _ => return None,
            };
            let lang_rank = match v.iso_639_1.as_str() {
                "ru" => 0u8,
                "en" => 1u8,
                _ => 2u8,
            };
            let off_rank = u8::from(!v.official);
            Some(((kind_rank, lang_rank, off_rank), v.key.trim().to_owned()))
        })
        .min_by_key(|(rank, _)| *rank)?;
    Some(best.1)
}

#[derive(Deserialize)]
struct RawAlternativeTitles {
    /// Movies use `titles`.
    #[serde(default)]
    titles: Vec<RawAlternativeTitle>,
    /// TV series use `results`.
    #[serde(default)]
    results: Vec<RawAlternativeTitle>,
}

#[derive(Deserialize)]
struct RawAlternativeTitle {
    #[serde(default)]
    iso_3166_1: String,
    title: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
}

#[derive(Deserialize)]
struct RawTranslations {
    #[serde(default)]
    translations: Vec<RawTranslation>,
}

#[derive(Deserialize)]
struct RawTranslation {
    #[serde(default)]
    iso_3166_1: String,
    #[serde(default)]
    iso_639_1: String,
    data: Option<RawTranslationData>,
}

#[derive(Deserialize)]
struct RawTranslationData {
    title: Option<String>,
    name: Option<String>,
}

/// `credits`, `recommendations` and `similar` of a title, as `append_to_response` returns them.
#[derive(Deserialize)]
struct RawExtras {
    credits: Option<RawCredits>,
    recommendations: Option<Page>,
    similar: Option<Page>,
}

#[derive(Deserialize)]
struct RawCredits {
    #[serde(default)]
    cast: Vec<RawCast>,
}

#[derive(Deserialize)]
struct RawCast {
    id: i64,
    name: String,
    character: Option<String>,
    profile_path: Option<String>,
    #[serde(default)]
    order: i32,
}

/// How many actors and titles per row the page shows.
const MAX_CAST: usize = 20;
const MAX_TITLES: usize = 20;
const MAX_CREDITS: usize = 60;

#[derive(Deserialize)]
struct RawCollectionRef {
    id: i64,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
pub(crate) struct RawCollectionDetails {
    #[serde(default)]
    name: String,
    #[serde(default)]
    parts: Vec<ListItem>,
}

/// Converts a TMDB `/collection/{id}` response into chronologically ordered movie summaries.
pub(crate) fn collection_from(
    mut raw: RawCollectionDetails,
    fallback_name: String,
    own_id: i64,
) -> (Option<String>, Vec<TitleSummary>) {
    raw.parts.sort_by(|a, b| {
        let da = a.release_date.as_deref().filter(|d| !d.is_empty());
        let db = b.release_date.as_deref().filter(|d| !d.is_empty());
        match (da, db) {
            (Some(a_d), Some(b_d)) => a_d.cmp(b_d).then_with(|| a.id.cmp(&b.id)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.id.cmp(&b.id),
        }
    });
    let items: Vec<TitleSummary> = raw
        .parts
        .into_iter()
        .filter_map(|p| p.into_summary(Some(MediaKind::Movie)))
        .filter(|t| t.poster_path.is_some() && t.tmdb_id != own_id)
        .take(MAX_TITLES)
        .collect();
    let name = if !raw.name.trim().is_empty() {
        Some(raw.name.trim().to_owned())
    } else if !fallback_name.trim().is_empty() {
        Some(fallback_name.trim().to_owned())
    } else {
        None
    };
    (name, items)
}

pub(crate) fn extras_from(raw: serde_json::Value, kind: MediaKind, own_id: i64) -> Result<TitleExtras, CatalogError> {
    let r: RawExtras = serde_json::from_value(raw).map_err(|e| CatalogError::Upstream(e.to_string()))?;
    let mut cast = r.credits.map(|c| c.cast).unwrap_or_default();
    cast.sort_by_key(|c| c.order);
    let cast = cast
        .into_iter()
        .take(MAX_CAST)
        .map(|c| CastMember {
            id: c.id,
            name: c.name,
            character: c.character.filter(|c| !c.is_empty()),
            profile_path: c.profile_path,
        })
        .collect();
    // Only titles with a poster: a row of grey tiles is no use.
    let titles = |p: Option<Page>| -> Vec<TitleSummary> {
        p.map(|p| p.results)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| i.into_summary(Some(kind)))
            .filter(|t| t.poster_path.is_some() && t.tmdb_id != own_id)
            .collect()
    };
    let recommendations: Vec<_> = titles(r.recommendations).into_iter().take(MAX_TITLES).collect();
    let similar = titles(r.similar)
        .into_iter()
        .filter(|t| !recommendations.iter().any(|r| r.tmdb_id == t.tmdb_id))
        .take(MAX_TITLES)
        .collect();
    Ok(TitleExtras {
        cast,
        collection_name: None,
        collection: Vec::new(),
        recommendations,
        similar,
    })
}

#[derive(Deserialize)]
struct RawPerson {
    id: i64,
    name: String,
    biography: Option<String>,
    birthday: Option<String>,
    deathday: Option<String>,
    place_of_birth: Option<String>,
    profile_path: Option<String>,
    combined_credits: Option<RawCombined>,
}

#[derive(Deserialize)]
struct RawCombined {
    #[serde(default)]
    cast: Vec<RawCredit>,
}

#[derive(Deserialize)]
struct RawCredit {
    #[serde(flatten)]
    item: ListItem,
    #[serde(default)]
    popularity: f32,
    #[serde(default)]
    genre_ids: Vec<i32>,
}

/// TMDB genres of appearances as oneself (talk shows, news, award shows):
/// not what anyone looks for in a filmography.
const SELF_GENRES: [i32; 3] = [10767, 10763, 10764];

pub(crate) fn person_from(raw: serde_json::Value) -> Result<PersonDetails, CatalogError> {
    let r: RawPerson = serde_json::from_value(raw).map_err(|e| CatalogError::Upstream(e.to_string()))?;
    let mut cast = r.combined_credits.map(|c| c.cast).unwrap_or_default();
    cast.retain(|c| !c.genre_ids.iter().any(|g| SELF_GENRES.contains(g)));
    cast.sort_by(|a, b| b.popularity.total_cmp(&a.popularity));
    let mut credits: Vec<TitleSummary> = Vec::new();
    for c in cast {
        let Some(t) = c.item.into_summary(None) else { continue };
        // A role in several episodes or a re-listed film comes more than once.
        if t.poster_path.is_some() && !credits.iter().any(|o| o.kind == t.kind && o.tmdb_id == t.tmdb_id) {
            credits.push(t);
        }
    }
    credits.truncate(MAX_CREDITS);
    let text = |s: Option<String>| s.filter(|s| !s.trim().is_empty());
    Ok(PersonDetails {
        id: r.id,
        name: r.name,
        biography: text(r.biography),
        birthday: text(r.birthday),
        deathday: text(r.deathday),
        place_of_birth: text(r.place_of_birth),
        profile_path: r.profile_path,
        credits,
    })
}

#[derive(Deserialize)]
struct RawEpisodeRef {
    season_number: i32,
    episode_number: i32,
    name: Option<String>,
    air_date: Option<String>,
}

#[derive(Deserialize)]
struct ExternalIds {
    imdb_id: Option<String>,
}

#[derive(Deserialize)]
struct RawSeason {
    season_number: i32,
    name: String,
    episode_count: Option<i32>,
    air_date: Option<String>,
}

#[derive(Deserialize)]
struct RawSeasonDetails {
    season_number: i32,
    name: String,
    #[serde(default)]
    episodes: Vec<RawEpisode>,
}

#[derive(Deserialize)]
struct RawEpisode {
    episode_number: i32,
    name: Option<String>,
    overview: Option<String>,
    still_path: Option<String>,
    runtime: Option<i32>,
    air_date: Option<String>,
}

fn is_usable_alternative_title(raw: &RawAlternativeTitle) -> bool {
    if !matches!(raw.iso_3166_1.as_str(), "RU" | "US" | "GB") {
        return false;
    }
    let kind = raw.kind.to_ascii_lowercase();
    ![
        "working",
        "fake",
        "codename",
        "pre-release",
        "short",
        "abbreviation",
        "initial",
        "tagline",
    ]
    .iter()
    .any(|bad| kind.contains(bad))
}

fn has_ascii_alpha(s: &str) -> bool {
    s.bytes().any(|b| b.is_ascii_alphabetic())
}

fn collect_english_translations(translations: Option<RawTranslations>) -> Vec<String> {
    let Some(tr) = translations else {
        return Vec::new();
    };
    let mut items: Vec<(u8, String)> = tr
        .translations
        .into_iter()
        .filter(|t| t.iso_639_1.eq_ignore_ascii_case("en"))
        .filter_map(|t| {
            let data = t.data?;
            let raw = data.title.or(data.name)?;
            let trimmed = raw.trim();
            (!trimmed.is_empty()).then(|| {
                let rank = match t.iso_3166_1.as_str() {
                    "US" => 0,
                    "GB" => 1,
                    _ => 2,
                };
                (rank, trimmed.to_owned())
            })
        })
        .collect();
    items.sort_by_key(|(rank, _)| *rank);
    items.into_iter().map(|(_, title)| title).collect()
}

fn collect_alternative_titles(
    alt: Option<RawAlternativeTitles>,
    translations: Option<RawTranslations>,
    primary: &TitleSummary,
) -> Vec<String> {
    let primary_norm = normalize_search_text(&primary.title);
    let orig_norm = primary.original_title.as_deref().map(normalize_search_text);
    let mut seen_norm: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    let mut push_title = |raw: String| {
        if out.len() >= 12 {
            return;
        }
        let trimmed = raw.trim();
        let norm = normalize_search_text(trimmed);
        if norm.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
            return;
        }
        if norm == primary_norm || orig_norm.as_deref() == Some(norm.as_str()) || seen_norm.contains(&norm) {
            return;
        }
        seen_norm.push(norm);
        out.push(trimmed.to_owned());
    };
    let non_latin_original = !primary.original_title.as_deref().is_some_and(has_ascii_alpha);
    let en_titles = collect_english_translations(translations);
    if non_latin_original {
        for title in en_titles.iter().cloned() {
            push_title(title);
        }
    }
    if let Some(alt) = alt {
        for entry in alt.titles.into_iter().chain(alt.results) {
            if !is_usable_alternative_title(&entry) {
                continue;
            }
            let Some(raw) = entry.title else { continue };
            push_title(raw);
        }
    }
    if !non_latin_original {
        for title in en_titles {
            push_title(title);
        }
    }
    out
}

pub(crate) fn details_from(raw: serde_json::Value, kind: MediaKind) -> Result<TitleDetails, CatalogError> {
    let d: Details = serde_json::from_value(raw).map_err(|e| CatalogError::Upstream(e.to_string()))?;
    let release_date = d
        .item
        .release_date
        .clone()
        .or_else(|| d.item.first_air_date.clone())
        .filter(|s| !s.is_empty());
    let summary = d.item.into_summary(Some(kind)).ok_or(CatalogError::NotFound)?;
    let alternative_titles = collect_alternative_titles(d.alternative_titles, d.translations, &summary);
    let trailer_key = pick_youtube_trailer(d.videos);
    let mut seasons: Vec<SeasonSummary> = d
        .seasons
        .into_iter()
        .map(|s| SeasonSummary {
            number: s.season_number,
            name: s.name,
            episode_count: s.episode_count.unwrap_or(0),
            year: year_of(s.air_date.as_deref()),
        })
        .collect();
    // Regular seasons first, "Specials" (season 0) last.
    seasons.sort_by_key(|s| (s.number == 0, s.number));
    Ok(TitleDetails {
        summary,
        genres: d.genres.into_iter().map(|g| g.name).collect(),
        runtime_min: d
            .runtime
            .or_else(|| d.episode_run_time.first().copied())
            .filter(|m| *m > 0),
        tagline: d.tagline.filter(|t| !t.is_empty()),
        seasons,
        imdb_id: d.imdb_id.or(d.external_ids.and_then(|e| e.imdb_id)),
        last_episode: d.last_episode_to_air.map(|e| (e.season_number, e.episode_number)),
        series_status: d.status.filter(|s| !s.is_empty()),
        release_date,
        next_episode: d.next_episode_to_air.map(|e| NextEpisodeInfo {
            season: e.season_number,
            episode: e.episode_number,
            name: e.name.filter(|n| !n.is_empty()),
            air_date: e.air_date.filter(|a| !a.is_empty()),
        }),
        alternative_titles,
        trailer_key,
    })
}

struct TmdbShelf {
    meta: ShelfMeta,
    path: &'static str,
    query: &'static [(&'static str, &'static str)],
    recent_days: Option<i64>,
}

const TMDB_SHELVES: &[TmdbShelf] = &[
    TmdbShelf {
        meta: ShelfMeta {
            id: "trending_tv",
            title: "Популярные сериалы",
            subtitle: None,
            categories: &["for_you", "tv"],
            kind: Some(MediaKind::Tv),
            genre_tags: &[],
            base_priority: 95,
        },
        path: "/trending/tv/week",
        query: &[],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: POPULAR_MOVIES_SHELF,
            title: "Популярные фильмы",
            subtitle: None,
            categories: &["for_you", "movies"],
            kind: Some(MediaKind::Movie),
            genre_tags: &[],
            base_priority: 95,
        },
        path: "/trending/movie/week",
        query: &[],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "fresh_movies",
            title: "Свежие новинки кино",
            subtitle: None,
            categories: &["for_you", "movies", "fresh"],
            kind: Some(MediaKind::Movie),
            genre_tags: &[],
            base_priority: 88,
        },
        path: "/discover/movie",
        query: &[
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "40"),
            ("include_adult", "false"),
        ],
        recent_days: Some(450),
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "fresh_tv",
            title: "Новые и актуальные сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "fresh"],
            kind: Some(MediaKind::Tv),
            genre_tags: &[],
            base_priority: 88,
        },
        path: "/discover/tv",
        query: &[
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "25"),
            ("include_adult", "false"),
        ],
        recent_days: Some(450),
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "top_movies",
            title: "С высоким рейтингом",
            subtitle: None,
            categories: &["for_you", "movies"],
            kind: Some(MediaKind::Movie),
            genre_tags: &[],
            base_priority: 82,
        },
        path: "/movie/top_rated",
        query: &[],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "top_tv",
            title: "Культовые сериалы",
            subtitle: None,
            categories: &["for_you", "tv"],
            kind: Some(MediaKind::Tv),
            genre_tags: &[],
            base_priority: 82,
        },
        path: "/tv/top_rated",
        query: &[],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "scifi_movies",
            title: "Фантастика и киберпанк",
            subtitle: None,
            categories: &["for_you", "movies", "scifi"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["фантастика"],
            base_priority: 72,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "878"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "250"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "scifi_tv",
            title: "Фантастические и фэнтези-сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "scifi"],
            kind: Some(MediaKind::Tv),
            genre_tags: &["фантастика", "фэнтези"],
            base_priority: 72,
        },
        path: "/discover/tv",
        query: &[
            ("with_genres", "10765"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "100"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "thriller_movies",
            title: "Напряжённые триллеры",
            subtitle: None,
            categories: &["for_you", "movies", "thriller"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["триллер"],
            base_priority: 70,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "53"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "250"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "crime_tv",
            title: "Детективы и криминальные сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "thriller"],
            kind: Some(MediaKind::Tv),
            genre_tags: &["криминал", "детектив", "триллер"],
            base_priority: 70,
        },
        path: "/discover/tv",
        query: &[
            ("with_genres", "80|9648"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "80"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "comedy_movies",
            title: "Комедии для лёгкого вечера",
            subtitle: None,
            categories: &["for_you", "movies", "comedy"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["комедия"],
            base_priority: 68,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "35"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "250"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "comedy_tv",
            title: "Комедийные сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "comedy"],
            kind: Some(MediaKind::Tv),
            genre_tags: &["комедия"],
            base_priority: 66,
        },
        path: "/discover/tv",
        query: &[
            ("with_genres", "35"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "100"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "action_movies",
            title: "Зрелищные боевики",
            subtitle: None,
            categories: &["for_you", "movies", "action"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["боевик"],
            base_priority: 68,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "28"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "250"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "drama_movies",
            title: "Сильные драмы",
            subtitle: None,
            categories: &["for_you", "movies", "drama"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["драма"],
            base_priority: 64,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "18"),
            ("sort_by", "vote_average.desc"),
            ("vote_count.gte", "1000"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "drama_tv",
            title: "Драматические сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "drama"],
            kind: Some(MediaKind::Tv),
            genre_tags: &["драма"],
            base_priority: 64,
        },
        path: "/discover/tv",
        query: &[
            ("with_genres", "18"),
            ("sort_by", "vote_average.desc"),
            ("vote_count.gte", "500"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "anime_tv",
            title: "Аниме-сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "animation"],
            kind: Some(MediaKind::Tv),
            genre_tags: &["мультфильм", "аниме"],
            base_priority: 65,
        },
        path: "/discover/tv",
        query: &[
            ("with_genres", "16"),
            ("with_original_language", "ja"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "40"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "animation_movies",
            title: "Мультфильмы для всей семьи",
            subtitle: None,
            categories: &["for_you", "movies", "animation"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["мультфильм", "семейный"],
            base_priority: 63,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "16"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "250"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "ru_movies",
            title: "Российское кино",
            subtitle: None,
            categories: &["for_you", "movies", "ru"],
            kind: Some(MediaKind::Movie),
            genre_tags: &[],
            base_priority: 62,
        },
        path: "/discover/movie",
        query: &[
            ("with_original_language", "ru"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "25"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "ru_tv",
            title: "Российские сериалы",
            subtitle: None,
            categories: &["for_you", "tv", "ru"],
            kind: Some(MediaKind::Tv),
            genre_tags: &[],
            base_priority: 62,
        },
        path: "/discover/tv",
        query: &[
            ("with_original_language", "ru"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "15"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "fantasy_movies",
            title: "Фэнтези и приключения",
            subtitle: None,
            categories: &["for_you", "movies", "scifi"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["фэнтези", "приключения"],
            base_priority: 60,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "14|12"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "300"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "horror_movies",
            title: "Ужасы и мистика",
            subtitle: None,
            categories: &["for_you", "movies", "thriller"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["ужасы"],
            base_priority: 58,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "27"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "200"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "hidden_gems",
            title: "Неочевидные шедевры",
            subtitle: Some("Высокая оценка зрителей"),
            categories: &["for_you", "movies"],
            kind: Some(MediaKind::Movie),
            genre_tags: &[],
            base_priority: 59,
        },
        path: "/discover/movie",
        query: &[
            ("sort_by", "vote_average.desc"),
            ("vote_average.gte", "7.7"),
            ("vote_count.gte", "400"),
            ("vote_count.lte", "4500"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "doc_movies",
            title: "Документальное кино",
            subtitle: None,
            categories: &["for_you", "movies"],
            kind: Some(MediaKind::Movie),
            genre_tags: &["документальный"],
            base_priority: 52,
        },
        path: "/discover/movie",
        query: &[
            ("with_genres", "99"),
            ("sort_by", "vote_average.desc"),
            ("vote_count.gte", "150"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
    TmdbShelf {
        meta: ShelfMeta {
            id: "kdrama_tv",
            title: "Корейские дорамы и хиты",
            subtitle: None,
            categories: &["for_you", "tv"],
            kind: Some(MediaKind::Tv),
            genre_tags: &[],
            base_priority: 56,
        },
        path: "/discover/tv",
        query: &[
            ("with_original_language", "ko"),
            ("sort_by", "popularity.desc"),
            ("vote_count.gte", "40"),
            ("include_adult", "false"),
        ],
        recent_days: None,
    },
];

fn find_tmdb_shelf(id: &str) -> Option<&'static TmdbShelf> {
    TMDB_SHELVES.iter().find(|s| s.meta.id == id)
}

#[async_trait]
impl Catalog for TmdbCatalog {
    async fn home_for(&self, taste: &UserTaste) -> Result<HomeFeed, CatalogError> {
        let metas: Vec<ShelfMeta> = TMDB_SHELVES.iter().map(|s| s.meta).collect();
        let mut ranked = rank_shelves(&metas, taste);
        if let Some(movies) = &taste.popular_movies {
            let has_popular_movies = movies.iter().any(|movie| movie.is_visible(&taste.excluded));
            ranked.retain(|meta| meta.id != POPULAR_MOVIES_SHELF || has_popular_movies);
        }
        let initial_needed = INITIAL_HOME_ROWS.saturating_sub(taste.personal_rows.len());

        let (initial_metas, deferred_metas) = ranked.split_at(initial_needed.min(ranked.len()));
        let initial_specs: Vec<&'static TmdbShelf> =
            initial_metas.iter().filter_map(|m| find_tmdb_shelf(m.id)).collect();

        let fetched = join_all(
            initial_specs
                .iter()
                .map(|spec| self.fetch_shelf_filtered(spec, 1, taste)),
        )
        .await;

        let mut rows: Vec<CatalogRow> = taste.personal_rows.iter().take(INITIAL_HOME_ROWS).cloned().collect();
        let mut first_err: Option<CatalogError> = None;
        for (spec, res) in initial_specs.into_iter().zip(fetched) {
            match res {
                Ok((items, page, has_more)) if !items.is_empty() => rows.push(CatalogRow {
                    id: spec.meta.id.to_owned(),
                    title: spec.meta.title.to_owned(),
                    subtitle: spec.meta.subtitle.map(str::to_owned),
                    categories: spec.meta.categories.iter().map(|c| (*c).to_owned()).collect(),
                    loaded: true,
                    has_more,
                    page,
                    items,
                }),
                Ok(_) => {}
                Err(e) => {
                    tracing::warn!(shelf = spec.meta.id, error = %e, "initial home shelf failed");
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if rows.is_empty() {
            if let Some(err) = first_err {
                return Err(err);
            }
        }
        for meta in deferred_metas {
            rows.push(deferred_stub(meta));
        }

        let categories = categories_for(&rows);
        Ok(HomeFeed {
            rows,
            categories,
            demo: false,
        })
    }

    async fn home_shelves(&self, ids: &[String], taste: &UserTaste) -> Result<Vec<CatalogRow>, CatalogError> {
        let futs = ids.iter().map(|id| async move {
            if let Some((kind, tmdb_id)) = parse_because_id(id) {
                return because_shelf_row(self, kind, tmdb_id, taste).await.ok();
            }
            let spec = find_tmdb_shelf(id)?;
            match self.fetch_shelf_filtered(spec, 1, taste).await {
                Ok((items, page, has_more)) => Some(CatalogRow {
                    id: spec.meta.id.to_owned(),
                    title: spec.meta.title.to_owned(),
                    subtitle: spec.meta.subtitle.map(str::to_owned),
                    categories: spec.meta.categories.iter().map(|c| (*c).to_owned()).collect(),
                    loaded: true,
                    has_more,
                    page,
                    items,
                }),
                Err(e) => {
                    tracing::warn!(shelf = id, error = %e, "lazy home shelf failed");
                    None
                }
            }
        });
        Ok(join_all(futs).await.into_iter().flatten().collect())
    }

    async fn shelf_page(&self, id: &str, page: u32, taste: &UserTaste) -> Result<ShelfPage, CatalogError> {
        if let Some((kind, tmdb_id)) = parse_because_id(id) {
            return because_shelf_page(self, kind, tmdb_id, taste).await;
        }
        let spec = find_tmdb_shelf(id).ok_or(CatalogError::NotFound)?;
        let (items, page_num, has_more) = self.fetch_shelf_filtered(spec, page, taste).await?;
        Ok(ShelfPage {
            id: spec.meta.id.to_owned(),
            title: spec.meta.title.to_owned(),
            subtitle: spec.meta.subtitle.map(str::to_owned),
            page: page_num,
            has_more,
            items,
        })
    }

    async fn search(&self, query: &str) -> Result<SearchResults, CatalogError> {
        let trimmed = query.trim();
        let items = if trimmed.is_empty() {
            Vec::new()
        } else {
            let mut items = self.search_page(trimmed).await?;
            let norm_q = normalize_search_text(trimmed);
            let has_match = |list: &[TitleSummary]| {
                list.iter()
                    .any(|i| matches_normalized_query(&i.title, i.original_title.as_deref(), &norm_q))
            };
            if let Some((title_q, year)) = split_query_year(trimmed) {
                if items.is_empty() || !has_match(&items) {
                    let by_year = self.search_by_year(title_q, year).await;
                    if !by_year.is_empty() {
                        let mut merged = by_year;
                        for it in items {
                            if !merged.iter().any(|m| m.kind == it.kind && m.tmdb_id == it.tmdb_id) {
                                merged.push(it);
                            }
                        }
                        items = merged;
                    }
                }
            }
            if !norm_q.is_empty() && (items.is_empty() || !has_match(&items)) {
                self.search_with_yo_fallback(trimmed, &norm_q, &mut items).await;
            }
            items
        };
        Ok(SearchResults {
            query: query.to_owned(),
            items,
        })
    }

    async fn random_movie(&self, filter: &RandomMovieFilter) -> Result<RandomMoviePick, CatalogError> {
        let bounds = filter.effective_bounds();
        let (mut active_genre, mut active_runtime, mut active_rating) =
            (bounds.genre_id, bounds.runtime_range, bounds.min_rating);
        let (mut items, mut total_pages) = self
            .discover_movie_page(active_genre, active_runtime, active_rating, 1)
            .await?;
        let mut relaxed = false;

        if items.is_empty() && (active_runtime.is_some() || active_rating.is_some()) {
            active_runtime = None;
            active_rating = None;
            (items, total_pages) = self.discover_movie_page(active_genre, None, None, 1).await?;
            relaxed = true;
        }
        if items.is_empty() && active_genre.is_some() {
            active_genre = None;
            (items, total_pages) = self.discover_movie_page(None, None, None, 1).await?;
            relaxed = true;
        }
        if items.is_empty() {
            return Err(CatalogError::NotFound);
        }

        let max_page = total_pages.clamp(1, 20);
        if max_page > 1 {
            let page_num = rand::rng().random_range(1..=max_page);
            if page_num != 1 {
                if let Ok((page_items, _)) = self
                    .discover_movie_page(active_genre, active_runtime, active_rating, page_num)
                    .await
                {
                    if !page_items.is_empty() {
                        items = page_items;
                    }
                }
            }
        }

        let with_poster: Vec<&TitleSummary> = items.iter().filter(|i| i.poster_path.is_some()).collect();
        let pool: Vec<&TitleSummary> = if with_poster.is_empty() {
            items.iter().collect()
        } else {
            with_poster
        };
        let chosen = pool[rand::rng().random_range(0..pool.len())].clone();
        let details = match self.details(MediaKind::Movie, chosen.tmdb_id).await {
            Ok(d) => d,
            Err(_) => TitleDetails {
                summary: chosen,
                genres: Vec::new(),
                runtime_min: None,
                tagline: None,
                seasons: Vec::new(),
                imdb_id: None,
                last_episode: None,
                series_status: None,
                release_date: None,
                next_episode: None,
                alternative_titles: Vec::new(),
                trailer_key: None,
            },
        };
        Ok(RandomMoviePick { details, relaxed })
    }

    async fn details(&self, kind: MediaKind, tmdb_id: i64) -> Result<TitleDetails, CatalogError> {
        let path = format!("/{}/{tmdb_id}", kind.as_str());
        let raw: serde_json::Value = self
            .get(
                &path,
                &[
                    (
                        "append_to_response",
                        "external_ids,alternative_titles,translations,videos",
                    ),
                    ("include_video_language", "ru,en,null"),
                ],
            )
            .await?;
        details_from(raw, kind)
    }

    async fn extras(&self, kind: MediaKind, tmdb_id: i64) -> Result<TitleExtras, CatalogError> {
        let path = format!("/{}/{tmdb_id}", kind.as_str());
        let raw: serde_json::Value = self
            .get(&path, &[("append_to_response", "credits,recommendations,similar")])
            .await?;
        let mut ext = extras_from(raw.clone(), kind, tmdb_id)?;
        if kind == MediaKind::Movie {
            if let Some(col_ref) = raw
                .get("belongs_to_collection")
                .and_then(|v| serde_json::from_value::<RawCollectionRef>(v.clone()).ok())
            {
                if let Ok(col) = self
                    .get::<RawCollectionDetails>(&format!("/collection/{}", col_ref.id), &[])
                    .await
                {
                    let (name, items) = collection_from(col, col_ref.name, tmdb_id);
                    if !items.is_empty() {
                        ext.collection_name = name;
                        ext.collection = items;
                    }
                }
            }
        }
        Ok(ext)
    }

    async fn person(&self, id: i64) -> Result<PersonDetails, CatalogError> {
        let raw: serde_json::Value = self
            .get(&format!("/person/{id}"), &[("append_to_response", "combined_credits")])
            .await?;
        person_from(raw)
    }

    async fn season(&self, tmdb_id: i64, number: i32) -> Result<Season, CatalogError> {
        let raw: RawSeasonDetails = self.get(&format!("/tv/{tmdb_id}/season/{number}"), &[]).await?;
        Ok(Season {
            number: raw.season_number,
            name: raw.name,
            episodes: raw
                .episodes
                .into_iter()
                .map(|e| Episode {
                    number: e.episode_number,
                    name: e
                        .name
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| format!("Серия {}", e.episode_number)),
                    overview: e.overview.filter(|o| !o.is_empty()),
                    still_path: e.still_path,
                    runtime_min: e.runtime,
                    air_date: e.air_date,
                })
                .collect(),
        })
    }

    async fn trending_today(&self, kind: MediaKind, limit: usize) -> Result<Vec<TitleSummary>, CatalogError> {
        let path = match kind {
            MediaKind::Movie => "/trending/movie/day",
            MediaKind::Tv => "/trending/tv/day",
        };
        let page: Page = self.get(path, &[]).await?;
        Ok(page
            .results
            .into_iter()
            .filter_map(|i| i.into_summary(Some(kind)))
            .filter(|t| t.poster_path.is_some())
            .take(limit)
            .collect())
    }

    async fn image(&self, size: &str, file: &str) -> Result<(Vec<u8>, String), CatalogError> {
        if !ALLOWED_SIZES.contains(&size) || !is_image_file(file) {
            return Err(CatalogError::NotFound);
        }
        if let Some(cache) = &self.image_cache {
            if let Some(bytes) = cache.read(size, file).await {
                return Ok((bytes, mime_for_image_ext(file).to_owned()));
            }
            match acquire_inflight(&self.image_inflight, format!("{size}/{file}")) {
                InflightSlot::Leader(_guard) => {
                    let (bytes, ctype) = self.fetch_image_upstream(size, file).await?;
                    cache.write(size, file, &bytes).await;
                    return Ok((bytes, ctype));
                }
                InflightSlot::Wait(notified) => {
                    notified.await;
                    if let Some(bytes) = cache.read(size, file).await {
                        return Ok((bytes, mime_for_image_ext(file).to_owned()));
                    }
                }
            }
        }
        let (bytes, ctype) = self.fetch_image_upstream(size, file).await?;
        if let Some(cache) = &self.image_cache {
            cache.write(size, file, &bytes).await;
        }
        Ok((bytes, ctype))
    }
}

impl TmdbCatalog {
    async fn fetch_image_upstream(&self, size: &str, file: &str) -> Result<(Vec<u8>, String), CatalogError> {
        let resp = self
            .http
            .get(format!("{IMAGES}/{size}/{file}"))
            .send()
            .await
            .map_err(net_error)?;
        if !resp.status().is_success() {
            return Err(CatalogError::NotFound);
        }
        if resp.content_length().is_some_and(|n| n > MAX_IMAGE_BYTES as u64) {
            return Err(CatalogError::Upstream("TMDB image exceeded size limit".into()));
        }
        let ctype = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or(v).trim().to_ascii_lowercase())
            .filter(|m| matches!(m.as_str(), "image/jpeg" | "image/png" | "image/webp"))
            .unwrap_or_else(|| mime_for_image_ext(file).to_owned());

        let mut bytes = Vec::with_capacity(resp.content_length().unwrap_or(0).min(256 * 1024) as usize);
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(net_error)?;
            if bytes.len().saturating_add(chunk.len()) > MAX_IMAGE_BYTES {
                return Err(CatalogError::Upstream("TMDB image exceeded size limit".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((bytes, ctype))
    }
}

fn mime_for_image_ext(file: &str) -> &'static str {
    match file.rsplit_once('.').map(|(_, ext)| ext) {
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        _ => "image/jpeg",
    }
}

/// `abc123.jpg` style raster names only, so the proxy can't be pointed elsewhere or serve active SVG.
pub(crate) fn is_image_file(file: &str) -> bool {
    let (stem, ext) = match file.rsplit_once('.') {
        Some(p) => p,
        None => return false,
    };
    !stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        && matches!(ext, "jpg" | "jpeg" | "png" | "webp")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_tv_details_like_tmdb_sends_them() {
        let raw = json!({
            "id": 1396, "name": "Во все тяжкие", "original_name": "Breaking Bad",
            "first_air_date": "2008-01-20", "poster_path": "/p.jpg", "backdrop_path": null,
            "vote_average": 8.9, "overview": "",
            "genres": [{"id": 18, "name": "драма"}],
            "episode_run_time": [47], "tagline": "",
            "seasons": [
                {"season_number": 0, "name": "Спецматериалы", "episode_count": 9, "air_date": "2009-02-17"},
                {"season_number": 1, "name": "Сезон 1", "episode_count": 7, "air_date": "2008-01-20"}
            ],
            "external_ids": {"imdb_id": "tt0903747"}
        });
        let d = details_from(raw, MediaKind::Tv).unwrap();
        assert_eq!(d.summary.title, "Во все тяжкие");
        assert_eq!(d.summary.year, Some(2008));
        assert_eq!(d.summary.overview, None, "empty overview becomes None");
        assert_eq!(d.runtime_min, Some(47));
        assert_eq!(d.tagline, None);
        assert_eq!(
            d.seasons.iter().map(|s| s.number).collect::<Vec<_>>(),
            vec![1, 0],
            "specials last"
        );
        assert_eq!(d.imdb_id.as_deref(), Some("tt0903747"));
    }

    #[test]
    fn parses_alternative_titles_filtering_regions_and_working_titles() {
        let movie_raw = json!({
            "id": 671,
            "title": "Гарри Поттер и философский камень",
            "original_title": "Harry Potter and the Philosopher's Stone",
            "release_date": "2001-11-16",
            "alternative_titles": {
                "titles": [
                    {"iso_3166_1": "US", "title": "Harry Potter and the Sorcerer's Stone", "type": ""},
                    {"iso_3166_1": "US", "title": "HP", "type": "abbreviation"},
                    {"iso_3166_1": "GB", "title": "Harry Potter Working", "type": "working title"},
                    {"iso_3166_1": "DE", "title": "Harry Potter und der Stein der Weisen", "type": ""},
                    {"iso_3166_1": "RU", "title": "Гарри Поттер и философский камень", "type": ""},
                    {"iso_3166_1": "RU", "title": "Гарри Поттер 1", "type": ""}
                ]
            }
        });
        let m = details_from(movie_raw, MediaKind::Movie).unwrap();
        assert_eq!(
            m.alternative_titles,
            vec!["Harry Potter and the Sorcerer's Stone", "Гарри Поттер 1"]
        );

        let tv_raw = json!({
            "id": 11,
            "name": "Тест",
            "original_name": "Original Test",
            "first_air_date": "2020-01-01",
            "alternative_titles": {
                "results": [
                    {"iso_3166_1": "US", "title": "US Alternate Show", "type": "alternative"}
                ]
            }
        });
        let tv = details_from(tv_raw, MediaKind::Tv).unwrap();
        assert_eq!(tv.alternative_titles, vec!["US Alternate Show"]);

        let anime_raw = json!({
            "id": 326247,
            "name": "Ночь дурака",
            "original_name": "フールナイト",
            "first_air_date": "2026-11-26",
            "alternative_titles": { "results": [] },
            "translations": {
                "translations": [
                    {"iso_3166_1": "BR", "iso_639_1": "pt", "data": {"name": "Fool Night"}},
                    {"iso_3166_1": "US", "iso_639_1": "en", "data": {"name": "Fool Night"}}
                ]
            }
        });
        let anime = details_from(anime_raw, MediaKind::Tv).unwrap();
        assert_eq!(anime.alternative_titles, vec!["Fool Night"]);
    }

    #[test]
    fn parses_cast_and_suggestions() {
        let raw = json!({
            "id": 1396,
            "credits": { "cast": [
                {"id": 3, "name": "Аарон Пол", "character": "Джесси Пинкман", "profile_path": "/b.jpg", "order": 1},
                {"id": 2, "name": "Брайан Крэнстон", "character": "Уолтер Уайт", "profile_path": "/a.jpg", "order": 0},
                {"id": 4, "name": "Без фото", "character": "", "profile_path": null, "order": 2}
            ]},
            "recommendations": { "results": [
                {"id": 60059, "name": "Лучше звоните Солу", "first_air_date": "2015-02-08", "poster_path": "/s.jpg"},
                {"id": 1, "name": "Без постера", "poster_path": null},
                {"id": 1396, "name": "Он сам", "poster_path": "/x.jpg"}
            ]},
            "similar": { "results": [
                {"id": 60059, "name": "Лучше звоните Солу", "first_air_date": "2015-02-08", "poster_path": "/s.jpg"},
                {"id": 46648, "name": "Настоящий детектив", "first_air_date": "2014-01-12", "poster_path": "/t.jpg"}
            ]}
        });
        let e = extras_from(raw, MediaKind::Tv, 1396).unwrap();
        assert_eq!(
            e.cast.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(),
            ["Брайан Крэнстон", "Аарон Пол", "Без фото"],
            "billing order"
        );
        assert_eq!(e.cast[2].character, None, "empty role is dropped");
        assert_eq!(e.cast[2].profile_path, None);
        assert_eq!(e.recommendations.len(), 1, "no poster and the title itself are dropped");
        assert_eq!(e.recommendations[0].kind, MediaKind::Tv);
        assert_eq!(e.recommendations[0].year, Some(2015));
        assert_eq!(
            e.similar.iter().map(|t| t.tmdb_id).collect::<Vec<_>>(),
            [46648],
            "what is already recommended is not repeated"
        );
        // A title TMDB knows nothing more about still works.
        let empty = extras_from(json!({ "id": 5 }), MediaKind::Movie, 5).unwrap();
        assert_eq!(empty, TitleExtras::default());
    }

    #[test]
    fn parses_a_person_with_filmography() {
        let raw = json!({
            "id": 17419, "name": "Брайан Крэнстон", "biography": "  ", "birthday": "1956-03-07",
            "place_of_birth": "Голливуд, США", "profile_path": "/a.jpg",
            "combined_credits": { "cast": [
                {"id": 1, "media_type": "tv", "name": "Малкольм в центре внимания", "first_air_date": "2000-01-09",
                 "poster_path": "/m.jpg", "popularity": 40.0, "genre_ids": [35]},
                {"id": 1396, "media_type": "tv", "name": "Во все тяжкие", "first_air_date": "2008-01-20",
                 "poster_path": "/b.jpg", "popularity": 90.5, "genre_ids": [18]},
                {"id": 1396, "media_type": "tv", "name": "Во все тяжкие", "first_air_date": "2008-01-20",
                 "poster_path": "/b.jpg", "popularity": 90.5, "genre_ids": [18]},
                {"id": 2, "media_type": "tv", "name": "Вечернее шоу", "first_air_date": "2010-01-01",
                 "poster_path": "/t.jpg", "popularity": 99.0, "genre_ids": [10767]},
                {"id": 3, "media_type": "movie", "title": "Без постера", "poster_path": null, "popularity": 50.0, "genre_ids": []},
                {"id": 4, "media_type": "movie", "title": "Драйв", "release_date": "2011-09-16",
                 "poster_path": "/d.jpg", "popularity": 60.0, "genre_ids": [80]}
            ]}
        });
        let p = person_from(raw).unwrap();
        assert_eq!(p.name, "Брайан Крэнстон");
        assert_eq!(p.biography, None, "blank biography is dropped");
        assert_eq!(p.birthday.as_deref(), Some("1956-03-07"));
        assert_eq!(
            p.credits.iter().map(|t| (t.kind, t.tmdb_id)).collect::<Vec<_>>(),
            [(MediaKind::Tv, 1396), (MediaKind::Movie, 4), (MediaKind::Tv, 1)],
            "most popular first; once each; no talk shows, no title without a poster"
        );
        assert_eq!(p.credits[1].year, Some(2011));
    }

    #[test]
    fn mixed_search_results_skip_people() {
        let page: Page = serde_json::from_value(json!({"results": [
            {"id": 1, "media_type": "person", "name": "Someone"},
            {"id": 603, "media_type": "movie", "title": "Матрица", "release_date": "1999-03-30"},
            {"id": 1399, "media_type": "tv", "name": "Игра престолов", "first_air_date": "2011-04-17"}
        ]}))
        .unwrap();
        let items: Vec<_> = page.results.into_iter().filter_map(|r| r.into_summary(None)).collect();
        assert_eq!(
            items.iter().map(|i| (i.kind, i.tmdb_id)).collect::<Vec<_>>(),
            vec![(MediaKind::Movie, 603), (MediaKind::Tv, 1399)]
        );
        assert_eq!(items[0].year, Some(1999));
    }

    #[test]
    fn the_cache_stays_small() {
        let mut cache = JsonCache::default();
        for i in 0..50 {
            cache.insert(
                format!("k{i}"),
                Arc::new(format!("{i}").into_bytes()),
                CACHE_TTL,
                10,
                4096,
            );
            assert!(cache.entries.len() <= 10);
        }
        // Touching k40 makes it recently used, so inserting k50 evicts k41 instead of k40 (LRU).
        assert!(cache.get("k40", CACHE_TTL).is_some());
        cache.insert("k50".into(), Arc::new(b"50".to_vec()), CACHE_TTL, 10, 4096);
        assert!(cache.entries.contains_key("k40") && !cache.entries.contains_key("k41"));

        // Byte cap evicts oldest entries even when count is below max_entries.
        let mut capped = JsonCache::default();
        capped.insert("a".into(), Arc::new(vec![b'x'; 60]), CACHE_TTL, 10, 100);
        capped.insert("b".into(), Arc::new(vec![b'y'; 60]), CACHE_TTL, 10, 100);
        assert_eq!(capped.entries.len(), 1);
        assert!(capped.entries.contains_key("b") && capped.total_bytes <= 100);

        // Expired answers go before live ones.
        let mut exp = JsonCache::default();
        for i in 0..4 {
            exp.insert(format!("k{i}"), Arc::new(vec![b'z']), Duration::ZERO, 4, 4096);
        }
        exp.insert("new".into(), Arc::new(vec![b'z']), Duration::ZERO, 4, 4096);
        assert_eq!(exp.entries.len(), 1, "all four had expired");
    }

    #[test]
    fn image_names_are_restricted() {
        assert!(is_image_file("kqjL17yufvn9OVLyXYpvtyrFfak.jpg"));
        assert!(is_image_file("poster_1.webp"));
        assert!(is_image_file("logo-2.png"));
        assert!(!is_image_file("logo.svg"));
        assert!(!is_image_file("../etc/passwd"));
        assert!(!is_image_file("a.jpg?x=1"));
        assert!(!is_image_file(".jpg"));
        assert!(!is_image_file("evil.com/x.jpg"));
    }

    #[test]
    fn merges_unique_and_prioritizes_normalized_matches() {
        let item = |kind, id, title: &str| TitleSummary {
            kind,
            tmdb_id: id,
            title: title.into(),
            original_title: None,
            year: None,
            poster_path: None,
            backdrop_path: None,
            rating: None,
            overview: None,
            user_rating: None,
            user_status: None,
            peers: Vec::new(),
            preloaded: false,
        };
        let mut list = vec![item(MediaKind::Movie, 1, "Другой фильм")];
        merge_unique(
            &mut list,
            vec![
                item(MediaKind::Movie, 1, "Дубликат"),
                item(MediaKind::Movie, 2, "Зелёная линия"),
            ],
        );
        prioritize_normalized_matches(&mut list, &normalize_search_text("зеленая линия"));
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].tmdb_id, 2);
        assert_eq!(list[0].title, "Зелёная линия");
    }

    #[test]
    fn parses_a_collection_in_chronological_order() {
        let raw: RawCollectionDetails = serde_json::from_value(json!({
            "name": "Трилогия",
            "parts": [
                { "id": 30, "title": "Часть 3", "release_date": "2012-07-19", "poster_path": "/3.jpg" },
                { "id": 10, "title": "Часть 1", "release_date": "2005-06-15", "poster_path": "/1.jpg" },
                { "id": 20, "title": "Текущий фильм", "release_date": "2008-07-18", "poster_path": "/2.jpg" },
                { "id": 40, "title": "Без даты", "release_date": "", "poster_path": "/4.jpg" },
                { "id": 50, "title": "Без постера", "release_date": "2001-01-01", "poster_path": null }
            ]
        }))
        .unwrap();
        let (name, items) = collection_from(raw, String::new(), 20);
        assert_eq!(name.as_deref(), Some("Трилогия"));
        assert_eq!(
            items.iter().map(|i| i.tmdb_id).collect::<Vec<_>>(),
            vec![10, 30, 40],
            "self and posterless items are excluded; dated items sort chronologically before undated"
        );
    }

    #[test]
    fn picks_best_youtube_trailer_and_rejects_bad_keys() {
        let raw: RawVideos = serde_json::from_value(json!({
            "results": [
                { "site": "Vimeo", "type": "Trailer", "key": "12345678901", "iso_639_1": "ru", "official": true },
                { "site": "YouTube", "type": "Trailer", "key": "bad key!!", "iso_639_1": "ru", "official": true },
                { "site": "YouTube", "type": "Teaser", "key": "aaaaaaaaaaa", "iso_639_1": "ru", "official": true },
                { "site": "YouTube", "type": "Trailer", "key": "bbbbbbbbbbb", "iso_639_1": "en", "official": true },
                { "site": "YouTube", "type": "Trailer", "key": "ccccccccccc", "iso_639_1": "ru", "official": false },
                { "site": "YouTube", "type": "Trailer", "key": "ddddddddddd", "iso_639_1": "ru", "official": true }
            ]
        }))
        .unwrap();
        assert_eq!(pick_youtube_trailer(Some(raw)).as_deref(), Some("ddddddddddd"));

        let fallback: RawVideos = serde_json::from_value(json!({
            "results": [
                { "site": "YouTube", "type": "Teaser", "key": "eeeeeeeeeee", "iso_639_1": "en", "official": false }
            ]
        }))
        .unwrap();
        assert_eq!(pick_youtube_trailer(Some(fallback)).as_deref(), Some("eeeeeeeeeee"));
        assert_eq!(pick_youtube_trailer(None), None);
    }
}
