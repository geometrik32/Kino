//! Zero-disk YouTube trailer resolver and chunked HTTP streaming proxy.
//!
//! Never writes video bytes to disk. Resolves temporary progressive MP4 URLs
//! in memory via `yt-dlp` (bounded by a strict concurrency semaphore, hard
//! timeout with `kill_on_drop`, and a capped 200-entry RAM cache) and streams
//! upstream response chunks straight to the client through the configured proxy.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use axum::{
    body::Body,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use kino_core::is_valid_youtube_key;
use tokio::{
    process::Command,
    sync::{RwLock, Semaphore},
};
use url::Url;

use crate::error::AppError;

const MAX_CONCURRENT_RESOLVES: usize = 2;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(22);
const MAX_CACHE_ENTRIES: usize = 200;
const OK_TTL: Duration = Duration::from_secs(60 * 60);
const MISS_TTL: Duration = Duration::from_secs(5 * 60);
const FORMAT_SPEC: &str =
    "22/best[ext=mp4][vcodec!=none][acodec!=none][height<=720]/best[ext=mp4][vcodec!=none][acodec!=none]/18";

#[derive(Clone)]
struct ResolvedTrailer {
    url: String,
    headers: Vec<(String, String)>,
}

struct CacheEntry {
    value: Option<ResolvedTrailer>,
    expires_at: Instant,
    inserted_at: Instant,
}

static RESOLVE_GATE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_RESOLVES)));
static URL_CACHE: LazyLock<RwLock<HashMap<String, CacheEntry>>> = LazyLock::new(|| RwLock::new(HashMap::new()));
static HTTP_CLIENTS: LazyLock<RwLock<HashMap<String, reqwest::Client>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

fn is_allowed_video_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    host == "googlevideo.com" || host.ends_with(".googlevideo.com")
}

fn cache_insert(map: &mut HashMap<String, CacheEntry>, key: String, value: Option<ResolvedTrailer>, ttl: Duration) {
    let now = Instant::now();
    map.retain(|_, v| v.expires_at > now);
    if map.len() >= MAX_CACHE_ENTRIES {
        if let Some(oldest) = map.iter().min_by_key(|(_, v)| v.inserted_at).map(|(k, _)| k.clone()) {
            map.remove(&oldest);
        }
    }
    map.insert(
        key,
        CacheEntry {
            value,
            expires_at: now + ttl,
            inserted_at: now,
        },
    );
}

async fn http_client_for(proxy: Option<&str>) -> Result<reqwest::Client, AppError> {
    let cache_key = proxy.unwrap_or("").to_owned();
    if let Some(c) = HTTP_CLIENTS.read().await.get(&cache_key) {
        return Ok(c.clone());
    }
    let mut builder = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(90))
        .redirect(reqwest::redirect::Policy::limited(4));
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        let px = reqwest::Proxy::all(p).map_err(|_| {
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "trailer_proxy",
                "invalid trailer proxy configuration",
            )
        })?;
        builder = builder.proxy(px);
    }
    let client = builder.build().map_err(|_| {
        AppError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "trailer_client",
            "failed to build trailer HTTP client",
        )
    })?;
    let mut w = HTTP_CLIENTS.write().await;
    Ok(w.entry(cache_key).or_insert_with(|| client.clone()).clone())
}

fn parse_ytdlp_output(stdout: &str) -> Option<ResolvedTrailer> {
    let mut lines = stdout.lines().map(str::trim);
    let url = lines.next()?.to_owned();
    if !is_allowed_video_url(&url) {
        return None;
    }
    let mut headers = Vec::new();
    if let Some(raw_hdrs) = lines.next().filter(|s| !s.is_empty() && *s != "NA") {
        if let Ok(map) = serde_json::from_str::<HashMap<String, String>>(raw_hdrs) {
            for name in ["User-Agent", "Accept", "Accept-Language", "Sec-Fetch-Mode"] {
                if let Some(val) = map.get(name).filter(|v| !v.is_empty()) {
                    headers.push((name.to_owned(), val.clone()));
                }
            }
        }
    }
    Some(ResolvedTrailer { url, headers })
}

async fn resolve_with_ytdlp(key: &str, proxy: Option<&str>) -> Option<ResolvedTrailer> {
    let Ok(_permit) = tokio::time::timeout(Duration::from_secs(6), RESOLVE_GATE.acquire()).await else {
        tracing::warn!(key = key, "trailer resolve queue busy");
        return None;
    };
    let mut cmd = Command::new("yt-dlp");
    cmd.kill_on_drop(true)
        .arg("--no-config")
        .arg("--no-cache-dir")
        .arg("--no-playlist")
        .arg("--no-warnings")
        .arg("--socket-timeout")
        .arg("8")
        .arg("--print")
        .arg("%(url)s")
        .arg("--print")
        .arg("%(http_headers)j")
        .arg("-f")
        .arg(FORMAT_SPEC);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--proxy").arg(p);
    }
    cmd.arg(format!("https://www.youtube.com/watch?v={key}"));

    let output = match tokio::time::timeout(RESOLVE_TIMEOUT, cmd.output()).await {
        Ok(Ok(o)) => o,
        Ok(Err(e)) => {
            tracing::warn!(key = key, error = %e, "failed to spawn yt-dlp");
            return None;
        }
        Err(_) => {
            tracing::warn!(key = key, "yt-dlp timed out resolving trailer");
            return None;
        }
    };
    if !output.status.success() {
        tracing::warn!(
            key = key,
            status = ?output.status.code(),
            stderr = %String::from_utf8_lossy(&output.stderr).trim(),
            "yt-dlp failed to resolve trailer"
        );
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let parsed = parse_ytdlp_output(&text);
    if parsed.is_none() {
        tracing::warn!(key = key, "yt-dlp output rejected or missing googlevideo URL");
    }
    parsed
}

