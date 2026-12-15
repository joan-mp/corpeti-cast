//! PipeWire Ultra-Low-Latency Audio Router & Live Capture (`LPCM 48kHz 0ms` or `AAC-LC`).
//!
//! Creates a real virtual audio sink (`Corpeti Cast (<TV Name>)`) in PipeWire so:
//! - **RouteToTv**: Switches default sink to the TV sink (saving & restoring original default sink!)
//! - **KeepLocal**: Restores local speakers/headphones immediately mid-cast without interrupting video!
//! - **AppOnlyVirtualSink**: Keeps local default sink while letting user drag individual apps to TV!

use crate::gst_dyn::{GstDyn, GstElement, GST_CLOCK_TIME_NONE, GST_STATE_NULL, GST_STATE_PLAYING};
use anyhow::{anyhow, Context, Result};
use corpeti_core::{AudioCodec, AudioRoutingMode};
use crossbeam_channel::{bounded, Receiver, Sender};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Instant;
use tracing::{debug, info, warn};

/// Audio frame emitted by the capture thread (either raw S16LE PCM for WFD LPCM or AAC-ADTS bytes).
#[derive(Debug)]
pub struct AudioCaptureFrame {
    pub codec: AudioCodec,
    pub data: Vec<u8>,
    pub pts_90k: u64,
    /// Exact PCM sample count per channel represented by this frame (480 for 10 ms LPCM -> 900 ticks;
    /// 1024 for AAC-LC ADTS -> 1920 ticks at 48 kHz on the 90 kHz MPEG-TS clock!).
    pub samples_per_channel: u32,
}

impl AudioCaptureFrame {
    /// Exact duration of this audio frame on the 90 kHz MPEG-TS clock.
    pub fn duration_90k(&self) -> u64 {
        (self.samples_per_channel as u64 * 90_000) / 48_000
    }
}

/// Live audio router + capture handle (ALWAYS restores original system audio sink on Drop!).
pub struct AudioRouterHandle {
    pub sink_name: String,
    module_id: Option<String>,
    previous_default_sink: Option<String>,
    routing_mode: Arc<AtomicU8>,
    pipeline: Option<Arc<GstElement>>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    pub frames_rx: Receiver<AudioCaptureFrame>,
    pub bytes_captured: Arc<AtomicU64>,
    pub channel_drops: Arc<AtomicU64>,
    synthetic: bool,
}

fn mode_to_u8(m: AudioRoutingMode) -> u8 {
    match m {
        AudioRoutingMode::RouteToTv => 0,
        AudioRoutingMode::KeepLocal => 1,
        AudioRoutingMode::AppOnlyVirtualSink => 2,
    }
}

/// Returns true when GStreamer's `opusenc` plugin is available (used for Chromecast Cast Streaming audio).
pub fn has_opus_encoder() -> bool {
    GstDyn::global().is_ok_and(|gst| gst.has_element("opusenc"))
}

/// Removes any leftover `corpeti_cast_*` virtual sinks from a previous crashed/killed session
/// so stale TV entries never linger in the system volume picker.
pub fn cleanup_stale_virtual_sinks() {
    let Ok(list) = run_pactl(&["list", "short", "modules"]) else {
        return;
    };
    for line in list.lines() {
        let mut parts = line.split_whitespace();
        let Some(mod_id) = parts.next() else {
            continue;
        };
        let Some(mod_name) = parts.next() else {
            continue;
        };
        if mod_name == "module-null-sink" && line.contains("sink_name=corpeti_cast_")
            && run_pactl(&["unload-module", mod_id]).is_ok() {
                info!("Cleaned up stale PipeWire virtual sink module {}", mod_id);
            }
    }
}

