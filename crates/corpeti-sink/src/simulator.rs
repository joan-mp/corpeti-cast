//! Built-in Spec-Compliant Miracast Sink Simulator (MS-MICE + WFD RTSP M1–M16 + RTP/MPEG-TS Demuxer).
//!
//! Can run standalone (`corpeti-cast sink`) to emulate a real 1080p60 Miracast TV on localhost or LAN,
//! optionally saving the received `.ts` stream or displaying live hardware-decoded video!

use anyhow::{Context, Result};
use corpeti_mux::h264::{parse_annex_b, parse_sps_basic, NAL_IDR, NAL_PPS, NAL_SPS};
use corpeti_mux::{RtpReceiver, SpsVuiInfo, TsDemuxPacket, TsDemuxer};
use corpeti_wfd::{MiceSinkListener, RtspSinkClient};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Write;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Configuration for running the built-in Miracast Sink simulator.
#[derive(Debug, Clone)]
pub struct MiracastSinkConfig {
    pub bind_ip: IpAddr,
    /// MICE TCP listen port (default 7250; set 0 for ephemeral).
    pub mice_port: u16,
    /// UDP RTP listen port (default 19000; set 0 for ephemeral).
    pub rtp_port: u16,
    /// Optional path to dump raw received MPEG-TS for `ffprobe` / PSNR / SSIM inspection.
    pub dump_ts_path: Option<PathBuf>,
    /// Optional duration after which the simulator automatically sends M8 TEARDOWN and exits.
    pub max_duration: Option<Duration>,
    /// If set, automatically sends an M13 `wfd_idr_request` after this delay to test IDR recovery!
    pub trigger_m13_after: Option<Duration>,
}

impl Default for MiracastSinkConfig {
    fn default() -> Self {
        Self {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mice_port: 7250,
            rtp_port: 19000,
            dump_ts_path: None,
            max_duration: None,
            trigger_m13_after: None,
        }
    }
}

/// Verification & telemetry statistics collected by the Miracast Sink simulator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MiracastSinkStats {
    pub duration_secs: f64,
    pub rtp_packets_received: u64,
    pub rtp_packets_lost: u64,
    pub rtp_bytes_received: u64,
    pub ts_packets_parsed: u64,
    pub ts_sync_errors: u64,
    pub ts_cc_errors: u64,
    pub pat_count: u64,
    pub pmt_count: u64,
    pub pcr_count: u64,
    pub video_frames_received: u64,
    pub idr_frames_received: u64,
    pub audio_lpcm_packets: u64,
    pub audio_aac_packets: u64,
    pub measured_video_fps: f64,
    pub measured_bitrate_mbps: f64,
    pub av_sync_delta_ms: Option<f64>,
    pub m13_idr_recovery_ms: Option<f64>,
    pub sps_profile_idc: Option<u8>,
    pub sps_level_idc: Option<u8>,
    pub sps_max_ref_frames: Option<u32>,
    pub sps_max_reorder_frames: Option<u32>,
    pub all_idrs_have_sps_pps: bool,
    pub all_frames_have_aud: bool,
}

