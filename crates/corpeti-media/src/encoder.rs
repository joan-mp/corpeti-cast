//! Zero-Copy Hardware H.264/HEVC Video Encoder Engine (`vah264enc` / `nvh264enc` / `x264enc` / `openh264enc`).
//!
//! Architecture designed for AirPlay-grade crispness, sub-frame latency, and zero H.264 reference corruption:
//! - Full GPU DMA-BUF -> `vapostproc` -> `VAMemory(NV12, bt709)` -> `vah264enc` (ZERO CPU pixel copy!)
//! - Drop stale *raw* frames BEFORE encoding (`queue leaky=downstream max-size-buffers=1`), NEVER
//!   silently evict encoded H.264 reference frames (`appsink drop=false`).
//! - If a downstream stall forces skipping an encoded frame, immediately requests a hardware IDR
//!   (`GstForceKeyUnit`) and discards dependent P-frames until a verified IDR arrives.
//! - Readiness-checked Mutter `RecordVirtual` priming (no blind sleeps) + live GStreamer bus
//!   error/EOS monitoring so PipeWire target loss is detected within milliseconds.

use crate::gst_dyn::{
    GstBusEvent, GstDyn, GstElement, GST_CLOCK_TIME_NONE, GST_STATE_NULL, GST_STATE_PLAYING,
};
use anyhow::{anyhow, bail, Context, Result};
use corpeti_core::{VideoCodec, VideoEncodeConfig};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// Unified HRD CPB buffer sizing used identically at startup and on live bitrate updates.
#[inline]
pub fn compute_cpb_kbits(bitrate_kbps: u32) -> u32 {
    (bitrate_kbps / 12).clamp(600, 1200)
}

/// Detected hardware or software H.264/HEVC encoder backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    /// Modern GStreamer VA H.264 plugin (`vapostproc ! queue ! vah264enc`) — AMD VCN / Intel QuickSync zero-copy!
    VaApiModern,
    /// Modern GStreamer VA H.265/HEVC plugin (`vapostproc ! queue ! vah265enc`) — WFD-R2 ultra-sharp text!
    VaApiHevc,
    /// NVIDIA NVENC (`nvh264enc`).
    Nvenc,
    /// Legacy GStreamer VAAPI plugin (`vaapih264enc`).
    VaApiLegacy,
    /// Ultra-low-latency tuned x264 CPU encoder.
    X264ZeroLatency,
    /// OpenH264 software fallback.
    OpenH264,
}

impl EncoderKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::VaApiModern => "vah264enc (AMD/Intel VA-API Zero-Copy DMA-BUF)",
            Self::VaApiHevc => "vah265enc (AMD/Intel VA-API H.265/HEVC WFD-R2)",
            Self::Nvenc => "nvh264enc (NVIDIA NVENC)",
            Self::VaApiLegacy => "vaapih264enc (VA-API Legacy)",
            Self::X264ZeroLatency => "x264enc (CPU zerolatency)",
            Self::OpenH264 => "openh264enc (CPU fallback)",
        }
    }

    pub fn is_hardware(self) -> bool {
        matches!(
            self,
            Self::VaApiModern | Self::VaApiHevc | Self::Nvenc | Self::VaApiLegacy
        )
    }

    pub fn supports_dmabuf(self) -> bool {
        matches!(self, Self::VaApiModern | Self::VaApiHevc)
    }
}

/// Probes all installed H.264/HEVC encoders in priority order (fastest hardware first).
pub fn probe_available_encoders(gst: &GstDyn) -> Vec<EncoderKind> {
    let mut found = Vec::new();
    if gst.has_element("vah264enc") && gst.has_element("vapostproc") {
        found.push(EncoderKind::VaApiModern);
    }
    if gst.has_element("vah265enc") && gst.has_element("vapostproc") {
        found.push(EncoderKind::VaApiHevc);
    }
    if gst.has_element("nvh264enc") {
        found.push(EncoderKind::Nvenc);
    }
    if gst.has_element("vaapih264enc") {
        found.push(EncoderKind::VaApiLegacy);
    }
    if gst.has_element("x264enc") {
        found.push(EncoderKind::X264ZeroLatency);
    }
    if gst.has_element("openh264enc") {
        found.push(EncoderKind::OpenH264);
    }
    found
}

/// Selects the best encoder (respecting codec preference & optional explicit override).
pub fn select_encoder(gst: &GstDyn, codec: VideoCodec, override_name: Option<&str>) -> Result<EncoderKind> {
    if let Some(name) = override_name {
        return match name {
            "vah264enc" | "va" => Ok(EncoderKind::VaApiModern),
            "vah265enc" | "hevc" | "h265" => Ok(EncoderKind::VaApiHevc),
            "nvh264enc" | "nvenc" => Ok(EncoderKind::Nvenc),
            "vaapih264enc" => Ok(EncoderKind::VaApiLegacy),
            "x264enc" | "x264" => Ok(EncoderKind::X264ZeroLatency),
            "openh264enc" | "openh264" => Ok(EncoderKind::OpenH264),
            other => Err(anyhow!("unknown encoder override '{}'", other)),
        };
    }
    if codec == VideoCodec::Hevc && gst.has_element("vah265enc") && gst.has_element("vapostproc") {
        return Ok(EncoderKind::VaApiHevc);
    }
    probe_available_encoders(gst)
        .into_iter()
        .find(|k| !matches!(k, EncoderKind::VaApiHevc))
        .ok_or_else(|| anyhow!("No H.264 GStreamer encoder plugin found (checked vah264enc, nvh264enc, vaapih264enc, x264enc, openh264enc)"))
}

/// Input video source fed into the encoder pipeline.
#[derive(Debug, Clone)]
pub enum VideoSourceKind {
    /// Live PipeWire screencast stream (from Mutter `RecordVirtual`/`RecordMonitor` or XDG Portal).
    PipeWire {
        node_id: u32,
        fd: Option<RawFd>,
        /// True when capturing a resizable Mutter virtual monitor (sets exact WxH + max-framerate caps);
        /// false when capturing a fixed physical monitor or window (lets `vapostproc` scale on GPU).
        is_virtual: bool,
        /// True when capturing a single window via XDG Portal (`PresentWindow`).
        /// Avoids Mutter's DMA-BUF `maybe_blit_cursor_sprite` double-scaling bug on fractional HiDPI
        /// by using Mutter's MemFd `maybe_draw_cursor_sprite` path + `add-borders=true` aspect preservation.
        is_window: bool,
    },
    /// Deterministic high-contrast test pattern (for benchmarks & headless verification).
    SyntheticTestPattern {
        /// Optional finite frame count (`None` = continuous live stream).
        num_buffers: Option<u32>,
        /// If true, pushes frames as fast as possible (for throughput benchmarking); if false, real-time (`is-live=true`).
        is_live: bool,
    },
}

