//! TorrServer: streams a torrent file over HTTP while it downloads.

use kino_core::{StreamPhase, StreamProgress};
use serde::Deserialize;
use serde_json::json;

use super::{files::FileEntry, Source};

#[derive(Clone)]
pub struct TorrServer {
    http: reqwest::Client,
    base: String,
    auth: Option<(String, String)>,
}

/// Deserializes `null` (common for Go `nil` slices in TorrServer JSON) as `T::default()`.
fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
struct Status {
    #[serde(default, deserialize_with = "null_as_default")]
    hash: String,
    #[serde(default, deserialize_with = "null_as_default")]
    file_stats: Vec<FileStat>,
}

/// What TorrServer reports about a torrent (`POST /torrents {"action":"get"}`).
#[derive(Debug, Default, Deserialize)]
struct Stats {
    /// 0 added, 1 getting the file list, 2 preloading, 3 working, 4 closed, 5 in the database.
    #[serde(default, deserialize_with = "null_as_default")]
    stat: i32,
    #[serde(default, deserialize_with = "null_as_default")]
    active_peers: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    connected_seeders: u32,
    #[serde(default, deserialize_with = "null_as_default")]
    download_speed: f64,
    #[serde(default, deserialize_with = "null_as_default")]
    preloaded_bytes: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    preload_size: u64,
    #[serde(default, deserialize_with = "null_as_default")]
    file_stats: Vec<FileStat>,
}

impl Stats {
    fn progress(self) -> StreamProgress {
        let phase = match self.stat {
            // Still looking for peers and for the list of files.
            0 | 1 => StreamPhase::Connecting,
            _ if self.file_stats.is_empty() => StreamPhase::Connecting,
            2 | 3 if self.preload_size > 0 && self.preloaded_bytes >= self.preload_size => StreamPhase::Ready,
            2 | 3 => StreamPhase::Buffering,
            _ => StreamPhase::Connecting,
        };
        StreamProgress {
            phase,
            loaded_bytes: self.preloaded_bytes,
            needed_bytes: self.preload_size,
            peers: self.active_peers,
            seeders: self.connected_seeders,
            speed_bps: self.download_speed.max(0.0) as u64,
        }
    }
}

#[derive(Debug, Deserialize)]
struct FileStat {
    id: i32,
    #[serde(default, deserialize_with = "null_as_default")]
    path: String,
    #[serde(default, deserialize_with = "null_as_default")]
    length: u64,
}

