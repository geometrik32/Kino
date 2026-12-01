use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};

use futures_util::future::join_all;
use kino_core::{MediaKind, TitleDetails, TitleSummary};

use crate::{
    catalog::{CatalogError, UserTaste, POPULAR_MOVIES_SHELF},
    torrent::{self, title::parse_title, torznab::TorznabItem},
    AppState,
};

const PAGE_SIZE: usize = 20;
const MIN_SEEDERS: u32 = 7;
const CHECK_BATCH: usize = 3;
const BATCH_PAUSE: Duration = Duration::from_secs(4);
const REFRESH_PAUSE: Duration = Duration::from_secs(30 * 60);
const CONFIRMATION_TTL: Duration = Duration::from_secs(90 * 60);

#[derive(Debug, Clone)]
pub(crate) struct VerifiedMovie {
    title: TitleSummary,
    checked_at: Instant,
}

impl VerifiedMovie {
    pub(crate) fn is_visible(&self, excluded: &HashSet<(MediaKind, i64)>) -> bool {
        self.checked_at.elapsed() < CONFIRMATION_TTL && !excluded.contains(&(MediaKind::Movie, self.title.tmdb_id))
    }
}

#[derive(Default)]
pub(crate) struct PopularMovies {
    movies: RwLock<Arc<[VerifiedMovie]>>,
}

impl PopularMovies {
    pub(crate) fn snapshot(&self) -> Arc<[VerifiedMovie]> {
        Arc::clone(&self.movies.read().expect("popular movies snapshot lock"))
    }

    fn publish(&self, ranked: &[TitleSummary], verified: &HashMap<i64, Instant>) {
        let movies = ranked
            .iter()
            .filter_map(|title| {
                let checked_at = *verified.get(&title.tmdb_id)?;
                Some(VerifiedMovie {
                    title: title.clone(),
                    checked_at,
                })
            })
            .collect();
        *self.movies.write().expect("popular movies snapshot lock") = movies;
    }
}

pub(crate) fn page(
    movies: &[VerifiedMovie],
    excluded: &HashSet<(MediaKind, i64)>,
    page: u32,
) -> (Vec<TitleSummary>, u32, bool) {
    let mut remaining = movies
        .iter()
        .filter(|movie| movie.is_visible(excluded))
        .skip((page as usize - 1) * PAGE_SIZE);
    let items = remaining
        .by_ref()
        .take(PAGE_SIZE)
        .map(|movie| movie.title.clone())
        .collect();
    (items, page, remaining.next().is_some())
}

pub(crate) fn spawn(state: &AppState) {
    if state.config.tmdb_api_key.is_none() || !state.media.has_indexers() {
        return;
    }

    let state = state.clone();
    tokio::spawn(async move {
        loop {
            refresh_trending(&state).await;
            match ranked_movies(&state).await {
                Ok(ranked) => refresh(&state, &ranked).await,
                Err(error) => tracing::warn!(%error, "could not refresh the weekly movie chart"),
            }
            tokio::time::sleep(REFRESH_PAUSE).await;
        }
    });
}

async fn refresh_trending(state: &AppState) {
    let Ok(items) = state.catalog.trending_today(MediaKind::Movie, 20).await else {
        return;
    };
    let ids: Vec<i64> = items.iter().map(|t| t.tmdb_id).collect();
    if ids.is_empty() {
        return;
    }
    let fresh: HashSet<i64> = sqlx::query_scalar(
        "SELECT tmdb_id FROM verified_movie WHERE tmdb_id = ANY($1) AND checked_at > now() - interval '60 minutes'",
    )
    .bind(&ids)
    .fetch_all(&state.pool)
    .await
    .unwrap_or_default()
    .into_iter()
    .collect();
    let stale: Vec<i64> = ids.into_iter().filter(|id| !fresh.contains(id)).collect();
    let mut batches = stale.chunks(CHECK_BATCH).peekable();
    while let Some(batch) = batches.next() {
        let _ = join_all(batch.iter().map(|&id| has_release(state, id))).await;
        if batches.peek().is_some() {
            tokio::time::sleep(BATCH_PAUSE).await;
        }
    }
}

async fn ranked_movies(state: &AppState) -> Result<Vec<TitleSummary>, CatalogError> {
    let mut seen = HashSet::new();
    let mut ranked = Vec::new();
    let mut page = 1;
    let taste = UserTaste::default();
    loop {
        let batch = state.catalog.shelf_page(POPULAR_MOVIES_SHELF, page, &taste).await?;
        ranked.extend(batch.items.into_iter().filter(|title| seen.insert(title.tmdb_id)));
        if !batch.has_more {
            return Ok(ranked);
        }
        page = batch.page + 1;
    }
}

async fn refresh(state: &AppState, ranked: &[TitleSummary]) {
    let popular = &state.media.popular_movies;
    let previous = popular.snapshot();
    let mut verified: HashMap<_, _> = previous
        .iter()
        .filter(|movie| movie.checked_at.elapsed() < CONFIRMATION_TTL)
        .map(|movie| (movie.title.tmdb_id, movie.checked_at))
        .collect();
    popular.publish(ranked, &verified);

    let mut batches = ranked.chunks(CHECK_BATCH).peekable();
    while let Some(batch) = batches.next() {
        let results = join_all(batch.iter().map(|title| has_release(state, title.tmdb_id))).await;
        for (title, result) in batch.iter().zip(results) {
            match result {
                Ok(true) => {
                    verified.insert(title.tmdb_id, Instant::now());
                }
                Ok(false) => {
                    verified.remove(&title.tmdb_id);
                }
                Err(error) => {
                    tracing::debug!(tmdb_id = title.tmdb_id, %error, "could not verify popular movie releases");
                }
            }
        }
        popular.publish(ranked, &verified);
        if batches.peek().is_some() {
            tokio::time::sleep(BATCH_PAUSE).await;
        }
    }
}

