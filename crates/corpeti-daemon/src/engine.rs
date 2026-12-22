//! Full Miracast Session Orchestration Engine:
//! Discovery (P2P + MICE) -> Transport -> WFD RTSP M1-M16 -> Native Virtual Monitor ->
//! Zero-Copy AMD/Intel VA-API -> PipeWire Virtual Audio Sink -> Pure-Rust MPEG-TS + Smooth RTP Pacer.

use anyhow::{anyhow, bail, Context, Result};
use corpeti_core::{
    AtomicPipelineMetrics, AudioCodec, AudioRoutingMode, CastDevice, CastProtocol,
    CastSessionConfig, DisplayMode, SessionState, SinkLatencyMode, TelemetrySampler, TelemetrySnapshot, VideoCodec,
};
use corpeti_media::gst_dyn::GST_CLOCK_TIME_NONE;
use corpeti_media::{
    encode_black_idr_frame, launch_presentation_on_tv, AudioRouterHandle, DisplayCaptureHandle,
    DisplayManager, VideoEncoderHandle, VideoSourceKind,
};
use corpeti_mux::{AudioPayload, MpegTsMuxer, PacerConfig, RtpPacerSender};
use corpeti_wfd::{
    ChromecastDiscovery, MiceClient, MiceDiscovery, RtspControlEvent, RtspSourceServer,
    WifiP2pDiscovery, WifiP2pSession, DEFAULT_WFD_RTSP_PORT,
};
use parking_lot::RwLock;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{mpsc, oneshot, Notify};
use tracing::{debug, error, info, warn};

/// Live commands sent to an active casting session without disconnecting the TV!
#[derive(Debug)]
pub enum LiveCommand {
    SetAudioMode(AudioRoutingMode),
    SetDisplayMode(DisplayMode),
    SetBitrate(u32),
    SetBlankScreen(bool),
    SetFreezeFrame(bool),
    ForceIdr,
    Stop,
}

/// Handle to control a running cast session and await its complete shutdown.
pub struct ActiveCastHandle {
    pub session_id: u64,
    cmd_tx: mpsc::Sender<LiveCommand>,
    stop_flag: Arc<AtomicBool>,
    done_rx: Option<oneshot::Receiver<()>>,
}

impl ActiveCastHandle {
    pub async fn send(&self, cmd: LiveCommand) -> Result<()> {
        self.cmd_tx
            .send(cmd)
            .await
            .map_err(|_| anyhow!("active cast session already stopped"))
    }

    pub async fn stop_and_wait(mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(LiveCommand::Stop).await;
        if let Some(done_rx) = self.done_rx.take() {
            let _ = tokio::time::timeout(Duration::from_secs(4), done_rx).await;
        }
    }
}

/// Shared daemon state managing device radar, active session, and live telemetry.
pub struct CastEngine {
    pub state: RwLock<SessionState>,
    pub devices: RwLock<Vec<CastDevice>>,
    pub active_config: RwLock<Option<CastSessionConfig>>,
    pub active_device_ip: RwLock<Option<IpAddr>>,
    pub latest_telemetry: RwLock<Option<TelemetrySnapshot>>,
    session_seq: AtomicU64,
    active_session_id: AtomicU64,
    active_handle: tokio::sync::Mutex<Option<ActiveCastHandle>>,
    /// DLNA media file casting (independent of the Miracast session).
    pub media: crate::media::MediaService,
}

impl CastEngine {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(SessionState::Idle),
            devices: RwLock::new(Vec::new()),
            active_config: RwLock::new(None),
            active_device_ip: RwLock::new(None),
            latest_telemetry: RwLock::new(None),
            session_seq: AtomicU64::new(0),
            active_session_id: AtomicU64::new(0),
            active_handle: tokio::sync::Mutex::new(None),
            media: Default::default(),
        })
    }

    /// Scans Wi-Fi Direct P2P (NetworkManager), LAN MS-MICE (mDNS), AND Chromecast (`_googlecast._tcp`) in parallel!
    pub async fn scan_devices(self: &Arc<Self>, duration_secs: u64) -> Result<Vec<CastDevice>> {
        let dur = Duration::from_secs(duration_secs.clamp(2, 15));
        let prev_idle = matches!(
            *self.state.read(),
            SessionState::Idle | SessionState::Error { .. }
        );
        if prev_idle {
            *self.state.write() = SessionState::Discovering;
        }

        let (p2p_res, mice_res, cast_res) = tokio::join!(
            WifiP2pDiscovery::scan_peers(dur),
            MiceDiscovery::scan_mdns(dur),
            ChromecastDiscovery::scan_mdns(dur),
        );

        let mut found = Vec::new();
        match p2p_res {
            Ok(mut list) => found.append(&mut list),
            Err(e) => warn!("Wi-Fi P2P discovery error: {:#}", e),
        }
        match mice_res {
            Ok(mut list) => found.append(&mut list),
            Err(e) => warn!("MS-MICE mDNS discovery error: {:#}", e),
        }
        match cast_res {
            Ok(mut list) => found.append(&mut list),
            Err(e) => warn!("Chromecast mDNS discovery error: {:#}", e),
        }

        *self.devices.write() = found.clone();
        if prev_idle && matches!(*self.state.read(), SessionState::Discovering) {
            *self.state.write() = SessionState::Idle;
        }
        Ok(found)
    }

    /// Connects to a Miracast (P2P, MS-MICE, Direct IP) or Chromecast receiver and launches the zero-copy pipeline!
    pub async fn start_cast(
        self: &Arc<Self>,
        device: CastDevice,
        config: CastSessionConfig,
    ) -> Result<()> {
        if !matches!(
            device.protocol,
            CastProtocol::MiracastP2p
                | CastProtocol::MiracastMice
                | CastProtocol::DirectWfd
                | CastProtocol::Chromecast
        ) {
            bail!(
                "Protocol {} is discovery-only and not yet supported for streaming",
                device.protocol
            );
        }

        // Cleanly stop and await full shutdown of any existing cast first
        self.stop_cast().await;

        let session_id = self.session_seq.fetch_add(1, Ordering::AcqRel) + 1;
        self.active_session_id.store(session_id, Ordering::Release);

        let (cmd_tx, cmd_rx) = mpsc::channel::<LiveCommand>(16);
        let (done_tx, done_rx) = oneshot::channel::<()>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        *self.active_config.write() = Some(config.clone());
        *self.active_device_ip.write() = device.ip;
        *self.latest_telemetry.write() = None;
        let needs_window_pick = !config.synthetic_source
            && matches!(config.display_mode, DisplayMode::PresentWindow { window_id: None });
        *self.state.write() = SessionState::ConnectingTransport {
            device_name: device.name.clone(),
            detail: if needs_window_pick {
                "Choose a window to cast...".into()
            } else {
                format!("Initializing {} transport...", device.protocol)
            },
        };

        let handle = ActiveCastHandle {
            session_id,
            cmd_tx,
            stop_flag: stop_flag.clone(),
            done_rx: Some(done_rx),
        };
        *self.active_handle.lock().await = Some(handle);

        let engine = self.clone();
        tokio::spawn(async move {
            let mut config = config;
            // In Single-Window mode, ask the user WHICH window to cast BEFORE touching the TV
            // so the TV doesn't switch to a black cast screen until a window is actually chosen
            // (and pressing Cancel exits cleanly to Idle with no error banner!).
            if !config.synthetic_source
                && matches!(config.display_mode, DisplayMode::PresentWindow { window_id: None })
            {
                match DisplayManager::pick_window_via_shell(&device.name).await {
                    corpeti_media::ShellWindowPick::Selected(wid) => {
                        config.display_mode = DisplayMode::PresentWindow {
                            window_id: Some(wid),
                        };
                        *engine.active_config.write() = Some(config.clone());
                    }
                    corpeti_media::ShellWindowPick::Cancelled => {
                        info!("[session={}] Window selection cancelled before connecting to '{}'", session_id, device.name);
                        if engine.active_session_id.load(Ordering::Acquire) == session_id {
                            *engine.state.write() = SessionState::Idle;
                            *engine.active_device_ip.write() = None;
                            *engine.latest_telemetry.write() = None;
                            let mut guard = engine.active_handle.lock().await;
                            if guard.as_ref().map(|h| h.session_id) == Some(session_id) {
                                *guard = None;
                            }
                        }
                        let _ = done_tx.send(());
                        return;
                    }
                    corpeti_media::ShellWindowPick::Unavailable => {
                        // Shell extension not running -> fall back to XDG Portal inside start_capture
                    }
                }
                if stop_flag.load(Ordering::Relaxed) {
                    let _ = done_tx.send(());
                    return;
                }
            }

            let result = if device.protocol == CastProtocol::Chromecast {
                crate::chromecast::run_chromecast_session(
                    session_id,
                    engine.clone(),
                    device,
                    config,
                    cmd_rx,
                    stop_flag,
                )
                .await
            } else {
                run_cast_session(
                    session_id,
                    engine.clone(),
                    device,
                    config,
                    cmd_rx,
                    stop_flag,
                )
                .await
            };

            // Only touch shared engine state if we are STILL the active session (prevents old-task races!)
            if engine.active_session_id.load(Ordering::Acquire) == session_id {
                match result {
                    Err(e) => {
                        error!("[session={}] Cast session ended with error: {:#}", session_id, e);
                        *engine.state.write() = SessionState::Error {
                            message: format!("{:#}", e),
                        };
                    }
                    Ok(()) => {
                        *engine.state.write() = SessionState::Idle;
                    }
                }
                *engine.active_device_ip.write() = None;
                *engine.latest_telemetry.write() = None;
                let mut guard = engine.active_handle.lock().await;
                if guard.as_ref().map(|h| h.session_id) == Some(session_id) {
                    *guard = None;
                }
            } else if let Err(e) = result {
                warn!("[session={}] Superseded session finished with: {:#}", session_id, e);
            }
            let _ = done_tx.send(());
        });

        Ok(())
    }

    pub async fn stop_cast(&self) {
        let handle = self.active_handle.lock().await.take();
        if let Some(h) = handle {
            h.stop_and_wait().await;
        }
        *self.active_device_ip.write() = None;
        *self.latest_telemetry.write() = None;
        *self.state.write() = SessionState::Idle;
    }

    pub async fn send_live_command(&self, cmd: LiveCommand) -> Result<()> {
        let guard = self.active_handle.lock().await;
        let h = guard
            .as_ref()
            .ok_or_else(|| anyhow!("No active cast session"))?;
        h.send(cmd).await
    }

    /// Chromecast-style presentation launcher: opens a Google Slides / YouTube / web URL fullscreen
    /// on the active virtual TV monitor (+ optional Speaker Notes on laptop!).
    pub async fn present_url(&self, url: &str, open_speaker_notes: bool) -> Result<String> {
        let monitors = DisplayManager::list_monitors().await.unwrap_or_default();
        let plan = launch_presentation_on_tv(url, &monitors, open_speaker_notes)?;
        Ok(format!("Launched {} on TV: {}", plan.kind_label, plan.tv_url))
    }
}

