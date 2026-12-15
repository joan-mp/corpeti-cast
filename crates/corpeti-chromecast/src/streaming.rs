//! Cast Streaming (`0F5096E8`) ultra-low-latency screen & audio mirroring protocol.
//!
//! Implements Google's OpenScreen / Chrome Mirroring Cast Streaming specification:
//! - Signaling (`OFFER` / `ANSWER`) on `urn:x-cast:com.google.cast.webrtc`
//! - `AES-128-CTR` per-frame payload encryption (`FrameCrypto`, OpenScreen nonce layout)
//! - Cast RTP packetization & parsing (`12-byte RTP + 7-byte Cast header + optional adaptive latency`)
//! - RTCP Sender Reports (`PT=200`) for A/V lip-sync & clock drift recovery
//! - RTCP Receiver Feedback (`PT=206` `"CAST"` NACKs & `FMT=1` PLI) with frame retransmission cache

use crate::channel::{APP_CHROME_MIRRORING, CastChannel, NS_WEBRTC, RunningApp};
use aes::Aes128;
use anyhow::{Context, Result, anyhow, bail};
use ctr::cipher::{KeyIvInit, StreamCipher};
use rand::Rng;
use serde_json::{Value, json};
use socket2::{Domain, Protocol, Socket, Type};
use std::collections::VecDeque;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::broadcast;
use tracing::{debug, info};

type Aes128Ctr = ctr::Ctr128BE<Aes128>;

/// Android TV / legacy Chrome compatibility payload types (per OpenScreen `rtp_defines.h`).
pub const RTP_PT_VIDEO: u8 = 96;
pub const RTP_PT_AUDIO: u8 = 127;

/// Standard RTP (12 bytes) + Cast header (7 bytes) = 19 bytes.
pub const RTP_HEADER_SIZE: usize = 12;
pub const CAST_HEADER_SIZE: usize = 7;
pub const BASE_HEADER_SIZE: usize = RTP_HEADER_SIZE + CAST_HEADER_SIZE;
pub const ADAPTIVE_LATENCY_EXT_SIZE: usize = 4;
pub const DEFAULT_MAX_RTP_PACKET_SIZE: usize = 1440;

const RTP_REQUIRED_FIRST_BYTE: u8 = 0x80; // V=2, P=0, X=0, CC=0
const RTP_MARKER_BIT: u8 = 0x80;
const CAST_KEYFRAME_BIT: u8 = 0x80;
const CAST_HAS_REF_FRAME_ID_BIT: u8 = 0x40;
const CAST_EXT_COUNT_MASK: u8 = 0x3F;
const ADAPTIVE_LATENCY_EXT_TYPE: u16 = 1;

const RTCP_PT_SR: u8 = 200;
const RTCP_PT_PSFB: u8 = 206;
const RTCP_FMT_PLI: u8 = 1;
const RTCP_FMT_CAST: u8 = 15;
const RTCP_CAST_MAGIC: u32 = u32::from_be_bytes(*b"CAST");
const ALL_PACKETS_LOST: u16 = 0xFFFF;

/// Configuration for a Cast Streaming (`0F5096E8`) mirroring session.
#[derive(Debug, Clone)]
pub struct CastStreamingConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub max_bitrate_bps: u32,
    /// Target end-to-end playout delay in milliseconds (typically 100..=400 ms).
    pub target_delay_ms: u32,
    pub enable_audio: bool,
    pub enable_qos_dscp: bool,
}

impl Default for CastStreamingConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            max_bitrate_bps: 18_000_000,
            target_delay_ms: 120,
            enable_audio: true,
            enable_qos_dscp: true,
        }
    }
}

/// Negotiated parameters for a single Cast Streaming RTP stream (video or audio).
#[derive(Debug, Clone)]
pub struct NegotiatedStream {
    pub sender_ssrc: u32,
    pub receiver_ssrc: u32,
    pub payload_type: u8,
    pub timebase: u32,
    pub aes_key: [u8; 16],
    pub aes_iv_mask: [u8; 16],
}

/// Result of launching `0F5096E8` and completing Cast Streaming `OFFER`/`ANSWER`.
#[derive(Debug, Clone)]
pub struct NegotiatedCastStreaming {
    pub app: RunningApp,
    pub udp_port: u16,
    pub video: NegotiatedStream,
    pub audio: Option<NegotiatedStream>,
    pub receiver_display: Option<(u32, u32)>,
}

/// Launches `0F5096E8` (Chrome Mirroring) and completes the `OFFER`/`ANSWER` handshake.
pub async fn negotiate_streaming(
    channel: &CastChannel,
    cfg: &CastStreamingConfig,
) -> Result<NegotiatedCastStreaming> {
    let app = channel.launch_app(APP_CHROME_MIRRORING).await?;
    negotiate_offer_answer(channel, &app, cfg).await
}

