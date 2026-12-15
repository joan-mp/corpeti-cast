//! Android JNI bridge exposing Corpeti Cast's ultra-low-latency Rust WFD/MICE + MPEG-TS/RTP
//! streaming engine (`corpeti-core`, `corpeti-wfd`, `corpeti-mux`) to Kotlin.
//!
//! All latency optimizations from the Linux caster carry over identically:
//! - MS-MICE LAN signaling (TCP 7250) + full WFD R1/R2 RTSP M1–M16 + MS-WFDPE low-latency request
//! - H.264 SPS `DPB=1` / `max_num_reorder_frames=0` patching inside `MpegTsMuxer`
//! - Pure-Rust microsecond smooth RTP pacer with DSCP AF41 WMM Video QoS + 4 MB `SO_SNDBUF`
//! - 0 ms WFD LPCM 48 kHz stereo audio interleaved mid-burst during IDR keyframes
//! - Strict monotonic 90 kHz PCR/PTS clock with 20 ms default video playout & 50 ms audio cushion
//! - Instant RTSP M13 IDR keyframe request forwarding to Android `MediaCodec`

use anyhow::{Context, Result};
use corpeti_core::chromecast::{
    self, APP_CHROME_MIRRORING, CastChannel, CastStreamingConfig, CastStreamingSender,
    NS_RECEIVER, negotiate_streaming, parse_receiver_status,
};
use corpeti_core::{
    AtomicPipelineMetrics, AudioCodec, CastSessionConfig, SinkLatencyMode, TelemetrySampler,
    TelemetrySnapshot,
};
use corpeti_mux::h264::H264Normalizer;
use corpeti_mux::{AudioPayload, MpegTsMuxer, PacerConfig, RtpPacerSender};
use corpeti_wfd::{
    DEFAULT_WFD_RTSP_PORT, MiceClient, MiceDiscovery, MiceSession, RtspControlEvent,
    RtspSourceServer,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use jni::JNIEnv;
use jni::objects::{JByteArray, JByteBuffer, JClass, JString};
use jni::sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong, jstring};
use parking_lot::Mutex;
use serde::Serialize;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tokio::runtime::Runtime;
use tracing::{info, warn};

/// Event codes polled by Android's Kotlin service via `nativePollEvent`.
pub const EVENT_NONE: i32 = 0;
pub const EVENT_IDR_REQUESTED: i32 = 1;
pub const EVENT_PAUSED: i32 = 2;
pub const EVENT_RESUMED: i32 = 3;
pub const EVENT_TEARDOWN: i32 = 4;
pub const EVENT_LOCAL_IDR_REQUESTED: i32 = 5;

#[cfg(target_os = "android")]
mod media;

#[cfg(target_os = "android")]
mod android_log {
    use std::ffi::CString;
    use std::fmt::Write as _;
    use std::os::raw::{c_char, c_int};
    use std::sync::Once;
    use tracing::field::{Field, Visit};
    use tracing::{Event, Level, Metadata, Subscriber};

    unsafe extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    struct MsgVisitor(String);
    impl Visit for MsgVisitor {
        fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            if field.name() == "message" {
                let _ = write!(self.0, "{:?}", value);
            } else {
                let _ = write!(self.0, "{}={:?}", field.name(), value);
            }
        }
        fn record_str(&mut self, field: &Field, value: &str) {
            if !self.0.is_empty() {
                self.0.push(' ');
            }
            if field.name() == "message" {
                self.0.push_str(value);
            } else {
                let _ = write!(self.0, "{}={}", field.name(), value);
            }
        }
    }

    struct AndroidLogSubscriber;
    impl Subscriber for AndroidLogSubscriber {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            *metadata.level() <= Level::INFO
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &Event<'_>) {
            let meta = event.metadata();
            let prio: c_int = match *meta.level() {
                Level::ERROR => 6,
                Level::WARN => 5,
                Level::INFO => 4,
                Level::DEBUG => 3,
                Level::TRACE => 2,
            };
            let mut vis = MsgVisitor(String::with_capacity(128));
            event.record(&mut vis);
            let line = format!("[{}] {}", meta.target(), vis.0);
            if let (Ok(tag), Ok(text)) = (CString::new("CorpetiRust"), CString::new(line)) {
                unsafe {
                    __android_log_write(prio, tag.as_ptr(), text.as_ptr());
                }
            }
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    static INIT: Once = Once::new();
    pub fn init() {
        INIT.call_once(|| {
            let _ = tracing::subscriber::set_global_default(AndroidLogSubscriber);
        });
    }
}

fn ensure_logging() {
    #[cfg(target_os = "android")]
    android_log::init();
}

const MIN_PTS_LEAD_90K: u64 = 450; // 5 ms safety lead above PCR
const MIN_AUDIO_PLAYOUT_90K: u64 = 7_200; // 80 ms cushion absorbs Android AudioFlinger + Wi-Fi bursts

static LAST_ERROR: OnceLock<Mutex<String>> = OnceLock::new();
static RUNTIME: OnceLock<Runtime> = OnceLock::new();

fn last_error_slot() -> &'static Mutex<String> {
    LAST_ERROR.get_or_init(|| Mutex::new(String::new()))
}

fn set_last_error(msg: impl Into<String>) {
    *last_error_slot().lock() = msg.into();
}

fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("corpeti-rt")
            .build()
            .expect("create tokio runtime")
    })
}

struct VideoPacket {
    data: Vec<u8>,
    pts_us: u64,
    is_keyframe: bool,
    ready_at: Instant,
}

struct AudioPacket {
    codec: AudioCodec,
    data: Vec<u8>,
    samples_per_channel: u32,
}

impl AudioPacket {
    fn duration_90k(&self) -> u64 {
        (self.samples_per_channel as u64 * 90_000) / 48_000
    }
}

#[derive(Default)]
struct SourceClockMapper {
    anchor: Option<(u64, u64)>,
    last_src_us: Option<u64>,
    last_pts: Option<u64>,
    /// Frame period in 90 kHz ticks; 0 keeps raw source spacing.
    period_90k: u64,
}

fn max_lag_below_target(offset: u64, cap: u64) -> u64 {
    cap.min(offset.saturating_sub(MIN_PTS_LEAD_90K))
}

impl SourceClockMapper {
    /// Spacing is snapped to whole frame periods, so a sink presenting at PTS
    /// on a 60 Hz panel never gets two frames in one vsync.
    fn with_frame_rate(fps: u32) -> Self {
        Self {
            period_90k: 90_000 / fps.clamp(1, 240) as u64,
            ..Self::default()
        }
    }

    fn map_video_pts(&mut self, pts_us: u64, pcr: u64, offset: u64) -> u64 {
        // Frames slower than the anchor (MediaCodec takes 20-35 ms on a complex IDR) may trail
        // the target by up to 50 ms, bounded by MIN_PTS_LEAD_90K, so they keep exact CFR
        // spacing. A frame faster than the anchor re-anchors down at once: otherwise one slow
        // anchor frame (the first IDR, say) adds its extra delay to every later frame for the
        // whole session. The anchor converges on the fastest path, whose lead is `offset`.
        const MAX_SKEW: u64 = 4_500; // 50 ms at 90 kHz
        const MAX_AHEAD: u64 = 180; // 2 ms of scheduling jitter
        let target = pcr + offset;
        let valid = pts_us > 0;
        let candidate = match (self.anchor, self.last_src_us) {
            (Some((base_us, base_pts)), Some(prev)) if valid && pts_us > prev => {
                let elapsed = ((pts_us - base_us) as u128 * 90_000 / 1_000_000) as u64;
                Some((base_pts, elapsed))
            }
            _ => None,
        };
        // Re-anchoring is decided on the unsnapped time, so snapping cannot trigger it.
        let max_lag = max_lag_below_target(offset, MAX_SKEW);
        let period = self.period_90k;
        let mut reanchored = false;
        let pts = match candidate {
            Some((base, elapsed))
                if base + elapsed <= target + MAX_AHEAD && base + elapsed + max_lag >= target =>
            {
                match (elapsed + period / 2).checked_div(period) {
                    None => base + elapsed,
                    // One frame per period, and never closer to PCR than the minimum lead.
                    Some(frames) => (base + frames * period)
                        .max(self.last_pts.map_or(0, |prev| prev + period))
                        .max(pcr + MIN_PTS_LEAD_90K),
                }
            }
            _ => {
                reanchored = true;
                target
            }
        };
        self.last_src_us = valid.then_some(pts_us);
        // Never emit sub-8ms micro-bursts (<= 120 Hz) even across a forced clock re-anchor.
        let pts = pts.max(self.last_pts.map_or(0, |prev| prev + 750));
        if reanchored {
            // Anchor on what was sent: when the floor above held the PTS up, the next frames
            // re-anchor again and step down by up to half a frame each until on target.
            self.anchor = valid.then_some((pts_us, pts));
        }
        self.last_pts = Some(pts);
        pts
    }
}