/// Runs one full Miracast Sink session: waits for MS-MICE `SOURCE_READY`, connects back to Source RTSP,
/// performs M1–M7, receives & demuxes RTP/MPEG-TS, optionally tests M13 IDR recovery, and returns stats.
pub async fn run_sink_simulator(
    cfg: MiracastSinkConfig,
    stop: Arc<AtomicBool>,
    ready_tx: Option<tokio::sync::oneshot::Sender<(SocketAddr, SocketAddr)>>,
) -> Result<MiracastSinkStats> {
    let mice_listener = MiceSinkListener::bind(SocketAddr::new(cfg.bind_ip, cfg.mice_port))
        .await
        .context("bind Miracast Sink MICE listener")?;
    let mice_addr = mice_listener.local_addr();

    let mut rtp_rx = RtpReceiver::bind(SocketAddr::new(cfg.bind_ip, cfg.rtp_port))
        .context("bind Miracast Sink RTP UDP receiver")?;
    let rtp_addr = rtp_rx.local_addr()?;

    info!(
        "Miracast Sink Simulator listening: MICE={} | RTP/UDP={}",
        mice_addr, rtp_addr
    );
    if let Some(tx) = ready_tx {
        let _ = tx.send((mice_addr, rtp_addr));
    }

    let (source_ip, source_rtsp_port, source_name, _mice_stream) =
        mice_listener.accept_source_ready().await?;
    info!(
        "Sink received MICE SOURCE_READY from '{}' ({}:{})",
        source_name, source_ip, source_rtsp_port
    );

    let rtsp_addr = SocketAddr::new(source_ip, source_rtsp_port);
    let mut rtsp = RtspSinkClient::connect_and_play(rtsp_addr, rtp_addr.port(), None)
        .await
        .context("Sink WFD RTSP M1-M7 handshake failed")?;
    info!("Sink RTSP M1–M7 complete -> receiving RTP/MPEG-TS on {}", rtp_addr);

    let m13_sent_at: Arc<parking_lot::Mutex<Option<Instant>>> = Arc::new(parking_lot::Mutex::new(None));
    let m13_recovery_ms: Arc<parking_lot::Mutex<Option<f64>>> = Arc::new(parking_lot::Mutex::new(None));

    // Spawn RTP receive + MPEG-TS demux thread
    let rx_stop = stop.clone();
    let dump_path = cfg.dump_ts_path.clone();
    let m13_sent_rx = m13_sent_at.clone();
    let m13_rec_rx = m13_recovery_ms.clone();

    let rx_thread = std::thread::Builder::new()
        .name("corpeti-sink-rx".into())
        .spawn(move || -> Result<MiracastSinkStats> {
            let mut dump_file = dump_path.map(File::create).transpose()?;
            let mut demux = TsDemuxer::new();
            let mut stats = MiracastSinkStats {
                all_idrs_have_sps_pps: true,
                all_frames_have_aud: true,
                ..Default::default()
            };
            let start = Instant::now();
            let mut first_pkt_at: Option<Instant> = None;
            let mut last_video_pts: Option<u64> = None;
            let mut last_audio_pts: Option<u64> = None;
            let mut sps_info: Option<SpsVuiInfo> = None;

            while !rx_stop.load(Ordering::Relaxed) {
                match rtp_rx.recv_packet()? {
                    Some((_hdr, payload)) => {
                        if first_pkt_at.is_none() {
                            first_pkt_at = Some(Instant::now());
                        }
                        if let Some(f) = dump_file.as_mut() {
                            let _ = f.write_all(payload);
                        }
                        for ev in demux.push_bytes(payload) {
                            handle_demux_event(
                                ev,
                                &mut stats,
                                &mut last_video_pts,
                                &mut last_audio_pts,
                                &mut sps_info,
                                &m13_sent_rx,
                                &m13_rec_rx,
                            );
                        }
                    }
                    None => continue,
                }
            }

            for ev in demux.flush() {
                handle_demux_event(
                    ev,
                    &mut stats,
                    &mut last_video_pts,
                    &mut last_audio_pts,
                    &mut sps_info,
                    &m13_sent_rx,
                    &m13_rec_rx,
                );
            }

            let elapsed = first_pkt_at.unwrap_or(start).elapsed().as_secs_f64().max(0.001);
            stats.duration_secs = elapsed;
            stats.rtp_packets_received = rtp_rx.packets_received;
            stats.rtp_packets_lost = rtp_rx.packets_lost;
            stats.rtp_bytes_received = rtp_rx.bytes_received;
            stats.ts_packets_parsed = demux.ts_packets_parsed;
            stats.ts_sync_errors = demux.sync_errors;
            stats.ts_cc_errors = demux.cc_errors;
            stats.measured_video_fps = stats.video_frames_received as f64 / elapsed;
            stats.measured_bitrate_mbps = (rtp_rx.bytes_received as f64 * 8.0) / (elapsed * 1_000_000.0);
            if let (Some(vp), Some(ap)) = (last_video_pts, last_audio_pts) {
                stats.av_sync_delta_ms = Some((vp as i64 - ap as i64).abs() as f64 / 90.0);
            }
            stats.m13_idr_recovery_ms = *m13_rec_rx.lock();
            if let Some(si) = sps_info {
                stats.sps_profile_idc = Some(si.profile_idc);
                stats.sps_level_idc = Some(si.level_idc);
                stats.sps_max_ref_frames = Some(si.max_num_ref_frames);
                stats.sps_max_reorder_frames = si.max_num_reorder_frames;
            }
            Ok(stats)
        })
        .context("spawn sink RTP receiver thread")?;

    // RTSP keep-alive & optional M13 trigger loop
    let start_loop = Instant::now();
    let mut m13_triggered = false;
    while !stop.load(Ordering::Relaxed) {
        if let Some(max_dur) = cfg.max_duration {
            if start_loop.elapsed() >= max_dur {
                break;
            }
        }
        if !m13_triggered {
            if let Some(delay) = cfg.trigger_m13_after {
                if start_loop.elapsed() >= delay {
                    m13_triggered = true;
                    *m13_sent_at.lock() = Some(Instant::now());
                    if let Err(e) = rtsp.request_idr().await {
                        warn!("Sink M13 IDR request failed: {}", e);
                    }
                }
            }
        }
        match rtsp.poll_once(Duration::from_millis(50)).await {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) => break,
        }
    }

    stop.store(true, Ordering::Relaxed);
    let _ = rtsp.teardown().await;

    let stats = rx_thread
        .join()
        .map_err(|_| anyhow::anyhow!("sink rx thread panicked"))??;
    Ok(stats)
}

