//! Zero-allocation RFC 2250 / WFD RTP/UDP Packetizer & Microsecond Smooth Pacer.
//!
//! Why this beats GStreamer `rtpmp2tpay ! udpsink`:
//! 1. Packs exactly 7 TS packets (1316 bytes) per RTP datagram -> NEVER exceeds 1500 MTU.
//! 2. Flushes partial RTP datagrams immediately at frame boundaries (saves up to 16ms on P-frames!).
//! 3. Smoothly paces large I-frame bursts over a configurable microsecond window (e.g. 3.5 ms) so
//!    Wi-Fi driver TX queues and TV receiver buffers NEVER overflow or drop packets.
//! 4. Sets `IP_TOS = 0x88` (DSCP AF41 -> Wi-Fi 802.11e WMM `AC_VI` Video priority) + 4 MB `SO_SNDBUF`.

use crate::mpegts::TS_PACKET_SIZE;
use anyhow::{Context, Result};
use corpeti_core::AtomicPipelineMetrics;
use socket2::{Domain, Protocol, Socket, Type};
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub const RTP_HEADER_SIZE: usize = 12;
pub const RTP_PAYLOAD_TYPE_MP2T: u8 = 33;
pub const MAX_TS_PER_RTP: usize = 7;
pub const MAX_RTP_PACKET_SIZE: usize = RTP_HEADER_SIZE + MAX_TS_PER_RTP * TS_PACKET_SIZE; // 1328 bytes

/// DSCP AF41 (`0x88` = TOS 136 -> 802.11e WMM Video Access Category `AC_VI`).
pub const DSCP_AF41_WMM_VIDEO: u32 = 0x88;

/// Tuning knobs for the RTP/UDP smooth packet pacer.
#[derive(Debug, Clone, Copy)]
pub struct PacerConfig {
    /// Spread I-frame packets over at most this many microseconds (e.g. 3500 µs on Linux, 14000 µs on Android).
    pub iframe_pacing_us: u64,
    /// Spread P-frame packets over at most this many microseconds (e.g. 800 µs on Linux, 6000 µs on Android).
    pub pframe_pacing_us: u64,
    /// Target peak burst rate in Mbps (bytes/µs = mbps/8). Defaults to 120 Mbps for desktop NICs;
    /// mobile Wi-Fi uses ~35–45 Mbps to avoid overflowing phone/router TX queues on large IDRs.
    pub max_burst_mbps: u32,
    /// Number of RTP packets to send back-to-back per burst before pacing sleep.
    /// `1` paces every packet smoothly (ideal for desktop NICs); `8` on mobile Wi-Fi lets
    /// 802.11ax/be chips pack packets into a single hardware Block-Ack A-MPDU train, cutting
    /// wireless TX drops dramatically.
    pub batch_packets: usize,
    /// Enable DSCP AF41 / WMM Video QoS marking.
    pub enable_qos_dscp: bool,
    /// Socket send buffer size in bytes.
    pub sndbuf_bytes: usize,
}

impl Default for PacerConfig {
    fn default() -> Self {
        Self {
            iframe_pacing_us: 3_500,
            pframe_pacing_us: 800,
            max_burst_mbps: 120,
            batch_packets: 1,
            enable_qos_dscp: true,
            sndbuf_bytes: 4 * 1024 * 1024,
        }
    }
}

/// Decoded 12-byte RFC 3550 RTP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpPacketHeader {
    pub version: u8,
    pub payload_type: u8,
    pub marker: bool,
    pub sequence: u16,
    pub timestamp: u32,
    pub ssrc: u32,
}

