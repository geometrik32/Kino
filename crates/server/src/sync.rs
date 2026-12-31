//! Real-time multi-device playback synchronization (`POST /api/sync/join`,
//! `POST /api/sync/leave`, `GET /api/sync/ws`).

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Query, State,
    },
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use chrono::{DateTime, Utc};
use futures_util::{SinkExt, StreamExt};
use hmac::{Hmac, Mac};
use kino_core::{
    is_finished, MediaKind, Progress, ProgressUpdate, ReleaseChoiceUpdate, ReleaseRef, SyncClientMsg, SyncEventKind,
    SyncJoinRequest, SyncJoinResponse, SyncLeaveRequest, SyncMemberInfo, SyncServerMsg, SyncState,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use crate::{
    api::{infohash_ok, persist_progress, AppState, CurrentUser},
    db,
    error::AppError,
    userdata,
};

const TICKET_TTL_SECS: i64 = 120;
const JOIN_HANDSHAKE_TIMEOUT_MS: i64 = 15_000;
const HEARTBEAT_TIMEOUT_MS: i64 = 45_000;
/// Minimized mobile apps have JS timers suspended by the OS; keep their seat in the room up to 10 minutes.
const BACKGROUND_HEARTBEAT_TIMEOUT_MS: i64 = 10 * 60_000;
const WS_PING_INTERVAL_SECS: u64 = 15;
const BARRIER_TIMEOUT_MS: i64 = 30_000;
/// Shorter barrier timeout for unpause (`Play`) so older clients that don't ACK `Play` with `Ready` never stall the room for 30s.
const PLAY_BARRIER_TIMEOUT_MS: i64 = 1_300;
const DORMANT_ROOM_TTL_MS: i64 = 15 * 60_000;
/// Close any room that stays continuously paused for more than 30 minutes.
const PAUSED_ROOM_TTL_MS: i64 = 30 * 60_000;
const AUTO_SAVE_INTERVAL_MS: i64 = 10_000;
/// Minimum buffered seconds required from the weakest link before releasing a multi-viewer barrier when buffer telemetry is available.
const WEAKEST_LINK_MIN_BUFFER_SEC: f32 = 6.0;
const WEAKEST_LINK_BUFFER_WAIT_MAX_MS: i64 = 12_000;
const DRIFT_LOG_INTERVAL_MS: i64 = 10_000;
const MAX_ROOMS_PER_USER: usize = 8;
const MAX_MEMBERS_PER_ROOM: usize = 16;
const WS_OUTBOUND_CAPACITY: usize = 64;
const WS_MAX_MESSAGE_BYTES: usize = 16 * 1024;

pub(crate) const BROWSER_4K_ERROR_CODE: &str = "watch_party_4k_native_only";
pub(crate) const BROWSER_4K_MESSAGE: &str =
    "В этой комнате идёт 4K-видео. Для просмотра подключитесь через нативное приложение.";
pub(crate) const BROWSER_SOLO_4K_ERROR_CODE: &str = "browser_4k_native_only";
pub(crate) const BROWSER_SOLO_4K_MESSAGE: &str =
    "4K-видео недоступно в браузере. Откройте его в нативном приложении или выберите 1080p.";
const ROOM_HAS_BROWSER_4K_MESSAGE: &str =
    "4K-видео недоступно в браузере. Чтобы смотреть 4K, все участники должны подключиться через нативное приложение.";

pub(crate) fn is_4k_release(release: &ReleaseChoiceUpdate) -> bool {
    if let Some(q) = release.quality_key.as_deref().or(release.quality.as_deref()) {
        return kino_core::normalize_quality_key(q) == "2160p";
    }
    release
        .title
        .as_deref()
        .is_some_and(|t| kino_core::normalize_quality_key(&crate::torrent::title::parse_title(t).quality) == "2160p")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTicketClaims {
    pub uid: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub party_host: Option<i64>,
    pub kind: MediaKind,
    pub tmdb_id: i64,
    pub cid: String,
    pub exp: i64,
}

fn ticket_mac(secret: &[u8], payload: &str) -> Hmac<Sha256> {
    let key = Sha256::new().chain_update(secret).chain_update(b"kino-sync").finalize();
    let mut m = Hmac::<Sha256>::new_from_slice(&key).expect("HMAC accepts any key length");
    m.update(payload.as_bytes());
    m
}

pub fn issue_ticket(secret: &[u8], claims: &SyncTicketClaims) -> String {
    let payload = B64.encode(serde_json::to_vec(claims).expect("sync ticket claims serialize"));
    let sig = B64.encode(ticket_mac(secret, &payload).finalize().into_bytes());
    format!("{payload}.{sig}")
}

pub fn verify_ticket(secret: &[u8], token: &str, now: DateTime<Utc>) -> Option<SyncTicketClaims> {
    let (payload, sig) = token.split_once('.')?;
    ticket_mac(secret, payload).verify_slice(&B64.decode(sig).ok()?).ok()?;
    let claims: SyncTicketClaims = serde_json::from_slice(&B64.decode(payload).ok()?).ok()?;
    (claims.exp > now.timestamp()).then_some(claims)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RoomKey {
    pub user_id: i64,
    pub kind: MediaKind,
    pub tmdb_id: i64,
}

impl From<&kino_core::WatchPartyTarget> for RoomKey {
    fn from(target: &kino_core::WatchPartyTarget) -> Self {
        Self {
            user_id: target.host_id,
            kind: target.kind,
            tmdb_id: target.tmdb_id,
        }
    }
}

#[derive(Default)]
struct Measurements {
    cache: Option<(Option<f32>, Option<i64>)>,
    sampled: Option<i64>,
    drift: Option<(i64, f64)>,
    stalled_at: Option<i64>,
    stalls: u32,
}

struct Member {
    measured: Measurements,
    user_id: i64,
    client_id: String,
    device: String,
    native: bool,
    transcoded: bool,
    rtt_ms: Option<u32>,
    buffered_sec: Option<f32>,
    backgrounded: bool,
    last_drift_log_ms: i64,
    conn_id: u64,
    connected: bool,
    joined_at_ms: i64,
    last_seen_ms: i64,
    started: bool,
    ready: bool,
    buffering: bool,
    waiting_since_ms: Option<i64>,
    tx: Option<mpsc::Sender<SyncServerMsg>>,
}

impl Member {
    fn heartbeat_limit_ms(&self) -> i64 {
        if self.backgrounded {
            BACKGROUND_HEARTBEAT_TIMEOUT_MS
        } else {
            HEARTBEAT_TIMEOUT_MS
        }
    }

    fn is_live(&self, now_ms: i64) -> bool {
        if self.connected {
            now_ms - self.last_seen_ms <= self.heartbeat_limit_ms()
        } else {
            now_ms - self.joined_at_ms <= JOIN_HANDSHAKE_TIMEOUT_MS
        }
    }

    fn weakness_score(&self) -> i64 {
        let unready = if (!self.ready || self.buffering) && !self.backgrounded {
            100_000
        } else {
            0
        };
        let rtt = i64::from(self.rtt_ms.unwrap_or(0));
        let buf_penalty = match self.buffered_sec {
            Some(b) => ((15.0 - b.clamp(0.0, 15.0)) * 80.0) as i64,
            None => 0,
        };
        let non_native = if !self.native || self.transcoded { 40 } else { 0 };
        unready + rtt + buf_penalty + non_native
    }
}

struct Room {
    key: RoomKey,
    id: String,
    revision: u64,
    season: i32,
    episode: i32,
    release: ReleaseChoiceUpdate,
    file_index: Option<i32>,
    anchor_pos: f64,
    anchor_at_ms: i64,
    scheduled_start_ms: Option<i64>,
    duration_sec: Option<f64>,
    paused: bool,
    paused_since_ms: Option<i64>,
    waiting: bool,
    waiting_for: Vec<String>,
    rate: f32,
    audio_track: Option<String>,
    sound_client_id: Option<String>,
    guest_sound: HashMap<i64, String>,
    last_device: String,
    last_saved_ms: i64,
    guest_last_saved_ms: HashMap<i64, i64>,
    dormant_since_ms: Option<i64>,
    play_barrier_deadline_ms: Option<i64>,
    members: Vec<Member>,
}

#[derive(Debug, Clone)]
pub struct LiveWatchParty {
    pub target: kino_core::WatchPartyTarget,
    pub member_user_ids: Vec<i64>,
    pub season: i32,
    pub episode: i32,
    pub position_sec: f64,
    pub duration_sec: Option<f64>,
}

#[derive(Debug, Clone)]
pub struct SaveJob {
    pub user_id: i64,
    pub update: ProgressUpdate,
}

fn sanitize_pos(pos: f64, duration: Option<f64>) -> f64 {
    if !pos.is_finite() {
        return 0.0;
    }
    let pos = pos.max(0.0);
    match duration {
        Some(d) if d.is_finite() && d > 0.0 => pos.min(d),
        _ => pos,
    }
}

fn sanitize_duration(duration: Option<f64>) -> Option<f64> {
    duration.filter(|d| d.is_finite() && *d > 0.0)
}

fn sanitize_rate(rate: f32) -> f32 {
    if rate.is_finite() {
        rate.clamp(0.25, 4.0)
    } else {
        1.0
    }
}

fn device_label(device: &str) -> String {
    let device = device.trim();
    if device.is_empty() {
        "Устройство".to_owned()
    } else {
        device.chars().take(64).collect()
    }
}

impl Room {
    /// True while a sole member is still loading/connecting before the player reports `Ready`.
    fn startup_pending(&self) -> bool {
        self.members.len() == 1 && !self.members[0].ready
    }

    fn current_pos(&self, now_ms: i64) -> f64 {
        if self.paused || self.waiting || self.startup_pending() {
            return self.anchor_pos;
        }
        let dt = ((now_ms - self.anchor_at_ms).max(0) as f64) / 1000.0;
        sanitize_pos(self.anchor_pos + dt * f64::from(self.rate), self.duration_sec)
    }

    fn requires_shared_transcode(&self) -> bool {
        self.members.len() > 1 && self.members.iter().any(|m| !m.native || m.transcoded)
    }

    fn has_active_transcode_member(&self) -> bool {
        self.members.iter().any(|m| !m.native || m.transcoded)
    }

    fn has_browser_member(&self) -> bool {
        self.members.iter().any(|m| !m.native)
    }

    fn weakest_member_index(&self) -> Option<usize> {
        if self.members.len() <= 1 {
            return None;
        }
        self.members
            .iter()
            .enumerate()
            .filter(|(_, m)| !m.backgrounded)
            .max_by_key(|(_, m)| m.weakness_score())
            .map(|(idx, _)| idx)
    }

    fn compute_start_lead_ms(&self) -> i64 {
        if self.members.len() <= 1 {
            return 0;
        }
        let Some(max_rtt) = self
            .members
            .iter()
            .filter(|m| !m.backgrounded)
            .filter_map(|m| m.rtt_ms)
            .max()
        else {
            return 0;
        };
        (i64::from(max_rtt) / 2 + 180).clamp(200, 500)
    }

    fn recompute_waiting(&mut self, now_ms: i64) {
        let mut names = Vec::new();
        let ongoing = !self.waiting
            && self.play_barrier_deadline_ms.is_none()
            && self.members.iter().any(|m| m.started && m.ready && !m.backgrounded);
        for m in &self.members {
            if ongoing && !m.started {
                continue;
            }
            if m.backgrounded {
                continue;
            }
            let low_initial_buffer = m
                .waiting_since_ms
                .is_some_and(|since| now_ms - since < WEAKEST_LINK_BUFFER_WAIT_MAX_MS)
                && m.buffered_sec.is_some_and(|b| b < WEAKEST_LINK_MIN_BUFFER_SEC);
            if (!m.ready || m.buffering || low_initial_buffer) && !names.contains(&m.device) {
                names.push(m.device.clone());
            }
        }
        let active_fg = self.members.iter().filter(|m| !m.backgrounded).count();
        let should_wait = !self.paused && self.members.len() > 1 && active_fg > 0 && !names.is_empty();
        if should_wait && !self.waiting {
            self.anchor_pos = self.current_pos(now_ms);
            self.anchor_at_ms = now_ms;
            self.scheduled_start_ms = None;
        } else if !should_wait && self.waiting {
            let lead = self.compute_start_lead_ms();
            self.anchor_at_ms = now_ms + lead;
            self.scheduled_start_ms = (lead > 0).then_some(now_ms + lead);
        }
        self.waiting = should_wait;
        self.waiting_for = names;
        if !should_wait {
            self.play_barrier_deadline_ms = None;
        }
    }

    fn ensure_sound_owner(&mut self) {
        let valid = self.sound_client_id.as_deref().is_some_and(|cid| {
            self.members
                .iter()
                .any(|m| m.user_id == self.key.user_id && m.client_id == cid)
        });
        if !valid {
            self.sound_client_id = self
                .members
                .iter()
                .find(|m| m.user_id == self.key.user_id)
                .map(|m| m.client_id.clone());
        }
        self.guest_sound
            .retain(|uid, cid| self.members.iter().any(|m| m.user_id == *uid && m.client_id == *cid));
        self.guest_last_saved_ms
            .retain(|uid, _| self.members.iter().any(|m| m.user_id == *uid));
        for m in self.members.iter().filter(|m| m.user_id != self.key.user_id) {
            self.guest_sound.entry(m.user_id).or_insert_with(|| m.client_id.clone());
        }
    }

    fn snapshot(&self, now_ms: i64, updated_by: Option<String>, event: SyncEventKind) -> SyncState {
        let force_transcode = self.requires_shared_transcode();
        let weakest_idx = self.weakest_member_index();
        let weakest_client_id = weakest_idx.map(|i| self.members[i].client_id.clone());
        let start_at_server_ms = if !self.paused && !self.waiting {
            self.scheduled_start_ms.filter(|&t| t > now_ms)
        } else {
            None
        };
        SyncState {
            revision: self.revision,
            kind: self.key.kind,
            tmdb_id: self.key.tmdb_id,
            season: self.season,
            episode: self.episode,
            release: self.release.clone(),
            position_sec: self.current_pos(now_ms),
            duration_sec: self.duration_sec,
            paused: self.paused,
            waiting: self.waiting,
            waiting_for: if self.waiting {
                self.waiting_for.clone()
            } else {
                Vec::new()
            },
            rate: self.rate,
            audio_track: self.audio_track.clone(),
            sound_client_id: self.sound_client_id.clone(),
            server_now_ms: now_ms,
            updated_by,
            event,
            members: self
                .members
                .iter()
                .enumerate()
                .map(|(idx, m)| SyncMemberInfo {
                    client_id: m.client_id.clone(),
                    device: m.device.clone(),
                    ready: m.ready,
                    buffering: m.buffering,
                    same_account: m.user_id == self.key.user_id,
                    native: m.native,
                    rtt_ms: m.rtt_ms,
                    buffered_sec: m.buffered_sec,
                    backgrounded: m.backgrounded,
                    weakest_link: weakest_idx == Some(idx),
                })
                .collect(),
            force_transcode,
            shared_room_id: force_transcode.then(|| self.id.clone()),
            start_at_server_ms,
            weakest_client_id,
            pause_catchup: event == SyncEventKind::Pause && self.members.len() > 1,
        }
    }

    fn state_for(&self, mut state: SyncState, user_id: i64) -> SyncState {
        if user_id != self.key.user_id {
            state.sound_client_id = self.guest_sound.get(&user_id).cloned();
            for (info, member) in state.members.iter_mut().zip(&self.members) {
                info.same_account = member.user_id == user_id;
            }
        }
        state
    }

    fn lag_for(&self, idx: usize, now: i64) -> Option<u32> {
        if self.paused || self.waiting {
            return None;
        }
        let lag = |m: &Member| {
            if !m.connected || m.backgrounded || !m.started {
                return None;
            }
            if let Some(since) = m.measured.stalled_at {
                return Some((now - since).max(0) as f64 / 1000.);
            }
            m.measured.drift.filter(|(at, _)| now - *at < 6500).map(|(_, d)| -d)
        };
        let own = lag(&self.members[idx])?;
        self.members
            .iter()
            .filter_map(lag)
            .map(|other| other - own)
            .filter(|gap| *gap > 3.)
            .map(|gap| gap.round() as u32)
            .max()
    }

    fn broadcast(&self, state: &SyncState) {
        for m in &self.members {
            if let Some(tx) = &m.tx {
                let _ = tx.try_send(SyncServerMsg::State(Box::new(self.state_for(state.clone(), m.user_id))));
            }
        }
    }

    fn make_save_job(
        &mut self,
        user_id: i64,
        now_ms: i64,
        pos_override: Option<f64>,
        finished: bool,
    ) -> Option<SaveJob> {
        let duration = self.duration_sec.unwrap_or(0.0);
        let raw_pos = if finished && duration > 0.0 {
            duration
        } else {
            pos_override.unwrap_or_else(|| self.current_pos(now_ms))
        };
        let pos = sanitize_pos(raw_pos, Some(duration).filter(|d| *d > 0.0));
        if duration <= 0.0 && !finished && pos < 1.0 {
            return None;
        }
        let device = if user_id == self.key.user_id {
            self.last_saved_ms = now_ms;
            self.last_device.clone()
        } else {
            self.guest_last_saved_ms.insert(user_id, now_ms);
            self.members.iter().find(|m| m.user_id == user_id)?.device.clone()
        };
        let playback_started_at_ms = if self.key.kind == MediaKind::Movie {
            self.members
                .iter()
                .filter(|m| m.user_id == user_id)
                .map(|m| m.joined_at_ms)
                .min()
        } else {
            None
        };
        Some(SaveJob {
            user_id,
            update: ProgressUpdate {
                kind: self.key.kind,
                tmdb_id: self.key.tmdb_id,
                season: if self.key.kind == MediaKind::Tv { self.season } else { 0 },
                episode: if self.key.kind == MediaKind::Tv {
                    self.episode
                } else {
                    0
                },
                position_sec: pos,
                duration_sec: duration.max(0.0),
                release: self.file_index.map(|file_index| ReleaseRef {
                    infohash: self.release.infohash.clone(),
                    file_index,
                    title: self.release.title.clone(),
                }),
                device: Some(device),
                playback_started_at_ms,
                watched_sec: None,
            },
        })
    }

    fn save_due(&self, user_id: i64, now_ms: i64) -> bool {
        let last_saved = if user_id == self.key.user_id {
            self.last_saved_ms
        } else {
            self.guest_last_saved_ms.get(&user_id).copied().unwrap_or(0)
        };
        !self.paused && !self.waiting && !self.startup_pending() && now_ms - last_saved >= AUTO_SAVE_INTERVAL_MS
    }
}

/// Coordinates active playback rooms per `(user_id, kind, tmdb_id)`.
#[derive(Default)]
pub struct SyncHub {
    rooms: Mutex<HashMap<RoomKey, Arc<Mutex<Room>>>>,
    closed_rooms: Mutex<Vec<String>>,
    next_conn_id: AtomicU64,
}

impl SyncHub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn drain_closed_rooms(&self) -> Vec<String> {
        let mut q = self.closed_rooms.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut *q)
    }

    /// Returns the authoritative current playback position of an active sync room by its `room_id`.
    pub fn room_position(&self, room_id: &str) -> Option<f64> {
        if room_id.is_empty() {
            return None;
        }
        let now_ms = Self::now_ms();
        let rooms = self.rooms.lock().expect("sync rooms lock");
        for room_arc in rooms.values() {
            let room = room_arc.lock().expect("sync room lock");
            if room.id == room_id && room.members.iter().any(|m| m.is_live(now_ms)) {
                return Some(room.current_pos(now_ms));
            }
        }
        None
    }

    fn record_closed_room(&self, room_id: String) {
        if room_id.is_empty() {
            return;
        }
        let mut q = self.closed_rooms.lock().unwrap_or_else(|e| e.into_inner());
        if !q.contains(&room_id) {
            q.push(room_id);
        }
    }

    pub fn diagnostics(&self) -> Vec<kino_core::PlaybackDiagnostics> {
        let now = Self::now_ms();
        let mut rows = Vec::new();
        let rooms = self.rooms.lock().expect("sync rooms lock");
        for room in rooms.values() {
            let room = room.lock().expect("sync room lock");
            for m in room.members.iter().filter(|m| m.connected && m.is_live(now)) {
                let fresh = m.measured.sampled.is_some_and(|at| now - at < 10000);
                let (behind, bytes) = m.measured.cache.filter(|_| fresh).unwrap_or_default();
                rows.push(kino_core::PlaybackDiagnostics {
                    title: room
                        .release
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("Фильм №{}", room.key.tmdb_id)),
                    user_id: m.user_id,
                    device: m.device.clone(),
                    rtt_ms: m.rtt_ms,
                    ahead: m.buffered_sec.filter(|_| fresh),
                    behind,
                    bytes,
                    drift: m
                        .measured
                        .drift
                        .filter(|(at, _)| now - at < 6500 && !room.paused && !room.waiting)
                        .map(|(_, d)| d),
                    status: if m.backgrounded {
                        "В фоне"
                    } else if room.paused {
                        "Пауза"
                    } else if m.measured.stalled_at.is_some() {
                        "Подгрузка"
                    } else if !m.ready || room.waiting {
                        "Подготовка"
                    } else {
                        "Просмотр"
                    }
                    .into(),
                    transcoded: m.transcoded,
                    stalls: m.measured.stalls,
                });
            }
        }
        rows.sort_by(|a, b| (&a.title, a.user_id, &a.device).cmp(&(&b.title, b.user_id, &b.device)));
        rows
    }

    pub fn watch_parties(&self) -> Vec<LiveWatchParty> {
        let now_ms = Self::now_ms();
        let rooms = self.rooms.lock().expect("sync rooms lock");
        let mut parties = Vec::new();
        for (key, room) in rooms.iter() {
            let room = room.lock().expect("sync room lock");
            let has_started = room
                .members
                .iter()
                .any(|m| m.connected && m.started && m.is_live(now_ms));
            if !has_started {
                continue;
            }
            let mut live_members: Vec<(&Member, i64)> = room
                .members
                .iter()
                .filter(|m| m.connected && m.is_live(now_ms))
                .map(|m| (m, m.joined_at_ms))
                .collect();
            live_members.sort_by_key(|(_, joined)| *joined);
            let mut member_user_ids = Vec::new();
            for (m, _) in live_members {
                if !member_user_ids.contains(&m.user_id) {
                    member_user_ids.push(m.user_id);
                }
            }
            parties.push(LiveWatchParty {
                target: kino_core::WatchPartyTarget {
                    host_id: key.user_id,
                    kind: key.kind,
                    tmdb_id: key.tmdb_id,
                    room_id: room.id.clone(),
                },
                member_user_ids,
                season: room.season,
                episode: room.episode,
                position_sec: room.current_pos(now_ms),
                duration_sec: room.duration_sec,
            });
        }
        parties.sort_by(|a, b| (&a.target.host_id, &a.target.room_id).cmp(&(&b.target.host_id, &b.target.room_id)));
        parties
    }

    fn join_party(&self, user_id: i64, req: &kino_core::WatchPartyJoin, now_ms: i64) -> Result<SyncState, AppError> {
        let key = RoomKey::from(&req.target);
        let closed = |reason: &str| {
            tracing::info!(
                user_id,
                host_id = req.target.host_id,
                kind = req.target.kind.as_str(),
                tmdb_id = req.target.tmdb_id,
                req_room_id = %req.target.room_id,
                client_id = %req.client_id,
                device = %req.device,
                reason,
                "watch party join rejected: room closed"
            );
            AppError::new(
                axum::http::StatusCode::NOT_FOUND,
                "watch_party_closed",
                "Этот совместный просмотр уже закончился",
            )
        };
        let rooms = self.rooms.lock().expect("sync rooms lock");
        let Some(room_arc) = rooms.get(&key) else {
            return Err(closed("room_not_found"));
        };
        let mut room = room_arc.lock().expect("sync room lock");
        let has_live_member = room.members.iter().any(|m| {
            if m.connected {
                (m.started || m.user_id != key.user_id) && m.is_live(now_ms)
            } else {
                now_ms - m.joined_at_ms <= JOIN_HANDSHAKE_TIMEOUT_MS
            }
        });
        let dormant_alive = room.members.is_empty()
            && room
                .dormant_since_ms
                .is_some_and(|since| now_ms - since < DORMANT_ROOM_TTL_MS);
        if room.id != req.target.room_id {
            return Err(closed("room_id_mismatch"));
        }
        if !has_live_member && !dormant_alive {
            return Err(closed("no_live_members"));
        }
        if !req.native && is_4k_release(&room.release) {
            tracing::info!(
                user_id,
                host_id = req.target.host_id,
                room_id = %room.id,
                client_id = %req.client_id,
                device = %req.device,
                "watch party join rejected: 4K requires native app"
            );
            return Err(AppError::new(
                axum::http::StatusCode::CONFLICT,
                BROWSER_4K_ERROR_CODE,
                BROWSER_4K_MESSAGE,
            ));
        }
        room.dormant_since_ms = None;
        if let Some(member) = room.members.iter_mut().find(|m| m.client_id == req.client_id) {
            if member.user_id != user_id {
                tracing::warn!(
                    user_id,
                    existing_user_id = member.user_id,
                    client_id = %req.client_id,
                    "watch party join rejected: client_id belongs to another user"
                );
                return Err(AppError::bad_request("invalid party client"));
            }
            member.native = req.native;
            if !req.native {
                member.transcoded = true;
            }
            member.backgrounded = false;
            member.joined_at_ms = now_ms;
            member.last_seen_ms = now_ms;
        } else {
            if room.members.len() >= MAX_MEMBERS_PER_ROOM {
                tracing::warn!(
                    user_id,
                    room_id = %room.id,
                    members = room.members.len(),
                    "watch party join rejected: room full"
                );
                return Err(AppError::new(
                    axum::http::StatusCode::CONFLICT,
                    "watch_party_full",
                    "В совместном просмотре больше нет свободных мест",
                ));
            }
            room.members.push(Member {
                user_id,
                client_id: req.client_id.clone(),
                device: device_label(&req.device),
                native: req.native,
                transcoded: !req.native,
                rtt_ms: None,
                measured: Measurements::default(),
                buffered_sec: None,
                backgrounded: false,
                last_drift_log_ms: 0,
                conn_id: 0,
                connected: false,
                joined_at_ms: now_ms,
                last_seen_ms: now_ms,
                started: false,
                ready: false,
                buffering: true,
                waiting_since_ms: Some(now_ms),
                tx: None,
            });
        }
        room.ensure_sound_owner();
        room.recompute_waiting(now_ms);
        room.revision += 1;
        let state = room.snapshot(now_ms, Some(req.client_id.clone()), SyncEventKind::Members);
        tracing::info!(
            user_id,
            host_id = key.user_id,
            room_id = %room.id,
            kind = key.kind.as_str(),
            tmdb_id = key.tmdb_id,
            season = room.season,
            episode = room.episode,
            client_id = %req.client_id,
            device = %req.device,
            native = req.native,
            force_transcode = state.force_transcode,
            pos = state.position_sec,
            paused = state.paused,
            waiting = state.waiting,
            members = state.members.len(),
            "watch party member joined"
        );
        room.broadcast(&state);
        Ok(room.state_for(state, user_id))
    }

    /// Snapshot of currently active players across all users (`user_id -> (kind, tmdb_id, season, episode, paused)`).
    pub fn active_watchers(&self) -> HashMap<i64, (MediaKind, i64, i32, i32, bool)> {
        let now = Self::now_ms();
        let rooms = self.rooms.lock().expect("sync rooms lock");
        let mut out: HashMap<i64, (MediaKind, i64, i32, i32, bool)> = HashMap::new();
        for (key, room_arc) in rooms.iter() {
            if let Ok(room) = room_arc.try_lock() {
                for member in room.members.iter().filter(|m| m.is_live(now)) {
                    out.entry(member.user_id).or_insert((
                        key.kind,
                        key.tmdb_id,
                        room.season,
                        room.episode,
                        room.paused,
                    ));
                }
            }
        }
        out
    }

    fn now_ms() -> i64 {
        Utc::now().timestamp_millis()
    }

    /// True when at least one live player room actively loaded a file from `hash` (`file_index` set).
    pub fn has_playing_hash(&self, hash: &str) -> bool {
        self.has_playing_hash_at(hash, Self::now_ms())
    }

    fn has_playing_hash_at(&self, hash: &str, now_ms: i64) -> bool {
        if hash.is_empty() {
            return false;
        }
        let room_list: Vec<Arc<Mutex<Room>>> = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms.values().cloned().collect()
        };
        room_list.into_iter().any(|room_arc| {
            let room = room_arc.lock().expect("sync room lock");
            room.file_index.is_some()
                && room.release.infohash.eq_ignore_ascii_case(hash)
                && room.members.iter().any(|m| m.is_live(now_ms))
        })
    }

    /// Broadcasts `PreloadReady` to active players watching `(kind, tmdb_id)` when their download finishes.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_preload_ready(
        &self,
        ready_users: &[i64],
        kind: MediaKind,
        tmdb_id: i64,
        season: i32,
        episode: i32,
        infohash: &str,
        title: Option<&str>,
        quality: Option<&str>,
        voice: Option<&str>,
    ) {
        self.notify_preload_ready_at(
            ready_users,
            kind,
            tmdb_id,
            season,
            episode,
            infohash,
            title,
            quality,
            voice,
            Self::now_ms(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn notify_preload_ready_at(
        &self,
        ready_users: &[i64],
        kind: MediaKind,
        tmdb_id: i64,
        season: i32,
        episode: i32,
        infohash: &str,
        title: Option<&str>,
        quality: Option<&str>,
        voice: Option<&str>,
        now_ms: i64,
    ) {
        if infohash.is_empty() {
            return;
        }
        let room_list: Vec<(RoomKey, Arc<Mutex<Room>>)> = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms
                .iter()
                .filter(|(k, _)| k.kind == kind && k.tmdb_id == tmdb_id)
                .map(|(k, v)| (*k, v.clone()))
                .collect()
        };
        let msg = SyncServerMsg::PreloadReady {
            kind,
            tmdb_id,
            season,
            episode,
            infohash: infohash.to_ascii_lowercase(),
            title: title.map(str::to_owned),
            quality: quality.map(str::to_owned),
            voice: voice.map(str::to_owned),
        };
        for (_, room_arc) in room_list {
            let room = room_arc.lock().expect("sync room lock");
            let has_live = room.members.iter().any(|m| m.is_live(now_ms));
            if !has_live {
                continue;
            }
            for m in &room.members {
                if ready_users.contains(&m.user_id) || room.release.infohash.eq_ignore_ascii_case(infohash) {
                    if let Some(tx) = &m.tx {
                        let _ = tx.try_send(msg.clone());
                    }
                }
            }
        }
    }

    /// Checks whether an incoming HTTP `PUT /api/progress` is compatible with
    /// any currently active sync room (preventing stale devices from overwriting
    /// a multi-device room's live timecode, while letting a sole viewer advance
    /// and resync the room's anchor).
    pub fn should_accept_http_progress(&self, user_id: i64, u: &ProgressUpdate) -> bool {
        let (season, episode) = match u.kind {
            MediaKind::Movie => (0, 0),
            MediaKind::Tv => (u.season, u.episode),
        };
        if is_finished(u.position_sec, u.duration_sec) {
            return true;
        }
        let incoming_device = u.device.as_deref().map(device_label);
        let now_ms = Self::now_ms();
        let rooms = self.rooms.lock().expect("sync rooms lock");
        rooms
            .iter()
            .filter(|(key, _)| key.kind == u.kind && key.tmdb_id == u.tmdb_id)
            .all(|(key, room)| {
                let mut room = room.lock().expect("sync room lock");
                if !room.members.iter().any(|m| m.user_id == user_id) {
                    return true;
                }
                if (room.season, room.episode) != (season, episode) {
                    tracing::warn!(
                        user_id,
                        kind = u.kind.as_str(),
                        tmdb_id = u.tmdb_id,
                        room_season = room.season,
                        room_episode = room.episode,
                        incoming_season = season,
                        incoming_episode = episode,
                        incoming_pos = u.position_sec,
                        "http progress rejected: episode mismatch with active room"
                    );
                    return false;
                }
                let room_pos = room.current_pos(now_ms);
                let solo_owner = room.members.len() == 1 && room.members[0].user_id == user_id;
                let same_device = solo_owner && incoming_device.as_deref().is_some_and(|d| d == room.members[0].device);
                let accept = if solo_owner {
                    same_device || u.position_sec >= room_pos - 1.0 || (u.position_sec - room_pos).abs() <= 6.0
                } else {
                    (u.position_sec - room_pos).abs() <= 15.0
                };
                if accept && solo_owner && (u.position_sec - room_pos).abs() > 1.0 {
                    let sanitized = sanitize_pos(u.position_sec, room.duration_sec);
                    room.anchor_pos = sanitized;
                    room.anchor_at_ms = now_ms;
                    if let Some(d) = sanitize_duration(Some(u.duration_sec)) {
                        if room.duration_sec.is_none() {
                            room.duration_sec = Some(d);
                        }
                    }
                    tracing::info!(
                        user_id,
                        room_host = key.user_id,
                        kind = u.kind.as_str(),
                        tmdb_id = u.tmdb_id,
                        prev_room_pos = room_pos,
                        synced_pos = sanitized,
                        device = ?incoming_device,
                        "synced solo room anchor from http progress"
                    );
                } else if !accept {
                    tracing::warn!(
                        user_id,
                        room_host = key.user_id,
                        kind = u.kind.as_str(),
                        tmdb_id = u.tmdb_id,
                        incoming_pos = u.position_sec,
                        room_pos,
                        members = room.members.len(),
                        paused = room.paused,
                        waiting = room.waiting,
                        device = ?incoming_device,
                        "http progress rejected by active sync room"
                    );
                }
                accept
            })
    }

    #[cfg(test)]
    pub fn join_in_memory(
        &self,
        user_id: i64,
        req: &SyncJoinRequest,
        saved_progress: &[Progress],
        saved_audio_track: Option<String>,
        now_ms: i64,
    ) -> (SyncState, bool) {
        self.try_join_in_memory(user_id, req, saved_progress, saved_audio_track, now_ms)
            .expect("join_in_memory failed in test")
    }

    pub fn try_join_in_memory(
        &self,
        user_id: i64,
        req: &SyncJoinRequest,
        saved_progress: &[Progress],
        saved_audio_track: Option<String>,
        now_ms: i64,
    ) -> Result<(SyncState, bool), AppError> {
        let key = RoomKey {
            user_id,
            kind: req.kind,
            tmdb_id: req.tmdb_id,
        };
        let (season, episode) = match req.kind {
            MediaKind::Movie => (0, 0),
            MediaKind::Tv => (req.season.max(1), req.episode.max(1)),
        };
        let saved_pos_for = |s: i32, e: i32| -> f64 {
            saved_progress
                .iter()
                .find(|p| p.season == s && p.episode == e && !p.finished)
                .map(|p| p.position_sec)
                .unwrap_or(0.0)
        };
        let device = device_label(&req.device);

        let initial_pos = req
            .reconnect_pos
            .filter(|p| p.is_finite() && *p >= 0.0)
            .unwrap_or_else(|| saved_pos_for(season, episode));

        // Look up or insert the room atomically under `self.rooms` to eliminate join TOCTOU races.
        let (room_arc, created_new) = {
            let mut rooms = self.rooms.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = rooms.get(&key).cloned() {
                (existing, false)
            } else {
                if !req.native && is_4k_release(&req.release) {
                    return Err(AppError::new(
                        axum::http::StatusCode::CONFLICT,
                        BROWSER_SOLO_4K_ERROR_CODE,
                        BROWSER_SOLO_4K_MESSAGE,
                    ));
                }
                // Cap active rooms per user so a single account cannot bloat hub memory.
                let user_rooms = rooms.keys().filter(|k| k.user_id == user_id).count();
                if user_rooms >= MAX_ROOMS_PER_USER {
                    if let Some(oldest_key) = rooms
                        .iter()
                        .filter(|(k, _)| k.user_id == user_id)
                        .min_by_key(|(_, r)| r.lock().unwrap_or_else(|e| e.into_inner()).anchor_at_ms)
                        .map(|(k, _)| *k)
                    {
                        if let Some(evicted) = rooms.remove(&oldest_key) {
                            let rid = evicted.lock().unwrap_or_else(|e| e.into_inner()).id.clone();
                            self.record_closed_room(rid);
                        }
                    }
                }
                let init_paused = req.paused.unwrap_or(false);
                let room = Room {
                    key,
                    id: format!("{:032x}", rand::random::<u128>()),
                    revision: 1,
                    season,
                    episode,
                    release: req.release.clone(),
                    file_index: None,
                    anchor_pos: initial_pos,
                    anchor_at_ms: now_ms,
                    scheduled_start_ms: None,
                    duration_sec: None,
                    paused: init_paused,
                    paused_since_ms: init_paused.then_some(now_ms),
                    waiting: false,
                    waiting_for: Vec::new(),
                    rate: 1.0,
                    audio_track: saved_audio_track.clone(),
                    sound_client_id: Some(req.client_id.clone()),
                    guest_sound: HashMap::new(),
                    last_device: device.clone(),
                    last_saved_ms: now_ms,
                    guest_last_saved_ms: HashMap::new(),
                    dormant_since_ms: None,
                    play_barrier_deadline_ms: None,
                    members: vec![Member {
                        user_id,
                        client_id: req.client_id.clone(),
                        device: device.clone(),
                        native: req.native,
                        transcoded: !req.native,
                        rtt_ms: None,
                        measured: Measurements::default(),
                        buffered_sec: None,
                        backgrounded: false,
                        last_drift_log_ms: 0,
                        conn_id: 0,
                        connected: false,
                        joined_at_ms: now_ms,
                        last_seen_ms: now_ms,
                        started: false,
                        ready: false,
                        buffering: true,
                        waiting_since_ms: Some(now_ms),
                        tx: None,
                    }],
                };
                let arc = Arc::new(Mutex::new(room));
                rooms.insert(key, arc.clone());
                (arc, true)
            }
        };

        let mut room = room_arc.lock().unwrap_or_else(|e| e.into_inner());
        if created_new {
            let state = room.snapshot(now_ms, Some(req.client_id.clone()), SyncEventKind::Snapshot);
            return Ok((state, false));
        }

        if room.members.is_empty() {
            if !req.native && is_4k_release(&req.release) {
                return Err(AppError::new(
                    axum::http::StatusCode::CONFLICT,
                    BROWSER_SOLO_4K_ERROR_CODE,
                    BROWSER_SOLO_4K_MESSAGE,
                ));
            }
            room.revision += 1;
            let keep_dormant_id = room.dormant_since_ms.is_some()
                && req.reconnect_pos.is_some()
                && room.season == season
                && room.episode == episode
                && room.release.infohash == req.release.infohash;
            if !keep_dormant_id {
                let prev_id = std::mem::replace(&mut room.id, format!("{:032x}", rand::random::<u128>()));
                self.record_closed_room(prev_id);
            }
            let init_paused = req.paused.unwrap_or(false);
            room.dormant_since_ms = None;
            room.season = season;
            room.episode = episode;
            room.release = req.release.clone();
            room.file_index = None;
            room.anchor_pos = initial_pos;
            room.anchor_at_ms = now_ms;
            room.scheduled_start_ms = None;
            room.duration_sec = None;
            room.paused = init_paused;
            room.paused_since_ms = init_paused.then_some(now_ms);
            room.waiting = false;
            room.waiting_for.clear();
            room.rate = 1.0;
            room.audio_track = saved_audio_track;
            room.sound_client_id = Some(req.client_id.clone());
            room.last_device = device.clone();
            room.last_saved_ms = now_ms;
            room.members.push(Member {
                user_id,
                client_id: req.client_id.clone(),
                device,
                native: req.native,
                transcoded: !req.native,
                rtt_ms: None,
                measured: Measurements::default(),
                buffered_sec: None,
                backgrounded: false,
                last_drift_log_ms: 0,
                conn_id: 0,
                connected: false,
                joined_at_ms: now_ms,
                last_seen_ms: now_ms,
                started: false,
                ready: false,
                buffering: true,
                waiting_since_ms: Some(now_ms),
                tx: None,
            });
            let state = room.snapshot(now_ms, Some(req.client_id.clone()), SyncEventKind::Snapshot);
            return Ok((state, false));
        }

        let switching_to_4k = (req.explicit_release || req.explicit_episode) && is_4k_release(&req.release);
        if switching_to_4k && (!req.native || room.has_browser_member()) {
            return Err(AppError::new(
                axum::http::StatusCode::CONFLICT,
                BROWSER_4K_ERROR_CODE,
                ROOM_HAS_BROWSER_4K_MESSAGE,
            ));
        }
        if !req.native && is_4k_release(&room.release) && !(req.explicit_release && !is_4k_release(&req.release)) {
            return Err(AppError::new(
                axum::http::StatusCode::CONFLICT,
                BROWSER_4K_ERROR_CODE,
                BROWSER_4K_MESSAGE,
            ));
        }

        if req.explicit_episode && (room.season != season || room.episode != episode) {
            self.record_closed_room(room.id.clone());
            room.season = season;
            room.episode = episode;
            room.release = req.release.clone();
            room.file_index = None;
            room.anchor_pos = saved_pos_for(season, episode);
            room.anchor_at_ms = now_ms;
            room.scheduled_start_ms = None;
            room.duration_sec = None;
            room.paused = false;
            room.paused_since_ms = None;
            for m in &mut room.members {
                m.ready = false;
                m.buffering = true;
                m.waiting_since_ms = Some(now_ms);
            }
        } else if req.explicit_release && room.release.infohash != req.release.infohash {
            self.record_closed_room(room.id.clone());
            room.anchor_pos = room.current_pos(now_ms);
            room.anchor_at_ms = now_ms;
            room.scheduled_start_ms = None;
            room.release = req.release.clone();
            room.file_index = None;
            room.duration_sec = None;
            for m in &mut room.members {
                m.ready = false;
                m.buffering = true;
                m.waiting_since_ms = Some(now_ms);
            }
        }

        room.last_device = device.clone();
        let sole_self_rejoin = room.members.len() == 1 && room.members.iter().any(|m| m.client_id == req.client_id);
        if let Some(m) = room.members.iter_mut().find(|m| m.client_id == req.client_id) {
            m.device = device;
            m.native = req.native;
            if !req.native {
                m.transcoded = true;
            }
            m.backgrounded = false;
            m.joined_at_ms = now_ms;
            m.last_seen_ms = now_ms;
            if req.reconnect_pos.is_none() {
                m.started = false;
                m.ready = false;
                m.buffering = true;
                m.waiting_since_ms = Some(now_ms);
            }
            if sole_self_rejoin {
                if let Some(p) = req.paused {
                    room.paused = p;
                    room.paused_since_ms = p.then_some(now_ms);
                }
                if let Some(rpos) = req.reconnect_pos.filter(|x| x.is_finite() && *x >= 0.0) {
                    room.anchor_pos = sanitize_pos(rpos, room.duration_sec);
                    room.anchor_at_ms = now_ms;
                } else if req.paused.is_some() {
                    room.anchor_at_ms = now_ms;
                }
            }
        } else {
            if room.members.len() >= MAX_MEMBERS_PER_ROOM {
                // Evict the stalest member to keep broadcast work bounded.
                if let Some((stale_idx, _)) = room.members.iter().enumerate().min_by_key(|(_, m)| m.last_seen_ms) {
                    room.members.remove(stale_idx);
                }
            }
            room.members.push(Member {
                user_id,
                client_id: req.client_id.clone(),
                device,
                native: req.native,
                transcoded: !req.native,
                rtt_ms: None,
                measured: Measurements::default(),
                buffered_sec: None,
                backgrounded: false,
                last_drift_log_ms: 0,
                conn_id: 0,
                connected: false,
                joined_at_ms: now_ms,
                last_seen_ms: now_ms,
                started: false,
                ready: false,
                buffering: true,
                waiting_since_ms: Some(now_ms),
                tx: None,
            });
        }
        room.ensure_sound_owner();
        room.recompute_waiting(now_ms);
        room.revision += 1;
        let state = room.snapshot(now_ms, Some(req.client_id.clone()), SyncEventKind::Members);
        room.broadcast(&state);
        Ok((state, true))
    }

    pub fn attach_ws(
        &self,
        claims: &SyncTicketClaims,
        tx: mpsc::Sender<SyncServerMsg>,
        now_ms: i64,
    ) -> Option<(RoomKey, u64, SyncState)> {
        let key = RoomKey {
            user_id: claims.party_host.unwrap_or(claims.uid),
            kind: claims.kind,
            tmdb_id: claims.tmdb_id,
        };
        let room_arc = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms.get(&key).cloned()
        }?;
        let conn_id = self.next_conn_id.fetch_add(1, Ordering::Relaxed) + 1;
        let mut room = room_arc.lock().expect("sync room lock");
        let member = room
            .members
            .iter_mut()
            .find(|m| m.user_id == claims.uid && m.client_id == claims.cid)?;
        member.conn_id = conn_id;
        member.connected = true;
        member.last_seen_ms = now_ms;
        member.tx = Some(tx);
        let dev = member.device.clone();
        let nat = member.native;
        let state = room.state_for(room.snapshot(now_ms, None, SyncEventKind::Snapshot), claims.uid);
        tracing::info!(
            user_id = claims.uid,
            room_id = %room.id,
            host_id = key.user_id,
            kind = key.kind.as_str(),
            tmdb_id = key.tmdb_id,
            client_id = %claims.cid,
            device = %dev,
            conn_id,
            native = nat,
            force_transcode = state.force_transcode,
            members = state.members.len(),
            "sync ws connected"
        );
        Some((key, conn_id, state))
    }

    /// Refreshes `last_seen_ms` for an active WebSocket connection (e.g. on protocol Pong).
    /// Returns `false` if the room or connection has already been evicted.
    pub fn touch_member(&self, key: RoomKey, client_id: &str, conn_id: u64, now_ms: i64) -> bool {
        let Some(room_arc) = self.rooms.lock().expect("sync rooms lock").get(&key).cloned() else {
            return false;
        };
        let mut room = room_arc.lock().expect("sync room lock");
        if let Some(member) = room
            .members
            .iter_mut()
            .find(|m| m.client_id == client_id && m.conn_id == conn_id)
        {
            member.last_seen_ms = now_ms;
            true
        } else {
            false
        }
    }

    pub fn handle_ws_msg(
        &self,
        key: RoomKey,
        client_id: &str,
        conn_id: u64,
        msg: SyncClientMsg,
        episode_resume_pos: Option<f64>,
        now_ms: i64,
    ) -> Option<SaveJob> {
        let room_arc = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms.get(&key).cloned()
        }?;
        let mut room = room_arc.lock().expect("sync room lock");
        let member_idx = room
            .members
            .iter()
            .position(|m| m.client_id == client_id && m.conn_id == conn_id)?;

        room.members[member_idx].last_seen_ms = now_ms;
        let user_id = room.members[member_idx].user_id;
        if user_id == key.user_id
            && matches!(
                &msg,
                SyncClientMsg::Play { .. }
                    | SyncClientMsg::Pause { .. }
                    | SyncClientMsg::Seek { .. }
                    | SyncClientMsg::Rate { .. }
                    | SyncClientMsg::Episode { .. }
                    | SyncClientMsg::Release { .. }
                    | SyncClientMsg::Audio { .. }
            )
        {
            room.last_device = room.members[member_idx].device.clone();
        }

        match msg {
            SyncClientMsg::Ping { client_ms } => {
                if let Some(tx) = &room.members[member_idx].tx {
                    let _ = tx.try_send(SyncServerMsg::Pong {
                        lag_sec: room.lag_for(member_idx, now_ms),
                        client_ms,
                        server_ms: now_ms,
                    });
                }
                None
            }
            SyncClientMsg::Telemetry {
                cache,
                rtt_ms,
                buffered_sec,
                transcoded,
                reason,
            } => {
                let mut mode_switched = false;
                if let Some(r) = rtt_ms.filter(|&r| r <= 15_000) {
                    let smoothed = match room.members[member_idx].rtt_ms {
                        Some(prev) => ((u64::from(prev) * 3 + u64::from(r)) / 4) as u32,
                        None => r,
                    };
                    room.members[member_idx].rtt_ms = Some(smoothed);
                }
                let m = &mut room.members[member_idx];
                m.buffered_sec = buffered_sec.filter(|b| b.is_finite() && *b >= 0.0);
                m.measured.sampled = Some(now_ms);
                m.measured.cache =
                    cache.map(|(back, bytes)| (back.filter(|v| v.is_finite() && *v >= 0.), bytes.filter(|v| *v >= 0)));
                if let Some(tr) = transcoded {
                    let was_shared = room.requires_shared_transcode();
                    let was_any_transcode = room.has_active_transcode_member();
                    let clean_reason: Option<String> = reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(|s| s.chars().take(160).collect());
                    if tr && !room.members[member_idx].transcoded {
                        tracing::info!(room_id=%room.id, client_id, reason=?clean_reason, "viewer needs prepared video");
                    }
                    room.members[member_idx].transcoded = tr;
                    mode_switched = was_shared != room.requires_shared_transcode();
                    if was_any_transcode && !room.has_active_transcode_member() {
                        self.record_closed_room(room.id.clone());
                    }
                }
                let was_waiting = room.waiting;
                room.recompute_waiting(now_ms);
                if mode_switched || (was_waiting && !room.waiting) {
                    room.revision += 1;
                    let ev = if was_waiting && !room.waiting {
                        SyncEventKind::Resumed
                    } else {
                        SyncEventKind::Members
                    };
                    let state = room.snapshot(now_ms, None, ev);
                    tracing::info!(
                        room_id = %room.id,
                        client_id = %client_id,
                        event = ?ev,
                        pos = state.position_sec,
                        force_transcode = state.force_transcode,
                        weakest = ?state.weakest_client_id,
                        start_at_ms = ?state.start_at_server_ms,
                        "sync room barrier/mode updated from telemetry"
                    );
                    room.broadcast(&state);
                }
                None
            }
            SyncClientMsg::Background {
                backgrounded,
                position_sec,
            } => {
                let changed = room.members[member_idx].backgrounded != backgrounded;
                room.members[member_idx].backgrounded = backgrounded;
                if backgrounded {
                    room.members[member_idx].waiting_since_ms = None;
                }
                let dev = room.members[member_idx].device.clone();
                let was_waiting = room.waiting;
                room.recompute_waiting(now_ms);
                tracing::info!(
                    room_id = %room.id,
                    user_id,
                    client_id = %client_id,
                    device = %dev,
                    backgrounded,
                    reported_pos = position_sec,
                    room_pos = room.current_pos(now_ms),
                    members = room.members.len(),
                    "sync member background state changed"
                );
                if changed {
                    room.revision += 1;
                    let ev = if was_waiting && !room.waiting {
                        SyncEventKind::Resumed
                    } else {
                        SyncEventKind::Members
                    };
                    let state = room.snapshot(now_ms, Some(client_id.to_owned()), ev);
                    room.broadcast(&state);
                }
                if backgrounded && (room.members[member_idx].started || position_sec >= 1.0) {
                    let save_pos = if room.members.len() == 1 && position_sec.is_finite() && position_sec >= 0.0 {
                        Some(position_sec)
                    } else {
                        None
                    };
                    return room.make_save_job(user_id, now_ms, save_pos, false);
                }
                None
            }
            SyncClientMsg::Ready {
                position_sec,
                duration_sec,
                file_index,
            } => {
                if let Some(d) = sanitize_duration(duration_sec) {
                    room.duration_sec = Some(d);
                }
                if let Some(fi) = file_index.filter(|i| *i >= 0) {
                    room.file_index = Some(fi);
                }
                let was_waiting = room.waiting;
                let changed = !room.members[member_idx].ready || room.members[member_idx].buffering;
                room.members[member_idx].measured.stalled_at = None;
                room.members[member_idx].started = true;
                room.members[member_idx].ready = true;
                room.members[member_idx].buffering = false;
                room.members[member_idx].waiting_since_ms = None;
                if room.members.len() == 1 && !room.paused && position_sec.is_finite() && position_sec >= 0.0 {
                    room.anchor_pos = sanitize_pos(position_sec, room.duration_sec);
                    room.anchor_at_ms = now_ms;
                }
                room.recompute_waiting(now_ms);
                if was_waiting && !room.waiting {
                    room.revision += 1;
                    let state = room.snapshot(now_ms, None, SyncEventKind::Resumed);
                    tracing::info!(
                        room_id = %room.id,
                        user_id,
                        client_id = %client_id,
                        pos = state.position_sec,
                        weakest = ?state.weakest_client_id,
                        start_at_ms = ?state.start_at_server_ms,
                        members = state.members.len(),
                        "sync room barrier cleared: all members ready"
                    );
                    room.broadcast(&state);
                } else if changed {
                    room.revision += 1;
                    let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Members);
                    tracing::info!(
                        room_id = %room.id,
                        user_id,
                        client_id = %client_id,
                        reported_pos = position_sec,
                        room_pos = state.position_sec,
                        waiting = state.waiting,
                        waiting_for = ?state.waiting_for,
                        members = state.members.len(),
                        "sync member ready"
                    );
                    room.broadcast(&state);
                }
                None
            }
            SyncClientMsg::Buffering { position_sec } => {
                // A local stall never moves the shared clock or cancels an explicit Play.
                if !room.paused && !room.waiting {
                    let member = &mut room.members[member_idx];
                    if !member.backgrounded && member.measured.stalled_at.is_none() {
                        member.measured.stalled_at = Some(now_ms);
                        member.measured.stalls = member.measured.stalls.saturating_add(1);
                        tracing::info!(room_id=%room.id,user_id,position_sec,"local playback stalled");
                    }
                }
                None
            }
            SyncClientMsg::Play { position_sec, source } => {
                if room.waiting && room.play_barrier_deadline_ms.is_some() {
                    return None;
                }
                let clean_source: Option<String> = source
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.chars().take(64).collect());
                let sanitized = sanitize_pos(position_sec, room.duration_sec);
                room.anchor_pos = if room.members.len() <= 1 {
                    sanitized
                } else if room.paused {
                    room.anchor_pos
                } else {
                    room.current_pos(now_ms)
                };
                let was_paused = room.paused;
                let was_bg = room.members[member_idx].backgrounded;
                room.members[member_idx].backgrounded = false;
                if was_bg {
                    tracing::info!(
                        room_id = %room.id,
                        user_id,
                        client_id = %client_id,
                        device = %room.members[member_idx].device,
                        "sync play command cleared backgrounded state"
                    );
                }
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.paused = false;
                room.paused_since_ms = None;
                room.members[member_idx].ready = true;
                room.members[member_idx].buffering = false;
                room.members[member_idx].waiting_since_ms = None;
                if was_paused && room.members.len() > 1 {
                    let mut waiting_others = false;
                    for (idx, m) in room.members.iter_mut().enumerate() {
                        if (idx != member_idx || clean_source.as_deref() == Some("coordinated")) && !m.backgrounded {
                            m.ready = false;
                            m.buffering = true;
                            m.waiting_since_ms = Some(now_ms);
                            waiting_others = true;
                        }
                    }
                    room.play_barrier_deadline_ms = waiting_others.then_some(now_ms + PLAY_BARRIER_TIMEOUT_MS);
                } else {
                    room.play_barrier_deadline_ms = None;
                }
                room.recompute_waiting(now_ms);
                if !room.waiting {
                    let lead = room.compute_start_lead_ms();
                    room.anchor_at_ms = now_ms + lead;
                    room.scheduled_start_ms = (lead > 0).then_some(now_ms + lead);
                } else {
                    room.anchor_at_ms = now_ms;
                    room.scheduled_start_ms = None;
                }
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Play);
                tracing::info!(
                    room_id = %room.id,
                    user_id,
                    client_id = %client_id,
                    source = ?clean_source,
                    pos = state.position_sec,
                    waiting = state.waiting,
                    weakest = ?state.weakest_client_id,
                    start_at_ms = ?state.start_at_server_ms,
                    members = state.members.len(),
                    "sync play command"
                );
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Pause { position_sec } => {
                let prev_pos = room.current_pos(now_ms);
                let pos = sanitize_pos(position_sec, room.duration_sec);
                room.anchor_pos = pos;
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.paused = true;
                for m in &mut room.members {
                    m.measured.drift = None;
                    m.measured.stalled_at = None;
                }
                room.paused_since_ms.get_or_insert(now_ms);
                room.play_barrier_deadline_ms = None;
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Pause);
                tracing::info!(
                    room_id = %room.id,
                    user_id,
                    client_id = %client_id,
                    pause_pos = pos,
                    prev_room_pos = prev_pos,
                    delta_sec = pos - prev_pos,
                    pause_catchup = state.pause_catchup,
                    members = state.members.len(),
                    "sync pause command"
                );
                room.broadcast(&state);
                room.make_save_job(user_id, now_ms, Some(pos), false)
            }
            SyncClientMsg::Seek { position_sec } => {
                let prev_pos = room.current_pos(now_ms);
                let pos = sanitize_pos(position_sec, room.duration_sec);
                if room.requires_shared_transcode() && (pos < prev_pos - 1.0 || pos > prev_pos + 12.0) {
                    self.record_closed_room(room.id.clone());
                }
                room.anchor_pos = pos;
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.play_barrier_deadline_ms = None;
                if room.members.len() > 1 {
                    for m in &mut room.members {
                        if !m.backgrounded {
                            m.ready = false;
                            m.buffering = true;
                            m.waiting_since_ms = Some(now_ms);
                        }
                    }
                }
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Seek);
                tracing::info!(
                    room_id = %room.id,
                    user_id,
                    client_id = %client_id,
                    from_pos = prev_pos,
                    to_pos = pos,
                    paused = state.paused,
                    waiting = state.waiting,
                    members = state.members.len(),
                    "sync seek command"
                );
                room.broadcast(&state);
                room.make_save_job(user_id, now_ms, Some(pos), false)
            }
            SyncClientMsg::Rate { rate, position_sec } => {
                room.anchor_pos = sanitize_pos(position_sec, room.duration_sec);
                room.anchor_at_ms = now_ms;
                room.rate = sanitize_rate(rate);
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Rate);
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Episode {
                season,
                episode,
                release,
            } => {
                if room.key.kind != MediaKind::Tv || season < 0 || episode < 1 {
                    return None;
                }
                if room.season == season && room.episode == episode {
                    return None;
                }
                if let Some(mut rel) = release {
                    if !infohash_ok(&rel.infohash) {
                        return None;
                    }
                    rel.infohash.make_ascii_lowercase();
                    rel.title = rel.title.map(|s| s.chars().take(300).collect());
                    rel.quality = rel.quality.map(|s| s.chars().take(64).collect());
                    rel.voice = rel.voice.map(|s| s.chars().take(128).collect());
                    if is_4k_release(&rel) && room.has_browser_member() {
                        if let Some(tx) = &room.members[member_idx].tx {
                            let _ = tx.try_send(SyncServerMsg::Error {
                                message: ROOM_HAS_BROWSER_4K_MESSAGE.to_owned(),
                            });
                        }
                        return None;
                    }
                    // Flush the previous episode if it was near the end? The client
                    // already sends `save(true)` on ended / close, and we start the new episode cleanly.
                    self.record_closed_room(room.id.clone());
                    room.season = season;
                    room.episode = episode;
                    room.release = rel;
                    room.file_index = None;
                } else {
                    self.record_closed_room(room.id.clone());
                    room.season = season;
                    room.episode = episode;
                }
                room.anchor_pos = episode_resume_pos.filter(|p| p.is_finite() && *p >= 0.0).unwrap_or(0.0);
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.play_barrier_deadline_ms = None;
                room.duration_sec = None;
                room.paused = false;
                room.paused_since_ms = None;
                for m in &mut room.members {
                    m.ready = false;
                    m.buffering = true;
                    m.waiting_since_ms = Some(now_ms);
                }
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Episode);
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Release { mut release } => {
                if !infohash_ok(&release.infohash) {
                    return None;
                }
                release.infohash.make_ascii_lowercase();
                release.title = release.title.map(|s| s.chars().take(300).collect());
                release.quality = release.quality.map(|s| s.chars().take(64).collect());
                release.voice = release.voice.map(|s| s.chars().take(128).collect());
                if is_4k_release(&release) && room.has_browser_member() {
                    if let Some(tx) = &room.members[member_idx].tx {
                        let _ = tx.try_send(SyncServerMsg::Error {
                            message: ROOM_HAS_BROWSER_4K_MESSAGE.to_owned(),
                        });
                    }
                    return None;
                }
                self.record_closed_room(room.id.clone());
                room.anchor_pos = room.current_pos(now_ms);
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.play_barrier_deadline_ms = None;
                room.release = release;
                room.file_index = None;
                room.duration_sec = None;
                if room.members.len() > 1 {
                    for m in &mut room.members {
                        m.ready = false;
                        m.buffering = true;
                        m.waiting_since_ms = Some(now_ms);
                    }
                }
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Release);
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Audio {
                audio_track,
                position_sec,
            } => {
                if room.has_active_transcode_member() {
                    self.record_closed_room(room.id.clone());
                }
                if room.members.len() == 1 {
                    room.anchor_pos = sanitize_pos(position_sec, room.duration_sec);
                    room.anchor_at_ms = now_ms;
                }
                room.audio_track = audio_track.map(|s| s.chars().take(200).collect());
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Audio);
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Sound { client_id: target_id } => {
                if !room
                    .members
                    .iter()
                    .any(|m| m.user_id == user_id && m.client_id == target_id)
                {
                    return None;
                }
                let sound = if user_id == key.user_id {
                    room.sound_client_id.as_mut()
                } else {
                    room.guest_sound.get_mut(&user_id)
                };
                let sound = sound?;
                if *sound == target_id {
                    return None;
                }
                *sound = target_id;
                room.revision += 1;
                let state = room.snapshot(now_ms, Some(client_id.to_owned()), SyncEventKind::Sound);
                room.broadcast(&state);
                None
            }
            SyncClientMsg::Report {
                position_sec,
                duration_sec,
                paused,
                rate,
            } => {
                if let Some(d) = sanitize_duration(duration_sec) {
                    room.duration_sec = Some(d);
                }
                if !paused && !room.paused && !room.waiting {
                    room.members[member_idx].measured.stalled_at = None;
                }
                if room.members.len() > 1 {
                    let room_pos = room.current_pos(now_ms);
                    let drift = position_sec - room_pos;
                    room.members[member_idx].measured.drift =
                        (!paused && !room.paused && !room.waiting && drift.is_finite()).then_some((now_ms, drift));
                    let since_log = now_ms - room.members[member_idx].last_drift_log_ms;
                    if since_log >= DRIFT_LOG_INTERVAL_MS || (!room.paused && !room.waiting && drift.abs() >= 2.0) {
                        room.members[member_idx].last_drift_log_ms = now_ms;
                        let weakest = room.weakest_member_index() == Some(member_idx);
                        let member = &room.members[member_idx];
                        let fresh = member.measured.sampled.is_some_and(|at| now_ms - at < 10_000);
                        let (back, bytes) = member.measured.cache.filter(|_| fresh).unwrap_or_default();
                        tracing::info!(
                            room_id = %room.id,
                            user_id,
                            client_id = %client_id,
                            device = %room.members[member_idx].device,
                            member_pos = position_sec,
                            room_pos,
                            drift_sec = drift,
                            member_paused = paused,
                            room_paused = room.paused,
                            room_waiting = room.waiting,
                            rtt_ms = ?room.members[member_idx].rtt_ms,
                            buffered_sec = ?member.buffered_sec.filter(|_| fresh),
                            buffered_back_sec = ?back,
                            cache_bytes = ?bytes,
                            stalls = member.measured.stalls,
                            transcoded = member.transcoded,
                            weakest_link = weakest,
                            "watch party member playback report"
                        );
                    }
                }
                // Play/pause state transitions come explicitly from `Play`/`Pause`:
                // a periodic telemetry `Report` (e.g. while loading or seeking) must never pause the room.
                if room.members.len() == 1 && !room.paused && !room.waiting && !paused {
                    room.anchor_pos = sanitize_pos(position_sec, room.duration_sec);
                    room.anchor_at_ms = now_ms;
                    room.rate = sanitize_rate(rate);
                }
                if room.members[member_idx].started && room.members[member_idx].ready && room.save_due(user_id, now_ms)
                {
                    return room.make_save_job(user_id, now_ms, None, false);
                }
                None
            }
            SyncClientMsg::Leave {
                position_sec,
                duration_sec,
                finished,
            } => {
                if let Some(d) = sanitize_duration(duration_sec) {
                    room.duration_sec = Some(d);
                }
                let pos_override = if room.members.len() == 1 && position_sec.is_finite() && position_sec >= 0.0 {
                    Some(position_sec)
                } else {
                    None
                };
                let job = (room.members[member_idx].started || user_id == key.user_id)
                    .then(|| room.make_save_job(user_id, now_ms, pos_override, finished))
                    .flatten();
                drop(room);
                self.remove_member_internal(key, client_id, Some(conn_id), now_ms, true);
                job
            }
        }
    }

    pub fn leave_http(&self, user_id: i64, req: &SyncLeaveRequest, now_ms: i64) -> Option<SaveJob> {
        let (key, conn_id, job) = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms
                .iter()
                .filter(|(key, _)| key.kind == req.kind && key.tmdb_id == req.tmdb_id)
                .find_map(|(key, room)| {
                    let mut room = room.lock().expect("sync room lock");
                    let member = room
                        .members
                        .iter()
                        .find(|m| m.user_id == user_id && m.client_id == req.client_id)?;
                    let conn_id = member.conn_id;
                    let save = member.started || user_id == key.user_id;
                    if let Some(d) = sanitize_duration(req.duration_sec) {
                        room.duration_sec = Some(d);
                    }
                    let pos_override =
                        if room.members.len() <= 1 && req.position_sec.is_finite() && req.position_sec >= 0.0 {
                            Some(req.position_sec)
                        } else {
                            None
                        };
                    Some((
                        *key,
                        conn_id,
                        save.then(|| room.make_save_job(user_id, now_ms, pos_override, req.finished))
                            .flatten(),
                    ))
                })?
        };
        self.remove_member_internal(key, &req.client_id, Some(conn_id), now_ms, true);
        job
    }

    /// Removes a member when its WebSocket drops or explicit leave arrives.
    /// When `expected_conn_id` is `Some`, only removes if the member still holds that connection.
    pub fn remove_member(
        &self,
        key: RoomKey,
        client_id: &str,
        expected_conn_id: Option<u64>,
        now_ms: i64,
    ) -> Option<SaveJob> {
        self.remove_member_internal(key, client_id, expected_conn_id, now_ms, false)
    }

    fn remove_member_internal(
        &self,
        key: RoomKey,
        client_id: &str,
        expected_conn_id: Option<u64>,
        now_ms: i64,
        explicit_leave: bool,
    ) -> Option<SaveJob> {
        let room_arc = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms.get(&key).cloned()
        }?;
        let mut save_job = None;
        let mut closed_room_id = None;
        let remove_room_now = {
            let mut room = room_arc.lock().expect("sync room lock");
            let idx = room.members.iter().position(|m| m.client_id == client_id)?;
            if expected_conn_id.is_some_and(|cid| room.members[idx].conn_id != cid) {
                return None;
            }
            let user_id = room.members[idx].user_id;
            let removed_dev = room.members[idx].device.clone();
            let live_pos = room.current_pos(now_ms);
            if room.members[idx].started
                && !room
                    .members
                    .iter()
                    .enumerate()
                    .any(|(i, m)| i != idx && m.user_id == user_id)
            {
                save_job = room.make_save_job(user_id, now_ms, Some(live_pos), false);
            }
            let was_waiting = room.waiting;
            room.members.remove(idx);
            tracing::info!(
                room_id = %room.id,
                user_id,
                client_id = %client_id,
                device = %removed_dev,
                explicit_leave,
                pos = live_pos,
                remaining_members = room.members.len(),
                "sync member removed from room"
            );
            if room.members.is_empty() {
                room.sound_client_id = None;
                room.anchor_pos = live_pos;
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.paused = true;
                room.paused_since_ms.get_or_insert(now_ms);
                room.play_barrier_deadline_ms = None;
                room.waiting = false;
                room.waiting_for.clear();
                closed_room_id = Some(room.id.clone());
                if explicit_leave {
                    room.dormant_since_ms = None;
                    true
                } else {
                    room.dormant_since_ms = Some(now_ms);
                    false
                }
            } else {
                if !room.has_active_transcode_member() {
                    closed_room_id = Some(room.id.clone());
                }
                room.ensure_sound_owner();
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let event = if was_waiting && !room.waiting {
                    SyncEventKind::Resumed
                } else {
                    SyncEventKind::Members
                };
                let state = room.snapshot(now_ms, None, event);
                room.broadcast(&state);
                false
            }
        };
        if let Some(rid) = closed_room_id {
            self.record_closed_room(rid);
        }
        if remove_room_now {
            let mut rooms = self.rooms.lock().expect("sync rooms lock");
            let remove = rooms.get(&key).is_some_and(|current| {
                Arc::ptr_eq(current, &room_arc) && current.lock().expect("sync room lock").members.is_empty()
            });
            if remove {
                rooms.remove(&key);
            }
        }
        save_job
    }

    /// Periodic sweep: drops dead connections, releases stalled buffering barriers,
    /// and flushes periodic DB saves for active playing rooms.
    pub fn sweep(&self, now_ms: i64) -> Vec<SaveJob> {
        let room_list: Vec<(RoomKey, Arc<Mutex<Room>>)> = {
            let rooms = self.rooms.lock().expect("sync rooms lock");
            rooms.iter().map(|(k, v)| (*k, v.clone())).collect()
        };
        let mut saves = Vec::new();
        let mut expired_keys = Vec::new();
        let mut pause_expired_keys = Vec::new();

        for (key, room_arc) in room_list {
            let mut room = room_arc.lock().expect("sync room lock");
            let before = room.members.len();
            if room.members.is_empty() {
                if room
                    .dormant_since_ms
                    .is_none_or(|since| now_ms - since >= DORMANT_ROOM_TTL_MS)
                {
                    self.record_closed_room(room.id.clone());
                    expired_keys.push((key, room_arc.clone()));
                }
                continue;
            }

            // Auto-close rooms that have stayed continuously paused for more than 30 minutes.
            if room.paused
                && room
                    .paused_since_ms
                    .is_some_and(|since| now_ms - since >= PAUSED_ROOM_TTL_MS)
            {
                let final_pos = room.current_pos(now_ms);
                let started_users: std::collections::HashSet<_> =
                    room.members.iter().filter(|m| m.started).map(|m| m.user_id).collect();
                for uid in started_users {
                    saves.extend(room.make_save_job(uid, now_ms, Some(final_pos), false));
                }
                let reason = "Комната закрыта, так как стояла на паузе больше 30 минут.".to_owned();
                for m in &room.members {
                    if let Some(tx) = &m.tx {
                        let _ = tx.try_send(SyncServerMsg::RoomClosed { reason: reason.clone() });
                    }
                }
                tracing::info!(
                    room_id = %room.id,
                    host_id = key.user_id,
                    kind = key.kind.as_str(),
                    tmdb_id = key.tmdb_id,
                    pos = final_pos,
                    members = room.members.len(),
                    "auto-closed room paused for more than 30 minutes"
                );
                room.members.clear();
                room.dormant_since_ms = None;
                self.record_closed_room(room.id.clone());
                pause_expired_keys.push((key, room_arc.clone()));
                continue;
            }

            let started_before: std::collections::HashSet<_> =
                room.members.iter().filter(|m| m.started).map(|m| m.user_id).collect();
            let pre_retain_pos = room.current_pos(now_ms);
            let was_waiting = room.waiting;

            for m in &room.members {
                if !m.is_live(now_ms) {
                    tracing::info!(
                        room_id = %room.id,
                        user_id = m.user_id,
                        client_id = %m.client_id,
                        device = %m.device,
                        connected = m.connected,
                        backgrounded = m.backgrounded,
                        idle_ms = now_ms - m.last_seen_ms,
                        pos = pre_retain_pos,
                        "evicting unresponsive sync member on heartbeat timeout"
                    );
                }
            }
            for user_id in started_before {
                if !room.members.iter().any(|m| m.user_id == user_id && m.is_live(now_ms)) {
                    saves.extend(room.make_save_job(user_id, now_ms, Some(pre_retain_pos), false));
                }
            }
            room.members.retain(|m| m.is_live(now_ms));

            if room.members.is_empty() {
                room.sound_client_id = None;
                room.anchor_pos = pre_retain_pos;
                room.anchor_at_ms = now_ms;
                room.scheduled_start_ms = None;
                room.paused = true;
                room.paused_since_ms.get_or_insert(now_ms);
                room.play_barrier_deadline_ms = None;
                room.waiting = false;
                room.waiting_for.clear();
                room.dormant_since_ms = Some(now_ms);
                self.record_closed_room(room.id.clone());
                continue;
            }

            let mut barrier_released = false;
            let any_ready = room.members.iter().any(|m| m.ready && !m.backgrounded);
            if room.members.len() > 1 && (any_ready || room.play_barrier_deadline_ms.is_some()) {
                let room_id_log = room.id.clone();
                let play_barrier_expired = room.play_barrier_deadline_ms.is_some_and(|deadline| now_ms >= deadline);
                if play_barrier_expired {
                    room.play_barrier_deadline_ms = None;
                }
                for m in &mut room.members {
                    if m.backgrounded {
                        m.waiting_since_ms = None;
                        continue;
                    }
                    let normal_timeout = m
                        .waiting_since_ms
                        .is_some_and(|since| now_ms - since >= BARRIER_TIMEOUT_MS);
                    let unpause_timeout = play_barrier_expired && (!m.ready || m.buffering);
                    if normal_timeout || unpause_timeout {
                        if normal_timeout {
                            tracing::warn!(
                                room_id = %room_id_log,
                                user_id = m.user_id,
                                client_id = %m.client_id,
                                device = %m.device,
                                waited_ms = now_ms - m.waiting_since_ms.unwrap_or(now_ms),
                                "releasing stalled sync barrier after timeout"
                            );
                        } else {
                            tracing::info!(
                                room_id = %room_id_log,
                                user_id = m.user_id,
                                client_id = %m.client_id,
                                device = %m.device,
                                waited_ms = now_ms - m.waiting_since_ms.unwrap_or(now_ms),
                                "releasing unpause sync barrier after short grace window"
                            );
                        }
                        m.ready = true;
                        m.buffering = false;
                        m.waiting_since_ms = None;
                        barrier_released = true;
                    }
                }
            }

            if room.members.len() != before || barrier_released {
                if !room.has_active_transcode_member() {
                    self.record_closed_room(room.id.clone());
                }
                room.ensure_sound_owner();
                room.recompute_waiting(now_ms);
                room.revision += 1;
                let event = if was_waiting && !room.waiting {
                    SyncEventKind::Resumed
                } else {
                    SyncEventKind::Members
                };
                let state = room.snapshot(now_ms, None, event);
                room.broadcast(&state);
            }

            let ready_users: std::collections::HashSet<_> = room
                .members
                .iter()
                .filter(|m| m.started && m.ready)
                .map(|m| m.user_id)
                .collect();
            for user_id in ready_users {
                if room.save_due(user_id, now_ms) {
                    saves.extend(room.make_save_job(user_id, now_ms, None, false));
                }
            }
        }

        if !expired_keys.is_empty() || !pause_expired_keys.is_empty() {
            let mut rooms = self.rooms.lock().expect("sync rooms lock");
            for (key, arc) in expired_keys {
                let remove = rooms.get(&key).is_some_and(|cur| {
                    let room = cur.lock().expect("sync room lock");
                    Arc::ptr_eq(cur, &arc)
                        && room.members.is_empty()
                        && room
                            .dormant_since_ms
                            .is_none_or(|since| now_ms - since >= DORMANT_ROOM_TTL_MS)
                });
                if remove {
                    rooms.remove(&key);
                }
            }
            for (key, arc) in pause_expired_keys {
                let remove = rooms.get(&key).is_some_and(|cur| {
                    let room = cur.lock().expect("sync room lock");
                    Arc::ptr_eq(cur, &arc) && room.members.is_empty()
                });
                if remove {
                    rooms.remove(&key);
                }
            }
        }

        saves
    }
}