impl TorrServer {
    pub fn new(base: &str, auth: Option<(String, String)>) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: base.trim_end_matches('/').to_owned(),
            auth,
        }
    }

    fn req(&self, r: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.auth {
            Some((u, p)) => r.basic_auth(u, Some(p)),
            None => r,
        }
    }

    /// Adds the torrent (from its `.torrent` when we have it) and waits until
    /// TorrServer knows the file list, which needs the metadata from peers.
    pub async fn add(&self, src: &Source) -> Result<Vec<FileEntry>, reqwest::Error> {
        // Re-uploading a torrent that is already active in RAM can wedge TorrServer.
        if let Some(hash) = src.infohash.as_deref().filter(|h| !h.is_empty()) {
            if let Ok(resp) = self
                .req(self.http.post(format!("{}/torrents", self.base)))
                .json(&json!({ "action": "get", "hash": hash }))
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await
            {
                if resp.status().is_success() {
                    if let Ok(s) = resp.json::<Stats>().await {
                        if matches!(s.stat, 1..=3) && !s.file_stats.is_empty() {
                            return Ok(entries(s.file_stats));
                        }
                    }
                }
            }
        }
        let status: Status = match &src.torrent {
            Some(bytes) => {
                let part = reqwest::multipart::Part::bytes(bytes.clone()).file_name("release.torrent");
                // Omit `save`: TorrServer's `/torrent/upload` treats any non-empty value (even "false") as true.
                let form = reqwest::multipart::Form::new()
                    .part("file", part)
                    .text("title", src.title.clone());
                self.req(self.http.post(format!("{}/torrent/upload", self.base)))
                    .multipart(form)
                    .timeout(std::time::Duration::from_secs(30))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?
            }
            None => {
                let raw_link = src
                    .magnet
                    .clone()
                    .unwrap_or_else(|| format!("magnet:?xt=urn:btih:{}", src.key));
                let link = enrich_magnet(&raw_link);
                self.req(self.http.post(format!("{}/torrents", self.base)))
                    .json(&json!({ "action": "add", "link": link, "title": src.title, "save_to_db": false }))
                    .timeout(std::time::Duration::from_secs(30))
                    .send()
                    .await?
                    .error_for_status()?
                    .json()
                    .await?
            }
        };
        let hash = if status.hash.is_empty() {
            src.infohash.clone().unwrap_or_default()
        } else {
            status.hash
        };
        if !status.file_stats.is_empty() {
            return Ok(entries(status.file_stats));
        }
        for _ in 0..40 {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            let s: Status = self
                .req(self.http.post(format!("{}/torrents", self.base)))
                .json(&json!({ "action": "get", "hash": hash }))
                .timeout(std::time::Duration::from_secs(5))
                .send()
                .await?
                .error_for_status()?
                .json()
                .await?;
            if !s.file_stats.is_empty() {
                return Ok(entries(s.file_stats));
            }
        }
        Ok(Vec::new())
    }

    /// How far the torrent is from playing: peers found, first part loaded.
    /// A torrent TorrServer does not know yet is "connecting".
    pub async fn progress(&self, hash: &str) -> Result<StreamProgress, reqwest::Error> {
        let resp = self
            .req(self.http.post(format!("{}/torrents", self.base)))
            .json(&json!({ "action": "get", "hash": hash }))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await?;
        if !resp.status().is_success() {
            return Ok(StreamProgress::default());
        }
        Ok(resp.json::<Stats>().await?.progress())
    }

    /// Requests TorrServer to preload the start of a file and returns whether
    /// it finished answering before `timeout`.
    pub async fn preload_once(&self, hash: &str, index: i32, timeout: std::time::Duration) -> bool {
        let url = format!("{}/stream/video?link={hash}&index={index}&preload", self.base);
        self.get(&url).timeout(timeout).send().await.is_ok()
    }

    /// Stops and unloads an active torrent session from TorrServer RAM without touching saved entries.
    pub async fn drop_torrent(&self, hash: &str) {
        if hash.is_empty() {
            return;
        }
        let _ = self
            .req(self.http.post(format!("{}/torrents", self.base)))
            .json(&json!({ "action": "drop", "hash": hash }))
            .timeout(std::time::Duration::from_secs(5))
            .send()
            .await;
    }

    /// Preloads a specific byte window (`[start .. start + len)`) in TorrServer so
    /// resuming from a pause cache finds the continuation pieces already in RAM.
    pub async fn warm_up_range(&self, hash: &str, index: i32, start: u64, len: u64) {
        if len == 0 {
            return;
        }
        let end = start.saturating_add(len - 1);
        let url = self.stream_url(hash, index);
        let req = self
            .get(&url)
            .header(reqwest::header::RANGE, format!("bytes={start}-{end}"))
            .timeout(std::time::Duration::from_secs(45));
        let Ok(resp) = req.send().await else {
            return;
        };
        if !resp.status().is_success() {
            return;
        }
        use futures_util::StreamExt;
        let mut stream = resp.bytes_stream();
        let mut read = 0u64;
        while let Some(Ok(chunk)) = stream.next().await {
            read = read.saturating_add(chunk.len() as u64);
            if read >= len {
                break;
            }
        }
    }

    /// URL of the raw file stream (supports Range).
    pub fn stream_url(&self, infohash: &str, index: i32) -> String {
        format!("{}/stream/video?link={infohash}&index={index}&play", self.base)
    }

    /// The same URL with the credentials inside, for ffmpeg.
    pub fn stream_url_for_ffmpeg(&self, infohash: &str, index: i32) -> String {
        let url = self.stream_url(infohash, index);
        match (&self.auth, url::Url::parse(&url)) {
            (Some((u, p)), Ok(mut parsed)) => {
                let _ = parsed.set_username(u);
                let _ = parsed.set_password(Some(p));
                parsed.to_string()
            }
            _ => url,
        }
    }

    /// Request for the stream, with credentials.
    pub fn get(&self, url: &str) -> reqwest::RequestBuilder {
        self.req(self.http.get(url))
    }

    /// HEAD request for the stream, with credentials.
    pub fn head(&self, url: &str) -> reqwest::RequestBuilder {
        self.req(self.http.head(url))
    }
}

