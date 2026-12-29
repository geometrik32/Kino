//! Shared in-memory segmented fragmented-MP4 (fMP4 HLS) broadcaster for Watch Party rooms.
//!
//! Keeps up to [`MAX_SHARED_ROOMS`] (4) concurrent rooms in RAM, each with a
//! bounded [`ROOM_RING_MAX_BYTES`] (96 MiB) sliding ring buffer of keyframe-aligned
//! fMP4 segments (`init.mp4` + `seg-{seq}.m4s`), plus a fragment-level view for
//! backwards-compatible continuous HTTP streaming.
//!
//! All participants in a room receive the exact same encoded video segments from
//! a single `ffmpeg` process paced to the room's authoritative playback clock
//! (like a one-way live TV broadcast). Viewers fetch short independent segments
//! over stateless HTTP requests, so pauses, network blips, or reconnects on one
//! device can never disrupt or reset playback for other participants.

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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

/// Maximum concurrent active shared room buffers kept in RAM (4 simultaneous films).
pub const MAX_SHARED_ROOMS: usize = 4;
/// Maximum ring-buffer bytes retained in RAM per active Watch Party room (96 MiB).
pub const ROOM_RING_MAX_BYTES: usize = 96 * 1024 * 1024;
/// Satellite-TV pacing: pause producing once the newest segment is this far ahead of the room clock.
const MAX_AHEAD_OF_ROOM_SECS: f64 = 24.0;
/// Always produce at least this many seconds on cold start before pacing can pause.
const MIN_INITIAL_BUFFER_SECS: f64 = 10.0;
/// Minimum duration of a grouped GOP `.m4s` segment before starting a new segment at the next keyframe.
const MIN_SEGMENT_DURATION_SECS: f64 = 1.8;
/// Safety cap: force-flush an open segment if a non-standard file lacks keyframe-aligned fragment boundaries.
const MAX_SEGMENT_DURATION_SECS: f64 = 16.0;
/// Safety cap: force-flush an open segment if it grows unusually large before the next keyframe boundary.
const MAX_SEGMENT_BYTES: usize = 32 * 1024 * 1024;
/// Pause reading `ffmpeg` stdout once the write head is this far ahead of the slowest legacy continuous reader.
const MAX_AHEAD_OF_READERS_BYTES: usize = 56 * 1024 * 1024;
/// Liveness floor for legacy continuous readers: resume producing if the fastest healthy reader is close to starving.
const FAST_READER_MIN_HEADROOM_BYTES: usize = 8 * 1024 * 1024;
/// Keep a room's shared buffer warm across brief reconnects when no viewers poll or read.
const IDLE_NO_VIEWERS_TTL: Duration = Duration::from_secs(45);
/// Keep a paused room's session warm while the sync room is still alive so resume is instant.
const PAUSED_ROOM_IDLE_TTL: Duration = Duration::from_secs(600);
/// Detached (superseded) sessions auto-expire quickly once their last viewer moves on.
const DETACHED_SESSION_TTL: Duration = Duration::from_secs(20);
/// Maximum time a single legacy continuous reader may stall without reading before its HTTP connection is closed.
const READER_IDLE_TIMEOUT: Duration = Duration::from_secs(540);
/// Maximum cached solo keyframe start-PTS lookups kept in memory.
const MAX_PTS_CACHE_ENTRIES: usize = 256;
/// How long a client's exact subscribed start offset is remembered for `/meta` alignment.
const CLIENT_START_TTL: Duration = Duration::from_secs(20);

type RoomPosFn = Arc<dyn Fn(&str) -> Option<f64> + Send + Sync>;

#[derive(Clone)]
struct BufferedFragment {
    seq: u64,
    moof: Bytes,
    mdat: Bytes,
    track_dts: Vec<(u32, u64)>,
    start_sec: f64,
    end_sec: f64,
    end_byte: u64,
    is_keyframe: bool,
}

impl BufferedFragment {
    fn byte_len(&self) -> usize {
        self.moof.len() + self.mdat.len()
    }

    fn start_byte(&self) -> u64 {
        self.end_byte.saturating_sub(self.byte_len() as u64)
    }
}

/// Complete, keyframe-aligned fMP4 segment (`[moof, mdat, ...]`) independently decodable by MSE / HLS.
#[derive(Clone)]
struct BufferedSegment {
    seq: u64,
    chunks: Vec<Bytes>,
    byte_len: usize,
    start_sec: f64,
    end_sec: f64,
}

impl BufferedSegment {
    fn flatten(&self) -> Bytes {
        let mut out = Vec::with_capacity(self.byte_len);
        for c in &self.chunks {
            out.extend_from_slice(c);
        }
        Bytes::from(out)
    }
}

struct SegmentBuilder {
    chunks: Vec<Bytes>,
    byte_len: usize,
    start_sec: f64,
    end_sec: f64,
}

impl SegmentBuilder {
    fn new(moof: Bytes, mdat: Bytes, start_sec: f64, end_sec: f64) -> Self {
        let byte_len = moof.len() + mdat.len();
        Self {
            chunks: vec![moof, mdat],
            byte_len,
            start_sec,
            end_sec,
        }
    }

    fn push(&mut self, moof: Bytes, mdat: Bytes, end_sec: f64) {
        self.byte_len = self.byte_len.saturating_add(moof.len() + mdat.len());
        self.chunks.push(moof);
        self.chunks.push(mdat);
        if end_sec > self.end_sec {
            self.end_sec = end_sec;
        }
    }

    fn duration_sec(&self) -> f64 {
        (self.end_sec - self.start_sec).max(0.0)
    }