impl AudioRouterHandle {
    pub fn start(
        tv_name: &str,
        initial_mode: AudioRoutingMode,
        codec: AudioCodec,
        synthetic: bool,
    ) -> Result<Self> {
        let sink_id = format!("corpeti_cast_{:04x}", rand::random::<u16>());
        let mut module_id = None;
        let mut previous_default_sink = None;

        if !synthetic {
            // Remove any stale virtual sinks left behind by a crashed session first.
            cleanup_stale_virtual_sinks();

            // Save current default sink before touching anything!
            previous_default_sink = run_pactl(&["get-default-sink"]).ok().map(|s| s.trim().to_string());
            debug!("Saved previous default audio sink: {:?}", previous_default_sink);

            let safe_tv = tv_name
                .replace(['\'', '"'], "")
                .trim()
                .to_string();
            let display_name = if safe_tv.is_empty() {
                "Wireless Display".to_string()
            } else {
                safe_tv
            };
            // Expose the casted TV as a first-class audio output in the system volume picker
            // (GNOME Quick Settings -> Sound Output / Settings -> Sound) with a display icon.
            let sink_props = format!(
                "sink_properties=\"device.description='{}' device.icon_name=video-display device.form_factor=tv\"",
                display_name
            );
            match run_pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={}", sink_id),
                "rate=48000",
                "channels=2",
                &sink_props,
            ]) {
                Ok(mod_id) => {
                    let mod_id = mod_id.trim().to_string();
                    info!(
                        "Created PipeWire virtual sink '{}' ('{}', module {})",
                        sink_id, display_name, mod_id
                    );
                    module_id = Some(mod_id);
                    if initial_mode == AudioRoutingMode::RouteToTv {
                        let _ = set_default_sink(&sink_id);
                    }
                }
                Err(e) => {
                    warn!("Could not create PipeWire virtual sink via pactl ({:#}); audio capture will fallback", e);
                }
            }
        }

        let routing_mode = Arc::new(AtomicU8::new(mode_to_u8(initial_mode)));
        // 32 × 10 ms = 320 ms buffer headroom so brief compositor/window-drag spikes never drop audio!
        let (tx, rx): (Sender<AudioCaptureFrame>, Receiver<AudioCaptureFrame>) = bounded(32);
        let rx_for_drop = rx.clone();
        let stop_flag = Arc::new(AtomicBool::new(false));

        let gst = GstDyn::global()?;
        let pipe_desc = build_audio_pipeline(&sink_id, codec, synthetic, gst);
        info!("Starting audio pipeline [{}]: {}", codec, pipe_desc);

        let pipeline = Arc::new(gst.parse_launch(&pipe_desc).context("create audio pipeline")?);
        let asink = pipeline
            .get_by_name("asink")
            .ok_or_else(|| anyhow!("missing asink in audio pipeline"))?;
        pipeline
            .set_state(GST_STATE_PLAYING)
            .context("set audio pipeline to PLAYING")?;

        let w_stop = stop_flag.clone();
        let w_mode = routing_mode.clone();
        let bytes_captured = Arc::new(AtomicU64::new(0));
        let channel_drops = Arc::new(AtomicU64::new(0));
        let w_bytes = bytes_captured.clone();
        let w_drops = channel_drops.clone();

        let worker = std::thread::Builder::new()
            .name("corpeti-aenc".into())
            .spawn(move || {
                let start = Instant::now();
                let mut base_pts_ns: Option<u64> = None;
                // Accumulate LPCM into exact 1920-byte (10 ms = 480 stereo samples) chunks for clean WFD PES
                let mut lpcm_accum: Vec<u8> = Vec::with_capacity(4096);
                let mut lpcm_chunk_pts: Option<u64> = None;

                while !w_stop.load(Ordering::Relaxed) {
                    match asink.try_pull_sample(50_000_000) {
                        Some((data, raw_pts_ns)) => {
                            // Always capture the virtual sink's monitor so the OS system volume
                            // picker (Speakers vs. Casted TV) is the single source of truth:
                            // when the user picks native speakers in the system menu, PipeWire
                            // naturally feeds silence here and immediately resumes TV audio the
                            // moment they switch back to the TV output.
                            let _ = w_mode.load(Ordering::Relaxed);
                            w_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);

                            let pts_90k = if raw_pts_ns != GST_CLOCK_TIME_NONE {
                                let base = *base_pts_ns.get_or_insert(raw_pts_ns);
                                (raw_pts_ns.saturating_sub(base) as u128 * 90_000 / 1_000_000_000) as u64 + 90_000
                            } else {
                                (start.elapsed().as_nanos() * 90_000 / 1_000_000_000) as u64 + 90_000
                            };

                            match codec {
                                AudioCodec::Lpcm48k => {
                                    if lpcm_accum.is_empty() {
                                        lpcm_chunk_pts = Some(pts_90k);
                                    }
                                    lpcm_accum.extend_from_slice(&data);
                                    // Emit 10 ms (1920 bytes = 6 WFD LPCM units = 480 stereo samples) packets
                                    while lpcm_accum.len() >= 1920 {
                                        let chunk: Vec<u8> = lpcm_accum.drain(..1920).collect();
                                        let p = lpcm_chunk_pts.unwrap_or(pts_90k);
                                        // 480 samples at 48 kHz = 900 ticks on 90 kHz clock
                                        lpcm_chunk_pts = Some(p.wrapping_add(900));
                                        let aframe = AudioCaptureFrame {
                                            codec: AudioCodec::Lpcm48k,
                                            data: chunk,
                                            pts_90k: p,
                                            samples_per_channel: 480, // 10 ms @ 48 kHz = 900 ticks
                                        };
                                        match tx.try_send(aframe) {
                                            Ok(()) => {}
                                            Err(crossbeam_channel::TrySendError::Full(f)) => {
                                                w_drops.fetch_add(1, Ordering::Relaxed);
                                                let _ = rx_for_drop.try_recv();
                                                let _ = tx.try_send(f);
                                            }
                                            Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
                                        }
                                    }
                                }
                                AudioCodec::AacLc48k => {
                                    let aframe = AudioCaptureFrame {
                                        codec: AudioCodec::AacLc48k,
                                        data,
                                        pts_90k,
                                        samples_per_channel: 1024, // 1024 samples @ 48 kHz = 1920 ticks
                                    };
                                    match tx.try_send(aframe) {
                                        Ok(()) => {}
                                        Err(crossbeam_channel::TrySendError::Full(f)) => {
                                            let _ = rx_for_drop.try_recv();
                                            let _ = tx.try_send(f);
                                        }
                                        Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
                                    }
                                }
                                AudioCodec::Opus48k => {
                                    let aframe = AudioCaptureFrame {
                                        codec: AudioCodec::Opus48k,
                                        data,
                                        pts_90k,
                                        samples_per_channel: 480, // 10 ms @ 48 kHz = 480 samples
                                    };
                                    match tx.try_send(aframe) {
                                        Ok(()) => {}
                                        Err(crossbeam_channel::TrySendError::Full(f)) => {
                                            w_drops.fetch_add(1, Ordering::Relaxed);
                                            let _ = rx_for_drop.try_recv();
                                            let _ = tx.try_send(f);
                                        }
                                        Err(crossbeam_channel::TrySendError::Disconnected(_)) => return,
                                    }
                                }
                            }
                        }
                        None => {
                            if asink.is_eos() {
                                break;
                            }
                        }
                    }
                }
            })
            .context("spawn audio capture thread")?;

        Ok(Self {
            sink_name: sink_id,
            module_id,
            previous_default_sink,
            routing_mode,
            pipeline: Some(pipeline),
            stop_flag,
            worker: Some(worker),
            frames_rx: rx,
            bytes_captured,
            channel_drops,
            synthetic,
        })
    }

    /// Switches audio routing LIVE mid-cast with ZERO video interruption!
    pub fn set_routing_mode(&self, mode: AudioRoutingMode) -> Result<()> {
        self.routing_mode.store(mode_to_u8(mode), Ordering::Relaxed);
        if self.synthetic {
            return Ok(());
        }
        match mode {
            AudioRoutingMode::RouteToTv => {
                set_default_sink(&self.sink_name)?;
                info!("Switched live audio routing -> TV ({})", self.sink_name);
            }
            AudioRoutingMode::KeepLocal | AudioRoutingMode::AppOnlyVirtualSink => {
                if let Some(prev) = &self.previous_default_sink {
                    let _ = set_default_sink(prev);
                    info!("Restored system default audio sink -> {} (mode={})", prev, mode);
                }
            }
        }
        Ok(())
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(p) = self.pipeline.take() {
            let _ = p.set_state(GST_STATE_NULL);
        }
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
        if !self.synthetic {
            if let Some(prev) = self.previous_default_sink.take() {
                // Respect any output switch the user made in the system volume picker during
                // the cast: only restore the previous sink if the TV sink is still active.
                let current_default = run_pactl(&["get-default-sink"])
                    .ok()
                    .map(|s| s.trim().to_string());
                if current_default.as_deref() == Some(self.sink_name.as_str()) {
                    let _ = set_default_sink(&prev);
                    info!("Restored previous default audio sink '{}'", prev);
                } else {
                    info!(
                        "Keeping user-selected system audio sink {:?} on cast stop",
                        current_default
                    );
                }
            }
            if let Some(mod_id) = self.module_id.take() {
                let _ = run_pactl(&["unload-module", &mod_id]);
                info!("Unloaded PipeWire virtual sink module {}", mod_id);
            }
        }
    }
}