/// An encoded H.264/HEVC Annex-B Access Unit emitted by the hardware encoder thread.
#[derive(Debug)]
pub struct EncodedVideoFrame {
    pub data: Vec<u8>,
    /// Raw nanosecond source timestamp from GStreamer (`GST_CLOCK_TIME_NONE` if unavailable).
    pub raw_pts_ns: u64,
    /// Relative 90 kHz presentation timestamp derived from source PTS (for loopback/bench callers).
    pub pts_90k: u64,
    /// Instant when this encoded frame emerged from `appsink`.
    pub ready_at: Instant,
    /// Instant the raw frame left `pipewiresrc` (`None` for synthetic or rate-converted sources).
    pub captured_at: Option<Instant>,
    /// Estimated encode turnaround time in microseconds.
    pub encode_us: u64,
    /// Inter-frame gap since the previous encoded sample in microseconds.
    pub gap_us: u64,
    /// True if this frame represents genuinely new content (false for static keepalive repeats).
    pub is_fresh: bool,
    /// True if this frame is a clean independently decodable keyframe (IDR).
    pub is_keyframe: bool,
}

/// Live handle to a running hardware H.264/HEVC encoder pipeline.
pub struct VideoEncoderHandle {
    pub kind: EncoderKind,
    pub profile: String,
    pub memory_path: String,
    pub negotiated_caps: Option<String>,
    pipeline: Arc<GstElement>,
    enc_element: Arc<GstElement>,
    stop_flag: Arc<AtomicBool>,
    exited_flag: Arc<AtomicBool>,
    exit_reason: Arc<parking_lot::Mutex<Option<String>>>,
    worker: Option<JoinHandle<()>>,
    pub capture_counter: Arc<AtomicU64>,
    pub fresh_counter: Arc<AtomicU64>,
    pub repeat_counter: Arc<AtomicU64>,
    pub dropped_counter: Arc<AtomicU64>,
    pub idr_recovery_counter: Arc<AtomicU64>,
    pub frames_rx: Receiver<EncodedVideoFrame>,
}

impl VideoEncoderHandle {
    pub fn start(
        source: VideoSourceKind,
        config: &VideoEncodeConfig,
        h264_profile: &str,
    ) -> Result<Self> {
        Self::start_with_prime_hook(source, config, h264_profile, || {})
    }

