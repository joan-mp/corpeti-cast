//! Chromecast (`_googlecast._tcp.local`) mDNS Discovery Provider for screen casting.
//!
//! Delegates to `corpeti-chromecast` (via `corpeti-core::chromecast`) and exposes
//! video-capable Chromecast, Google TV, and Android TV receivers alongside Miracast P2P & MS-MICE.

use anyhow::Result;
use corpeti_core::chromecast;
use corpeti_core::{BoxFuture, CastDevice, CastProtocol, DeviceCapabilities, DiscoveryProvider};
use std::time::Duration;

pub const DEFAULT_CHROMECAST_PORT: u16 = chromecast::DEFAULT_CHROMECAST_PORT;

pub struct ChromecastDiscovery;

impl ChromecastDiscovery {
    pub async fn scan_mdns(duration: Duration) -> Result<Vec<CastDevice>> {
        let found = chromecast::discover(duration).await?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        Ok(found
            .into_iter()
            .filter(|d| d.supports_video)
            .map(|d| CastDevice {
                id: d.id,
                name: d.name,
                protocol: CastProtocol::Chromecast,
                ip: Some(d.ip),
                port: d.port,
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
                last_seen_unix_ms: now_ms,
            })
            .collect())
    }
}

impl DiscoveryProvider for ChromecastDiscovery {
    fn protocol(&self) -> CastProtocol {
        CastProtocol::Chromecast
    }

    fn name(&self) -> &'static str {
        "Chromecast / Google TV (mDNS _googlecast._tcp)"
    }

    fn scan(&self, duration_secs: u64) -> BoxFuture<'_, Result<Vec<CastDevice>>> {
        Box::pin(async move { Self::scan_mdns(Duration::from_secs(duration_secs.max(1))).await })
    }
}