impl Drop for AudioRouterHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

fn build_audio_pipeline(sink_name: &str, codec: AudioCodec, synthetic: bool, gst: &GstDyn) -> String {
    let src = if synthetic {
        "audiotestsrc is-live=true wave=sine freq=440 volume=0.25 ! audio/x-raw,format=S16LE,rate=48000,channels=2"
            .to_string()
    } else if gst.has_element("pipewiresrc") {
        // Native PipeWire capture pinned strictly to the virtual TV sink monitor.
        // - `provide-clock=false` prevents GStreamer from driving the pipeline off GstPipeWireClock
        //   (which drops PipeWire quanta under desktop/video load -> <1500 kbps & audible crackling).
        // - `min-buffers=16` guarantees PipeWire's RT thread always has free ring buffers.
        // - Power-of-2 `node.latency=1024/48000` (21.33 ms) matches PipeWire's default desktop
        //   quantum so media players (mpv/Cine, VLC, browsers) never XRUN on a forced 256-sample
        //   (5.33 ms) quantum, while capping burst size to <= 3 × 10 ms LPCM chunks.
        // - `node.dont-move/dont-reconnect/dont-fallback=true` keeps TV audio isolated when
        //   switching outputs in the GNOME system volume picker.
        format!(
            "pipewiresrc target-object={sink_name} client-name=corpeti-cast-audio do-timestamp=true provide-clock=false min-buffers=16 \
             stream-properties=\"props,stream.capture.sink=true,node.dont-reconnect=true,node.dont-move=true,node.dont-fallback=true,node.latency=(string)1024/48000,media.role=Screen\" \
             ! audio/x-raw,format=S16LE,rate=48000,channels=2"
        )
    } else {
        format!(
            "pulsesrc device={sink_name}.monitor buffer-time=12000 latency-time=6000 ! audio/x-raw,format=S16LE,rate=48000,channels=2"
        )
    };

    match codec {
        AudioCodec::Lpcm48k => {
            format!(
                "{src} ! appsink name=asink sync=false drop=false max-buffers=64 emit-signals=false"
            )
        }
        AudioCodec::AacLc48k => {
            let aac_enc = if gst.has_element("fdkaacenc") {
                "fdkaacenc bitrate=192000"
            } else {
                "avenc_aac bitrate=192000"
            };
            format!(
                "{src} ! audioconvert ! {aac_enc} ! aacparse ! audio/mpeg,stream-format=adts ! appsink name=asink sync=false drop=false max-buffers=64 emit-signals=false"
            )
        }
        AudioCodec::Opus48k => {
            format!(
                "{src} ! audioconvert ! audioresample ! opusenc bitrate=128000 frame-size=10 inband-fec=true ! audio/x-opus ! appsink name=asink sync=false drop=false max-buffers=64 emit-signals=false"
            )
        }
    }
}

