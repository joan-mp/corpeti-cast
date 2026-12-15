//! Chromecast Cast Streaming (`0F5096E8`) live screen & audio session runner.
//!
//! Shares the exact zero-copy VA-API/NVENC/x264 encoder, Mutter/Portal virtual display
//! capture (Extend / Mirror / Window with live zero-disconnect mode switching), and
//! PipeWire system volume picker audio routing (Opus 48 kHz) with the Miracast engine,
//! transporting encrypted H.264 + Opus frames over ultra-low-latency Cast Streaming UDP RTP/RTCP.

use crate::engine::{CastEngine, LiveCommand};
use anyhow::{Context, Result, anyhow};
use corpeti_core::chromecast::{
    APP_CHROME_MIRRORING, CastChannel, CastStreamingConfig, CastStreamingSender,
    DEFAULT_CHROMECAST_PORT, NS_RECEIVER, negotiate_streaming, parse_receiver_status,
};
use corpeti_core::{
    AtomicPipelineMetrics, AudioCodec, CastDevice, CastSessionConfig, DisplayMode, SessionState,
    TelemetrySampler, VideoCodec,
};
use corpeti_media::{
    AudioRouterHandle, DisplayCaptureHandle, DisplayManager, VideoEncoderHandle, VideoSourceKind,
    encode_black_idr_frame, has_opus_encoder,
};
use corpeti_mux::h264::H264Normalizer;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};

