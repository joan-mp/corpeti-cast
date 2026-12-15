use serde::{Deserialize, Serialize};
use std::fmt;

/// Physical placement of the virtual monitor relative to the primary display.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MonitorPosition {
    #[default]
    Right,
    Left,
    Above,
    Below,
}

impl fmt::Display for MonitorPosition {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Right => write!(f, "Right"),
            Self::Left => write!(f, "Left"),
            Self::Above => write!(f, "Above"),
            Self::Below => write!(f, "Below"),
        }
    }
}

/// How the cast display behaves relative to the desktop monitors.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DisplayMode {
    /// Creates a real virtual monitor visible in System Display Settings.
    Extend {
        position: MonitorPosition,
        width: u32,
        height: u32,
        refresh_hz: u32,
        /// Fractional or integer HiDPI scale (e.g., 1.0, 1.25, 1.5, 2.0).
        scale: f64,
    },
    /// Mirrors an existing monitor (or primary monitor when `connector` is None).
    Mirror {
        connector: Option<String>,
    },
    /// Chromecast-style private single-window cast (streams ONLY the chosen window,
    /// hiding your desktop, notifications, and speaker notes from the TV!).
    PresentWindow {
        /// Optional compositor window ID (e.g. GNOME Mutter `Meta.Window.get_id()`).
        /// When set, Mutter `RecordWindow` captures that window directly without
        /// opening the XDG Desktop Portal picker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        window_id: Option<u64>,
    },
}

impl Default for DisplayMode {
    fn default() -> Self {
        Self::Extend {
            position: MonitorPosition::Right,
            width: 1920,
            height: 1080,
            refresh_hz: 60,
            scale: 1.0,
        }
    }
}

/// How system audio is routed during casting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioRoutingMode {
    /// Creates a PipeWire virtual sink for the TV AND sets it as default sink
    /// (restoring the previous default sink cleanly on disconnect or switch).
    #[default]
    RouteToTv,
    /// Keeps audio playing strictly on local speakers/headphones; TV receives silence/no audio.
    KeepLocal,
    /// Creates the PipeWire virtual sink for the TV so individual apps can be moved to it
    /// in GNOME Sound Settings / pavucontrol, while keeping the normal default sink untouched.
    AppOnlyVirtualSink,
}

impl fmt::Display for AudioRoutingMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RouteToTv => write!(f, "TV Audio (Default)"),
            Self::KeepLocal => write!(f, "Local Speakers"),
            Self::AppOnlyVirtualSink => write!(f, "App-Only TV Sink"),
        }
    }
}

/// Audio codec selection for screen casting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    /// 48kHz 16-bit stereo LPCM — MANDATORY in WFD spec, 0 ms codec latency, uncompressed quality!
    #[default]
    Lpcm48k,
    /// 48kHz stereo AAC-LC (192 kbps) — lower bandwidth when Wi-Fi is heavily congested.
    AacLc48k,
    /// 48kHz stereo Opus (128 kbps) — native low-latency audio codec for Chromecast Cast Streaming.
    Opus48k,
}

impl fmt::Display for AudioCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Lpcm48k => write!(f, "LPCM 48kHz (0ms latency)"),
            Self::AacLc48k => write!(f, "AAC-LC 48kHz"),
            Self::Opus48k => write!(f, "Opus 48kHz (Chromecast)"),
        }
    }
}

/// Tuned video encoding quality & latency profiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityPreset {
    /// 1080p60 @ 18 Mbps CBR, ultra-tight CPB, ref=1, b=0 — feels like a wired secondary monitor.
    #[default]
    UltraLowLatency,
    /// 1080p60 @ 24 Mbps CBR with aggressive macroblock rate control for razor-sharp code/text.
    CrispDesktopText,
    /// 1440p60 @ 28 Mbps (for TVs / WFD-R2 sinks supporting 2560x1440 or 4K scaling).
    Pro1440p60,
    /// 720p60 @ 10 Mbps for older TVs or weak 2.4GHz Wi-Fi links.
    Compat720p60,
}

impl QualityPreset {
    pub fn resolution_and_fps(self) -> (u32, u32, u32) {
        match self {
            Self::UltraLowLatency => (1920, 1080, 60),
            Self::CrispDesktopText => (1920, 1080, 60),
            Self::Pro1440p60 => (2560, 1440, 60),
            Self::Compat720p60 => (1280, 720, 60),
        }
    }

    pub fn bitrate_kbps(self) -> u32 {
        match self {
            Self::UltraLowLatency => 18_000,
            Self::CrispDesktopText => 24_000,
            Self::Pro1440p60 => 28_000,
            Self::Compat720p60 => 10_000,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::UltraLowLatency => "Ultra-Low Latency (1080p60 · 18 Mbps)",
            Self::CrispDesktopText => "Crisp Desktop Text (1080p60 · 24 Mbps)",
            Self::Pro1440p60 => "Pro Hi-Res (1440p60 · 28 Mbps)",
            Self::Compat720p60 => "High Compatibility (720p60 · 10 Mbps)",
        }
    }
}