fn next_audio_pts(
    cursor: &mut Option<u64>,
    target: u64,
    step: u64,
    remaining: usize,
    offset: u64,
) -> Option<u64> {
    const MAX_SKEW: u64 = 3_150; // 35 ms keeps audio tightly synced without ±70 ms drift swings
    let max_lag = max_lag_below_target(offset, MAX_SKEW);
    let age = (remaining as u64).saturating_mul(step);
    if age > max_lag {
        return None;
    }
    let aligned = target.saturating_sub(age);
    let next = cursor.unwrap_or(aligned);
    if next > target + MAX_SKEW {
        return None;
    }
    let pts = if next + max_lag < target {
        aligned
    } else {
        next
    };
    *cursor = Some(pts + step);
    Some(pts)
}

#[derive(Debug, Clone, Serialize)]
pub struct NegotiatedInfo {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub video_codec: String,
    pub audio_codec: String,
    pub sink_rtp_addr: String,
    pub sink_latency_mode: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionStats {
    pub active: bool,
    pub paused: bool,
    pub fps: f64,
    pub video_bitrate_kbps: f64,
    pub audio_bitrate_kbps: f64,
    pub audio_drops: u64,
    pub audio_jumps: u64,
    pub pace_latency_us: u64,
    pub m13_idr_requests: u64,
    pub socket_eagain_events: u64,
    pub uptime_secs: f64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct DiscoveredMiceDevice {
    id: String,
    name: String,
    ip: String,
    port: u16,
}

/// Live Android Miracast session managed in Rust.
pub struct AndroidCastSession {
    pub negotiated: NegotiatedInfo,
    video_hevc: bool,
    video_tx: Sender<VideoPacket>,
    video_rx_for_drop: Receiver<VideoPacket>,
    audio_tx: Sender<AudioPacket>,
    audio_rx_for_drop: Receiver<AudioPacket>,
    lpcm_accum: Mutex<Vec<u8>>,
    codec_config: Mutex<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    teardown_done: AtomicBool,
    paused_flag: Arc<AtomicBool>,
    ended_flag: Arc<AtomicBool>,
    idr_pending: Arc<AtomicBool>,
    local_idr_pending: Arc<AtomicBool>,
    await_idr_flag: Arc<AtomicBool>,
    event_state: Arc<AtomicU32>,
    error_slot: Arc<Mutex<Option<String>>>,
    metrics: Arc<AtomicPipelineMetrics>,
    sampler: Mutex<TelemetrySampler>,
    rtsp_teardown_tx: Mutex<Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<()>>>>,
    mice_stream: Mutex<Option<MiceSession>>,
    cast_teardown: Mutex<Option<(Arc<CastChannel>, String)>>,
    pump_thread: Mutex<Option<JoinHandle<()>>>,
}

impl AndroidCastSession {
    #[allow(clippy::too_many_arguments)]
    pub fn start(
        target_ip: &str,
        mice_port: u16,
        source_device_name: &str,
        width: u32,
        height: u32,
        fps: u32,
        video_hevc: bool,
        bitrate_kbps: u32,
        playout_delay_ms: u32,
        sink_latency_mode: &str,
        audio_enabled: bool,
        prefer_aac: bool,
    ) -> Result<Self> {
        ensure_logging();
        let ip: IpAddr = target_ip
            .trim()
            .parse()
            .with_context(|| format!("invalid target IP '{}'", target_ip))?;
        let mice_addr = SocketAddr::new(ip, mice_port);

        let cfg = CastSessionConfig {
            playout_delay_ms,
            sink_latency_mode: SinkLatencyMode::parse(sink_latency_mode)
                .unwrap_or(SinkLatencyMode::Low),
            ..CastSessionConfig::default()
        };
        let playout_offset_90k = cfg.playout_offset_90k();

        let metrics = AtomicPipelineMetrics::new_shared(bitrate_kbps);
        let preferred_audio = if prefer_aac {
            AudioCodec::AacLc48k
        } else {
            AudioCodec::Lpcm48k
        };
        let friendly = if source_device_name.trim().is_empty() {
            "Corpeti Cast Android"
        } else {
            source_device_name.trim()
        };

        let (mice_stream, mut active_rtsp) = runtime().block_on(async {
            let mut rtsp_server = match RtspSourceServer::bind(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                DEFAULT_WFD_RTSP_PORT,
            ))
            .await
            {
                Ok(s) => s,
                Err(_) => {
                    RtspSourceServer::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0))
                        .await?
                }
            };
            let rtsp_port = rtsp_server.local_addr().port();
            rtsp_server.set_sink_latency_mode(cfg.sink_latency_mode.wfd_value());

            // Retry on ECONNREFUSED (os error 111): LG/Samsung TVs often close port 7250
            // for 1-5 seconds while tearing down a previous Screen Share session before reopening it.
            let backoffs_ms = [350u64, 550, 800, 1000, 1200, 1500];
            let mut last_err: Option<anyhow::Error> = None;
            let mut connected_stream = None;
            for attempt in 0..=backoffs_ms.len() {
                match MiceClient::send_source_ready(mice_addr, friendly, rtsp_port).await {
                    Ok(s) => {
                        connected_stream = Some(s);
                        break;
                    }
                    Err(e) => {
                        let is_refused = e.chain().any(|cause| {
                            cause
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|ioe| ioe.kind() == std::io::ErrorKind::ConnectionRefused)
                        });
                        if is_refused && attempt < backoffs_ms.len() {
                            warn!(
                                "MS-MICE connect to {} refused (attempt {}/{}) -> retrying in {} ms",
                                mice_addr,
                                attempt + 1,
                                backoffs_ms.len() + 1,
                                backoffs_ms[attempt]
                            );
                            tokio::time::sleep(Duration::from_millis(backoffs_ms[attempt])).await;
                            last_err = Some(e);
                            continue;
                        }
                        if is_refused {
                            return Err(anyhow::anyhow!(
                                "TV refused connection on {}:{} — wait a few seconds or make sure the TV is awake and Screen Share is enabled",
                                ip,
                                mice_port
                            ));
                        }
                        return Err(e);
                    }
                }
            }
            let stream = connected_stream.ok_or_else(|| {
                last_err.unwrap_or_else(|| anyhow::anyhow!("Failed to connect to {}", mice_addr))
            })?;

            let active = rtsp_server
                .accept_and_negotiate(
                    width,
                    height,
                    fps,
                    preferred_audio,
                    0, // Match Linux: don't advertise an unbound server_port in RTSP M6 SETUP
                    metrics.clone(),
                    Duration::from_secs(20),
                )
                .await?;
            Ok::<_, anyhow::Error>((stream, active))
        })?;

        // WFD-R1 negotiates H.264 (`wfd_video_formats`), so match Linux `corpeti-daemon`:
        // never emit HEVC TS packets onto a WFD-R1 H.264 session.
        let video_hevc = if video_hevc {
            warn!("TV negotiated WFD-R1 H.264; forcing H.264 instead of HEVC");
            false
        } else {
            false
        };
        let neg = active_rtsp.negotiated.clone();
        let negotiated = NegotiatedInfo {
            width: neg.video.width,
            height: neg.video.height,
            fps: neg.video.fps,
            video_codec: if video_hevc {
                "hevc".into()
            } else {
                "h264".into()
            },
            audio_codec: if !audio_enabled {
                "none".into()
            } else {
                match neg.audio.codec {
                    AudioCodec::AacLc48k => "aac".into(),
                    AudioCodec::Lpcm48k => "lpcm".into(),
                    AudioCodec::Opus48k => "opus".into(),
                }
            },
            sink_rtp_addr: neg.sink_rtp_addr.to_string(),
            sink_latency_mode: neg.sink_latency_mode.map(|s| s.to_string()),
        };

        let mut rtp_sender = RtpPacerSender::connect(
            neg.sink_rtp_addr,
            None,
            PacerConfig {
                iframe_pacing_us: 6_000, // Spread large phone IDRs across 8-packet A-MPDU trains
                pframe_pacing_us: 2_000,
                max_burst_mbps: 60,
                batch_packets: 8, // 8-pkt (~10.6 KB) A-MPDU trains -> 802.11ax Block-Ack protection!
                enable_qos_dscp: false, // AC_BE avoids Pixel bcmdhd AC_VI short-retry tx_bad drops (24x lower loss!)
                sndbuf_bytes: 4 * 1024 * 1024,
            },
            metrics.clone(),
        )?;

        let (video_tx, video_rx) = bounded::<VideoPacket>(8);
        let video_rx_for_drop = video_rx.clone();
        let (audio_tx, audio_rx) = bounded::<AudioPacket>(64);
        let audio_rx_for_drop = audio_rx.clone();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(false));
        let ended_flag = Arc::new(AtomicBool::new(false));
        let idr_pending = Arc::new(AtomicBool::new(false));
        let local_idr_pending = Arc::new(AtomicBool::new(false));
        let await_idr_flag = Arc::new(AtomicBool::new(true));
        let event_state = Arc::new(AtomicU32::new(EVENT_NONE as u32));
        let error_slot = Arc::new(Mutex::new(None));

        // Forward RTSP control events (M13 IDR, PAUSE, PLAY, TEARDOWN) into lock-free flags.
        let (teardown_tx, mut teardown_rx) =
            tokio::sync::oneshot::channel::<tokio::sync::oneshot::Sender<()>>();
        let ev_paused = paused_flag.clone();
        let ev_ended = ended_flag.clone();
        let ev_idr = idr_pending.clone();
        let ev_await_idr = await_idr_flag.clone();
        let ev_code = event_state.clone();
        let ev_stop = stop_flag.clone();
        let ev_err = error_slot.clone();

        runtime().spawn(async move {
            loop {
                tokio::select! {
                    res = &mut teardown_rx => {
                        active_rtsp.request_teardown().await;
                        if let Ok(done_tx) = res {
                            let _ = done_tx.send(());
                        }
                        break;
                    }
                    ev = active_rtsp.events_rx.recv() => {
                        match ev {
                            Some(RtspControlEvent::IdrRequested) => {
                                ev_idr.store(true, Ordering::Release);
                            }
                            Some(RtspControlEvent::Paused) => {
                                ev_paused.store(true, Ordering::Release);
                                ev_code.store(EVENT_PAUSED as u32, Ordering::Release);
                            }
                            Some(RtspControlEvent::Resumed) => {
                                ev_paused.store(false, Ordering::Release);
                                ev_await_idr.store(true, Ordering::Release);
                                ev_idr.store(true, Ordering::Release);
                                ev_code.store(EVENT_RESUMED as u32, Ordering::Release);
                            }
                            Some(RtspControlEvent::Teardown { reason }) => {
                                info!("Android RTSP teardown: {}", reason);
                                if !ev_stop.load(Ordering::Relaxed) {
                                    *ev_err.lock() = Some(reason);
                                }
                                ev_ended.store(true, Ordering::Release);
                                ev_stop.store(true, Ordering::Release);
                                ev_code.store(EVENT_TEARDOWN as u32, Ordering::Release);
                                break;
                            }
                            None => {
                                ev_ended.store(true, Ordering::Release);
                                ev_stop.store(true, Ordering::Release);
                                ev_code.store(EVENT_TEARDOWN as u32, Ordering::Release);
                                break;
                            }
                        }
                    }
                }
            }
        });

        let neg_audio = if audio_enabled {
            Some(neg.audio.codec)
        } else {
            None
        };
        let pump_stop = stop_flag.clone();
        let pump_paused = paused_flag.clone();
        let pump_ended = ended_flag.clone();
        let pump_await_idr = await_idr_flag.clone();
        let pump_err = error_slot.clone();
        let pump_metrics = metrics.clone();

        let neg_fps = neg.video.fps;
        let pump_thread = std::thread::Builder::new()
            .name("corpeti-android-pump".into())
            .spawn(move || {
                let mut muxer = MpegTsMuxer::new_with_video_codec(video_hevc, neg_audio);
                muxer.set_target_fps(neg_fps);
                let mut ts_buf = Vec::with_capacity(256 * 1024);
                let mut audio_ts_buf = Vec::with_capacity(8 * 1024);
                let mut pcr_ts_buf = Vec::with_capacity(1024);

                let session_epoch = Instant::now();
                let mut src_clock = SourceClockMapper::with_frame_rate(neg_fps);
                let mut audio_pts_cursor: Option<u64> = None;
                let mut first_video_sent = false;

                let now_90k = || -> u64 {
                    (session_epoch.elapsed().as_nanos() * 90_000 / 1_000_000_000) as u64 + 90_000
                };
                let audio_offset_90k = playout_offset_90k.max(MIN_AUDIO_PLAYOUT_90K);

                let drain_audio = |muxer: &mut MpegTsMuxer,
                                   rtp: &mut RtpPacerSender,
                                   audio_ts_buf: &mut Vec<u8>,
                                   audio_pts_cursor: &mut Option<u64>,
                                   mute: bool|
                 -> Result<()> {
                    while let Ok(aframe) = audio_rx.try_recv() {
                        if mute || neg_audio.is_none() {
                            continue;
                        }
                        let pcr = now_90k();
                        let target_pts = pcr.wrapping_add(audio_offset_90k);
                        let step_90k = aframe.duration_90k().max(150);
                        let prev_cursor = *audio_pts_cursor;
                        let Some(apts) = next_audio_pts(
                            audio_pts_cursor,
                            target_pts,
                            step_90k,
                            audio_rx.len(),
                            audio_offset_90k,
                        ) else {
                            pump_metrics.audio_pts_drops.fetch_add(1, Ordering::Relaxed);
                            continue;
                        };
                        if let Some(expected) = prev_cursor
                            && apts != expected
                        {
                            pump_metrics
                                .audio_pts_reanchors
                                .fetch_add(1, Ordering::Relaxed);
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
                    let is_paused = pump_paused.load(Ordering::Relaxed);

                    if let Err(e) = drain_audio(
                        &mut muxer,
                        &mut rtp_sender,
                        &mut audio_ts_buf,
                        &mut audio_pts_cursor,
                        is_paused || !first_video_sent,
                    ) {
                        warn!("Android RTP audio send error: {:#}", e);
                        *pump_err.lock() = Some(format!("RTP audio send error: {:#}", e));
                        break;
                    }

                    if first_video_sent {
                        let pcr_hb = now_90k();
                        pcr_ts_buf.clear();
                        if muxer.emit_pcr_heartbeat(pcr_hb, &mut pcr_ts_buf)
                            && let Err(e) = rtp_sender.send_ts_immediate(&pcr_ts_buf, pcr_hb as u32)
                        {
                            warn!("Android RTP PCR send error: {:#}", e);
                            *pump_err.lock() = Some(format!("RTP PCR send error: {:#}", e));
                            break;
                        }
                    }

                    match video_rx.recv_timeout(Duration::from_millis(3)) {
                        Ok(vframe) => {
                            if is_paused {
                                continue;
                            }
                            let q_us = vframe.ready_at.elapsed().as_micros() as u64;
                            pump_metrics
                                .last_queue_age_us
                                .store(q_us, Ordering::Relaxed);

                            if pump_await_idr.load(Ordering::Acquire) && !vframe.is_keyframe {
                                pump_metrics.record_video_drop();
                                continue;
                            }

                            let pcr = now_90k();
                            let vpts =
                                src_clock.map_video_pts(vframe.pts_us, pcr, playout_offset_90k);

                            ts_buf.clear();
                            let m0 = Instant::now();
                            let info =
                                muxer.mux_video_au_with_pcr(&vframe.data, vpts, pcr, &mut ts_buf);
                            pump_metrics
                                .last_mux_latency_us
                                .store(m0.elapsed().as_micros() as u64, Ordering::Relaxed);

                            if pump_await_idr.load(Ordering::Acquire) {
                                if info.is_idr && info.has_sps && info.has_pps {
                                    pump_await_idr.store(false, Ordering::Release);
                                } else {
                                    pump_metrics.record_video_drop();
                                    continue;
                                }
                            }

                            pump_metrics.record_video_frame(vframe.data.len(), 0, info.is_idr);
                            first_video_sent = true;

                            if let Err(e) = rtp_sender.send_ts_burst_interleaved(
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
                            ) {
                                warn!("Android RTP video send error: {:#}", e);
                                *pump_err.lock() = Some(format!("RTP video send error: {:#}", e));
                                break;
                            }
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
                pump_ended.store(true, Ordering::Release);
            })
            .context("spawn android RTP pump thread")?;

        let enc_label = if video_hevc {
            "Android MediaCodec HEVC"
        } else {
            "Android MediaCodec H.264"
        };

        Ok(Self {
            negotiated,
            video_hevc,
            video_tx,
            video_rx_for_drop,
            audio_tx,
            audio_rx_for_drop,
            lpcm_accum: Mutex::new(Vec::with_capacity(4096)),
            codec_config: Mutex::new(Vec::new()),
            stop_flag,
            teardown_done: AtomicBool::new(false),
            paused_flag,
            ended_flag,
            idr_pending,
            local_idr_pending,
            await_idr_flag,
            event_state,
            error_slot,
            metrics,
            sampler: Mutex::new(TelemetrySampler::new_with_memory_path(
                enc_label, true, "Surface",
            )),
            rtsp_teardown_tx: Mutex::new(Some(teardown_tx)),
            mice_stream: Mutex::new(Some(mice_stream)),
            cast_teardown: Mutex::new(None),
            pump_thread: Mutex::new(Some(pump_thread)),
        })
    }

    /// Starts an ultra-low-latency Chromecast Cast Streaming (`0F5096E8`) session over UDP RTP/RTCP.
    #[allow(clippy::too_many_arguments)]
    pub fn start_chromecast(
        target_ip: &str,
        cast_port: u16,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        playout_delay_ms: u32,
        audio_enabled: bool,
    ) -> Result<Self> {
        ensure_logging();
        let ip: IpAddr = target_ip
            .trim()
            .parse()
            .with_context(|| format!("invalid Chromecast IP '{}'", target_ip))?;
        let port = if cast_port != 0 {
            cast_port
        } else {
            chromecast::DEFAULT_CHROMECAST_PORT
        };
        let target_delay_ms = playout_delay_ms.clamp(10, 500);

        let (channel, negotiated) = runtime().block_on(async {
            let ch = CastChannel::connect(ip, port).await?;
            let stream_cfg = CastStreamingConfig {
                width,
                height,
                fps,
                max_bitrate_bps: bitrate_kbps.saturating_mul(1000),
                target_delay_ms,
                enable_audio: audio_enabled,
                // AC_BE avoids Pixel/mobile bcmdhd AC_VI short-retry Wi-Fi drops.
                enable_qos_dscp: false,
            };
            let neg = negotiate_streaming(&ch, &stream_cfg).await?;
            Ok::<_, anyhow::Error>((Arc::new(ch), neg))
        })?;

        let mut cast_sender =
            CastStreamingSender::connect(ip, &negotiated, target_delay_ms, false)?;

        let has_audio = negotiated.audio.is_some();
        let negotiated_info = NegotiatedInfo {
            width,
            height,
            fps,
            video_codec: "h264".into(),
            audio_codec: if has_audio {
                "opus".into()
            } else {
                "none".into()
            },
            sink_rtp_addr: format!("{}:{}", ip, negotiated.udp_port),
            sink_latency_mode: None,
        };

        let metrics = AtomicPipelineMetrics::new_shared(bitrate_kbps);
        let (video_tx, video_rx) = bounded::<VideoPacket>(3);
        let video_rx_for_drop = video_rx.clone();
        let (audio_tx, audio_rx) = bounded::<AudioPacket>(64);
        let audio_rx_for_drop = audio_rx.clone();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let paused_flag = Arc::new(AtomicBool::new(false));
        let ended_flag = Arc::new(AtomicBool::new(false));
        let idr_pending = Arc::new(AtomicBool::new(false));
        let local_idr_pending = Arc::new(AtomicBool::new(false));
        let await_idr_flag = Arc::new(AtomicBool::new(true));
        let event_state = Arc::new(AtomicU32::new(EVENT_NONE as u32));
        let error_slot = Arc::new(Mutex::new(None));

        // Watch CastV2 control channel for remote teardown (e.g. user pressed Home on TV remote)
        let mut cast_events = channel.subscribe();
        let ev_stop = stop_flag.clone();
        let ev_ended = ended_flag.clone();
        let ev_state = event_state.clone();
        runtime().spawn(async move {
            loop {
                if ev_stop.load(Ordering::Relaxed) {
                    break;
                }
                match cast_events.recv().await {
                    Ok(msg) if msg.namespace == NS_RECEIVER => {
                        if let Some(text) = msg.payload_str()
                            && let Ok(v) = serde_json::from_str::<serde_json::Value>(text)
                            && v.get("type").and_then(|t| t.as_str()) == Some("RECEIVER_STATUS")
                        {
                            let st = parse_receiver_status(&v);
                            if !st.apps.iter().any(|a| a.app_id == APP_CHROME_MIRRORING) {
                                ev_ended.store(true, Ordering::Release);
                                ev_state.store(EVENT_TEARDOWN as u32, Ordering::Release);
                                break;
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        if !ev_stop.load(Ordering::Relaxed) {
                            ev_ended.store(true, Ordering::Release);
                            ev_state.store(EVENT_TEARDOWN as u32, Ordering::Release);
                        }
                        break;
                    }
                    _ => {}
                }
            }
        });

        let pump_stop = stop_flag.clone();
        let pump_ended = ended_flag.clone();
        let pump_idr = idr_pending.clone();
        let pump_await_idr = await_idr_flag.clone();
        let pump_err = error_slot.clone();
        let pump_metrics = metrics.clone();
        let pump_event = event_state.clone();

        let pump_thread = std::thread::Builder::new()
            .name("corpeti-android-cast-rtp".into())
            .spawn(move || {
                let mut normalizer = H264Normalizer::new();
                normalizer.set_target_fps(fps);
                let epoch = Instant::now();
                let now_90k = || -> u32 {
                    ((epoch.elapsed().as_nanos() * 90_000) / 1_000_000_000) as u32
                };
                let now_48k = || -> u32 {
                    ((epoch.elapsed().as_nanos() * 48_000) / 1_000_000_000) as u32
                };
                let mut audio_ts_cursor: Option<u32> = None;

                while !pump_stop.load(Ordering::Relaxed) {
                    let fb = cast_sender.poll_rtcp_feedback();
                    if fb.pli_requested {
                        pump_metrics.m13_idr_requests.fetch_add(1, Ordering::Relaxed);
                        pump_idr.store(true, Ordering::Release);
                    }

                    while let Ok(aframe) = audio_rx.try_recv() {
                        if aframe.codec != AudioCodec::Opus48k {
                            continue;
                        }
                        let ts = *audio_ts_cursor.get_or_insert_with(now_48k);
                        audio_ts_cursor = Some(ts.wrapping_add(aframe.samples_per_channel));
                        if let Err(e) = cast_sender.send_audio_frame(&aframe.data, ts) {
                            *pump_err.lock() = Some(format!("Cast audio RTP error: {e:#}"));
                            pump_ended.store(true, Ordering::Release);
                            pump_event.store(EVENT_TEARDOWN as u32, Ordering::Release);
                            return;
                        }
                        pump_metrics.record_audio_frame(aframe.data.len());
                    }

                    cast_sender
                        .maybe_send_sender_reports(now_90k(), audio_ts_cursor.unwrap_or_else(now_48k));

                    match video_rx.recv_timeout(Duration::from_millis(3)) {
                        Ok(vframe) => {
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

                            // Stamp RTP at send time so targetDelay=20 ms leaves full ~18 ms decode
                            // margin on Chromecast Ultra (~60 ms glass-to-glass without vsync slips).
                            let rtp_ts = now_90k();

                            let t0 = Instant::now();
                            // Small frames (<8 packets) fire immediately; large P-frames & IDRs
                            // micro-pace in 4-packet batches inside `CastStreamingSender`.
                            let pacing = if is_idr { 2_500 } else { 1_200 };
                            if let Err(e) = cast_sender.send_video_frame(norm_au, rtp_ts, is_idr, pacing)
                            {
                                *pump_err.lock() = Some(format!("Cast video RTP error: {e:#}"));
                                pump_ended.store(true, Ordering::Release);
                                pump_event.store(EVENT_TEARDOWN as u32, Ordering::Release);
                                break;
                            }
                            let pace_us = t0.elapsed().as_micros() as u64;
                            pump_metrics
                                .last_pace_latency_us
                                .store(pace_us, Ordering::Relaxed);
                            let q_age = vframe.ready_at.elapsed().as_micros() as u64;
                            pump_metrics.last_queue_age_us.store(q_age, Ordering::Relaxed);
                            pump_metrics.record_video_frame(vframe.data.len(), 0, is_idr);
                        }
                        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                        Err(crossbeam_channel::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .context("spawn Android Chromecast RTP pump thread")?;

        Ok(Self {
            negotiated: negotiated_info,
            video_hevc: false,
            video_tx,
            video_rx_for_drop,
            audio_tx,
            audio_rx_for_drop,
            lpcm_accum: Mutex::new(Vec::new()),
            codec_config: Mutex::new(Vec::with_capacity(256)),
            stop_flag,
            teardown_done: AtomicBool::new(false),
            paused_flag,
            ended_flag,
            idr_pending,
            local_idr_pending,
            await_idr_flag,
            event_state,
            error_slot,
            metrics,
            sampler: Mutex::new(TelemetrySampler::new_with_memory_path(
                "Android MediaCodec H.264 (Chromecast)",
                true,
                "Surface",
            )),
            rtsp_teardown_tx: Mutex::new(None),
            mice_stream: Mutex::new(None),
            cast_teardown: Mutex::new(Some((channel, negotiated.app.session_id))),
            pump_thread: Mutex::new(Some(pump_thread)),
        })
    }

    pub fn push_video_au(
        &self,
        bytes: &[u8],
        pts_us: u64,
        is_keyframe: bool,
        is_codec_config: bool,
    ) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || bytes.is_empty() {
            return false;
        }
        if is_codec_config {
            let mut cfg = self.codec_config.lock();
            cfg.clear();
            cfg.extend_from_slice(bytes);
            return true;
        }

        let payload = if is_keyframe {
            let nals = corpeti_mux::h264::parse_annex_b(bytes);
            let already_has_sps = if self.video_hevc {
                nals.iter()
                    .any(|n| !n.data.is_empty() && ((n.data[0] >> 1) & 0x3F) == 33)
            } else {
                nals.iter()
                    .any(|n| n.nal_type == corpeti_mux::h264::NAL_SPS)
            };
            let cfg = self.codec_config.lock();
            if !already_has_sps && !cfg.is_empty() {
                let mut combined = Vec::with_capacity(cfg.len() + bytes.len());
                combined.extend_from_slice(&cfg);
                combined.extend_from_slice(bytes);
                combined
            } else {
                bytes.to_vec()
            }
        } else {
            bytes.to_vec()
        };

        let pkt = VideoPacket {
            data: payload,
            pts_us,
            is_keyframe,
            ready_at: Instant::now(),
        };
        match self.video_tx.try_send(pkt) {
            Ok(()) => true,
            Err(crossbeam_channel::TrySendError::Full(p)) => {
                // Drop oldest frame and request a clean IDR so the H.264 reference chain never corrupts!
                let _ = self.video_rx_for_drop.try_recv();
                if !p.is_keyframe {
                    self.await_idr_flag.store(true, Ordering::Release);
                    self.local_idr_pending.store(true, Ordering::Release);
                }
                let _ = self.video_tx.try_send(p);
                true
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        }
    }

    pub fn push_audio_pcm(&self, pcm_s16le: &[u8]) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || pcm_s16le.is_empty() {
            return false;
        }
        let mut acc = self.lpcm_accum.lock();
        acc.extend_from_slice(pcm_s16le);
        // Emit exact 10 ms (1920 bytes = 480 stereo samples = 6 WFD LPCM units) chunks.
        while acc.len() >= 1920 {
            let chunk: Vec<u8> = acc.drain(..1920).collect();
            let apkt = AudioPacket {
                codec: AudioCodec::Lpcm48k,
                data: chunk,
                samples_per_channel: 480,
            };
            match self.audio_tx.try_send(apkt) {
                Ok(()) => {}
                Err(crossbeam_channel::TrySendError::Full(f)) => {
                    self.metrics
                        .audio_channel_drops
                        .fetch_add(1, Ordering::Relaxed);
                    let _ = self.audio_rx_for_drop.try_recv();
                    let _ = self.audio_tx.try_send(f);
                }
                Err(crossbeam_channel::TrySendError::Disconnected(_)) => return false,
            }
        }
        true
    }

    /// Accepts a raw AAC-LC 48 kHz stereo access unit from Android `MediaCodec("audio/mp4a-latm")`,
    /// wraps it with an ISO 14496-3 7-byte ADTS header (unless already ADTS-framed), and enqueues it.
    pub fn push_audio_aac(&self, raw_aac: &[u8]) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || raw_aac.is_empty() {
            return false;
        }
        let has_adts = raw_aac.len() >= 7 && raw_aac[0] == 0xFF && (raw_aac[1] & 0xF0) == 0xF0;
        let data = if has_adts {
            raw_aac.to_vec()
        } else {
            let frame_len = raw_aac.len() + 7;
            if frame_len >= 8192 {
                return true;
            }
            let mut out = Vec::with_capacity(frame_len);
            // ADTS header: MPEG-4 (ID=0), Layer 0, protection_absent=1,
            // AAC-LC (profile-1=1), 48 kHz (freq_idx=3), stereo (chan_cfg=2)
            out.push(0xFF);
            out.push(0xF1);
            out.push(0x4C); // (1 << 6) | (3 << 2) | (2 >> 2)
            out.push(0x80 | ((frame_len >> 11) as u8 & 0x03));
            out.push(((frame_len >> 3) & 0xFF) as u8);
            out.push((((frame_len & 0x07) << 5) as u8) | 0x1F);
            out.push(0xFC);
            out.extend_from_slice(raw_aac);
            out
        };
        let apkt = AudioPacket {
            codec: AudioCodec::AacLc48k,
            data,
            samples_per_channel: 1024, // 1024 samples @ 48 kHz = 1920 ticks (21.33 ms)
        };
        match self.audio_tx.try_send(apkt) {
            Ok(()) => true,
            Err(crossbeam_channel::TrySendError::Full(f)) => {
                self.metrics
                    .audio_channel_drops
                    .fetch_add(1, Ordering::Relaxed);
                let _ = self.audio_rx_for_drop.try_recv();
                let _ = self.audio_tx.try_send(f);
                true
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        }
    }

    /// Accepts a raw Opus 48 kHz stereo frame from Android `MediaCodec("audio/opus")`
    /// for Chromecast Cast Streaming.
    pub fn push_audio_opus(&self, raw_opus: &[u8], fallback_samples: u32) -> bool {
        if self.stop_flag.load(Ordering::Relaxed) || raw_opus.is_empty() {
            return false;
        }
        let samples = opus_packet_samples_48k(raw_opus)
            .unwrap_or_else(|| fallback_samples.clamp(120, 2880));
        let apkt = AudioPacket {
            codec: AudioCodec::Opus48k,
            data: raw_opus.to_vec(),
            samples_per_channel: samples,
        };
        match self.audio_tx.try_send(apkt) {
            Ok(()) => true,
            Err(crossbeam_channel::TrySendError::Full(f)) => {
                self.metrics
                    .audio_channel_drops
                    .fetch_add(1, Ordering::Relaxed);
                let _ = self.audio_rx_for_drop.try_recv();
                let _ = self.audio_tx.try_send(f);
                true
            }
            Err(crossbeam_channel::TrySendError::Disconnected(_)) => false,
        }
    }

    pub fn poll_event(&self) -> i32 {
        if self.idr_pending.swap(false, Ordering::AcqRel) {
            return EVENT_IDR_REQUESTED;
        }
        if self.local_idr_pending.swap(false, Ordering::AcqRel) {
            return EVENT_LOCAL_IDR_REQUESTED;
        }
        self.event_state.swap(EVENT_NONE as u32, Ordering::AcqRel) as i32
    }

    pub fn stats(&self) -> SessionStats {
        let snap: TelemetrySnapshot = self.sampler.lock().sample(&self.metrics);
        SessionStats {
            active: !self.ended_flag.load(Ordering::Acquire),
            paused: self.paused_flag.load(Ordering::Relaxed),
            fps: snap.video_fps,
            video_bitrate_kbps: snap.video_bitrate_kbps,
            audio_bitrate_kbps: snap.audio_bitrate_kbps,
            audio_drops: self.metrics.audio_channel_drops.load(Ordering::Relaxed)
                + self.metrics.audio_pts_drops.load(Ordering::Relaxed),
            audio_jumps: self.metrics.audio_pts_reanchors.load(Ordering::Relaxed),
            pace_latency_us: snap.pace_latency_us,
            m13_idr_requests: snap.m13_idr_requests,
            socket_eagain_events: snap.socket_eagain_events,
            uptime_secs: snap.uptime_secs,
            error: self.error_slot.lock().clone(),
        }
    }

    pub fn stop(&self) {
        if self.teardown_done.swap(true, Ordering::AcqRel) {
            return;
        }
        let t0 = Instant::now();
        self.stop_flag.store(true, Ordering::Release);
        // Stop the RTP pump thread FIRST so zero stray UDP packets arrive after teardown.
        if let Some(handle) = self.pump_thread.lock().take() {
            let _ = handle.join();
        }
        let pump_ms = t0.elapsed().as_millis();
        let td = self.rtsp_teardown_tx.lock().take();
        let ms = self.mice_stream.lock().take();
        let cc = self.cast_teardown.lock().take();
        runtime().block_on(async {
            if let Some((ch, app_session_id)) = cc {
                let _ = tokio::time::timeout(
                    Duration::from_millis(1500),
                    ch.stop_app(&app_session_id),
                )
                .await;
            }
            // Match Linux `corpeti-daemon/src/engine.rs`'s proven-clean LG webOS teardown order:
            // 1. Complete RTSP M5 `wfd_trigger_method: TEARDOWN` -> TV M8 `TEARDOWN` -> `200 OK` FIRST.
            // 2. THEN send MS-MICE `STOP_PROJECTION` (matching `source_id`) + TCP FIN.
            // Reversing this order races LG webOS's Screen Share daemon against RTSP teardown.
            if let Some(tx) = td {
                let (done_tx, done_rx) = tokio::sync::oneshot::channel();
                if tx.send(done_tx).is_ok() {
                    let _ = tokio::time::timeout(Duration::from_millis(1600), done_rx).await;
                }
            }
            let rtsp_ms = t0.elapsed().as_millis();
            if let Some(session) = ms {
                // Match Linux corpeti-castd's ~160-200 ms settle between RTSP teardown and
                // MS-MICE STOP_PROJECTION so LG webOS finishes tearing down its WFD pipeline first.
                tokio::time::sleep(Duration::from_millis(180)).await;
                MiceClient::send_stop(session).await;
            }
            info!(
                "Android teardown complete: pump_join={}ms rtsp_m5_m8={}ms total_with_mice={}ms",
                pump_ms,
                rtsp_ms,
                t0.elapsed().as_millis()
            );
        });
    }
}

impl Drop for AndroidCastSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Parses exact 48 kHz sample count per channel from an RFC 6716 Opus packet TOC byte.
fn opus_packet_samples_48k(pkt: &[u8]) -> Option<u32> {
    let toc = *pkt.first()?;
    let config = toc >> 3;
    let frame_samples: u32 = match config {
        0 | 4 | 8 | 12 | 14 => 480,  // 10 ms
        1 | 5 | 9 | 13 | 15 => 960,  // 20 ms
        2 | 6 | 10 => 1920,          // 40 ms
        3 | 7 | 11 => 2880,          // 60 ms
        16 | 20 | 24 | 28 => 120,    // 2.5 ms
        17 | 21 | 25 | 29 => 240,    // 5 ms
        18 | 22 | 26 | 30 => 480,    // 10 ms
        19 | 23 | 27 | 31 => 960,    // 20 ms
        _ => return None,
    };
    let n_frames: u32 = match toc & 0x03 {
        0 => 1,
        1 | 2 => 2,
        3 => (*pkt.get(1)? & 0x3F) as u32,
        _ => return None,
    };
    (n_frames > 0).then(|| frame_samples * n_frames)
}

fn jstr_to_string(env: &mut JNIEnv, s: JString) -> Result<String> {
    let java_str = env.get_string(&s).context("read JNI string")?;
    Ok(java_str.into())
}

fn string_to_jstr(env: &mut JNIEnv, s: &str) -> jstring {
    match env.new_string(s) {
        Ok(js) => js.into_raw(),
        Err(_) => std::ptr::null_mut(),
    }
}

// ============================================================================
// JNI Entry Points (`dev.corpeti.cast.nativebridge.CorpetiNative`)
// ============================================================================

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeStartSession(
    mut env: JNIEnv,
    _class: JClass,
    target_ip: JString,
    mice_port: jint,
    device_name: JString,
    width: jint,
    height: jint,
    fps: jint,
    video_hevc: jboolean,
    bitrate_kbps: jint,
    playout_delay_ms: jint,
    sink_latency_mode: JString,
    audio_enabled: jboolean,
    audio_aac: jboolean,
) -> jlong {
    let res = (|| -> Result<Box<AndroidCastSession>> {
        let ip = jstr_to_string(&mut env, target_ip)?;
        let name = jstr_to_string(&mut env, device_name)?;
        let lat_mode = jstr_to_string(&mut env, sink_latency_mode)?;
        let session = AndroidCastSession::start(
            &ip,
            mice_port.clamp(1, 65535) as u16,
            &name,
            width.max(320) as u32,
            height.max(240) as u32,
            fps.clamp(15, 60) as u32,
            video_hevc != 0,
            bitrate_kbps.clamp(2_000, 40_000) as u32,
            playout_delay_ms.clamp(20, 500) as u32,
            &lat_mode,
            audio_enabled != 0,
            audio_aac != 0,
        )?;
        Ok(Box::new(session))
    })();

    match res {
        Ok(boxed) => {
            set_last_error("");
            Box::into_raw(boxed) as jlong
        }
        Err(e) => {
            set_last_error(format!("{:#}", e));
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeGetLastError(
    mut env: JNIEnv,
    _class: JClass,
) -> jstring {
    let msg = last_error_slot().lock().clone();
    string_to_jstr(&mut env, &msg)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeGetNegotiatedJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    if handle == 0 {
        return string_to_jstr(&mut env, "{}");
    }
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    let json = serde_json::to_string(&session.negotiated).unwrap_or_else(|_| "{}".into());
    string_to_jstr(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushVideoDirect(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
    pts_us: jlong,
    is_keyframe: jboolean,
    is_codec_config: jboolean,
) -> jboolean {
    if handle == 0 || length <= 0 || offset < 0 {
        return JNI_FALSE;
    }
    let Ok(ptr) = env.get_direct_buffer_address(&buffer) else {
        return JNI_FALSE;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buffer) else {
        return JNI_FALSE;
    };
    let start = offset as usize;
    let len = length as usize;
    if start.saturating_add(len) > cap {
        return JNI_FALSE;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.add(start), len) };
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_video_au(
        slice,
        pts_us.max(0) as u64,
        is_keyframe != 0,
        is_codec_config != 0,
    ) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushVideoBytes(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    data: JByteArray,
    length: jint,
    pts_us: jlong,
    is_keyframe: jboolean,
    is_codec_config: jboolean,
) -> jboolean {
    if handle == 0 || length <= 0 {
        return JNI_FALSE;
    }
    let Ok(bytes) = env.convert_byte_array(&data) else {
        return JNI_FALSE;
    };
    let len = (length as usize).min(bytes.len());
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_video_au(
        &bytes[..len],
        pts_us.max(0) as u64,
        is_keyframe != 0,
        is_codec_config != 0,
    ) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushAudioPcm(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    pcm: JByteArray,
    length: jint,
) -> jboolean {
    if handle == 0 || length <= 0 {
        return JNI_FALSE;
    }
    let Ok(bytes) = env.convert_byte_array(&pcm) else {
        return JNI_FALSE;
    };
    let len = (length as usize).min(bytes.len());
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_audio_pcm(&bytes[..len]) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushAudioDirect(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
) -> jboolean {
    if handle == 0 || length <= 0 || offset < 0 {
        return JNI_FALSE;
    }
    let Ok(ptr) = env.get_direct_buffer_address(&buffer) else {
        return JNI_FALSE;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buffer) else {
        return JNI_FALSE;
    };
    let start = offset as usize;
    let len = length as usize;
    if start.saturating_add(len) > cap {
        return JNI_FALSE;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.add(start), len) };
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_audio_pcm(slice) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushAudioAac(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
) -> jboolean {
    if handle == 0 || length <= 0 || offset < 0 {
        return JNI_FALSE;
    }
    let Ok(ptr) = env.get_direct_buffer_address(&buffer) else {
        return JNI_FALSE;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buffer) else {
        return JNI_FALSE;
    };
    let start = offset as usize;
    let len = length as usize;
    if start.saturating_add(len) > cap {
        return JNI_FALSE;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.add(start), len) };
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_audio_aac(slice) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePollEvent(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jint {
    if handle == 0 {
        return EVENT_TEARDOWN;
    }
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    session.poll_event()
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeGetStatsJson(
    mut env: JNIEnv,
    _class: JClass,
    handle: jlong,
) -> jstring {
    if handle == 0 {
        return string_to_jstr(&mut env, "{}");
    }
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    let json = serde_json::to_string(&session.stats()).unwrap_or_else(|_| "{}".into());
    string_to_jstr(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeTeardownNetwork(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    session.stop();
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeDestroySession(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    let boxed = unsafe { Box::from_raw(handle as *mut AndroidCastSession) };
    boxed.stop();
    drop(boxed);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeStopSession(
    _env: JNIEnv,
    _class: JClass,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    let boxed = unsafe { Box::from_raw(handle as *mut AndroidCastSession) };
    boxed.stop();
    drop(boxed);
}

#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeStartChromecastSession(
    mut env: JNIEnv,
    _class: JClass,
    target_ip: JString,
    cast_port: jint,
    width: jint,
    height: jint,
    fps: jint,
    bitrate_kbps: jint,
    playout_delay_ms: jint,
    audio_enabled: jboolean,
) -> jlong {
    let res = (|| -> Result<Box<AndroidCastSession>> {
        let ip = jstr_to_string(&mut env, target_ip)?;
        let session = AndroidCastSession::start_chromecast(
            &ip,
            cast_port.clamp(1, 65535) as u16,
            width.max(320) as u32,
            height.max(240) as u32,
            fps.clamp(15, 60) as u32,
            bitrate_kbps.clamp(2_000, 40_000) as u32,
            playout_delay_ms.clamp(10, 500) as u32,
            audio_enabled != 0,
        )?;
        Ok(Box::new(session))
    })();

    match res {
        Ok(boxed) => {
            set_last_error("");
            Box::into_raw(boxed) as jlong
        }
        Err(e) => {
            set_last_error(format!("{:#}", e));
            0
        }
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativePushAudioOpus(
    env: JNIEnv,
    _class: JClass,
    handle: jlong,
    buffer: JByteBuffer,
    offset: jint,
    length: jint,
    samples_per_channel: jint,
) -> jboolean {
    if handle == 0 || length <= 0 || offset < 0 {
        return JNI_FALSE;
    }
    let Ok(ptr) = env.get_direct_buffer_address(&buffer) else {
        return JNI_FALSE;
    };
    let Ok(cap) = env.get_direct_buffer_capacity(&buffer) else {
        return JNI_FALSE;
    };
    let start = offset as usize;
    let len = length as usize;
    if start.saturating_add(len) > cap {
        return JNI_FALSE;
    }
    let slice = unsafe { std::slice::from_raw_parts(ptr.add(start), len) };
    let session = unsafe { &*(handle as *const AndroidCastSession) };
    if session.push_audio_opus(slice, samples_per_channel.max(120) as u32) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeScanChromecastJson(
    mut env: JNIEnv,
    _class: JClass,
    timeout_ms: jint,
) -> jstring {
    ensure_logging();
    let dur = Duration::from_millis(timeout_ms.clamp(1000, 10000) as u64);
    let found = runtime()
        .block_on(chromecast::discover(dur))
        .unwrap_or_default();
    let list: Vec<DiscoveredMiceDevice> = found
        .into_iter()
        .filter(|d| d.supports_video)
        .map(|d| DiscoveredMiceDevice {
            id: d.id,
            name: d.name,
            ip: d.ip.to_string(),
            port: d.port,
        })
        .collect();
    let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    string_to_jstr(&mut env, &json)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_dev_corpeti_cast_nativebridge_CorpetiNative_nativeScanMiceJson(
    mut env: JNIEnv,
    _class: JClass,
    timeout_ms: jint,
) -> jstring {
    ensure_logging();
    let dur = Duration::from_millis(timeout_ms.clamp(1000, 10000) as u64);
    let found = runtime()
        .block_on(MiceDiscovery::scan_mdns(dur))
        .unwrap_or_default();
    let list: Vec<DiscoveredMiceDevice> = found
        .into_iter()
        .filter_map(|d| {
            let ip = d.ip?.to_string();
            Some(DiscoveredMiceDevice {
                id: d.id,
                name: d.name,
                ip,
                port: d.port,
            })
        })
        .collect();
    let json = serde_json::to_string(&list).unwrap_or_else(|_| "[]".into());
    string_to_jstr(&mut env, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use corpeti_sink::{MiracastSinkConfig, run_sink_simulator};

    #[test]
    fn android_ffi_session_streams_h264_and_lpcm_to_miracast_sink() {
        let rt = runtime();
        let sink_stop = Arc::new(AtomicBool::new(false));
        let sink_stop_w = sink_stop.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let sink_cfg = MiracastSinkConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mice_port: 0,
            rtp_port: 0,
            dump_ts_path: None,
            max_duration: Some(Duration::from_secs(6)),
            trigger_m13_after: None,
        };
        let sink_handle = rt
            .spawn(async move { run_sink_simulator(sink_cfg, sink_stop_w, Some(ready_tx)).await });

        let (mice_addr, _) = rt.block_on(ready_rx).expect("sink ready");

        let session = AndroidCastSession::start(
            "127.0.0.1",
            mice_addr.port(),
            "Pixel Test",
            1920,
            1080,
            60,
            false,
            18_000,
            20,
            "low",
            true,
            false,
        )
        .expect("start android session");

        assert_eq!(session.negotiated.width, 1920);
        assert_eq!(session.negotiated.height, 1080);

        // Minimal Annex-B SPS + PPS codec config + IDR + P-frames
        let codec_cfg: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27,
            0xE5, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C,
            0x60, 0xC6, 0x58, // SPS
            0x00, 0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0, // PPS
        ];
        let idr_nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF];
        let p_nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C, 0x41, 0xFF];
        let pcm_10ms = vec![0u8; 1920];

        assert!(session.push_video_au(codec_cfg, 0, false, true));
        for i in 0..15u64 {
            let is_idr = i == 0 || i == 8;
            let nal = if is_idr { idr_nal } else { p_nal };
            assert!(session.push_video_au(nal, (i + 1) * 16_667, is_idr, false));
            assert!(session.push_audio_pcm(&pcm_10ms));
            std::thread::sleep(Duration::from_millis(12));
        }

        let stats = session.stats();
        assert!(stats.active);
        session.stop();
        sink_stop.store(true, Ordering::Release);

        let sink_res = rt.block_on(sink_handle).unwrap().expect("sink ran");
        assert!(
            sink_res.rtp_packets_received > 0,
            "sink should receive RTP packets"
        );
        assert!(
            sink_res.video_frames_received >= 5,
            "sink should receive video frames"
        );
        assert!(
            sink_res.audio_lpcm_packets >= 5,
            "sink should receive LPCM packets"
        );
        assert_eq!(sink_res.ts_cc_errors, 0, "zero MPEG-TS continuity errors");
        assert!(
            sink_res.all_idrs_have_sps_pps,
            "all IDRs must carry SPS+PPS"
        );
        assert!(sink_res.all_frames_have_aud, "all frames must carry AUD");
        assert_eq!(
            sink_res.sps_profile_idc,
            Some(100),
            "High profile SPS delivered"
        );
    }

    #[test]
    fn android_ffi_session_streams_h264_and_aac_with_clean_m5_m8_teardown() {
        let rt = runtime();
        let sink_stop = Arc::new(AtomicBool::new(false));
        let sink_stop_w = sink_stop.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let sink_cfg = MiracastSinkConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mice_port: 0,
            rtp_port: 0,
            dump_ts_path: None,
            max_duration: Some(Duration::from_secs(6)),
            trigger_m13_after: None,
        };
        let sink_handle = rt
            .spawn(async move { run_sink_simulator(sink_cfg, sink_stop_w, Some(ready_tx)).await });

        let (mice_addr, _) = rt.block_on(ready_rx).expect("sink ready");

        let session = AndroidCastSession::start(
            "127.0.0.1",
            mice_addr.port(),
            "Pixel AAC Test",
            1920,
            1080,
            60,
            false,
            18_000,
            20,
            "low",
            true,
            true, // prefer AAC-LC
        )
        .expect("start android AAC session");

        assert_eq!(session.negotiated.audio_codec, "aac");

        let codec_cfg: &[u8] = &[
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x2A, 0xAC, 0xD9, 0x40, 0x78, 0x02, 0x27,
            0xE5, 0xC0, 0x44, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0xF0, 0x3C,
            0x60, 0xC6, 0x58, 0x00, 0x00, 0x00, 0x01, 0x68, 0xEB, 0xE3, 0xCB, 0x22, 0xC0,
        ];
        let idr_nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x00, 0x33, 0xFF];
        let p_nal: &[u8] = &[0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C, 0x41, 0xFF];
        // Synthetic raw AAC-LC access unit payload (Rust wraps it with 7-byte ADTS header)
        let raw_aac_au = vec![0x21u8; 256];

        assert!(session.push_video_au(codec_cfg, 0, false, true));
        for i in 0..12u64 {
            let is_idr = i == 0 || i == 6;
            let nal = if is_idr { idr_nal } else { p_nal };
            assert!(session.push_video_au(nal, (i + 1) * 16_667, is_idr, false));
            assert!(session.push_audio_aac(&raw_aac_au));
            std::thread::sleep(Duration::from_millis(16));
        }

        // Verify clean WFD §6.1.12 M5 -> M8 -> 200 OK teardown completes rapidly (< 500 ms)
        // WITHOUT waiting for the 1200 ms timeout or tripping sink_stop manually first!
        let td_start = Instant::now();
        session.stop();
        let td_elapsed = td_start.elapsed();
        assert!(
            td_elapsed < Duration::from_millis(600),
            "M5->M8 teardown should complete promptly via sink M8 TEARDOWN, took {:?}",
            td_elapsed
        );

        let sink_res = rt.block_on(sink_handle).unwrap().expect("sink ran");
        assert!(
            sink_res.video_frames_received >= 5,
            "sink should receive video frames"
        );
        assert!(
            sink_res.audio_aac_packets >= 5,
            "sink should receive ADTS AAC-LC packets"
        );
        assert_eq!(
            sink_res.audio_lpcm_packets, 0,
            "should not emit LPCM when AAC negotiated"
        );
        assert_eq!(sink_res.ts_cc_errors, 0, "zero MPEG-TS continuity errors");
    }

    #[test]
    fn source_clock_mapper_preserves_60hz_cfr_across_idr_jitter() {
        let mut mapper = SourceClockMapper::with_frame_rate(60);
        let offset = 7_200; // 80 ms
        let mut prev_pts = None;
        for i in 0..1_200u64 {
            // Exact 60.00 Hz CFR source timestamps (from EglSurfacePacer nextTickNs)
            let pts_us = 1_000_000 + (i * 1_000_000) / 60;
            // Simulate realistic MediaCodec encode jitter: +28 ms on every 120th IDR frame
            let jitter_90k = if i % 120 == 0 && i > 0 { 2_520 } else { 0 };
            let pcr = 90_000 + i * 1_500 + jitter_90k;
            let mapped = mapper.map_video_pts(pts_us, pcr, offset);
            if let Some(prev) = prev_pts {
                let delta = mapped - prev;
                assert!(
                    (1_498..=1_502).contains(&delta),
                    "frame {i}: expected exact 16.67ms (1500 ticks) CFR step, got {delta}"
                );
            }
            prev_pts = Some(mapped);
        }
    }

    #[test]
    fn a_slow_anchor_frame_does_not_add_its_delay_to_later_frames() {
        let mut m = SourceClockMapper::with_frame_rate(60);
        // The first frame (an IDR) reached the pump 30 ms after its EGL tick...
        let first = m.map_video_pts(1_000_000, 90_000 + 2_700, 1_800);
        assert_eq!(first, 90_000 + 2_700 + 1_800);
        // ...later frames take 3 ms. Their lead must return to the offset within a few
        // frames (stepping down at most half a frame each), not stay 27 ms ahead of it.
        let mut prev = first;
        for i in 1..30u64 {
            let src = 1_000_000 + i * 1_000_000 / 60;
            let pcr = 90_000 + i * 1_500 + 270;
            let pts = m.map_video_pts(src, pcr, 1_800);
            assert!(
                pts >= prev + 750,
                "frame {i}: presentation step below 8.3 ms"
            );
            if i >= 4 {
                assert!(
                    pts <= pcr + 1_800 + 180,
                    "frame {i} leads pcr by {}",
                    pts - pcr
                );
                assert!(
                    pts + 1 >= pcr + 1_800,
                    "frame {i} lead {} below offset",
                    pts - pcr
                );
            }
            prev = pts;
        }
    }

    #[test]
    fn jittery_source_times_get_whole_frame_spacing_and_keep_their_lead() {
        for offset in [1_800u64, 3_600, 7_200] {
            let mut m = SourceClockMapper::with_frame_rate(60);
            let mut prev: Option<u64> = None;
            for i in 0..600u64 {
                // EglSurfacePacer ticks (whole microseconds) and 0-3 ms of MediaCodec delay.
                let src = 1_000_000 + i * 1_000_000 / 60;
                let pcr = 90_000 + i * 1_500 + [0, 270, 90, 180, 30][(i % 5) as usize];
                let pts = m.map_video_pts(src, pcr, offset);
                assert!(
                    pts >= pcr + MIN_PTS_LEAD_90K,
                    "offset {offset} frame {i}: lead too small"
                );
                assert!(
                    pts <= pcr + offset + 180,
                    "offset {offset} frame {i}: lead {} too big",
                    pts - pcr
                );
                if let Some(p) = prev {
                    assert_eq!(pts - p, 1_500, "offset {offset} frame {i}: off-grid step");
                }
                prev = Some(pts);
            }
        }
    }

    #[test]
    fn android_ffi_stop_is_idempotent_for_split_teardown_and_destroy() {
        let rt = runtime();
        let sink_stop = Arc::new(AtomicBool::new(false));
        let sink_stop_w = sink_stop.clone();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let sink_cfg = MiracastSinkConfig {
            bind_ip: IpAddr::V4(Ipv4Addr::LOCALHOST),
            mice_port: 0,
            rtp_port: 0,
            dump_ts_path: None,
            max_duration: Some(Duration::from_secs(5)),
            trigger_m13_after: None,
        };
        let sink_handle = rt
            .spawn(async move { run_sink_simulator(sink_cfg, sink_stop_w, Some(ready_tx)).await });
        let (mice_addr, _) = rt.block_on(ready_rx).expect("sink ready");

        let session = AndroidCastSession::start(
            "127.0.0.1",
            mice_addr.port(),
            "Pixel Idempotent Stop",
            1920,
            1080,
            60,
            false,
            8_000,
            80,
            "normal",
            true,
            false,
        )
        .expect("start session");

        // Simulates nativeTeardownNetwork(h) followed by nativeDestroySession(h) -> Drop.
        session.stop();
        session.stop();
        drop(session);

        let sink_res = rt.block_on(sink_handle).unwrap().expect("sink ran cleanly");
        assert_eq!(sink_res.ts_sync_errors, 0);
    }
}
