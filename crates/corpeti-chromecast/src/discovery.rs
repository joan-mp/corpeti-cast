//! mDNS discovery for Chromecast, Google TV, Android TV, and Nest speakers (`_googlecast._tcp.local`).
//!
//! Parses PTR, SRV, TXT (`id`, `fn`, `md`, `ca`), and A records so we know:
//! - Friendly name (`fn`), model (`md`), unique receiver ID (`id`)
//! - Exact IPv4 address (preferring the A record matching the SRV target over the UDP packet source,
//!   which fixes speaker groups and multi-homed mDNS responders)
//! - Exact CastV2 port (8009 for devices, 32xxx/42xxx for speaker groups)
//! - Device capabilities (`ca` bitmask: video output vs audio-only speaker)

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::time::{Duration, Instant};
use tracing::debug;

pub const DEFAULT_CHROMECAST_PORT: u16 = 8009;

/// Capability flags in the Chromecast mDNS TXT `ca=` decimal bitmask.
pub const CAP_VIDEO_OUT: u32 = 1 << 0; // 1: TV / Chromecast / Google TV / Nest Hub
pub const CAP_AUDIO_OUT: u32 = 1 << 2; // 4: Audio output (TVs & speakers)
pub const CAP_MULTIZONE_GROUP: u32 = 1 << 5; // 32: Speaker group

/// A discovered Google Cast / Chromecast receiver on the LAN.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChromecastDevice {
    /// Stable ID: `chromecast:<id>` (from TXT `id=`) or `chromecast:<ip>:<port>`.
    pub id: String,
    /// Friendly name (`fn=` from TXT, e.g. "Living Room TV").
    pub name: String,
    /// Hardware model (`md=` from TXT, e.g. "Chromecast Ultra", "Nest Audio").
    pub model: Option<String>,
    pub ip: IpAddr,
    pub port: u16,
    /// True for TVs / Chromecasts / Google TV / Nest Hubs; false for audio-only speakers.
    pub supports_video: bool,
    /// True when the device outputs audio.
    pub supports_audio: bool,
    /// True for speaker groups (multizone).
    pub is_group: bool,
}

impl ChromecastDevice {
    /// Standard MIME types accepted by Chromecast's Default Media Receiver (`CC1AD845`).
    pub fn supported_media_mimes(&self) -> Vec<String> {
        let mut mimes = vec![
            "audio/mpeg".to_string(),
            "audio/mp4".to_string(),
            "audio/aac".to_string(),
            "audio/flac".to_string(),
            "audio/ogg".to_string(),
            "audio/wav".to_string(),
        ];
        if self.supports_video {
            mimes.extend([
                "video/mp4".to_string(),
                "video/webm".to_string(),
                "video/x-matroska".to_string(),
                "image/jpeg".to_string(),
                "image/png".to_string(),
            ]);
        }
        mimes.sort();
        mimes
    }
}

/// Discovers Chromecast / Google TV / Nest receivers on the LAN via mDNS (`_googlecast._tcp.local`).
pub async fn discover(duration: Duration) -> Result<Vec<ChromecastDevice>> {
    let duration = duration.clamp(Duration::from_millis(500), Duration::from_secs(10));
    tokio::task::spawn_blocking(move || scan_blocking(duration))
        .await
        .context("googlecast mDNS discovery task panicked")?
}

fn scan_blocking(duration: Duration) -> Result<Vec<ChromecastDevice>> {
    let sock = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    let _ = sock.set_reuse_address(true);
    #[cfg(unix)]
    let _ = sock.set_reuse_port(true);
    let _ = sock.set_multicast_ttl_v4(255);
    sock.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 0).into())?;
    let _ = sock.join_multicast_v4(&Ipv4Addr::new(224, 0, 0, 251), &Ipv4Addr::UNSPECIFIED);

    let std_sock: std::net::UdpSocket = sock.into();
    std_sock.set_read_timeout(Some(Duration::from_millis(150)))?;

    let mdns_dest = SocketAddrV4::new(Ipv4Addr::new(224, 0, 0, 251), 5353);
    let query = build_ptr_query("_googlecast._tcp.local");

    let deadline = Instant::now() + duration;
    let mut next_send = Instant::now();
    let mut sent = 0;
    let mut buf = [0u8; 4096];
    let mut partial: HashMap<String, PartialService> = HashMap::new();
    let mut host_ips: HashMap<String, Ipv4Addr> = HashMap::new();

    while Instant::now() < deadline {
        if sent < 3 && Instant::now() >= next_send {
            let _ = std_sock.send_to(&query, mdns_dest);
            sent += 1;
            next_send = Instant::now() + Duration::from_millis(350);
        }
        match std_sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                let src_ip = src.ip();
                parse_mdns_packet(&buf[..n], src_ip, &mut partial, &mut host_ips);
            }
            Err(_) => continue,
        }
    }

    let mut out: Vec<ChromecastDevice> = Vec::new();
    for (svc_name, p) in partial {
        let ip = p
            .target_host
            .as_deref()
            .and_then(|h| host_ips.get(&h.to_ascii_lowercase()).copied())
            .map(IpAddr::V4)
            .or(p.fallback_ip);
        let Some(ip) = ip else {
            continue;
        };
        let port = p.port.unwrap_or(DEFAULT_CHROMECAST_PORT);
        let id = match p.cast_id.filter(|s| !s.is_empty()) {
            Some(cid) => format!("chromecast:{cid}"),
            None => format!("chromecast:{ip}:{port}"),
        };
        let name = p
            .friendly_name
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                svc_name
                    .split("._googlecast.")
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Chromecast")
                    .to_string()
            });
        // If `ca=` was absent, assume video+audio capable (safe default for TVs).
        let (supports_video, supports_audio, is_group) = match p.capabilities {
            Some(ca) => (
                (ca & CAP_VIDEO_OUT) != 0,
                (ca & CAP_AUDIO_OUT) != 0 || (ca & CAP_VIDEO_OUT) != 0,
                (ca & CAP_MULTIZONE_GROUP) != 0,
            ),
            None => (true, true, false),
        };
        debug!(
            "Discovered Chromecast '{}' ({:?}) at {}:{} video={} audio={} group={}",
            name, p.model, ip, port, supports_video, supports_audio, is_group
        );
        if !out.iter().any(|d| d.id == id) {
            out.push(ChromecastDevice {
                id,
                name,
                model: p.model,
                ip,
                port,
                supports_video,
                supports_audio,
                is_group,
            });
        }
    }

    out.sort_by_key(|a| a.name.to_lowercase());
    Ok(out)
}

