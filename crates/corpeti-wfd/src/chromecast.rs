//! Chromecast (`_googlecast._tcp.local`) mDNS Discovery Provider.
//!
//! Plugs directly into `corpeti-core`'s modular `DiscoveryProvider` trait so `corpeti-cast`
//! discovers Chromecast, Google TV, and Android TV receivers on the LAN alongside Miracast P2P & MS-MICE.

use anyhow::{Context, Result};
use corpeti_core::{BoxFuture, CastDevice, CastProtocol, DeviceCapabilities, DiscoveryProvider};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;
use tracing::debug;

pub const DEFAULT_CHROMECAST_PORT: u16 = 8009;

pub struct ChromecastDiscovery;

impl ChromecastDiscovery {
    pub async fn scan_mdns(duration: Duration) -> Result<Vec<CastDevice>> {
        let duration = duration.min(Duration::from_secs(10));
        tokio::task::spawn_blocking(move || scan_googlecast_blocking(duration))
            .await
            .context("googlecast mDNS task panicked")?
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

fn scan_googlecast_blocking(duration: Duration) -> Result<Vec<CastDevice>> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    let _ = sock.set_multicast_ttl_v4(255);
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;
    let _ = sock.join_multicast_v4(&Ipv4Addr::new(224, 0, 0, 251), &Ipv4Addr::UNSPECIFIED);

    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_read_timeout(Some(Duration::from_millis(200)))?;

    let mdns_dest = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
    let query = build_ptr_query("_googlecast._tcp.local");
    let _ = std_sock.send_to(&query, mdns_dest);

    let deadline = std::time::Instant::now() + duration;
    let mut buf = [0u8; 4096];
    let mut found: HashMap<String, CastDevice> = HashMap::new();

    while std::time::Instant::now() < deadline {
        match std_sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Some((friendly_name, port)) = parse_googlecast_response(&buf[..n]) {
                    let id = format!("chromecast:{}:{}", src.ip(), port);
                    debug!("Discovered Chromecast '{}' at {}:{}", friendly_name, src.ip(), port);
                    found.entry(id.clone()).or_insert_with(|| CastDevice {
                        id,
                        name: friendly_name,
                        protocol: CastProtocol::Chromecast,
                        ip: Some(src.ip()),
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
                    });
                }
            }
            Err(_) => continue,
        }
    }

    Ok(found.into_values().collect())
}

fn build_ptr_query(service_name: &str) -> Vec<u8> {
    let mut pkt = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service_name.split('.') {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&12u16.to_be_bytes());
    pkt.extend_from_slice(&0x8001u16.to_be_bytes());
    pkt
}

/// Parses mDNS TXT/SRV/PTR records for `_googlecast._tcp.local`, extracting `fn=<Friendly Name>` from TXT.
pub fn parse_googlecast_response(pkt: &[u8]) -> Option<(String, u16)> {
    if pkt.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return None;
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let an = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let ns = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let ar = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;
    for _ in 0..qd {
        let (_, next) = read_name(pkt, pos)?;
        pos = next + 4;
    }

    let mut is_googlecast = false;
    let mut friendly_name: Option<String> = None;
    let mut port = DEFAULT_CHROMECAST_PORT;

    for _ in 0..(an + ns + ar) {
        let (rr_name, next) = read_name(pkt, pos)?;
        if next + 10 > pkt.len() {
            break;
        }
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let rdlen = u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]) as usize;
        let rdata_start = next + 10;
        let rdata_end = rdata_start + rdlen;
        if rdata_end > pkt.len() {
            break;
        }

        if rr_name.to_ascii_lowercase().contains("_googlecast._tcp") {
            is_googlecast = true;
            match rtype {
                16 => {
                    // TXT record: length-prefixed `key=value` entries; `fn=` is friendly name!
                    let mut p = rdata_start;
                    while p < rdata_end {
                        let slen = pkt[p] as usize;
                        p += 1;
                        if p + slen > rdata_end {
                            break;
                        }
                        let kv = String::from_utf8_lossy(&pkt[p..p + slen]);
                        if let Some(val) = kv.strip_prefix("fn=") {
                            friendly_name = Some(val.to_string());
                        }
                        p += slen;
                    }
                }
                33 if rdlen >= 6 => {
                    // SRV
                    port = u16::from_be_bytes([pkt[rdata_start + 4], pkt[rdata_start + 5]]);
                }
                _ => {}
            }
        }
        pos = rdata_end;
    }

    if is_googlecast {
        Some((friendly_name.unwrap_or_else(|| "Chromecast / Google TV".into()), port))
    } else {
        None
    }
}

fn read_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut jumped = false;
    let mut end_pos = pos;
    let mut hops = 0;

    while pos < pkt.len() && hops < 32 {
        hops += 1;
        let len = pkt[pos];
        if len == 0 {
            if !jumped {
                end_pos = pos + 1;
            }
            break;
        }
        if (len & 0xC0) == 0xC0 {
            if pos + 1 >= pkt.len() {
                return None;
            }
            if !jumped {
                end_pos = pos + 2;
            }
            pos = (((len & 0x3F) as usize) << 8) | (pkt[pos + 1] as usize);
            jumped = true;
            continue;
        }
        let start = pos + 1;
        let finish = start + len as usize;
        if finish > pkt.len() {
            return None;
        }
        labels.push(String::from_utf8_lossy(&pkt[start..finish]).into_owned());
        pos = finish;
    }
    Some((labels.join("."), end_pos))
}
