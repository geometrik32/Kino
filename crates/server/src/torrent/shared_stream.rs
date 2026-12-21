//! Shared in-memory fragmented-MP4 transcode broadcaster for Watch Party rooms.
//!
//! Keeps up to [`MAX_SHARED_ROOMS`] (4) concurrent rooms in RAM, each with a
//! bounded [`ROOM_RING_MAX_BYTES`] (64 MiB) ring buffer of parsed `(moof, mdat)`
//! fragments. All participants in a room receive the exact same encoded video
//! stream from one `ffmpeg` process, and latecomers or reconnecting viewers
//! attach directly to the live ring buffer with `tfdt` rebased to `0` so their
//! `<video>` / native player starts immediately with exact millisecond sync.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use axum::body::Bytes;
use futures_util::StreamExt;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use super::{
    ffmpeg::{self, HwAccel},
    fmp4,
};

/// Maximum concurrent shared room buffers kept in RAM (4 simultaneous films = 256 MiB peak).
pub const MAX_SHARED_ROOMS: usize = 4;
/// Maximum ring-buffer bytes retained in RAM per active Watch Party room (64 MiB).
pub const ROOM_RING_MAX_BYTES: usize = 64 * 1024 * 1024;
/// Pause reading `ffmpeg` stdout once the write head is this far ahead of the furthest reader.
const MAX_AHEAD_OF_READERS_BYTES: usize = 48 * 1024 * 1024;
/// Keep a room's shared buffer warm across brief reconnects when active readers drop to 0.
const IDLE_NO_READERS_TTL: Duration = Duration::from_secs(30);
/// Maximum time a single reader may stall without reading before its HTTP connection is closed.
const READER_IDLE_TIMEOUT: Duration = Duration::from_secs(540);
/// Maximum cached solo keyframe start-PTS lookups kept in memory.
const MAX_PTS_CACHE_ENTRIES: usize = 256;

#[derive(Clone)]
struct BufferedFragment {
    seq: u64,
    moof: Bytes,
    mdat: Bytes,
    track_dts: Vec<(u32, u64)>,
    start_sec: f64,
    end_sec: f64,
}

impl BufferedFragment {
    fn byte_len(&self) -> usize {
        self.moof.len() + self.mdat.len()
    }
}

struct RingState {
    init_bytes: Option<Bytes>,
    primary_track: Option<(u32, u32)>,
    fragments: VecDeque<BufferedFragment>,
    ring_bytes: usize,
    total_produced_bytes: u64,
    next_seq: u64,
    eof: bool,
    error: Option<String>,
    last_access: Instant,
    reader_progress: HashMap<u64, u64>,
    next_reader_id: u64,
}

impl RingState {
    fn new() -> Self {
        Self {
            init_bytes: None,
            primary_track: None,
            fragments: VecDeque::new(),
            ring_bytes: 0,
            total_produced_bytes: 0,
            next_seq: 0,
            eof: false,
            error: None,
            last_access: Instant::now(),
            reader_progress: HashMap::new(),
            next_reader_id: 1,
        }
    }

    fn covers_timestamp(&self, actual_base_sec: f64, target_sec: f64) -> bool {
        if self.error.is_some() {
            return false;
        }
        let Some(first) = self.fragments.front() else {
            return (target_sec - actual_base_sec).abs() <= 12.0;
        };
        let last_end = self
            .fragments
            .back()
            .map_or(first.end_sec, |f| f.end_sec.max(first.end_sec));
        target_sec + 3.0 >= first.start_sec && target_sec <= last_end + 12.0
    }

    fn pick_start_fragment(&self, actual_base_sec: f64, requested_sec: f64) -> Option<(u64, f64, HashMap<u32, i128>)> {
        let first = self.fragments.front()?;
        // If the very first fragment of the stream is still in the 64 MiB ring and close to requested_sec,
        // stream from seq 0 without patching when requested_sec is near base_start.
        if first.seq == 0 && requested_sec <= actual_base_sec + 2.5 {
            return Some((0, actual_base_sec, HashMap::new()));
        }
        // Otherwise pick the latest fragment at or just before `requested_sec` and rebase its `tfdt` to 0.
        let chosen = self
            .fragments
            .iter()
            .rev()
            .find(|f| f.start_sec <= requested_sec + 0.5)
            .unwrap_or(first);
        let mut deltas = HashMap::with_capacity(chosen.track_dts.len());
        for &(tid, base_dts) in &chosen.track_dts {
            deltas.insert(tid, -i128::from(base_dts));
        }
        Some((chosen.seq, chosen.start_sec, deltas))
    }