#[derive(Default)]
struct PartialService {
    cast_id: Option<String>,
    friendly_name: Option<String>,
    model: Option<String>,
    capabilities: Option<u32>,
    port: Option<u16>,
    target_host: Option<String>,
    fallback_ip: Option<IpAddr>,
}

fn build_ptr_query(service_name: &str) -> Vec<u8> {
    let mut pkt = vec![0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in service_name.split('.') {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0);
    pkt.extend_from_slice(&12u16.to_be_bytes()); // PTR
    pkt.extend_from_slice(&0x8001u16.to_be_bytes()); // QU=1, IN
    pkt
}

/// Parses one mDNS response packet and merges discovered `_googlecast._tcp` records into `services` and `host_ips`.
fn parse_mdns_packet(
    pkt: &[u8],
    src_ip: IpAddr,
    services: &mut HashMap<String, PartialService>,
    host_ips: &mut HashMap<String, Ipv4Addr>,
) {
    if pkt.len() < 12 {
        return;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return;
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let an = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let ns = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let ar = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;
    for _ in 0..qd {
        let Some((_, next)) = read_name(pkt, pos) else {
            return;
        };
        if next + 4 > pkt.len() {
            return;
        }
        pos = next + 4;
    }

    for _ in 0..(an + ns + ar) {
        let Some((rr_name, next)) = read_name(pkt, pos) else {
            break;
        };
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

        let rr_lower = rr_name.to_ascii_lowercase();
        match rtype {
            // A record (IPv4)
            1 if rdlen == 4 => {
                let ip = Ipv4Addr::new(
                    pkt[rdata_start],
                    pkt[rdata_start + 1],
                    pkt[rdata_start + 2],
                    pkt[rdata_start + 3],
                );
                host_ips.insert(rr_lower, ip);
            }
            // PTR record for _googlecast._tcp.local -> service instance name
            12 if rr_lower.contains("_googlecast._tcp") => {
                if let Some((instance, _)) = read_name(pkt, rdata_start) {
                    let entry = services.entry(instance).or_default();
                    entry.fallback_ip.get_or_insert(src_ip);
                }
            }
            // TXT record for <instance>._googlecast._tcp.local
            16 if rr_lower.contains("_googlecast._tcp") => {
                let entry = services.entry(rr_name).or_default();
                entry.fallback_ip.get_or_insert(src_ip);
                let mut p = rdata_start;
                while p < rdata_end {
                    let slen = pkt[p] as usize;
                    p += 1;
                    if p + slen > rdata_end {
                        break;
                    }
                    let kv = String::from_utf8_lossy(&pkt[p..p + slen]);
                    if let Some((k, v)) = kv.split_once('=') {
                        match k {
                            "id" => entry.cast_id = Some(v.to_string()),
                            "fn" => entry.friendly_name = Some(v.to_string()),
                            "md" => entry.model = Some(v.to_string()),
                            "ca" => entry.capabilities = v.parse::<u32>().ok(),
                            _ => {}
                        }
                    }
                    p += slen;
                }
            }
            // SRV record: priority(2), weight(2), port(2), target(name)
            33 if rr_lower.contains("_googlecast._tcp") && rdlen >= 6 => {
                let entry = services.entry(rr_name).or_default();
                entry.fallback_ip.get_or_insert(src_ip);
                entry.port = Some(u16::from_be_bytes([
                    pkt[rdata_start + 4],
                    pkt[rdata_start + 5],
                ]));
                if let Some((target, _)) = read_name(pkt, rdata_start + 6) {
                    entry.target_host = Some(target);
                }
            }
            _ => {}
        }

        pos = rdata_end;
    }
}

/// Parses a single mDNS packet into discovered `ChromecastDevice`s (handy for unit tests).
pub fn parse_googlecast_packet(pkt: &[u8], src_ip: IpAddr) -> Vec<ChromecastDevice> {
    let mut partial = HashMap::new();
    let mut host_ips = HashMap::new();
    parse_mdns_packet(pkt, src_ip, &mut partial, &mut host_ips);
    partial
        .into_iter()
        .filter_map(|(svc_name, p)| {
            let ip = p
                .target_host
                .as_deref()
                .and_then(|h| host_ips.get(&h.to_ascii_lowercase()).copied())
                .map(IpAddr::V4)
                .or(p.fallback_ip)?;
            let port = p.port.unwrap_or(DEFAULT_CHROMECAST_PORT);
            let id = match p.cast_id.filter(|s| !s.is_empty()) {
                Some(cid) => format!("chromecast:{cid}"),
                None => format!("chromecast:{ip}:{port}"),
            };
            let name = p
                .friendly_name
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    svc_name
                        .split("._googlecast.")
                        .next()
                        .unwrap_or("Chromecast")
                        .to_string()
                });
            let (supports_video, supports_audio, is_group) = match p.capabilities {
                Some(ca) => (
                    (ca & CAP_VIDEO_OUT) != 0,
                    (ca & CAP_AUDIO_OUT) != 0 || (ca & CAP_VIDEO_OUT) != 0,
                    (ca & CAP_MULTIZONE_GROUP) != 0,
                ),
                None => (true, true, false),
            };
            Some(ChromecastDevice {
                id,
                name,
                model: p.model,
                ip,
                port,
                supports_video,
                supports_audio,
                is_group,
            })
        })
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn push_name(out: &mut Vec<u8>, name: &str) {
        for label in name.split('.') {
            out.push(label.len() as u8);
            out.extend_from_slice(label.as_bytes());
        }
        out.push(0);
    }

    fn build_response(instance: &str, host: &str, ip: [u8; 4], port: u16, txts: &[&str]) -> Vec<u8> {
        // Header: flags=0x8400 (response), an=3 (SRV, TXT, A)
        let mut pkt = vec![0, 0, 0x84, 0x00, 0, 0, 0, 3, 0, 0, 0, 0];
        // SRV
        push_name(&mut pkt, instance);
        pkt.extend_from_slice(&33u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut srv_rdata = vec![0, 0, 0, 0];
        srv_rdata.extend_from_slice(&port.to_be_bytes());
        push_name(&mut srv_rdata, host);
        pkt.extend_from_slice(&(srv_rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&srv_rdata);
        // TXT
        push_name(&mut pkt, instance);
        pkt.extend_from_slice(&16u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        let mut txt_rdata = Vec::new();
        for t in txts {
            txt_rdata.push(t.len() as u8);
            txt_rdata.extend_from_slice(t.as_bytes());
        }
        pkt.extend_from_slice(&(txt_rdata.len() as u16).to_be_bytes());
        pkt.extend_from_slice(&txt_rdata);
        // A
        push_name(&mut pkt, host);
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&1u16.to_be_bytes());
        pkt.extend_from_slice(&120u32.to_be_bytes());
        pkt.extend_from_slice(&4u16.to_be_bytes());
        pkt.extend_from_slice(&ip);
        pkt
    }

    #[test]
    fn parses_tv_and_audio_only_speaker_from_mdns() {
        let tv_pkt = build_response(
            "Chromecast-abc._googlecast._tcp.local",
            "abc.local",
            [192, 168, 1, 55],
            8009,
            &["id=abc123", "fn=Living Room TV", "md=Chromecast Ultra", "ca=4101"],
        );
        let tv = &parse_googlecast_packet(&tv_pkt, "192.168.1.1".parse().unwrap())[0];
        assert_eq!(tv.id, "chromecast:abc123");
        assert_eq!(tv.name, "Living Room TV");
        assert_eq!(tv.model.as_deref(), Some("Chromecast Ultra"));
        assert_eq!(tv.ip, "192.168.1.55".parse::<IpAddr>().unwrap());
        assert_eq!(tv.port, 8009);
        assert!(tv.supports_video && tv.supports_audio && !tv.is_group);
        assert!(tv.supported_media_mimes().iter().any(|m| m == "video/mp4"));

        let speaker_pkt = build_response(
            "Nest-Audio-def._googlecast._tcp.local",
            "def.local",
            [192, 168, 1, 60],
            8009,
            &["id=def456", "fn=Kitchen Speaker", "md=Nest Audio", "ca=2052"],
        );
        let sp = &parse_googlecast_packet(&speaker_pkt, "192.168.1.60".parse().unwrap())[0];
        assert_eq!(sp.name, "Kitchen Speaker");
        assert!(!sp.supports_video && sp.supports_audio);
        assert!(!sp.supported_media_mimes().iter().any(|m| m.starts_with("video/")));
        assert!(sp.supported_media_mimes().iter().any(|m| m == "audio/flac"));
    }
}