pub fn spawn_reaper(state: AppState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        loop {
            tick.tick().await;
            let jobs = state.sync.sweep(SyncHub::now_ms());
            for rid in state.sync.drain_closed_rooms() {
                state.media.shared_streams.close_room(&rid);
            }
            for job in jobs {
                let st = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = persist_progress(&st, job.user_id, job.update).await {
                        tracing::warn!(error = ?e, "sync background progress save failed");
                    }
                });
            }
        }
    });
}

pub async fn join(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(mut req): Json<SyncJoinRequest>,
) -> Result<Json<SyncJoinResponse>, AppError> {
    if req.tmdb_id <= 0 || req.season < 0 || req.episode < 0 || req.client_id.trim().is_empty() {
        return Err(AppError::bad_request("invalid sync join parameters"));
    }
    if req.client_id.len() > 128 || req.client_id.starts_with("party-") {
        return Err(AppError::bad_request("invalid client_id"));
    }
    if !infohash_ok(&req.release.infohash) {
        return Err(AppError::bad_request("invalid release infohash"));
    }
    req.release.infohash.make_ascii_lowercase();
    req.release.kind = req.kind;
    req.release.tmdb_id = req.tmdb_id;

    let saved_progress = db::title_progress(&state.pool, user.0, req.kind, req.tmdb_id).await?;
    let title_state = userdata::get_state(&state.pool, user.0, req.kind, req.tmdb_id).await?;
    let now = Utc::now();
    let (sync_state, joined_existing) = state.sync.try_join_in_memory(
        user.0,
        &req,
        &saved_progress,
        title_state.audio_track,
        now.timestamp_millis(),
    )?;
    let db_pos = saved_progress
        .iter()
        .find(|p| {
            let (s, e) = match req.kind {
                MediaKind::Movie => (0, 0),
                MediaKind::Tv => (req.season.max(1), req.episode.max(1)),
            };
            p.season == s && p.episode == e && !p.finished
        })
        .map(|p| p.position_sec);
    tracing::info!(
        user_id = user.0,
        kind = req.kind.as_str(),
        tmdb_id = req.tmdb_id,
        season = sync_state.season,
        episode = sync_state.episode,
        client_id = %req.client_id,
        device = %sync_state.members.iter().find(|m| m.client_id == req.client_id).map_or("", |m| m.device.as_str()),
        reconnect_pos = ?req.reconnect_pos,
        db_pos = ?db_pos,
        joined_pos = sync_state.position_sec,
        paused = sync_state.paused,
        waiting = sync_state.waiting,
        members = sync_state.members.len(),
        joined_existing,
        "sync join"
    );

    let ticket = issue_ticket(
        &state.config.session_secret,
        &SyncTicketClaims {
            uid: user.0,
            party_host: None,
            kind: req.kind,
            tmdb_id: req.tmdb_id,
            cid: req.client_id,
            exp: (now + chrono::Duration::seconds(TICKET_TTL_SECS)).timestamp(),
        },
    );

    Ok(Json(SyncJoinResponse {
        ticket,
        state: sync_state,
        joined_existing,
    }))
}

