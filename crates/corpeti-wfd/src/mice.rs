//! MS-MICE (Miracast over Infrastructure) Discovery (mDNS `_display._tcp.local`) & TCP 7250 Signaling.
//!
//! Allows casting over existing 5GHz/6GHz Wi-Fi or Ethernet with ZERO P2P disruption!
//! Implements Microsoft `[MS-MICE]` binary TLV framing (`SOURCE_READY`, `STOP_PROJECTION`,
//! `PIN_CHALLENGE`, `PIN_RESPONSE`).

use anyhow::{bail, Context, Result};
use corpeti_core::{BoxFuture, CastDevice, CastProtocol, DeviceCapabilities, DiscoveryProvider};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tracing::{debug, info};

pub const DEFAULT_MICE_PORT: u16 = 7250;
pub const MICE_VERSION: u8 = 0x01;

pub const CMD_SOURCE_READY: u8 = 0x01;
pub const CMD_STOP_PROJECTION: u8 = 0x02;
pub const CMD_SECURITY_HANDSHAKE: u8 = 0x03;
pub const CMD_SESSION_REQUEST: u8 = 0x04;
pub const CMD_PIN_CHALLENGE: u8 = 0x05;
pub const CMD_PIN_RESPONSE: u8 = 0x06;

// Official Microsoft [MS-MICE] §2.2.7 Miracast TLV Type IDs.
// Note: 0x01 is NOT a valid TLV type; RTSP Port is 0x02 and Source ID is 0x03!
pub const TLV_FRIENDLY_NAME: u8 = 0x00;
pub const TLV_RTSP_PORT: u8 = 0x02;
pub const TLV_SOURCE_ID: u8 = 0x03;
pub const TLV_SECURITY_TOKEN: u8 = 0x04;
pub const TLV_SECURITY_OPTIONS: u8 = 0x05;

/// Decoded MS-MICE TLV message frame.
#[derive(Debug, Clone)]
pub struct MiceFrame {
    pub version: u8,
    pub command: u8,
    pub tlvs: Vec<(u8, Vec<u8>)>,
}

impl MiceFrame {
    /// Builds a `[MS-MICE]` `SOURCE_READY` frame telling a MICE Sink to connect to our WFD RTSP port.
    pub fn source_ready(friendly_name: &str, rtsp_port: u16, source_id: [u8; 16]) -> Self {
        // MS-MICE encodes friendly name as UTF-16LE (without BOM)
        let mut utf16_bytes = Vec::with_capacity(friendly_name.len() * 2);
        for unit in friendly_name.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Self {
            version: MICE_VERSION,
            command: CMD_SOURCE_READY,
            tlvs: vec![
                (TLV_FRIENDLY_NAME, utf16_bytes),
                (TLV_RTSP_PORT, rtsp_port.to_be_bytes().to_vec()),
                (TLV_SOURCE_ID, source_id.to_vec()),
            ],
        }
    }

    /// Builds a `[MS-MICE]` §2.2.2 `STOP_PROJECTION` frame containing both
    /// `Friendly Name TLV (0x00)` and `Source ID TLV (0x03)` matching `SOURCE_READY`.
    pub fn stop_projection(friendly_name: &str, source_id: [u8; 16]) -> Self {
        let mut utf16_bytes = Vec::with_capacity(friendly_name.len() * 2);
        for unit in friendly_name.encode_utf16() {
            utf16_bytes.extend_from_slice(&unit.to_le_bytes());
        }
        Self {
            version: MICE_VERSION,
            command: CMD_STOP_PROJECTION,
            tlvs: vec![
                (TLV_FRIENDLY_NAME, utf16_bytes),
                (TLV_SOURCE_ID, source_id.to_vec()),
            ],
        }
    }

    pub fn rtsp_port(&self) -> Option<u16> {
        self.tlvs.iter().find(|(t, _)| *t == TLV_RTSP_PORT).and_then(|(_, v)| {
            if v.len() >= 2 {
                Some(u16::from_be_bytes([v[0], v[1]]))
            } else {
                None
            }
        })
    }