async fn cached_resolve(key: &str, proxy: Option<&str>, force_refresh: bool) -> Option<ResolvedTrailer> {
    if !force_refresh {
        let now = Instant::now();
        let guard = URL_CACHE.read().await;
        if let Some(entry) = guard.get(key) {
            if entry.expires_at > now {
                return entry.value.clone();
            }
        }
    }
    let resolved = resolve_with_ytdlp(key, proxy).await;
    let ttl = if resolved.is_some() { OK_TTL } else { MISS_TTL };
    let mut guard = URL_CACHE.write().await;
    cache_insert(&mut guard, key.to_owned(), resolved.clone(), ttl);
    resolved
}

async fn fetch_upstream(
    client: &reqwest::Client,
    trailer: &ResolvedTrailer,
    range_header: Option<&HeaderValue>,
) -> Result<reqwest::Response, reqwest::Error> {
    let mut req = client.get(&trailer.url);
    for (name, val) in &trailer.headers {
        req = req.header(name.as_str(), val.as_str());
    }
    if let Some(r) = range_header {
        if let Ok(s) = r.to_str() {
            req = req.header(reqwest::header::RANGE, s);
        }
    }
    req.send().await
}

/// Streams a clean MP4 trailer directly through memory (never touches disk).
pub async fn serve(key: &str, proxy: Option<&str>, req_headers: &HeaderMap) -> Result<Response, AppError> {
    if !is_valid_youtube_key(key) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "bad_trailer_key",
            "Invalid trailer key",
        ));
    }
    let mut trailer = cached_resolve(key, proxy, false)
        .await
        .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "trailer_unavailable", "Trailer unavailable"))?;
    let client = http_client_for(proxy).await?;
    let range = req_headers.get(header::RANGE);

    let mut upstream = fetch_upstream(&client, &trailer, range)
        .await
        .map_err(|_| AppError::new(StatusCode::BAD_GATEWAY, "trailer_upstream", "Trailer fetch failed"))?;

    // If a cached Google link expired early, refresh once cleanly.
    if upstream.status() == StatusCode::FORBIDDEN || upstream.status() == StatusCode::GONE {
        trailer = cached_resolve(key, proxy, true)
            .await
            .ok_or_else(|| AppError::new(StatusCode::NOT_FOUND, "trailer_unavailable", "Trailer unavailable"))?;
        upstream = fetch_upstream(&client, &trailer, range)
            .await
            .map_err(|_| AppError::new(StatusCode::BAD_GATEWAY, "trailer_upstream", "Trailer fetch failed"))?;
    }

    let status = upstream.status();
    if !status.is_success() {
        tracing::warn!(key = key, status = %status, "upstream googlevideo rejected trailer request");
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "trailer_unavailable",
            "Trailer unavailable",
        ));
    }

    let ctype = upstream
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .filter(|s| s.starts_with("video/"))
        .unwrap_or("video/mp4")
        .to_owned();
    let content_len = upstream.headers().get(reqwest::header::CONTENT_LENGTH).cloned();
    let content_range = upstream.headers().get(reqwest::header::CONTENT_RANGE).cloned();

    let body = Body::from_stream(upstream.bytes_stream());
    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CACHE_CONTROL, "private, max-age=1800")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if let Some(len) = content_len {
        if let Ok(s) = len.to_str() {
            resp = resp.header(header::CONTENT_LENGTH, s);
        }
    }
    if let Some(cr) = content_range {
        if let Ok(s) = cr.to_str() {
            resp = resp.header(header::CONTENT_RANGE, s);
        }
    }
    resp.body(body)
        .map_err(|_| {
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "trailer_response",
                "failed to build trailer response",
            )
        })
        .map(IntoResponse::into_response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_only_https_googlevideo_hosts() {
        assert!(is_allowed_video_url(
            "https://rr1---sn-abcd.googlevideo.com/videoplayback?expire=1"
        ));
        assert!(is_allowed_video_url("https://googlevideo.com/videoplayback"));
        assert!(!is_allowed_video_url("http://rr1.googlevideo.com/videoplayback"));
        assert!(!is_allowed_video_url("https://evil.com/googlevideo.com"));
        assert!(!is_allowed_video_url("https://127.0.0.1/videoplayback"));
        assert!(!is_allowed_video_url("file:///etc/passwd"));
    }

    #[test]
    fn cache_evicts_oldest_when_capped() {
        let mut map = HashMap::new();
        for i in 0..=MAX_CACHE_ENTRIES {
            cache_insert(&mut map, format!("k{i}"), None, Duration::from_secs(60));
        }
        assert_eq!(map.len(), MAX_CACHE_ENTRIES);
        assert!(map.contains_key(&format!("k{MAX_CACHE_ENTRIES}")));
    }

    #[test]
    fn parses_ytdlp_url_and_headers_json() {
        let out = "https://rr3---sn-test.googlevideo.com/videoplayback?id=1\n{\"User-Agent\":\"Mozilla/5.0\",\"Accept\":\"*/*\",\"Evil\":\"x\"}\n";
        let t = parse_ytdlp_output(out).expect("should parse");
        assert!(t.url.starts_with("https://rr3---sn-test.googlevideo.com/"));
        assert_eq!(t.headers.len(), 2);
        assert_eq!(t.headers[0], ("User-Agent".into(), "Mozilla/5.0".into()));
        assert!(parse_ytdlp_output("https://evil.com/x\n{}\n").is_none());
    }
}