pub async fn parties(State(state): State<AppState>, _user: CurrentUser) -> Result<impl IntoResponse, AppError> {
    let parties = crate::social::watch_parties(&state.pool, &state.sync, &*state.catalog).await?;
    Ok(([(axum::http::header::CACHE_CONTROL, "no-store")], Json(parties)))
}

pub async fn join_party(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(req): Json<kino_core::WatchPartyJoin>,
) -> Result<Json<SyncJoinResponse>, AppError> {
    if req.target.host_id <= 0
        || req.target.tmdb_id <= 0
        || req.client_id.len() > 128
        || !req.client_id.starts_with("party-")
        || req.client_id.len() <= "party-".len()
    {
        return Err(AppError::bad_request("invalid party join parameters"));
    }
    let now = Utc::now();
    let sync_state = state.sync.join_party(user.0, &req, now.timestamp_millis())?;
    let ticket = issue_ticket(
        &state.config.session_secret,
        &SyncTicketClaims {
            uid: user.0,
            party_host: (req.target.host_id != user.0).then_some(req.target.host_id),
            kind: req.target.kind,
            tmdb_id: req.target.tmdb_id,
            cid: req.client_id,
            exp: (now + chrono::Duration::seconds(TICKET_TTL_SECS)).timestamp(),
        },
    );
    Ok(Json(SyncJoinResponse {
        ticket,
        state: sync_state,
        joined_existing: true,
    }))
}

