use crate::{AudioRoutingMode, CastDevice, CastSessionConfig, DisplayMode, SessionState, TelemetrySnapshot};
use corpeti_dlna::{BoostableStream, MediaStatus, Renderer};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Returns the default Unix domain socket path for `corpeti-castd`.
pub fn default_ipc_socket_path() -> PathBuf {
    if let Ok(runtime_dir) = std::env::var("XDG_RUNTIME_DIR") {
        PathBuf::from(runtime_dir).join("corpeti-castd.sock")
    } else {
        PathBuf::from("/tmp/corpeti-castd.sock")
    }
}

/// Request sent from CLI / GUI to `corpeti-castd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum DaemonRequest {
    Ping,
    ListDevices,
    StartScan { duration_secs: u64 },
    Connect {
        device: CastDevice,
        config: CastSessionConfig,
    },
    Disconnect,
    GetStatus,
    SetAudioMode { mode: AudioRoutingMode },
    SetDisplayMode { mode: DisplayMode },
    SetBitrate { bitrate_kbps: u32 },
    ForceIdr,
    /// Chromecast-style presentation launcher: opens a Google Slides / YouTube / web URL
    /// fullscreen onto the active virtual TV monitor (+ optional Speaker Notes on laptop!).
    PresentUrl {
        url: String,
        open_speaker_notes: bool,
    },
    /// Privacy curtain: immediately blanks TV screen without disconnecting.
    SetBlankScreen { enabled: bool },
    /// Hold slide: freezes the current TV image while you freely work/edit on your laptop.
    SetFreezeFrame { enabled: bool },
    ListMonitors,
    Diagnostics,
    /// Searches the LAN for DLNA media renderers (TVs, speakers) for `duration_secs`.
    ListRenderers { duration_secs: u64 },
    /// Plays a local media file on a renderer; the TV fetches it from the daemon.
    /// `renderer` is a renderer id, IP or part of its name (None = the only one found).
    PlayMedia {
        path: String,
        renderer: Option<String>,
        /// External subtitle file: None = the first one found next to the video,
        /// Some("") = none, Some(path) = that file.
        #[serde(default)]
        subtitle: Option<String>,
        /// Make a fixed copy with ffmpeg first (audio track, audio format, subtitles inside).
        #[serde(default)]
        prepare: Option<MediaPrepare>,
        /// Where to start, in seconds.
        #[serde(default)]
        start_at: Option<u64>,
        /// Start where the TV is now (when restarting the same file with other options).
        #[serde(default)]
        resume: bool,
    },
    /// Lists a file's audio/subtitle tracks and the subtitle files next to it.
    ProbeMedia { path: String },
    MediaControl { action: MediaAction },
    GetMediaStatus,
    /// Inspects an active Chromecast HLS stream (e.g. from 3Cat/RTVE/live TV apps) and locks it
    /// to its highest-resolution variant (typically 1080p) via the daemon's same-origin proxy.
    BoostCast {
        #[serde(default)]
        renderer: Option<String>,
    },
    /// The Chromecasts another app is casting a boostable stream to (not boosted yet).
    ListBoostable,
}

/// One audio or subtitle track inside a media file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaTrack {
    /// "audio" or "subtitle".
    pub kind: String,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub channels: Option<u32>,
    pub default: bool,
}

/// How to fix a video for a TV before sending it: ffmpeg copies the video untouched
/// into a temporary file with these changes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaPrepare {
    /// Audio track to play (0-based among the audio tracks): it goes first and is the
    /// default, since many TVs ignore the default flag and play the first one.
    #[serde(default)]
    pub audio_track: Option<usize>,
    /// Convert that track to AAC, for TVs that cannot decode its format (DTS, TrueHD...).
    #[serde(default)]
    pub convert_audio: bool,
    /// Put the external subtitle file inside the video, for TVs that ignore subtitle files.
    #[serde(default)]
    pub embed_subtitles: bool,
}

impl MediaPrepare {
    pub fn is_needed(&self) -> bool {
        self.audio_track.is_some() || self.convert_audio || self.embed_subtitles
    }
}

/// What a media file contains, for choosing subtitles before playing it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaProbe {
    /// Subtitle files next to the video, best match first.
    pub external_subtitles: Vec<String>,
    /// Tracks inside the file (empty when ffprobe is not installed).
    pub tracks: Vec<MediaTrack>,
    pub duration_secs: Option<u64>,
}

/// Control of the media playing on a renderer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum MediaAction {
    Pause,
    Resume,
    Stop,
    Seek { secs: u64 },
    Volume { level: u8 },
}

/// Physical or virtual monitor info returned by `ListMonitors`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub connector: String,
    pub vendor: String,
    pub product: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: f64,
    pub x: i32,
    pub y: i32,
    pub scale: f64,
    pub is_primary: bool,
    pub is_virtual: bool,
}

/// Hardware / environment capability report.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SystemDiagnostics {
    pub os_pretty: String,
    pub session_type: String,
    pub desktop_env: String,
    pub gpu_encoders_available: Vec<String>,
    pub preferred_encoder: String,
    pub zero_copy_dmabuf_supported: bool,
    pub mutter_screencast_available: bool,
    pub mutter_display_config_available: bool,
    pub xdg_portal_available: bool,
    pub pipewire_available: bool,
    pub nm_wifi_p2p_available: bool,
    pub wifi_p2p_interface: Option<String>,
    pub libgstreamer_loaded: bool,
    #[serde(default)]
    pub firewall_rtsp_status: String,
    /// Inbound reachability of the DLNA media file server port.
    #[serde(default)]
    pub firewall_media_status: String,
}

/// Response returned by `corpeti-castd`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum DaemonResponse {
    Ok {
        message: String,
    },
    Pong {
        version: String,
    },
    Devices {
        devices: Vec<CastDevice>,
    },
    Status {
        state: SessionState,
        config: Option<CastSessionConfig>,
        telemetry: Option<TelemetrySnapshot>,
    },
    Monitors {
        monitors: Vec<MonitorInfo>,
    },
    Diagnostics {
        diag: SystemDiagnostics,
    },
    Renderers {
        renderers: Vec<Renderer>,
    },
    MediaStatus {
        media: MediaStatus,
    },
    MediaProbe {
        probe: MediaProbe,
    },
    Boostable {
        streams: Vec<BoostableStream>,
    },
    Error {
        message: String,
    },
}
