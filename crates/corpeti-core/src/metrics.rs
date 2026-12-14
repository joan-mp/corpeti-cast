use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Snapshot of real-time casting pipeline telemetry (serializable over IPC to GUI/CLI).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TelemetrySnapshot {
    pub uptime_secs: f64,
    pub capture_fps: f64,
    pub video_fps: f64,
    #[serde(default)]
    pub fresh_fps: f64,
    pub video_bitrate_kbps: f64,
    pub target_bitrate_kbps: u32,
    pub audio_bitrate_kbps: f64,
    pub encode_latency_us: u64,
    pub mux_latency_us: u64,
    pub pace_latency_us: u64,
    #[serde(default)]
    pub queue_age_us: u64,
    #[serde(default)]
    pub max_frame_gap_ms: f64,
    pub estimated_pipeline_latency_ms: f64,
    pub video_frames_encoded: u64,
    #[serde(default)]
    pub fresh_frames_encoded: u64,
    #[serde(default)]
    pub repeat_frames_encoded: u64,
    pub video_frames_dropped: u64,
    #[serde(default)]
    pub idr_recoveries: u64,
    pub audio_frames_sent: u64,
    pub rtp_packets_sent: u64,
    pub rtp_bytes_sent: u64,
    pub idr_frames_sent: u64,
    pub m13_idr_requests: u64,
    pub keepalive_rtt_us: u64,
    pub socket_eagain_events: u64,
    pub active_encoder: String,
    pub zero_copy_dmabuf: bool,
    #[serde(default)]
    pub memory_path: String,
    pub blank_screen: bool,
    pub freeze_frame: bool,
}

/// Lock-free atomic metrics shared between capture/encode/mux/pacer/RTSP threads.
#[derive(Debug, Default)]
pub struct AtomicPipelineMetrics {
    pub video_frames_encoded: AtomicU64,
    pub video_frames_captured: AtomicU64,
    pub fresh_frames_encoded: AtomicU64,
    pub repeat_frames_encoded: AtomicU64,
    pub video_frames_dropped: AtomicU64,
    pub idr_recoveries: AtomicU64,
    pub audio_frames_sent: AtomicU64,
    pub rtp_packets_sent: AtomicU64,
    pub rtp_bytes_sent: AtomicU64,
    pub video_bytes_encoded: AtomicU64,
    pub audio_bytes_encoded: AtomicU64,
    pub audio_bytes_captured: AtomicU64,
    pub audio_channel_drops: AtomicU64,
    pub audio_pts_drops: AtomicU64,
    pub audio_pts_reanchors: AtomicU64,
    pub idr_frames_sent: AtomicU64,
    pub m13_idr_requests: AtomicU64,
    pub last_encode_latency_us: AtomicU64,
    pub last_mux_latency_us: AtomicU64,
    pub last_pace_latency_us: AtomicU64,
    pub last_queue_age_us: AtomicU64,
    pub window_max_frame_gap_us: AtomicU64,
    /// Capture (pipewiresrc output) to last RTP packet sent, summed over the log window.
    pub window_src_latency_sum_us: AtomicU64,
    pub window_src_latency_count: AtomicU64,
    pub window_src_latency_max_us: AtomicU64,
    pub last_keepalive_rtt_us: AtomicU64,
    pub target_bitrate_kbps: AtomicU64,
    pub socket_eagain_events: AtomicU64,
}

impl AtomicPipelineMetrics {
    pub fn new_shared(initial_bitrate_kbps: u32) -> Arc<Self> {
        let m = Arc::new(Self::default());
        m.target_bitrate_kbps
            .store(initial_bitrate_kbps as u64, Ordering::Relaxed);
        m
    }