/// Completes the `OFFER`/`ANSWER` exchange on `urn:x-cast:com.google.cast.webrtc`
/// for an already-launched `0F5096E8` app.
pub async fn negotiate_offer_answer(
    channel: &CastChannel,
    app: &RunningApp,
    cfg: &CastStreamingConfig,
) -> Result<NegotiatedCastStreaming> {
    let (video_ssrc, audio_ssrc, video_key, video_iv, audio_key, audio_iv) = {
        let mut rng = rand::rng();
        let video_ssrc: u32 = rng.random_range(100_000..=0x7FFF_FFFF);
        let audio_ssrc: u32 = rng.random_range(100_000..=0x7FFF_FFFF);
        let mut video_key = [0u8; 16];
        let mut video_iv = [0u8; 16];
        let mut audio_key = [0u8; 16];
        let mut audio_iv = [0u8; 16];
        rng.fill(&mut video_key);
        rng.fill(&mut video_iv);
        rng.fill(&mut audio_key);
        rng.fill(&mut audio_iv);
        (video_ssrc, audio_ssrc, video_key, video_iv, audio_key, audio_iv)
    };

    let seq_num = channel.next_request_id();
    let target_delay = cfg.target_delay_ms.clamp(10, 1000);
    let offer = build_offer_json(
        seq_num,
        cfg,
        video_ssrc,
        &video_key,
        &video_iv,
        audio_ssrc,
        &audio_key,
        &audio_iv,
    );

    let mut sub = channel.subscribe();
    channel
        .send_json(&app.transport_id, NS_WEBRTC, &offer)
        .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let answer_msg = loop {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            bail!("timed out waiting for Chromecast mirroring ANSWER");
        }
        match tokio::time::timeout(rem, sub.recv()).await {
            Ok(Ok(msg)) => {
                if msg.namespace != NS_WEBRTC {
                    continue;
                }
                let Some(text) = msg.payload_str() else {
                    continue;
                };
                let Ok(val) = serde_json::from_str::<Value>(text) else {
                    continue;
                };
                if val.get("type").and_then(Value::as_str) == Some("ANSWER")
                    && val.get("seqNum").and_then(Value::as_u64) == Some(seq_num as u64)
                {
                    break val;
                }
            }
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            Ok(Err(broadcast::error::RecvError::Closed)) => {
                bail!("Chromecast closed connection during mirroring handshake");
            }
            Err(_) => bail!("timed out waiting for Chromecast mirroring ANSWER"),
        }
    };

    let parsed = parse_answer_json(&answer_msg)?;
    let video_rx_ssrc = parsed
        .receiver_ssrc_for(0)
        .ok_or_else(|| anyhow!("Chromecast rejected H.264 video stream in mirroring ANSWER"))?;
    let audio = if cfg.enable_audio {
        parsed.receiver_ssrc_for(1).map(|rx_ssrc| NegotiatedStream {
            sender_ssrc: audio_ssrc,
            receiver_ssrc: rx_ssrc,
            payload_type: RTP_PT_AUDIO,
            timebase: 48_000,
            aes_key: audio_key,
            aes_iv_mask: audio_iv,
        })
    } else {
        None
    };

    info!(
        "Chromecast mirroring negotiated: udp_port={} video_ssrc={}->{} audio={} target_delay={}ms",
        parsed.udp_port,
        video_ssrc,
        video_rx_ssrc,
        audio.is_some(),
        target_delay
    );

    Ok(NegotiatedCastStreaming {
        app: app.clone(),
        udp_port: parsed.udp_port,
        video: NegotiatedStream {
            sender_ssrc: video_ssrc,
            receiver_ssrc: video_rx_ssrc,
            payload_type: RTP_PT_VIDEO,
            timebase: 90_000,
            aes_key: video_key,
            aes_iv_mask: video_iv,
        },
        audio,
        receiver_display: parsed.display_dimensions,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_offer_json(
    seq_num: u32,
    cfg: &CastStreamingConfig,
    video_ssrc: u32,
    video_key: &[u8; 16],
    video_iv: &[u8; 16],
    audio_ssrc: u32,
    audio_key: &[u8; 16],
    audio_iv: &[u8; 16],
) -> Value {
    let target_delay = cfg.target_delay_ms.clamp(10, 1000);
    let mut streams = vec![json!({
        "index": 0,
        "type": "video_source",
        "codecName": "h264",
        "rtpProfile": "cast",
        "rtpPayloadType": RTP_PT_VIDEO,
        "ssrc": video_ssrc,
        "maxFrameRate": format!("{}/1", cfg.fps.clamp(1, 120)),
        "timeBase": "1/90000",
        "maxBitRate": cfg.max_bitrate_bps.max(1_000_000),
        "targetDelay": target_delay,
        "aesKey": hex_encode(video_key),
        "aesIvMask": hex_encode(video_iv),
        "receiverRtcpEventLog": false,
        "channels": 1,
        "codecParameter": "",
        "rtpExtensions": ["adaptive_playout_delay"],
        "resolutions": [{
            "width": cfg.width,
            "height": cfg.height,
        }],
    })];

    if cfg.enable_audio {
        streams.push(json!({
            "index": 1,
            "type": "audio_source",
            "codecName": "opus",
            "rtpProfile": "cast",
            "rtpPayloadType": RTP_PT_AUDIO,
            "ssrc": audio_ssrc,
            "bitRate": 128000,
            "timeBase": "1/48000",
            "channels": 2,
            "targetDelay": target_delay,
            "aesKey": hex_encode(audio_key),
            "aesIvMask": hex_encode(audio_iv),
            "receiverRtcpEventLog": false,
            "codecParameter": "",
            "rtpExtensions": ["adaptive_playout_delay"],
        }));
    }

    json!({
        "type": "OFFER",
        "seqNum": seq_num,
        "offer": {
            "castMode": "mirroring",
            "supportedStreams": streams,
        }
    })
}

#[derive(Debug, Clone)]
pub struct ParsedAnswer {
    pub udp_port: u16,
    pub send_indexes: Vec<u32>,
    pub ssrcs: Vec<u32>,
    pub display_dimensions: Option<(u32, u32)>,
}

impl ParsedAnswer {
    pub fn receiver_ssrc_for(&self, stream_index: u32) -> Option<u32> {
        self.send_indexes
            .iter()
            .position(|&idx| idx == stream_index)
            .and_then(|pos| self.ssrcs.get(pos).copied())
    }
}

pub fn parse_answer_json(val: &Value) -> Result<ParsedAnswer> {
    let result = val.get("result").and_then(Value::as_str).unwrap_or("");
    if result != "ok" {
        let err = val
            .get("error")
            .map(|e| e.to_string())
            .unwrap_or_else(|| result.to_string());
        bail!("Chromecast rejected mirroring OFFER: {err}");
    }
    let ans = val
        .get("answer")
        .ok_or_else(|| anyhow!("missing 'answer' object in Chromecast ANSWER"))?;
    let udp_port = ans
        .get("udpPort")
        .and_then(Value::as_u64)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|&p| p > 0)
        .ok_or_else(|| anyhow!("missing or invalid udpPort in Chromecast ANSWER"))?;
    let send_indexes: Vec<u32> = ans
        .get("sendIndexes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
        .collect();
    let ssrcs: Vec<u32> = ans
        .get("ssrcs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
        .collect();
    if send_indexes.len() != ssrcs.len() {
        bail!(
            "mismatched sendIndexes ({}) and ssrcs ({}) in ANSWER",
            send_indexes.len(),
            ssrcs.len()
        );
    }
    let display_dimensions = ans
        .get("display")
        .and_then(|d| d.get("dimensions"))
        .and_then(|dim| {
            let w = dim.get("width")?.as_u64()? as u32;
            let h = dim.get("height")?.as_u64()? as u32;
            Some((w, h))
        });
    Ok(ParsedAnswer {
        udp_port,
        send_indexes,
        ssrcs,
        display_dimensions,
    })
}

/// Exact OpenScreen `FrameCrypto` (`AES-128-CTR` with `frame_id` XORed into `iv_mask[8..12]`).
#[derive(Debug, Clone)]
pub struct FrameCrypto {
    key: [u8; 16],
    iv_mask: [u8; 16],
}

impl FrameCrypto {
    pub fn new(key: [u8; 16], iv_mask: [u8; 16]) -> Self {
        Self { key, iv_mask }
    }

    /// Derives the 16-byte AES-CTR nonce for `frame_id` (matches OpenScreen `frame_crypto.cc`).
    pub fn nonce_for_frame(&self, frame_id: u32) -> [u8; 16] {
        let mut nonce = [0u8; 16];
        nonce[8..12].copy_from_slice(&frame_id.to_be_bytes());
        for (dst, mask) in nonce.iter_mut().zip(self.iv_mask.iter()) {
            *dst ^= mask;
        }
        nonce
    }

    /// Encrypts or decrypts `data` in-place (AES-128-CTR is symmetric).
    pub fn crypt_in_place(&self, frame_id: u32, data: &mut [u8]) {
        let nonce = self.nonce_for_frame(frame_id);
        let mut cipher = Aes128Ctr::new((&self.key).into(), (&nonce).into());
        cipher.apply_keystream(data);
    }

    /// Returns a newly allocated encrypted copy of `plaintext`.
    pub fn encrypt(&self, frame_id: u32, plaintext: &[u8]) -> Vec<u8> {
        let mut out = plaintext.to_vec();
        self.crypt_in_place(frame_id, &mut out);
        out
    }
}

/// Cast Streaming RTP packetizer (exact OpenScreen `rtp_packetizer.cc` wire format).
#[derive(Debug)]
pub struct RtpPacketizer {
    payload_type: u8,
    sender_ssrc: u32,
    max_packet_size: usize,
    seq_num: u16,
}

impl RtpPacketizer {
    pub fn new(payload_type: u8, sender_ssrc: u32, max_packet_size: usize) -> Self {
        let seq_num = rand::rng().random::<u16>();
        Self {
            payload_type: payload_type & 0x7F,
            sender_ssrc,
            max_packet_size: max_packet_size.max(BASE_HEADER_SIZE + ADAPTIVE_LATENCY_EXT_SIZE + 64),
            seq_num,
        }
    }

    pub fn max_payload_size(&self) -> usize {
        self.max_packet_size - (BASE_HEADER_SIZE + ADAPTIVE_LATENCY_EXT_SIZE)
    }

    pub fn num_packets(&self, encrypted_len: usize) -> u16 {
        let max_p = self.max_payload_size();
        let count = encrypted_len.div_ceil(max_p).max(1);
        count.min(u16::MAX as usize) as u16
    }

    /// Builds packet `packet_id` of an already-encrypted frame.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_packet(
        &mut self,
        encrypted_frame: &[u8],
        frame_id: u32,
        ref_frame_id: u32,
        rtp_timestamp: u32,
        is_keyframe: bool,
        packet_id: u16,
        new_playout_delay_ms: Option<u16>,
        out: &mut Vec<u8>,
    ) {
        let num_packets = self.num_packets(encrypted_frame.len());
        let is_last = packet_id + 1 >= num_packets;
        let max_p = self.max_payload_size();
        let start = (packet_id as usize) * max_p;
        let end = if is_last {
            encrypted_frame.len()
        } else {
            (start + max_p).min(encrypted_frame.len())
        };
        let chunk = if start <= encrypted_frame.len() {
            &encrypted_frame[start..end]
        } else {
            &[]
        };

        let delay_ext = if packet_id == 0 {
            new_playout_delay_ms.filter(|&d| d > 0)
        } else {
            None
        };

        out.clear();
        out.reserve(
            BASE_HEADER_SIZE
                + if delay_ext.is_some() {
                    ADAPTIVE_LATENCY_EXT_SIZE
                } else {
                    0
                }
                + chunk.len(),
        );

        // 12-byte RTP header
        out.push(RTP_REQUIRED_FIRST_BYTE);
        out.push((if is_last { RTP_MARKER_BIT } else { 0 }) | self.payload_type);
        out.extend_from_slice(&self.seq_num.to_be_bytes());
        self.seq_num = self.seq_num.wrapping_add(1);
        out.extend_from_slice(&rtp_timestamp.to_be_bytes());
        out.extend_from_slice(&self.sender_ssrc.to_be_bytes());

        // 7-byte Cast header
        let mut flags = CAST_HAS_REF_FRAME_ID_BIT;
        if is_keyframe {
            flags |= CAST_KEYFRAME_BIT;
        }
        if delay_ext.is_some() {
            flags |= 1; // 1 extension follows
        }
        out.push(flags);
        out.push((frame_id & 0xFF) as u8);
        out.extend_from_slice(&packet_id.to_be_bytes());
        out.extend_from_slice(&(num_packets - 1).to_be_bytes());
        out.push((ref_frame_id & 0xFF) as u8);

        // Optional 4-byte Adaptive Latency extension
        if let Some(delay_ms) = delay_ext {
            let ext_hdr: u16 = (ADAPTIVE_LATENCY_EXT_TYPE << 10) | 2u16;
            out.extend_from_slice(&ext_hdr.to_be_bytes());
            out.extend_from_slice(&delay_ms.to_be_bytes());
        }

        out.extend_from_slice(chunk);
    }
}

/// Parsed Cast RTP packet (used by unit tests and receiver verification).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCastRtpPacket<'a> {
    pub marker: bool,
    pub payload_type: u8,
    pub seq_num: u16,
    pub rtp_timestamp: u32,
    pub sender_ssrc: u32,
    pub is_keyframe: bool,
    pub frame_id_low8: u8,
    pub packet_id: u16,
    pub max_packet_id: u16,
    pub ref_frame_id_low8: Option<u8>,
    pub new_playout_delay_ms: Option<u16>,
    pub payload: &'a [u8],
}

pub fn parse_cast_rtp_packet(pkt: &[u8]) -> Result<ParsedCastRtpPacket<'_>> {
    if pkt.len() < 18 {
        bail!("Cast RTP packet too short ({} bytes)", pkt.len());
    }
    if pkt[0] != RTP_REQUIRED_FIRST_BYTE {
        bail!("unexpected RTP first byte 0x{:02x}", pkt[0]);
    }
    let marker = (pkt[1] & RTP_MARKER_BIT) != 0;
    let payload_type = pkt[1] & 0x7F;
    let seq_num = u16::from_be_bytes([pkt[2], pkt[3]]);
    let rtp_timestamp = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
    let sender_ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);

    let flags = pkt[12];
    let is_keyframe = (flags & CAST_KEYFRAME_BIT) != 0;
    let has_ref = (flags & CAST_HAS_REF_FRAME_ID_BIT) != 0;
    let ext_count = (flags & CAST_EXT_COUNT_MASK) as usize;
    let frame_id_low8 = pkt[13];
    let packet_id = u16::from_be_bytes([pkt[14], pkt[15]]);
    let max_packet_id = u16::from_be_bytes([pkt[16], pkt[17]]);

    let mut pos = 18;
    let ref_frame_id_low8 = if has_ref {
        if pos >= pkt.len() {
            bail!("truncated reference frame ID");
        }
        let v = pkt[pos];
        pos += 1;
        Some(v)
    } else {
        None
    };

    let mut new_playout_delay_ms = None;
    for _ in 0..ext_count {
        if pos + 2 > pkt.len() {
            bail!("truncated Cast RTP extension header");
        }
        let ext_hdr = u16::from_be_bytes([pkt[pos], pkt[pos + 1]]);
        pos += 2;
        let ext_type = ext_hdr >> 10;
        let ext_len = (ext_hdr & 0x03FF) as usize;
        if pos + ext_len > pkt.len() {
            bail!("truncated Cast RTP extension data");
        }
        if ext_type == ADAPTIVE_LATENCY_EXT_TYPE && ext_len == 2 {
            new_playout_delay_ms = Some(u16::from_be_bytes([pkt[pos], pkt[pos + 1]]));
        }
        pos += ext_len;
    }

    Ok(ParsedCastRtpPacket {
        marker,
        payload_type,
        seq_num,
        rtp_timestamp,
        sender_ssrc,
        is_keyframe,
        frame_id_low8,
        packet_id,
        max_packet_id,
        ref_frame_id_low8,
        new_playout_delay_ms,
        payload: &pkt[pos..],
    })
}

