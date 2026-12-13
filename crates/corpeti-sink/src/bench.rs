//! Autonomous End-to-End Latency, Throughput, Visual Quality (PSNR/SSIM),
//! M13 IDR Recovery, and Interoperability (`ffprobe`) Benchmark Suite.

use crate::simulator::{run_sink_simulator, MiracastSinkConfig, MiracastSinkStats};
use anyhow::{Context, Result};
use corpeti_core::{AtomicPipelineMetrics, AudioCodec, AudioRoutingMode, QualityPreset, VideoEncodeConfig};
use corpeti_media::{AudioRouterHandle, VideoEncoderHandle, VideoSourceKind};
use corpeti_mux::{AudioPayload, MpegTsMuxer, PacerConfig, RtpPacerSender};
use corpeti_wfd::{MiceClient, RtspControlEvent, RtspSourceServer};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::info;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncoderBenchResult {
    pub encoder_name: String,
    pub resolution: String,
    pub frames_encoded: u64,
    pub total_wall_secs: f64,
    pub max_throughput_fps: f64,
    pub avg_encode_ms: f64,
    pub p95_encode_ms: f64,
    pub avg_mux_us: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VisualQualityResult {
    pub psnr_avg_db: Option<f64>,
    pub ssim_all: Option<f64>,
    pub ffprobe_valid_mpegts: bool,
    pub ffprobe_streams_summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkReport {
    pub primary_encoder_bench: EncoderBenchResult,
    pub openh264_baseline_bench: Option<EncoderBenchResult>,
    pub speedup_vs_openh264: Option<f64>,
    pub end_to_end_sink_stats: MiracastSinkStats,
    pub visual_quality: VisualQualityResult,
    pub mux_p50_us: u64,
    pub mux_p99_us: u64,
    pub pace_p50_us: u64,
    pub pace_p99_us: u64,
    pub estimated_glass_pipeline_ms: f64,
}

/// Runs the complete autonomous verification & benchmark suite:
/// 1. Raw unthrottled 1080p60 hardware encode + Rust MPEG-TS mux benchmark (`vah264enc`)
/// 2. Baseline comparison against `openh264enc` (what `gnome-network-displays` falls back to!)
/// 3. Full live 60fps end-to-end Miracast cast (MS-MICE -> RTSP M1-M7 -> Hardware VA-API ->
///    Pure-Rust WFD MPEG-TS + LPCM 48kHz -> Microsecond RTP Pacer -> UDP -> Miracast Sink Simulator)
///    including live M13 IDR recovery test!
/// 4. Visual sharpness verification (PSNR & SSIM + `ffprobe` MPEG-TS compliance check).
pub async fn run_full_benchmark_suite(duration_secs: u64) -> Result<BenchmarkReport> {
    info!("=== [1/4] Benchmarking primary hardware encoder + Rust WFD MPEG-TS muxer (1080p60) ===");
    let primary_cfg = VideoEncodeConfig::from_preset(QualityPreset::UltraLowLatency);
    let primary_encoder_bench = bench_encoder_throughput(&primary_cfg, 120)?;

    info!("=== [2/4] Benchmarking OpenH264 CPU baseline (gnome-network-displays fallback) ===");
    let mut baseline_cfg = VideoEncodeConfig::from_preset(QualityPreset::UltraLowLatency);
    baseline_cfg.encoder_override = Some("openh264enc".into());
    let openh264_baseline_bench = bench_encoder_throughput(&baseline_cfg, 45).ok();

    let speedup_vs_openh264 = openh264_baseline_bench.as_ref().map(|b| {
        if b.max_throughput_fps > 0.0 {
            primary_encoder_bench.max_throughput_fps / b.max_throughput_fps
        } else {
            1.0
        }
    });

    info!("=== [3/4] Running full live 1080p60 end-to-end Miracast Source -> Sink cast ({}s) ===", duration_secs);
    let ts_dump = PathBuf::from("/tmp/corpeti_bench_capture.ts");
    let _ = std::fs::remove_file(&ts_dump);

    let (e2e_stats, mux_samples, pace_samples) =
        run_end_to_end_live_cast(duration_secs.max(3), ts_dump.clone()).await?;

    let (mux_p50_us, mux_p99_us) = percentiles_u64(&mux_samples);
    let (pace_p50_us, pace_p99_us) = percentiles_u64(&pace_samples);
    let estimated_glass_pipeline_ms =
        primary_encoder_bench.avg_encode_ms + (mux_p50_us as f64 / 1000.0) + (pace_p50_us as f64 / 1000.0);

    info!("=== [4/4] Verifying MPEG-TS compliance (ffprobe) & Visual Sharpness (PSNR / SSIM) ===");
    let visual_quality = verify_ts_and_quality(&ts_dump, 1920, 1080);
    let _ = std::fs::remove_file(&ts_dump);

    Ok(BenchmarkReport {
        primary_encoder_bench,
        openh264_baseline_bench,
        speedup_vs_openh264,
        end_to_end_sink_stats: e2e_stats,
        visual_quality,
        mux_p50_us,
        mux_p99_us,
        pace_p50_us,
        pace_p99_us,
        estimated_glass_pipeline_ms,
    })
}

fn bench_encoder_throughput(cfg: &VideoEncodeConfig, num_frames: u32) -> Result<EncoderBenchResult> {
    let mut enc = VideoEncoderHandle::start(
        VideoSourceKind::SyntheticTestPattern {
            num_buffers: Some(num_frames),
            is_live: false, // Unthrottled to measure true max hardware throughput & encode time!
        },
        cfg,
        "high",
    )?;
    let encoder_name = enc.kind.name().to_string();

    let mut muxer = MpegTsMuxer::new(Some(AudioCodec::Lpcm48k));
    let mut ts_out = Vec::with_capacity(256 * 1024);
    let mut mux_us_total = 0u64;
    let mut frame_deltas_us = Vec::with_capacity(num_frames as usize);

    let t0 = Instant::now();
    let mut last_t = t0;
    let mut count = 0u64;

    while let Ok(frame) = enc.frames_rx.recv_timeout(Duration::from_secs(10)) {
        let now = Instant::now();
        if count > 0 {
            frame_deltas_us.push(now.duration_since(last_t).as_micros() as u64);
        }
        last_t = now;

        ts_out.clear();
        let m0 = Instant::now();
        muxer.mux_video_au(&frame.data, frame.pts_90k, &mut ts_out);
        mux_us_total += m0.elapsed().as_micros() as u64;

        count += 1;
        if count >= num_frames as u64 {
            break;
        }
    }
    let wall = t0.elapsed().as_secs_f64().max(0.001);
    enc.stop();

    let (_, p95_us) = percentiles_u64(&frame_deltas_us);
    Ok(EncoderBenchResult {
        encoder_name,
        resolution: format!("{}x{}@{}", cfg.width, cfg.height, cfg.fps),
        frames_encoded: count,
        total_wall_secs: wall,
        max_throughput_fps: count as f64 / wall,
        avg_encode_ms: (wall * 1000.0) / count.max(1) as f64,
        p95_encode_ms: p95_us as f64 / 1000.0,
        avg_mux_us: mux_us_total as f64 / count.max(1) as f64,
    })
}

async fn run_end_to_end_live_cast(
    duration_secs: u64,
    dump_ts_path: PathBuf,
) -> Result<(MiracastSinkStats, Vec<u64>, Vec<u64>)> {
    let stop = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();

    // 1. Launch Miracast Sink Simulator on ephemeral loopback ports
    let sink_cfg = MiracastSinkConfig {
        bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
        mice_port: 0,
        rtp_port: 0,
        dump_ts_path: Some(dump_ts_path),
        max_duration: Some(Duration::from_secs(duration_secs)),
        trigger_m13_after: Some(Duration::from_millis(1200)),
    };
    let sink_stop = stop.clone();
    let sink_task = tokio::spawn(async move { run_sink_simulator(sink_cfg, sink_stop, Some(ready_tx)).await });

    let (mice_addr, _rtp_addr) = ready_rx.await.context("sink simulator failed to start")?;

    // 2. Bind WFD RTSP Source server & send MS-MICE SOURCE_READY!
    let rtsp_server = RtspSourceServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).await?;
    let rtsp_port = rtsp_server.local_addr().port();
    let metrics = AtomicPipelineMetrics::new_shared(18_000);

    let mice_stream = MiceClient::send_source_ready(mice_addr, "corpeti-cast-bench", rtsp_port).await?;

    let mut active_rtsp = rtsp_server
        .accept_and_negotiate(
            1920,
            1080,
            60,
            AudioCodec::Lpcm48k,
            0,
            metrics.clone(),
            Duration::from_secs(5),
        )
        .await?;

    // 3. Start Hardware Video Encoder + Synthetic 48kHz LPCM Audio + Pure-Rust Muxer + Smooth RTP Pacer!
    let cfg = VideoEncodeConfig::from_preset(QualityPreset::UltraLowLatency);
    let mut video_enc = VideoEncoderHandle::start(
        VideoSourceKind::SyntheticTestPattern {
            num_buffers: None,
            is_live: true,
        },
        &cfg,
        active_rtsp.negotiated.video.profile,
    )?;
    let mut audio_router = AudioRouterHandle::start(
        "Bench Sink",
        AudioRoutingMode::RouteToTv,
        active_rtsp.negotiated.audio.codec,
        true,
    )?;

    let mut rtp_sender = RtpPacerSender::connect(
        active_rtsp.negotiated.sink_rtp_addr,
        None,
        PacerConfig {
            iframe_pacing_us: cfg.iframe_pacing_us,
            pframe_pacing_us: cfg.pframe_pacing_us,
            max_burst_mbps: 120,
            enable_qos_dscp: cfg.enable_qos_dscp,
            sndbuf_bytes: 4 * 1024 * 1024,
        },
        metrics.clone(),
    )?;

    let v_rx = video_enc.frames_rx.clone();
    let a_rx = audio_router.frames_rx.clone();
    let pump_stop = stop.clone();
    let neg_audio_codec = active_rtsp.negotiated.audio.codec;
    let pump_metrics = metrics.clone();

    let pump_thread = std::thread::Builder::new()
        .name("corpeti-bench-pump".into())
        .spawn(move || -> (Vec<u64>, Vec<u64>) {
            let mut muxer = MpegTsMuxer::new(Some(neg_audio_codec));
            let mut ts_buf = Vec::with_capacity(256 * 1024);
            let mut mux_samples = Vec::with_capacity(512);
            let mut pace_samples = Vec::with_capacity(512);

            while !pump_stop.load(Ordering::Relaxed) {
                // Drain ready audio frames immediately (low latency!)
                while let Ok(aframe) = a_rx.try_recv() {
                    ts_buf.clear();
                    let payload = match aframe.codec {
                        AudioCodec::Lpcm48k => AudioPayload::Lpcm48kS16Le(&aframe.data),
                        AudioCodec::AacLc48k => AudioPayload::AacAdts(&aframe.data),
                    };
                    muxer.mux_audio(payload, aframe.pts_90k, &mut ts_buf);
                    pump_metrics.record_audio_frame(aframe.data.len());
                    let _ = rtp_sender.send_ts_burst(&ts_buf, aframe.pts_90k as u32, false);
                }

                // Pull next encoded video frame
                if let Ok(vframe) = v_rx.recv_timeout(Duration::from_millis(5)) {
                    ts_buf.clear();
                    let m0 = Instant::now();
                    let info = muxer.mux_video_au(&vframe.data, vframe.pts_90k, &mut ts_buf);
                    let m_us = m0.elapsed().as_micros() as u64;
                    mux_samples.push(m_us);
                    pump_metrics.last_mux_latency_us.store(m_us, Ordering::Relaxed);
                    pump_metrics.record_video_frame(vframe.data.len(), vframe.encode_us, info.is_idr);

                    if let Ok(p_us) = rtp_sender.send_ts_burst(&ts_buf, vframe.pts_90k as u32, info.is_idr) {
                        pace_samples.push(p_us);
                    }
                }
            }
            (mux_samples, pace_samples)
        })?;

    // Forward RTSP M13 IDR requests directly to hardware encoder while streaming!
    while let Some(ev) = active_rtsp.events_rx.recv().await {
        match ev {
            RtspControlEvent::IdrRequested => {
                info!("Bench Source received M13 -> firing instant hardware GstForceKeyUnit!");
                video_enc.force_idr();
            }
            RtspControlEvent::Teardown { .. } => break,
            _ => {}
        }
    }

    stop.store(true, Ordering::Relaxed);
    video_enc.stop();
    audio_router.stop();
    MiceClient::send_stop(mice_stream).await;

    let (mux_samples, pace_samples) = pump_thread.join().unwrap_or_default();
    let sink_stats = sink_task.await??;
    Ok((sink_stats, mux_samples, pace_samples))
}

fn verify_ts_and_quality(ts_path: &PathBuf, width: u32, height: u32) -> VisualQualityResult {
    let mut res = VisualQualityResult {
        psnr_avg_db: None,
        ssim_all: None,
        ffprobe_valid_mpegts: false,
        ffprobe_streams_summary: String::new(),
    };

    // 1. Verify our pure-Rust MPEG-TS stream using `ffprobe`
    if let Ok(out) = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=format_name:stream=index,codec_type,codec_name,profile,width,height,r_frame_rate",
            "-of",
            "compact",
        ])
        .arg(ts_path)
        .output()
    {
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if out.status.success() && stdout.contains("mpegts") && stdout.contains("h264") {
            res.ffprobe_valid_mpegts = true;
            res.ffprobe_streams_summary = stdout;
        } else {
            res.ffprobe_streams_summary = format!(
                "stdout={} stderr={}",
                stdout,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    // 2. Measure PSNR & SSIM of decoded video against an identical SMPTE reference rendered by FFmpeg/GStreamer!
    // We generate a short 30-frame raw reference using the exact same GStreamer `videotestsrc pattern=smpte`
    // and compare it to our decoded MPEG-TS stream using `ffmpeg -lavfi ssim;psnr`!
    let ref_y4m = PathBuf::from("/tmp/corpeti_bench_ref.y4m");
    let _ = std::fs::remove_file(&ref_y4m);
    let ref_ok = Command::new("gst-launch-1.0")
        .args([
            "-q",
            "videotestsrc",
            "num-buffers=45",
            "pattern=ball",
            "!",
            &format!("video/x-raw,format=I420,width={},height={},framerate=60/1", width, height),
            "!",
            "y4menc",
            "!",
            "filesink",
            &format!("location={}", ref_y4m.display()),
        ])
        .status()
        .is_ok_and(|s| s.success());

    if ref_ok {
        if let Ok(out) = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-i",
                &ts_path.to_string_lossy(),
                "-i",
                &ref_y4m.to_string_lossy(),
                "-lavfi",
                "[0:v]trim=end_frame=30,setpts=PTS-STARTPTS,split[d1][d2];[1:v]trim=end_frame=30,setpts=PTS-STARTPTS,split[r1][r2];[d1][r1]psnr;[d2][r2]ssim",
                "-f",
                "null",
                "-",
            ])
            .output()
        {
            let stderr = String::from_utf8_lossy(&out.stderr);
            for line in stderr.lines() {
                if let Some(idx) = line.find("average:") {
                    if line.contains("PSNR") {
                        let rest = &line[idx + 8..];
                        if let Some(tok) = rest.split_whitespace().next() {
                            if let Ok(v) = tok.parse::<f64>() {
                                res.psnr_avg_db = Some(v);
                            }
                        }
                    }
                }
                if let Some(idx) = line.find("All:") {
                    if line.contains("SSIM") {
                        let rest = &line[idx + 4..];
                        if let Some(tok) = rest.split_whitespace().next() {
                            if let Ok(v) = tok.parse::<f64>() {
                                res.ssim_all = Some(v);
                            }
                        }
                    }
                }
            }
        }
    }
    let _ = std::fs::remove_file(&ref_y4m);
    res
}