    fn should_flush(&self, next_is_keyframe: bool) -> bool {
        (next_is_keyframe && self.duration_sec() >= MIN_SEGMENT_DURATION_SECS)
            || self.duration_sec() >= MAX_SEGMENT_DURATION_SECS
            || self.byte_len >= MAX_SEGMENT_BYTES
    }

    fn finish(self, seq: u64) -> BufferedSegment {
        BufferedSegment {
            seq,
            chunks: self.chunks,
            byte_len: self.byte_len,
            start_sec: self.start_sec,
            end_sec: self.end_sec.max(self.start_sec + 0.5),
        }
    }
}

struct ReaderSlot {
    byte_pos: u64,
    client_id: Option<String>,
    cancel: Arc<Notify>,
}

struct RingState {
    init_bytes: Option<Bytes>,
    mse_mime: String,
    primary_track: Option<(u32, u32)>,
    fragments: VecDeque<BufferedFragment>,
    ring_bytes: usize,
    segments: VecDeque<BufferedSegment>,
    seg_ring_bytes: usize,
    next_seg_seq: u64,
    produced_end_sec: f64,
    total_produced_bytes: u64,
    next_seq: u64,
    eof: bool,
    error: Option<String>,
    last_access: Instant,
    reader_slots: HashMap<u64, ReaderSlot>,
    next_reader_id: u64,
    client_starts: HashMap<String, (u64, f64, Instant)>,
}

impl RingState {
    fn new(actual_start_sec: f64) -> Self {
        Self {
            init_bytes: None,
            mse_mime: r#"video/mp4; codecs="avc1.640028, mp4a.40.2""#.to_owned(),
            primary_track: None,
            fragments: VecDeque::new(),
            ring_bytes: 0,
            segments: VecDeque::new(),
            seg_ring_bytes: 0,
            next_seg_seq: 0,
            produced_end_sec: actual_start_sec,
            total_produced_bytes: 0,
            next_seq: 0,
            eof: false,
            error: None,
            last_access: Instant::now(),
            reader_slots: HashMap::new(),
            next_reader_id: 1,
            client_starts: HashMap::new(),
        }
    }

    fn push_segment(&mut self, seg: BufferedSegment) {
        self.seg_ring_bytes = self.seg_ring_bytes.saturating_add(seg.byte_len);
        if seg.end_sec > self.produced_end_sec {
            self.produced_end_sec = seg.end_sec;
        }
        self.segments.push_back(seg);
        while self.seg_ring_bytes > ROOM_RING_MAX_BYTES && self.segments.len() > 2 {
            if let Some(evicted) = self.segments.pop_front() {
                self.seg_ring_bytes = self.seg_ring_bytes.saturating_sub(evicted.byte_len);
            }
        }
    }

    fn covers_timestamp(&self, actual_base_sec: f64, target_sec: f64) -> bool {
        if self.error.is_some() || self.eof {
            return false;
        }
        if let (Some(first_seg), Some(last_seg)) = (self.segments.front(), self.segments.back()) {
            return target_sec + 3.0 >= first_seg.start_sec && target_sec <= last_seg.end_sec + 4.0;
        }
        let Some(first) = self.fragments.front() else {
            return (target_sec - actual_base_sec).abs() <= 12.0;
        };
        let last_end = self
            .fragments
            .back()
            .map_or(first.end_sec, |f| f.end_sec.max(first.end_sec));
        target_sec + 3.0 >= first.start_sec && target_sec <= last_end + 4.0
    }

    fn pick_start_fragment(
        &self,
        actual_base_sec: f64,
        requested_sec: f64,
        room_pos_sec: Option<f64>,
    ) -> Option<(u64, f64, HashMap<u32, i128>, u64)> {
        let first = self.fragments.front()?;
        let effective_target = if requested_sec + 3.0 < first.start_sec {
            room_pos_sec
                .filter(|&rp| rp + 3.0 >= first.start_sec)
                .unwrap_or(first.start_sec)
        } else {
            requested_sec
        };

        if first.seq == 0 && effective_target <= actual_base_sec + 2.5 {
            return Some((0, actual_base_sec, HashMap::new(), first.start_byte()));
        }
        let chosen = self
            .fragments
            .iter()
            .rev()
            .find(|f| f.is_keyframe && f.start_sec <= effective_target + 0.5)
            .or_else(|| self.fragments.iter().find(|f| f.is_keyframe))
            .unwrap_or(first);
        let mut deltas = HashMap::with_capacity(chosen.track_dts.len());
        for &(tid, base_dts) in &chosen.track_dts {
            deltas.insert(tid, -i128::from(base_dts));
        }
        Some((chosen.seq, chosen.start_sec, deltas, chosen.start_byte()))
    }

    fn should_pause_for_room_pos(&self, actual_start_sec: f64, room_pos: Option<f64>) -> bool {
        // Always fill the initial startup window immediately so viewers start fast.
        if self.produced_end_sec < actual_start_sec + MIN_INITIAL_BUFFER_SECS {
            return false;
        }
        if let Some(rp) = room_pos {
            if self.produced_end_sec >= rp + MAX_AHEAD_OF_ROOM_SECS {
                return true;
            }
        }
        false
    }

    fn should_pause_for_readers(&self) -> bool {
        let Some(slowest) = self.reader_slots.values().map(|r| r.byte_pos).min() else {
            return false;
        };
        let fastest = self.reader_slots.values().map(|r| r.byte_pos).max().unwrap_or(slowest);
        let ahead_of_slowest = self.total_produced_bytes.saturating_sub(slowest);
        let ahead_of_fastest = self.total_produced_bytes.saturating_sub(fastest);
        ahead_of_slowest >= MAX_AHEAD_OF_READERS_BYTES as u64
            && ahead_of_fastest >= FAST_READER_MIN_HEADROOM_BYTES as u64
    }
}