    fn furthest_reader_bytes(&self) -> Option<u64> {
        self.reader_progress.values().copied().max()
    }
}

struct SharedSession {
    room_id: String,
    infohash: String,
    file_index: i32,
    audio: i32,
    copy_video: bool,
    downscale_1080p: bool,
    requested_start_sec: u64,
    actual_start_sec: f64,
    state: Mutex<RingState>,
    notify: Notify,
    active_readers: AtomicUsize,
}

impl SharedSession {
    fn matches_source(&self, infohash: &str, file_index: i32, audio: i32, copy_video: bool, downscale: bool) -> bool {
        self.infohash.eq_ignore_ascii_case(infohash)
            && self.file_index == file_index
            && self.audio == audio
            && self.copy_video == copy_video
            && self.downscale_1080p == downscale
    }
}

#[derive(Clone, Default)]
pub struct SharedStreamHub {
    inner: Arc<HubInner>,
}

type PtsCacheKey = (String, i32, u64);

#[derive(Default)]
struct HubInner {
    sessions: Mutex<HashMap<String, Arc<SharedSession>>>,
    creation_lock: tokio::sync::Mutex<()>,
    pts_cache: Mutex<VecDeque<(PtsCacheKey, f64)>>,
}

pub struct SharedStreamSubscription {
    pub actual_start_sec: f64,
    pub rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

pub struct SharedTranscodeParams<'a> {
    pub room_id: &'a str,
    pub infohash: &'a str,
    pub file_index: i32,
    pub input: &'a str,
    pub start_sec: u64,
    pub audio: i32,
    pub copy_video: bool,
    pub downscale_1080p: bool,
    pub hw: HwAccel,
    pub ffmpeg_bin: &'a str,
    pub transcodes_sem: Arc<Semaphore>,
}