    pub fn friendly_name(&self) -> Option<String> {
        self.tlvs
            .iter()
            .find(|(t, _)| *t == TLV_FRIENDLY_NAME)
            .map(|(_, v)| {
                let u16s: Vec<u16> = v
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&u16s)
            })
    }

    /// Serializes frame: `[total_len: u16 BE][version: u8][cmd: u8][TLVs...]`.
    pub fn encode(&self) -> Vec<u8> {
        let tlv_bytes: usize = self.tlvs.iter().map(|(_, v)| 3 + v.len()).sum();
        let total_len = (4 + tlv_bytes) as u16;
        let mut out = Vec::with_capacity(total_len as usize);
        out.extend_from_slice(&total_len.to_be_bytes());
        out.push(self.version);
        out.push(self.command);
        for (tag, val) in &self.tlvs {
            out.push(*tag);
            out.extend_from_slice(&(val.len() as u16).to_be_bytes());
            out.extend_from_slice(val);
        }
        out
    }

    pub async fn read_from<R: AsyncReadExt + Unpin>(r: &mut R) -> Result<Self> {
        let mut hdr = [0u8; 4];
        r.read_exact(&mut hdr).await.context("read MICE header")?;
        let total_len = u16::from_be_bytes([hdr[0], hdr[1]]) as usize;
        if total_len < 4 {
            bail!("invalid MICE frame length: {}", total_len);
        }
        let version = hdr[2];
        let command = hdr[3];
        let body_len = total_len - 4;
        let mut body = vec![0u8; body_len];
        if body_len > 0 {
            r.read_exact(&mut body).await.context("read MICE body")?;
        }

        let mut tlvs = Vec::new();
        let mut pos = 0usize;
        while pos + 3 <= body.len() {
            let tag = body[pos];
            let len = u16::from_be_bytes([body[pos + 1], body[pos + 2]]) as usize;
            pos += 3;
            if pos + len > body.len() {
                break;
            }
            tlvs.push((tag, body[pos..pos + len].to_vec()));
            pos += len;
        }
        Ok(Self { version, command, tlvs })
    }
}

/// Active MS-MICE TCP session keeping the original `friendly_name` and `source_id` so
/// `STOP_PROJECTION` matches `SOURCE_READY` per `[MS-MICE]` §2.2.2.
pub struct MiceSession {
    pub stream: TcpStream,
    pub friendly_name: String,
    pub source_id: [u8; 16],
}

/// MS-MICE Source client: triggers a LAN Miracast receiver to connect back to our RTSP port.
pub struct MiceClient;

impl MiceClient {
    pub async fn send_source_ready(
        sink_mice_addr: SocketAddr,
        friendly_name: &str,
        our_rtsp_port: u16,
    ) -> Result<MiceSession> {
        let mut stream = tokio::time::timeout(
            Duration::from_secs(5),
            TcpStream::connect(sink_mice_addr),
        )
        .await
        .context("MICE TCP connect timeout")??;
        let _ = stream.set_nodelay(true);

        let source_id: [u8; 16] = rand::random();
        let frame = MiceFrame::source_ready(friendly_name, our_rtsp_port, source_id);
        stream.write_all(&frame.encode()).await.context("write MICE SOURCE_READY")?;
        stream.flush().await?;
        info!(
            "Sent MS-MICE SOURCE_READY to {} (name='{}' RTSP port {})",
            sink_mice_addr, friendly_name, our_rtsp_port
        );
        Ok(MiceSession {
            stream,
            friendly_name: friendly_name.to_string(),
            source_id,
        })
    }

    pub async fn send_stop(mut session: MiceSession) {
        let frame = MiceFrame::stop_projection(&session.friendly_name, session.source_id);
        let _ = session.stream.write_all(&frame.encode()).await;
        let _ = session.stream.flush().await;
        info!(
            "Sent MS-MICE STOP_PROJECTION (name='{}')",
            session.friendly_name
        );
        // Drain any unread bytes briefly before FIN so the kernel never sends TCP RST.
        let mut drain = [0u8; 256];
        let _ = tokio::time::timeout(Duration::from_millis(50), session.stream.read(&mut drain)).await;
        let _ = session.stream.shutdown().await;
    }
}