/// Builds a 28-byte RTCP Sender Report (`PT=200`) mapping wallclock NTP time to RTP timestamp.
pub fn build_rtcp_sender_report(
    sender_ssrc: u32,
    rtp_timestamp: u32,
    packet_count: u32,
    octet_count: u32,
) -> [u8; 28] {
    let ntp = current_ntp_timestamp();
    let mut pkt = [0u8; 28];
    pkt[0] = 0x80; // V=2, P=0, RC=0
    pkt[1] = RTCP_PT_SR;
    // Length in 32-bit words minus 1: (28 / 4) - 1 = 6
    pkt[2..4].copy_from_slice(&6u16.to_be_bytes());
    pkt[4..8].copy_from_slice(&sender_ssrc.to_be_bytes());
    pkt[8..16].copy_from_slice(&ntp.to_be_bytes());
    pkt[16..20].copy_from_slice(&rtp_timestamp.to_be_bytes());
    pkt[20..24].copy_from_slice(&packet_count.to_be_bytes());
    pkt[24..28].copy_from_slice(&octet_count.to_be_bytes());
    pkt
}

/// 64-bit NTP timestamp (seconds since 1900-01-01 in upper 32 bits, fractional seconds in lower 32).
fn current_ntp_timestamp() -> u64 {
    const NTP_UNIX_EPOCH_DELTA: u64 = 2_208_988_800;
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = dur.as_secs().wrapping_add(NTP_UNIX_EPOCH_DELTA);
    let frac = ((dur.subsec_nanos() as u64) << 32) / 1_000_000_000;
    (secs << 32) | (frac & 0xFFFF_FFFF)
}