fn run_pactl(args: &[&str]) -> Result<String> {
    let out = Command::new("pactl")
        .args(args)
        .output()
        .context("execute pactl")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(anyhow!("pactl {:?} failed: {}", args, stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn set_default_sink(target_sink: &str) -> Result<()> {
    // Only change the default sink (do NOT call `move-sink-input`, which pins individual
    // apps to the virtual sink in WirePlumber and prevents them from following when the
    // user later switches back to laptop speakers in the system volume picker).
    run_pactl(&["set-default-sink", target_sink])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pipewire_audio_pipeline_uses_non_clock_buffered_power_of_two_quantum_and_isolation() {
        let Ok(gst) = GstDyn::global() else {
            return;
        };
        if !gst.has_element("pipewiresrc") {
            return;
        }
        let desc = build_audio_pipeline("corpeti_cast_test", AudioCodec::Lpcm48k, false, gst);
        assert!(desc.contains("provide-clock=false"), "missing provide-clock=false: {desc}");
        assert!(desc.contains("min-buffers=16"), "missing min-buffers=16: {desc}");
        assert!(
            desc.contains("node.latency=(string)1024/48000"),
            "missing power-of-2 1024/48000 quantum: {desc}"
        );
        assert!(desc.contains("node.dont-move=true"), "missing dont-move: {desc}");
        assert!(desc.contains("node.dont-reconnect=true"), "missing dont-reconnect: {desc}");
        assert!(desc.contains("node.dont-fallback=true"), "missing dont-fallback: {desc}");
        assert!(desc.contains("drop=false"), "appsink must not drop audio buffers: {desc}");
    }
}
