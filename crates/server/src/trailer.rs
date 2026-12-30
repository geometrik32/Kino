//! Zero-disk YouTube trailer streaming proxy (crisp 720p H.264, silent preview).
//!
//! Never writes video bytes to disk. Streams directly from `yt-dlp -o -` stdout
//! in memory through the configured proxy, bounded by a strict concurrency
//! semaphore, hard timeouts, `kill_on_drop(true)`, and a capped 200-entry miss
//! cache so unavailable keys do not repeatedly spawn `yt-dlp`.

use std::{
    collections::HashMap,
    process::Stdio,
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};

use axum::{
    body::{Body, Bytes},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use kino_core::is_valid_youtube_key;
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStdout, Command},
    sync::{OwnedSemaphorePermit, RwLock, Semaphore},
};

use crate::error::AppError;

const MAX_CONCURRENT_STREAMS: usize = 2;
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(20);
const STREAM_TIMEOUT: Duration = Duration::from_secs(90);
const STREAM_CHUNK_BYTES: usize = 32 * 1024;
const MAX_CACHE_ENTRIES: usize = 200;
const MISS_TTL: Duration = Duration::from_secs(5 * 60);
// Prefer crisp 720p H.264 MP4 video-only (plays natively across desktop/WebView,
// starts in ~9s with zero disk writes); fall back to 1080p H.264 or 360p MP4.
const FORMAT_SPEC: &str =
    "136/best[ext=mp4][vcodec^=avc1][height<=720][height>=480]/137/best[ext=mp4][vcodec^=avc1]/18";

static STREAM_GATE: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(MAX_CONCURRENT_STREAMS)));
static MISS_CACHE: LazyLock<RwLock<HashMap<String, Instant>>> = LazyLock::new(|| RwLock::new(HashMap::new()));

fn miss_cache_insert(map: &mut HashMap<String, Instant>, key: String, ttl: Duration) {
    let now = Instant::now();
    map.retain(|_, exp| *exp > now);
    if map.len() >= MAX_CACHE_ENTRIES {
        if let Some(earliest) = map.iter().min_by_key(|(_, exp)| **exp).map(|(k, _)| k.clone()) {
            map.remove(&earliest);
        }
    }
    map.insert(key, now + ttl);
}

async fn is_cached_miss(key: &str) -> bool {
    let now = Instant::now();
    MISS_CACHE.read().await.get(key).is_some_and(|exp| *exp > now)
}

async fn record_miss(key: &str) {
    let mut guard = MISS_CACHE.write().await;
    miss_cache_insert(&mut guard, key.to_owned(), MISS_TTL);
}

struct PipeState {
    first: Option<Bytes>,
    stdout: ChildStdout,
    _child: Child,
    _permit: OwnedSemaphorePermit,
    deadline: Instant,
}

/// Streams a clean silent 720p MP4 trailer directly through memory (never touches disk).
pub async fn serve(key: &str, proxy: Option<&str>, _req_headers: &HeaderMap) -> Result<Response, AppError> {
    if !is_valid_youtube_key(key) {
        return Err(AppError::new(
            StatusCode::BAD_REQUEST,
            "bad_trailer_key",
            "Invalid trailer key",
        ));
    }
    if is_cached_miss(key).await {
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "trailer_unavailable",
            "Trailer unavailable",
        ));
    }

    let permit = tokio::time::timeout(Duration::from_secs(6), STREAM_GATE.clone().acquire_owned())
        .await
        .map_err(|_| AppError::new(StatusCode::TOO_MANY_REQUESTS, "trailer_busy", "Trailer stream busy"))?
        .map_err(|_| AppError::new(StatusCode::INTERNAL_SERVER_ERROR, "trailer_gate", "Trailer gate closed"))?;

    let mut cmd = Command::new("yt-dlp");
    cmd.kill_on_drop(true)
        .arg("--no-config")
        .arg("--no-cache-dir")
        .arg("--no-playlist")
        .arg("--quiet")
        .arg("--no-warnings")
        .arg("--socket-timeout")
        .arg("8")
        .arg("-f")
        .arg(FORMAT_SPEC);
    if let Some(p) = proxy.filter(|s| !s.trim().is_empty()) {
        cmd.arg("--proxy").arg(p);
    }
    cmd.arg("-o")
        .arg("-")
        .arg(format!("https://www.youtube.com/watch?v={key}"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut child = cmd.spawn().map_err(|e| {
        tracing::warn!(key = key, error = %e, "failed to spawn yt-dlp trailer stream");
        AppError::new(StatusCode::NOT_FOUND, "trailer_unavailable", "Trailer unavailable")
    })?;

    let Some(mut stdout) = child.stdout.take() else {
        tracing::warn!(key = key, "yt-dlp trailer stream missing stdout");
        return Err(AppError::new(
            StatusCode::NOT_FOUND,
            "trailer_unavailable",
            "Trailer unavailable",
        ));
    };

    let mut first_buf = vec![0u8; STREAM_CHUNK_BYTES];
    let first_len = match tokio::time::timeout(FIRST_BYTE_TIMEOUT, stdout.read(&mut first_buf)).await {
        Ok(Ok(n)) if n > 0 => n,
        Ok(Ok(_)) => {
            tracing::warn!(key = key, "yt-dlp trailer stream returned empty output");
            record_miss(key).await;
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
        Ok(Err(e)) => {
            tracing::warn!(key = key, error = %e, "yt-dlp trailer stream read failed");
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
        Err(_) => {
            tracing::warn!(key = key, "yt-dlp trailer stream timed out before first byte");
            return Err(AppError::new(
                StatusCode::NOT_FOUND,
                "trailer_unavailable",
                "Trailer unavailable",
            ));
        }
    };
    first_buf.truncate(first_len);

    // Hold Child (kill_on_drop) and semaphore permit for the exact lifetime of the HTTP stream.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn miss_cache_evicts_when_capped() {
        let mut map = HashMap::new();
        for i in 0..=MAX_CACHE_ENTRIES {
            miss_cache_insert(&mut map, format!("k{i}"), Duration::from_secs(60));
        }
        assert_eq!(map.len(), MAX_CACHE_ENTRIES);
        assert!(map.contains_key(&format!("k{MAX_CACHE_ENTRIES}")));
    }

    #[test]
    fn format_spec_prefers_720p_avc1() {
        assert!(FORMAT_SPEC.starts_with("136/"));
        assert!(FORMAT_SPEC.contains("height<=720"));
        assert!(FORMAT_SPEC.ends_with("/18"));
    }
}