struct SharedSession {
    sid: String,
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
    detached: AtomicBool,
    stop: AtomicBool,
    stopped_flag: AtomicBool,
    stopped: Notify,
}

impl SharedSession {
    fn request_stop(&self, clear_buffers: bool) {
        self.detached.store(true, Ordering::Relaxed);
        self.stop.store(true, Ordering::Relaxed);
        if clear_buffers {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.eof = true;
            st.fragments.clear();
            st.ring_bytes = 0;
            st.segments.clear();
            st.seg_ring_bytes = 0;
        }
        self.notify.notify_waiters();
    }

    async fn wait_stopped(&self, max_wait: Duration) {
        let notified = self.stopped.notified();
        if self.stopped_flag.load(Ordering::Acquire) {
            return;
        }
        let _ = tokio::time::timeout(max_wait, notified).await;
    }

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
    by_sid: Mutex<HashMap<String, Arc<SharedSession>>>,
    creation_lock: tokio::sync::Mutex<()>,
    pts_cache: Mutex<VecDeque<(PtsCacheKey, f64)>>,
    room_pos_fn: Mutex<Option<RoomPosFn>>,
    next_sid: AtomicU64,
}

pub struct SharedStreamSubscription {
    pub actual_start_sec: f64,
    pub rx: tokio::sync::mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct HlsSegmentMeta {
    pub seq: u64,
    pub start_sec: f64,
    pub end_sec: f64,
    pub duration_sec: f64,
}

#[derive(Debug, Clone)]
pub struct HlsManifestSnapshot {
    pub sid: String,
    pub mime: String,
    pub actual_start_sec: f64,
    pub room_pos_sec: Option<f64>,
    pub eof: bool,
    pub segments: Vec<HlsSegmentMeta>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsSegError {
    NotFound,
    Unavailable,
}

pub struct SharedTranscodeParams<'a> {
    pub room_id: &'a str,
    pub infohash: &'a str,
    pub file_index: i32,
    pub input: &'a str,
    pub start_sec: u64,
    pub room_pos_sec: Option<f64>,
    pub client_id: Option<&'a str>,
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

    /// Registers a read-only provider returning the authoritative live playback timestamp of an active room.
    pub fn set_room_pos_provider(&self, provider: RoomPosFn) {
        *self.inner.room_pos_fn.lock().unwrap_or_else(|e| e.into_inner()) = Some(provider);
    }

    fn room_pos(&self, room_id: &str) -> Option<f64> {
        let f = self
            .inner
            .room_pos_fn
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()?;
        f(room_id)
    }

