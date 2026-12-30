//! Zero-disk YouTube trailer resolver and chunked HTTP streaming proxy.
//!
//! Never writes video bytes to disk. Resolves temporary progressive MP4 URLs
//! in memory via `yt-dlp` (bounded by a strict concurrency semaphore, hard
//! timeout with `kill_on_drop`, and a capped 200-entry RAM cache) and streams
//! upstream response chunks straight to the client through the configured proxy.
//! When `googlevideo.com` rejects direct HTTP fetches (e.g. HTTP 403), falls
//! back to piping `yt-dlp -o -` stdout straight through memory with the same
//! semaphore, timeout, and `kill_on_drop` bounds.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use kino_core::is_valid_youtube_key;
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, RwLock, Semaphore},
};
use url::Url;

use crate::error::AppError;

const MAX_CONCURRENT_RESOLVES: usize = 2;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(22);
const STREAM_TIMEOUT: Duration = Duration::from_secs(90);
const STREAM_CHUNK_BYTES: usize = 32 * 1024;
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

#[derive(Clone)]
enum CachedEntryValue {
    Url(ResolvedTrailer),
    PipeOnly,
    Miss,
}

struct CacheEntry {
    value: CachedEntryValue,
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

fn cache_insert(map: &mut HashMap<String, CacheEntry>, key: String, value: CachedEntryValue, ttl: Duration) {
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

async fn cache_get(key: &str) -> Option<CachedEntryValue> {
    let now = Instant::now();
    let guard = URL_CACHE.read().await;
    guard
        .get(key)
        .filter(|entry| entry.expires_at > now)
        .map(|entry| entry.value.clone())
}

async fn cache_put(key: &str, value: CachedEntryValue, ttl: Duration) {
    let mut guard = URL_CACHE.write().await;
    cache_insert(&mut guard, key.to_owned(), value, ttl);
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

fn ytdlp_base_command(proxy: Option<&str>) -> Command {
    let mut cmd = Command::new("yt-dlp");
    cmd.kill_on_drop(true)
        .arg("--no-config")
        .arg("--no-cache-dir")
        .arg("--no-playlist")
        .arg("--no-warnings")
        .arg("--socket-timeout")
        .arg("8")
        .arg("-f")
        .arg(FORMAT_SPEC);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--proxy").arg(p);
    }
    cmd
}

async fn resolve_with_ytdlp(key: &str, proxy: Option<&str>) -> Option<ResolvedTrailer> {
    let Ok(_permit) = tokio::time::timeout(Duration::from_secs(6), RESOLVE_GATE.acquire()).await else {
        tracing::warn!(key = key, "trailer resolve queue busy");
        return None;
    };
    let mut cmd = ytdlp_base_command(proxy);
    cmd.arg("--print")
        .arg("%(url)s")
        .arg("--print")
        .arg("%(http_headers)j")
        .arg(format!("https://www.youtube.com/watch?v={key}"));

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

struct PipeState {
    first: Option<Bytes>,
    stdout: ChildStdout,
    _child: Child,
    _permit: OwnedSemaphorePermit,
    deadline: Instant,
}

async fn serve_via_ytdlp_pipe(key: &str, proxy: Option<&str>) -> Result<Response, AppError> {
    let permit = tokio::time::timeout(Duration::from_secs(6), RESOLVE_GATE.clone().acquire_owned())
        .await
        .map_err(|_| AppError::new(StatusCode::TOO_MANY_REQUESTS, "trailer_busy", "Trailer stream busy"))?
        .map_err(|_| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, "trailer_gate", "Trailer gate closed"))?;

    let mut cmd = ytdlp_base_command(proxy);
    cmd.arg("--quiet")
        .arg("-o")
        .arg("-")
        .arg(format!("https://www.youtube.com/watch?v={key}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!(key = key, error = %e, "failed to spawn yt-dlp pipe");
        AppError::new(StatusCode::NOT_FOUND, "trailer_unavailable", "Trailer unavailable")
    })?;

    let Some(mut stdout) = child.stdout.take() else {
        tracing::warn!(key = key, "yt-dlp pipe missing stdout");
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "trailer_unavailable",
            "Trailer unavailable",
        ));
    };

