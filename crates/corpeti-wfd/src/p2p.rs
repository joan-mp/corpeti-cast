//! Wi-Fi Direct (P2P) Discovery, WFD Information Element (IE) Codec, and NetworkManager D-Bus Integration.
//!
//! Uses `zbus` to communicate directly with `org.freedesktop.NetworkManager` (no C bindings needed!):
//! - Finds `NM_DEVICE_TYPE_WIFI_P2P` (type 30) wireless P2P devices (e.g. MediaTek MT7925 `p2p-dev-wlp*`)
//! - Encodes WFA Wi-Fi Display Information Elements (Source + Session Available + Port 7236 + 300 Mbps)
//! - Scans for Miracast P2P Sinks, parses their WFD IEs, initiates P2P Group Formation, and resolves peer IP!

#[cfg(not(target_os = "android"))]
use anyhow::{anyhow, bail, Context, Result};
#[cfg(not(target_os = "android"))]
use corpeti_core::{BoxFuture, CastDevice, CastProtocol, DeviceCapabilities, DiscoveryProvider};
#[cfg(not(target_os = "android"))]
use std::collections::HashMap;
#[cfg(not(target_os = "android"))]
use std::net::IpAddr;
#[cfg(not(target_os = "android"))]
use std::time::Duration;
#[cfg(not(target_os = "android"))]
use tracing::{debug, info, warn};
#[cfg(not(target_os = "android"))]
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};
#[cfg(not(target_os = "android"))]
use zbus::{Connection, Proxy};

#[cfg(not(target_os = "android"))]
const NM_SERVICE: &str = "org.freedesktop.NetworkManager";
#[cfg(not(target_os = "android"))]
const NM_PATH: &str = "/org/freedesktop/NetworkManager";
#[cfg(not(target_os = "android"))]
const NM_IFACE: &str = "org.freedesktop.NetworkManager";
#[cfg(not(target_os = "android"))]
const NM_DEVICE_IFACE: &str = "org.freedesktop.NetworkManager.Device";
#[cfg(not(target_os = "android"))]
const NM_P2P_IFACE: &str = "org.freedesktop.NetworkManager.Device.WifiP2P";
#[cfg(not(target_os = "android"))]
const NM_PEER_IFACE: &str = "org.freedesktop.NetworkManager.WifiP2PPeer";
#[cfg(not(target_os = "android"))]
const NM_DEVICE_TYPE_WIFI_P2P: u32 = 30;

/// WFD Device Type encoded in bits 1..0 of the WFD Device Information field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WfdDeviceType {
    Source,
    PrimarySink,
    SecondarySink,
    DualRole,
}

/// Parsed Wi-Fi Display Information Element (WFD IE) from a P2P peer's probe response.
#[derive(Debug, Clone)]
pub struct ParsedWfdIe {
    pub device_type: WfdDeviceType,
    pub session_available: bool,
    pub wfd_r2_capable: bool,
    pub control_port: u16,
    pub max_throughput_mbps: u16,
}

/// Builds a WFA Wi-Fi Display Information Element (WFD IE) payload for a WFD Source:
/// - Subelement 0x00 (WFD Device Information, length 6):
///   - Device Info bits: Source (0b00) | Session Available (0b01 << 4) | WSD (1 << 6) = `0x0050` (or `0x0150` with Content Protection)
///   - Session Management Control Port = `rtsp_port` (default 7236)
///   - Maximum Throughput = `300` Mbps (signals high-bitrate 1080p60 capability!)
pub fn build_wfd_source_ie(rtsp_port: u16) -> Vec<u8> {
    let mut ie = Vec::with_capacity(9);
    ie.push(0x00); // Subelement ID: WFD Device Information
    ie.extend_from_slice(&6u16.to_be_bytes()); // Length = 6 bytes
    // Bits: [1:0]=00 (Source), [3:2]=00 (no coupled sink), [5:4]=01 (Session Available),
    //       [6]=1 (WSD supported), [7]=0 (PC=P2P), [8]=0 (CP not mandatory)
    let dev_info: u16 = 0x0050;
    ie.extend_from_slice(&dev_info.to_be_bytes());
    ie.extend_from_slice(&rtsp_port.to_be_bytes());
    ie.extend_from_slice(&300u16.to_be_bytes()); // 300 Mbps max throughput
    ie
}