impl SharedStreamHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Immediately drops a room's shared transcode session and frees its 64 MiB RAM buffer.
    pub fn close_room(&self, room_id: &str) {
        let removed = {
            let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(room_id)
        };
        if let Some(sess) = removed {
            {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                st.eof = true;
                st.fragments.clear();
                st.ring_bytes = 0;
            }
            sess.notify.notify_waiters();
            tracing::info!(
                room_id = %sess.room_id,
                infohash = %sess.infohash,
                file_index = sess.file_index,
                "shared stream buffer released on room close"
            );
        }
    }

    /// Resolves (and caches in memory) the exact source start timestamp (`actual_start_sec`)
    /// for a solo or shared transcoded stream so client clocks never drift by keyframe distance.
    pub async fn resolve_start_meta(&self, p: &SharedTranscodeParams<'_>) -> f64 {
        if !p.room_id.is_empty() {
            if let Some(existing) = self.find_reusable_session(p) {
                let st = existing.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some((_, start_sec, _)) = st.pick_start_fragment(existing.actual_start_sec, p.start_sec as f64) {
                    return start_sec;
                }
                return existing.actual_start_sec;
            }
        }
        self.cached_or_probe_pts(
            p.ffmpeg_bin,
            p.input,
            p.infohash,
            p.file_index,
            p.start_sec,
            p.copy_video,
        )
        .await
    }

    async fn cached_or_probe_pts(
        &self,
        ffmpeg_bin: &str,
        input: &str,
        infohash: &str,
        file_index: i32,
        start_sec: u64,
        copy_video: bool,
    ) -> f64 {
        if !copy_video || start_sec == 0 {
            return start_sec as f64;
        }
        let key = (infohash.to_ascii_lowercase(), file_index, start_sec);
        {
            let guard = self.inner.pts_cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, val)) = guard.iter().find(|(k, _)| k == &key) {
                return *val;
            }
        }
        let probed = ffmpeg::resolve_actual_start_sec(ffmpeg_bin, input, start_sec, copy_video).await;
        {
            let mut guard = self.inner.pts_cache.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.iter().any(|(k, _)| k == &key) {
                if guard.len() >= MAX_PTS_CACHE_ENTRIES {
                    guard.pop_front();
                }
                guard.push_back((key, probed));
            }
        }
        probed
    }

    fn find_reusable_session(&self, p: &SharedTranscodeParams<'_>) -> Option<Arc<SharedSession>> {
        let map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let sess = map.get(p.room_id)?;
        if !sess.matches_source(p.infohash, p.file_index, p.audio, p.copy_video, p.downscale_1080p) {
            return None;
        }
        let st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
        st.covers_timestamp(sess.actual_start_sec, p.start_sec as f64)
            .then(|| Arc::clone(sess))
    }

    /// Attaches a viewer to the room's shared 64 MiB ring buffer, spawning the room's single
    /// `ffmpeg` transcode session if none covers `p.start_sec`.
    pub async fn subscribe(&self, p: SharedTranscodeParams<'_>) -> Result<SharedStreamSubscription, String> {
        let sess = if let Some(existing) = self.find_reusable_session(&p) {
            tracing::info!(
                room_id = %p.room_id,
                infohash = %p.infohash,
                file_index = p.file_index,
                audio = p.audio,
                requested_start = p.start_sec,
                base_actual_start = existing.actual_start_sec,
                active_readers = existing.active_readers.load(Ordering::Relaxed) + 1,
                "viewer attached to existing shared room stream buffer"
            );
            existing
        } else {
            let _guard = self.inner.creation_lock.lock().await;
            if let Some(existing) = self.find_reusable_session(&p) {
                existing
            } else {
                self.create_session(&p).await?
            }
        };

        self.spawn_reader(sess, p.start_sec as f64).await
    }

    async fn create_session(&self, p: &SharedTranscodeParams<'_>) -> Result<Arc<SharedSession>, String> {
        // Evict any existing session for this room first so its permit & 64 MiB buffer are freed before acquiring a new one.
        self.close_room(p.room_id);
        self.prune_capacity_for_new_room()?;

        let permit: OwnedSemaphorePermit =
            tokio::time::timeout(Duration::from_secs(10), Arc::clone(&p.transcodes_sem).acquire_owned())
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| "Сервер уже перекодирует другие видео, попробуйте позже".to_owned())?;

        let actual_start_sec = self
            .cached_or_probe_pts(
                p.ffmpeg_bin,
                p.input,
                p.infohash,
                p.file_index,
                p.start_sec,
                p.copy_video,
            )
            .await;

        let args = ffmpeg::transcode_args_scaled(p.input, p.start_sec, p.audio, p.copy_video, p.downscale_1080p, p.hw);
        let mut child = ffmpeg::spawn(p.ffmpeg_bin, &args).map_err(|e| {
            tracing::error!(error = %e, room_id = %p.room_id, "shared ffmpeg failed to spawn");
            "Перекодирование недоступно".to_owned()
        })?;
        let out = child
            .stdout
            .take()
            .ok_or_else(|| "Перекодирование недоступно".to_owned())?;
        let stderr_handle = child.stderr.take().map(|mut err| {
            tokio::spawn(async move {
                use tokio::io::AsyncReadExt;
                let mut buf = Vec::new();
                let mut limited = (&mut err).take(4096);
                let _ = limited.read_to_end(&mut buf).await;
                String::from_utf8_lossy(&buf).trim().to_owned()
            })
        });

        let sess = Arc::new(SharedSession {
            room_id: p.room_id.to_owned(),
            infohash: p.infohash.to_ascii_lowercase(),
            file_index: p.file_index,
            audio: p.audio,
            copy_video: p.copy_video,
            downscale_1080p: p.downscale_1080p,
            requested_start_sec: p.start_sec,
            actual_start_sec,
            state: Mutex::new(RingState::new()),
            notify: Notify::new(),
            active_readers: AtomicUsize::new(0),
        });

        {
            let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(p.room_id.to_owned(), Arc::clone(&sess));
        }

        tracing::info!(
            room_id = %sess.room_id,
            infohash = %sess.infohash,
            file_index = sess.file_index,
            audio = sess.audio,
            copy_video = sess.copy_video,
            downscale_1080p = sess.downscale_1080p,
            requested_start = sess.requested_start_sec,
            actual_start_sec = sess.actual_start_sec,
            max_ring_mb = ROOM_RING_MAX_BYTES / (1024 * 1024),
            "started shared room transcode session"
        );

        let hub = self.clone();
        let sess_bg = Arc::clone(&sess);
        tokio::spawn(async move {
            let _keep = permit;
            run_producer(hub, sess_bg, child, out, stderr_handle).await;
        });

        Ok(sess)
    }

    fn prune_capacity_for_new_room(&self) -> Result<(), String> {
        let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        // Drop dead/EOF sessions first.
        map.retain(|_, s| {
            let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            !(st.eof && s.active_readers.load(Ordering::Relaxed) == 0) && st.error.is_none()
        });
        if map.len() < MAX_SHARED_ROOMS {
            return Ok(());
        }
        // Evict the oldest room that currently has 0 active readers.
        let idle_victim = map
            .iter()
            .filter(|(_, s)| s.active_readers.load(Ordering::Relaxed) == 0)
            .min_by_key(|(_, s)| s.state.lock().unwrap_or_else(|e| e.into_inner()).last_access)
            .map(|(k, _)| k.clone());
        if let Some(victim) = idle_victim {
            if let Some(removed) = map.remove(&victim) {
                removed.notify.notify_waiters();
                tracing::info!(room_id = %victim, "evicted idle shared stream buffer to stay within 4-room RAM limit");
            }
            return Ok(());
        }
        Err("Достигнут лимит одновременных комнат перекодирования (4 фильма)".to_owned())
    }

    async fn spawn_reader(
        &self,
        sess: Arc<SharedSession>,
        requested_sec: f64,
    ) -> Result<SharedStreamSubscription, String> {
        // Wait until `init_bytes` + at least the first fragment arrive (up to 55s on cold torrent connect).
        let deadline = Instant::now() + Duration::from_secs(55);
        let (init_bytes, mut next_seq, actual_start_sec, deltas, reader_id) = loop {
            let notified = sess.notify.notified();
            {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_access = Instant::now();
                if let Some(ref err) = st.error {
                    return Err(err.clone());
                }
                if let Some(init) = st.init_bytes.clone() {
                    if let Some((start_seq, start_sec, deltas)) =
                        st.pick_start_fragment(sess.actual_start_sec, requested_sec)
                    {
                        let rid = st.next_reader_id;
                        st.next_reader_id = st.next_reader_id.wrapping_add(1);
                        let prod = st.total_produced_bytes;
                        st.reader_progress.insert(rid, prod);
                        break (init, start_seq, start_sec, deltas, rid);
                    }
                    if st.eof {
                        return Err("Не удалось запустить видео".to_owned());
                    }
                } else if st.eof {
                    return Err("Не удалось запустить видео".to_owned());
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("Поток не отвечает. Попробуйте другую раздачу или «Скачать заранее».".to_owned());
            }
            if tokio::time::timeout(deadline - now, notified).await.is_err() {
                return Err("Поток не отвечает. Попробуйте другую раздачу или «Скачать заранее».".to_owned());
            }
        };

        sess.active_readers.fetch_add(1, Ordering::Relaxed);
        sess.notify.notify_waiters();

        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(16);
        tokio::spawn(async move {
            struct ReaderGuard {
                sess: Arc<SharedSession>,
                reader_id: u64,
            }
            impl Drop for ReaderGuard {
                fn drop(&mut self) {
                    self.sess.active_readers.fetch_sub(1, Ordering::Relaxed);
                    let mut st = self.sess.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.last_access = Instant::now();
                    st.reader_progress.remove(&self.reader_id);
                    drop(st);
                    self.sess.notify.notify_waiters();
                }
            }
            let _guard = ReaderGuard {
                sess: Arc::clone(&sess),
                reader_id,
            };

            if tokio::time::timeout(READER_IDLE_TIMEOUT, tx.send(Ok(init_bytes)))
                .await
                .is_err()
            {
                return;
            }

            let mut local_seq: u32 = 0;
            let needs_patch = !deltas.is_empty();

            loop {
                let notified = sess.notify.notified();
                let next_frag = {
                    let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.last_access = Instant::now();
                    if let Some(first) = st.fragments.front() {
                        if next_seq < first.seq {
                            // Reader paused longer than the entire 64 MiB window while others kept watching;
                            // close cleanly so the client resyncs at the live room position.
                            tracing::warn!(
                                room_id = %sess.room_id,
                                reader_seq = next_seq,
                                oldest_ring_seq = first.seq,
                                "shared stream reader fell behind 64 MiB ring buffer; closing for resync"
                            );
                            return;
                        }
                    }
                    let found = st.fragments.iter().find(|f| f.seq == next_seq).cloned();
                    if found.is_some() {
                        let cur_prod = st.total_produced_bytes;
                        st.reader_progress.insert(reader_id, cur_prod);
                    } else if st.eof || st.error.is_some() {
                        return;
                    }
                    found
                };

                if let Some(frag) = next_frag {
                    next_seq = frag.seq + 1;
                    sess.notify.notify_waiters();
                    let moof_out = if needs_patch {
                        local_seq = local_seq.saturating_add(1);
                        let mut patched = frag.moof.to_vec();
                        if fmp4::patch_moof(&mut patched, local_seq, &deltas).is_err() {
                            return;
                        }
                        Bytes::from(patched)
                    } else {
                        frag.moof
                    };
                    let send_moof = tokio::select! {
                        biased;
                        _ = tx.closed() => Err(()),
                        res = tokio::time::timeout(READER_IDLE_TIMEOUT, tx.send(Ok(moof_out))) => {
                            match res {
                                Ok(Ok(())) => Ok(()),
                                _ => Err(()),
                            }
                        }
                    };
                    if send_moof.is_err() {
                        return;
                    }
                    let send_mdat = tokio::select! {
                        biased;
                        _ = tx.closed() => Err(()),
                        res = tokio::time::timeout(READER_IDLE_TIMEOUT, tx.send(Ok(frag.mdat))) => {
                            match res {
                                Ok(Ok(())) => Ok(()),
                                _ => Err(()),
                            }
                        }
                    };
                    if send_mdat.is_err() {
                        return;
                    }
                } else {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => return,
                        _ = notified => {}
                    }
                }
            }
        });

        Ok(SharedStreamSubscription { actual_start_sec, rx })
    }
}