/// `CORPETI_PLAYOUT_MS` and `CORPETI_SINK_LATENCY` let a GUI-started cast be
/// A/B tested by restarting only the daemon, without changing saved settings.
fn apply_latency_env_overrides(session_id: u64, config: &mut CastSessionConfig) {
    if let Ok(v) = std::env::var("CORPETI_PLAYOUT_MS") {
        match v.trim().parse::<u32>() {
            Ok(ms) => {
                info!("[session={}] CORPETI_PLAYOUT_MS={} overrides playout delay", session_id, ms);
                config.playout_delay_ms = ms;
            }
            Err(_) => warn!("[session={}] Ignoring invalid CORPETI_PLAYOUT_MS='{}'", session_id, v),
        }
    }
    if let Ok(v) = std::env::var("CORPETI_SINK_LATENCY") {
        match SinkLatencyMode::parse(&v) {
            Some(mode) => {
                info!("[session={}] CORPETI_SINK_LATENCY={:?} overrides sink latency mode", session_id, mode);
                config.sink_latency_mode = mode;
            }
            None => warn!("[session={}] Ignoring invalid CORPETI_SINK_LATENCY='{}'", session_id, v),
        }
    }
}

/// TV-side latency experiments, read from the daemon environment at cast start
/// so they can be A/B tested on a real TV by restarting only the daemon.
#[derive(Debug, Default, Clone, Copy)]
struct LatencyExperiments {
    /// `CORPETI_AUDIO=off`: send no audio stream (video PID only in the PMT).
    /// Tests whether the sink slaves video to its own audio output delay.
    video_only: bool,
    /// `CORPETI_AUDIO_LEAD_MS`: audio PTS lead over PCR (default 50 ms).
    audio_lead_ms: Option<u32>,
    /// `CORPETI_PES_UNBOUNDED=1`: previous unbounded video PES length.
    unbounded_video_pes: bool,
}

impl LatencyExperiments {
    fn from_env(session_id: u64) -> Self {
        let var = |name: &str| std::env::var(name).ok().map(|v| v.trim().to_ascii_lowercase());
        let exp = Self {
            video_only: var("CORPETI_AUDIO").is_some_and(|v| matches!(v.as_str(), "off" | "0" | "none")),
            audio_lead_ms: var("CORPETI_AUDIO_LEAD_MS")
                .and_then(|v| v.parse::<u32>().ok())
                .map(|ms| ms.clamp(config_min_playout_ms(), 500)),
            unbounded_video_pes: var("CORPETI_PES_UNBOUNDED").is_some_and(|v| v == "1"),
        };
        if exp.video_only || exp.audio_lead_ms.is_some() || exp.unbounded_video_pes {
            info!("[session={}] Latency experiments active: {:?}", session_id, exp);
        }
        exp
    }
}

fn config_min_playout_ms() -> u32 {
    corpeti_core::config::MIN_PLAYOUT_DELAY_MS
}

/// The pacer finishes an IDR within 2 ms after its PCR stamp. Every PTS must
/// lead its PCR by at least 5 ms (450 ticks) so the sink never receives data
/// after its own presentation time even at 15–20 ms playout delay.
const MIN_PTS_LEAD_90K: u64 = 450;

/// How far below `pcr + offset` a PTS may sit while still honouring MIN_PTS_LEAD_90K.
fn max_lag_below_target(offset: u64, cap: u64) -> u64 {
    cap.min(offset.saturating_sub(MIN_PTS_LEAD_90K))
}

/// Keep capture spacing when it agrees with the live clock. The encoder has
/// no B-frames, so a reset must never send an earlier PTS to the decoder.
#[derive(Default)]
struct SourceClockMapper {
    anchor: Option<(u64, u64)>,
    last_src_ns: Option<u64>,
    last_pts: Option<u64>,
    /// Frame period in 90 kHz ticks; 0 keeps raw capture spacing.
    period_90k: u64,
}

impl SourceClockMapper {
    /// Frames are admitted on arrival, so capture spacing carries compositor
    /// jitter (a frame one 180 Hz vsync late, the next one on time). A sink that
    /// presents at PTS on a 60 Hz panel could then land two frames in one vsync
    /// and drop one. Spacing is snapped to whole frame periods instead.
    fn with_frame_rate(fps: u32) -> Self {
        Self { period_90k: 90_000 / fps.clamp(1, 240) as u64, ..Self::default() }
    }