/// Parses a raw WFD IE byte array (either raw WFD subelements or full 802.11 Vendor IE starting with `0xDD ... 50 6F 9A 0A`).
pub fn parse_wfd_ie(raw: &[u8]) -> Option<ParsedWfdIe> {
    if raw.len() < 9 {
        return None;
    }
    // Strip 802.11 Vendor Specific IE header (`0xDD <len> 0x50 0x6F 0x9A 0x0A`) if present
    let slice = if raw.len() >= 6
        && raw[0] == 0xDD
        && raw[2] == 0x50
        && raw[3] == 0x6F
        && raw[4] == 0x9A
        && raw[5] == 0x0A
    {
        &raw[6..]
    } else {
        raw
    };

    let mut pos = 0usize;
    let mut device_info: Option<(u16, u16, u16)> = None;
    let mut wfd_r2_capable = false;

    while pos + 3 <= slice.len() {
        let sub_id = slice[pos];
        let sub_len = u16::from_be_bytes([slice[pos + 1], slice[pos + 2]]) as usize;
        pos += 3;
        if pos + sub_len > slice.len() {
            break;
        }
        let body = &slice[pos..pos + sub_len];
        match sub_id {
            0x00 if body.len() >= 6 => {
                let info = u16::from_be_bytes([body[0], body[1]]);
                let port = u16::from_be_bytes([body[2], body[3]]);
                let tput = u16::from_be_bytes([body[4], body[5]]);
                device_info = Some((info, port, tput));
            }
            0x0B => {
                // WFD R2 Device Information subelement!
                wfd_r2_capable = true;
            }
            _ => {}
        }
        pos += sub_len;
    }

    let (info, control_port, max_throughput_mbps) = device_info?;
    let device_type = match info & 0x03 {
        0 => WfdDeviceType::Source,
        1 => WfdDeviceType::PrimarySink,
        2 => WfdDeviceType::SecondarySink,
        _ => WfdDeviceType::DualRole,
    };
    let session_available = ((info >> 4) & 0x03) == 0x01;

    Some(ParsedWfdIe {
        device_type,
        session_available,
        wfd_r2_capable,
        control_port: if control_port == 0 { 7236 } else { control_port },
        max_throughput_mbps,
    })
}

#[cfg(not(target_os = "android"))]
mod nm_p2p {
use super::*;

/// Checks whether NetworkManager exposes a Wi-Fi P2P device on this machine.
pub async fn detect_wifi_p2p_interface() -> Option<(String, OwnedObjectPath)> {
    let conn = Connection::system().await.ok()?;
    let nm = Proxy::new(&conn, NM_SERVICE, NM_PATH, NM_IFACE).await.ok()?;
    let devices: Vec<OwnedObjectPath> = nm.call("GetDevices", &()).await.ok()?;

    for dev_path in devices {
        let dev = Proxy::new(&conn, NM_SERVICE, dev_path.as_str(), NM_DEVICE_IFACE)
            .await
            .ok()?;
        let dev_type: u32 = dev.get_property("DeviceType").await.ok()?;
        if dev_type == NM_DEVICE_TYPE_WIFI_P2P {
            let iface: String = dev
                .get_property("Interface")
                .await
                .unwrap_or_else(|_| "p2p-dev-wlan0".into());
            return Some((iface, dev_path));
        }
    }
    None
}

/// Peers are only reported once a sweep of all channels ends, 6-8 s on an MT7925. Stopping
/// at the first TV instead would miss ours whenever a neighbour's is still listed.
const P2P_MIN_SEARCH: Duration = Duration::from_secs(10);
/// How long connecting looks for a TV that is no longer listed (about two sweeps).
const PEER_SEARCH: Duration = Duration::from_secs(20);

/// NetworkManager Wi-Fi Direct P2P Miracast discovery provider.
pub struct WifiP2pDiscovery;

impl WifiP2pDiscovery {
    pub async fn scan_peers(duration: Duration) -> Result<Vec<CastDevice>> {
        let Some((iface, dev_path)) = detect_wifi_p2p_interface().await else {
            debug!("No NetworkManager Wi-Fi P2P device found");
            return Ok(Vec::new());
        };
        let conn = Connection::system().await.context("connect to system D-Bus")?;
        let p2p = Proxy::new(&conn, NM_SERVICE, dev_path.as_str(), NM_P2P_IFACE)
            .await
            .context("create NM WifiP2P proxy")?;

        let duration = duration.max(P2P_MIN_SEARCH);
        // NM stops the search itself after this; outlast ours (NM allows 1..600 s)
        let timeout_i32 = duration.as_secs() as i32 + 2;
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("timeout", Value::from(timeout_i32));
        if let Err(e) = p2p.call::<_, _, ()>("StartFind", &(opts,)).await {
            warn!("NM StartFind on {} returned warning: {}", iface, e);
        }

        tokio::time::sleep(duration).await;
        let _ = p2p.call::<_, _, ()>("StopFind", &()).await;
        let devices = Self::listed_sinks(&conn, &p2p).await;

        info!("Wi-Fi P2P scan on {} found {} Miracast sink(s)", iface, devices.len());
        Ok(devices)
    }