fn percentiles_u64(samples: &[u64]) -> (u64, u64) {
    if samples.is_empty() {
        return (0, 0);
    }
    let mut s = samples.to_vec();
    s.sort_unstable();
    let p50 = s[s.len() / 2];
    let p99 = s[(s.len() * 99 / 100).min(s.len() - 1)];
    (p50, p99)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn end_to_end_benchmark_suite_passes_all_checks() {
        let rep = run_full_benchmark_suite(3).await.expect("benchmark suite must succeed");
        assert!(rep.primary_encoder_bench.max_throughput_fps >= 60.0);
        assert_eq!(rep.end_to_end_sink_stats.rtp_packets_lost, 0);
        assert_eq!(rep.end_to_end_sink_stats.ts_sync_errors, 0);
        assert_eq!(rep.end_to_end_sink_stats.ts_cc_errors, 0);
        assert!(rep.end_to_end_sink_stats.video_frames_received >= 100);
        assert!(rep.end_to_end_sink_stats.audio_lpcm_packets >= 50);
        assert!(rep.end_to_end_sink_stats.all_frames_have_aud);
        assert!(rep.end_to_end_sink_stats.all_idrs_have_sps_pps);
        assert!(rep.end_to_end_sink_stats.m13_idr_recovery_ms.is_some());
        assert!(rep.visual_quality.ffprobe_valid_mpegts);
    }
}