    fn map_video_pts(&mut self, raw_ns: u64, pcr: u64, offset: u64) -> u64 {
        // Frames that took longer than the anchor to reach the pump may trail
        // the target (bounded by MIN_PTS_LEAD_90K). A frame that arrives
        // faster than the anchor re-anchors down at once: otherwise one slow
        // anchor frame (the first IDR, say) adds its extra delay to every
        // later frame. The anchor converges on the fastest path, so the lead
        // is `offset` for that path and shrinks only for slower frames.
        const MAX_SKEW: u64 = 1_800; // 20 ms at 90 kHz
        const MAX_AHEAD: u64 = 180; // 2 ms of scheduling jitter
        let target = pcr + offset;
        let valid = raw_ns != GST_CLOCK_TIME_NONE;
        let candidate = match (self.anchor, self.last_src_ns) {
            (Some((base_ns, base_pts)), Some(prev)) if valid && raw_ns > prev => {
                let elapsed = ((raw_ns - base_ns) as u128 * 90_000 / 1_000_000_000) as u64;
                Some((base_pts, elapsed))
            }
            _ => None,
        };
        // Late source spacing may trail the target only while PTS still leads PCR.
        // Re-anchoring is decided on the unsnapped time, so snapping cannot trigger it.
        let max_lag = max_lag_below_target(offset, MAX_SKEW);
        let period = self.period_90k;
        let pts = match candidate {
            Some((base, elapsed)) if base + elapsed <= target + MAX_AHEAD && base + elapsed + max_lag >= target => {
                match (elapsed + period / 2).checked_div(period) {
                    None => base + elapsed,
                    // One frame per period, and never closer to PCR than the minimum lead.
                    Some(frames) => (base + frames * period)
                        .max(self.last_pts.map_or(0, |prev| prev + period))
                        .max(pcr + MIN_PTS_LEAD_90K),
                }
            }
            _ => {
                self.anchor = valid.then_some((raw_ns, target));
                target
            }
        };
        self.last_src_ns = valid.then_some(raw_ns);
        let pts = pts.max(self.last_pts.map_or(0, |prev| prev + 1));
        self.last_pts = Some(pts);
        pts
    }
}

/// Align a batch of audio to its newest sample. Capture starts before the video
/// pipeline, so several packets may already be queued when the pump starts.
fn next_audio_pts(
    cursor: &mut Option<u64>,
    target: u64,
    step: u64,
    remaining: usize,
    offset: u64,
) -> Option<u64> {
    const MAX_SKEW: u64 = 4_050; // 45 ms (absorbs 21.3 ms PipeWire quantum + jitter spikes without drops)
    // With a short playout delay, queued audio has less room before it would be late.
    let max_lag = max_lag_below_target(offset, MAX_SKEW);
    let age = (remaining as u64).saturating_mul(step);
    if age > max_lag {
        return None; // discard stale startup audio, not the newest sample
    }
    let aligned = target.saturating_sub(age);
    let next = cursor.unwrap_or(aligned);
    if next > target + MAX_SKEW {
        // A backward re-anchor would present these samples twice.
        return None;
    }
    let pts = if next + max_lag < target { aligned } else { next };
    *cursor = Some(pts + step);
    Some(pts)
}