    /// Starts the hardware video encoder, running `on_primed` once Mutter's virtual monitor CRTC
    /// is initialized during priming and *before* the production PipeWire stream attaches (ideal
    /// for restoring the laptop's fractional HiDPI scale without disturbing the live stream!).
    pub fn start_with_prime_hook<F>(
        source: VideoSourceKind,
        config: &VideoEncodeConfig,
        h264_profile: &str,
        on_primed: F,
    ) -> Result<Self>
    where
        F: FnOnce(),
    {
        let gst = GstDyn::global()?;
        let kind = select_encoder(gst, config.codec, config.encoder_override.as_deref())?;
        let stop_flag = Arc::new(AtomicBool::new(false));
        let exited_flag = Arc::new(AtomicBool::new(false));
        let exit_reason = Arc::new(parking_lot::Mutex::new(None));
        let capture_counter = Arc::new(AtomicU64::new(0));
        let fresh_counter = Arc::new(AtomicU64::new(0));
        let repeat_counter = Arc::new(AtomicU64::new(0));
        let dropped_counter = Arc::new(AtomicU64::new(0));
        let idr_recovery_counter = Arc::new(AtomicU64::new(0));
        let arrivals: ArrivalLog = Default::default();

        let (pipeline, enc_element, sink, memory_path, negotiated_caps) = match &source {
            VideoSourceKind::PipeWire {
                node_id,
                fd,
                is_virtual,
                is_window,
            } => {
                // Readiness-checked Mutter `RecordVirtual` prime-and-reconnect (ZERO blind sleeps!):
                // On GNOME Mutter, the first PipeWire connection to a brand-new `RecordVirtual` node
                // negotiates before `Meta-0`'s virtual CRTC finishes initializing. We wait until
                // prime delivers its first real buffer (or times out), cleanly tear down to NULL,
                // then attach the production zero-copy pipeline for rock-solid locked FPS!
                if *is_virtual && fd.is_none() && kind.supports_dmabuf() {
                    prime_mutter_virtual_crtc(gst, *node_id, config, on_primed)?;
                }

                // Attempt 1: 100% Zero-Copy GPU DMA-BUF path (Extend, Mirror, and Window).
                // Note: Single-window capture must also use DMA-BUF because Mutter's MemFd
                // `meta_window_actor_get_image()` renders at ceil(scale)=2x while
                // `SPA_META_VideoCrop` uses unscaled buffer bounds (causing a 1.5x zoomed crop
                // on fractional 133% scaling).
                #[allow(clippy::type_complexity)]
                let mut launched: Option<(Arc<GstElement>, Arc<GstElement>, GstElement, String, Option<String>)> = None;
                let mut dmabuf_fail_reason: Option<String> = None;

                if kind.supports_dmabuf() {
                    let _ = is_window;
                    let src = pipewire_source(*node_id, *fd, *is_virtual, config, true);
                    let dmabuf_desc = build_encoder_tail(&src, kind, config, h264_profile, *is_virtual);
                    info!("Starting ZERO-COPY DMA-BUF video encoder [{}]: {}", kind.name(), dmabuf_desc);
                    match start_and_verify_pipewire_pipeline(gst, &dmabuf_desc, Duration::from_millis(2500), config.fps.max(1), &arrivals) {
                        Ok((pipe, venc, vsink, caps)) => {
                            info!("Negotiated PipeWire DMA-BUF caps: {}", caps);
                            launched = Some((pipe, venc, vsink, "DMABuf".to_string(), Some(caps)));
                        }
                        Err(e) => {
                            dmabuf_fail_reason = Some(format!("{:#}", e));
                            warn!(
                                "DMA-BUF startup failed ({}); attempting single SysMem raw-upload fallback",
                                dmabuf_fail_reason.as_deref().unwrap_or("unknown")
                            );
                        }
                    }
                }

                // Attempt 2: MemFd / SysMem -> GPU VA-API upload (direct path for single-window
                // accurate cursor rendering, or fallback if DMA-BUF negotiation fails).
                match launched {
                    Some(ok) => ok,
                    None => {
                        let fallback_desc = build_pipeline_string(&source, kind, config, h264_profile);
                        if *is_window {
                            info!(
                                "Starting single-window MemFd->GPU video encoder [{}] (accurate HiDPI cursor + aspect-preserving borders): {}",
                                kind.name(),
                                fallback_desc
                            );
                        } else {
                            info!("Starting SysMem fallback video encoder [{}]: {}", kind.name(), fallback_desc);
                        }
                        let (pipe, venc, vsink, caps) = start_and_verify_pipewire_pipeline(
                            gst,
                            &fallback_desc,
                            Duration::from_millis(2500),
                            config.fps.max(1),
                            &arrivals,
                        )
                        .with_context(|| {
                            format!(
                                "Both DMA-BUF ({}) and SysMem fallback failed",
                                dmabuf_fail_reason.as_deref().unwrap_or("skipped for single-window cursor accuracy")
                            )
                        })?;
                        info!("Negotiated PipeWire SysMem caps: {}", caps);
                        (pipe, venc, vsink, "SysMem".to_string(), Some(caps))
                    }
                }
            }
            VideoSourceKind::SyntheticTestPattern { .. } => {
                let desc = build_pipeline_string(&source, kind, config, h264_profile);
                info!("Starting synthetic video encoder [{}]: {}", kind.name(), desc);
                let pipe = Arc::new(gst.parse_launch(&desc).context("create video encoder pipeline")?);
                let vsink = pipe
                    .get_by_name("vsink")
                    .ok_or_else(|| anyhow!("missing vsink in video pipeline"))?;
                let venc = Arc::new(
                    pipe.get_by_name("venc")
                        .ok_or_else(|| anyhow!("missing venc in video pipeline"))?,
                );
                pipe.set_state(GST_STATE_PLAYING)
                    .context("set video pipeline to PLAYING")?;
                let _ = pipe.get_state(1_000_000_000);
                (pipe, venc, vsink, "Synthetic".to_string(), None)
            }
        };

        // Backpressure must reach the leaky raw queue quickly. Eight pending encoded
        // frames alone could add 267 ms at 30 Hz before the raw queue saw pressure.
        let (tx, rx): (Sender<EncodedVideoFrame>, Receiver<EncodedVideoFrame>) = bounded(2);
        let worker_stop = stop_flag.clone();
        let worker_exited = exited_flag.clone();
        let worker_reason = exit_reason.clone();
        let worker_pipe = pipeline.clone();
        let worker_enc = enc_element.clone();
        let fps = config.fps.max(1);
        let is_hevc = config.codec == VideoCodec::Hevc;

        let worker_cap_cnt = capture_counter.clone();
        let worker_fresh_cnt = fresh_counter.clone();
        let worker_repeat_cnt = repeat_counter.clone();
        let worker_drop_cnt = dropped_counter.clone();
        let worker_idr_rec_cnt = idr_recovery_counter.clone();
        let worker_arrivals = arrivals.clone();

        let worker = std::thread::Builder::new()
            .name("corpeti-venc".into())
            .spawn(move || {
                let start = Instant::now();
                let mut base_pts_ns: Option<u64> = None;
                let mut frame_idx: u64 = 0;
                let mut last_frame_at: Option<Instant> = None;
                let mut last_payload_sig: Option<(usize, u64)> = None;
                let mut awaiting_idr = false;
                let mut awaiting_idr_since: Option<Instant> = None;

                while !worker_stop.load(Ordering::Relaxed) {
                    // Check bus for terminal PipeWire/GStreamer errors (e.g. Meta-0 disappeared / Broken pipe!)
                    if let Some(ev) = worker_pipe.poll_bus_event() {
                        let reason = match ev {
                            GstBusEvent::Error(msg) => format!("Video pipeline error: {}", msg),
                            GstBusEvent::Eos => "Video source ended (EOS)".to_string(),
                        };
                        warn!("{}", reason);
                        *worker_reason.lock() = Some(reason);
                        break;
                    }

                    let pull_start = Instant::now();
                    // 40 ms poll timeout so stop_flag & bus events are checked promptly
                    match sink.try_pull_sample_full(40_000_000) {
                        Some(sample) => {
                            let ready_at = Instant::now();
                            // One encoder input per output, in order (see `install_frame_limiter`).
                            let captured_at = worker_arrivals.lock().pop_front().map(|(_, at)| at);
                            let gap_us = last_frame_at
                                .map(|prev| ready_at.duration_since(prev).as_micros() as u64)
                                .unwrap_or(0);
                            last_frame_at = Some(ready_at);

                            let is_keyframe = !sample.is_delta_unit || au_contains_idr(&sample.data, is_hevc);

                            // Reference-chain protection: if we had to drop an earlier frame, discard
                            // dependent P-frames until a verified IDR arrives!
                            if awaiting_idr {
                                if is_keyframe {
                                    info!(
                                        "H.264 reference chain recovered with clean IDR after {:?}",
                                        awaiting_idr_since.map(|t| t.elapsed()).unwrap_or_default()
                                    );
                                    awaiting_idr = false;
                                    awaiting_idr_since = None;
                                } else {
                                    worker_drop_cnt.fetch_add(1, Ordering::Relaxed);
                                    if awaiting_idr_since
                                        .is_some_and(|t| t.elapsed() > Duration::from_millis(500))
                                    {
                                        warn!("IDR recovery overdue (>500 ms) -> re-triggering GstForceKeyUnit");
                                        worker_enc.send_force_key_unit();
                                        awaiting_idr_since = Some(Instant::now());
                                    }
                                    continue;
                                }
                            }

                            worker_cap_cnt.fetch_add(1, Ordering::Relaxed);

                            // A repeated picture is only an estimate after compression.
                            // The live source now resends on a frame interval, even at idle.
                            let sig = quick_payload_signature(&sample.data);
                            let is_keepalive_repeat = !is_keyframe
                                && sample.data.len() < 1_800
                                && last_payload_sig.is_some_and(|(prev_len, prev_hash)| {
                                    prev_len.abs_diff(sample.data.len()) <= 16
                                        && (prev_hash == sig || sample.data.len() < 600)
                                });
                            last_payload_sig = Some((sample.data.len(), sig));
                            let is_fresh = !is_keepalive_repeat;
                            if is_fresh {
                                worker_fresh_cnt.fetch_add(1, Ordering::Relaxed);
                            } else {
                                worker_repeat_cnt.fetch_add(1, Ordering::Relaxed);
                            }

                            let pts_90k = if sample.pts_ns != GST_CLOCK_TIME_NONE {
                                let base = *base_pts_ns.get_or_insert(sample.pts_ns);
                                let rel_ns = sample.pts_ns.saturating_sub(base);
                                (rel_ns as u128 * 90_000 / 1_000_000_000) as u64 + 90_000
                            } else {
                                (start.elapsed().as_nanos() * 90_000 / 1_000_000_000) as u64 + 90_000
                            };

                            // Measure encode turnaround time (excluding inter-frame wait)
                            let frame_period_us = 1_000_000u64 / fps as u64;
                            let elapsed_us = pull_start.elapsed().as_micros() as u64;
                            let encode_us = if elapsed_us < frame_period_us {
                                elapsed_us
                            } else {
                                elapsed_us.saturating_sub(frame_period_us).max(1_000)
                            };

                            frame_idx += 1;
                            if frame_idx == 1 {
                                info!(
                                    "First encoded video frame ready ({} bytes, keyframe={}, pts_ns={}) -> live stream flowing!",
                                    sample.data.len(),
                                    is_keyframe,
                                    sample.pts_ns
                                );
                            }


                            let frame = EncodedVideoFrame {
                                data: sample.data,
                                raw_pts_ns: sample.pts_ns,
                                pts_90k,
                                ready_at,
                                captured_at,
                                encode_us,
                                gap_us,
                                is_fresh,
                                is_keyframe,
                            };

                            // Ordered, bounded, cancellable delivery: apply brief backpressure rather
                            // than silently evicting reference frames; if consumer is genuinely stalled
                            // (>150 ms), drop and enter IDR recovery so decoder NEVER sees broken refs!
                            let mut pending = Some(frame);
                            let send_deadline = Instant::now() + Duration::from_millis(150);
                            while let Some(f) = pending.take() {
                                if worker_stop.load(Ordering::Relaxed) {
                                    break;
                                }
                                match tx.try_send(f) {
                                    Ok(()) => break,
                                    Err(crossbeam_channel::TrySendError::Full(f)) => {
                                        if Instant::now() >= send_deadline {
                                            worker_drop_cnt.fetch_add(1, Ordering::Relaxed);
                                            worker_idr_rec_cnt.fetch_add(1, Ordering::Relaxed);
                                            awaiting_idr = true;
                                            awaiting_idr_since = Some(Instant::now());
                                            worker_enc.send_force_key_unit();
                                            warn!(
                                                "Encoded video queue full (>150 ms) -> skipped frame & triggered clean IDR recovery!"
                                            );
                                            break;
                                        }
                                        pending = Some(f);
                                        std::thread::sleep(Duration::from_millis(3));
                                    }
                                    Err(crossbeam_channel::TrySendError::Disconnected(_)) => {
                                        worker_stop.store(true, Ordering::Relaxed);
                                        break;
                                    }
                                }
                            }
                        }
                        None => {
                            if sink.is_eos() {
                                debug!("Video encoder reached EOS after {} frames", frame_idx);
                                *worker_reason.lock() = Some("Video source reached EOS".to_string());
                                break;
                            }
                        }
                    }
                }
                worker_exited.store(true, Ordering::Release);
            })
            .context("spawn video encoder pull thread")?;

        Ok(Self {
            kind,
            profile: h264_profile.to_string(),
            memory_path,
            negotiated_caps,
            pipeline,
            enc_element,
            stop_flag,
            exited_flag,
            exit_reason,
            worker: Some(worker),
            capture_counter,
            fresh_counter,
            repeat_counter,
            dropped_counter,
            idr_recovery_counter,
            frames_rx: rx,
        })
    }