/// Packet-level retransmission request parsed from Cast RTCP Feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PacketNack {
    pub frame_id_low8: u8,
    /// Specific missing packet ID, or `None` when `0xFFFF` (all packets of the frame lost).
    pub packet_id: Option<u16>,
}

/// Feedback parsed from an incoming compound RTCP datagram from the Chromecast.
#[derive(Debug, Clone, Default)]
pub struct CastRtcpFeedback {
    pub media_ssrc: u32,
    pub pli_requested: bool,
    pub checkpoint_frame_id_low8: Option<u8>,
    pub playout_delay_ms: Option<u16>,
    pub nacks: Vec<PacketNack>,
}

/// Parses a compound RTCP packet for Cast Feedback (`PT=206 FMT=15 "CAST"`) and PLI (`PT=206 FMT=1`).
pub fn parse_compound_rtcp(mut buf: &[u8]) -> Vec<CastRtcpFeedback> {
    let mut out = Vec::new();
    while buf.len() >= 4 {
        let first = buf[0];
        if (first >> 6) != 2 {
            break;
        }
        let fmt = first & 0x1F;
        let pt = buf[1];
        let words = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        let pkt_len = (words + 1) * 4;
        if pkt_len > buf.len() || pkt_len < 4 {
            break;
        }
        let payload = &buf[4..pkt_len];
        buf = &buf[pkt_len..];

        if pt != RTCP_PT_PSFB || payload.len() < 8 {
            continue;
        }
        let media_ssrc = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        if fmt == RTCP_FMT_PLI {
            out.push(CastRtcpFeedback {
                media_ssrc,
                pli_requested: true,
                ..Default::default()
            });
            continue;
        }
        if fmt == RTCP_FMT_CAST && payload.len() >= 16 {
            let magic = u32::from_be_bytes([payload[8], payload[9], payload[10], payload[11]]);
            if magic != RTCP_CAST_MAGIC {
                continue;
            }
            let ckpt = payload[12];
            let num_losses = payload[13] as usize;
            let delay_ms = u16::from_be_bytes([payload[14], payload[15]]);
            let mut nacks = Vec::new();
            let mut pos = 16;
            for _ in 0..num_losses {
                if pos + 4 > payload.len() {
                    break;
                }
                let fid_low8 = payload[pos];
                let pid = u16::from_be_bytes([payload[pos + 1], payload[pos + 2]]);
                let bitvec = payload[pos + 3];
                pos += 4;
                if pid == ALL_PACKETS_LOST {
                    nacks.push(PacketNack {
                        frame_id_low8: fid_low8,
                        packet_id: None,
                    });
                } else {
                    nacks.push(PacketNack {
                        frame_id_low8: fid_low8,
                        packet_id: Some(pid),
                    });
                    for bit in 0..8u16 {
                        if (bitvec & (1 << bit)) != 0 {
                            nacks.push(PacketNack {
                                frame_id_low8: fid_low8,
                                packet_id: Some(pid.wrapping_add(1 + bit)),
                            });
                        }
                    }
                }
            }
            out.push(CastRtcpFeedback {
                media_ssrc,
                pli_requested: false,
                checkpoint_frame_id_low8: Some(ckpt),
                playout_delay_ms: Some(delay_ms),
                nacks,
            });
        }
    }
    out
}

