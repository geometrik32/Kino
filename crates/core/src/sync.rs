//! Real-time playback synchronization types shared between server and clients.

use serde::{Deserialize, Serialize};

use crate::{MediaKind, ReleaseChoiceUpdate, TitleSummary};

/// Identifies one live room, even when the same viewer starts the same title again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchPartyTarget {
    pub host_id: i64,
    pub kind: MediaKind,
    pub tmdb_id: i64,
    pub room_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WatchParty {
    pub target: WatchPartyTarget,
    pub host_name: String,
    pub season: i32,
    pub episode: i32,
    #[serde(default)]
    pub position_sec: f64,
    #[serde(default)]
    pub duration_sec: Option<f64>,
    pub title: Option<TitleSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchPartyJoin {
    pub target: WatchPartyTarget,
    pub client_id: String,
    pub device: String,
    /// True when the joining device plays containers natively (desktop/Android app) rather than via browser `<video>`.
    #[serde(default)]
    pub native: bool,
}

/// One connected device inside a synchronized playback room.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncMemberInfo {
    pub client_id: String,
    pub device: String,
    pub ready: bool,
    pub buffering: bool,
    /// Whether this device belongs to the account receiving the snapshot.
    #[serde(default = "same_account_by_default")]
    pub same_account: bool,
    /// Whether this device supports native direct container playback.
    #[serde(default)]
    pub native: bool,
    /// Smoothed round-trip network latency in milliseconds, when measured.
    #[serde(default)]
    pub rtt_ms: Option<u32>,
    /// Seconds of forward media buffered locally on this device, when reported.
    #[serde(default)]
    pub buffered_sec: Option<f32>,
    /// True while the app/tab on this device is minimized/backgrounded.
    #[serde(default)]
    pub backgrounded: bool,
    /// True when this member is currently pacing the room as the weakest link.
    #[serde(default)]
    pub weakest_link: bool,
}

fn same_account_by_default() -> bool {
    true
}

/// Body of `POST /api/sync/join`: register (or join) the live playback room for a title.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncJoinRequest {
    pub client_id: String,
    pub device: String,
    pub kind: MediaKind,
    pub tmdb_id: i64,
    /// 0 for films.
    #[serde(default)]
    pub season: i32,
    /// 0 for films.
    #[serde(default)]
    pub episode: i32,
    pub release: ReleaseChoiceUpdate,
    /// True when the user explicitly picked a specific episode instead of Resume.
    #[serde(default)]
    pub explicit_episode: bool,
    /// True when the user explicitly picked a release in `ReleasePicker`.
    #[serde(default)]
    pub explicit_release: bool,
    /// Position used only when creating a fresh room on reconnect after a brief drop.
    #[serde(default)]
    pub reconnect_pos: Option<f64>,
    /// Client's local paused state when reconnecting after a disconnect so pause survives room recreation.
    #[serde(default)]
    pub paused: Option<bool>,
    /// True when the client is a native app (`mpv`/`ExoPlayer`) rather than a web browser.
    #[serde(default)]
    pub native: bool,
}

/// Answer of `POST /api/sync/join`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncJoinResponse {
    /// Short-lived HMAC ticket passed to `GET /api/sync/ws?ticket=...`.
    pub ticket: String,
    pub state: SyncState,
    pub joined_existing: bool,
}

/// Body of `POST /api/sync/leave`: clean disconnect + final progress flush.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncLeaveRequest {
    pub client_id: String,
    pub kind: MediaKind,
    pub tmdb_id: i64,
    pub position_sec: f64,
    pub duration_sec: Option<f64>,
    #[serde(default)]
    pub finished: bool,
}

/// What triggered the latest [`SyncState`] revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncEventKind {
    Snapshot,
    Play,
    Pause,
    Seek,
    Rate,
    Episode,
    Release,
    Audio,
    Sound,
    Buffering,
    Resumed,
    Members,
    Heartbeat,
}