    /// Miracast sinks among the peers NetworkManager currently lists.
    async fn listed_sinks(conn: &Connection, p2p: &Proxy<'_>) -> Vec<CastDevice> {
        let peer_paths: Vec<OwnedObjectPath> = p2p.get_property("Peers").await.unwrap_or_default();
        let mut devices = Vec::new();

        for peer_path in peer_paths {
            let Ok(peer) = Proxy::new(conn, NM_SERVICE, peer_path.as_str(), NM_PEER_IFACE).await else {
                continue;
            };
            let name: String = peer.get_property("Name").await.unwrap_or_else(|_| "Wi-Fi Display".into());
            let hw_addr: String = peer.get_property("HwAddress").await.unwrap_or_default();
            let strength: u8 = peer.get_property("Strength").await.unwrap_or(0);
            let wfd_ies: Vec<u8> = peer.get_property("WfdIEs").await.unwrap_or_default();

            let parsed_wfd = parse_wfd_ie(&wfd_ies);
            // Filter strictly for Miracast Sinks (PrimarySink or DualRole)
            let is_sink = parsed_wfd.as_ref().is_some_and(|w| {
                matches!(w.device_type, WfdDeviceType::PrimarySink | WfdDeviceType::DualRole)
            });
            if !is_sink && !wfd_ies.is_empty() {
                debug!("Skipping non-sink P2P peer {} ({})", name, hw_addr);
                continue;
            }
            if wfd_ies.is_empty() {
                // Non-WFD Wi-Fi Direct peer (e.g., printer or phone not advertising Miracast)
                continue;
            }

            let w = parsed_wfd.unwrap();
            devices.push(CastDevice {
                id: format!("p2p:{}", hw_addr.to_ascii_lowercase()),
                name,
                protocol: CastProtocol::MiracastP2p,
                ip: None,
                port: w.control_port,
                mac_address: Some(hw_addr),
                dbus_path: Some(peer_path.to_string()),
                signal_strength: Some(strength),
                capabilities: DeviceCapabilities {
                    supports_1080p60: true,
                    supports_1440p60: w.wfd_r2_capable,
                    supports_lpcm: true,
                    supports_aac: true,
                    supports_uibc: false,
                    supports_wfd_r2: w.wfd_r2_capable,
                    max_throughput_mbps: w.max_throughput_mbps,
                    session_available: w.session_available,
                },
                last_seen_unix_ms: chrono::Utc::now().timestamp_millis(),
            });
        }
        devices
    }
}

impl DiscoveryProvider for WifiP2pDiscovery {
    fn protocol(&self) -> CastProtocol {
        CastProtocol::MiracastP2p
    }

    fn name(&self) -> &'static str {
        "Wi-Fi Direct P2P (NetworkManager)"
    }

    fn scan(&self, duration_secs: u64) -> BoxFuture<'_, Result<Vec<CastDevice>>> {
        Box::pin(async move { Self::scan_peers(Duration::from_secs(duration_secs.max(2))).await })
    }
}

/// NetworkManager profile for a Wi-Fi Direct connection to the TV at `mac`.
fn p2p_connection_settings(
    name: &str,
    mac: &str,
    rtsp_port: u16,
    wps_pin: Option<&str>,
) -> HashMap<&'static str, HashMap<&'static str, Value<'static>>> {
    let mut s_conn: HashMap<&str, Value<'_>> = HashMap::new();
    s_conn.insert("id", Value::from(format!("corpeti-cast-{name}")));
    s_conn.insert("uuid", Value::from(uuid::Uuid::new_v4().to_string()));
    s_conn.insert("type", Value::from("wifi-p2p"));
    s_conn.insert("autoconnect", Value::from(false));

    let mut s_p2p: HashMap<&str, Value<'_>> = HashMap::new();
    s_p2p.insert("peer", Value::from(mac.to_string()));
    s_p2p.insert("wfd-ies", Value::from(build_wfd_source_ie(rtsp_port)));
    if let Some(pin) = wps_pin {
        s_p2p.insert("wps-method", Value::from(0x04u32)); // NM_SETTING_WIRELESS_SECURITY_WPS_METHOD_PIN
        debug!("Using WPS PIN length {}", pin.len());
    }

    // The group owner hands out the addresses, and which side that is gets negotiated.
    // "auto" follows it: NM shares its own subnet when we are the owner, and takes the
    // TV's address when the TV is ("shared" would put us on a subnet the TV cannot reach).
    let mut s_ip4: HashMap<&str, Value<'_>> = HashMap::new();
    s_ip4.insert("method", Value::from("auto"));
    // Internet traffic and DNS stay on the normal network.
    s_ip4.insert("never-default", Value::from(true));
    s_ip4.insert("ignore-auto-dns", Value::from(true));

    let mut s_ip6: HashMap<&str, Value<'_>> = HashMap::new();
    s_ip6.insert("method", Value::from("ignore"));

    HashMap::from([
        ("connection", s_conn),
        ("wifi-p2p", s_p2p),
        ("ipv4", s_ip4),
        ("ipv6", s_ip6),
    ])
}