    pub fn record_video_frame(&self, bytes: usize, encode_us: u64, is_idr: bool) {
        self.video_frames_encoded.fetch_add(1, Ordering::Relaxed);
        self.video_bytes_encoded
            .fetch_add(bytes as u64, Ordering::Relaxed);
        self.last_encode_latency_us
            .store(encode_us, Ordering::Relaxed);
        if is_idr {
            self.idr_frames_sent.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn record_frame_freshness(&self, is_fresh: bool, gap_us: u64) {
        if is_fresh {
            self.fresh_frames_encoded.fetch_add(1, Ordering::Relaxed);
        } else {
            self.repeat_frames_encoded.fetch_add(1, Ordering::Relaxed);
        }
        self.window_max_frame_gap_us
            .fetch_max(gap_us, Ordering::Relaxed);
    }

    pub fn record_source_latency(&self, us: u64) {
        self.window_src_latency_sum_us.fetch_add(us, Ordering::Relaxed);
        self.window_src_latency_count.fetch_add(1, Ordering::Relaxed);
        self.window_src_latency_max_us.fetch_max(us, Ordering::Relaxed);
    }

    /// Returns `(average, max)` capture-to-send latency in ms since the last call.
    pub fn take_source_latency_ms(&self) -> Option<(f64, f64)> {
        let sum = self.window_src_latency_sum_us.swap(0, Ordering::Relaxed);
        let n = self.window_src_latency_count.swap(0, Ordering::Relaxed);
        let max = self.window_src_latency_max_us.swap(0, Ordering::Relaxed);
        (n > 0).then(|| (sum as f64 / n as f64 / 1000.0, max as f64 / 1000.0))
    }

    pub fn record_video_drop(&self) {
        self.video_frames_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_idr_recovery(&self) {
        self.idr_recoveries.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_audio_frame(&self, bytes: usize) {
        self.audio_frames_sent.fetch_add(1, Ordering::Relaxed);
        self.audio_bytes_encoded
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }

    pub fn record_rtp_packet(&self, bytes: usize) {
        self.rtp_packets_sent.fetch_add(1, Ordering::Relaxed);
        self.rtp_bytes_sent
            .fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

/// Rolling rate calculator that produces human-readable `TelemetrySnapshot`s.
pub struct TelemetrySampler {
    started_at: std::time::Instant,
    last_sample_at: std::time::Instant,
    last_frames: u64,
    last_captured: u64,
    last_fresh: u64,
    last_video_bytes: u64,
    last_audio_bytes: u64,
    active_encoder: String,
    zero_copy_dmabuf: bool,
    memory_path: String,
}

impl TelemetrySampler {
    pub fn new(active_encoder: impl Into<String>, zero_copy_dmabuf: bool) -> Self {
        let mem = if zero_copy_dmabuf {
            "DMABuf".to_string()
        } else {
            "SysMem".to_string()
        };
        Self::new_with_memory_path(active_encoder, zero_copy_dmabuf, mem)
    }

    pub fn new_with_memory_path(
        active_encoder: impl Into<String>,
        zero_copy_dmabuf: bool,
        memory_path: impl Into<String>,
    ) -> Self {
        let now = std::time::Instant::now();
        Self {
            started_at: now,
            last_sample_at: now,
            last_frames: 0,
            last_captured: 0,
            last_fresh: 0,
            last_video_bytes: 0,
            last_audio_bytes: 0,
            active_encoder: active_encoder.into(),
            zero_copy_dmabuf,
            memory_path: memory_path.into(),
        }
    }

    pub fn sample(&mut self, m: &AtomicPipelineMetrics) -> TelemetrySnapshot {
        let now = std::time::Instant::now();
        let dt = now.duration_since(self.last_sample_at).as_secs_f64().max(0.001);
        let frames = m.video_frames_encoded.load(Ordering::Relaxed);
        let captured = m.video_frames_captured.load(Ordering::Relaxed);
        let fresh = m.fresh_frames_encoded.load(Ordering::Relaxed);
        let repeats = m.repeat_frames_encoded.load(Ordering::Relaxed);
        let video_bytes = m.video_bytes_encoded.load(Ordering::Relaxed);
        let audio_bytes = m.audio_bytes_encoded.load(Ordering::Relaxed);
        let max_gap_us = m.window_max_frame_gap_us.swap(0, Ordering::Relaxed);

        let df = frames.saturating_sub(self.last_frames);
        let dc = captured.saturating_sub(self.last_captured);
        let d_fresh = fresh.saturating_sub(self.last_fresh);
        let dvb = video_bytes.saturating_sub(self.last_video_bytes);
        let dab = audio_bytes.saturating_sub(self.last_audio_bytes);

        let video_fps = df as f64 / dt;
        let capture_fps = dc as f64 / dt;
        let fresh_fps = d_fresh as f64 / dt;
        let video_bitrate_kbps = (dvb as f64 * 8.0) / (dt * 1000.0);
        let audio_bitrate_kbps = (dab as f64 * 8.0) / (dt * 1000.0);

        self.last_sample_at = now;
        self.last_frames = frames;
        self.last_captured = captured;
        self.last_fresh = fresh;
        self.last_video_bytes = video_bytes;
        self.last_audio_bytes = audio_bytes;

        let enc_us = m.last_encode_latency_us.load(Ordering::Relaxed);
        let mux_us = m.last_mux_latency_us.load(Ordering::Relaxed);
        let pace_us = m.last_pace_latency_us.load(Ordering::Relaxed);
        let queue_age_us = m.last_queue_age_us.load(Ordering::Relaxed);

        TelemetrySnapshot {
            uptime_secs: now.duration_since(self.started_at).as_secs_f64(),
            capture_fps,
            video_fps,
            fresh_fps,
            video_bitrate_kbps,
            target_bitrate_kbps: m.target_bitrate_kbps.load(Ordering::Relaxed) as u32,
            audio_bitrate_kbps,
            encode_latency_us: enc_us,
            mux_latency_us: mux_us,
            pace_latency_us: pace_us,
            queue_age_us,
            max_frame_gap_ms: max_gap_us as f64 / 1000.0,
            estimated_pipeline_latency_ms: (enc_us + queue_age_us + mux_us + pace_us) as f64 / 1000.0,
            video_frames_encoded: frames,
            fresh_frames_encoded: fresh,
            repeat_frames_encoded: repeats,
            video_frames_dropped: m.video_frames_dropped.load(Ordering::Relaxed),
            idr_recoveries: m.idr_recoveries.load(Ordering::Relaxed),
            audio_frames_sent: m.audio_frames_sent.load(Ordering::Relaxed),
            rtp_packets_sent: m.rtp_packets_sent.load(Ordering::Relaxed),
            rtp_bytes_sent: m.rtp_bytes_sent.load(Ordering::Relaxed),
            idr_frames_sent: m.idr_frames_sent.load(Ordering::Relaxed),
            m13_idr_requests: m.m13_idr_requests.load(Ordering::Relaxed),
            keepalive_rtt_us: m.last_keepalive_rtt_us.load(Ordering::Relaxed),
            socket_eagain_events: m.socket_eagain_events.load(Ordering::Relaxed),
            active_encoder: self.active_encoder.clone(),
            zero_copy_dmabuf: self.zero_copy_dmabuf,
            memory_path: self.memory_path.clone(),
            blank_screen: false,
            freeze_frame: false,
        }
    }
}