impl RtpPacketHeader {
    pub fn parse(pkt: &[u8]) -> Option<(Self, &[u8])> {
        if pkt.len() < RTP_HEADER_SIZE {
            return None;
        }
        let version = pkt[0] >> 6;
        if version != 2 {
            return None;
        }
        let csrc_count = (pkt[0] & 0x0F) as usize;
        let has_ext = (pkt[0] & 0x10) != 0;
        let marker = (pkt[1] & 0x80) != 0;
        let payload_type = pkt[1] & 0x7F;
        let sequence = u16::from_be_bytes([pkt[2], pkt[3]]);
        let timestamp = u32::from_be_bytes([pkt[4], pkt[5], pkt[6], pkt[7]]);
        let ssrc = u32::from_be_bytes([pkt[8], pkt[9], pkt[10], pkt[11]]);

        let mut offset = RTP_HEADER_SIZE + csrc_count * 4;
        if has_ext {
            if offset + 4 > pkt.len() {
                return None;
            }
            let ext_words = u16::from_be_bytes([pkt[offset + 2], pkt[offset + 3]]) as usize;
            offset += 4 + ext_words * 4;
        }
        if offset > pkt.len() {
            return None;
        }
        Some((
            Self {
                version,
                payload_type,
                marker,
                sequence,
                timestamp,
                ssrc,
            },
            &pkt[offset..],
        ))
    }
}

/// Audio, video and PCR share a single MPEG-TS transport clock and sequence.
struct RtpPacketizer {
    ssrc: u32,
    seq: u16,
    last_timestamp: Option<u32>,
    pkt_buf: [u8; MAX_RTP_PACKET_SIZE],
}

impl RtpPacketizer {
    fn new() -> Self {
        Self {
            ssrc: rand::random(),
            seq: rand::random(),
            last_timestamp: None,
            pkt_buf: [0; MAX_RTP_PACKET_SIZE],
        }
    }

    fn packet(&mut self, chunk: &[u8], rtp_ts_90k: u32) -> &[u8] {
        // A callback may have sent a newer audio timestamp while video was
        // being packetized. Compare in wrapping 32-bit RTP time, not with max().
        let rtp_ts_90k = match self.last_timestamp {
            Some(prev) if (rtp_ts_90k.wrapping_sub(prev) as i32) < 0 => prev,
            _ => rtp_ts_90k,
        };
        let total_len = RTP_HEADER_SIZE + chunk.len();
        self.pkt_buf[0] = 0x80; // V=2, P=0, X=0, CC=0
        self.pkt_buf[1] = RTP_PAYLOAD_TYPE_MP2T; // M=0, PT=33
        self.pkt_buf[2..4].copy_from_slice(&self.seq.to_be_bytes());
        self.pkt_buf[4..8].copy_from_slice(&rtp_ts_90k.to_be_bytes());
        self.pkt_buf[8..12].copy_from_slice(&self.ssrc.to_be_bytes());
        self.pkt_buf[RTP_HEADER_SIZE..total_len].copy_from_slice(chunk);
        self.last_timestamp = Some(rtp_ts_90k);
        self.seq = self.seq.wrapping_add(1);
        &self.pkt_buf[..total_len]
    }
}

/// High-precision RTP/UDP sender with microsecond burst pacing and WMM Video QoS.
pub struct RtpPacerSender {
    socket: UdpSocket,
    dest: SocketAddr,
    config: PacerConfig,
    packetizer: RtpPacketizer,
    metrics: Arc<AtomicPipelineMetrics>,
}