/// Authoritative room state broadcast by the server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SyncState {
    pub revision: u64,
    pub kind: MediaKind,
    pub tmdb_id: i64,
    pub season: i32,
    pub episode: i32,
    pub release: ReleaseChoiceUpdate,
    /// Playback position in seconds at `server_now_ms`.
    pub position_sec: f64,
    /// Total duration in seconds when known.
    pub duration_sec: Option<f64>,
    /// True when intentionally paused by the user.
    pub paused: bool,
    /// True when temporarily held waiting for one or more members to buffer/seek.
    pub waiting: bool,
    /// Human-readable device names currently holding the barrier.
    #[serde(default)]
    pub waiting_for: Vec<String>,
    /// Playback speed (1.0 is normal).
    pub rate: f32,
    /// Label of the selected audio track, when known.
    #[serde(default)]
    pub audio_track: Option<String>,
    /// `client_id` of the member currently outputting playback sound.
    #[serde(default)]
    pub sound_client_id: Option<String>,
    /// Server unix epoch milliseconds when `position_sec` was computed.
    pub server_now_ms: i64,
    /// Client that originated this update (`None` for server barrier/disconnect events).
    #[serde(default)]
    pub updated_by: Option<String>,
    pub event: SyncEventKind,
    pub members: Vec<SyncMemberInfo>,
    /// True when a multi-viewer room includes a browser/transcoding viewer, requiring all members to share one transcoded stream.
    #[serde(default)]
    pub force_transcode: bool,
    /// Room identifier passed to shared transcoded stream URLs when `force_transcode` is active.
    #[serde(default)]
    pub shared_room_id: Option<String>,
    /// Coordinated server timestamp (ms) at which playback starts/resumes so nearer peers wait out the weakest link's delivery delay.
    #[serde(default)]
    pub start_at_server_ms: Option<i64>,
    /// `client_id` currently selected as the room's weakest link.
    #[serde(default)]
    pub weakest_client_id: Option<String>,
    /// True on pause events so slightly lagging peers play smoothly up to `position_sec` while ahead peers roll back to `position_sec`.
    #[serde(default)]
    pub pause_catchup: bool,
}

/// Messages sent from a player client to the server over WebSocket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncClientMsg {
    /// Client loaded/seeked to `position_sec` and is ready to play.
    Ready {
        position_sec: f64,
        #[serde(default)]
        duration_sec: Option<f64>,
        #[serde(default)]
        file_index: Option<i32>,
    },
    /// Client is buffering mid-playback (debounced).
    Buffering {
        position_sec: f64,
    },
    Play {
        position_sec: f64,
        /// Optional diagnostic trigger source (e.g. "toggle", "media_event", "disk_switch").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Pause {
        position_sec: f64,
    },
    Seek {
        position_sec: f64,
    },
    Rate {
        rate: f32,
        position_sec: f64,
    },
    Episode {
        season: i32,
        episode: i32,
        #[serde(default)]
        release: Option<ReleaseChoiceUpdate>,
    },
    Release {
        release: ReleaseChoiceUpdate,
    },
    Audio {
        audio_track: Option<String>,
        position_sec: f64,
    },
    /// Assigns playback sound output to `client_id` (all other devices stay muted).
    Sound {
        client_id: String,
    },
    /// Periodic heartbeat & drift report while playing.
    Report {
        position_sec: f64,
        #[serde(default)]
        duration_sec: Option<f64>,
        paused: bool,
        rate: f32,
    },
    /// Clock offset / RTT calibration ping.
    Ping {
        client_ms: i64,
    },
    /// Live network RTT, local forward buffer, and transcode mode telemetry for weakest-link pacing.
    Telemetry {
        #[serde(default)]
        rtt_ms: Option<u32>,
        #[serde(default)]
        buffered_sec: Option<f32>,
        #[serde(default)]
        cache: Option<(Option<f32>, Option<i64>)>,
        #[serde(default)]
        transcoded: Option<bool>,
        /// Optional diagnostic reason when a native client falls back to server transcoding.
        #[serde(default)]
        reason: Option<String>,
    },
    /// App/tab minimized to background or restored to foreground.
    Background {
        backgrounded: bool,
        position_sec: f64,
    },
    /// Clean exit before closing the socket.
    Leave {
        position_sec: f64,
        #[serde(default)]
        duration_sec: Option<f64>,
        #[serde(default)]
        finished: bool,
    },
}

/// Messages sent from the server to a player client over WebSocket.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SyncServerMsg {
    State(Box<SyncState>),
    Pong {
        #[serde(default)]
        lag_sec: Option<u32>,
        client_ms: i64,
        server_ms: i64,
    },
    Error {
        message: String,
    },
    /// Room was closed automatically by the server (e.g. paused for more than 30 minutes).
    RoomClosed {
        reason: String,
    },
    /// A requested download finished on server disk while a matching player is open.
    PreloadReady {
        kind: MediaKind,
        tmdb_id: i64,
        season: i32,
        #[serde(default)]
        episode: i32,
        infohash: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        quality: Option<String>,
        #[serde(default)]
        voice: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaybackDiagnostics {
    pub title: String,
    pub user_id: i64,
    pub device: String,
    pub rtt_ms: Option<u32>,
    pub ahead: Option<f32>,
    pub behind: Option<f32>,
    pub bytes: Option<i64>,
    pub drift: Option<f64>,
    pub status: String,
    pub transcoded: bool,
    pub stalls: u32,
}