/// MS-MICE Sink Listener (used by `corpeti-sink` simulator so MICE works end-to-end!).
pub struct MiceSinkListener {
    listener: TcpListener,
    local_addr: SocketAddr,
}

impl MiceSinkListener {
    pub async fn bind(addr: SocketAddr) -> Result<Self> {
        let listener = TcpListener::bind(addr)
            .await
            .with_context(|| format!("bind MICE Sink listener on {}", addr))?;
        let local_addr = listener.local_addr()?;
        Ok(Self { listener, local_addr })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Waits for a `SOURCE_READY` frame and returns `(source_ip, source_rtsp_port, friendly_name)`.
    pub async fn accept_source_ready(&self) -> Result<(IpAddr, u16, String, TcpStream)> {
        let (mut stream, peer) = self.listener.accept().await?;
        let frame = MiceFrame::read_from(&mut stream).await?;
        if frame.command != CMD_SOURCE_READY {
            bail!("expected MICE SOURCE_READY (0x01), got 0x{:02x}", frame.command);
        }
        let rtsp_port = frame.rtsp_port().unwrap_or(crate::rtsp::DEFAULT_WFD_RTSP_PORT);
        let name = frame.friendly_name().unwrap_or_else(|| "Unknown Source".into());
        Ok((peer.ip(), rtsp_port, name, stream))
    }
}

/// Pure-Rust mDNS (`224.0.0.251:5353`) discovery for Miracast over Infrastructure (`_display._tcp.local`).
pub struct MiceDiscovery;

impl MiceDiscovery {
    pub async fn scan_mdns(duration: Duration) -> Result<Vec<CastDevice>> {
        let duration = duration.min(Duration::from_secs(10));
        tokio::task::spawn_blocking(move || scan_mdns_blocking(duration))
            .await
            .context("mDNS scan task panicked")?
    }
}

impl DiscoveryProvider for MiceDiscovery {
    fn protocol(&self) -> CastProtocol {
        CastProtocol::MiracastMice
    }

    fn name(&self) -> &'static str {
        "Miracast-over-LAN (MS-MICE mDNS)"
    }

    fn scan(&self, duration_secs: u64) -> BoxFuture<'_, Result<Vec<CastDevice>>> {
        Box::pin(async move { Self::scan_mdns(Duration::from_secs(duration_secs.max(1))).await })
    }
}

fn scan_mdns_blocking(duration: Duration) -> Result<Vec<CastDevice>> {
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
    // Query PTR for `_display._tcp.local` (MS-MICE standard) and `_miracast._tcp.local`
    for svc in ["_display._tcp.local", "_miracast._tcp.local"] {
        let query = build_mdns_ptr_query(svc);
        let _ = std_sock.send_to(&query, mdns_dest);
    }

    let deadline = std::time::Instant::now() + duration;
    let mut buf = [0u8; 4096];
    let mut found: HashMap<String, CastDevice> = HashMap::new();

    while std::time::Instant::now() < deadline {
        match std_sock.recv_from(&mut buf) {
            Ok((n, src)) => {
                if let Some((name, port)) = parse_mdns_mice_response(&buf[..n]) {
                    let id = format!("mice:{}:{}", src.ip(), port);
                    debug!("Discovered MICE device {} at {}:{}", name, src.ip(), port);
                    found.entry(id.clone()).or_insert_with(|| CastDevice {
                        id,
                        name,
                        protocol: CastProtocol::MiracastMice,
                        ip: Some(src.ip()),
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
                    });
                }
            }
            Err(_) => continue,
        }
    }

    Ok(found.into_values().collect())
}