impl RtpPacerSender {
    pub fn connect(
        dest: SocketAddr,
        local_port: Option<u16>,
        config: PacerConfig,
        metrics: Arc<AtomicPipelineMetrics>,
    ) -> Result<Self> {
        let domain = match dest {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
            .context("create RTP UDP socket")?;

        let _ = sock.set_send_buffer_size(config.sndbuf_bytes);
        if config.enable_qos_dscp && dest.is_ipv4() {
            // Set IP_TOS = DSCP AF41 so Wi-Fi drivers classify frames into WMM Video (AC_VI).
            let _ = sock.set_tos(DSCP_AF41_WMM_VIDEO);
        }

        let bind_addr: SocketAddr = match dest {
            SocketAddr::V4(_) => SocketAddr::from(([0, 0, 0, 0], local_port.unwrap_or(0))),
            SocketAddr::V6(_) => SocketAddr::from(([0u16; 8], local_port.unwrap_or(0))),
        };
        sock.bind(&bind_addr.into())
            .with_context(|| format!("bind RTP UDP socket to {}", bind_addr))?;

        let std_sock: UdpSocket = sock.into();
        std_sock
            .connect(dest)
            .with_context(|| format!("connect RTP UDP socket to {}", dest))?;

        Ok(Self {
            socket: std_sock,
            dest,
            config,
            packetizer: RtpPacketizer::new(),
            metrics,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub fn dest_addr(&self) -> SocketAddr {
        self.dest
    }

    /// Sends a frame's MPEG-TS packets (exact multiple of 188 bytes) wrapped in RTP/UDP,
    /// smoothly paced using a frame-size-aware window. Returns elapsed pacing microseconds.
    pub fn send_ts_burst(&mut self, ts_bytes: &[u8], rtp_ts_90k: u32, is_idr: bool) -> Result<u64> {
        self.send_ts_burst_interleaved(ts_bytes, rtp_ts_90k, is_idr, |_| Ok(()))
    }

    /// Sends a single small MPEG-TS burst immediately with zero pacing delay (ideal for 10 ms audio
    /// and PCR heartbeat packets interleaved during large video IDR frames).
    pub fn send_ts_immediate(&mut self, ts_bytes: &[u8], rtp_ts_90k: u32) -> Result<()> {
        if ts_bytes.is_empty() {
            return Ok(());
        }
        debug_assert_eq!(ts_bytes.len() % TS_PACKET_SIZE, 0);
        let chunk_bytes = MAX_TS_PER_RTP * TS_PACKET_SIZE;
        for chunk in ts_bytes.chunks(chunk_bytes) {
            self.send_single_chunk(chunk, rtp_ts_90k)?;
        }
        Ok(())
    }

    /// Sends a video frame's MPEG-TS packets with a **frame-size-aware pacing budget** (caps burst
    /// rate around ~64 Mbps instead of 400+ Mbps spikes, bounded within available frame time) and
    /// invokes `interleave` between chunks so audio packets are NEVER delayed behind a large IDR!
    pub fn send_ts_burst_interleaved<F>(
        &mut self,
        ts_bytes: &[u8],
        rtp_ts_90k: u32,
        is_idr: bool,
        mut interleave: F,
    ) -> Result<u64>
    where
        F: FnMut(&mut Self) -> Result<()>,
    {
        if ts_bytes.is_empty() {
            return Ok(0);
        }
        debug_assert_eq!(ts_bytes.len() % TS_PACKET_SIZE, 0);

        let chunk_bytes = MAX_TS_PER_RTP * TS_PACKET_SIZE;
        let num_pkts = ts_bytes.len().div_ceil(chunk_bytes);

        // Size-aware pacing budget: spread large frames according to `max_burst_mbps`
        // (120 Mbps desktop default -> ~0.4–2 ms; 35 Mbps mobile -> up to 14 ms for 150 KB IDRs)
        // so phone Wi-Fi TX queues and TV UDP receive buffers never drop packets on IDR spikes.
        let bytes_per_us = ((self.config.max_burst_mbps.max(8) as u64) / 8).max(1);
        let size_budget_us = (ts_bytes.len() as u64) / bytes_per_us;
        let pacing_window_us = if num_pkts <= 2 {
            0
        } else if is_idr {
            size_budget_us.min(self.config.iframe_pacing_us.max(2_000))
        } else {
            size_budget_us.min(self.config.pframe_pacing_us.max(400))
        };

        let start = Instant::now();
        let batch = self.config.batch_packets.max(1);
        let interval_ns = if pacing_window_us > 0 && num_pkts > batch {
            (pacing_window_us * 1_000) / (num_pkts as u64 - 1)
        } else {
            0
        };

        for (idx, chunk) in ts_bytes.chunks(chunk_bytes).enumerate() {
            if interval_ns > 0 && idx > 0 && idx % batch == 0 {
                // Allow pending audio packets to interleave cleanly during large video frames
                if batch > 1 || idx % 2 == 0 {
                    interleave(self)?;
                }
                let target = start + Duration::from_nanos(interval_ns * idx as u64);
                precise_wait_until(target);
            }
            // MP2T timestamps describe transmission time (RFC 2250 §2.1).
            // A whole video AU can span several milliseconds and contain
            // intervening audio packets on the same SSRC.
            let elapsed_ticks = (start.elapsed().as_nanos() * 90_000 / 1_000_000_000) as u32;
            self.send_single_chunk(chunk, rtp_ts_90k.wrapping_add(elapsed_ticks))?;
        }

        let elapsed_us = start.elapsed().as_micros() as u64;
        self.metrics
            .last_pace_latency_us
            .store(elapsed_us, Ordering::Relaxed);
        Ok(elapsed_us)
    }

    #[inline]
    fn send_single_chunk(&mut self, chunk: &[u8], rtp_ts_90k: u32) -> Result<()> {
        let packet = self.packetizer.packet(chunk, rtp_ts_90k);
        match self.socket.send(packet) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                self.metrics.socket_eagain_events.fetch_add(1, Ordering::Relaxed);
                std::thread::yield_now();
                self.socket.send(packet).context("retry send RTP UDP datagram")?;
            }
            Err(e) => return Err(e).context("send RTP UDP datagram"),
        }
        self.metrics.record_rtp_packet(packet.len());
        Ok(())
    }
}

/// Hybrid sleep+spin wait for sub-millisecond RTP pacing accuracy without burning CPU.
#[inline]
fn precise_wait_until(target: Instant) {
    loop {
        let now = Instant::now();
        if now >= target {
            return;
        }
        let rem = target.duration_since(now);
        if rem > Duration::from_micros(200) {
            std::thread::sleep(rem - Duration::from_micros(150));
        } else {
            std::hint::spin_loop();
        }
    }
}

/// Simple synchronous/blocking RTP/UDP receiver used by `corpeti-sink` & benchmarks.
pub struct RtpReceiver {
    socket: UdpSocket,
    buf: Vec<u8>,
    last_seq: Option<u16>,
    pub packets_received: u64,
    pub packets_lost: u64,
    pub bytes_received: u64,
}

impl RtpReceiver {
    pub fn bind(addr: SocketAddr) -> Result<Self> {
        let domain = match addr {
            SocketAddr::V4(_) => Domain::IPV4,
            SocketAddr::V6(_) => Domain::IPV6,
        };
        let sock = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))
            .context("create RTP receiver socket")?;
        let _ = sock.set_recv_buffer_size(8 * 1024 * 1024);
        let _ = sock.set_reuse_address(true);
        sock.bind(&addr.into())
            .with_context(|| format!("bind RTP receiver to {}", addr))?;
        let std_sock: UdpSocket = sock.into();
        std_sock.set_read_timeout(Some(Duration::from_millis(200)))?;
        Ok(Self {
            socket: std_sock,
            buf: vec![0u8; 4096],
            last_seq: None,
            packets_received: 0,
            packets_lost: 0,
            bytes_received: 0,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    /// Receives one RTP datagram, updates sequence-loss counters, and returns header + MPEG-TS payload.
    pub fn recv_packet(&mut self) -> Result<Option<(RtpPacketHeader, &[u8])>> {
        let n = match self.socket.recv(&mut self.buf) {
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e).context("recv RTP UDP datagram"),
        };

        let Some((hdr, payload)) = RtpPacketHeader::parse(&self.buf[..n]) else {
            return Ok(None);
        };

        if let Some(prev) = self.last_seq {
            let expected = prev.wrapping_add(1);
            if hdr.sequence != expected {
                let gap = hdr.sequence.wrapping_sub(expected);
                if gap < 1000 {
                    self.packets_lost += gap as u64;
                }
            }
        }
        self.last_seq = Some(hdr.sequence);
        self.packets_received += 1;
        self.bytes_received += n as u64;
        Ok(Some((hdr, payload)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mpegts::MpegTsMuxer;
    use corpeti_core::AudioCodec;

    #[test]
    fn interleaved_packets_never_rewind_across_clock_and_sequence_wrap() {
        let mut packets = RtpPacketizer::new();
        packets.seq = u16::MAX - 1;
        let video = [0x47; MAX_TS_PER_RTP * TS_PACKET_SIZE];
        let audio = [0xaa; TS_PACKET_SIZE];
        let first = u32::MAX - 99;
        for (i, (data, input, expected)) in [
            (&video[..], first, first),
            (&audio[..], 25, 25),
            (&video[..], first + 50, 25), // timestamp sampled before the audio callback
            (&video[..], 19, 25),
            (&video[..], 85, 85),
        ].into_iter().enumerate() {
            let bytes = packets.packet(data, input);
            let (header, payload) = RtpPacketHeader::parse(bytes).unwrap();
            assert_eq!(header.timestamp, expected);
            assert_eq!(header.sequence, (u16::MAX - 1).wrapping_add(i as u16));
            assert_eq!(payload, data);
        }
    }

    #[test]
    fn rtp_pacer_loopback_zero_loss() {
        let mut rx = RtpReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let dest = rx.local_addr().unwrap();
        let metrics = AtomicPipelineMetrics::new_shared(18_000);
        let mut tx = RtpPacerSender::connect(
            dest,
            None,
            PacerConfig {
                iframe_pacing_us: 1_000,
                pframe_pacing_us: 200,
                max_burst_mbps: 120,
                batch_packets: 1,
                enable_qos_dscp: true,
                sndbuf_bytes: 1024 * 1024,
            },
            metrics.clone(),
        )
        .unwrap();

        let mut mux = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
        let mut ts = Vec::new();
        // Big synthetic IDR (~20 KB -> ~16 RTP packets)
        let mut big_idr = vec![0u8, 0, 0, 1, 0x65];
        big_idr.resize(20_000, 0xAB);
        mux.mux_video_au(&big_idr, 90_000, &mut ts);

        let elapsed = tx.send_ts_burst(&ts, 90_000, true).unwrap();
        assert!(elapsed >= 500, "pacer should smoothly spread burst: {}us", elapsed);

        let mut received_ts = Vec::new();
        let mut last_ts = 90_000;
        while received_ts.len() < ts.len() {
            if let Some((hdr, payload)) = rx.recv_packet().unwrap() {
                assert_eq!(hdr.payload_type, RTP_PAYLOAD_TYPE_MP2T);
                assert!(hdr.timestamp >= last_ts);
                last_ts = hdr.timestamp;
                received_ts.extend_from_slice(payload);
            } else {
                break;
            }
        }
        assert!(last_ts > 90_000, "paced packets must advance the transport clock");
        assert_eq!(received_ts, ts);
        assert_eq!(rx.packets_lost, 0);
    }

    #[test]
    fn rtp_pacer_interleaves_audio_during_large_idr() {
        let mut rx = RtpReceiver::bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let dest = rx.local_addr().unwrap();
        let metrics = AtomicPipelineMetrics::new_shared(16_000);
        let mut tx = RtpPacerSender::connect(
            dest,
            None,
            PacerConfig {
                iframe_pacing_us: 3_500,
                pframe_pacing_us: 800,
                max_burst_mbps: 120,
                batch_packets: 1,
                enable_qos_dscp: false,
                sndbuf_bytes: 1024 * 1024,
            },
            metrics,
        )
        .unwrap();

        let mut mux = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
        let mut ts = Vec::new();
        let mut big_idr = vec![0u8, 0, 0, 1, 0x65];
        big_idr.resize(40_000, 0x55);
        mux.mux_video_au(&big_idr, 90_000, &mut ts);

        // Cross zero while an earlier video frame is still being sent.
        let start = u32::MAX - 90;
        let audio = [0x47; TS_PACKET_SIZE];
        let mut interleave_calls = 0usize;
        tx.send_ts_burst_interleaved(&ts, start, true, |rtp| {
            interleave_calls += 1;
            if interleave_calls == 1 {
                rtp.send_ts_immediate(&audio, start.wrapping_add(450))?;
            }
            Ok(())
        })
        .unwrap();
        assert!(interleave_calls >= 3);
        let mut last_ts = start;
        let packet_count = ts.len().div_ceil(MAX_TS_PER_RTP * TS_PACKET_SIZE) + 1;
        for i in 0..packet_count {
            let (header, bytes) = rx.recv_packet().unwrap().expect("missing packet");
            if i == 2 {
                assert_eq!(bytes, &audio);
                assert!(header.timestamp < start, "RTP clock should have wrapped");
            }
            assert!((header.timestamp.wrapping_sub(last_ts) as i32) >= 0);
            last_ts = header.timestamp;
        }
        assert_eq!(rx.packets_lost, 0);
    }
}