struct CachedFrame {
    frame_id: u32,
    ref_frame_id: u32,
    rtp_timestamp: u32,
    is_keyframe: bool,
    encrypted: Vec<u8>,
}

struct StreamSender {
    sender_ssrc: u32,
    crypto: FrameCrypto,
    packetizer: RtpPacketizer,
    next_frame_id: u32,
    last_frame_id: u32,
    packet_count: u32,
    octet_count: u32,
    cache: VecDeque<CachedFrame>,
    max_cache: usize,
    pending_playout_delay_ms: Option<u16>,
    pkt_buf: Vec<u8>,
}

impl StreamSender {
    fn new(stream: &NegotiatedStream, max_cache: usize, initial_delay_ms: u16) -> Self {
        Self {
            sender_ssrc: stream.sender_ssrc,
            crypto: FrameCrypto::new(stream.aes_key, stream.aes_iv_mask),
            packetizer: RtpPacketizer::new(
                stream.payload_type,
                stream.sender_ssrc,
                DEFAULT_MAX_RTP_PACKET_SIZE,
            ),
            next_frame_id: 0,
            last_frame_id: 0,
            packet_count: 0,
            octet_count: 0,
            cache: VecDeque::with_capacity(max_cache),
            max_cache,
            pending_playout_delay_ms: Some(initial_delay_ms),
            pkt_buf: Vec::with_capacity(DEFAULT_MAX_RTP_PACKET_SIZE),
        }
    }

    fn send_frame(
        &mut self,
        sock: &UdpSocket,
        plaintext: &[u8],
        rtp_ts: u32,
        is_keyframe: bool,
        pacing_us: u64,
    ) -> Result<usize> {
        // Frames smaller than ~11 KB (8 RTP packets) fire immediately with zero sleep.
        // Larger frames pace in 4-packet micro-batches against a wall-clock deadline so
        // huge IDR / scene-change bursts never disable pacing or overshoot `pacing_us`.
        const MIN_PACED_PACKETS: u16 = 8;
        const PACING_BATCH_PACKETS: u16 = 4;

        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        let ref_frame_id = if is_keyframe || frame_id == 0 {
            frame_id
        } else {
            self.last_frame_id
        };
        self.last_frame_id = frame_id;

        let encrypted = self.crypto.encrypt(frame_id, plaintext);
        let num_packets = self.packetizer.num_packets(encrypted.len());
        let delay_ext = if is_keyframe {
            self.pending_playout_delay_ms.take()
        } else {
            None
        };

        let pace_active = pacing_us > 0 && num_packets >= MIN_PACED_PACKETS;
        let pace_start = pace_active.then(Instant::now);
        let mut bytes_sent = 0usize;
        for pid in 0..num_packets {
            self.packetizer.generate_packet(
                &encrypted,
                frame_id,
                ref_frame_id,
                rtp_ts,
                is_keyframe,
                pid,
                delay_ext,
                &mut self.pkt_buf,
            );
            let n = send_udp_with_retry(sock, &self.pkt_buf).context("UDP send Cast RTP")?;
            bytes_sent += n;
            self.packet_count = self.packet_count.wrapping_add(1);
            self.octet_count = self.octet_count.wrapping_add(self.pkt_buf.len() as u32);
            if let Some(start) = pace_start {
                let sent = pid + 1;
                if sent < num_packets && (sent % PACING_BATCH_PACKETS == 0) {
                    let target_us = (pacing_us * sent as u64) / (num_packets as u64);
                    let elapsed_us = start.elapsed().as_micros() as u64;
                    if let Some(rem) = target_us.checked_sub(elapsed_us)
                        && rem >= 50
                    {
                        std::thread::sleep(Duration::from_micros(rem));
                    }
                }
            }
        }

        if self.cache.len() >= self.max_cache {
            self.cache.pop_front();
        }
        self.cache.push_back(CachedFrame {
            frame_id,
            ref_frame_id,
            rtp_timestamp: rtp_ts,
            is_keyframe,
            encrypted,
        });
        Ok(bytes_sent)
    }