async fn run_cast_session(
    session_id: u64,
    engine: Arc<CastEngine>,
    device: CastDevice,
    mut config: CastSessionConfig,
    mut cmd_rx: mpsc::Receiver<LiveCommand>,
    stop_flag: Arc<AtomicBool>,
) -> Result<()> {
    let session_start = Instant::now();
    apply_latency_env_overrides(session_id, &mut config);
    info!(
        "[session={}] Starting cast to '{}' ({}) mode={:?} requested={}x{}@{}Hz bitrate={}kbps",
        session_id,
        device.name,
        device.protocol,
        config.display_mode,
        config.video.width,
        config.video.height,
        config.video.fps,
        config.video.bitrate_kbps
    );

    // 1. Bind WFD RTSP Source Server (prefer 7236; fall back to ephemeral port if 7236 already bound)
    let mut rtsp_server = match RtspSourceServer::bind(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        DEFAULT_WFD_RTSP_PORT,
    ))
    .await
    {
        Ok(s) => s,
        Err(_) => {
            RtspSourceServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)).await?
        }
    };
    let rtsp_port = rtsp_server.local_addr().port();
    rtsp_server.set_sink_latency_mode(config.sink_latency_mode.wfd_value());
    let playout_offset_90k = config.playout_offset_90k();
    let experiments = LatencyExperiments::from_env(session_id);
    info!(
        "[session={}] Latency: PTS leads PCR by {} ms; MS-WFDPE sink latency request={:?}",
        session_id,
        playout_offset_90k / 90,
        config.sink_latency_mode
    );

    // 2. Establish transport (Wi-Fi Direct P2P or MS-MICE TCP 7250 trigger)
    let mut p2p_session: Option<WifiP2pSession> = None;
    let mut mice_stream = None;

    match device.protocol {
        CastProtocol::MiracastP2p => {
            *engine.state.write() = SessionState::ConnectingTransport {
                device_name: device.name.clone(),
                detail: "Forming Wi-Fi Direct P2P group (5 GHz preferred)...".into(),
            };
            let sess = WifiP2pSession::connect(&device, rtsp_port, config.wps_pin.as_deref()).await?;
            p2p_session = Some(sess);
        }
        CastProtocol::MiracastMice | CastProtocol::DirectWfd => {
            let ip = device
                .ip
                .ok_or_else(|| anyhow!("{} device missing IP address", device.protocol))?;
            let mice_addr = SocketAddr::new(ip, device.port);
            *engine.state.write() = SessionState::ConnectingTransport {
                device_name: device.name.clone(),
                detail: format!("Sending MS-MICE SOURCE_READY to {}...", mice_addr),
            };
            let host = hostname_str();
            let stream = MiceClient::send_source_ready(mice_addr, &host, rtsp_port).await?;
            mice_stream = Some(stream);
        }
        other => bail!("Protocol {} is not yet supported for streaming", other),
    }

    if stop_flag.load(Ordering::Relaxed) {
        if let Some(ms) = mice_stream {
            MiceClient::send_stop(ms).await;
        }
        if let Some(p2p) = p2p_session {
            p2p.disconnect().await;
        }
        return Ok(());
    }

    // 3. Negotiate WFD RTSP M1–M7 with TV!
    *engine.state.write() = SessionState::NegotiatingRtsp {
        device_name: device.name.clone(),
    };
    let metrics = AtomicPipelineMetrics::new_shared(config.video.bitrate_kbps);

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

    let negotiation = rtsp_server
        .accept_and_negotiate(
            req_w,
            req_h,
            req_fps,
            config.audio_codec,
            0,
            metrics.clone(),
            Duration::from_secs(20),
        )
        .await
        .context("WFD RTSP M1–M7 negotiation failed");
    let mut active_rtsp = match negotiation {
        Ok(rtsp) => rtsp,
        Err(e) => {
            if let Some(p2p) = p2p_session {
                p2p.disconnect().await;
            }
            return Err(e);
        }
    };

    // Align encoder AND virtual display with what RTSP M4 actually negotiated!
    if config.video.codec == VideoCodec::Hevc {
        warn!(
            "[session={}] TV '{}' negotiated WFD-R1 H.264 ({}); switching encoder from HEVC to H.264",
            session_id, device.name, active_rtsp.negotiated.video
        );
        config.video.codec = VideoCodec::H264;
    }
    let neg_w = active_rtsp.negotiated.video.width;
    let neg_h = active_rtsp.negotiated.video.height;
    let neg_fps = active_rtsp.negotiated.video.fps;
    config.video.width = neg_w;
    config.video.height = neg_h;
    config.video.fps = neg_fps;
    // Run the Extend virtual monitor at the primary panel's refresh rate (see
    // `VideoEncodeConfig::virtual_capture_hz`).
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
            .unwrap_or(neg_fps)
            .clamp(neg_fps, 240);
        info!(
            "[session={}] Extend virtual monitor refresh: {} Hz (stream {} fps)",
            session_id, config.video.virtual_capture_hz, neg_fps
        );
    }
    if let DisplayMode::Extend {
        ref mut width,
        ref mut height,
        ref mut refresh_hz,
        ..
    } = config.display_mode
    {
        *width = neg_w;
        *height = neg_h;
        *refresh_hz = neg_fps;
    }
    *engine.active_config.write() = Some(config.clone());

    info!(
        "[session={}] Milestone 1 (RTSP PLAY) in {} ms: {} | audio={}",
        session_id,
        session_start.elapsed().as_millis(),
        active_rtsp.negotiated.video,
        active_rtsp.negotiated.audio
    );

    // 4. Pre-encode black IDR frame + start audio + bind RTP socket BEFORE starting video capture
    // so the very first hardware IDR keyframe from `video_enc` is NEVER lost during startup!
    let black_idr = encode_black_idr_frame(neg_w, neg_h, config.video.codec);
    let mut audio_router = AudioRouterHandle::start(
        &device.name,
        config.audio_mode,
        active_rtsp.negotiated.audio.codec,
        config.synthetic_source,
    )?;

    let mut rtp_sender = RtpPacerSender::connect(
        active_rtsp.negotiated.sink_rtp_addr,
        None,
        PacerConfig {
            iframe_pacing_us: config.video.iframe_pacing_us,
            pframe_pacing_us: config.video.pframe_pacing_us,
            max_burst_mbps: 120,
            batch_packets: 1,
            enable_qos_dscp: config.video.enable_qos_dscp,
            sndbuf_bytes: 4 * 1024 * 1024,
        },
        metrics.clone(),
    )?;

    // Save the laptop primary monitor's exact fractional scale (e.g. 1.33x) BEFORE creating
    // `Meta-0`, because GNOME Mutter resets `eDP-1` to 1.00x when a new virtual output appears!
    // We restore it during the brief prime phase *before* the production PipeWire stream starts.
    let saved_primary_scale = if !config.synthetic_source {
        DisplayManager::list_monitors()
            .await
            .ok()
            .and_then(|ms| ms.into_iter().find(|m| m.is_primary).map(|m| m.scale))
    } else {
        None
    };

    // 5. Start Screen Capture / Native Virtual Monitor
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
        info!(
            "[session={}] Milestone 2 (Capture Source) in {} ms: backend='{}' node={}",
            session_id,
            session_start.elapsed().as_millis(),
            dh.source.backend_name,
            dh.source.pipewire_node_id
        );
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

    // 6. Start Zero-Copy Hardware Video Encoder (with readiness-checked priming + laptop scale restore!)
    let extend_layout_restore = match config.display_mode {
        DisplayMode::Extend {
            position, scale, ..
        } if !config.synthetic_source => Some((position, scale, saved_primary_scale)),
        _ => None,
    };
    let rt_handle = tokio::runtime::Handle::current();
    let enc_res = tokio::task::spawn_blocking({
        let video_cfg = config.video.clone();
        let neg_profile = active_rtsp.negotiated.video.profile;
        move || {
            VideoEncoderHandle::start_with_prime_hook(video_source, &video_cfg, neg_profile, || {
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
    .map_err(|e| anyhow!("encoder startup task panicked: {}", e))
    .and_then(|r| r);

    let mut video_enc = match enc_res {
            Ok(v) => v,
            Err(e) => {
                // Clean up already-started audio & display before returning error!
                audio_router.stop();
                if let Some(mut dh) = display_handle {
                    dh.stop().await;
                }
                active_rtsp.request_teardown().await;
                if let Some(ms) = mice_stream {
                    MiceClient::send_stop(ms).await;
                }
                if let Some(p2p) = p2p_session {
                    p2p.disconnect().await;
                }
                return Err(e);
            }
        };

    let encoder_name = video_enc.kind.name().to_string();
    let memory_path = video_enc.memory_path.clone();
    let zero_copy = memory_path == "DMABuf";
    info!(
        "[session={}] Milestone 3 (Encoder Ready) in {} ms: encoder='{}' memory_path={} caps={:?}",
        session_id,
        session_start.elapsed().as_millis(),
        encoder_name,
        memory_path,
        video_enc.negotiated_caps
    );

    // 7. Spawn Zero-Allocation Mux + Smooth RTP Pacer Pump Thread IMMEDIATELY so first IDR is retained!
    let pump_stop = stop_flag.clone();
    let mut v_rx = video_enc.frames_rx.clone();
    let (v_swap_tx, v_swap_rx) =
        crossbeam_channel::bounded::<crossbeam_channel::Receiver<corpeti_media::EncodedVideoFrame>>(4);
    let a_rx = audio_router.frames_rx.clone();
    let a_bytes_cap = audio_router.bytes_captured.clone();
    let a_ch_drops = audio_router.channel_drops.clone();
    let neg_audio_codec = active_rtsp.negotiated.audio.codec;
    let video_is_hevc = config.video.codec == VideoCodec::Hevc;
    let blank_flag = Arc::new(AtomicBool::new(false));
    let freeze_flag = Arc::new(AtomicBool::new(false));
    let paused_flag = Arc::new(AtomicBool::new(false));
    let await_idr_flag = Arc::new(AtomicBool::new(true)); // Always start on a clean IDR with SPS+PPS!
    let first_frame_sent = Arc::new(AtomicBool::new(false));
    let pump_exited = Arc::new(AtomicBool::new(false));
    // Set while a live display-mode switch is building its new source: the old capture may
    // die first (Mutter closes a monitor mirror when a virtual monitor is added), and the
    // pump must then wait for the new source instead of ending the cast.
    let swap_pending = Arc::new(AtomicBool::new(false));
    let pump_error: Arc<parking_lot::Mutex<Option<String>>> = Arc::new(parking_lot::Mutex::new(None));

    let pump_blank = blank_flag.clone();
    let pump_freeze = freeze_flag.clone();
    let pump_paused = paused_flag.clone();
    let pump_await_idr = await_idr_flag.clone();
    let pump_first_sent = first_frame_sent.clone();
    let pump_exited_w = pump_exited.clone();
    let pump_swap_pending = swap_pending.clone();
    let pump_err_w = pump_error.clone();
    let pump_metrics = metrics.clone();

    let pump_thread = std::thread::Builder::new()
        .name("corpeti-rtp-pump".into())
        .spawn(move || {
            let mux_audio = (!experiments.video_only).then_some(neg_audio_codec);
            let mut muxer = MpegTsMuxer::new_with_video_codec(video_is_hevc, mux_audio);
            muxer.set_target_fps(neg_fps);
            muxer.set_bounded_video_pes(!experiments.unbounded_video_pes);
            let mut ts_buf = Vec::with_capacity(256 * 1024);
            let mut audio_ts_buf = Vec::with_capacity(8 * 1024);
            let mut pcr_ts_buf = Vec::with_capacity(1024);
            let mut last_black_sent = Instant::now() - Duration::from_secs(1);

            // Unified monotonic 90 kHz session master clock. PTS leads PCR by the configured
            // playout delay; a timestamp-honouring sink adds exactly this to glass-to-glass.
            let session_epoch = Instant::now();
            let mut audio_pts_cursor: Option<u64> = None;
            let mut src_clock = SourceClockMapper::with_frame_rate(neg_fps);

            let now_90k = || -> u64 {
                (session_epoch.elapsed().as_nanos() * 90_000 / 1_000_000_000) as u64 + 90_000
            };

            // Keep at least a 50 ms jitter cushion on audio PTS (handles 21.3 ms desktop
            // PipeWire quanta + window-drag/mode-switch jitter spikes without crackling) while
            // video stays at the ultra-low 20 ms playout offset (30 ms A/V delta is imperceptible).
            const MIN_AUDIO_PLAYOUT_90K: u64 = 4_500; // 50 ms
            let audio_offset_90k = match experiments.audio_lead_ms {
                Some(ms) => playout_offset_90k.max(ms as u64 * 90),
                None => playout_offset_90k.max(MIN_AUDIO_PLAYOUT_90K),
            };
            let video_only = experiments.video_only;

            let drain_audio = |muxer: &mut MpegTsMuxer,
                               rtp: &mut RtpPacerSender,
                               audio_ts_buf: &mut Vec<u8>,
                               audio_pts_cursor: &mut Option<u64>,
                               mute_audio: bool|
             -> Result<()> {
                while let Ok(aframe) = a_rx.try_recv() {
                    if mute_audio || video_only {
                        continue;
                    }
                    let pcr = now_90k();
                    let target_pts = pcr.wrapping_add(audio_offset_90k);
                    let step_90k = aframe.duration_90k().max(150);
                    let prev_cursor = *audio_pts_cursor;
                    let Some(apts) = next_audio_pts(audio_pts_cursor, target_pts, step_90k, a_rx.len(), audio_offset_90k) else {
                        pump_metrics.audio_pts_drops.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    if let Some(expected) = prev_cursor
                        && apts != expected {
                            pump_metrics.audio_pts_reanchors.fetch_add(1, Ordering::Relaxed);
                        }

                    audio_ts_buf.clear();
                    let payload = match aframe.codec {
                        AudioCodec::Lpcm48k => AudioPayload::Lpcm48kS16Le(&aframe.data),
                        AudioCodec::AacLc48k => AudioPayload::AacAdts(&aframe.data),
                        AudioCodec::Opus48k => continue,
                    };
                    muxer.mux_audio_with_pcr(payload, apts, pcr, audio_ts_buf);
                    pump_metrics.record_audio_frame(aframe.data.len());
                    rtp.send_ts_immediate(audio_ts_buf, pcr as u32)?;
                }
                Ok(())
            };

            while !pump_stop.load(Ordering::Relaxed) {
                // Accept seamless live display-mode hot-swap (Extend <-> Mirror <-> Window) with zero disconnect!
                while let Ok(new_v_rx) = v_swap_rx.try_recv() {
                    v_rx = new_v_rx;
                    src_clock = SourceClockMapper::with_frame_rate(neg_fps);
                    pump_await_idr.store(true, Ordering::Release);
                    info!("[session={}] RTP pump swapped live video source -> awaiting clean IDR", session_id);
                }

                let is_paused = pump_paused.load(Ordering::Relaxed);
                let is_blank = pump_blank.load(Ordering::Relaxed);
                let is_freeze = pump_freeze.load(Ordering::Relaxed);

                // 1. Drain pending audio (muted during Blank or RTSP Pause!)
                if let Err(e) = drain_audio(
                    &mut muxer,
                    &mut rtp_sender,
                    &mut audio_ts_buf,
                    &mut audio_pts_cursor,
                    is_blank || is_paused,
                ) {
                    warn!("[session={}] RTP audio send error: {:#}", session_id, e);
                    *pump_err_w.lock() = Some(format!("RTP audio send error: {:#}", e));
                    break;
                }

                // 2. Keep PCR flowing every <= 80 ms even during Pause/Freeze/Blank/Idle!
                let pcr_hb = now_90k();
                pcr_ts_buf.clear();
                if muxer.emit_pcr_heartbeat(pcr_hb, &mut pcr_ts_buf)
                    && let Err(e) = rtp_sender.send_ts_immediate(&pcr_ts_buf, pcr_hb as u32) {
                        warn!("[session={}] RTP PCR heartbeat error: {:#}", session_id, e);
                        *pump_err_w.lock() = Some(format!("RTP PCR send error: {:#}", e));
                        break;
                    }

                // 3. Privacy Curtain (Blank) works EVEN IF video capture is idle/stalled!
                if is_blank && !is_paused && last_black_sent.elapsed() >= Duration::from_millis(100)
                    && let Some(ref blk) = black_idr {
                        let pcr = now_90k();
                        let vpts = src_clock.map_video_pts(GST_CLOCK_TIME_NONE, pcr, playout_offset_90k);
                        ts_buf.clear();
                        muxer.mux_video_au_with_pcr(blk, vpts, pcr, &mut ts_buf);
                        if let Err(e) = rtp_sender.send_ts_burst(&ts_buf, pcr as u32, true) {
                            *pump_err_w.lock() = Some(format!("RTP blank send error: {:#}", e));
                            break;
                        }
                        last_black_sent = Instant::now();
                    }

                // 4. Pull next encoded video Access Unit (3 ms timeout keeps audio smooth during mode swaps!)
                match v_rx.recv_timeout(Duration::from_millis(3)) {
                    Ok(vframe) => {
                        if is_paused || is_blank || is_freeze {
                            continue;
                        }

                        // Measure post-encode queue age using `ready_at`
                        let queue_age_us = vframe.ready_at.elapsed().as_micros() as u64;
                        pump_metrics
                            .last_queue_age_us
                            .store(queue_age_us, Ordering::Relaxed);

                        // Reference-chain protection: if awaiting a clean IDR (startup, unblank,
                        // unfreeze, RTSP resume), discard dependent P-frames until a verified IDR!
                        if pump_await_idr.load(Ordering::Acquire) && !vframe.is_keyframe {
                            pump_metrics.record_video_drop();
                            continue;
                        }

                        let pcr = now_90k();
                        let vpts = src_clock.map_video_pts(vframe.raw_pts_ns, pcr, playout_offset_90k);

                        ts_buf.clear();
                        let m0 = Instant::now();
                        let info = muxer.mux_video_au_with_pcr(&vframe.data, vpts, pcr, &mut ts_buf);
                        let m_us = m0.elapsed().as_micros() as u64;

                        if pump_await_idr.load(Ordering::Acquire) {
                            if info.is_idr && info.has_sps && info.has_pps {
                                pump_await_idr.store(false, Ordering::Release);
                            } else {
                                pump_metrics.record_video_drop();
                                continue;
                            }
                        }

                        pump_metrics.last_mux_latency_us.store(m_us, Ordering::Relaxed);
                        pump_metrics.record_video_frame(vframe.data.len(), vframe.encode_us, info.is_idr);
                        pump_metrics.record_frame_freshness(vframe.is_fresh, vframe.gap_us);

                        // Spread large keyframes while interleaving pending audio packets mid-burst!
                        let send_res = rtp_sender.send_ts_burst_interleaved(
                            &ts_buf,
                            pcr as u32,
                            info.is_idr,
                            |rtp| {
                                drain_audio(
                                    &mut muxer,
                                    rtp,
                                    &mut audio_ts_buf,
                                    &mut audio_pts_cursor,
                                    false,
                                )
                            },
                        );
                        if let Err(e) = send_res {
                            warn!("[session={}] RTP video send error: {:#}", session_id, e);
                            *pump_err_w.lock() = Some(format!("RTP video send error: {:#}", e));
                            break;
                        }
                        if let Some(at) = vframe.captured_at {
                            pump_metrics.record_source_latency(at.elapsed().as_micros() as u64);
                        }
                        if !pump_first_sent.load(Ordering::Relaxed) {
                            pump_first_sent.store(true, Ordering::Release);
                        }
                    }
                    Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                    Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                        // Read before polling: the swap is always sent before the flag clears.
                        let swap_in_flight = pump_swap_pending.load(Ordering::Acquire);
                        // If a live display-mode swap is in flight, accept the new receiver instead of exiting!
                        if let Ok(new_v_rx) = v_swap_rx.try_recv() {
                            v_rx = new_v_rx;
                            src_clock = SourceClockMapper::with_frame_rate(neg_fps);
                            pump_await_idr.store(true, Ordering::Release);
                            continue;
                        }
                        // The old source died before the new one is ready: keep the session
                        // (and audio) going; the swap is picked up at the top of the loop.
                        if swap_in_flight {
                            std::thread::sleep(Duration::from_millis(5));
                            continue;
                        }
                        debug!("[session={}] Video channel closed -> pump exiting", session_id);
                        break;
                    }
                }
            }
            pump_exited_w.store(true, Ordering::Release);
        })
        .context("spawn RTP mux/pacer pump thread")?;

    // 8. Require a verified decodable keyframe AND successful send before reporting "Streaming"!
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
            startup_err = Some(anyhow!("{}", reason));
            break;
        }
        if pump_exited.load(Ordering::Acquire) {
            let reason = pump_error
                .lock()
                .clone()
                .unwrap_or_else(|| "RTP pump exited before first frame".into());
            startup_err = Some(anyhow!("{}", reason));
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
        negotiated_resolution: active_rtsp.negotiated.video.to_string(),
        negotiated_audio: active_rtsp.negotiated.audio.to_string(),
        encoder_name: encoder_name.clone(),
        zero_copy_dmabuf: zero_copy,
    };

    let mut terminal_error: Option<anyhow::Error> = startup_err;

    if terminal_error.is_none() && !stop_flag.load(Ordering::Relaxed) {
        info!(
            "[session={}] Milestone 4 (First IDR Sent -> STREAMING) in {} ms!",
            session_id,
            session_start.elapsed().as_millis()
        );
        *engine.state.write() = streaming_state.clone();

        // Keep the user's panel layout on the virtual monitor (no-op without Dash to Panel).
        if let Some(dh) = display_handle.as_mut() {
            dh.adopt_desktop_panel_layout().await;
        }

        // 9. Live Supervisor, 1-Second Telemetry Summary & Adaptive Bitrate Loop
        let mut sampler = TelemetrySampler::new_with_memory_path(
            encoder_name,
            zero_copy,
            memory_path.clone(),
        );
        let mut telemetry_tick = tokio::time::interval(Duration::from_millis(500));
        let mut log_tick_counter: u64 = 0;
        let mut last_log_a_cap: u64 = 0;
        let mut last_log_a_out: u64 = 0;
        let mut recent_m13_times: Vec<Instant> = Vec::new();
        let mut last_m13_at: Option<Instant> = None;
        let mut current_bitrate_kbps = config.video.bitrate_kbps;

        loop {
            tokio::select! {
                _ = display_closed_notify.notified() => {
                    terminal_error = Some(anyhow!(
                        "Display capture source was closed or permission revoked by desktop compositor"
                    ));
                    break;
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
                        terminal_error = Some(anyhow!("{}", reason));
                        break;
                    }
                    if pump_exited.load(Ordering::Acquire) {
                        let reason = pump_error
                            .lock()
                            .clone()
                            .unwrap_or_else(|| "RTP sender thread stopped unexpectedly".into());
                        terminal_error = Some(anyhow!("{}", reason));
                        break;
                    }

                    // Sync encoder-side counters into shared metrics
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

                    // Emit structured 1-second session summary (every 2nd 500ms tick)
                    log_tick_counter += 1;
                    if log_tick_counter.is_multiple_of(2) {
                        let a_cap_now = a_bytes_cap.load(Ordering::Relaxed);
                        let a_out_now = metrics.audio_bytes_encoded.load(Ordering::Relaxed);
                        let a_in_kbps = (a_cap_now.saturating_sub(last_log_a_cap) as f64 * 8.0) / 1000.0;
                        let a_out_kbps = (a_out_now.saturating_sub(last_log_a_out) as f64 * 8.0) / 1000.0;
                        last_log_a_cap = a_cap_now;
                        last_log_a_out = a_out_now;
                        let a_ch_d = a_ch_drops.load(Ordering::Relaxed);
                        let a_pts_d = metrics.audio_pts_drops.load(Ordering::Relaxed);
                        let a_pts_j = metrics.audio_pts_reanchors.load(Ordering::Relaxed);
                        let src_lat = metrics
                            .take_source_latency_ms()
                            .map_or_else(|| "n/a".to_string(), |(avg, max)| format!("{avg:.1}/{max:.1}ms"));
                        info!(
                            "[session={}] mem={} fps={:.1} fresh={:.1} repeat={} drop={} idr_rec={} gap_max={:.1}ms q_age={:.2}ms cap->send={} bitrate={:.1}Mbps audio={:.0}/{:.0}kbps(cd={} pd={} pj={}) m13={} eagain={}",
                            session_id,
                            snap.memory_path,
                            snap.video_fps,
                            snap.fresh_fps,
                            snap.repeat_frames_encoded,
                            snap.video_frames_dropped,
                            snap.idr_recoveries,
                            snap.max_frame_gap_ms,
                            snap.queue_age_us as f64 / 1000.0,
                            src_lat,
                            snap.video_bitrate_kbps / 1000.0,
                            a_in_kbps,
                            a_out_kbps,
                            a_ch_d,
                            a_pts_d,
                            a_pts_j,
                            snap.m13_idr_requests,
                            snap.socket_eagain_events
                        );
                    }

                    // Smooth Adaptive Bitrate recovery ONLY if link has been clean for 10s
                    if config.video.adaptive_bitrate
                        && current_bitrate_kbps < config.video.bitrate_kbps
                        && last_m13_at.is_none_or(|t| t.elapsed() > Duration::from_secs(10))
                    {
                        let next = (current_bitrate_kbps + 1000).min(config.video.bitrate_kbps);
                        if video_enc.set_bitrate_kbps(next).is_ok() {
                            current_bitrate_kbps = next;
                            metrics.target_bitrate_kbps.store(next as u64, Ordering::Relaxed);
                        }
                    }
                }
                Some(rtsp_ev) = active_rtsp.events_rx.recv() => {
                    match rtsp_ev {
                        RtspControlEvent::IdrRequested => {
                            info!("[session={}] TV requested instant IDR (M13) -> GstForceKeyUnit!", session_id);
                            video_enc.force_idr();
                            let now = Instant::now();
                            last_m13_at = Some(now);
                            recent_m13_times.retain(|t| now.duration_since(*t) < Duration::from_secs(5));
                            recent_m13_times.push(now);
                            let local_drops = metrics.video_frames_dropped.load(Ordering::Relaxed);
                            let local_q_us = metrics.last_queue_age_us.load(Ordering::Relaxed);
                            // Only cut bitrate for network congestion if not caused by a local sender stall
                            if config.video.adaptive_bitrate
                                && recent_m13_times.len() >= 3
                                && local_q_us < 50_000
                            {
                                let lowered = ((current_bitrate_kbps as f32 * 0.80) as u32)
                                    .max(config.video.min_bitrate_kbps);
                                if lowered < current_bitrate_kbps && video_enc.set_bitrate_kbps(lowered).is_ok() {
                                    warn!(
                                        "[session={}] Repeated M13 (local_drops={}) -> ABR lowered bitrate to {} kbps",
                                        session_id, local_drops, lowered
                                    );
                                    current_bitrate_kbps = lowered;
                                    metrics.target_bitrate_kbps.store(lowered as u64, Ordering::Relaxed);
                                }
                                recent_m13_times.clear();
                            }
                        }
                        RtspControlEvent::Paused => {
                            paused_flag.store(true, Ordering::Release);
                            *engine.state.write() = SessionState::Paused {
                                device_id: device.id.clone(),
                                device_name: device.name.clone(),
                            };
                            info!("[session={}] RTSP PAUSE -> media paused (PCR heartbeat active)", session_id);
                        }
                        RtspControlEvent::Resumed => {
                            await_idr_flag.store(true, Ordering::Release);
                            paused_flag.store(false, Ordering::Release);
                            video_enc.force_idr();
                            *engine.state.write() = streaming_state.clone();
                            info!("[session={}] RTSP PLAY resume -> requested clean IDR & restored Streaming", session_id);
                        }
                        RtspControlEvent::Teardown { reason } => {
                            info!("[session={}] RTSP session ended: {}", session_id, reason);
                            break;
                        }
                    }
                }
                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        LiveCommand::Stop => {
                            info!("[session={}] Received user Stop command -> tearing down cleanly", session_id);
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
                            info!("[session={}] Privacy Curtain (Blank Screen) -> {}", session_id, enabled);
                        }
                        LiveCommand::SetFreezeFrame(enabled) => {
                            freeze_flag.store(enabled, Ordering::Release);
                            if !enabled {
                                await_idr_flag.store(true, Ordering::Release);
                                video_enc.force_idr();
                            }
                            info!("[session={}] Hold Slide (Freeze Frame) -> {}", session_id, enabled);
                        }
                        LiveCommand::SetBitrate(kbps) => {
                            let clamped = kbps.clamp(2_000, 50_000);
                            if let Err(e) = video_enc.set_bitrate_kbps(clamped) {
                                warn!("[session={}] Live bitrate update failed: {}", session_id, e);
                            } else {
                                current_bitrate_kbps = clamped;
                                config.video.bitrate_kbps = clamped;
                                metrics.target_bitrate_kbps.store(clamped as u64, Ordering::Relaxed);
                                *engine.active_config.write() = Some(config.clone());
                            }
                        }
                        LiveCommand::SetAudioMode(mode) => {
                            if let Err(e) = audio_router.set_routing_mode(mode) {
                                warn!("[session={}] Live audio routing switch failed: {:#}", session_id, e);
                            } else {
                                config.audio_mode = mode;
                                *engine.active_config.write() = Some(config.clone());
                            }
                        }
                        LiveCommand::SetDisplayMode(mut new_mode) => {
                            // Keep already-negotiated WFD resolution/fps so the TV NEVER needs to renegotiate!
                            if let DisplayMode::Extend {
                                ref mut width,
                                ref mut height,
                                ref mut refresh_hz,
                                ..
                            } = new_mode
                            {
                                *width = neg_w;
                                *height = neg_h;
                                *refresh_hz = neg_fps;
                            }
                            if new_mode == config.display_mode
                                && !matches!(new_mode, DisplayMode::PresentWindow { window_id: None })
                            {
                                continue;
                            }
                            if config.synthetic_source {
                                config.display_mode = new_mode;
                                *engine.active_config.write() = Some(config.clone());
                                continue;
                            }
                            info!(
                                "[session={}] Live-switching display mode {:?} -> {:?} (zero disconnect!)",
                                session_id, config.display_mode, new_mode
                            );

                            // Save laptop fractional scale before creating a new Extend virtual monitor
                            let swap_prim_scale = if matches!(new_mode, DisplayMode::Extend { .. }) {
                                DisplayManager::list_monitors()
                                    .await
                                    .ok()
                                    .and_then(|ms| ms.into_iter().find(|m| m.is_primary).map(|m| m.scale))
                                    .or(saved_primary_scale)
                            } else {
                                saved_primary_scale
                            };

                            // Acquire new capture source FIRST (if user cancels Window picker or it fails,
                            // the current live cast continues uninterrupted!)
                            swap_pending.store(true, Ordering::Release);
                            match DisplayManager::start_capture(&new_mode).await {
                                Ok(new_dh) => {
                                    let new_src = VideoSourceKind::PipeWire {
                                        node_id: new_dh.source.pipewire_node_id,
                                        fd: new_dh.source.raw_fd(),
                                        is_virtual: new_dh.source.virtual_monitor_created,
                                        is_window: matches!(new_mode, DisplayMode::PresentWindow { .. }),
                                    };
                                    let swap_layout_restore = match new_mode {
                                        DisplayMode::Extend {
                                            position, scale, ..
                                        } => Some((position, scale, swap_prim_scale)),
                                        _ => None,
                                    };
                                    let rt_h = tokio::runtime::Handle::current();
                                    let mut swap_video_cfg = config.video.clone();
                                    swap_video_cfg.bitrate_kbps = current_bitrate_kbps;
                                    let neg_prof = active_rtsp.negotiated.video.profile;

                                    let new_enc_res = tokio::task::spawn_blocking(move || {
                                        VideoEncoderHandle::start_with_prime_hook(
                                            new_src,
                                            &swap_video_cfg,
                                            neg_prof,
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
                                    .map_err(|e| anyhow!("swap encoder task panicked: {}", e))
                                    .and_then(|r| r);

                                    match new_enc_res {
                                        Ok(new_enc) => {
                                            // Hot-swap into RTP pump BEFORE tearing down the old source!
                                            await_idr_flag.store(true, Ordering::Release);
                                            let _ = v_swap_tx.send(new_enc.frames_rx.clone());
                                            new_enc.force_idr();

                                            let mut old_enc = std::mem::replace(&mut video_enc, new_enc);
                                            old_enc.stop();

                                            display_closed_notify = new_dh.closed_notifier();
                                            let old_dh = display_handle.replace(new_dh);
                                            if let Some(mut odh) = old_dh {
                                                odh.stop().await;
                                            }
                                            if let Some(dh) = display_handle.as_mut() {
                                                dh.adopt_desktop_panel_layout().await;
                                            }

                                            config.display_mode = new_mode;
                                            *engine.active_config.write() = Some(config.clone());
                                            info!(
                                                "[session={}] Live display mode switch complete -> {:?}",
                                                session_id, config.display_mode
                                            );
                                        }
                                        Err(e) => {
                                            warn!(
                                                "[session={}] Failed to start encoder for live display switch ({:#}); keeping current stream",
                                                session_id, e
                                            );
                                            let mut failed_dh = new_dh;
                                            failed_dh.stop().await;
                                        }
                                    }
                                }
                                Err(e) => {
                                    warn!(
                                        "[session={}] Live display mode switch cancelled/failed ({:#}); keeping current stream",
                                        session_id, e
                                    );
                                }
                            }
                            swap_pending.store(false, Ordering::Release);
                        }
                    }
                }
            }
        }
    }

    // 10. Bulletproof Cleanup (Audio restored, Virtual Monitor removed, RTSP/MICE/P2P closed!)
    stop_flag.store(true, Ordering::Relaxed);
    drop(v_swap_tx);
    active_rtsp.request_teardown().await;
    video_enc.stop();
    audio_router.stop();
    let _ = pump_thread.join();
    if let Some(mut dh) = display_handle {
        dh.stop().await;
    }
    if let Some(ms) = mice_stream {
        MiceClient::send_stop(ms).await;
    }
    if let Some(p2p) = p2p_session {
        p2p.disconnect().await;
    }
    info!("[session={}] Cast session to '{}' completely cleaned up", session_id, device.name);

    match terminal_error {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Resolves the user-facing PC name in GNOME / systemd priority order:
/// 1. `PRETTY_HOSTNAME` from `/etc/machine-info` (GNOME Settings -> System -> About -> Device Name)
/// 2. Static hostname from `/etc/hostname`
/// 3. Kernel transient hostname from `/proc/sys/kernel/hostname`
fn hostname_str() -> String {
    if let Ok(info) = std::fs::read_to_string("/etc/machine-info")
        && let Some(pretty) = parse_pretty_hostname(&info) {
            return pretty;
        }
    for path in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
        if let Ok(s) = std::fs::read_to_string(path) {
            let trimmed = s.trim();
            if !trimmed.is_empty() && trimmed != "(none)" {
                return trimmed.to_string();
            }
        }
    }
    "Linux PC".into()
}

fn parse_pretty_hostname(machine_info: &str) -> Option<String> {
    for line in machine_info.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("PRETTY_HOSTNAME=") {
            let unquoted = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !unquoted.is_empty() {
                return Some(unquoted.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_clock_mapper_preserves_spacing_and_reanchors_on_discontinuity() {
        let mut m = SourceClockMapper::default();
        let p0 = m.map_video_pts(1_000_000_000, 90_000, 7_200);
        assert_eq!(p0, 97_200);
        // Next frame exactly 1/60s (16_666_667 ns -> 1500 ticks) later on source clock,
        // even if pump thread woke up 3ms late (pcr jumped +1770 ticks instead of +1500)
        let p1 = m.map_video_pts(1_016_666_667, 91_770, 7_200);
        assert_eq!(p1 - p0, 1_500);

        // Backwards timestamp discontinuity must re-anchor cleanly without wrap/stall
        let p2 = m.map_video_pts(500_000_000, 95_000, 7_200);
        assert_eq!(p2, 102_200);
    }

    #[test]
    fn jittery_arrivals_get_whole_frame_period_spacing_and_keep_their_lead() {
        // Captured gaps as seen from a 180 Hz panel (one vsync late, then on time),
        // plus a 1-4 ms wobble in how long each frame takes to reach the pump.
        let gaps_ms = [16.7, 22.2, 11.1, 16.7, 16.7, 17.1, 16.3, 22.2, 11.1, 27.8, 16.7, 22.2, 16.7, 11.1, 16.7];
        // At the 6 ms floor there is no room to stay on the grid: lead wins there.
        let min_offset = corpeti_core::MIN_PLAYOUT_DELAY_MS as u64 * 90;
        for offset in [min_offset, 1_800, 3_600, 7_200] {
            let mut clock = SourceClockMapper::with_frame_rate(60);
            let mut src_ns = 1_000_000_000u64;
            let mut prev: Option<u64> = None;
            for round in 0..20 {
                for (i, gap) in gaps_ms.iter().enumerate() {
                    src_ns += (gap * 1_000_000.0) as u64;
                    let delay_90k = 90 * (1 + ((i + round) * 7) % 4) as u64;
                    let pcr = 90_000 + (src_ns - 1_000_000_000) * 90 / 1_000_000 + delay_90k;
                    let pts = clock.map_video_pts(src_ns, pcr, offset);
                    assert!(pts >= pcr + MIN_PTS_LEAD_90K, "offset {offset}: lead {}", pts as i64 - pcr as i64);
                    assert!(pts <= pcr + offset + 1_500, "offset {offset}: {} ticks past the target", pts - pcr - offset);
                    if let Some(p) = prev {
                        assert!(pts > p);
                        if offset > min_offset {
                            assert!((pts - p).is_multiple_of(1_500), "offset {offset}: gap {} ticks", pts - p);
                        }
                    }
                    prev = Some(pts);
                }
            }
        }
    }

    #[test]
    fn a_slow_anchor_frame_does_not_add_its_delay_to_later_frames() {
        let mut m = SourceClockMapper::default();
        // The first frame (an IDR) reached the pump 12 ms after capture...
        let first = m.map_video_pts(1_000_000_000, 90_000 + 1_080, 1_800);
        assert_eq!(first, 90_000 + 1_080 + 1_800);
        // ...later frames take 2 ms. Their lead must return to the offset,
        // not stay 10 ms ahead of it.
        let mut pts = 0;
        for i in 1..10u64 {
            let src = 1_000_000_000 + i * 16_666_667;
            let pcr = 90_000 + i * 1_500 + 180;
            pts = m.map_video_pts(src, pcr, 1_800);
            assert!(pts <= pcr + 1_800 + 180, "frame {i} leads pcr by {}", pts - pcr);
        }
        assert!(pts >= 90_000 + 9 * 1_500 + 180 + 1_800 - 1);
    }

    #[test]
    fn video_reanchors_cannot_reverse_presentation_time_or_accumulate_latency() {
        let mut clock = SourceClockMapper::default();
        let mut prev = 0;
        // Repeated resets, an absent timestamp, gaps and delayed frames.
        for i in 0..18_000u64 {
            let pcr = 90_000 + i * 1_500 + if i % 11 == 0 { 900 } else { 0 };
            let raw = match i % 127 {
                1 => GST_CLOCK_TIME_NONE,
                2 | 3 => 0,
                45 => 8_000_000_000,
                _ => i * 1_000_000_000 / 60,
            };
            let pts = clock.map_video_pts(raw, pcr, 7_200);
            assert!(pts > prev);
            assert!(pts.abs_diff(pcr + 7_200) <= 1_800);
            prev = pts;
        }
    }

    #[test]
    fn queued_audio_is_bounded_and_never_plays_backwards() {
        for step in [900, 1_920] {
            let mut cursor = None;
            let burst: Vec<_> = (0..8).rev()
                .filter_map(|left| next_audio_pts(&mut cursor, 97_200, step, left, 7_200))
                .collect();
            assert!(burst.len() >= 2 && burst.len() < 8);
            assert!(burst.windows(2).all(|p| p[1] == p[0] + step));
            assert_eq!(burst.last(), Some(&97_200));
            assert_eq!(next_audio_pts(&mut cursor, 97_200 + step, step, 0, 7_200), Some(97_200 + step));
            assert_eq!(next_audio_pts(&mut cursor, 187_200, step, 0, 7_200), Some(187_200));
        }
    }

    #[test]
    fn browser_21ms_audio_burst_drops_zero_packets_at_50ms_audio_cushion() {
        let audio_offset = 4_500; // 50 ms
        let step = 900; // 10 ms LPCM chunk
        let mut cursor = None;
        let mut pcr = 90_000u64;
        // 1024-sample (21.3 ms) PipeWire quantum yields 2-3 chunks normally and up to 4 on a jitter spike
        for burst_idx in 0..200u64 {
            let chunks = if burst_idx % 25 == 10 {
                4
            } else if burst_idx % 3 == 0 {
                3
            } else {
                2
            };
            let mut emitted = 0;
            for rem in (0..chunks).rev() {
                let prev = cursor;
                let pts = next_audio_pts(&mut cursor, pcr + audio_offset, step, rem, audio_offset);
                assert!(pts.is_some(), "burst {burst_idx} rem {rem} dropped audio chunk!");
                if let Some(expected) = prev {
                    assert_eq!(pts, Some(expected), "burst {burst_idx} rem {rem} caused PTS jump!");
                }
                emitted += 1;
            }
            assert_eq!(emitted, chunks);
            pcr += (chunks as u64) * step;
        }
    }

    /// Offsets from the configurable floor up to the old fixed 80 ms.
    fn offsets() -> impl Iterator<Item = u64> {
        let min = corpeti_core::MIN_PLAYOUT_DELAY_MS as u64 * 90;
        [min, 3_600, 4_500, 7_200].into_iter()
    }

    #[test]
    fn video_pts_always_leads_pcr_by_idr_pacing_even_at_minimum_offset() {
        // 20 ms is below the config floor, but the mapper must hold the lead on its own.
        for offset in offsets().chain([1_800]) {
            let mut clock = SourceClockMapper::default();
            for i in 0..20_000u64 {
                // Source frames stay on a 60 Hz grid while the pump wakes up
                // increasingly late (slow encode/queue), then catches up.
                let late = (i % 40) * 45; // 0..~19.5 ms
                let pcr = 90_000 + i * 1_500 + late;
                let raw = if i % 97 == 5 { GST_CLOCK_TIME_NONE } else { i * 1_000_000_000 / 60 };
                let pts = clock.map_video_pts(raw, pcr, offset);
                assert!(
                    pts >= pcr + MIN_PTS_LEAD_90K,
                    "offset {offset}: frame {i} pts {pts} only leads pcr {pcr} by {}",
                    pts as i64 - pcr as i64
                );
            }
        }
    }

    #[test]
    fn audio_pts_always_leads_pcr_by_idr_pacing_even_at_minimum_offset() {
        for offset in offsets() {
            for step in [450, 900, 1_920] {
                let mut cursor = None;
                let mut pcr = 90_000u64;
                for i in 0..5_000u64 {
                    // Queued bursts (pump busy pacing an IDR), late wake-ups and
                    // a cursor that falls behind the live clock.
                    let remaining = [0usize, 0, 1, 3, 7][(i % 5) as usize];
                    pcr += step + if i % 13 == 0 { 2_700 } else { 0 };
                    if let Some(pts) = next_audio_pts(&mut cursor, pcr + offset, step, remaining, offset) {
                        assert!(
                            pts >= pcr + MIN_PTS_LEAD_90K,
                            "offset {offset} step {step}: pts {pts} leads pcr {pcr} by {}",
                            pts as i64 - pcr as i64
                        );
                    }
                }
            }
        }
    }
}