    /// Immediately drops a room's shared transcode sessions (active and any detached) and frees their RAM buffers.
    pub fn close_room(&self, room_id: &str) {
        let mut to_close: Vec<Arc<SharedSession>> = Vec::new();
        {
            let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(sess) = map.remove(room_id) {
                to_close.push(sess);
            }
        }
        {
            let mut by_sid = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
            by_sid.retain(|_, s| {
                if s.room_id == room_id {
                    if !to_close.iter().any(|x| Arc::ptr_eq(x, s)) {
                        to_close.push(Arc::clone(s));
                    }
                    false
                } else {
                    true
                }
            });
        }
        for sess in to_close {
            sess.request_stop(true);
            tracing::info!(
                room_id = %sess.room_id,
                sid = %sess.sid,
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
                if let Some(cid) = p.client_id {
                    if let Some(&(req_s, act_s, at)) = st.client_starts.get(cid) {
                        if at.elapsed() <= CLIENT_START_TTL && req_s == p.start_sec {
                            return act_s;
                        }
                    }
                }
                if let Some((_, start_sec, _, _)) =
                    st.pick_start_fragment(existing.actual_start_sec, p.start_sec as f64, p.room_pos_sec)
                {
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

    /// Returns the live HLS manifest snapshot (init + keyframe-aligned `.m4s` segments) for a Watch Party room.
    pub async fn hls_manifest(
        &self,
        p: SharedTranscodeParams<'_>,
        requested_sid: Option<&str>,
    ) -> Result<HlsManifestSnapshot, String> {
        // Fast path: client polling for new segments of an existing session ID.
        if let Some(sid) = requested_sid.filter(|s| !s.is_empty()) {
            let existing_by_sid = {
                let map = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
                map.get(sid).cloned()
            };
            if let Some(sess) = existing_by_sid {
                if sess.room_id == p.room_id
                    && sess.matches_source(p.infohash, p.file_index, p.audio, p.copy_video, p.downscale_1080p)
                {
                    let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.last_access = Instant::now();
                    if st.error.is_none() && st.init_bytes.is_some() && (!st.segments.is_empty() || st.eof) {
                        return Ok(HlsManifestSnapshot {
                            sid: sess.sid.clone(),
                            mime: st.mse_mime.clone(),
                            actual_start_sec: sess.actual_start_sec,
                            room_pos_sec: p.room_pos_sec.or_else(|| self.room_pos(&sess.room_id)),
                            eof: st.eof,
                            segments: st
                                .segments
                                .iter()
                                .map(|s| HlsSegmentMeta {
                                    seq: s.seq,
                                    start_sec: s.start_sec,
                                    end_sec: s.end_sec,
                                    duration_sec: (s.end_sec - s.start_sec).max(0.5),
                                })
                                .collect(),
                        });
                    }
                }
            }
        }

        let sess = self.ensure_session(&p).await?;
        let deadline = Instant::now() + Duration::from_secs(45);
        loop {
            let notified = sess.notify.notified();
            {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_access = Instant::now();
                if let Some(ref err) = st.error {
                    return Err(err.clone());
                }
                if st.init_bytes.is_some() && !st.segments.is_empty() {
                    return Ok(HlsManifestSnapshot {
                        sid: sess.sid.clone(),
                        mime: st.mse_mime.clone(),
                        actual_start_sec: sess.actual_start_sec,
                        room_pos_sec: p.room_pos_sec.or_else(|| self.room_pos(&sess.room_id)),
                        eof: st.eof,
                        segments: st
                            .segments
                            .iter()
                            .map(|s| HlsSegmentMeta {
                                seq: s.seq,
                                start_sec: s.start_sec,
                                end_sec: s.end_sec,
                                duration_sec: (s.end_sec - s.start_sec).max(0.5),
                            })
                            .collect(),
                    });
                }
                if st.eof {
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
        }
    }

    /// Returns the `ftyp+moov` initialization segment for `sid`.
    pub fn hls_init(&self, sid: &str) -> Option<Bytes> {
        let sess = {
            let map = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
            map.get(sid).cloned()?
        };
        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
        st.last_access = Instant::now();
        st.init_bytes.clone()
    }

    /// Returns the complete keyframe-aligned fMP4 segment `seg_seq` for `sid`,
    /// waiting briefly if it is the next segment currently being encoded.
    pub async fn hls_segment(&self, sid: &str, seg_seq: u64) -> Result<Bytes, HlsSegError> {
        let sess = {
            let map = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
            map.get(sid).cloned().ok_or(HlsSegError::NotFound)?
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            let notified = sess.notify.notified();
            {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_access = Instant::now();
                if let Some(seg) = st.segments.iter().find(|s| s.seq == seg_seq) {
                    return Ok(seg.flatten());
                }
                if st.error.is_some() {
                    return Err(HlsSegError::Unavailable);
                }
                if let Some(first) = st.segments.front() {
                    if seg_seq < first.seq {
                        return Err(HlsSegError::NotFound);
                    }
                }
                if st.eof {
                    return Err(HlsSegError::NotFound);
                }
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(HlsSegError::Unavailable);
            }
            if tokio::time::timeout(deadline - now, notified).await.is_err() {
                return Err(HlsSegError::Unavailable);
            }
        }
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
        if st.covers_timestamp(sess.actual_start_sec, p.start_sec as f64) {
            return Some(Arc::clone(sess));
        }
        // Protect an active room's live session from being replaced by a single viewer's stale
        // reconnect (e.g. retrying an old `start=` URL while the room is already watching ahead).
        let rp = p.room_pos_sec.or_else(|| self.room_pos(p.room_id));
        if rp.is_some_and(|pos| st.covers_timestamp(sess.actual_start_sec, pos)) {
            return Some(Arc::clone(sess));
        }
        None
    }

    async fn ensure_session(&self, p: &SharedTranscodeParams<'_>) -> Result<Arc<SharedSession>, String> {
        if let Some(existing) = self.find_reusable_session(p) {
            return Ok(existing);
        }
        let _guard = self.inner.creation_lock.lock().await;
        if let Some(existing) = self.find_reusable_session(p) {
            return Ok(existing);
        }
        self.create_session(p).await
    }

    /// Legacy continuous stream attachment (kept for backwards compatibility with older desktop clients).
    pub async fn subscribe(&self, p: SharedTranscodeParams<'_>) -> Result<SharedStreamSubscription, String> {
        let reused = self.find_reusable_session(&p);
        let sess = if let Some(existing) = reused {
            tracing::info!(
                room_id = %p.room_id,
                sid = %existing.sid,
                infohash = %p.infohash,
                file_index = p.file_index,
                audio = p.audio,
                requested_start = p.start_sec,
                room_pos = ?p.room_pos_sec,
                base_actual_start = existing.actual_start_sec,
                active_readers = existing.active_readers.load(Ordering::Relaxed) + 1,
                "viewer attached to existing shared room stream buffer"
            );
            existing
        } else {
            self.ensure_session(&p).await?
        };

        self.spawn_reader(sess, p.start_sec, p.room_pos_sec, p.client_id.map(str::to_owned))
            .await
    }

    async fn create_session(&self, p: &SharedTranscodeParams<'_>) -> Result<Arc<SharedSession>, String> {
        self.prune_capacity_for_new_room(p.room_id)?;

        // Stop any previous active session for this room before spawning a new `ffmpeg` so
        // two heavy transcode processes (and their GPU frame buffers) never overlap in RAM.
        let prev_to_stop = {
            let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(p.room_id)
        };
        if let Some(prev) = prev_to_stop {
            {
                let mut by_sid = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
                by_sid.remove(&prev.sid);
            }
            prev.request_stop(true);
            prev.wait_stopped(Duration::from_millis(1500)).await;
        }

        // When starting a new session for an active room whose live clock is already ahead of a stale
        // `start_sec`, start from the room's authoritative live position instead of jumping backwards.
        let effective_start_sec = match p.room_pos_sec.or_else(|| self.room_pos(p.room_id)) {
            Some(rp) if rp.is_finite() && rp >= 0.0 && (rp - p.start_sec as f64).abs() > 15.0 => {
                rp.floor().max(0.0) as u64
            }
            _ => p.start_sec,
        };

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
                effective_start_sec,
                p.copy_video,
            )
            .await;

        let args = ffmpeg::transcode_args_scaled(
            p.input,
            effective_start_sec,
            p.audio,
            p.copy_video,
            p.downscale_1080p,
            p.hw,
        );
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

        let sid_num = self.inner.next_sid.fetch_add(1, Ordering::Relaxed) + 1;
        let sid = format!("s{sid_num}");
        let sess = Arc::new(SharedSession {
            sid: sid.clone(),
            room_id: p.room_id.to_owned(),
            infohash: p.infohash.to_ascii_lowercase(),
            file_index: p.file_index,
            audio: p.audio,
            copy_video: p.copy_video,
            downscale_1080p: p.downscale_1080p,
            requested_start_sec: effective_start_sec,
            actual_start_sec,
            state: Mutex::new(RingState::new(actual_start_sec)),
            notify: Notify::new(),
            active_readers: AtomicUsize::new(0),
            detached: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            stopped_flag: AtomicBool::new(false),
            stopped: Notify::new(),
        });

        let previous = {
            let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(p.room_id.to_owned(), Arc::clone(&sess))
        };
        if let Some(prev) = previous {
            {
                let mut by_sid = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
                by_sid.remove(&prev.sid);
            }
            prev.request_stop(true);
        }
        {
            let mut by_sid = self.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
            by_sid.insert(sid.clone(), Arc::clone(&sess));
        }

        tracing::info!(
            room_id = %sess.room_id,
            sid = %sess.sid,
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

    fn prune_capacity_for_new_room(&self, incoming_room_id: &str) -> Result<(), String> {
        let mut map = self.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, s| {
            let st = s.state.lock().unwrap_or_else(|e| e.into_inner());
            !(st.eof && s.active_readers.load(Ordering::Relaxed) == 0) && st.error.is_none()
        });
        if map.contains_key(incoming_room_id) || map.len() < MAX_SHARED_ROOMS {
            return Ok(());
        }
        let idle_victim = map
            .iter()
            .filter(|(_, s)| s.active_readers.load(Ordering::Relaxed) == 0)
            .min_by_key(|(_, s)| s.state.lock().unwrap_or_else(|e| e.into_inner()).last_access)
            .map(|(k, _)| k.clone());
        if let Some(victim) = idle_victim {
            if let Some(removed) = map.remove(&victim) {
                removed.request_stop(true);
                tracing::info!(room_id = %victim, "evicted idle shared stream buffer to stay within 4-room RAM limit");
            }
            return Ok(());
        }
        Err("Достигнут лимит одновременных комнат перекодирования (4 фильма)".to_owned())
    }

    async fn spawn_reader(
        &self,
        sess: Arc<SharedSession>,
        requested_start_sec: u64,
        room_pos_sec: Option<f64>,
        client_id: Option<String>,
    ) -> Result<SharedStreamSubscription, String> {
        let deadline = Instant::now() + Duration::from_secs(55);
        let cancel = Arc::new(Notify::new());
        let (init_bytes, mut next_seq, actual_start_sec, mut deltas, reader_id) = loop {
            let notified = sess.notify.notified();
            {
                let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                st.last_access = Instant::now();
                if let Some(ref err) = st.error {
                    return Err(err.clone());
                }
                if let Some(init) = st.init_bytes.clone() {
                    if let Some((start_seq, start_sec, deltas, start_byte)) =
                        st.pick_start_fragment(sess.actual_start_sec, requested_start_sec as f64, room_pos_sec)
                    {
                        if let Some(ref cid) = client_id {
                            for slot in st.reader_slots.values() {
                                if slot.client_id.as_deref() == Some(cid.as_str()) {
                                    slot.cancel.notify_one();
                                }
                            }
                            st.client_starts
                                .retain(|_, (_, _, at)| at.elapsed() <= CLIENT_START_TTL);
                            st.client_starts
                                .insert(cid.clone(), (requested_start_sec, start_sec, Instant::now()));
                        }
                        let rid = st.next_reader_id;
                        st.next_reader_id = st.next_reader_id.wrapping_add(1);
                        st.reader_slots.insert(
                            rid,
                            ReaderSlot {
                                byte_pos: start_byte,
                                client_id: client_id.clone(),
                                cancel: Arc::clone(&cancel),
                            },
                        );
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
                    st.reader_slots.remove(&self.reader_id);
                    drop(st);
                    self.sess.notify.notify_waiters();
                }
            }
            let _guard = ReaderGuard {
                sess: Arc::clone(&sess),
                reader_id,
            };

            let sent_init = tokio::select! {
                biased;
                _ = cancel.notified() => false,
                _ = tx.closed() => false,
                res = tokio::time::timeout(READER_IDLE_TIMEOUT, tx.send(Ok(init_bytes))) => matches!(res, Ok(Ok(()))),
            };
            if !sent_init {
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
                            tracing::warn!(
                                room_id = %sess.room_id,
                                reader_seq = next_seq,
                                oldest_ring_seq = first.seq,
                                "shared stream reader fell behind ring buffer; closing for resync"
                            );
                            return;
                        }
                    }
                    let found = st.fragments.iter().find(|f| f.seq == next_seq).cloned();
                    if found.is_none() && (st.eof || st.error.is_some()) {
                        return;
                    }
                    found
                };

                if let Some(frag) = next_frag {
                    next_seq = frag.seq + 1;
                    let moof_out = if needs_patch {
                        local_seq = local_seq.saturating_add(1);
                        for &(tid, base_dts) in &frag.track_dts {
                            deltas.entry(tid).or_insert_with(|| -i128::from(base_dts));
                        }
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
                        _ = cancel.notified() => Err(()),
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
                        _ = cancel.notified() => Err(()),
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
                    {
                        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(slot) = st.reader_slots.get_mut(&reader_id) {
                            slot.byte_pos = frag.end_byte;
                        }
                    }
                    sess.notify.notify_waiters();
                } else {
                    tokio::select! {
                        biased;
                        _ = cancel.notified() => return,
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
    let mut active_seg: Option<SegmentBuilder> = None;

    'produce: loop {
        // Apply room-paced + reader-paced flow control so the 96 MiB sliding window stays centered
        // around the room's authoritative live timestamp instead of racing ahead over gigabit LAN.
        loop {
            let notified = sess.notify.notified();
            if sess.stop.load(Ordering::Relaxed) {
                break 'produce;
            }
            let readers = sess.active_readers.load(Ordering::Relaxed);
            let detached = sess.detached.load(Ordering::Relaxed);
            let live_room_pos = hub.room_pos(&sess.room_id);
            let should_pause = {
                let st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.eof && st.fragments.is_empty() && st.segments.is_empty() {
                    break 'produce;
                }
                let idle_for = st.last_access.elapsed();
                if detached && readers == 0 && idle_for >= DETACHED_SESSION_TTL {
                    tracing::info!(
                        room_id = %sess.room_id,
                        sid = %sess.sid,
                        "stopping detached shared transcode session after grace period"
                    );
                    sess.stop.store(true, Ordering::Relaxed);
                    break 'produce;
                }
                if !detached && readers == 0 {
                    let ttl = if live_room_pos.is_some() {
                        PAUSED_ROOM_IDLE_TTL
                    } else {
                        IDLE_NO_VIEWERS_TTL
                    };
                    if idle_for >= ttl {
                        tracing::info!(
                            room_id = %sess.room_id,
                            sid = %sess.sid,
                            "stopping idle shared transcode session with no active viewers"
                        );
                        sess.stop.store(true, Ordering::Relaxed);
                        break 'produce;
                    }
                }
                if st.should_pause_for_room_pos(sess.actual_start_sec, live_room_pos) {
                    true
                } else if readers > 0 {
                    st.should_pause_for_readers()
                } else {
                    st.seg_ring_bytes >= MAX_AHEAD_OF_READERS_BYTES && idle_for >= Duration::from_secs(6)
                }
            };
            if !should_pause {
                break;
            }
            let _ = tokio::time::timeout(Duration::from_millis(500), notified).await;
        }

        let next_chunk = {
            let stop_notified = sess.notify.notified();
            if sess.stop.load(Ordering::Relaxed) {
                break 'produce;
            }
            tokio::select! {
                biased;
                _ = async {
                    stop_notified.await;
                    while !sess.stop.load(Ordering::Relaxed) {
                        sess.notify.notified().await;
                    }
                } => break 'produce,
                res = tokio::time::timeout(Duration::from_secs(55), reader.next()) => match res {
                    Ok(Some(Ok(chunk))) => chunk,
                    Ok(Some(Err(e))) => {
                        tracing::warn!(
                            room_id = %sess.room_id,
                            sid = %sess.sid,
                            error = %e,
                            "shared ffmpeg stdout read error"
                        );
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
                        if let Some(builder) = active_seg.take() {
                            let sseq = st.next_seg_seq;
                            st.next_seg_seq = st.next_seg_seq.saturating_add(1);
                            st.push_segment(builder.finish(sseq));
                        }
                        if st.init_bytes.is_none() {
                            st.error = Some("Не удалось запустить видео".to_owned());
                        }
                        st.eof = true;
                        drop(st);
                        sess.notify.notify_waiters();
                        break;
                    }
                    Err(_) => {
                        tracing::warn!(
                            room_id = %sess.room_id,
                            sid = %sess.sid,
                            produced_end_sec = sess.state.lock().unwrap_or_else(|e| e.into_inner()).produced_end_sec,
                            "shared ffmpeg timed out waiting for output (55s)"
                        );
                        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                        if st.init_bytes.is_none() {
                            st.error = Some("Поток не отвечает. Попробуйте другую раздачу или «Скачать заранее».".to_owned());
                        }
                        st.eof = true;
                        drop(st);
                        sess.notify.notify_waiters();
                        break;
                    }
                }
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
                    let seq = st.next_seq;
                    let (start_sec, end_sec, track_dts, is_keyframe) = match fmp4::parse_moof(&moof_vec) {
                        Ok(info) => {
                            let dts_list: Vec<(u32, u64)> =
                                info.tracks.iter().map(|t| (t.track_id, t.base_dts)).collect();
                            let (s_sec, e_sec, kf) = if let Some((ptid, timescale)) = st.primary_track {
                                if let Some(tr) = info.tracks.iter().find(|t| t.track_id == ptid && timescale > 0) {
                                    let s = sess.actual_start_sec + (tr.base_dts as f64 / f64::from(timescale));
                                    let dur = tr.total_duration as f64 / f64::from(timescale);
                                    (s, s + dur.max(0.5), seq == 0 || tr.is_keyframe)
                                } else {
                                    let approx = sess.actual_start_sec + seq as f64;
                                    (approx, approx + 1.0, seq == 0)
                                }
                            } else {
                                let approx = sess.actual_start_sec + seq as f64;
                                (approx, approx + 1.0, seq == 0)
                            };
                            (s_sec, e_sec, dts_list, kf)
                        }
                        Err(_) => {
                            let approx = sess.actual_start_sec + seq as f64;
                            (approx, approx + 1.0, Vec::new(), seq == 0)
                        }
                    };
                    st.next_seq = st.next_seq.saturating_add(1);
                    let moof_bytes = Bytes::from(moof_vec);
                    let mdat_bytes = Bytes::from(bx);
                    let added = moof_bytes.len() + mdat_bytes.len();

                    // Assemble complete keyframe-aligned `.m4s` segments sharing the exact same refcounted `Bytes`.
                    let mut seg_completed = false;
                    if let Some(ref mut cur) = active_seg {
                        if cur.should_flush(is_keyframe) {
                            if !is_keyframe {
                                tracing::warn!(
                                    room_id = %sess.room_id,
                                    sid = %sess.sid,
                                    duration_sec = cur.duration_sec(),
                                    byte_len = cur.byte_len,
                                    "forcing shared HLS segment flush without keyframe boundary"
                                );
                            }
                            let finished = active_seg
                                .replace(SegmentBuilder::new(
                                    moof_bytes.clone(),
                                    mdat_bytes.clone(),
                                    start_sec,
                                    end_sec,
                                ))
                                .expect("active_seg present");
                            let sseq = st.next_seg_seq;
                            st.next_seg_seq = st.next_seg_seq.saturating_add(1);
                            st.push_segment(finished.finish(sseq));
                            seg_completed = true;
                        } else {
                            cur.push(moof_bytes.clone(), mdat_bytes.clone(), end_sec);
                        }
                    } else {
                        active_seg = Some(SegmentBuilder::new(
                            moof_bytes.clone(),
                            mdat_bytes.clone(),
                            start_sec,
                            end_sec,
                        ));
                    }

                    st.ring_bytes = st.ring_bytes.saturating_add(added);
                    st.total_produced_bytes = st.total_produced_bytes.saturating_add(added as u64);
                    let end_byte = st.total_produced_bytes;
                    if end_sec > st.produced_end_sec {
                        st.produced_end_sec = end_sec;
                    }
                    let frag = BufferedFragment {
                        seq,
                        moof: moof_bytes,
                        mdat: mdat_bytes,
                        track_dts,
                        start_sec,
                        end_sec,
                        end_byte,
                        is_keyframe,
                    };
                    st.fragments.push_back(frag);
                    while st.ring_bytes > ROOM_RING_MAX_BYTES && st.fragments.len() > 1 {
                        if let Some(evicted) = st.fragments.pop_front() {
                            st.ring_bytes = st.ring_bytes.saturating_sub(evicted.byte_len());
                        }
                    }
                    drop(st);
                    let _ = seg_completed;
                    sess.notify.notify_waiters();
                }
                b"moov" if !init_done => {
                    let tracks = fmp4::extract_tracks(&bx);
                    let mime = fmp4::extract_mse_mime(&bx);
                    {
                        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
                        if let Some(first_track) = tracks.first() {
                            st.primary_track = Some((first_track.track_id, first_track.timescale));
                        }
                        st.mse_mime = mime;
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

    let stopped_intentionally = sess.stop.load(Ordering::Relaxed);
    let _ = child.start_kill();
    let exit_status = tokio::time::timeout(Duration::from_secs(2), child.wait())
        .await
        .ok()
        .and_then(Result::ok);
    let stderr = if let Some(h) = stderr_handle {
        tokio::time::timeout(Duration::from_secs(1), h)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
    } else {
        String::new()
    };
    if !stopped_intentionally && (exit_status.is_none_or(|s| !s.success()) || !stderr.is_empty()) {
        tracing::warn!(
            room_id = %sess.room_id,
            sid = %sess.sid,
            status = ?exit_status,
            stderr = %stderr,
            "shared ffmpeg exited unexpectedly"
        );
    } else if !stderr.is_empty() {
        tracing::debug!(
            room_id = %sess.room_id,
            sid = %sess.sid,
            status = ?exit_status,
            stderr = %stderr,
            "shared ffmpeg exited"
        );
    }
    {
        let mut st = sess.state.lock().unwrap_or_else(|e| e.into_inner());
        if !stopped_intentionally {
            if let Some(builder) = active_seg.take() {
                let sseq = st.next_seg_seq;
                st.next_seg_seq = st.next_seg_seq.saturating_add(1);
                st.push_segment(builder.finish(sseq));
            }
        }
        st.eof = true;
    }
    sess.stopped_flag.store(true, Ordering::Release);
    sess.stopped.notify_waiters();
    sess.notify.notify_waiters();
    {
        let mut map = hub.inner.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&sess.room_id)
            .is_some_and(|cur| Arc::ptr_eq(cur, &sess) && sess.active_readers.load(Ordering::Relaxed) == 0)
        {
            map.remove(&sess.room_id);
        }
    }
    {
        let mut by_sid = hub.inner.by_sid.lock().unwrap_or_else(|e| e.into_inner());
        if by_sid
            .get(&sess.sid)
            .is_some_and(|cur| Arc::ptr_eq(cur, &sess) && sess.active_readers.load(Ordering::Relaxed) == 0)
        {
            by_sid.remove(&sess.sid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_cap_and_timestamp_coverage() {
        assert_eq!(MAX_SHARED_ROOMS, 4);
        assert_eq!(ROOM_RING_MAX_BYTES, 96 * 1024 * 1024);

        let mut ring = RingState::new(100.0);
        assert!(ring.covers_timestamp(100.0, 104.0));
        assert!(!ring.covers_timestamp(100.0, 140.0));

        ring.fragments.push_back(BufferedFragment {
            seq: 5,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 50_000), (2, 240_000)],
            start_sec: 105.0,
            end_sec: 106.0,
            end_byte: 8,
            is_keyframe: true,
        });
        ring.fragments.push_back(BufferedFragment {
            seq: 6,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 60_000), (2, 288_000)],
            start_sec: 106.0,
            end_sec: 107.0,
            end_byte: 16,
            is_keyframe: true,
        });
        assert!(ring.covers_timestamp(100.0, 106.2));
        // Far-ahead timestamp (e.g. 564 when buffer is at 107) must NOT match stale buffer.
        assert!(!ring.covers_timestamp(100.0, 120.0));
        let (seq, start_sec, deltas, start_byte) =
            ring.pick_start_fragment(100.0, 106.2, None).expect("picked fragment");
        assert_eq!(seq, 6);
        assert_eq!(start_byte, 8);
        assert!((start_sec - 106.0).abs() < 1e-6);
        assert_eq!(deltas.get(&1), Some(&-60_000));
        assert_eq!(deltas.get(&2), Some(&-288_000));
    }

    #[test]
    fn picks_only_keyframe_and_falls_back_to_room_pos_on_stale_request() {
        let mut ring = RingState::new(40.0);
        ring.fragments.push_back(BufferedFragment {
            seq: 10,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 500_000)],
            start_sec: 50.0,
            end_sec: 51.0,
            end_byte: 1_000,
            is_keyframe: true,
        });
        ring.fragments.push_back(BufferedFragment {
            seq: 11,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 510_000)],
            start_sec: 51.0,
            end_sec: 52.0,
            end_byte: 2_000,
            is_keyframe: false,
        });
        ring.fragments.push_back(BufferedFragment {
            seq: 12,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 550_000)],
            start_sec: 55.0,
            end_sec: 56.0,
            end_byte: 3_000,
            is_keyframe: true,
        });
        ring.fragments.push_back(BufferedFragment {
            seq: 13,
            moof: Bytes::from_static(b"moof"),
            mdat: Bytes::from_static(b"mdat"),
            track_dts: vec![(1, 560_000)],
            start_sec: 56.0,
            end_sec: 57.0,
            end_byte: 4_000,
            is_keyframe: false,
        });

        let (seq, start_sec, _, _) = ring.pick_start_fragment(40.0, 51.5, None).expect("keyframe");
        assert_eq!(seq, 10);
        assert!((start_sec - 50.0).abs() < 1e-6);

        let (seq, start_sec, _, _) = ring.pick_start_fragment(40.0, 4.0, Some(56.2)).expect("stale fallback");
        assert_eq!(seq, 12);
        assert!((start_sec - 55.0).abs() < 1e-6);
    }

    #[test]
    fn satellite_pacing_keeps_buffer_anchored_to_room_pos() {
        let mut ring = RingState::new(100.0);
        // During initial fill (< 10s), never pause even if room_pos is at 100.0.
        ring.produced_end_sec = 106.0;
        assert!(!ring.should_pause_for_room_pos(100.0, Some(100.0)));

        // Once 25s ahead of room_pos (100.0), producer must pause so room_pos is never evicted.
        ring.produced_end_sec = 125.0;
        assert!(ring.should_pause_for_room_pos(100.0, Some(100.0)));

        // As room_pos advances to 110.0, producer resumes until 134.0.
        assert!(!ring.should_pause_for_room_pos(100.0, Some(110.0)));
    }

    #[test]
    fn segment_builder_groups_gop_fragments_and_flattens() {
        let mut builder = SegmentBuilder::new(Bytes::from_static(b"m0"), Bytes::from_static(b"d0"), 10.0, 11.0);
        builder.push(Bytes::from_static(b"m1"), Bytes::from_static(b"d1"), 12.2);
        assert!(builder.duration_sec() >= MIN_SEGMENT_DURATION_SECS);
        let seg = builder.finish(3);
        assert_eq!(seg.seq, 3);
        assert_eq!(&seg.flatten()[..], b"m0d0m1d1");
        assert!((seg.start_sec - 10.0).abs() < 1e-6);
        assert!((seg.end_sec - 12.2).abs() < 1e-6);
    }

    #[test]
    fn segment_builder_force_flushes_on_duration_or_size_cap() {
        let mut by_dur = SegmentBuilder::new(Bytes::from_static(b"m0"), Bytes::from_static(b"d0"), 0.0, 5.0);
        assert!(!by_dur.should_flush(false));
        assert!(by_dur.should_flush(true));
        by_dur.push(
            Bytes::from_static(b"m1"),
            Bytes::from_static(b"d1"),
            MAX_SEGMENT_DURATION_SECS,
        );
        assert!(by_dur.should_flush(false));

        let big = Bytes::from(vec![0u8; MAX_SEGMENT_BYTES]);
        let by_sz = SegmentBuilder::new(Bytes::from_static(b"m0"), big, 0.0, 1.0);
        assert!(by_sz.should_flush(false));
    }

    #[test]
    fn backpressure_tracks_slowest_reader_with_fast_reader_liveness() {
        let mut ring = RingState::new(0.0);
        ring.total_produced_bytes = 60 * 1024 * 1024;
        ring.reader_slots.insert(
            1,
            ReaderSlot {
                byte_pos: 2 * 1024 * 1024, // 58 MiB behind write head (>= 56 MiB)
                client_id: Some("slow".into()),
                cancel: Arc::new(Notify::new()),
            },
        );
        ring.reader_slots.insert(
            2,
            ReaderSlot {
                byte_pos: 10 * 1024 * 1024, // 50 MiB behind write head (>= 8 MiB headroom)
                client_id: Some("fast".into()),
                cancel: Arc::new(Notify::new()),
            },
        );
        assert!(ring.should_pause_for_readers());

        ring.reader_slots.get_mut(&2).unwrap().byte_pos = 56 * 1024 * 1024;
        assert!(!ring.should_pause_for_readers());
    }
}