    let mut first_buf = vec![0u8; STREAM_CHUNK_BYTES];
    let first_len = match tokio::time::timeout(RESOLVE_TIMEOUT, stdout.read(&mut first_buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        Ok(Ok(_)) => {
            tracing::warn!(key = key, "yt-dlp pipe returned empty stream");
            cache_put(key, CachedEntryValue::Miss, MISS_TTL).await;
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
        Ok(Err(e)) => {
            tracing::warn!(key = key, error = %e, "yt-dlp pipe read failed");
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
        Err(_) => {
            tracing::warn!(key = key, "yt-dlp pipe timed out before first byte");
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
    };
    first_buf.truncate(first_len);

    // Hold Child (kill_on_drop) and semaphore permit for the exact lifetime of the response stream.
    let state = PipeState {
        first: Some(Bytes::from(first_buf)),
        stdout,
        _child: child,
        _permit: permit,
        deadline: Instant::now() + STREAM_TIMEOUT,
    };

    let byte_stream = stream::unfold(state, |mut st| async move {
        if let Some(chunk) = st.first.take() {
            return Some((Ok::<Bytes, std::io::Error>(chunk), st));
        }
        if Instant::now() >= st.deadline {
            return None;
        }
        let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
        match tokio::time::timeout(Duration::from_secs(20), st.stdout.read(&mut buf)).await {
            Ok(Ok(0)) | Err(_) => None,
            Ok(Ok(n)) => {
                buf.truncate(n);
                Some((Ok(Bytes::from(buf)), st))
            }
            Ok(Err(e)) => Some((Err(e), st)),
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/mp4")
        .header(header::ACCEPT_RANGES, "none")
        .header(header::CACHE_CONTROL, "private, max-age=1800")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(byte_stream))
        .map_err(|_| {
            AppError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "trailer_response",
                "failed to build trailer response",
            )
        })
        .map(IntoResponse::into_response)
}

fn is_upstream_rejected(status: StatusCode) -> bool {
    status == StatusCode::FORBIDDEN || status == StatusCode::GONE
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

    let mut trailer = match cache_get(key).await {
        Some(CachedEntryValue::Miss) => {
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
        Some(CachedEntryValue::PipeOnly) => {
            return serve_via_ytdlp_pipe(key, proxy).await;
        }
        Some(CachedEntryValue::Url(t)) => t,
        None => match resolve_with_ytdlp(key, proxy).await {
            Some(t) => {
                cache_put(key, CachedEntryValue::Url(t.clone()), OK_TTL).await;
                t
            }
            None => {
                cache_put(key, CachedEntryValue::Miss, MISS_TTL).await;
                return Err(AppError::new(
                    StatusCode::NOT_FOUND,
                    "trailer_unavailable",
                    "Trailer unavailable",
                ));
            }
        },
    };

    let client = http_client_for(proxy).await?;
    let range = req_headers.get(header::RANGE);

    let mut upstream = fetch_upstream(&client, &trailer, range)
        .await
        .map_err(|_| AppError::new(StatusCode::BAD_GATEWAY, "trailer_upstream", "Trailer fetch failed"))?;

    // If a cached Google link expired early, refresh once cleanly.
    if is_upstream_rejected(upstream.status()) {
        if let Some(fresh) = resolve_with_ytdlp(key, proxy).await {
            trailer = fresh;
            cache_put(key, CachedEntryValue::Url(trailer.clone()), OK_TTL).await;
            upstream = fetch_upstream(&client, &trailer, range)
                .await
                .map_err(|_| AppError::new(StatusCode::BAD_GATEWAY, "trailer_upstream", "Trailer fetch failed"))?;
        } else {
            tracing::warn!(key = key, "falling back to yt-dlp pipe after upstream rejection");
            cache_put(key, CachedEntryValue::PipeOnly, OK_TTL).await;
            return serve_via_ytdlp_pipe(key, proxy).await;
        }
    }

    // Some googlevideo edges reject reqwest even on fresh URLs; stream straight via yt-dlp stdout.
    if is_upstream_rejected(upstream.status()) {
        tracing::warn!(
            key = key,
            status = %upstream.status(),
            "upstream googlevideo rejected trailer request; switching to zero-disk yt-dlp pipe"
        );
        cache_put(key, CachedEntryValue::PipeOnly, OK_TTL).await;
        return serve_via_ytdlp_pipe(key, proxy).await;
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
            cache_insert(
                &mut map,
                format!("k{i}"),
                CachedEntryValue::Miss,
                Duration::from_secs(60),
            );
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

    #[test]
    fn detects_upstream_rejection_statuses() {
        assert!(is_upstream_rejected(StatusCode::FORBIDDEN));
        assert!(is_upstream_rejected(StatusCode::GONE));
        assert!(!is_upstream_rejected(StatusCode::OK));
        assert!(!is_upstream_rejected(StatusCode::PARTIAL_CONTENT));
    }
}