pub(crate) async fn has_release(state: &AppState, id: i64) -> anyhow::Result<bool> {
    let details = state.catalog.details(MediaKind::Movie, id).await?;
    let items = torrent::search_with_mode(
        &state.media.indexers,
        &state.media.fallback_indexers,
        state.media.is_jackett_parallel(),
        &details,
    )
    .await?;
    let ok = items.iter().any(|item| suitable_release(item, &details));
    let _ = sqlx::query(
        "INSERT INTO verified_movie (tmdb_id, has_release, checked_at)
         VALUES ($1, $2, now())
         ON CONFLICT (tmdb_id) DO UPDATE SET
           has_release = EXCLUDED.has_release,
           checked_at = EXCLUDED.checked_at",
    )
    .bind(id)
    .bind(ok)
    .execute(&state.pool)
    .await;
    Ok(ok)
}

fn suitable_release(item: &TorznabItem, details: &TitleDetails) -> bool {
    if item.seeders < MIN_SEEDERS || (item.link.is_none() && item.magnet.is_none() && item.infohash.is_none()) {
        return false;
    }
    let parsed = parse_title(&item.title);
    parsed.has_explicit_audio
        && parsed.language == "Русский"
        && matches!(parsed.quality.as_str(), "1080p" | "1440p" | "2160p")
        && !parsed.theater_copy
        && !torrent::is_movie_collection(&item.title, &parsed, details)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::{Catalog, DemoCatalog, TmdbCatalog};

    #[tokio::test]
    async fn requires_russian_audio_hd_and_enough_seeders() {
        let details = DemoCatalog.details(MediaKind::Movie, 603).await.unwrap();
        for (label, seeders, expected) in [
            ("WEB-DL 720p RUS", 20, false),
            ("BDRip 1080p | Дубляж + Sub (Eng)", 20, true),
            ("BluRay 4K Rus", 10, true),
            ("WEB-DL 1080p RUS", 6, false),
            ("DVD 576p RUS", 20, false),
            ("WEB-DL 1080p ENG Sub Rus", 20, false),
            ("WEB-DL 1080p ENG Русский (субтитры)", 20, false),
            ("WEB-DL 1080p", 20, false),
            ("HDCAM 1080p RUS", 20, false),
            ("HD-TS 720p RUS", 20, false),
            ("WEB-DL 1080p | Русский звук из зала", 20, false),
            ("BDRip 1080p RUS | Антология", 20, false),
        ] {
            let item = TorznabItem {
                title: format!("Матрица / The Matrix (1999) {label}"),
                infohash: Some("a".repeat(40)),
                seeders,
                ..Default::default()
            };
            assert_eq!(suitable_release(&item, &details), expected, "{label}");
        }
    }

    #[tokio::test]
    async fn popular_shelf_uses_only_verified_movies_in_rank_order() {
        let catalog = TmdbCatalog::new("test-key".into(), "ru-RU".into(), None).unwrap();
        let template = DemoCatalog.details(MediaKind::Movie, 603).await.unwrap().summary;
        let ranked: Vec<_> = (1..=27)
            .map(|tmdb_id| TitleSummary {
                tmdb_id,
                ..template.clone()
            })
            .collect();
        let now = Instant::now();
        let mut verified: HashMap<_, _> = (4..=27).map(|id| (id, now)).collect();
        verified.insert(3, now - CONFIRMATION_TTL);
        let popular = PopularMovies::default();
        popular.publish(&ranked, &verified);
        let taste = UserTaste {
            excluded: HashSet::from([(MediaKind::Movie, 5)]),
            popular_movies: Some(popular.snapshot()),
            ..Default::default()
        };

        let preview = catalog
            .home_shelves(&[POPULAR_MOVIES_SHELF.into()], &taste)
            .await
            .unwrap();
        let first = catalog.shelf_page(POPULAR_MOVIES_SHELF, 1, &taste).await.unwrap();
        let next = catalog.shelf_page(POPULAR_MOVIES_SHELF, 2, &taste).await.unwrap();
        assert_eq!(preview[0].items, first.items);
        assert_eq!(
            first.items.iter().map(|t| t.tmdb_id).collect::<Vec<_>>(),
            std::iter::once(4).chain(6..=24).collect::<Vec<_>>()
        );
        assert!(first.has_more);
        assert_eq!(next.items.iter().map(|t| t.tmdb_id).collect::<Vec<_>>(), [25, 26, 27]);
        assert!(!next.has_more);

        popular.publish(&ranked, &HashMap::new());
        let empty = UserTaste {
            popular_movies: Some(popular.snapshot()),
            ..taste
        };
        let shelf = catalog.shelf_page(POPULAR_MOVIES_SHELF, 1, &empty).await.unwrap();
        assert!(shelf.items.is_empty() && !shelf.has_more);
    }
}
