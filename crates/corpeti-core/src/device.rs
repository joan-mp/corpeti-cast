use serde::{Deserialize, Serialize};
use std::fmt;
use std::net::IpAddr;

/// Casting protocol family — designed cleanly so AirPlay / Chromecast can plug in later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CastProtocol {
    /// Classic Miracast over Wi-Fi Direct (P2P + WFD IE + RTSP).
    MiracastP2p,
    /// Miracast over Infrastructure (MS-MICE over existing LAN/Wi-Fi — zero Wi-Fi disruption!).
    MiracastMice,
    /// Direct IP WFD RTSP Sink (for local test harness, Raspberry Pi, or manual IP entry).
    DirectWfd,
    /// Reserved for future AirPlay 2 backend.
    AirPlay,
    /// Reserved for future Chromecast backend.
    Chromecast,
}

impl fmt::Display for CastProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MiracastP2p => write!(f, "Miracast P2P"),
            Self::MiracastMice => write!(f, "Miracast LAN (MICE)"),
            Self::DirectWfd => write!(f, "Direct WFD IP"),
            Self::AirPlay => write!(f, "AirPlay"),
            Self::Chromecast => write!(f, "Chromecast"),
        }
    }
}

/// Capabilities advertised by a discovered cast receiver.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DeviceCapabilities {
    pub supports_1080p60: bool,
    pub supports_1440p60: bool,
    pub supports_lpcm: bool,
    pub supports_aac: bool,
    pub supports_uibc: bool,
    pub supports_wfd_r2: bool,
    pub max_throughput_mbps: u16,
    pub session_available: bool,
}

/// A discovered receiver (TV, dongle, projector, or local sink).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CastDevice {
    /// Stable unique identifier (e.g., `p2p:aa:bb:cc:dd:ee:ff`, `mice:192.168.1.42:7250`, `direct:127.0.0.1:7236`).
    pub id: String,
    pub name: String,
    pub protocol: CastProtocol,
    /// Peer IP address if already known (MICE / DirectWfd / post-P2P).
    pub ip: Option<IpAddr>,
    /// Control port (7236 for WFD RTSP, 7250 for MS-MICE).
    pub port: u16,
    /// Wi-Fi Direct MAC address (for P2P peers).
    pub mac_address: Option<String>,
    /// D-Bus object path (for NetworkManager WifiP2PPeer).
    pub dbus_path: Option<String>,
    /// Signal strength 0..=100 (for Wi-Fi P2P peers).
    pub signal_strength: Option<u8>,
    pub capabilities: DeviceCapabilities,
    pub last_seen_unix_ms: i64,
}

impl CastDevice {
    pub fn direct_ip(name: impl Into<String>, ip: IpAddr, port: u16) -> Self {
        Self {
            id: format!("direct:{}:{}", ip, port),
            name: name.into(),
            protocol: CastProtocol::DirectWfd,
            ip: Some(ip),
            port,
            mac_address: None,
            dbus_path: None,
            signal_strength: None,
            capabilities: DeviceCapabilities {
                supports_1080p60: true,
                supports_1440p60: false,
                supports_lpcm: true,
                supports_aac: true,
                supports_uibc: false,
                supports_wfd_r2: true,
                max_throughput_mbps: 300,
                session_available: true,
            },
            last_seen_unix_ms: chrono::Utc::now().timestamp_millis(),
        }
    }

    pub fn chromecast(name: impl Into<String>, ip: IpAddr, port: u16) -> Self {
        Self {
            id: format!("chromecast:{}:{}", ip, port),
            name: name.into(),
            protocol: CastProtocol::Chromecast,
            ip: Some(ip),
            port,
            mac_address: None,
            dbus_path: None,
            signal_strength: None,
            capabilities: DeviceCapabilities {
                supports_1080p60: true,
                supports_1440p60: false,
                supports_lpcm: false,
                supports_aac: true,
                supports_uibc: false,
                supports_wfd_r2: false,
                max_throughput_mbps: 150,
                session_available: true,
            },
            last_seen_unix_ms: chrono::Utc::now().timestamp_millis(),
        }
    }
}

/// Connection lifecycle state of an active cast session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SessionState {
    #[default]
    Idle,
    Discovering,
    ConnectingTransport {
        device_name: String,
        detail: String,
    },
    NegotiatingRtsp {
        device_name: String,
    },
    Streaming {
        device_id: String,
        device_name: String,
        protocol: CastProtocol,
        negotiated_resolution: String,
        negotiated_audio: String,
        encoder_name: String,
        zero_copy_dmabuf: bool,
    },
    Paused {
        device_id: String,
        device_name: String,
    },
    Error {
        message: String,
    },
}