    fn retransmit_nacks(&mut self, sock: &UdpSocket, nacks: &[PacketNack]) -> u64 {
        let mut count = 0u64;
        for nack in nacks {
            let Some(frame) = self
                .cache
                .iter()
                .rev()
                .find(|f| (f.frame_id & 0xFF) as u8 == nack.frame_id_low8)
            else {
                continue;
            };
            let num_packets = self.packetizer.num_packets(frame.encrypted.len());
            let range = match nack.packet_id {
                Some(pid) if pid < num_packets => pid..=pid,
                None => 0..=(num_packets.saturating_sub(1)),
                _ => continue,
            };
            for pid in range {
                self.packetizer.generate_packet(
                    &frame.encrypted,
                    frame.frame_id,
                    frame.ref_frame_id,
                    frame.rtp_timestamp,
                    frame.is_keyframe,
                    pid,
                    None,
                    &mut self.pkt_buf,
                );
                if send_udp_with_retry(sock, &self.pkt_buf).is_ok() {
                    count += 1;
                }
            }
        }
        count
    }

    fn send_sr(&self, sock: &UdpSocket, rtp_ts: u32) {
        let sr = build_rtcp_sender_report(
            self.sender_ssrc,
            rtp_ts,
            self.packet_count,
            self.octet_count,
        );
        let _ = sock.send(&sr);
    }
}

/// Summary returned by `CastStreamingSender::poll_rtcp_feedback`.
#[derive(Debug, Default, Clone, Copy)]
pub struct FeedbackSummary {
    pub pli_requested: bool,
    pub retransmitted_packets: u64,
    pub feedback_packets: u64,
    pub receiver_playout_delay_ms: Option<u16>,
}

/// Real-time UDP Cast Streaming RTP/RTCP media sender (video + optional Opus audio).
pub struct CastStreamingSender {
    sock: UdpSocket,
    video: StreamSender,
    audio: Option<StreamSender>,
    last_sr_sent: Instant,
    rx_buf: [u8; 2048],
}