fn build_mdns_ptr_query(service_name: &str) -> Vec<u8> {
    let mut pkt = vec![
        0x00, 0x00, // Transaction ID
        0x00, 0x00, // Standard query
        0x00, 0x01, // QDCOUNT = 1
        0x00, 0x00, // ANCOUNT = 0
        0x00, 0x00, // NSCOUNT = 0
        0x00, 0x00, // ARCOUNT = 0
    ];
    for label in service_name.split('.') {
        pkt.push(label.len() as u8);
        pkt.extend_from_slice(label.as_bytes());
    }
    pkt.push(0x00); // root label
    pkt.extend_from_slice(&12u16.to_be_bytes()); // QTYPE = PTR (12)
    pkt.extend_from_slice(&0x8001u16.to_be_bytes()); // QCLASS = IN + unicast-response bit
    pkt
}

/// Minimal DNS-SD response parser looking for `_display._tcp.local` or `_miracast._tcp.local`
/// SRV/PTR records.
fn parse_mdns_mice_response(pkt: &[u8]) -> Option<(String, u16)> {
    if pkt.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if (flags & 0x8000) == 0 {
        return None; // Not a response
    }
    let qd = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let an = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let ns = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let ar = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;
    for _ in 0..qd {
        let (_, next) = read_dns_name(pkt, pos)?;
        pos = next + 4;
    }

    let mut matched_name: Option<String> = None;
    let mut matched_port: u16 = DEFAULT_MICE_PORT;
    let mut saw_display_service = false;

    for _ in 0..(an + ns + ar) {
        let (rr_name, next) = read_dns_name(pkt, pos)?;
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
        let lower = rr_name.to_ascii_lowercase();
        if lower.contains("_display._tcp") || lower.contains("_miracast._tcp") {
            saw_display_service = true;
            if rtype == 12 {
                // PTR
                if let Some((target, _)) = read_dns_name(pkt, rdata_start) {
                    if let Some(instance) = target.split("._display").next().or_else(|| target.split("._miracast").next()) {
                        matched_name = Some(instance.to_string());
                    }
                }
            } else if rtype == 33 && rdlen >= 6 {
                // SRV
                matched_port = u16::from_be_bytes([pkt[rdata_start + 4], pkt[rdata_start + 5]]);
                if matched_name.is_none() {
                    if let Some(instance) = rr_name.split('.').next() {
                        matched_name = Some(instance.to_string());
                    }
                }
            }
        }
        pos = rdata_end;
    }

    if saw_display_service {
        Some((matched_name.unwrap_or_else(|| "Miracast LAN Display".into()), matched_port))
    } else {
        None
    }
}

fn read_dns_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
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
            let ptr = (((len & 0x3F) as usize) << 8) | (pkt[pos + 1] as usize);
            pos = ptr;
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

    #[tokio::test]
    async fn mice_source_ready_roundtrip() {
        let listener = MiceSinkListener::bind("127.0.0.1:0".parse().unwrap())
            .await
            .unwrap();
        let addr = listener.local_addr();

        let accept = tokio::spawn(async move { listener.accept_source_ready().await.unwrap() });
        let client_stream = MiceClient::send_source_ready(addr, "Corpeti Fedora", 7236)
            .await
            .unwrap();

        let (ip, port, name, mut srv_stream) = accept.await.unwrap();
        assert_eq!(ip, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(port, 7236);
        assert_eq!(name, "Corpeti Fedora");
        let expected_id = client_stream.source_id;
        MiceClient::send_stop(client_stream).await;

        // Verify STOP_PROJECTION carries official [MS-MICE] §2.2.2 TLVs:
        // Friendly Name (0x00) + Source ID (0x03, matching 16-byte source_id).
        let stop_frame = MiceFrame::read_from(&mut srv_stream).await.unwrap();
        assert_eq!(stop_frame.command, CMD_STOP_PROJECTION);
        assert_eq!(stop_frame.friendly_name().as_deref(), Some("Corpeti Fedora"));
        let sid = stop_frame
            .tlvs
            .iter()
            .find(|(t, _)| *t == TLV_SOURCE_ID)
            .map(|(_, v)| v.as_slice());
        assert_eq!(TLV_RTSP_PORT, 0x02);
        assert_eq!(TLV_SOURCE_ID, 0x03);
        assert_eq!(sid, Some(expected_id.as_slice()));
    }
}