    pub fn has_exited(&self) -> bool {
        self.exited_flag.load(Ordering::Acquire)
    }

    pub fn exit_reason(&self) -> Option<String> {
        self.exit_reason.lock().clone()
    }

    /// Triggers an immediate hardware IDR keyframe (< 0.1 ms, e.g. on RTSP M13 `wfd_idr_request`).
    pub fn force_idr(&self) -> bool {
        self.enc_element.send_force_key_unit()
    }

    /// Dynamically adjusts target bitrate (and consistent CPB buffer) LIVE in PLAYING state!
    pub fn set_bitrate_kbps(&self, kbps: u32) -> Result<()> {
        match self.kind {
            EncoderKind::VaApiModern | EncoderKind::VaApiHevc | EncoderKind::VaApiLegacy => {
                self.enc_element.set_property_u32("bitrate", kbps)?;
                let cpb = compute_cpb_kbits(kbps);
                let _ = self.enc_element.set_property_u32("cpb-size", cpb);
            }
            EncoderKind::Nvenc | EncoderKind::X264ZeroLatency => {
                self.enc_element.set_property_u32("bitrate", kbps)?;
            }
            EncoderKind::OpenH264 => {
                self.enc_element.set_property_u32("bitrate", kbps * 1000)?;
            }
        }
        info!("Adjusted live video bitrate to {} kbps (cpb={} kbits)", kbps, compute_cpb_kbits(kbps));
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(GST_STATE_NULL);
        let _ = self.pipeline.get_state(500_000_000);
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}

impl Drop for VideoEncoderHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Readiness-checked Mutter `RecordVirtual` priming: waits for the first frame or caps negotiation
/// (up to 1.5s, aborting immediately on bus error), then waits cleanly for `GST_STATE_NULL`.
fn prime_mutter_virtual_crtc<F: FnOnce()>(
    gst: &'static GstDyn,
    node_id: u32,
    config: &VideoEncodeConfig,
    on_primed: F,
) -> Result<()> {
    let w = config.width;
    let h = config.height;
    let fps = virtual_capture_hz(config);
    let prime_desc = format!(
        "pipewiresrc name=primepw path={node_id} client-name=corpeti-prime do-timestamp=true provide-clock=false min-buffers=6 keepalive-time=100 ! \
         video/x-raw(memory:DMABuf),width={w},height={h},max-framerate={fps}/1 ! \
         vapostproc ! video/x-raw(memory:VAMemory),format=NV12,width={w},height={h} ! \
         appsink name=primesink sync=false drop=true max-buffers=1 emit-signals=false"
    );
    let prime = match gst.parse_launch(&prime_desc) {
        Ok(p) => p,
        Err(e) => {
            debug!("Skipping virtual CRTC prime (parse failed: {:#})", e);
            return Ok(());
        }
    };
    let psink = prime.get_by_name("primesink");
    let ppw = prime.get_by_name("primepw");
    if prime.set_state(GST_STATE_PLAYING).is_err() {
        let _ = prime.set_state(GST_STATE_NULL);
        return Ok(());
    }

    let t0 = Instant::now();
    let deadline = t0 + Duration::from_millis(1500);
    let mut got_ready = false;
    while Instant::now() < deadline {
        if let Some(ev) = prime.poll_bus_event() {
            debug!("Mutter virtual prime ended early ({:?}); continuing to main pipeline", ev);
            break;
        }
        if let Some(ref s) = psink {
            if s.try_pull_sample(50_000_000).is_some() {
                got_ready = true;
                break;
            }
        } else if let Some(ref pw) = ppw {
            if pw.pad_caps_string("src").is_some() {
                got_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        } else {
            break;
        }
    }
    if got_ready {
        // Run caller hook (e.g. restore primary laptop HiDPI scale in DisplayConfig) while prime
        // holds `Meta-0`, BEFORE shutting down prime and attaching the production PipeWire stream!
        on_primed();
        std::thread::sleep(Duration::from_millis(120));
    }
    let _ = prime.set_state(GST_STATE_NULL);
    let _ = prime.get_state(500_000_000);
    info!(
        "Mutter virtual CRTC prime finished in {} ms (ready={})",
        t0.elapsed().as_millis(),
        got_ready
    );
    Ok(())
}

/// Launches a PipeWire encoder pipeline and waits for real negotiated caps on `pwsrc`
/// while watching the GStreamer bus for asynchronous negotiation or source errors.
fn start_and_verify_pipewire_pipeline(
    gst: &'static GstDyn,
    desc: &str,
    timeout: Duration,
    fps: u32,
    arrivals: &ArrivalLog,
) -> Result<(Arc<GstElement>, Arc<GstElement>, GstElement, String)> {
    let pipe = Arc::new(gst.parse_launch(desc).context("parse PipeWire video pipeline")?);
    if desc.contains("name=vlimit") && !install_frame_limiter(&pipe, fps, arrivals) {
        let _ = pipe.set_state(GST_STATE_NULL);
        bail!("could not install the frame limiter probe");
    }
    let vsink = pipe
        .get_by_name("vsink")
        .ok_or_else(|| anyhow!("missing vsink in video pipeline"))?;
    let venc = Arc::new(
        pipe.get_by_name("venc")
            .ok_or_else(|| anyhow!("missing venc in video pipeline"))?,
    );
    let pwsrc = pipe.get_by_name("pwsrc");

    pipe.set_state(GST_STATE_PLAYING)
        .context("set video pipeline to PLAYING")?;

    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(ev) = pipe.poll_bus_event() {
            let _ = pipe.set_state(GST_STATE_NULL);
            let _ = pipe.get_state(300_000_000);
            match ev {
                GstBusEvent::Error(msg) => bail!("GStreamer startup error: {}", msg),
                GstBusEvent::Eos => bail!("GStreamer startup received immediate EOS"),
            }
        }
        if let Some(ref pw) = pwsrc
            && let Some(caps) = pw.pad_caps_string("src") {
                return Ok((pipe, venc, vsink, caps));
            }
        std::thread::sleep(Duration::from_millis(20));
    }

    let _ = pipe.set_state(GST_STATE_NULL);
    let _ = pipe.get_state(300_000_000);
    bail!("Timed out ({:?}) waiting for PipeWire video caps negotiation", timeout)
}

fn au_contains_idr(data: &[u8], is_hevc: bool) -> bool {
    let mut i = 0;
    while i + 4 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            let hdr_idx = if data[i + 2] == 1 {
                i + 3
            } else if data[i + 2] == 0 && data[i + 3] == 1 {
                i + 4
            } else {
                i += 1;
                continue;
            };
            if hdr_idx < data.len() {
                if is_hevc {
                    let nal_type = (data[hdr_idx] >> 1) & 0x3F;
                    if matches!(nal_type, 19..=21) {
                        return true;
                    }
                } else {
                    let nal_type = data[hdr_idx] & 0x1F;
                    if nal_type == 5 {
                        return true;
                    }
                }
            }
            i = hdr_idx;
        } else {
            i += 1;
        }
    }
    false
}