/// Video codec selection (H.264 High Profile for universal Miracast R1/R2; H.265/HEVC for WFD-R2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// H.264 / AVC High Profile Level 4.2 — universal Miracast TV compatibility.
    #[default]
    H264,
    /// H.265 / HEVC Main Profile (WFD-R2) — ~40% sharper desktop text & 1440p60/4K efficiency.
    Hevc,
}

impl fmt::Display for VideoCodec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::H264 => write!(f, "H.264 High Profile"),
            Self::Hevc => write!(f, "H.265 / HEVC (WFD-R2)"),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Complete encoding parameters for the hardware pipeline.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VideoEncodeConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Target bitrate in kbps.
    pub bitrate_kbps: u32,
    /// Maximum bitrate for adaptive bitrate ceiling (kbps).
    pub max_bitrate_kbps: u32,
    /// Minimum bitrate floor for congestion backoff (kbps).
    pub min_bitrate_kbps: u32,
    /// Coded Picture Buffer size in kbits (tight = lower TV decoder buffering!).
    pub cpb_size_kbits: u32,
    /// Keyframe interval in frames (60 = 1s at 60fps).
    pub gop_frames: u32,
    /// Enable adaptive bitrate control on packet congestion / M13 spikes.
    pub adaptive_bitrate: bool,
    /// Maximum I-frame pacing window in microseconds (smooths Wi-Fi bursts).
    pub iframe_pacing_us: u64,
    /// Maximum P-frame pacing window in microseconds.
    pub pframe_pacing_us: u64,
    /// Enable DSCP AF41 / WMM Video QoS marking on UDP socket.
    pub enable_qos_dscp: bool,
    /// Optional forced encoder override (e.g., "vah264enc", "x264enc", "openh264enc").
    pub encoder_override: Option<String>,
    /// Keep source aspect ratio with black letterbox/pillarbox bars instead of stretching (default: true).
    #[serde(default = "default_true")]
    pub preserve_aspect_ratio: bool,
    /// Refresh rate requested for the Extend virtual monitor (0 = `fps`). The daemon sets it
    /// to the primary panel's rate: on a 60 Hz virtual monitor every app redraw and compositor
    /// paint waits up to 16.7 ms, which cost ~35 ms glass-to-glass on an LG TV against 180 Hz.
    #[serde(default)]
    pub virtual_capture_hz: u32,
}

impl VideoEncodeConfig {
    pub fn from_preset(preset: QualityPreset) -> Self {
        let (width, height, fps) = preset.resolution_and_fps();
        let bitrate_kbps = preset.bitrate_kbps();
        // CPB of ~80ms keeps hardware TV decoders from accumulating multi-frame jitter buffers
        // while still allowing crisp I-frames.
        let cpb_size_kbits = (bitrate_kbps / 12).max(1200);
        Self {
            codec: VideoCodec::H264,
            width,
            height,
            fps,
            bitrate_kbps,
            max_bitrate_kbps: (bitrate_kbps as f32 * 1.35) as u32,
            min_bitrate_kbps: (bitrate_kbps / 4).max(3_000),
            cpb_size_kbits,
            gop_frames: fps * 2, // 2s GOP + instant M13 on-demand IDR!
            adaptive_bitrate: true,
            iframe_pacing_us: 3_500, // Spread I-frame packets over 3.5 ms
            pframe_pacing_us: 800,   // Spread P-frame packets over 0.8 ms
            enable_qos_dscp: true,
            encoder_override: None,
            preserve_aspect_ratio: true,
            virtual_capture_hz: 0,
        }
    }
}

impl Default for VideoEncodeConfig {
    fn default() -> Self {
        Self::from_preset(QualityPreset::UltraLowLatency)
    }
}

/// Latency mode requested from sinks that implement MS-WFDPE §2.4.1.1
/// (`microsoft_latency_management_capability`). Windows-compatible MS-MICE
/// receivers use it to size their jitter buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SinkLatencyMode {
    /// Sink SHOULD keep last-packet-to-render latency under 50 ms.
    #[default]
    Low,
    /// Sink SHOULD stay under 100 ms.
    Normal,
    /// Sink MAY buffer for smoothness, up to 500 ms.
    High,
    /// Neither query nor set the parameter.
    Off,
}