fn handle_demux_event(
    ev: TsDemuxPacket,
    stats: &mut MiracastSinkStats,
    last_video_pts: &mut Option<u64>,
    last_audio_pts: &mut Option<u64>,
    sps_info: &mut Option<SpsVuiInfo>,
    m13_sent: &parking_lot::Mutex<Option<Instant>>,
    m13_rec: &parking_lot::Mutex<Option<f64>>,
) {
    match ev {
        TsDemuxPacket::Pat => stats.pat_count += 1,
        TsDemuxPacket::Pmt { .. } => stats.pmt_count += 1,
        TsDemuxPacket::Pcr { .. } => stats.pcr_count += 1,
        TsDemuxPacket::VideoAu { pts_90k, data } => {
            stats.video_frames_received += 1;
            *last_video_pts = Some(pts_90k);
            let nals = parse_annex_b(&data);
            let has_aud = nals.first().is_some_and(|n| n.nal_type == 9);
            if !has_aud {
                stats.all_frames_have_aud = false;
            }
            let has_sps = nals.iter().any(|n| n.nal_type == NAL_SPS);
            let has_pps = nals.iter().any(|n| n.nal_type == NAL_PPS);
            let is_idr = nals.iter().any(|n| n.nal_type == NAL_IDR);
            if sps_info.is_none() {
                if let Some(sps) = nals.iter().find(|n| n.nal_type == NAL_SPS) {
                    *sps_info = parse_sps_basic(sps.data);
                }
            }
            if is_idr {
                stats.idr_frames_received += 1;
                if !(has_sps && has_pps) {
                    stats.all_idrs_have_sps_pps = false;
                }
                let mut sent = m13_sent.lock();
                if let Some(t0) = sent.take() {
                    let ms = t0.elapsed().as_secs_f64() * 1000.0;
                    *m13_rec.lock() = Some(ms);
                }
            }
        }
        TsDemuxPacket::AudioLpcm { pts_90k, .. } => {
            stats.audio_lpcm_packets += 1;
            *last_audio_pts = Some(pts_90k);
        }
        TsDemuxPacket::AudioAac { pts_90k, .. } => {
            stats.audio_aac_packets += 1;
            *last_audio_pts = Some(pts_90k);
        }
    }
}