/// Public trackers appended when a magnet link arrives without any `tr=` entries.
const FALLBACK_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://opentor.net:6969",
    "udp://open.demonii.com:1337/announce",
    "udp://tracker.bitsearch.to:1337/announce",
    "udp://tracker.dler.com:6969/announce",
    "udp://tracker.qu.ax:6969/announce",
    "http://tracker.grepler.com:6969/announce",
    "http://bt.okmp3.ru:2710/announce",
];

fn enrich_magnet(link: &str) -> String {
    let lower = link.to_ascii_lowercase();
    if !lower.starts_with("magnet:?") || lower.contains("&tr=") || lower.contains("?tr=") {
        return link.to_owned();
    }
    let mut out = String::with_capacity(link.len() + 512);
    out.push_str(link);
    for tr in FALLBACK_TRACKERS {
        out.push_str("&tr=");
        for chunk in url::form_urlencoded::byte_serialize(tr.as_bytes()) {
            out.push_str(chunk);
        }
    }
    out
}

fn entries(stats: Vec<FileStat>) -> Vec<FileEntry> {
    stats
        .into_iter()
        .map(|f| FileEntry {
            index: f.id,
            path: f.path,
            length: f.length,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(json: serde_json::Value) -> StreamProgress {
        serde_json::from_value::<Stats>(json).unwrap().progress()
    }

    #[test]
    fn maps_torrserver_states() {
        let files = json!([{ "id": 1, "path": "a.mkv", "length": 10 }]);
        // Looking for the file list.
        let p = stats(json!({ "stat": 1, "active_peers": 2, "connected_seeders": 1, "download_speed": 0.0 }));
        assert_eq!((p.phase, p.peers, p.seeders), (StreamPhase::Connecting, 2, 1));
        // Preloading: 8 of 32 MB.
        let p = stats(json!({
            "stat": 2, "file_stats": files, "preloaded_bytes": 8 << 20, "preload_size": 32 << 20,
            "download_speed": 2_500_000.5, "active_peers": 9
        }));
        assert_eq!(p.phase, StreamPhase::Buffering);
        assert_eq!(p.percent(), Some(25));
        assert_eq!(p.speed_bps, 2_500_000);
        // Preload finished.
        let p = stats(json!({ "stat": 3, "file_stats": files, "preloaded_bytes": 33 << 20, "preload_size": 32 << 20 }));
        assert_eq!(p.phase, StreamPhase::Ready);
        // Working, but no preload amount reported: loading, percentage unknown.
        let p = stats(json!({ "stat": 3, "file_stats": files }));
        assert_eq!((p.phase, p.percent()), (StreamPhase::Buffering, None));
        // Extra fields are ignored, missing ones are zero.
        assert_eq!(
            stats(json!({ "hash": "x", "title": "y" })).phase,
            StreamPhase::Connecting
        );
        // Go nil slices arrive as explicit JSON null and must not fail decoding.
        assert_eq!(
            stats(json!({ "stat": 1, "file_stats": null, "active_peers": null })).phase,
            StreamPhase::Connecting
        );
        let st: Status = serde_json::from_value(json!({ "hash": "abc", "file_stats": null })).unwrap();
        assert!(st.file_stats.is_empty());
    }

    #[test]
    fn enrich_magnet_adds_trackers_only_when_missing() {
        let bare = "magnet:?xt=urn:btih:DF6E86E8C70D85B8062E85D6E0A6702521B2E69C";
        let enriched = enrich_magnet(bare);
        assert!(enriched.starts_with(bare));
        assert!(enriched.contains("&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce"));
        assert!(enriched.contains("&tr=udp%3A%2F%2Fopen.stealth.si%3A80%2Fannounce"));

        let with_tracker =
            "magnet:?xt=urn:btih:2f46d80415bc5ea3906c89c6607bcd7e464689d5&tr=http%3A%2F%2Fbt2.t-ru.org%2Fann";
        assert_eq!(enrich_magnet(with_tracker), with_tracker);

        let with_query_tracker = "magnet:?tr=udp%3A%2F%2Fexample.com%3A6969&xt=urn:btih:abc";
        assert_eq!(enrich_magnet(with_query_tracker), with_query_tracker);

        let non_magnet = "https://example.com/file.torrent";
        assert_eq!(enrich_magnet(non_magnet), non_magnet);
    }
}