/// Active Wi-Fi Direct P2P connection handle (deactivates cleanly on drop/disconnect).
pub struct WifiP2pSession {
    active_conn_path: OwnedObjectPath,
    pub p2p_interface: String,
    pub local_ip: Option<IpAddr>,
}

impl WifiP2pSession {
    /// Connects to a discovered Miracast P2P peer via NetworkManager `AddAndActivateConnection`,
    /// sets our WFD Source IE, and waits for the P2P group & IPv4 lease to come up.
    pub async fn connect(device: &CastDevice, rtsp_port: u16, wps_pin: Option<&str>) -> Result<Self> {
        let mac = device
            .mac_address
            .as_deref()
            .ok_or_else(|| anyhow!("P2P device missing MAC address"))?;
        let (iface, dev_path) = detect_wifi_p2p_interface()
            .await
            .ok_or_else(|| anyhow!("No NetworkManager Wi-Fi P2P device available"))?;

        let conn = Connection::system().await.context("connect to system D-Bus")?;
        let nm = Proxy::new(&conn, NM_SERVICE, NM_PATH, NM_IFACE).await?;

        let settings = p2p_connection_settings(&device.name, mac, rtsp_port, wps_pin);

        let specific_obj = find_peer(&conn, &dev_path, mac)
            .await?
            .ok_or_else(|| anyhow!("{} was not found over Wi-Fi Direct. Check that it is on, then scan again", device.name))?;
        let (_conn_path, active_path): (OwnedObjectPath, OwnedObjectPath) = nm
            .call("AddAndActivateConnection", &(settings, dev_path.clone(), specific_obj))
            .await
            .context("NetworkManager AddAndActivateConnection for Wi-Fi P2P failed")?;

        info!(
            "Initiated Wi-Fi Direct P2P connection to {} ({}) via {}",
            device.name, mac, iface
        );

        // Wait up to 20s for ActiveConnection state == 2 (ACTIVATED)
        let active_proxy = Proxy::new(
            &conn,
            NM_SERVICE,
            active_path.as_str(),
            "org.freedesktop.NetworkManager.Connection.Active",
        )
        .await?;

        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut activated = false;
        while std::time::Instant::now() < deadline {
            let state: u32 = active_proxy.get_property("State").await.unwrap_or(0);
            if state == 2 {
                activated = true;
                break;
            }
            if state == 4 {
                bail!("Wi-Fi Direct P2P connection deactivated / rejected by TV");
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        if !activated {
            let _ = nm.call::<_, _, ()>("DeactivateConnection", &(active_path.clone(),)).await;
            bail!("Timed out waiting for Wi-Fi Direct P2P group formation (20s)");
        }

        // Read local IPv4 from NM IP4Config if available
        let local_ip = read_active_conn_ipv4(&conn, &active_proxy).await;
        info!("Wi-Fi Direct P2P group ACTIVE! Local IP: {:?}", local_ip);

        Ok(Self {
            active_conn_path: active_path,
            p2p_interface: iface,
            local_ip,
        })
    }

    pub async fn disconnect(self) {
        if let Ok(conn) = Connection::system().await
            && let Ok(nm) = Proxy::new(&conn, NM_SERVICE, NM_PATH, NM_IFACE).await {
                let _ = nm
                    .call::<_, _, ()>("DeactivateConnection", &(self.active_conn_path,))
                    .await;
                info!("Disconnected Wi-Fi Direct P2P group");
            }
    }
}

/// Current D-Bus path of the peer at `mac`, searching for it if NetworkManager no longer lists
/// it. Peers expire soon after a scan and come back under a new path, so the path seen by the
/// scan cannot be reused.
async fn find_peer(
    conn: &Connection,
    dev_path: &OwnedObjectPath,
    mac: &str,
) -> Result<Option<OwnedObjectPath>> {
    let p2p = Proxy::new(conn, NM_SERVICE, dev_path.as_str(), NM_P2P_IFACE).await?;
    if let Some(path) = listed_peer(conn, &p2p, mac).await {
        return Ok(Some(path));
    }
    info!("Wi-Fi Direct peer {mac} is no longer listed; searching for it");
    let opts = HashMap::from([("timeout", Value::from(PEER_SEARCH.as_secs() as i32 + 2))]);
    p2p.call::<_, _, ()>("StartFind", &(opts,))
        .await
        .context("start Wi-Fi Direct search")?;
    let started = std::time::Instant::now();
    let mut found = None;
    while found.is_none() && started.elapsed() < PEER_SEARCH {
        tokio::time::sleep(Duration::from_millis(300)).await;
        found = listed_peer(conn, &p2p, mac).await;
    }
    let _ = p2p.call::<_, _, ()>("StopFind", &()).await;
    Ok(found)
}

async fn listed_peer(conn: &Connection, p2p: &Proxy<'_>, mac: &str) -> Option<OwnedObjectPath> {
    let paths: Vec<OwnedObjectPath> = p2p.get_property("Peers").await.ok()?;
    for path in paths {
        if let Ok(peer) = Proxy::new(conn, NM_SERVICE, path.as_str(), NM_PEER_IFACE).await
            && let Ok(addr) = peer.get_property::<String>("HwAddress").await
            && addr.eq_ignore_ascii_case(mac)
        {
            return Some(path);
        }
    }
    None
}

async fn read_active_conn_ipv4(conn: &Connection, active_proxy: &Proxy<'_>) -> Option<IpAddr> {
    let ip4_path: OwnedObjectPath = active_proxy.get_property("Ip4Config").await.ok()?;
    if ip4_path.as_str() == "/" {
        return None;
    }
    let ip4 = Proxy::new(
        conn,
        NM_SERVICE,
        ip4_path.as_str(),
        "org.freedesktop.NetworkManager.IP4Config",
    )
    .await
    .ok()?;
    let addr_data: Vec<HashMap<String, OwnedValue>> = ip4.get_property("AddressData").await.ok()?;
    for entry in addr_data {
        if let Some(val) = entry.get("address")
            && let Ok(s) = <&str>::try_from(val)
                && let Ok(ip) = s.parse::<IpAddr>() {
                    return Some(ip);
                }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_comes_from_whichever_side_owns_the_group() {
        let s = p2p_connection_settings("TV", "22:28:BC:94:B5:76", 7236, None);
        let ip4 = &s["ipv4"];
        assert_eq!(ip4["method"], Value::from("auto"));
        assert_eq!(ip4["never-default"], Value::from(true));
        assert_eq!(ip4["ignore-auto-dns"], Value::from(true));
        assert_eq!(s["wifi-p2p"]["peer"], Value::from("22:28:BC:94:B5:76"));
        assert_eq!(s["connection"]["id"], Value::from("corpeti-cast-TV"));
    }
}
} // mod nm_p2p

#[cfg(not(target_os = "android"))]
pub use nm_p2p::{detect_wifi_p2p_interface, WifiP2pDiscovery, WifiP2pSession};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wfd_ie_encode_and_parse_roundtrip() {
        let src_ie = build_wfd_source_ie(7236);
        let parsed = parse_wfd_ie(&src_ie).unwrap();
        assert_eq!(parsed.device_type, WfdDeviceType::Source);
        assert!(parsed.session_available);
        assert_eq!(parsed.control_port, 7236);
        assert_eq!(parsed.max_throughput_mbps, 300);

        // Typical Samsung/LG Primary Sink vendor IE with 802.11 0xDD header + WFD-R2 subelement
        let sink_vendor_ie = [
            0xDD, 0x12, 0x50, 0x6F, 0x9A, 0x0A, // WFA WFD OUI
            0x00, 0x00, 0x06, 0x01, 0x51, 0x1C, 0x44, 0x00, 0x96, // Primary Sink, avail, port 7236, 150Mbps
            0x0B, 0x00, 0x02, 0x00, 0x01, // WFD-R2 subelement
        ];
        let parsed_sink = parse_wfd_ie(&sink_vendor_ie).unwrap();
        assert_eq!(parsed_sink.device_type, WfdDeviceType::PrimarySink);
        assert!(parsed_sink.session_available);
        assert!(parsed_sink.wfd_r2_capable);
        assert_eq!(parsed_sink.control_port, 7236);
        assert_eq!(parsed_sink.max_throughput_mbps, 150);
    }
}