impl SinkLatencyMode {
    /// Value for the SET_PARAMETER body, or `None` when disabled.
    pub fn wfd_value(self) -> Option<&'static str> {
        match self {
            Self::Low => Some("low"),
            Self::Normal => Some("normal"),
            Self::High => Some("high"),
            Self::Off => None,
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "normal" => Some(Self::Normal),
            "high" => Some(Self::High),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

/// How far presentation time (PTS) leads the PCR, in milliseconds. A TS sink
/// presents each frame when its recovered clock reaches PTS, so this is added
/// to glass-to-glass latency on sinks that honour timestamps.
/// With 2 ms max IDR pacing, 5 ms LPCM audio chunks, and SPS DPB=1, 20 ms
/// cuts 60 ms off the old 80 ms buffer while staying glitch-free on 5/6 GHz Wi-Fi.
pub const DEFAULT_PLAYOUT_DELAY_MS: u32 = 20;
/// The pacer spends at most 3.5 ms sending an IDR after its PCR stamp, and the
/// sender keeps every PTS at least 5 ms ahead of PCR; 6 ms leaves 1 ms for jitter.
/// Below ~10 ms only helps on sinks that present exactly at PTS (test with the TV).
pub const MIN_PLAYOUT_DELAY_MS: u32 = 6;
pub const MAX_PLAYOUT_DELAY_MS: u32 = 500;

fn default_playout_delay_ms() -> u32 {
    DEFAULT_PLAYOUT_DELAY_MS
}

/// Complete session configuration passed when starting a cast.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastSessionConfig {
    pub display_mode: DisplayMode,
    pub audio_mode: AudioRoutingMode,
    pub audio_codec: AudioCodec,
    pub video: VideoEncodeConfig,
    /// Prefer 5 GHz band when forming a Wi-Fi Direct group.
    pub prefer_5ghz_p2p: bool,
    /// Optional WPS PIN (None = Push Button Configuration / PBC).
    pub wps_pin: Option<String>,
    /// Use synthetic test video/audio source instead of live desktop capture (for testing/bench).
    pub synthetic_source: bool,
    /// PTS lead over PCR (ms), clamped to MIN/MAX_PLAYOUT_DELAY_MS (6–500).
    #[serde(default = "default_playout_delay_ms")]
    pub playout_delay_ms: u32,
    /// MS-WFDPE sink latency mode requested after M4.
    #[serde(default)]
    pub sink_latency_mode: SinkLatencyMode,
}

impl CastSessionConfig {
    /// Effective PTS lead in 90 kHz ticks.
    pub fn playout_offset_90k(&self) -> u64 {
        let ms = self
            .playout_delay_ms
            .clamp(MIN_PLAYOUT_DELAY_MS, MAX_PLAYOUT_DELAY_MS);
        ms as u64 * 90
    }
}

impl Default for CastSessionConfig {
    fn default() -> Self {
        Self {
            display_mode: DisplayMode::default(),
            audio_mode: AudioRoutingMode::RouteToTv,
            audio_codec: AudioCodec::Lpcm48k,
            video: VideoEncodeConfig::default(),
            prefer_5ghz_p2p: true,
            wps_pin: None,
            synthetic_source: false,
            playout_delay_ms: DEFAULT_PLAYOUT_DELAY_MS,
            sink_latency_mode: SinkLatencyMode::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn older_clients_get_latency_defaults() {
        // A GUI built before these fields existed must still start a cast.
        let mut v = serde_json::to_value(CastSessionConfig::default()).unwrap();
        let obj = v.as_object_mut().unwrap();
        obj.remove("playout_delay_ms");
        obj.remove("sink_latency_mode");
        let cfg: CastSessionConfig = serde_json::from_value(v).unwrap();
        assert_eq!(cfg.playout_delay_ms, DEFAULT_PLAYOUT_DELAY_MS);
        assert_eq!(cfg.sink_latency_mode, SinkLatencyMode::Low);
    }

    #[test]
    fn playout_offset_is_clamped_above_worst_case_idr_pacing() {
        // rtp.rs bounds an IDR burst to 2 ms after its PCR stamp.
        const MAX_IDR_PACING_90K: u64 = 2 * 90;
        let mut cfg = CastSessionConfig::default();
        for ms in [0, 5, 8, 10, 15, 20, 30, 80, 10_000] {
            cfg.playout_delay_ms = ms;
            let off = cfg.playout_offset_90k();
            assert!(off > MAX_IDR_PACING_90K, "{ms} ms -> {off} ticks");
            assert!(off <= MAX_PLAYOUT_DELAY_MS as u64 * 90);
        }
        cfg.playout_delay_ms = 20;
        assert_eq!(cfg.playout_offset_90k(), 1_800);
    }

    #[test]
    fn sink_latency_mode_parses_cli_values() {
        assert_eq!(SinkLatencyMode::parse("LOW"), Some(SinkLatencyMode::Low));
        assert_eq!(SinkLatencyMode::parse("off"), Some(SinkLatencyMode::Off));
        assert_eq!(SinkLatencyMode::parse("fast"), None);
        assert_eq!(SinkLatencyMode::Off.wfd_value(), None);
    }

    #[test]
    fn present_window_json_is_backward_compatible() {
        let legacy: DisplayMode = serde_json::from_str(r#"{"type":"present_window"}"#).unwrap();
        assert_eq!(legacy, DisplayMode::PresentWindow { window_id: None });
        assert_eq!(
            serde_json::to_string(&legacy).unwrap(),
            r#"{"type":"present_window"}"#
        );

        let with_id: DisplayMode =
            serde_json::from_str(r#"{"type":"present_window","window_id":12345}"#).unwrap();
        assert_eq!(
            with_id,
            DisplayMode::PresentWindow {
                window_id: Some(12345)
            }
        );
    }
}