impl CastStreamingSender {
    pub fn connect(
        receiver_ip: IpAddr,
        negotiated: &NegotiatedCastStreaming,
        target_delay_ms: u32,
        enable_qos_dscp: bool,
    ) -> Result<Self> {
        let domain = if receiver_ip.is_ipv4() {
            Domain::IPV4
        } else {
            Domain::IPV6
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
        let _ = sock.set_send_buffer_size(4 * 1024 * 1024);
        let _ = sock.set_recv_buffer_size(512 * 1024);
        if enable_qos_dscp && receiver_ip.is_ipv4() {
            // DSCP AF41 (0x88) -> Wi-Fi WMM Video priority queue
            let _ = sock.set_tos(0x88);
        }
        let bind_addr = match receiver_ip {
            IpAddr::V4(_) => SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            IpAddr::V6(_) => SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
        };
        sock.bind(&bind_addr.into())?;
        sock.connect(&SocketAddr::new(receiver_ip, negotiated.udp_port).into())?;
        sock.set_nonblocking(true)?;

        let delay_u16 = target_delay_ms.clamp(10, 1000) as u16;
        let video = StreamSender::new(&negotiated.video, 40, delay_u16);
        let audio = negotiated
            .audio
            .as_ref()
            .map(|a| StreamSender::new(a, 64, delay_u16));

        Ok(Self {
            sock: sock.into(),
            video,
            audio,
            last_sr_sent: Instant::now() - Duration::from_secs(1),
            rx_buf: [0u8; 2048],
        })
    }

    pub fn has_audio(&self) -> bool {
        self.audio.is_some()
    }

    pub fn send_video_frame(
        &mut self,
        annexb_data: &[u8],
        rtp_ts_90k: u32,
        is_keyframe: bool,
        pacing_us: u64,
    ) -> Result<usize> {
        self.video
            .send_frame(&self.sock, annexb_data, rtp_ts_90k, is_keyframe, pacing_us)
    }

    pub fn send_audio_frame(&mut self, opus_data: &[u8], rtp_ts_48k: u32) -> Result<usize> {
        let Some(audio) = self.audio.as_mut() else {
            return Ok(0);
        };
        audio.send_frame(&self.sock, opus_data, rtp_ts_48k, true, 0)
    }

    /// Sends RTCP Sender Reports (~every 250 ms) so the Chromecast aligns A/V timestamps.
    pub fn maybe_send_sender_reports(&mut self, video_rtp_ts: u32, audio_rtp_ts: u32) {
        if self.last_sr_sent.elapsed() < Duration::from_millis(250) {
            return;
        }
        self.last_sr_sent = Instant::now();
        self.video.send_sr(&self.sock, video_rtp_ts);
        if let Some(audio) = &self.audio {
            audio.send_sr(&self.sock, audio_rtp_ts);
        }
    }

    /// Non-blocking drain of receiver RTCP packets: retransmits NACKed packets and detects PLI.
    pub fn poll_rtcp_feedback(&mut self) -> FeedbackSummary {
        let mut summary = FeedbackSummary::default();
        loop {
            match self.sock.recv(&mut self.rx_buf) {
                Ok(n) if n >= 4 => {
                    summary.feedback_packets += 1;
                    let feedbacks = parse_compound_rtcp(&self.rx_buf[..n]);
                    for fb in feedbacks {
                        if fb.media_ssrc == self.video.sender_ssrc {
                            if let Some(d) = fb.playout_delay_ms {
                                summary.receiver_playout_delay_ms = Some(d);
                            }
                            if fb.pli_requested {
                                summary.pli_requested = true;
                            }
                            if !fb.nacks.is_empty() {
                                let sent = self.video.retransmit_nacks(&self.sock, &fb.nacks);
                                summary.retransmitted_packets += sent;
                                debug!(
                                    "Cast video NACK: retransmitted {} packets (ckpt={:?})",
                                    sent, fb.checkpoint_frame_id_low8
                                );
                            }
                        } else if let Some(audio) = self.audio.as_mut()
                            && fb.media_ssrc == audio.sender_ssrc
                            && !fb.nacks.is_empty()
                        {
                            summary.retransmitted_packets +=
                                audio.retransmit_nacks(&self.sock, &fb.nacks);
                        }
                    }
                }
                _ => break,
            }
        }
        summary
    }
}

fn send_udp_with_retry(sock: &UdpSocket, buf: &[u8]) -> std::io::Result<usize> {
    for attempt in 0..20 {
        match sock.send(buf) {
            Ok(n) => return Ok(n),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) && attempt + 1 < 20 =>
            {
                std::thread::sleep(Duration::from_micros(250));
            }
            Err(e) => return Err(e),
        }
    }
    sock.send(buf)
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0F) as usize] as char);
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_crypto_nonce_matches_openscreen_layout_and_roundtrips() {
        let key = [0x01u8; 16];
        let iv_mask = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD,
            0xEE, 0xFF,
        ];
        let crypto = FrameCrypto::new(key, iv_mask);
        let nonce = crypto.nonce_for_frame(0x12345678);
        // Bytes 0..8 and 12..16 equal iv_mask; bytes 8..12 are iv_mask ^ frame_id_be
        assert_eq!(&nonce[..8], &iv_mask[..8]);
        assert_eq!(
            &nonce[8..12],
            &[0x88 ^ 0x12, 0x99 ^ 0x34, 0xAA ^ 0x56, 0xBB ^ 0x78]
        );
        assert_eq!(&nonce[12..16], &iv_mask[12..16]);

        let plain: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut enc = crypto.encrypt(42, &plain);
        assert_ne!(enc, plain);
        crypto.crypt_in_place(42, &mut enc);
        assert_eq!(enc, plain);
    }

    #[test]
    fn rtp_packetizer_fragments_and_parses_with_adaptive_latency() {
        let mut p = RtpPacketizer::new(RTP_PT_VIDEO, 0xAABBCCDD, 1440);
        let payload = vec![0x5Au8; 3200];
        let num = p.num_packets(payload.len());
        assert_eq!(num, 3);

        let mut reassembled = Vec::new();
        let mut buf = Vec::new();
        for pid in 0..num {
            p.generate_packet(&payload, 7, 7, 90_000, true, pid, Some(120), &mut buf);
            let parsed = parse_cast_rtp_packet(&buf).unwrap();
            assert_eq!(parsed.payload_type, RTP_PT_VIDEO);
            assert_eq!(parsed.sender_ssrc, 0xAABBCCDD);
            assert!(parsed.is_keyframe);
            assert_eq!(parsed.frame_id_low8, 7);
            assert_eq!(parsed.ref_frame_id_low8, Some(7));
            assert_eq!(parsed.packet_id, pid);
            assert_eq!(parsed.max_packet_id, num - 1);
            assert_eq!(parsed.marker, pid == num - 1);
            assert_eq!(parsed.new_playout_delay_ms, if pid == 0 { Some(120) } else { None });
            reassembled.extend_from_slice(parsed.payload);
        }
        assert_eq!(reassembled, payload);
    }

    #[test]
    fn parses_cast_rtcp_feedback_nacks_and_pli() {
        // Compound RTCP: Cast Feedback (PT=206, FMT=15) + PLI (PT=206, FMT=1)
        let mut pkt = Vec::new();
        // Cast feedback: 4-byte header + 4 rx_ssrc + 4 media_ssrc + 4 "CAST" + 4 ckpt/losses/delay + 4 loss word = 24 bytes (words=5)
        pkt.extend_from_slice(&[0x80 | RTCP_FMT_CAST, RTCP_PT_PSFB, 0, 5]);
        pkt.extend_from_slice(&0x11112222u32.to_be_bytes());
        pkt.extend_from_slice(&0xAABBCCDDu32.to_be_bytes());
        pkt.extend_from_slice(b"CAST");
        pkt.extend_from_slice(&[10, 1, 0, 120]); // ckpt=10, 1 loss field, delay=120ms
        pkt.extend_from_slice(&[11, 0, 2, 0b0000_0101]); // frame 11: pid 2, plus bit 0 (pid 3) and bit 2 (pid 5)
        // PLI: 12 bytes (words=2)
        pkt.extend_from_slice(&[0x80 | RTCP_FMT_PLI, RTCP_PT_PSFB, 0, 2]);
        pkt.extend_from_slice(&0x11112222u32.to_be_bytes());
        pkt.extend_from_slice(&0xAABBCCDDu32.to_be_bytes());

        let fbs = parse_compound_rtcp(&pkt);
        assert_eq!(fbs.len(), 2);
        assert_eq!(fbs[0].media_ssrc, 0xAABBCCDD);
        assert_eq!(fbs[0].checkpoint_frame_id_low8, Some(10));
        assert_eq!(fbs[0].playout_delay_ms, Some(120));
        let pids: Vec<Option<u16>> = fbs[0].nacks.iter().map(|n| n.packet_id).collect();
        assert_eq!(pids, vec![Some(2), Some(3), Some(5)]);
        assert!(fbs[1].pli_requested);
    }

    #[test]
    fn builds_offer_and_parses_answer() {
        let cfg = CastStreamingConfig::default();
        let offer = build_offer_json(
            1,
            &cfg,
            1001,
            &[0xAA; 16],
            &[0xBB; 16],
            1002,
            &[0xCC; 16],
            &[0xDD; 16],
        );
        assert_eq!(offer["type"], "OFFER");
        assert_eq!(offer["offer"]["castMode"], "mirroring");
        assert_eq!(offer["offer"]["supportedStreams"][0]["codecName"], "h264");
        assert_eq!(offer["offer"]["supportedStreams"][0]["rtpPayloadType"], 96);
        assert_eq!(offer["offer"]["supportedStreams"][1]["codecName"], "opus");
        assert_eq!(offer["offer"]["supportedStreams"][1]["rtpPayloadType"], 127);

        let answer = json!({
            "type": "ANSWER",
            "seqNum": 1,
            "result": "ok",
            "answer": {
                "udpPort": 23456,
                "sendIndexes": [0, 1],
                "ssrcs": [5001, 5002],
                "display": { "dimensions": { "width": 1920, "height": 1080 } }
            }
        });
        let parsed = parse_answer_json(&answer).unwrap();
        assert_eq!(parsed.udp_port, 23456);
        assert_eq!(parsed.receiver_ssrc_for(0), Some(5001));
        assert_eq!(parsed.receiver_ssrc_for(1), Some(5002));
        assert_eq!(parsed.display_dimensions, Some((1920, 1080)));
    }

    #[test]
    fn cast_streaming_sender_encrypts_fragments_and_retransmits_on_nack_and_pli() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        rx_sock.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let udp_port = rx_sock.local_addr().unwrap().port();

        let key = [0x42u8; 16];
        let iv = [0x24u8; 16];
        let neg = NegotiatedCastStreaming {
            app: RunningApp {
                app_id: APP_CHROME_MIRRORING.into(),
                session_id: "s".into(),
                transport_id: "t".into(),
                display_name: "Chrome Mirroring".into(),
                namespaces: vec![NS_WEBRTC.into()],
            },
            udp_port,
            video: NegotiatedStream {
                sender_ssrc: 0x10203040,
                receiver_ssrc: 0x50607080,
                payload_type: RTP_PT_VIDEO,
                timebase: 90_000,
                aes_key: key,
                aes_iv_mask: iv,
            },
            audio: None,
            receiver_display: Some((1920, 1080)),
        };

        let mut sender =
            CastStreamingSender::connect(IpAddr::V4(Ipv4Addr::LOCALHOST), &neg, 120, false).unwrap();

        // Send a multi-packet IDR frame
        let plaintext: Vec<u8> = (0..3500u32).map(|i| (i % 253) as u8).collect();
        sender.send_video_frame(&plaintext, 90_000, true, 0).unwrap();

        // Receive all 3 packets, verify headers, reassemble & decrypt
        let mut buf = [0u8; 2048];
        let mut encrypted = Vec::new();
        let mut sender_addr = None;
        for expected_pid in 0..3u16 {
            let (n, src) = rx_sock.recv_from(&mut buf).unwrap();
            sender_addr = Some(src);
            let pkt = parse_cast_rtp_packet(&buf[..n]).unwrap();
            assert_eq!(pkt.frame_id_low8, 0);
            assert_eq!(pkt.packet_id, expected_pid);
            assert_eq!(pkt.max_packet_id, 2);
            assert!(pkt.is_keyframe);
            encrypted.extend_from_slice(pkt.payload);
        }
        let crypto = FrameCrypto::new(key, iv);
        crypto.crypt_in_place(0, &mut encrypted);
        assert_eq!(encrypted, plaintext);

        // Send compound RTCP with Cast NACK for frame 0 packet 1 + PLI
        let mut rtcp = Vec::new();
        rtcp.extend_from_slice(&[0x80 | RTCP_FMT_CAST, RTCP_PT_PSFB, 0, 5]);
        rtcp.extend_from_slice(&0x50607080u32.to_be_bytes());
        rtcp.extend_from_slice(&0x10203040u32.to_be_bytes());
        rtcp.extend_from_slice(b"CAST");
        rtcp.extend_from_slice(&[0xFF, 1, 0, 120]);
        rtcp.extend_from_slice(&[0, 0, 1, 0]); // frame 0, packet 1
        rtcp.extend_from_slice(&[0x80 | RTCP_FMT_PLI, RTCP_PT_PSFB, 0, 2]);
        rtcp.extend_from_slice(&0x50607080u32.to_be_bytes());
        rtcp.extend_from_slice(&0x10203040u32.to_be_bytes());
        rx_sock.send_to(&rtcp, sender_addr.unwrap()).unwrap();

        // Give loopback a brief moment, then poll feedback
        std::thread::sleep(Duration::from_millis(10));
        let fb = sender.poll_rtcp_feedback();
        assert!(fb.pli_requested);
        assert_eq!(fb.retransmitted_packets, 1);

        // Verify the retransmitted packet is indeed frame 0, packet 1
        let (n, _) = rx_sock.recv_from(&mut buf).unwrap();
        let retx = parse_cast_rtp_packet(&buf[..n]).unwrap();
        assert_eq!(retx.frame_id_low8, 0);
        assert_eq!(retx.packet_id, 1);
    }

    #[test]
    fn large_frame_micro_batch_pacing_stays_active_above_70_packets() {
        let rx_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        let rx_port = rx_sock.local_addr().unwrap().port();
        let neg = NegotiatedCastStreaming {
            app: RunningApp {
                app_id: APP_CHROME_MIRRORING.into(),
                session_id: "s".into(),
                transport_id: "t".into(),
                display_name: "Chrome Mirroring".into(),
                namespaces: vec![NS_WEBRTC.into()],
            },
            udp_port: rx_port,
            video: NegotiatedStream {
                sender_ssrc: 1,
                receiver_ssrc: 2,
                payload_type: RTP_PT_VIDEO,
                timebase: 90_000,
                aes_key: [0x11; 16],
                aes_iv_mask: [0x22; 16],
            },
            audio: None,
            receiver_display: None,
        };
        let mut sender =
            CastStreamingSender::connect(IpAddr::V4(Ipv4Addr::LOCALHOST), &neg, 20, false).unwrap();
        // ~150 KB (~105 RTP packets): previously bypassed pacing because 3500/105 < 50 us.
        let big_frame = vec![0x5Au8; 150_000];
        let t0 = Instant::now();
        sender.send_video_frame(&big_frame, 90_000, true, 4_000).unwrap();
        let elapsed = t0.elapsed();
        assert!(
            elapsed >= Duration::from_millis(2),
            "expected large frame to be paced (~4ms), took {:?}",
            elapsed
        );
    }
}