async fn run_producer(
    hub: SharedStreamHub,
    sess: Arc<SharedSession>,
    mut child: tokio::process::Child,
    out: tokio::process::ChildStdout,
    stderr_handle: Option<tokio::task::JoinHandle<String>>,
) {
    let mut reader = tokio_util::io::ReaderStream::new(out);
    let mut boxes = fmp4::BoxStreamReader::default();
    let mut init_accum: Vec<u8> = Vec::new();
    let mut init_done = false;
    let mut pending_moof: Option<Vec<u8>> = None;
    let mut idle_since: Option<Instant> = None;

    'produce: loop {
        // Apply flow control when all readers are paused so we never overwrite unread ring data,
        // and shut down if 0 readers remain past `IDLE_NO_READERS_TTL`.
        loop {
            let notified = sess.notify.notified();
            let readers = sess.active_readers.load(Ordering::Relaxed);
            let should_pause = {
                let st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.eof && st.fragments.is_empty() {
                    // Closed explicitly via `close_room`.
                    break 'produce;
                }
                if readers > 0 {
                    idle_since = None;
                    st.furthest_reader_bytes().is_some_and(|furthest| {
                        st.total_produced_bytes.saturating_sub(furthest) >= MAX_AHEAD_OF_READERS_BYTES as u64
                    })
                } else {
                    let since = *idle_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= IDLE_NO_READERS_TTL {
                        tracing::info!(
                            room_id = %sess.room_id,
                            "stopping idle shared transcode session with no active viewers"
                        );
                        break 'produce;
                    }
                    st.ring_bytes >= MAX_AHEAD_OF_READERS_BYTES
                }
            };
            if !should_pause {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), notified).await;
        }

        let next_chunk = match tokio::time::timeout(Duration::from_secs(55), reader.next()).await {
            Ok(Some(Ok(chunk))) => chunk,
            Ok(Some(Err(e))) => {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.init_bytes.is_none() {
                    st.error = Some(format!("Ошибка чтения видеопотока: {e}"));
                }
                st.eof = true;
                drop(st);
                sess.notify.notify_waiters();
                break;
            }
            Ok(None) => {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.init_bytes.is_none() {
                    st.error = Some("Не удалось запустить видео".to_owned());
                }
                st.eof = true;
                drop(st);
                sess.notify.notify_waiters();
                break;
            }
            Err(_) => {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.init_bytes.is_none() {
                    st.error = Some("Поток не отвечает. Попробуйте другую раздачу или «Скачать заранее».".to_owned());
                }
                st.eof = true;
                drop(st);
                sess.notify.notify_waiters();
                break;
            }
        };

        boxes.push(&next_chunk);
        loop {
            let parsed = match boxes.next_box() {
                Ok(Some(b)) => b,
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, room_id = %sess.room_id, "shared fMP4 box parse error");
                    break 'produce;
                }
            };
            let (typ, bx) = parsed;
            match &typ {
                b"moof" => {
                    if !init_done {
                        init_done = true;
                        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.init_bytes = Some(Bytes::from(std::mem::take(&mut init_accum)));
                    }
                    pending_moof = Some(bx);
                }
                b"mdat" if init_done => {
                    let Some(moof_vec) = pending_moof.take() else {
                        continue;
                    };
                    let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                    let (start_sec, end_sec, track_dts) = match fmp4::parse_moof(&moof_vec) {
                        Ok(info) => {
                            let dts_list: Vec<(u32, u64)> =
                                info.tracks.iter().map(|t| (t.track_id, t.base_dts)).collect();
                            let (s_sec, e_sec) = if let Some((ptid, timescale)) = st.primary_track {
                                if let Some(tr) = info.tracks.iter().find(|t| t.track_id == ptid && timescale > 0) {
                                    let s = sess.actual_start_sec + (tr.base_dts as f64 / f64::from(timescale));
                                    let dur = tr.total_duration as f64 / f64::from(timescale);
                                    (s, s + dur.max(0.5))
                                } else {
                                    let approx = sess.actual_start_sec + st.next_seq as f64;
                                    (approx, approx + 1.0)
                                }
                            } else {
                                let approx = sess.actual_start_sec + st.next_seq as f64;
                                (approx, approx + 1.0)
                            };
                            (s_sec, e_sec, dts_list)
                        }
                        Err(_) => {
                            let approx = sess.actual_start_sec + st.next_seq as f64;
                            (approx, approx + 1.0, Vec::new())
                        }
                    };
                    let seq = st.next_seq;
                    st.next_seq = st.next_seq.saturating_add(1);
                    let frag = BufferedFragment {
                        seq,
                        moof: Bytes::from(moof_vec),
                        mdat: Bytes::from(bx),
                        track_dts,
                        start_sec,
                        end_sec,
                    };
                    let added = frag.byte_len();
                    st.ring_bytes = st.ring_bytes.saturating_add(added);
                    st.total_produced_bytes = st.total_produced_bytes.saturating_add(added as u64);
                    st.fragments.push_back(frag);
                    while st.ring_bytes > ROOM_RING_MAX_BYTES && st.fragments.len() > 1 {
                        if let Some(evicted) = st.fragments.pop_front() {
                            st.ring_bytes = st.ring_bytes.saturating_sub(evicted.byte_len());
                        }
                    }
                    drop(st);
                    sess.notify.notify_waiters();
                }
                b"moov" if !init_done => {
                    let tracks = fmp4::extract_tracks(&bx);
                    if let Some(first_track) = tracks.first() {
                        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.primary_track = Some((first_track.track_id, first_track.timescale));
                    }
                    init_accum.extend_from_slice(&bx);
                }
                _ if !init_done => {
                    init_accum.extend_from_slice(&bx);
                }
                _ => {}
            }
        }
    }

    let _ = child.start_kill();
    if let Some(h) = stderr_handle {
        if let Ok(Ok(err)) = tokio::time::timeout(Duration::from_secs(1), h).await {
            if !err.is_empty() {
                tracing::debug!(room_id = %sess.room_id, stderr = %err, "shared ffmpeg exited");
            }
        }
    }
    {
        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
        st.eof = true;
    }
    sess.notify.notify_waiters();
    // Clean up map entry if this session is still the active one and no readers remain.
    let mut map = hub.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
    if map
        .get(&sess.room_id)
        .is_some_and(|cur| Arc::ptr_eq(cur, &sess) && sess.active_readers.load(Ordering::Relaxed) == 0)
    {
        map.remove(&sess.room_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_cap_and_timestamp_coverage() {
        assert_eq!(MAX_SHARED_ROOMS, 4);
        assert_eq!(ROOM_RING_MAX_BYTES, 64 * 1024 * 1024);

        let mut ring = RingState::new();
        assert!(ring.covers_timestamp(100.0, 104.0));
        assert!(!ring.covers_timestamp(100.0, 140.0));

        ring.fragments.push_back(BufferedFragment {
            seq: 5,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 50_000), (2, 240_000)],
            start_sec: 105.0,
            end_sec: 106.0,
        });
        ring.fragments.push_back(BufferedFragment {
            seq: 6,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 60_000), (2, 288_000)],
            start_sec: 106.0,
            end_sec: 107.0,
        });
        assert!(ring.covers_timestamp(100.0, 106.2));
        let (seq, start_sec, deltas) = ring.pick_start_fragment(100.0, 106.2).expect("picked fragment");
        assert_eq!(seq, 6);
        assert!((start_sec - 106.0).abs() < 1e-6);
        assert_eq!(deltas.get(&1), Some(&-60_000));
        assert_eq!(deltas.get(&2), Some(&-288_000));
    }
}