/// Runs a live Chromecast screen-casting session (`0F5096E8` Cast Streaming UDP/RTP).
pub async fn run_chromecast_session(
    session_id: u64,
    engine: Arc<CastEngine>,
    device: CastDevice,
    mut config: CastSessionConfig,
    mut cmd_rx: mpsc::Receiver<LiveCommand>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let session_start = Instant::now();
    let ip = device
        .ip
        .ok_or_else(|| anyhow!("Chromecast device '{}' missing IP address", device.name))?;
    let port = if device.port != 0 {
        device.port
    } else {
        DEFAULT_CHROMECAST_PORT
    };

    // Chromecast Cast Streaming uses H.264 video (universal hardware decode) and Opus 48 kHz audio.
    if config.video.codec == VideoCodec::Hevc {
        warn!(
            "[session={}] Chromecast '{}' uses H.264 for Cast Streaming; switching encoder from HEVC to H.264",
            session_id, device.name
        );
        config.video.codec = VideoCodec::H264;
    }

    let (req_w, req_h, req_fps) = match &config.display_mode {
        DisplayMode::Extend {
            width,
            height,
            refresh_hz,
            ..
        } => (*width, *height, *refresh_hz),
        DisplayMode::Mirror { .. } | DisplayMode::PresentWindow { .. } => {
            (config.video.width, config.video.height, config.video.fps)
        }
    };
    config.video.width = req_w;
    config.video.height = req_h;
    config.video.fps = req_fps;

    let video_only = std::env::var("CORPETI_AUDIO")
        .ok()
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "off" | "0" | "none"));
    let audio_enabled = !video_only && has_opus_encoder();
    if !video_only && !audio_enabled {
        warn!(
            "[session={}] GStreamer 'opusenc' plugin not found; casting video-only to Chromecast",
            session_id
        );
    }

    // Chromecast Ultra/TV receivers have tight UDP/decoder buffers at 20 ms targetDelay;
    // cap default encoder peaks at 10 Mbps (overrideable via CORPETI_CHROMECAST_MAX_BITRATE_KBPS)
    // so full-screen motion spikes don't exceed the playout deadline.
    let max_cc_kbps = std::env::var("CORPETI_CHROMECAST_MAX_BITRATE_KBPS")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(10_000)
        .clamp(2_000, 30_000);
    if config.video.bitrate_kbps > max_cc_kbps {
        info!(
            "[session={}] Capping Chromecast encoder bitrate {} -> {} kbps to avoid Wi-Fi/decoder bursts",
            session_id, config.video.bitrate_kbps, max_cc_kbps
        );
        config.video.bitrate_kbps = max_cc_kbps;
        config.video.max_bitrate_kbps = (max_cc_kbps as f32 * 1.2) as u32;
        config.video.cpb_size_kbits = (max_cc_kbps / 12).clamp(600, 900);
    }

    if let Ok(v) = std::env::var("CORPETI_PLAYOUT_MS")
        && let Ok(ms) = v.trim().parse::<u32>()
    {
        info!("[session={}] CORPETI_PLAYOUT_MS={} overrides Chromecast targetDelay", session_id, ms);
        config.playout_delay_ms = ms;
    }

    // Pass configured playout delay directly (default 20 ms Ultra-Low -> lowest Chromecast buffer).
    let target_delay_ms = config.playout_delay_ms.clamp(10, 500);

    info!(
        "[session={}] Starting Chromecast Cast Streaming to '{}' ({}:{}) mode={:?} {}x{}@{}Hz bitrate={}kbps audio_opus={} delay={}ms",
        session_id,
        device.name,
        ip,
        port,
        config.display_mode,
        req_w,
        req_h,
        req_fps,
        config.video.bitrate_kbps,
        audio_enabled,
        target_delay_ms
    );

    // 1. Connect CastV2 TLS control channel
    *engine.state.write() = SessionState::ConnectingTransport {
        device_name: device.name.clone(),
        detail: format!("Connecting CastV2 TLS to {ip}:{port}..."),
    };
    let channel = CastChannel::connect(ip, port)
        .await
        .with_context(|| format!("failed to connect to Chromecast '{}' at {ip}:{port}", device.name))?;

    if stop_flag.load(Ordering::Relaxed) {
        return Ok(());
    }

    // 2. Launch 0F5096E8 (Chrome Mirroring) and complete Cast Streaming OFFER/ANSWER
    *engine.state.write() = SessionState::NegotiatingRtsp {
        device_name: device.name.clone(),
    };
    let stream_cfg = CastStreamingConfig {
        width: req_w,
        height: req_h,
        fps: req_fps,
        max_bitrate_bps: config.video.max_bitrate_kbps.saturating_mul(1000),
        target_delay_ms,
        enable_audio: audio_enabled,
        enable_qos_dscp: config.video.enable_qos_dscp,
    };
    let negotiated = negotiate_streaming(&channel, &stream_cfg)
        .await
        .context("Chromecast Cast Streaming OFFER/ANSWER handshake failed")?;

    let mut cast_events = channel.subscribe();
    let app_session_id = negotiated.app.session_id.clone();

    // Respect primary panel refresh rate for Extend virtual monitors (matches Miracast engine).
    if config.video.virtual_capture_hz == 0 {
        config.video.virtual_capture_hz = DisplayManager::list_monitors()
            .await
            .ok()
            .and_then(|mons| {
                mons.iter()
                    .filter(|m| !m.is_virtual)
                    .max_by_key(|m| m.is_primary)
                    .map(|m| m.refresh_hz.round() as u32)
            })
            .unwrap_or(req_fps)
            .clamp(req_fps, 240);
    }
    *engine.active_config.write() = Some(config.clone());

    info!(
        "[session={}] Chromecast mirroring ready in {} ms: UDP {}:{} audio_opus={}",
        session_id,
        session_start.elapsed().as_millis(),
        ip,
        negotiated.udp_port,
        negotiated.audio.is_some()
    );

    // 3. Connect Cast Streaming UDP RTP/RTCP sender + optional Opus audio router
    let mut cast_sender = CastStreamingSender::connect(
        ip,
        &negotiated,
        target_delay_ms,
        config.video.enable_qos_dscp,
    )?;

    let black_idr = encode_black_idr_frame(req_w, req_h, VideoCodec::H264);
    let audio_router = if negotiated.audio.is_some() {
        Some(AudioRouterHandle::start(
            &device.name,
            config.audio_mode,
            AudioCodec::Opus48k,
            config.synthetic_source,
        )?)
    } else {
        None
    };

    let saved_primary_scale = if !config.synthetic_source {
        DisplayManager::list_monitors()
            .await
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.is_primary).map(|m| m.scale))
    } else {
        None
    };

    // 4. Start Screen Capture / Native Virtual Monitor
    let mut display_handle: Option<DisplayCaptureHandle> = None;
    let mut display_closed_notify: Arc<Notify>;
    let video_source = if config.synthetic_source {
        display_closed_notify = Arc::new(Notify::new());
        VideoSourceKind::SyntheticTestPattern {
            num_buffers: None,
            is_live: true,
        }
    } else {
        let dh = DisplayManager::start_capture(&config.display_mode).await?;
        display_closed_notify = dh.closed_notifier();
        let src = VideoSourceKind::PipeWire {
            node_id: dh.source.pipewire_node_id,
            fd: dh.source.raw_fd(),
            is_virtual: dh.source.virtual_monitor_created,
            is_window: matches!(config.display_mode, DisplayMode::PresentWindow { .. }),
        };
        display_handle = Some(dh);
        src
    };

    // 5. Start Zero-Copy Hardware H.264 Video Encoder
    let extend_layout_restore = match config.display_mode {
        DisplayMode::Extend {
            position, scale, ..
        } if !config.synthetic_source => Some((position, scale, saved_primary_scale)),
        _ => None,
    };
    let rt_handle = tokio::runtime::Handle::current();
    let enc_res = tokio::task::spawn_blocking({
        let video_cfg = config.video.clone();
        move || {
            VideoEncoderHandle::start_with_prime_hook(video_source, &video_cfg, "high", || {
                if let Some((pos, tv_scale, prim_scale)) = extend_layout_restore {
                    let _ = rt_handle.block_on(DisplayManager::position_virtual_monitor(
                        pos,
                        tv_scale,
                        prim_scale,
                    ));
                }
            })
        }
    })
    .await
    .map_err(|e| anyhow!("encoder startup task panicked: {e}"))
    .and_then(|r| r);

    let mut video_enc = match enc_res {
        Ok(v) => v,
        Err(e) => {
            if let Some(mut ar) = audio_router {
                ar.stop();
            }
            if let Some(mut dh) = display_handle {
                dh.stop().await;
            }
            let _ = channel.stop_app(&app_session_id).await;
            return Err(e);
        }
    };

    let encoder_name = video_enc.kind.name().to_string();
    let memory_path = video_enc.memory_path.clone();
    let zero_copy = memory_path == "DMABuf";

    // 6. Spawn Cast Streaming AES-128-CTR RTP/RTCP Pump Thread
    let metrics = AtomicPipelineMetrics::new_shared(config.video.bitrate_kbps);
    let pump_stop = stop_flag.clone();
    let mut v_rx = video_enc.frames_rx.clone();
    let (v_swap_tx, v_swap_rx) =
        crossbeam_channel::bounded::<crossbeam_channel::Receiver<corpeti_media::EncodedVideoFrame>>(
            4,
        );
    let a_rx = audio_router.as_ref().map(|a| a.frames_rx.clone());
    let blank_flag = Arc::new(AtomicBool::new(false));
    let freeze_flag = Arc::new(AtomicBool::new(false));
    let await_idr_flag = Arc::new(AtomicBool::new(true));
    let first_frame_sent = Arc::new(AtomicBool::new(false));
    let pump_exited = Arc::new(AtomicBool::new(false));
    let pump_error: Arc<parking_lot::Mutex<Option<String>>> = Arc::new(parking_lot::Mutex::new(None));
    let pli_notify = Arc::new(Notify::new());

    let pump_blank = blank_flag.clone();
    let pump_freeze = freeze_flag.clone();
    let pump_await_idr = await_idr_flag.clone();
    let pump_first_sent = first_frame_sent.clone();
    let pump_exited_w = pump_exited.clone();
    let pump_err_w = pump_error.clone();
    let pump_metrics = metrics.clone();
    let pump_pli = pli_notify.clone();
    let rx_delay_ms = Arc::new(AtomicU64::new(0));
    let retx_packets = Arc::new(AtomicU64::new(0));
    let pump_rx_delay = rx_delay_ms.clone();
    let pump_retx = retx_packets.clone();
    let iframe_pacing_us = config.video.iframe_pacing_us.min(2_500);
    let pframe_pacing_us = config.video.pframe_pacing_us.max(1_200);

    let pump_thread = std::thread::Builder::new()
        .name("corpeti-cast-rtp".into())
        .spawn(move || {
            let mut normalizer = H264Normalizer::new();
            normalizer.set_target_fps(req_fps);
            let epoch = Instant::now();
            let now_90k = || -> u32 {
                ((epoch.elapsed().as_nanos() * 90_000) / 1_000_000_000) as u32
            };
            let now_48k = || -> u32 {
                ((epoch.elapsed().as_nanos() * 48_000) / 1_000_000_000) as u32
            };
            let mut audio_ts_cursor: Option<u32> = None;
            let mut last_black_sent = Instant::now() - Duration::from_secs(1);

            while !pump_stop.load(Ordering::Relaxed) {
                while let Ok(new_v_rx) = v_swap_rx.try_recv() {
                    v_rx = new_v_rx;
                    pump_await_idr.store(true, Ordering::Release);
                    info!(
                        "[session={}] Cast RTP pump swapped live video source -> awaiting clean IDR",
                        session_id
                    );
                }

                // 1. Process incoming Cast RTCP feedback (NACK retransmissions + PLI keyframe requests)
                let fb = cast_sender.poll_rtcp_feedback();
                if let Some(d) = fb.receiver_playout_delay_ms {
                    pump_rx_delay.store(d as u64, Ordering::Relaxed);
                }
                if fb.retransmitted_packets > 0 {
                    pump_retx.fetch_add(fb.retransmitted_packets, Ordering::Relaxed);
                }
                if fb.pli_requested {
                    pump_metrics.m13_idr_requests.fetch_add(1, Ordering::Relaxed);
                    pump_pli.notify_one();
                }

                let is_blank = pump_blank.load(Ordering::Relaxed);
                let is_freeze = pump_freeze.load(Ordering::Relaxed);

                // 2. Drain pending Opus audio frames (muted during Privacy Curtain blank)
                if let Some(ref arx) = a_rx {
                    while let Ok(aframe) = arx.try_recv() {
                        if is_blank {
                            continue;
                        }
                        let ts = *audio_ts_cursor.get_or_insert_with(now_48k);
                        audio_ts_cursor = Some(ts.wrapping_add(aframe.samples_per_channel));
                        if let Err(e) = cast_sender.send_audio_frame(&aframe.data, ts) {
                            warn!("[session={}] Cast audio RTP send error: {e:#}", session_id);
                            *pump_err_w.lock() = Some(format!("Cast audio RTP send error: {e:#}"));
                            pump_exited_w.store(true, Ordering::Release);
                            return;
                        }
                        pump_metrics.record_audio_frame(aframe.data.len());
                    }
                }

                // 3. Periodic RTCP Sender Reports for A/V lip-sync
                cast_sender.maybe_send_sender_reports(now_90k(), audio_ts_cursor.unwrap_or_else(now_48k));

                // 4. Privacy Curtain (Blank)
                if is_blank
                    && last_black_sent.elapsed() >= Duration::from_millis(100)
                    && let Some(ref blk) = black_idr
                {
                    if let Err(e) = cast_sender.send_video_frame(blk, now_90k(), true, iframe_pacing_us) {
                        *pump_err_w.lock() = Some(format!("Cast blank RTP send error: {e:#}"));
                        break;
                    }
                    last_black_sent = Instant::now();
                }

                // 5. Pull next encoded H.264 video frame
                match v_rx.recv_timeout(Duration::from_millis(3)) {
                    Ok(vframe) => {
                        if is_blank || is_freeze {
                            continue;
                        }
                        let queue_age_us = vframe.ready_at.elapsed().as_micros() as u64;
                        pump_metrics
                            .last_queue_age_us
                            .store(queue_age_us, Ordering::Relaxed);

                        // Normalize H.264 AU: injects SPS VUI max_dec_frame_buffering=1 &
                        // max_num_reorder_frames=0 so Chromecast's hardware decoder adds zero reorder delay.
                        let (norm_au, au_info) = normalizer.normalize(&vframe.data);
                        let is_idr = vframe.is_keyframe || au_info.is_idr;
                        if pump_await_idr.load(Ordering::Acquire) {
                            if is_idr && au_info.has_sps && au_info.has_pps {
                                pump_await_idr.store(false, Ordering::Release);
                            } else {
                                pump_metrics.record_video_drop();
                                continue;
                            }
                        }

                        // Stamp RTP at send time: with targetDelay=20 ms this leaves ~18 ms
                        // on the receiver (~1 frame + decode margin), hitting ~60 ms glass-to-glass
                        // without missing 60 Hz vsync deadlines (earlier capture-time stamps leave
                        // only ~10 ms and slip to the next vsync -> ~80 ms).
                        let rtp_ts = now_90k();
                        let t0 = Instant::now();
                        // Small P-frames (<8 packets / ~11 KB) skip pacing automatically inside
                        // `CastStreamingSender`; large scene-change P-frames and IDRs micro-pace
                        // in 4-packet batches so bursts don't overrun Chromecast's UDP buffer.
                        let pacing = if is_idr {
                            iframe_pacing_us
                        } else {
                            pframe_pacing_us
                        };
                        if let Err(e) = cast_sender.send_video_frame(norm_au, rtp_ts, is_idr, pacing) {
                            warn!("[session={}] Cast video RTP send error: {e:#}", session_id);
                            *pump_err_w.lock() = Some(format!("Cast video RTP send error: {e:#}"));
                            break;
                        }
                        let pace_us = t0.elapsed().as_micros() as u64;
                        pump_metrics.last_pace_latency_us.store(pace_us, Ordering::Relaxed);
                        pump_metrics.record_video_frame(vframe.data.len(), vframe.encode_us, is_idr);
                        pump_metrics.record_frame_freshness(vframe.is_fresh, vframe.gap_us);
                        if let Some(at) = vframe.captured_at {
                            pump_metrics.record_source_latency(at.elapsed().as_micros() as u64);
                        }
                        if !pump_first_sent.load(Ordering::Relaxed) {
                            pump_first_sent.store(true, Ordering::Release);
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        if let Ok(new_v_rx) = v_swap_rx.try_recv() {
                            v_rx = new_v_rx;
                            pump_await_idr.store(true, Ordering::Release);
                            continue;
                        }
                        debug!("[session={}] Video channel closed -> Cast RTP pump exiting", session_id);
                        break;
                    }
                }
            }
            pump_exited_w.store(true, Ordering::Release);
        })
        .context("spawn Cast Streaming RTP pump thread")?;

    // 7. Require first verified keyframe before reporting Streaming
    let first_frame_deadline = Instant::now() + Duration::from_secs(5);
    let mut startup_err: Option<anyhow::Error> = None;
    while !first_frame_sent.load(Ordering::Acquire) {
        if stop_flag.load(Ordering::Relaxed) {
            break;
        }
        if display_handle.as_ref().is_some_and(|d| d.is_closed()) {
            startup_err = Some(anyhow!("Display capture session closed before first frame"));
            break;
        }
        if video_enc.has_exited() {
            let reason = video_enc
                .exit_reason()
                .unwrap_or_else(|| "video encoder exited unexpectedly".into());
            startup_err = Some(anyhow!("{reason}"));
            break;
        }
        if pump_exited.load(Ordering::Acquire) {
            let reason = pump_error
                .lock()
                .clone()
                .unwrap_or_else(|| "Cast RTP pump exited before first frame".into());
            startup_err = Some(anyhow!("{reason}"));
            break;
        }
        if Instant::now() >= first_frame_deadline {
            startup_err = Some(anyhow!(
                "Timed out waiting 5s for first decodable keyframe on {} ({})",
                memory_path,
                encoder_name
            ));
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    let streaming_state = SessionState::Streaming {
        device_id: device.id.clone(),
        device_name: device.name.clone(),
        protocol: device.protocol,
        negotiated_resolution: format!("{}x{}@{}Hz (H.264)", req_w, req_h, req_fps),
        negotiated_audio: if negotiated.audio.is_some() {
            "Opus 48kHz 2ch".into()
        } else {
            "Video only".into()
        },
        encoder_name: encoder_name.clone(),
        zero_copy_dmabuf: zero_copy,
    };

    let mut terminal_error: Option<anyhow::Error> = startup_err;

    if terminal_error.is_none() && !stop_flag.load(Ordering::Relaxed) {
        info!(
            "[session={}] Chromecast Cast Streaming active in {} ms!",
            session_id,
            session_start.elapsed().as_millis()
        );
        *engine.state.write() = streaming_state;

        if let Some(dh) = display_handle.as_mut() {
            dh.adopt_desktop_panel_layout().await;
        }

        let mut sampler =
            TelemetrySampler::new_with_memory_path(encoder_name, zero_copy, memory_path.clone());
        let mut telemetry_tick = tokio::time::interval(Duration::from_millis(500));
        let mut log_tick_counter: u64 = 0;
        let mut current_bitrate_kbps = config.video.bitrate_kbps;
        let mut recent_pli_times: Vec<Instant> = Vec::new();
        let mut last_pli_at: Option<Instant> = None;

        loop {
            tokio::select! {
                _ = display_closed_notify.notified() => {
                    terminal_error = Some(anyhow!(
                        "Display capture source was closed or permission revoked by desktop compositor"
                    ));
                    break;
                }
                _ = pli_notify.notified() => {
                    info!("[session={}] Chromecast requested instant IDR (RTCP PLI) -> GstForceKeyUnit!", session_id);
                    video_enc.force_idr();
                    let now = Instant::now();
                    last_pli_at = Some(now);
                    recent_pli_times.retain(|t| now.duration_since(*t) < Duration::from_secs(5));
                    recent_pli_times.push(now);
                    if config.video.adaptive_bitrate && recent_pli_times.len() >= 3 {
                        let lowered = ((current_bitrate_kbps as f32 * 0.80) as u32)
                            .max(config.video.min_bitrate_kbps);
                        if lowered < current_bitrate_kbps && video_enc.set_bitrate_kbps(lowered).is_ok() {
                            warn!(
                                "[session={}] Repeated Cast PLI -> ABR lowered bitrate to {} kbps",
                                session_id, lowered
                            );
                            current_bitrate_kbps = lowered;
                            metrics.target_bitrate_kbps.store(lowered as u64, Ordering::Relaxed);
                        }
                        recent_pli_times.clear();
                    }
                }
                ev = cast_events.recv() => {
                    match ev {
                        Ok(msg) if msg.namespace == NS_RECEIVER => {
                            if let Some(text) = msg.payload_str()
                                && let Ok(v) = serde_json::from_str::<serde_json::Value>(text)
                                && v.get("type").and_then(|t| t.as_str()) == Some("RECEIVER_STATUS")
                            {
                                let st = parse_receiver_status(&v);
                                if !st.apps.iter().any(|a| a.app_id == APP_CHROME_MIRRORING) {
                                    info!("[session={}] Chromecast exited mirroring session on receiver", session_id);
                                    break;
                                }
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                            info!("[session={}] Chromecast CastV2 control channel closed", session_id);
                            break;
                        }
                        _ => {}
                    }
                }
                _ = telemetry_tick.tick() => {
                    if stop_flag.load(Ordering::Relaxed) {
                        break;
                    }
                    if display_handle.as_ref().is_some_and(|d| d.is_closed()) {
                        terminal_error = Some(anyhow!("Display capture source closed externally"));
                        break;
                    }
                    if video_enc.has_exited() {
                        let reason = video_enc
                            .exit_reason()
                            .unwrap_or_else(|| "Video encoder worker stopped unexpectedly".into());
                        terminal_error = Some(anyhow!("{reason}"));
                        break;
                    }
                    if pump_exited.load(Ordering::Acquire) {
                        let reason = pump_error
                            .lock()
                            .clone()
                            .unwrap_or_else(|| "Cast RTP sender thread stopped unexpectedly".into());
                        terminal_error = Some(anyhow!("{reason}"));
                        break;
                    }

                    let cap_total = video_enc.capture_counter.load(Ordering::Relaxed);
                    let enc_drops = video_enc.dropped_counter.load(Ordering::Relaxed);
                    let enc_rec = video_enc.idr_recovery_counter.load(Ordering::Relaxed);
                    metrics.video_frames_captured.store(cap_total, Ordering::Relaxed);
                    metrics.video_frames_dropped.fetch_max(enc_drops, Ordering::Relaxed);
                    metrics.idr_recoveries.fetch_max(enc_rec, Ordering::Relaxed);

                    let mut snap = sampler.sample(&metrics);
                    snap.blank_screen = blank_flag.load(Ordering::Relaxed);
                    snap.freeze_frame = freeze_flag.load(Ordering::Relaxed);
                    *engine.latest_telemetry.write() = Some(snap.clone());

                    log_tick_counter += 1;
                    if log_tick_counter.is_multiple_of(2) {
                        let src_lat = metrics
                            .take_source_latency_ms()
                            .map_or_else(|| "n/a".to_string(), |(avg, max)| format!("{avg:.1}/{max:.1}ms"));
                        let rx_d = rx_delay_ms.load(Ordering::Relaxed);
                        let retx = retx_packets.load(Ordering::Relaxed);
                        info!(
                            "[session={}] [chromecast] mem={} fps={:.1} fresh={:.1} drop={} cap->send={} bitrate={:.1}Mbps audio={:.0}kbps rx_delay={}ms retx={} pli={}",
                            session_id,
                            snap.memory_path,
                            snap.video_fps,
                            snap.fresh_fps,
                            snap.video_frames_dropped,
                            src_lat,
                            snap.video_bitrate_kbps / 1000.0,
                            snap.audio_bitrate_kbps,
                            rx_d,
                            retx,
                            snap.m13_idr_requests
                        );
                    }

                    if config.video.adaptive_bitrate
                        && current_bitrate_kbps < config.video.bitrate_kbps
                        && last_pli_at.is_none_or(|t| t.elapsed() > Duration::from_secs(10))
                    {
                        let next = (current_bitrate_kbps + 1000).min(config.video.bitrate_kbps);
                        if video_enc.set_bitrate_kbps(next).is_ok() {
                            current_bitrate_kbps = next;
                            metrics.target_bitrate_kbps.store(next as u64, Ordering::Relaxed);
                        }
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        LiveCommand::Stop => {
                            info!("[session={}] User stopped Chromecast cast -> tearing down", session_id);
                            break;
                        }
                        LiveCommand::ForceIdr => {
                            video_enc.force_idr();
                        }
                        LiveCommand::SetBlankScreen(enabled) => {
                            blank_flag.store(enabled, Ordering::Release);
                            if !enabled {
                                await_idr_flag.store(true, Ordering::Release);
                                video_enc.force_idr();
                            }
                        }
                        LiveCommand::SetFreezeFrame(enabled) => {
                            freeze_flag.store(enabled, Ordering::Release);
                            if !enabled {
                                await_idr_flag.store(true, Ordering::Release);
                                video_enc.force_idr();
                            }
                        }
                        LiveCommand::SetBitrate(kbps) => {
                            let clamped = kbps.clamp(2_000, 50_000);
                            if video_enc.set_bitrate_kbps(clamped).is_ok() {
                                current_bitrate_kbps = clamped;
                                config.video.bitrate_kbps = clamped;
                                metrics.target_bitrate_kbps.store(clamped as u64, Ordering::Relaxed);
                                *engine.active_config.write() = Some(config.clone());
                            }
                        }
                        LiveCommand::SetAudioMode(mode) => {
                            if let Some(ar) = &audio_router {
                                if let Err(e) = ar.set_routing_mode(mode) {
                                    warn!("[session={}] Live audio switch failed: {e:#}", session_id);
                                } else {
                                    config.audio_mode = mode;
                                    *engine.active_config.write() = Some(config.clone());
                                }
                            }
                        }
                        LiveCommand::SetDisplayMode(mut new_mode) => {
                            if let DisplayMode::Extend {
                                ref mut width,
                                ref mut height,
                                ref mut refresh_hz,
                                ..
                            } = new_mode
                            {
                                *width = req_w;
                                *height = req_h;
                                *refresh_hz = req_fps;
                            }
                            if (new_mode == config.display_mode
                                && !matches!(new_mode, DisplayMode::PresentWindow { window_id: None }))
                                || config.synthetic_source
                            {
                                config.display_mode = new_mode;
                                *engine.active_config.write() = Some(config.clone());
                                continue;
                            }
                            let swap_prim_scale = if matches!(new_mode, DisplayMode::Extend { .. }) {
                                DisplayManager::list_monitors()
                                    .await
                                    .ok()
                                    .and_then(|ms| ms.into_iter().find(|m| m.is_primary).map(|m| m.scale))
                                    .or(saved_primary_scale)
                            } else {
                                saved_primary_scale
                            };
                            match DisplayManager::start_capture(&new_mode).await {
                                Ok(new_dh) => {
                                    let new_src = VideoSourceKind::PipeWire {
                                        node_id: new_dh.source.pipewire_node_id,
                                        fd: new_dh.source.raw_fd(),
                                        is_virtual: new_dh.source.virtual_monitor_created,
                                        is_window: matches!(new_mode, DisplayMode::PresentWindow { .. }),
                                    };
                                    let swap_layout_restore = match new_mode {
                                        DisplayMode::Extend { position, scale, .. } => {
                                            Some((position, scale, swap_prim_scale))
                                        }
                                        _ => None,
                                    };
                                    let rt_h = tokio::runtime::Handle::current();
                                    let mut swap_video_cfg = config.video.clone();
                                    swap_video_cfg.bitrate_kbps = current_bitrate_kbps;
                                    let new_enc_res = tokio::task::spawn_blocking(move || {
                                        VideoEncoderHandle::start_with_prime_hook(
                                            new_src,
                                            &swap_video_cfg,
                                            "high",
                                            || {
                                                if let Some((pos, tv_sc, p_sc)) = swap_layout_restore {
                                                    let _ = rt_h.block_on(
                                                        DisplayManager::position_virtual_monitor(
                                                            pos, tv_sc, p_sc,
                                                        ),
                                                    );
                                                }
                                            },
                                        )
                                    })
                                    .await
                                    .map_err(|e| anyhow!("swap encoder task panicked: {e}"))
                                    .and_then(|r| r);

                                    match new_enc_res {
                                        Ok(new_enc) => {
                                            await_idr_flag.store(true, Ordering::Release);
                                            let _ = v_swap_tx.send(new_enc.frames_rx.clone());
                                            new_enc.force_idr();

                                            let mut old_enc = std::mem::replace(&mut video_enc, new_enc);
                                            old_enc.stop();

                                            display_closed_notify = new_dh.closed_notifier();
                                            if let Some(mut odh) = display_handle.replace(new_dh) {
                                                odh.stop().await;
                                            }
                                            if let Some(dh) = display_handle.as_mut() {
                                                dh.adopt_desktop_panel_layout().await;
                                            }
                                            config.display_mode = new_mode;
                                            *engine.active_config.write() = Some(config.clone());
                                        }
                                        Err(e) => {
                                            warn!("[session={}] Live mode switch encoder failed: {e:#}", session_id);
                                            let mut failed_dh = new_dh;
                                            failed_dh.stop().await;
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!("[session={}] Live mode switch cancelled/failed: {e:#}", session_id);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 8. Bulletproof Cleanup
    stop_flag.store(true, Ordering::Relaxed);
    drop(v_swap_tx);
    video_enc.stop();
    if let Some(mut ar) = audio_router {
        ar.stop();
    }
    let _ = pump_thread.join();
    if let Some(mut dh) = display_handle {
        dh.stop().await;
    }
    let _ = channel.stop_app(&app_session_id).await;
    info!(
        "[session={}] Chromecast session to '{}' completely cleaned up",
        session_id, device.name
    );

    match terminal_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}