pub async fn leave(
    State(state): State<AppState>,
    user: CurrentUser,
    Json(req): Json<SyncLeaveRequest>,
) -> Result<axum::http::StatusCode, AppError> {
    if req.tmdb_id <= 0 || req.client_id.trim().is_empty() {
        return Err(AppError::bad_request("invalid sync leave parameters"));
    }
    let job = state.sync.leave_http(user.0, &req, SyncHub::now_ms());
    for rid in state.sync.drain_closed_rooms() {
        state.media.shared_streams.close_room(&rid);
    }
    let saved_pos = job.as_ref().map(|j| j.update.position_sec);
    tracing::info!(
        user_id = user.0,
        kind = req.kind.as_str(),
        tmdb_id = req.tmdb_id,
        client_id = %req.client_id,
        req_pos = req.position_sec,
        saved_pos = ?saved_pos,
        "sync http leave"
    );
    if let Some(job) = job {
        persist_progress(&state, job.user_id, job.update).await?;
    }
    state
        .media
        .pause_cache
        .on_player_leave(user.0, req.kind, req.tmdb_id, req.position_sec);
    Ok(axum::http::StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
pub struct WsQuery {
    ticket: String,
}

pub async fn ws(
    State(state): State<AppState>,
    Query(q): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Result<Response, AppError> {
    let claims = verify_ticket(&state.config.session_secret, &q.ticket, Utc::now())
        .ok_or_else(|| AppError::unauthorized("invalid or expired sync ticket"))?;
    Ok(ws
        .max_message_size(WS_MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| handle_socket(state, claims, socket)))
}

async fn handle_socket(state: AppState, claims: SyncTicketClaims, socket: WebSocket) {
    let (tx, mut rx) = mpsc::channel::<SyncServerMsg>(WS_OUTBOUND_CAPACITY);
    let Some((key, conn_id, initial)) = state.sync.attach_ws(&claims, tx, SyncHub::now_ms()) else {
        return;
    };

    let (mut ws_tx, mut ws_rx) = socket.split();
    if let Ok(json) = serde_json::to_string(&SyncServerMsg::State(Box::new(initial))) {
        if ws_tx.send(Message::Text(json.into())).await.is_err() {
            state
                .sync
                .remove_member(key, &claims.cid, Some(conn_id), SyncHub::now_ms());
            return;
        }
    }

    let mut send_task = tokio::spawn(async move {
        let mut ping_tick = tokio::time::interval(Duration::from_secs(WS_PING_INTERVAL_SECS));
        ping_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ping_tick.tick().await;
        loop {
            tokio::select! {
                msg = rx.recv() => {
                    let Some(msg) = msg else {
                        let _ = ws_tx.send(Message::Close(None)).await;
                        break;
                    };
                    let Ok(json) = serde_json::to_string(&msg) else {
                        continue;
                    };
                    if ws_tx.send(Message::Text(json.into())).await.is_err() {
                        break;
                    }
                }
                _ = ping_tick.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    loop {
        let frame = tokio::select! {
            _ = &mut send_task => break,
            next = ws_rx.next() => match next {
                Some(Ok(f)) => f,
                _ => break,
            },
        };
        let text = match frame {
            Message::Text(t) => t,
            Message::Close(_) => break,
            Message::Pong(_) | Message::Ping(_) => {
                if !state.sync.touch_member(key, &claims.cid, conn_id, SyncHub::now_ms()) {
                    break;
                }
                continue;
            }
            Message::Binary(_) => continue,
        };
        let Ok(msg) = serde_json::from_str::<SyncClientMsg>(&text) else {
            continue;
        };
        if !state.sync.touch_member(key, &claims.cid, conn_id, SyncHub::now_ms()) {
            break;
        }

        let episode_resume = match &msg {
            SyncClientMsg::Episode { season, episode, .. } => {
                db::title_progress(&state.pool, claims.uid, key.kind, key.tmdb_id)
                    .await
                    .ok()
                    .and_then(|list| {
                        list.into_iter()
                            .find(|p| p.season == *season && p.episode == *episode && !p.finished)
                            .map(|p| p.position_sec)
                    })
            }
            _ => None,
        };

        let is_leave = matches!(msg, SyncClientMsg::Leave { .. });
        let req_leave_pos = match &msg {
            SyncClientMsg::Leave { position_sec, .. } => Some(*position_sec),
            _ => None,
        };
        let job = state
            .sync
            .handle_ws_msg(key, &claims.cid, conn_id, msg, episode_resume, SyncHub::now_ms());
        for rid in state.sync.drain_closed_rooms() {
            state.media.shared_streams.close_room(&rid);
        }
        if is_leave {
            tracing::info!(
                user_id = claims.uid,
                kind = key.kind.as_str(),
                tmdb_id = key.tmdb_id,
                client_id = %claims.cid,
                req_pos = ?req_leave_pos,
                saved_pos = ?job.as_ref().map(|j| j.update.position_sec),
                "sync ws leave"
            );
        }
        if let Some(job) = job {
            if is_leave {
                if let Err(e) = persist_progress(&state, job.user_id, job.update).await {
                    tracing::warn!(error = ?e, "sync progress save failed");
                }
            } else {
                let st = state.clone();
                tokio::spawn(async move {
                    if let Err(e) = persist_progress(&st, job.user_id, job.update).await {
                        tracing::warn!(error = ?e, "sync progress save failed");
                    }
                });
            }
        }
        if is_leave {
            break;
        }
    }

    if let Some(job) = state
        .sync
        .remove_member(key, &claims.cid, Some(conn_id), SyncHub::now_ms())
    {
        tracing::info!(
            user_id = job.user_id,
            kind = key.kind.as_str(),
            tmdb_id = key.tmdb_id,
            client_id = %claims.cid,
            saved_pos = job.update.position_sec,
            "sync ws disconnect save"
        );
        if let Err(e) = persist_progress(&state, job.user_id, job.update).await {
            tracing::warn!(error = ?e, "sync disconnect progress save failed");
        }
    }
    send_task.abort();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rel(ch: char) -> ReleaseChoiceUpdate {
        ReleaseChoiceUpdate {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            infohash: ch.to_string().repeat(40),
            title: Some(format!("Release {ch}")),
            quality: Some("1080p".into()),
            quality_key: Some("1080p".into()),
            voice: Some("Дубляж".into()),
        }
    }

    fn join_req(cid: &str, device: &str) -> SyncJoinRequest {
        SyncJoinRequest {
            client_id: cid.into(),
            device: device.into(),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            release: rel('a'),
            explicit_episode: false,
            explicit_release: false,
            reconnect_pos: None,
            paused: None,
            native: false,
        }
    }

    #[test]
    fn watch_party_shares_playback_and_keeps_audio_and_progress_per_account() {
        let hub = SyncHub::new();
        let now = SyncHub::now_ms();
        let request = join_req("host", "Host screen");
        let claims = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: request.kind,
            tmdb_id: request.tmdb_id,
            cid: request.client_id.clone(),
            exp: i64::MAX,
        };
        let (host_tx, mut host_rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        hub.join_in_memory(1, &request, &[], None, now);
        let (key, host_conn, _) = hub.attach_ws(&claims, host_tx, now).unwrap();
        assert!(hub.watch_parties().is_empty());
        let ready = SyncClientMsg::Ready {
            position_sec: 120.0,
            duration_sec: Some(600.0),
            file_index: Some(0),
        };
        hub.handle_ws_msg(key, "host", host_conn, ready.clone(), None, now);
        // Own active rooms are visible too (so another device can join and continue).
        let self_parties = hub.watch_parties();
        assert_eq!(self_parties.len(), 1);
        assert_eq!(self_parties[0].member_user_ids, vec![1]);
        let target = self_parties[0].target.clone();
        let join = kino_core::WatchPartyJoin {
            target: target.clone(),
            client_id: "party-friend".into(),
            device: "Friend screen".into(),
            native: false,
        };
        let state = hub.join_party(2, &join, now + 2_000).unwrap();
        assert_eq!(state.position_sec, 122.0);
        assert!(!state.waiting);
        assert_eq!(state.sound_client_id.as_deref(), Some("party-friend"));
        assert!(state.members.iter().any(|m| m.client_id == "host" && !m.same_account));
        assert!(hub.join_party(3, &join, now + 2_000).is_err());

        let (friend_tx, _friend_rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let friend_claims = SyncTicketClaims {
            uid: 2,
            party_host: Some(1),
            cid: join.client_id.clone(),
            ..claims.clone()
        };
        let (_, friend_conn, _) = hub.attach_ws(&friend_claims, friend_tx, now + 2_000).unwrap();
        hub.handle_ws_msg(key, &join.client_id, friend_conn, ready, None, now + 2_000);
        let friend_save = hub
            .handle_ws_msg(
                key,
                &join.client_id,
                friend_conn,
                SyncClientMsg::Pause { position_sec: 123.0 },
                None,
                now + 3_000,
            )
            .unwrap();
        assert_eq!(friend_save.user_id, 2);
        assert_eq!(friend_save.update.position_sec, 123.0);

        // A third user can still see and join the room; live viewers reflect all present users.
        let parties = hub.watch_parties();
        assert_eq!(parties.len(), 1);
        assert_eq!(parties[0].member_user_ids, vec![1, 2]);
        let join3 = kino_core::WatchPartyJoin {
            target: target.clone(),
            client_id: "party-third".into(),
            device: "Third screen".into(),
            native: false,
        };
        let state3 = hub.join_party(3, &join3, now + 3_000).unwrap();
        assert_eq!(state3.members.len(), 3);
        assert!(hub
            .leave_http(
                3,
                &SyncLeaveRequest {
                    client_id: "party-third".into(),
                    kind: MediaKind::Movie,
                    tmdb_id: 603,
                    position_sec: 123.0,
                    duration_sec: Some(600.0),
                    finished: false,
                },
                now + 3_000
            )
            .is_none());
        let mut last = None;
        while let Ok(msg) = host_rx.try_recv() {
            last = Some(msg);
        }
        let Some(SyncServerMsg::State(host_state)) = last else {
            panic!("missing host state")
        };
        assert_eq!(host_state.sound_client_id.as_deref(), Some("host"));
        assert!(host_state.paused);
        assert_eq!(host_state.position_sec, 123.0);

        let leave = SyncLeaveRequest {
            client_id: join.client_id.clone(),
            kind: request.kind,
            tmdb_id: request.tmdb_id,
            position_sec: 123.0,
            duration_sec: Some(600.0),
            finished: false,
        };
        assert!(hub.leave_http(1, &leave, now + 3_000).is_none());
        assert_eq!(hub.leave_http(2, &leave, now + 3_000).unwrap().user_id, 2);
        assert_eq!(
            hub.remove_member(key, "host", Some(host_conn), now + 3_000)
                .unwrap()
                .user_id,
            1
        );
        assert!(hub.watch_parties().is_empty());
        hub.join_in_memory(1, &request, &[], None, now + 3_000);
        let (tx, _rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (_, conn, _) = hub.attach_ws(&claims, tx, now + 3_000).unwrap();
        hub.handle_ws_msg(
            key,
            "host",
            conn,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(600.0),
                file_index: Some(0),
            },
            None,
            now + 3_000,
        );
        assert!(hub.join_party(2, &join, now + 3_000).is_err());
    }

    #[test]
    fn sync_messages_round_trip() {
        let client_msgs = vec![
            SyncClientMsg::Ready {
                position_sec: 12.5,
                duration_sec: Some(1200.0),
                file_index: Some(2),
            },
            SyncClientMsg::Buffering { position_sec: 45.0 },
            SyncClientMsg::Play {
                position_sec: 45.0,
                source: Some("toggle".into()),
            },
            SyncClientMsg::Pause { position_sec: 46.2 },
            SyncClientMsg::Seek { position_sec: 300.0 },
            SyncClientMsg::Rate {
                rate: 1.5,
                position_sec: 301.0,
            },
            SyncClientMsg::Episode {
                season: 2,
                episode: 3,
                release: None,
            },
            SyncClientMsg::Audio {
                audio_track: Some("LostFilm · Русский".into()),
                position_sec: 305.0,
            },
            SyncClientMsg::Sound { client_id: "c1".into() },
            SyncClientMsg::Report {
                position_sec: 310.0,
                duration_sec: Some(1200.0),
                paused: false,
                rate: 1.5,
            },
            SyncClientMsg::Ping {
                client_ms: 1_700_000_000_123,
            },
            SyncClientMsg::Leave {
                position_sec: 315.0,
                duration_sec: Some(1200.0),
                finished: false,
            },
        ];
        for m in client_msgs {
            let json = serde_json::to_string(&m).expect("serialize client msg");
            let decoded: SyncClientMsg = serde_json::from_str(&json).expect("deserialize client msg");
            assert_eq!(m, decoded);
        }

        let server_msgs = vec![SyncServerMsg::PreloadReady {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            infohash: "a".repeat(40),
            title: Some("Матрица 1080p".into()),
            quality: Some("1080p".into()),
            voice: Some("Дубляж".into()),
        }];
        for m in &server_msgs {
            let json = serde_json::to_string(m).expect("serialize server msg");
            let decoded: SyncServerMsg = serde_json::from_str(&json).expect("deserialize server msg");
            assert_eq!(&decoded, m);
        }

        let server_msg = SyncServerMsg::State(Box::new(SyncState {
            revision: 7,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            release: rel('a'),
            position_sec: 120.5,
            duration_sec: Some(8160.0),
            paused: false,
            waiting: true,
            waiting_for: vec!["Телефон".into()],
            rate: 1.25,
            audio_track: Some("Дубляж".into()),
            sound_client_id: Some("c1".into()),
            server_now_ms: 1_700_000_000_500,
            updated_by: Some("c1".into()),
            event: SyncEventKind::Seek,
            members: vec![SyncMemberInfo {
                client_id: "c1".into(),
                device: "ПК".into(),
                ready: true,
                buffering: false,
                same_account: true,
                native: true,
                rtt_ms: Some(12),
                buffered_sec: Some(18.5),
                backgrounded: false,
                weakest_link: false,
            }],
            force_transcode: false,
            shared_room_id: None,
            start_at_server_ms: None,
            weakest_client_id: None,
            pause_catchup: false,
        }));
        let json = serde_json::to_string(&server_msg).expect("serialize server msg");
        let decoded: SyncServerMsg = serde_json::from_str(&json).expect("deserialize server msg");
        assert_eq!(server_msg, decoded);
    }

    #[test]
    fn ticket_round_trip_and_expiry() {
        let secret = b"0123456789abcdef0123456789abcdef";
        let now = Utc::now();
        let claims = SyncTicketClaims {
            uid: 7,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "dev1".into(),
            exp: (now + chrono::Duration::seconds(60)).timestamp(),
        };
        let t = issue_ticket(secret, &claims);
        assert_eq!(verify_ticket(secret, &t, now), Some(claims));
        assert_eq!(verify_ticket(secret, &t, now + chrono::Duration::seconds(120)), None);
        // Session token cannot pass as sync ticket.
        let s = crate::session::issue(secret, 7, now + chrono::Duration::hours(1));
        assert_eq!(verify_ticket(secret, &s, now), None);
    }

    #[test]
    fn multi_device_barrier_sync_and_leave() {
        let hub = SyncHub::new();
        let mut t = 1_000_000_i64;

        // Device A joins alone -> no barrier, starts from saved progress 120s.
        let saved = vec![Progress {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            position_sec: 120.0,
            duration_sec: 5000.0,
            finished: false,
            release: None,
            updated_at: Utc::now(),
        }];
        let (s1, joined) = hub.join_in_memory(1, &join_req("a", "ПК"), &saved, None, t);
        assert!(!joined);
        assert!(!s1.waiting);
        assert_eq!(s1.position_sec, 120.0);

        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9999999999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 120.0,
                duration_sec: Some(5000.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        while rx_a.try_recv().is_ok() {}

        // Advance 10 seconds -> Device A is at 130.0s.
        t += 10_000;

        // Device B joins while A keeps playing.
        let mut req_b = join_req("b", "Телефон");
        req_b.release = rel('b'); // non-explicit release should adopt A's release 'a'!
        let (s2, joined2) = hub.join_in_memory(1, &req_b, &saved, None, t);
        assert!(joined2);
        assert!(!s2.waiting);
        assert!(s2.waiting_for.is_empty());
        assert_eq!(s2.release.infohash, rel('a').infohash);
        assert!((s2.position_sec - 130.0).abs() < 0.01);

        // Device A received a non-blocking membership update.
        let msg_a = rx_a.try_recv().unwrap();
        match msg_a {
            SyncServerMsg::State(st) => {
                assert!(!st.waiting);
                assert_eq!(st.members.len(), 2);
            }
            _ => panic!("expected state"),
        }

        // Stale HTTP progress at 10.0s must be rejected while room is at 130.0s.
        assert!(!hub.should_accept_http_progress(
            1,
            &ProgressUpdate {
                kind: MediaKind::Movie,
                tmdb_id: 603,
                season: 0,
                episode: 0,
                position_sec: 10.0,
                duration_sec: 5000.0,
                release: None,
                device: None,
                playback_started_at_ms: None,
                watched_sec: None,
            }
        ));

        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "b".into(),
            exp: 9999999999,
        };
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t).unwrap();

        // 4 seconds pass while B buffers -> position MUST stay frozen at 130.0s!
        t += 4_000;
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Ready {
                position_sec: 130.0,
                duration_sec: Some(5000.0),
                file_index: Some(0),
            },
            None,
            t,
        );

        let resumed = rx_a.try_recv().unwrap();
        match resumed {
            SyncServerMsg::State(st) => {
                assert!(!st.waiting);
                assert_eq!(st.event, SyncEventKind::Members);
                assert!((st.position_sec - 134.0).abs() < 0.01);
            }
            _ => panic!("expected resumed state"),
        }

        // Speed change + 2s playback + pause.
        t += 2_000; // now at 132.0s
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Rate {
                rate: 1.5,
                position_sec: 132.0,
            },
            None,
            t,
        );
        let rate_st = rx_a.try_recv().unwrap();
        match rate_st {
            SyncServerMsg::State(st) => {
                assert_eq!(st.rate, 1.5);
                assert_eq!(st.event, SyncEventKind::Rate);
            }
            _ => panic!("expected rate"),
        }

        // Device B leaves -> Device A continues alone without pausing.
        hub.remove_member(key, "b", Some(conn_b), t);
        let left_st = rx_a.try_recv().unwrap();
        match left_st {
            SyncServerMsg::State(st) => {
                assert_eq!(st.members.len(), 1);
                assert!(!st.paused);
                assert!(!st.waiting);
            }
            _ => panic!("expected member leave"),
        }
    }

    #[test]
    fn barrier_timeout_unblocks_healthy_peer() {
        let hub = SyncHub::new();
        let mut t = 2_000_000_i64;
        hub.join_in_memory(1, &join_req("a", "ПК"), &[], None, t);
        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9999999999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(3600.0),
                file_index: None,
            },
            None,
            t,
        );

        hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t);
        let (tx_b, _) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "b".into(),
            exp: 9999999999,
        };
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t).unwrap();
        while rx_a.try_recv().is_ok() {}

        // Keep B's heartbeat alive via Ping, but never send Ready.
        t += 15_000;
        hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Ping { client_ms: t }, None, t);
        hub.handle_ws_msg(key, "b", conn_b, SyncClientMsg::Ping { client_ms: t }, None, t);
        let _ = rx_a.try_recv(); // Pong

        t += 16_000;
        hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Ping { client_ms: t }, None, t);
        hub.handle_ws_msg(key, "b", conn_b, SyncClientMsg::Ping { client_ms: t }, None, t);
        let _ = rx_a.try_recv(); // Pong

        // Sweep past BARRIER_TIMEOUT_MS -> the running room must not restart.
        hub.sweep(t);
        let msg = rx_a.try_recv().unwrap();
        match msg {
            SyncServerMsg::State(st) => {
                assert!(!st.waiting);
                assert!(st.position_sec >= 31.0);
                assert_eq!(st.event, SyncEventKind::Members);
            }
            _ => panic!("expected barrier timeout resume"),
        }
    }

    #[test]
    fn stall_does_not_rewind_room_and_notice_requires_over_three_seconds() {
        let hub = SyncHub::new();
        let now = SyncHub::now_ms();
        let mut connections = Vec::new();
        let mut receivers = Vec::new();
        for cid in ["a", "b"] {
            let mut req = join_req(cid, cid);
            req.native = true;
            hub.join_in_memory(1, &req, &[], None, now);
            let (tx, rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
            receivers.push(rx);
            let claims = SyncTicketClaims {
                uid: 1,
                party_host: None,
                kind: MediaKind::Movie,
                tmdb_id: 603,
                cid: cid.into(),
                exp: 9_999_999_999,
            };
            let (key, id, _) = hub.attach_ws(&claims, tx, now).unwrap();
            hub.handle_ws_msg(
                key,
                cid,
                id,
                SyncClientMsg::Ready {
                    position_sec: 100.,
                    duration_sec: Some(3600.),
                    file_index: None,
                },
                None,
                now,
            );
            connections.push((key, id));
        }
        let (key, b) = connections[1];
        hub.handle_ws_msg(
            key,
            "b",
            b,
            SyncClientMsg::Telemetry {
                cache: Some((Some(6.5), Some(10485760))),
                rtt_ms: Some(200),
                buffered_sec: Some(30.),
                transcoded: Some(false),
                reason: None,
            },
            None,
            now,
        );
        let rows = hub.diagnostics();
        let measured = rows.iter().find(|row| row.rtt_ms == Some(200)).unwrap();
        assert_eq!(
            (measured.ahead, measured.behind, measured.bytes),
            (Some(30.), Some(6.5), Some(10485760))
        );
        assert!(rows.iter().any(|row| row.ahead.is_none()));
        hub.handle_ws_msg(key, "b", b, SyncClientMsg::Buffering { position_sec: 95. }, None, now);
        hub.handle_ws_msg(
            key,
            "a",
            connections[0].1,
            SyncClientMsg::Report {
                position_sec: 103.,
                duration_sec: Some(3600.),
                paused: false,
                rate: 1.,
            },
            None,
            now + 3000,
        );
        {
            let rooms = hub.rooms.lock().unwrap();
            let r = rooms.get(&key).unwrap().lock().unwrap();
            assert!(!r.waiting);
            assert!((r.current_pos(now + 3000) - 103.).abs() < 0.01);
            assert_eq!(r.lag_for(0, now + 3000), None);
            assert_eq!(r.lag_for(0, now + 4000), Some(4));
            assert_eq!(r.lag_for(1, now + 4000), None);
        }
        hub.handle_ws_msg(
            key,
            "b",
            b,
            SyncClientMsg::Pause { position_sec: 99. },
            None,
            now + 4000,
        );
        hub.handle_ws_msg(
            key,
            "a",
            connections[0].1,
            SyncClientMsg::Play {
                position_sec: 104.,
                source: Some("coordinated".into()),
            },
            None,
            now + 4500,
        );
        {
            let rooms = hub.rooms.lock().unwrap();
            let r = rooms.get(&key).unwrap().lock().unwrap();
            assert_eq!(r.current_pos(now + 4500), 99.);
            assert!(r.waiting);
            assert!(r.members.iter().all(|m| !m.ready));
        }
        hub.handle_ws_msg(
            key,
            "b",
            b,
            SyncClientMsg::Play {
                position_sec: 101.,
                source: Some("coordinated".into()),
            },
            None,
            now + 4600,
        );
        hub.sweep(now + 4500 + PLAY_BARRIER_TIMEOUT_MS);
        let rooms = hub.rooms.lock().unwrap();
        let r = rooms.get(&key).unwrap().lock().unwrap();
        assert!(!r.waiting);
        assert!(r.current_pos(now + 6500) > 99.);
    }

    #[test]
    fn unpause_waits_for_peer_ready_with_short_timeout() {
        let hub = SyncHub::new();
        let mut t = 2_500_000_i64;
        hub.join_in_memory(1, &join_req("a", "ПК"), &[], None, t);
        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(3600.0),
                file_index: None,
            },
            None,
            t,
        );

        hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t);
        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "b".into(),
            exp: 9_999_999_999,
        };
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t).unwrap();
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(3600.0),
                file_index: None,
            },
            None,
            t,
        );
        while rx_a.try_recv().is_ok() {}

        // Pause both viewers, then A presses Play -> room waits for B before advancing.
        hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Pause { position_sec: 1800.0 }, None, t);
        let _ = rx_a.try_recv();
        t += 5_000;
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Play {
                position_sec: 1800.0,
                source: None,
            },
            None,
            t,
        );
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::State(st) => {
                assert!(!st.paused);
                assert!(st.waiting);
                assert_eq!(st.event, SyncEventKind::Play);
                assert_eq!(st.waiting_for, vec!["Телефон".to_owned()]);
            }
            _ => panic!("expected waiting play state"),
        }

        // B confirms Ready -> room resumes immediately.
        t += 400;
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Ready {
                position_sec: 1800.0,
                duration_sec: Some(3600.0),
                file_index: None,
            },
            None,
            t,
        );
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::State(st) => {
                assert!(!st.waiting);
                assert_eq!(st.event, SyncEventKind::Resumed);
            }
            _ => panic!("expected resumed state"),
        }

        // If an older client does not ACK Play with Ready, the short unpause grace window releases it.
        t += 1_000;
        hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Pause { position_sec: 1801.0 }, None, t);
        let _ = rx_a.try_recv();
        t += 1_000;
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Play {
                position_sec: 1801.0,
                source: None,
            },
            None,
            t,
        );
        let _ = rx_a.try_recv();
        t += PLAY_BARRIER_TIMEOUT_MS;
        hub.sweep(t);
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::State(st) => {
                assert!(!st.waiting);
                assert_eq!(st.event, SyncEventKind::Resumed);
            }
            _ => panic!("expected short unpause timeout resume"),
        }
    }

    #[test]
    fn report_does_not_pause_solo_room() {
        let hub = SyncHub::new();
        let t = 3_000_000_i64;
        let (s1, _) = hub.join_in_memory(1, &join_req("a", "ПК"), &[], None, t);
        assert!(!s1.paused);

        let (tx_a, _rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();

        // A transient `paused: true` telemetry report (e.g. while loading/seeking)
        // must not flip `room.paused` or reset anchor_pos to 0.
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Seek { position_sec: 1942.0 },
            None,
            t + 500,
        );
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Report {
                position_sec: 0.0,
                duration_sec: Some(7200.0),
                paused: true,
                rate: 1.0,
            },
            None,
            t + 1_000,
        );
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 1942.0,
                duration_sec: Some(7200.0),
                file_index: Some(0),
            },
            None,
            t + 1_500,
        );

        let (_, rejoined) = hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t + 1_600);
        assert!(rejoined);
        let state = hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t + 1_600).0;
        assert!(!state.paused);
        assert!((state.position_sec - 1942.0).abs() < 1.0);
    }

    #[test]
    fn multi_device_sound_ownership_and_handoff() {
        let hub = SyncHub::new();
        let mut t = 4_000_000_i64;

        // First device owns sound by default.
        let (s1, _) = hub.join_in_memory(1, &join_req("a", "ПК"), &[], None, t);
        assert_eq!(s1.sound_client_id.as_deref(), Some("a"));

        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();

        // Second device joins -> existing owner ("a") retains sound.
        let (s2, joined) = hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t + 100);
        assert!(joined);
        assert_eq!(s2.sound_client_id.as_deref(), Some("a"));

        let (tx_b, mut rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "b".into(),
            exp: 9_999_999_999,
        };
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t + 100).unwrap();
        while rx_a.try_recv().is_ok() {}
        while rx_b.try_recv().is_ok() {}

        // Invalid target is ignored.
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Sound {
                client_id: "ghost".into(),
            },
            None,
            t + 200,
        );
        assert!(rx_a.try_recv().is_err());

        // Switching sound to "b" broadcasts SyncEventKind::Sound to both devices.
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Sound { client_id: "b".into() },
            None,
            t + 300,
        );
        for rx in [&mut rx_a, &mut rx_b] {
            match rx.try_recv().unwrap() {
                SyncServerMsg::State(st) => {
                    assert_eq!(st.event, SyncEventKind::Sound);
                    assert_eq!(st.sound_client_id.as_deref(), Some("b"));
                    assert_eq!(st.updated_by.as_deref(), Some("a"));
                }
                _ => panic!("expected state"),
            }
        }

        // Redundant switch to the same owner does not emit an extra broadcast.
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Sound { client_id: "b".into() },
            None,
            t + 400,
        );
        assert!(rx_a.try_recv().is_err());

        // Sound owner leaves -> sound automatically hands off to remaining member ("a").
        hub.remove_member(key, "b", Some(conn_b), t + 500);
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::State(st) => {
                assert_eq!(st.members.len(), 1);
                assert_eq!(st.sound_client_id.as_deref(), Some("a"));
            }
            _ => panic!("expected member leave handoff"),
        }

        // Rejoin "b", switch sound to "b", then let "b" time out in sweep() -> handoff back to "a".
        t += 1_000;
        hub.join_in_memory(1, &join_req("b", "Телефон"), &[], None, t);
        let (_, conn_b2, _) = hub
            .attach_ws(&claims_b, mpsc::channel(WS_OUTBOUND_CAPACITY).0, t)
            .unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Sound { client_id: "b".into() },
            None,
            t + 100,
        );
        while rx_a.try_recv().is_ok() {}
        let _ = conn_b2;
        t += HEARTBEAT_TIMEOUT_MS + 1_000;
        hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Ping { client_ms: t }, None, t);
        let _ = rx_a.try_recv(); // Pong
        hub.sweep(t);
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::State(st) => {
                assert_eq!(st.members.len(), 1);
                assert_eq!(st.sound_client_id.as_deref(), Some("a"));
            }
            _ => panic!("expected sweep handoff"),
        }
    }

    #[test]
    fn notifies_matching_players_when_preload_finishes() {
        let hub = SyncHub::new();
        let t = 5_000_000_i64;
        let hash_a = "a".repeat(40);
        hub.join_in_memory(1, &join_req("a", "ПК"), &[], None, t);
        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        assert!(!hub.has_playing_hash_at(&hash_a, t));
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 10.0,
                duration_sec: Some(5000.0),
                file_index: Some(1),
            },
            None,
            t + 100,
        );
        assert!(hub.has_playing_hash_at(&hash_a, t + 100));
        while rx_a.try_recv().is_ok() {}

        hub.notify_preload_ready_at(
            &[1],
            MediaKind::Movie,
            603,
            0,
            0,
            &hash_a,
            Some("Матрица 1080p"),
            Some("1080p"),
            Some("Дубляж"),
            t + 100,
        );
        match rx_a.try_recv().unwrap() {
            SyncServerMsg::PreloadReady {
                kind,
                tmdb_id,
                season,
                infohash,
                quality,
                voice,
                ..
            } => {
                assert_eq!(kind, MediaKind::Movie);
                assert_eq!(tmdb_id, 603);
                assert_eq!(season, 0);
                assert_eq!(infohash, hash_a);
                assert_eq!(quality.as_deref(), Some("1080p"));
                assert_eq!(voice.as_deref(), Some("Дубляж"));
            }
            other => panic!("expected PreloadReady, got {other:?}"),
        }
    }

    #[test]
    fn saves_position_without_duration() {
        let hub = SyncHub::new();
        let t = 5_000_000_i64;
        let mut req = join_req("a", "ПК");
        req.kind = MediaKind::Tv;
        req.tmdb_id = 1622;
        req.season = 1;
        req.episode = 1;
        hub.join_in_memory(1, &req, &[], None, t);
        let (tx_a, _rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Tv,
            tmdb_id: 1622,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: None,
                file_index: Some(1),
            },
            None,
            t,
        );
        // At 0s with unknown duration, nothing meaningful to persist yet.
        assert!(hub
            .leave_http(
                1,
                &SyncLeaveRequest {
                    client_id: "a".into(),
                    kind: MediaKind::Tv,
                    tmdb_id: 1622,
                    position_sec: 0.2,
                    duration_sec: None,
                    finished: false,
                },
                t,
            )
            .is_none());

        // Rejoin and watch past 1s with unknown duration -> timecode must be saved.
        hub.join_in_memory(1, &req, &[], None, t);
        let (tx_a2, _rx_a2) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (_, conn_a2, _) = hub.attach_ws(&claims_a, tx_a2, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn_a2,
            SyncClientMsg::Ready {
                position_sec: 125.0,
                duration_sec: None,
                file_index: Some(1),
            },
            None,
            t,
        );
        let job = hub
            .leave_http(
                1,
                &SyncLeaveRequest {
                    client_id: "a".into(),
                    kind: MediaKind::Tv,
                    tmdb_id: 1622,
                    position_sec: 125.0,
                    duration_sec: None,
                    finished: false,
                },
                t + 5_000,
            )
            .expect("expected save job when position >= 1s even without duration");
        assert!((job.update.position_sec - 125.0).abs() < 0.01);
        assert_eq!(job.update.duration_sec, 0.0);
        assert_eq!(job.update.season, 1);
        assert_eq!(job.update.episode, 1);
    }

    #[test]
    fn solo_reconnect_preserves_paused_state_and_does_not_tick() {
        let hub = SyncHub::new();
        let mut t = 6_000_000_i64;
        let saved = vec![Progress {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            position_sec: 1200.0,
            duration_sec: 5000.0,
            finished: false,
            release: None,
            updated_at: Utc::now(),
        }];

        // Initial solo open, Ready, then Pause at 1250s.
        hub.join_in_memory(1, &join_req("a", "ПК"), &saved, None, t);
        let claims = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (tx1, _rx1) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (key, conn1, _) = hub.attach_ws(&claims, tx1, t).unwrap();
        hub.handle_ws_msg(
            key,
            "a",
            conn1,
            SyncClientMsg::Ready {
                position_sec: 1200.0,
                duration_sec: Some(5000.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        t += 50_000;
        hub.handle_ws_msg(key, "a", conn1, SyncClientMsg::Pause { position_sec: 1250.0 }, None, t);

        // Backgrounded tab misses heartbeats -> room swept after timeout.
        t += HEARTBEAT_TIMEOUT_MS + 1_000;
        let timeout_saves = hub.sweep(t);
        assert_eq!(timeout_saves.len(), 1);
        assert!((timeout_saves[0].update.position_sec - 1250.0).abs() < 0.01);

        // Client reconnects 10 minutes later still paused -> recreated room stays paused & frozen.
        t += 600_000;
        let mut rejoin = join_req("a", "ПК");
        rejoin.reconnect_pos = Some(1250.0);
        rejoin.paused = Some(true);
        let (st, joined_existing) = hub.join_in_memory(1, &rejoin, &saved, None, t);
        assert!(!joined_existing);
        assert!(st.paused);
        assert!((st.position_sec - 1250.0).abs() < 0.01);

        // Even while connected paused for 30s, periodic sweep must not tick or auto-save ahead.
        let (tx2, _rx2) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let _ = hub.attach_ws(&claims, tx2, t).unwrap();
        t += 30_000;
        assert!(hub.sweep(t).is_empty());

        // Offline pause before quick (<18s) sole-member reconnect must also preserve pause.
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 604,
            cid: "b".into(),
            exp: 9_999_999_999,
        };
        let mut quick_req = join_req("b", "Телефон");
        quick_req.tmdb_id = 604;
        hub.join_in_memory(1, &quick_req, &[], None, t);
        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (key_b, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t).unwrap();
        hub.handle_ws_msg(
            key_b,
            "b",
            conn_b,
            SyncClientMsg::Ready {
                position_sec: 100.0,
                duration_sec: Some(3000.0),
                file_index: None,
            },
            None,
            t,
        );
        t += 5_000;
        quick_req.paused = Some(true);
        quick_req.reconnect_pos = Some(102.0);
        let (st_b, joined_b) = hub.join_in_memory(1, &quick_req, &[], None, t);
        assert!(joined_b);
        assert!(st_b.paused);
        assert!((st_b.position_sec - 102.0).abs() < 0.01);
    }

    #[test]
    fn solo_room_clock_does_not_tick_before_ready() {
        let hub = SyncHub::new();
        let mut t = 7_000_000_i64;
        let saved = vec![Progress {
            kind: MediaKind::Movie,
            tmdb_id: 605,
            season: 0,
            episode: 0,
            position_sec: 1000.0,
            duration_sec: 6000.0,
            finished: false,
            release: None,
            updated_at: Utc::now(),
        }];
        let mut req = join_req("a", "ПК");
        req.tmdb_id = 605;
        let (s0, _) = hub.join_in_memory(1, &req, &saved, None, t);
        assert!(!s0.waiting);
        assert!(!s0.paused);
        assert!((s0.position_sec - 1000.0).abs() < 0.01);

        let claims = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 605,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let (tx, _rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (key, conn, _) = hub.attach_ws(&claims, tx, t).unwrap();

        // Keep connection alive with Ping for 40s (past BARRIER_TIMEOUT_MS & AUTO_SAVE_INTERVAL_MS)
        // while client is still connecting to torrent / ffprobe without Ready.
        for _ in 0..4 {
            t += 10_000;
            hub.handle_ws_msg(key, "a", conn, SyncClientMsg::Ping { client_ms: t }, None, t);
            assert!(
                hub.sweep(t).is_empty(),
                "startup wait must not tick or overwrite DB before Ready"
            );
        }

        // Now Ready arrives at 1000s -> timer unlocks cleanly from 1000s, not 1040s!
        hub.handle_ws_msg(
            key,
            "a",
            conn,
            SyncClientMsg::Ready {
                position_sec: 1000.0,
                duration_sec: Some(6000.0),
                file_index: Some(1),
            },
            None,
            t,
        );
        t += 15_000;
        let jobs = hub.sweep(t);
        assert_eq!(jobs.len(), 1);
        assert!((jobs[0].update.position_sec - 1015.0).abs() < 0.1);
    }

    #[test]
    fn multi_device_cold_start_barrier_does_not_timeout_before_any_ready() {
        let hub = SyncHub::new();
        let mut t = 8_000_000_i64;
        let mut req_a = join_req("a", "Андроид");
        req_a.tmdb_id = 606;
        let mut req_b = join_req("b", "ПК");
        req_b.tmdb_id = 606;

        hub.join_in_memory(1, &req_a, &[], None, t);
        let (s_join_b, _) = hub.join_in_memory(1, &req_b, &[], None, t);
        assert!(s_join_b.waiting);
        assert_eq!(s_join_b.position_sec, 0.0);

        let (tx_a, mut rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 606,
            cid: "a".into(),
            exp: 9_999_999_999,
        };
        let claims_b = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 606,
            cid: "b".into(),
            exp: 9_999_999_999,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t).unwrap();
        while rx_a.try_recv().is_ok() {}

        // Both devices stay in cold torrent connect/probe for 45s (> BARRIER_TIMEOUT_MS).
        for _ in 0..3 {
            t += 15_000;
            hub.handle_ws_msg(key, "a", conn_a, SyncClientMsg::Ping { client_ms: t }, None, t);
            hub.handle_ws_msg(key, "b", conn_b, SyncClientMsg::Ping { client_ms: t }, None, t);
            while rx_a.try_recv().is_ok() {}
            assert!(hub.sweep(t).is_empty());
        }

        // Neither became ready, so barrier must STILL hold waiting and keep position at 0.0.
        let mut rejoin_b = req_b.clone();
        rejoin_b.reconnect_pos = Some(0.0);
        let (st_mid, _) = hub.join_in_memory(1, &rejoin_b, &[], None, t);
        assert!(st_mid.waiting);
        assert_eq!(st_mid.position_sec, 0.0);

        // Once both finish loading and report Ready, playback unlocks cleanly from 0.0 (not 45.0).
        hub.handle_ws_msg(
            key,
            "a",
            conn_a,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(6000.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        hub.handle_ws_msg(
            key,
            "b",
            conn_b,
            SyncClientMsg::Ready {
                position_sec: 0.0,
                duration_sec: Some(6000.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        while let Ok(msg) = rx_a.try_recv() {
            if let SyncServerMsg::State(st) = msg {
                if !st.waiting {
                    assert_eq!(st.event, SyncEventKind::Resumed);
                    assert_eq!(st.position_sec, 0.0);
                }
            }
        }
    }

    #[test]
    fn pong_keeps_paused_room_alive_and_eviction_closes_channel() {
        let hub = SyncHub::new();
        let mut t = SyncHub::now_ms();
        let req = join_req("host", "Host screen");
        let _ = hub.join_in_memory(3, &req, &[], None, t);
        let (tx, mut rx) = mpsc::channel(16);
        let (key, conn, _) = hub
            .attach_ws(
                &SyncTicketClaims {
                    uid: 3,
                    party_host: None,
                    kind: MediaKind::Movie,
                    tmdb_id: 603,
                    cid: "host".into(),
                    exp: t / 1000 + 120,
                },
                tx,
                t,
            )
            .unwrap();
        hub.handle_ws_msg(
            key,
            "host",
            conn,
            SyncClientMsg::Ready {
                position_sec: 120.0,
                duration_sec: Some(8500.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        hub.handle_ws_msg(key, "host", conn, SyncClientMsg::Pause { position_sec: 120.0 }, None, t);

        // Simulate 2 minutes paused while only WebSocket protocol Pongs refresh the connection.
        for _ in 0..8 {
            t += 15_000;
            assert!(hub.touch_member(key, "host", conn, t));
            let _ = hub.sweep(t);
            assert_eq!(hub.watch_parties().len(), 1);
        }

        // Once the connection genuinely dies past HEARTBEAT_TIMEOUT_MS, sweep evicts the member,
        // drops its outbound sender (triggering socket close), and touch_member reports false.
        t += HEARTBEAT_TIMEOUT_MS + 1_000;
        let _ = hub.sweep(t);
        assert!(hub.watch_parties().is_empty());
        assert!(!hub.touch_member(key, "host", conn, t));
        while rx.try_recv().is_ok() {}
        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected)
        ));
    }

    #[test]
    fn solo_http_progress_advances_and_resyncs_paused_room() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let req = join_req("phone", "Приложение, Android");
        let _ = hub.join_in_memory(1, &req, &[], None, t);
        let (tx, _rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (key, conn, _) = hub
            .attach_ws(
                &SyncTicketClaims {
                    uid: 1,
                    party_host: None,
                    kind: MediaKind::Movie,
                    tmdb_id: 603,
                    cid: "phone".into(),
                    exp: t / 1000 + 120,
                },
                tx,
                t,
            )
            .unwrap();
        hub.handle_ws_msg(
            key,
            "phone",
            conn,
            SyncClientMsg::Ready {
                position_sec: 2902.0,
                duration_sec: Some(5208.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        hub.handle_ws_msg(
            key,
            "phone",
            conn,
            SyncClientMsg::Pause { position_sec: 2902.0 },
            None,
            t,
        );

        let update = ProgressUpdate {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            position_sec: 3033.0,
            duration_sec: 5208.0,
            release: None,
            device: Some("Приложение, Android".into()),
            playback_started_at_ms: None,
            watched_sec: None,
        };
        assert!(hub.should_accept_http_progress(1, &update));

        let mut rejoin = join_req("phone", "Приложение, Android");
        rejoin.reconnect_pos = None;
        let (st, _) = hub.join_in_memory(1, &rejoin, &[], None, t + 1_000);
        assert!((st.position_sec - 3033.0).abs() < 0.01);
    }

    #[test]
    fn sole_self_rejoin_updates_anchor_even_without_paused_flag() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let req = join_req("phone", "Приложение, Android");
        let _ = hub.join_in_memory(1, &req, &[], None, t);
        let (tx, _rx) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let (key, conn, _) = hub
            .attach_ws(
                &SyncTicketClaims {
                    uid: 1,
                    party_host: None,
                    kind: MediaKind::Movie,
                    tmdb_id: 603,
                    cid: "phone".into(),
                    exp: t / 1000 + 120,
                },
                tx,
                t,
            )
            .unwrap();
        hub.handle_ws_msg(
            key,
            "phone",
            conn,
            SyncClientMsg::Ready {
                position_sec: 3033.0,
                duration_sec: Some(5208.0),
                file_index: Some(0),
            },
            None,
            t,
        );

        let mut rejoin = join_req("phone", "Приложение, Android");
        rejoin.paused = None;
        rejoin.reconnect_pos = Some(3413.7);
        let (st, joined_existing) = hub.join_in_memory(1, &rejoin, &[], None, t + 5_000);
        assert!(joined_existing);
        assert!((st.position_sec - 3413.7).abs() < 0.5);
    }

    #[test]
    fn dormant_room_survives_background_pause_and_keeps_viewer_names() {
        let hub = SyncHub::new();
        let mut t = SyncHub::now_ms();
        let host_req = join_req("host", "Телефон А");
        hub.join_in_memory(1, &host_req, &[], None, t);
        let (tx_a, _rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_a = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "host".into(),
            exp: i64::MAX,
        };
        let (key, conn_a, _) = hub.attach_ws(&claims_a, tx_a, t).unwrap();
        let ready = SyncClientMsg::Ready {
            position_sec: 500.0,
            duration_sec: Some(5000.0),
            file_index: Some(0),
        };
        hub.handle_ws_msg(key, "host", conn_a, ready.clone(), None, t);

        let party = hub.watch_parties().pop().unwrap();
        let guest_join = kino_core::WatchPartyJoin {
            target: party.target.clone(),
            client_id: "party-b".into(),
            device: "Телефон Б".into(),
            native: false,
        };
        hub.join_party(2, &guest_join, t + 1_000).unwrap();
        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let claims_b = SyncTicketClaims {
            uid: 2,
            party_host: Some(1),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "party-b".into(),
            exp: i64::MAX,
        };
        let (_, conn_b, _) = hub.attach_ws(&claims_b, tx_b, t + 1_000).unwrap();
        hub.handle_ws_msg(key, "party-b", conn_b, ready, None, t + 1_000);
        hub.handle_ws_msg(
            key,
            "party-b",
            conn_b,
            SyncClientMsg::Pause { position_sec: 505.0 },
            None,
            t + 5_000,
        );

        // Host explicitly leaves -> room stays alive with guest's ID only (no vanished creator).
        hub.leave_http(
            1,
            &SyncLeaveRequest {
                client_id: "host".into(),
                kind: MediaKind::Movie,
                tmdb_id: 603,
                position_sec: 505.0,
                duration_sec: Some(5000.0),
                finished: false,
            },
            t + 6_000,
        );
        let parties_after_host_left = hub.watch_parties();
        assert_eq!(parties_after_host_left.len(), 1);
        assert_eq!(parties_after_host_left[0].member_user_ids, vec![2]);

        // Guest backgrounds phone past HEARTBEAT_TIMEOUT_MS -> room goes dormant instead of vanishing.
        t += HEARTBEAT_TIMEOUT_MS + 10_000;
        let _ = hub.sweep(t);
        assert!(hub.watch_parties().is_empty());

        // 2 minutes later, guest returns from background and reconnects to the SAME room_id.
        t += 120_000;
        let restored = hub.join_party(2, &guest_join, t).unwrap();
        assert!((restored.position_sec - 505.0).abs() < 0.01);
        assert!(restored.paused);

        // And creator can also reconnect to the same room via WatchPartyJoin!
        let self_rejoin = kino_core::WatchPartyJoin {
            target: party.target.clone(),
            client_id: "party-a2".into(),
            device: "Планшет А".into(),
            native: false,
        };
        let restored_a = hub.join_party(1, &self_rejoin, t + 500).unwrap();
        assert!((restored_a.position_sec - 505.0).abs() < 0.01);

        // After DORMANT_ROOM_TTL_MS with nobody connected, the dormant room expires.
        t += HEARTBEAT_TIMEOUT_MS + 10_000;
        let _ = hub.sweep(t);
        t += DORMANT_ROOM_TTL_MS + 1_000;
        let _ = hub.sweep(t);
        assert!(hub.join_party(2, &guest_join, t).is_err());
    }

    #[test]
    fn closes_room_paused_over_30_minutes_and_supports_weakest_link_and_background_grace() {
        let hub = SyncHub::new();
        let mut t = SyncHub::now_ms();
        let mut host_req = join_req("host-win", "Приложение, Windows");
        host_req.native = true;
        let (init_state, _) = hub.join_in_memory(1, &host_req, &[], None, t);
        assert!(!init_state.force_transcode);

        let (tx_host, mut rx_host) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let host_claims = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "host-win".into(),
            exp: i64::MAX,
        };
        let (key, conn_host, _) = hub.attach_ws(&host_claims, tx_host, t).unwrap();
        hub.handle_ws_msg(
            key,
            "host-win",
            conn_host,
            SyncClientMsg::Ready {
                position_sec: 200.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        hub.handle_ws_msg(
            key,
            "host-win",
            conn_host,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(6),
                buffered_sec: Some(25.0),
                transcoded: Some(false),
                reason: None,
            },
            None,
            t,
        );

        // Browser guest from Vietnam joins -> room flips `force_transcode = true` for ALL members.
        let party = hub.watch_parties().pop().unwrap();
        let guest_join = kino_core::WatchPartyJoin {
            target: party.target.clone(),
            client_id: "party-vn".into(),
            device: "Браузер, Windows".into(),
            native: false,
        };
        let joined_state = hub.join_party(4, &guest_join, t + 1_000).unwrap();
        assert!(joined_state.force_transcode);
        assert!(joined_state.shared_room_id.is_some());
        assert!(!joined_state.waiting);

        let (tx_guest, mut rx_guest) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let guest_claims = SyncTicketClaims {
            uid: 4,
            party_host: Some(1),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "party-vn".into(),
            exp: i64::MAX,
        };
        let (_, conn_guest, _) = hub.attach_ws(&guest_claims, tx_guest, t + 1_000).unwrap();
        hub.handle_ws_msg(
            key,
            "party-vn",
            conn_guest,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(320),
                buffered_sec: Some(10.0),
                transcoded: Some(true),
                reason: None,
            },
            None,
            t + 1_500,
        );

        // Readiness updates do not restart the native viewer.
        hub.handle_ws_msg(
            key,
            "host-win",
            conn_host,
            SyncClientMsg::Ready {
                position_sec: 201.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t + 2_000,
        );
        hub.handle_ws_msg(
            key,
            "party-vn",
            conn_guest,
            SyncClientMsg::Ready {
                position_sec: 201.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t + 2_200,
        );
        let mut resumed = None;
        while let Ok(msg) = rx_host.try_recv() {
            if let SyncServerMsg::State(st) = msg {
                if st.event == SyncEventKind::Members {
                    resumed = Some(*st);
                }
            }
        }
        let resumed = resumed.expect("resumed snapshot");
        assert_eq!(resumed.weakest_client_id.as_deref(), Some("party-vn"));
        assert!(!resumed.waiting);
        assert_eq!(resumed.start_at_server_ms, None);

        // Guest minimizes phone/tab -> survives well past 45s HEARTBEAT_TIMEOUT_MS!
        t += 5_000;
        let bg_save = hub.handle_ws_msg(
            key,
            "party-vn",
            conn_guest,
            SyncClientMsg::Background {
                backgrounded: true,
                position_sec: 205.0,
            },
            None,
            t,
        );
        assert!(bg_save.is_some());
        t += 120_000; // 2 minutes without guest WS pings while backgrounded
        hub.touch_member(key, "host-win", conn_host, t);
        let _ = hub.sweep(t);
        assert_eq!(hub.watch_parties()[0].member_user_ids, vec![1, 4]);

        // Host pauses room -> after >30 minutes paused, room auto-closes and notifies members!
        let _ = hub.handle_ws_msg(
            key,
            "host-win",
            conn_host,
            SyncClientMsg::Pause { position_sec: 320.0 },
            None,
            t,
        );
        while rx_host.try_recv().is_ok() {}
        while rx_guest.try_recv().is_ok() {}

        t += PAUSED_ROOM_TTL_MS + 2_000;
        hub.touch_member(key, "host-win", conn_host, t);
        let saves = hub.sweep(t);
        assert!(!saves.is_empty());
        assert!(!hub.drain_closed_rooms().is_empty());
        let mut got_closed = false;
        while let Ok(msg) = rx_host.try_recv() {
            if matches!(msg, SyncServerMsg::RoomClosed { .. }) {
                got_closed = true;
            }
        }
        assert!(got_closed);
        assert!(hub.watch_parties().is_empty());
    }

    #[test]
    fn multi_member_unpause_ignores_bogus_position_jump() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut req = join_req("host", "Windows");
        req.reconnect_pos = Some(200.0);
        let _ = hub.join_in_memory(1, &req, &[], None, t);
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "host".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "host",
            conn_h,
            SyncClientMsg::Ready {
                position_sec: 200.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();
        let joined = hub
            .join_party(
                2,
                &kino_core::WatchPartyJoin {
                    target: party.target,
                    client_id: "guest".into(),
                    device: "Chrome".into(),
                    native: false,
                },
                t + 500,
            )
            .unwrap();
        let shared_room_id = joined.shared_room_id.expect("shared room id");
        let (tx_g, _rx_g) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_g = SyncTicketClaims {
            uid: 2,
            party_host: Some(1),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "guest".into(),
            exp: i64::MAX,
        };
        let (_, conn_g, _) = hub.attach_ws(&c_g, tx_g, t + 500).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "host",
            conn_h,
            SyncClientMsg::Pause { position_sec: 207.0 },
            None,
            t + 1_000,
        );
        // Guest unpauses with a corrupted double-offset timestamp (417s vs room's 207s):
        // server must keep room anchor at 207.0s instead of teleporting everyone forward.
        let _ = hub.handle_ws_msg(
            key,
            "guest",
            conn_g,
            SyncClientMsg::Play {
                position_sec: 417.0,
                source: None,
            },
            None,
            t + 2_000,
        );
        let pos = hub.room_position(&shared_room_id).unwrap();
        assert!((pos - 207.0).abs() < 1.0, "expected ~207s, got {pos}");
    }

    fn rel_4k(ch: char) -> ReleaseChoiceUpdate {
        ReleaseChoiceUpdate {
            kind: MediaKind::Movie,
            tmdb_id: 603,
            season: 0,
            episode: 0,
            infohash: ch.to_string().repeat(40),
            title: Some("Movie 2160p HDR".into()),
            quality: Some("2160p".into()),
            quality_key: Some("2160p".into()),
            voice: Some("Дубляж".into()),
        }
    }

    #[test]
    fn browser_blocked_from_4k_solo_and_party() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();

        // Browser cannot open a solo 4K room.
        let mut browser_req = join_req("b1", "Браузер");
        browser_req.native = false;
        browser_req.release = rel_4k('a');
        let err = hub
            .try_join_in_memory(1, &browser_req, &[], None, t)
            .expect_err("browser 4K solo must fail");
        assert_eq!(err.code, BROWSER_SOLO_4K_ERROR_CODE);

        // Native app opens the 4K room fine.
        let mut native_req = join_req("n1", "Приложение");
        native_req.native = true;
        native_req.release = rel_4k('a');
        hub.try_join_in_memory(1, &native_req, &[], None, t)
            .expect("native 4K solo must succeed");
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Ready {
                position_sec: 10.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();

        // Guest in browser cannot join the 4K room.
        let err = hub
            .join_party(
                2,
                &kino_core::WatchPartyJoin {
                    target: party.target.clone(),
                    client_id: "party-b".into(),
                    device: "Браузер".into(),
                    native: false,
                },
                t + 500,
            )
            .expect_err("browser guest must be blocked from 4K party");
        assert_eq!(err.code, BROWSER_4K_ERROR_CODE);

        // Guest in native app CAN join the 4K room.
        hub.join_party(
            2,
            &kino_core::WatchPartyJoin {
                target: party.target,
                client_id: "party-n".into(),
                device: "Приложение".into(),
                native: true,
            },
            t + 600,
        )
        .expect("native guest must be allowed into 4K party");
    }

    #[test]
    fn room_with_browser_blocks_switching_to_4k() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("n1", "Приложение");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_h, mut rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Ready {
                position_sec: 10.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();
        hub.join_party(
            2,
            &kino_core::WatchPartyJoin {
                target: party.target,
                client_id: "party-b".into(),
                device: "Браузер".into(),
                native: false,
            },
            t + 500,
        )
        .unwrap();

        // Drain existing messages.
        while rx_h.try_recv().is_ok() {}

        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Release { release: rel_4k('b') },
            None,
            t + 1_000,
        );
        let msg = rx_h.try_recv().expect("expected error message");
        assert!(matches!(msg, SyncServerMsg::Error { .. }));
        assert!(hub.room_position(&hub.watch_parties()[0].target.room_id).is_some());
        // Room release must remain non-4K.
        let rooms = hub.rooms.lock().unwrap();
        let room = rooms.get(&key).unwrap().lock().unwrap();
        assert!(!is_4k_release(&room.release));
    }

    #[test]
    fn shared_stream_kept_alive_when_browser_viewer_remains() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("n1", "Приложение");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Ready {
                position_sec: 50.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();
        let joined = hub
            .join_party(
                2,
                &kino_core::WatchPartyJoin {
                    target: party.target,
                    client_id: "party-b".into(),
                    device: "Браузер".into(),
                    native: false,
                },
                t + 500,
            )
            .unwrap();
        let shared_room_id = joined.shared_room_id.expect("shared room id");
        let _ = hub.drain_closed_rooms();

        // Native host leaves while browser guest stays -> shared stream must NOT be closed.
        let _ = hub.remove_member(key, "n1", Some(conn_h), t + 1_000);
        let closed = hub.drain_closed_rooms();
        assert!(!closed.contains(&shared_room_id));
    }

    #[test]
    fn shared_stream_closes_when_last_transcoded_member_switches_direct() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("n1", "Приложение");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let joined = hub.try_join_in_memory(1, &host_req, &[], None, t + 100).unwrap().0;
        let room_id = joined.shared_room_id.unwrap_or_else(|| {
            hub.rooms
                .lock()
                .expect("rooms")
                .get(&key)
                .unwrap()
                .lock()
                .expect("room")
                .id
                .clone()
        });
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(10),
                buffered_sec: Some(5.0),
                transcoded: Some(true),
                reason: None,
            },
            None,
            t + 200,
        );
        assert!(hub.drain_closed_rooms().is_empty());

        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(10),
                buffered_sec: Some(5.0),
                transcoded: Some(false),
                reason: None,
            },
            None,
            t + 300,
        );
        assert!(hub.drain_closed_rooms().contains(&room_id));
    }

    #[test]
    fn backgrounded_buffering_member_clears_waiting_since() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("n1", "Приложение");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Ready {
                position_sec: 50.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();
        hub.join_party(
            2,
            &kino_core::WatchPartyJoin {
                target: party.target,
                client_id: "party-b".into(),
                device: "Браузер".into(),
                native: false,
            },
            t + 500,
        )
        .unwrap();
        let (tx_b, _rx_b) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_b = SyncTicketClaims {
            uid: 2,
            party_host: Some(1),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "party-b".into(),
            exp: i64::MAX,
        };
        let (_, conn_b, _) = hub.attach_ws(&c_b, tx_b, t + 500).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "party-b",
            conn_b,
            SyncClientMsg::Buffering { position_sec: 50.0 },
            None,
            t + 600,
        );
        let _ = hub.handle_ws_msg(
            key,
            "party-b",
            conn_b,
            SyncClientMsg::Background {
                backgrounded: true,
                position_sec: 50.0,
            },
            None,
            t + 700,
        );
        let rooms = hub.rooms.lock().unwrap();
        let room = rooms.get(&key).unwrap().lock().unwrap();
        let guest = room.members.iter().find(|m| m.client_id == "party-b").unwrap();
        assert!(guest.backgrounded);
        assert!(guest.waiting_since_ms.is_none());
    }

    #[test]
    fn play_command_clears_backgrounded_state() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("n1", "Приложение, Windows");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_h, _rx_h) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_h = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "n1".into(),
            exp: i64::MAX,
        };
        let (key, conn_h, _) = hub.attach_ws(&c_h, tx_h, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Pause { position_sec: 120.0 },
            None,
            t + 100,
        );
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Background {
                backgrounded: true,
                position_sec: 120.0,
            },
            None,
            t + 200,
        );
        let _ = hub.handle_ws_msg(
            key,
            "n1",
            conn_h,
            SyncClientMsg::Play {
                position_sec: 120.0,
                source: None,
            },
            None,
            t + 300,
        );
        let rooms = hub.rooms.lock().unwrap();
        let room = rooms.get(&key).unwrap().lock().unwrap();
        let host = room.members.iter().find(|m| m.client_id == "n1").unwrap();
        assert!(!host.backgrounded);
    }

    #[test]
    fn native_peer_stays_direct_during_another_viewers_fallback() {
        let hub = SyncHub::new();
        let t = SyncHub::now_ms();
        let mut host_req = join_req("win", "Приложение, Windows");
        host_req.native = true;
        hub.try_join_in_memory(1, &host_req, &[], None, t).unwrap();
        let (tx_w, _rx_w) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_w = SyncTicketClaims {
            uid: 1,
            party_host: None,
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "win".into(),
            exp: i64::MAX,
        };
        let (key, conn_w, _) = hub.attach_ws(&c_w, tx_w, t).unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "win",
            conn_w,
            SyncClientMsg::Ready {
                position_sec: 50.0,
                duration_sec: Some(3600.0),
                file_index: Some(0),
            },
            None,
            t,
        );
        let party = hub.watch_parties().pop().unwrap();
        hub.join_party(
            2,
            &kino_core::WatchPartyJoin {
                target: party.target.clone(),
                client_id: "android".into(),
                device: "Приложение, Android".into(),
                native: true,
            },
            t + 100,
        )
        .unwrap();
        let (tx_a, _rx_a) = mpsc::channel(WS_OUTBOUND_CAPACITY);
        let c_a = SyncTicketClaims {
            uid: 2,
            party_host: Some(1),
            kind: MediaKind::Movie,
            tmdb_id: 603,
            cid: "android".into(),
            exp: i64::MAX,
        };
        let (_, conn_a, _) = hub.attach_ws(&c_a, tx_a, t + 100).unwrap();

        // Only Android requires prepared video after an error.
        let _ = hub.handle_ws_msg(
            key,
            "android",
            conn_a,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(25),
                buffered_sec: Some(0.0),
                transcoded: Some(true),
                reason: Some("native_open_error".into()),
            },
            None,
            t + 200,
        );
        // Windows stays on its direct stream.
        let _ = hub.handle_ws_msg(
            key,
            "win",
            conn_w,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(5),
                buffered_sec: Some(10.0),
                transcoded: Some(false),
                reason: None,
            },
            None,
            t + 300,
        );
        {
            let rooms = hub.rooms.lock().unwrap();
            let room = rooms.get(&key).unwrap().lock().unwrap();
            assert!(room.requires_shared_transcode());
            assert!(!room.members.iter().find(|m| m.client_id == "win").unwrap().transcoded);
        }

        // Android recovers independently.
        let _ = hub.handle_ws_msg(
            key,
            "android",
            conn_a,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(20),
                buffered_sec: Some(10.0),
                transcoded: Some(false),
                reason: None,
            },
            None,
            t + 400,
        );
        {
            let rooms = hub.rooms.lock().unwrap();
            let room = rooms.get(&key).unwrap().lock().unwrap();
            assert!(!room.requires_shared_transcode());
            assert!(!room.members.iter().any(|m| m.transcoded));
        }

        // The browser joins and leaves without interrupting either native player.
        hub.join_party(
            3,
            &kino_core::WatchPartyJoin {
                target: party.target,
                client_id: "browser".into(),
                device: "Браузер".into(),
                native: false,
            },
            t + 500,
        )
        .unwrap();
        let _ = hub.handle_ws_msg(
            key,
            "win",
            conn_w,
            SyncClientMsg::Telemetry {
                cache: None,
                rtt_ms: Some(5),
                buffered_sec: Some(10.0),
                transcoded: Some(false),
                reason: None,
            },
            None,
            t + 600,
        );
        let _ = hub.remove_member(key, "browser", None, t + 700);
        let rooms = hub.rooms.lock().unwrap();
        let room = rooms.get(&key).unwrap().lock().unwrap();
        assert!(!room.requires_shared_transcode());
        assert!(!room.members.iter().any(|m| m.transcoded));
    }
}