fn quick_payload_signature(data: &[u8]) -> u64 {
    // Fast FNV-1a over first 256 + last 64 bytes (zero allocations, <200 ns)
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in data.iter().take(256) {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    if data.len() > 256 {
        for &b in data[data.len() - 64..].iter() {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

/// Passes at most `fps` frames per second the moment they arrive.
///
/// `videorate` needs the *next* buffer before it releases the current one, so
/// every frame waited one compositor interval (6 ms from a 180 Hz panel, up to
/// 17 ms from a 60 Hz virtual monitor). This limiter decides on arrival and
/// never duplicates. Credit is capped at `slack`, so motion after an idle period
/// cannot burst above the negotiated rate.
#[derive(Debug, Clone)]
pub struct FrameLimiter {
    period_ns: u64,
    slack_ns: u64,
    next_ns: Option<u64>,
}

impl FrameLimiter {
    pub fn new(fps: u32) -> Self {
        let period_ns = 1_000_000_000 / fps.max(1) as u64;
        // Half a period absorbs compositor jitter (a late frame followed by an
        // early one) without dropping frames from a source already at `fps`.
        Self { period_ns, slack_ns: period_ns / 2, next_ns: None }
    }

    /// `now_ns` is a monotonic arrival time. Returns true to keep the frame.
    pub fn admit(&mut self, now_ns: u64) -> bool {
        if self.next_ns.is_some_and(|next| now_ns < next) {
            return false;
        }
        let earliest = now_ns + self.period_ns - self.slack_ns;
        self.next_ns = Some(self.next_ns.map_or(earliest, |next| (next + self.period_ns).max(earliest)));
        true
    }
}

/// Recent (PTS, arrival instant) pairs of frames admitted by the limiter,
/// used to report capture-to-send latency per encoded frame.
type ArrivalLog = Arc<parking_lot::Mutex<std::collections::VecDeque<(u64, Instant)>>>;

/// Rate requested from Mutter's virtual monitor (`VideoEncodeConfig::virtual_capture_hz`,
/// overridden by `CORPETI_VIRTUAL_HZ`). Rendering it faster than the stream shortens every
/// redraw/paint wait on that monitor; the limiter still sends `fps` frames per second.
fn virtual_capture_hz(cfg: &VideoEncodeConfig) -> u32 {
    let fps = cfg.fps.max(1);
    std::env::var("CORPETI_VIRTUAL_HZ")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(cfg.virtual_capture_hz)
        .clamp(fps, 240)
}

/// `CORPETI_VIDEORATE=1` restores the previous `videorate` rate conversion.
fn use_videorate() -> bool {
    std::env::var("CORPETI_VIDEORATE").is_ok_and(|v| v.trim() == "1")
}

/// Announces a fixed `fps` in place of PipeWire's variable rate (`framerate=0/1`).
fn with_fixed_framerate(caps: &str, fps: u32) -> Option<String> {
    let fixed = format!("framerate=(fraction){fps}/1");
    caps.contains("framerate=(fraction)0/1")
        .then(|| caps.replacen("framerate=(fraction)0/1", &fixed, 1))
}

/// Installs the frame limiter on `vlimit`, and records when each admitted frame
/// reaches the encoder so the worker can report capture-to-send latency.
///
/// Arrival is matched to the encoder's input by PTS (`vapostproc` keeps it), then
/// to its output by order: the encoder has no B-frames and emits one frame per
/// input, but it shifts output PTS (`min-pts`), so PTS cannot be matched there.
fn install_frame_limiter(pipe: &GstElement, fps: u32, arrivals: &ArrivalLog) -> bool {
    let (Some(vlimit), Some(venc)) = (pipe.get_by_name("vlimit"), pipe.get_by_name("venc")) else {
        return false;
    };
    let admitted: ArrivalLog = Default::default();
    let epoch = Instant::now();
    let mut limiter = FrameLimiter::new(fps);
    let log = admitted.clone();
    let limited = vlimit.add_buffer_probe("src", move |pts| {
        let now = Instant::now();
        let keep = limiter.admit(now.duration_since(epoch).as_nanos() as u64);
        if keep {
            let mut log = log.lock();
            if log.len() >= 16 {
                log.pop_front();
            }
            log.push_back((pts, now));
        }
        keep
    });
    let announced = vlimit.add_caps_event_rewrite("src", move |caps| with_fixed_framerate(caps, fps));
    let to_encoder = arrivals.clone();
    let tracked = venc.add_buffer_probe("sink", move |pts| {
        // Frames the leaky queue dropped never reach this point.
        let mut log = admitted.lock();
        while log.front().is_some_and(|&(p, _)| p != pts) {
            log.pop_front();
        }
        let at = log.pop_front().map_or_else(Instant::now, |(_, at)| at);
        let mut out = to_encoder.lock();
        if out.len() >= 16 {
            out.pop_front();
        }
        out.push_back((pts, at));
        true
    });
    limited && announced && tracked
}

/// Convert the compositor's variable cadence to the negotiated video clock.
fn raw_frame_rate(fps: u32, dmabuf: bool) -> String {
    let memory = if dmabuf { "(memory:DMABuf)" } else { "" };
    // drop-only counts missing output slots during idle as credit. After ten
    // seconds at 10 fps it passed 180 fps into a 30 fps stream. Use a fixed
    // cadence, allowing occasional 100 ms gaps plus scheduling jitter. A
    // shorter limit made videorate repeatedly reset on sparse input, then
    // suppress motion. Do not duplicate across a long compositor stall.
    const MAX_GAP_NS: u64 = 150_000_000;
    format!(
        "videorate skip-to-first=true max-duplication-time={MAX_GAP_NS} ! \
         video/x-raw{memory},framerate={fps}/1"
    )
}

fn pipewire_source(
    node_id: u32,
    fd: Option<RawFd>,
    is_virtual: bool,
    cfg: &VideoEncodeConfig,
    dmabuf: bool,
) -> String {
    let fps = cfg.fps.max(1);
    let fd_prop = fd.map(|f| format!("fd={f} ")).unwrap_or_default();
    let mut caps = if dmabuf {
        "video/x-raw(memory:DMABuf),pixel-aspect-ratio=1/1".to_owned()
    } else {
        "video/x-raw,format={BGRx,BGRA,RGBx,RGBA},pixel-aspect-ratio=1/1".to_owned()
    };
    if is_virtual {
        // RecordVirtual needs size/max rate upstream. Its actual stream is
        // variable (framerate=0/1), just like RecordMonitor on a physical panel.
        let hz = virtual_capture_hz(cfg);
        caps.push_str(&format!(",width={},height={},max-framerate={hz}/1", cfg.width, cfg.height));
    }
    // Feed videorate's one-buffer lookahead even when GNOME reports no damage.
    let keepalive_ms = 1_000u32.div_ceil(fps);
    // `provide-clock=false`: pipewiresrc is live, so basesrc sleeps until each
    // buffer's PTS. With the PipeWire graph clock, RecordVirtual connections
    // intermittently made every frame wait 28-35 ms on average (108 ms max),
    // starving keepalive to 2-17 fps; likely a skewed first-buffer sync anchor.
    // On the system clock the wait was 0.1 ms with a steady 30 fps (3/3 fresh
    // virtual monitors). Mirror waited <1 ms with either clock.
    let caps_and_rate = if use_videorate() {
        format!("{caps} ! {}", raw_frame_rate(fps, dmabuf))
    } else {
        // Frames pass through on arrival (see `FrameLimiter`). The caps event
        // leaving `vlimit` is rewritten to announce the negotiated rate to the
        // encoder; PipeWire itself still negotiates its variable rate (0/1).
        format!("capsfilter name=vlimit caps=\"{caps}\"")
    };
    format!(
        "pipewiresrc name=pwsrc {fd_prop}path={node_id} client-name=corpeti-cast \
         do-timestamp=true provide-clock=false min-buffers=6 keepalive-time={keepalive_ms} resend-last=true ! \
         {caps_and_rate} ! queue leaky=downstream max-size-buffers=1 max-size-time=0 max-size-bytes=0"
    )
}

fn build_pipeline_string(
    source: &VideoSourceKind,
    kind: EncoderKind,
    cfg: &VideoEncodeConfig,
    h264_profile: &str,
) -> String {
    let w = cfg.width;
    let h = cfg.height;
    let fps = cfg.fps.max(1);

    let (src_part, is_virtual) = match source {
        VideoSourceKind::PipeWire {
            node_id,
            fd,
            is_virtual,
            ..
        } => (pipewire_source(*node_id, *fd, *is_virtual, cfg, false), *is_virtual),
        VideoSourceKind::SyntheticTestPattern {
            num_buffers,
            is_live,
        } => {
            let nb = num_buffers
                .map(|n| format!("num-buffers={} ", n))
                .unwrap_or_default();
            let live = if *is_live { "is-live=true " } else { "" };
            let fmt = if matches!(kind, EncoderKind::VaApiModern | EncoderKind::VaApiHevc) {
                "format=BGRx,"
            } else {
                "format=I420,"
            };
            (
                format!(
                    "videotestsrc {live}{nb}pattern=ball ! video/x-raw,{fmt}width={w},height={h},framerate={fps}/1 ! queue max-size-buffers=1 max-size-time=0 max-size-bytes=0"
                ),
                true,
            )
        }
    };

    build_encoder_tail(&src_part, kind, cfg, h264_profile, is_virtual)
}

fn build_encoder_tail(
    src_part: &str,
    kind: EncoderKind,
    cfg: &VideoEncodeConfig,
    h264_profile: &str,
    is_virtual: bool,
) -> String {
    let w = cfg.width;
    let h = cfg.height;
    let fps = cfg.fps.max(1);
    let kbps = cfg.bitrate_kbps;
    let cpb = compute_cpb_kbits(kbps);
    let gop = cfg.gop_frames.min(fps).max(fps.min(30));
    let add_borders = if cfg.preserve_aspect_ratio {
        "true"
    } else {
        "false"
    };
    // Always force square pixels (`pixel-aspect-ratio=1/1`) on the scaled output caps:
    // - With `add-borders=true`, the scaler adds black pillarbox/letterbox bars to keep AR.
    // - With `add-borders=false`, the scaler stretches pixels to fill `w x h` AND writes SAR 1:1
    //   into H.264 SPS VUI (omitting PAR causes GStreamer to emit non-square PAR like 9/10, which
    //   spec-compliant decoders like Chromecast honour by re-pillarboxing the stretched image!).
    // For VA-API with black borders (Mirror & Window modes), adding borders in GPU VAMemory BGRx
    // before converting to NV12 guarantees true jet-black RGB(0,0,0) -> NV12 (Y=16, U=128, V=128)
    // borders instead of AMD VA-API's raw NV12 zero-fill green (0,73,0).
    let va_scale_stage = if cfg.preserve_aspect_ratio && !is_virtual {
        format!(
            "vapostproc add-borders=true ! video/x-raw(memory:VAMemory),format=BGRx,width={w},height={h},pixel-aspect-ratio=1/1 ! \
             vapostproc ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709"
        )
    } else {
        format!(
            "vapostproc add-borders=false ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709,width={w},height={h},pixel-aspect-ratio=1/1"
        )
    };

    let enc_part = match kind {
        EncoderKind::VaApiModern => {
            let prof_caps = match h264_profile {
                "constrained-baseline" => "constrained-baseline",
                "main" => "main",
                _ => "high",
            };
            let dct_cabac = if prof_caps == "constrained-baseline" {
                "cabac=false dct8x8=false"
            } else {
                "cabac=true dct8x8=true"
            };
            format!(
                "{va_scale_stage} ! \
                 queue max-size-buffers=1 max-size-time=0 max-size-bytes=0 ! \
                 vah264enc name=venc bitrate={kbps} cpb-size={cpb} rate-control=vbr target-percentage=75 b-frames=0 ref-frames=1 \
                 aud=true {dct_cabac} mbbrc=enabled key-int-max={gop} min-qp=14 max-qp=36 target-usage=7 cc-insert=false ! \
                 video/x-h264,profile={prof_caps},stream-format=byte-stream,alignment=au"
            )
        }
        EncoderKind::VaApiHevc => {
            format!(
                "{va_scale_stage} ! \
                 queue max-size-buffers=1 max-size-time=0 max-size-bytes=0 ! \
                 vah265enc name=venc bitrate={kbps} cpb-size={cpb} rate-control=cbr b-frames=0 ref-frames=1 \
                 aud=true key-int-max={gop} target-usage=1 ! \
                 video/x-h265,stream-format=byte-stream,alignment=au"
            )
        }
        EncoderKind::Nvenc => {
            format!(
                "videoconvert ! videoscale add-borders={add_borders} ! video/x-raw,format=NV12,width={w},height={h},pixel-aspect-ratio=1/1 ! \
                 nvh264enc name=venc bitrate={kbps} rc-mode=cbr zerolatency=true gop-size={gop} bframes=0 aud=true ! \
                 video/x-h264,stream-format=byte-stream,alignment=au"
            )
        }
        EncoderKind::VaApiLegacy => {
            let scale_mode = if cfg.preserve_aspect_ratio {
                " force-aspect-ratio=true"
            } else {
                " force-aspect-ratio=false"
            };
            format!(
                "vaapipostproc width={w} height={h} format=nv12{scale_mode} ! \
                 vaapih264enc name=venc bitrate={kbps} rate-control=cbr max-bframes=0 refs=1 aud=true keyframe-period={gop} ! \
                 video/x-h264,stream-format=byte-stream,alignment=au"
            )
        }
        EncoderKind::X264ZeroLatency => {
            format!(
                "videoconvert ! videoscale add-borders={add_borders} ! video/x-raw,format=I420,width={w},height={h},pixel-aspect-ratio=1/1 ! \
                 x264enc name=venc tune=zerolatency speed-preset=ultrafast sliced-threads=true \
                 bitrate={kbps} vbv-buf-capacity=100 bframes=0 ref=1 aud=true key-int-max={gop} ! \
                 video/x-h264,stream-format=byte-stream,alignment=au"
            )
        }
        EncoderKind::OpenH264 => {
            let bps = kbps.saturating_mul(1000);
            format!(
                "videoconvert ! videoscale add-borders={add_borders} ! video/x-raw,format=I420,width={w},height={h},pixel-aspect-ratio=1/1 ! \
                 openh264enc name=venc bitrate={bps} complexity=low rate-control=bitrate gop-size={gop} ! \
                 video/x-h264,stream-format=byte-stream,alignment=au"
            )
        }
    };

    if matches!(kind, EncoderKind::OpenH264) {
        warn!("Using slow OpenH264 CPU fallback — install VA-API/NVENC/x264 for optimal quality");
    }

    // Keep references ordered. Only the raw queue is allowed to evict a frame.
    if matches!(kind, EncoderKind::VaApiModern | EncoderKind::VaApiHevc) {
        format!(
            "{src_part} ! {enc_part} ! appsink name=vsink sync=false drop=false max-buffers=1 emit-signals=false"
        )
    } else {
        format!(
            "{src_part} ! {enc_part} ! h264parse config-interval=-1 ! appsink name=vsink sync=false drop=false max-buffers=1 emit-signals=false"
        )
    }
}

/// Generates a single clean black IDR frame matching `(width, height, codec)` for instant Privacy Curtain!
pub fn encode_black_idr_frame(width: u32, height: u32, codec: VideoCodec) -> Option<Vec<u8>> {
    let gst = GstDyn::global().ok()?;
    let desc = if codec == VideoCodec::Hevc && gst.has_element("vah265enc") {
        format!(
            "videotestsrc num-buffers=1 pattern=black ! video/x-raw,format=BGRx,width={width},height={height},framerate=30/1 ! \
             vapostproc ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709 ! \
             vah265enc bitrate=2000 b-frames=0 ref-frames=1 aud=true ! video/x-h265,stream-format=byte-stream,alignment=au ! appsink name=bsink sync=false"
        )
    } else if gst.has_element("vah264enc") {
        format!(
            "videotestsrc num-buffers=1 pattern=black ! video/x-raw,format=BGRx,width={width},height={height},framerate=30/1 ! \
             vapostproc ! video/x-raw(memory:VAMemory),format=NV12,colorimetry=bt709 ! \
             vah264enc bitrate=2000 b-frames=0 ref-frames=1 aud=true ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=bsink sync=false"
        )
    } else {
        format!(
            "videotestsrc num-buffers=1 pattern=black ! video/x-raw,format=I420,width={width},height={height},framerate=30/1 ! \
             openh264enc bitrate=2000000 ! video/x-h264,stream-format=byte-stream,alignment=au ! appsink name=bsink sync=false"
        )
    };
    let pipe = gst.parse_launch(&desc).ok()?;
    let sink = pipe.get_by_name("bsink")?;
    pipe.set_state(GST_STATE_PLAYING).ok()?;
    let res = sink.try_pull_sample(1_000_000_000).map(|(b, _)| b);
    let _ = pipe.set_state(GST_STATE_NULL);
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_uses_the_negotiated_rate_on_all_capture_paths() {
        let cfg = VideoEncodeConfig { fps: 30, width: 1920, height: 1080, ..Default::default() };
        for dmabuf in [true, false] {
            for virtual_display in [true, false] {
                let src = pipewire_source(17, None, virtual_display, &cfg, dmabuf);
                assert!(src.contains("keepalive-time=34"));
                assert!(src.contains("provide-clock=false"), "capture must not sync to the PipeWire graph clock");
                assert_eq!(src.contains("max-framerate=30/1"), virtual_display);
                assert!(!src.contains("videorate"), "videorate holds every frame for one input interval");
                assert!(src.contains("capsfilter name=vlimit caps=\"video/x-raw"));
                assert!(src.contains("\" ! queue leaky=downstream"));
                assert_eq!(src.contains("memory:DMABuf"), dmabuf);
                // The quoted caps (e.g. the SysMem `{BGRx,...}` list) must still parse. The
                // source is swapped for a core element: CI runners have no PipeWire plugin.
                let (_, rest) = src.split_once(" ! ").unwrap();
                GstDyn::global().unwrap().parse_launch(&format!("fakesrc ! {rest} ! fakesink")).unwrap();
            }
        }
    }

    #[test]
    fn only_the_variable_pipewire_rate_is_replaced() {
        let caps = "video/x-raw(memory:DMABuf), format=(string)DMA_DRM, framerate=(fraction)0/1, max-framerate=(fraction)60/1";
        assert_eq!(
            with_fixed_framerate(caps, 60).as_deref(),
            Some("video/x-raw(memory:DMABuf), format=(string)DMA_DRM, framerate=(fraction)60/1, max-framerate=(fraction)60/1")
        );
        assert_eq!(with_fixed_framerate("video/x-raw, framerate=(fraction)30/1", 60), None);
    }

    const MS: u64 = 1_000_000;

    fn admitted(fps: u32, arrivals: impl IntoIterator<Item = u64>) -> Vec<u64> {
        let mut limiter = FrameLimiter::new(fps);
        arrivals.into_iter().filter(|&t| limiter.admit(t)).collect()
    }

    #[test]
    fn limiter_passes_a_matching_jittery_rate_untouched() {
        // 60 Hz virtual monitor with ±3 ms compositor jitter into a 60 fps stream.
        let input: Vec<u64> = (0..600u64)
            .map(|i| 1_000 * MS + i * 16_666_667 + [0, 3, 0, 0, 2, 0][i as usize % 6] * MS - [0, 0, 3, 0, 0, 2][i as usize % 6] * MS)
            .collect();
        assert_eq!(admitted(60, input.clone()), input);
    }

    #[test]
    fn limiter_converts_a_fast_panel_without_exceeding_the_stream_rate() {
        for hz in [120u64, 144, 165, 180, 240] {
            let input = (0..hz * 10).map(|i| i * 1_000_000_000 / hz);
            let out = admitted(60, input);
            let per_second = out.len() as f64 / 10.0;
            assert!((55.0..=60.5).contains(&per_second), "{hz} Hz -> {per_second} fps");
            assert!(out.windows(2).all(|w| w[1] - w[0] >= 8 * MS), "{hz} Hz: frames closer than the slack allows");
        }
    }

    #[test]
    fn limiter_does_not_burst_after_an_idle_desktop() {
        // Ten seconds at 5 fps, then 180 Hz motion: the first second of motion
        // must stay at the stream rate, not spend idle credit.
        let idle = (0..50u64).map(|i| i * 200 * MS);
        let motion = (0..180u64).map(|i| 10_000 * MS + i * 1_000_000_000 / 180);
        let out = admitted(60, idle.chain(motion));
        let burst = out.iter().filter(|&&t| t >= 10_000 * MS).count();
        assert!(burst <= 61, "{burst} frames in the first second of motion");
        assert!(burst >= 55);
    }

    #[test]
    fn motion_after_idle_does_not_spend_missed_frames_in_a_burst() {
        // The real GStreamer element, using a virtual timeline so no desktop
        // access, GPU or wall-clock sleeps are required.
        for fps in [30u32, 60] {
            let pipeline = format!(
                "appsrc name=input is-live=true format=time \
                 caps=video/x-raw,format=I420,width=16,height=16,framerate=0/1,max-framerate=180/1 \
                 ! {} ! appsink name=out sync=false",
                raw_frame_rate(fps, false)
            );
            let pipe = GstDyn::global().unwrap().parse_launch(&pipeline).unwrap();
            let input = pipe.get_by_name("input").unwrap();
            let out = pipe.get_by_name("out").unwrap();
            pipe.set_state(GST_STATE_PLAYING).unwrap();

            const SECOND: u64 = 1_000_000_000;
            // Simulate ten seconds of sparse updates, then 180 Hz motion,
            // a complete five-second source stall and another 180 Hz burst.
            let times = (0..100).map(|i| i * SECOND / 10).chain(
                [10, 17].into_iter().flat_map(|start| {
                    (0..360).map(move |i| start * SECOND + i * SECOND / 180)
                })
            );
            let mut pixels = [0u8; 384];
            for pts in times {
                pixels[..8].copy_from_slice(&pts.to_le_bytes());
                assert!(input.push_raw_buffer(&pixels, pts, GST_CLOCK_TIME_NONE));
            }
            input.end_of_stream();
            let mut frames = Vec::new();
            while let Some((data, pts)) = out.try_pull_sample(SECOND) {
                let captured = u64::from_le_bytes(data[..8].try_into().unwrap());
                frames.push((captured, pts));
            }
            let eos = out.is_eos();
            pipe.set_state(GST_STATE_NULL).unwrap();
            assert!(eos);
            // Count distinct inputs, as the first moving picture can be
            // repeated just before the transition from sparse updates.
            for second in [10, 11, 17, 18] {
                let mut ids = frames.iter().map(|&(t, _)| t)
                    .filter(|t| t / SECOND == second).collect::<Vec<_>>();
                ids.dedup();
                assert!(ids.len().abs_diff(fps as usize) <= 1,
                    "{} distinct frames at {second}s, expected {fps}", ids.len());
                let sent = frames.iter().filter(|(_, t)| t / SECOND == second).count();
                assert!(sent.abs_diff(fps as usize) <= 1, "{sent} output frames at {second}s");
            }
            assert!(!frames.iter().any(|(_, pts)| (13..17).contains(&(pts / SECOND))));
            assert!(frames.windows(2).all(|pair| pair[1].1 > pair[0].1));
        }
    }

    #[test]
    fn stretch_mode_forces_square_pixels_so_decoders_do_not_repillarbox() {
        let cfg = VideoEncodeConfig {
            preserve_aspect_ratio: false,
            ..VideoEncodeConfig::default()
        };
        let va = build_encoder_tail("pipewiresrc", EncoderKind::VaApiModern, &cfg, "high", false);
        assert!(va.contains("vapostproc add-borders=false"));
        assert!(
            va.contains("width=1920,height=1080,pixel-aspect-ratio=1/1"),
            "expected square PAR on VA-API stretch output, got: {va}"
        );

        let x264 = build_encoder_tail(
            "pipewiresrc",
            EncoderKind::X264ZeroLatency,
            &cfg,
            "high",
            false,
        );
        assert!(x264.contains("videoscale add-borders=false"));
        assert!(
            x264.contains("width=1920,height=1080,pixel-aspect-ratio=1/1"),
            "expected square PAR on x264 stretch output, got: {x264}"
        );
    }
}
