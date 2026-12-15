//! `corpeti-cast` — Ultra-low-latency Linux Miracast CLI (controls `corpeti-castd`, runs standalone casts,
//! diagnostics, built-in Miracast Sink simulator, and full end-to-end benchmarks).

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use corpeti_core::{
    MediaAction,
    AudioCodec, AudioRoutingMode, CastDevice, SinkLatencyMode, CastSessionConfig, DaemonRequest, DaemonResponse,
    DisplayMode, MonitorPosition, QualityPreset, SessionState, VideoCodec, VideoEncodeConfig,
};
use corpeti_daemon::{CastEngine, DaemonClient};
use corpeti_media::{collect_diagnostics, launch_presentation_on_tv, DisplayManager};
use corpeti_sink::{run_full_benchmark_suite, run_sink_simulator, MiracastSinkConfig};
use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

#[derive(Parser, Debug)]
#[command(
    name = "corpeti-cast",
    version,
    about = "Ultra-low-latency universal Miracast (WFD + MICE) caster for Linux"
)]
struct Cli {
    /// Optional custom daemon Unix socket path
    #[arg(long, global = true)]
    socket: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ModeArg {
    Extend,
    Mirror,
    Window,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum VideoCodecArg {
    H264,
    Hevc,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ToggleArg {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PositionArg {
    Right,
    Left,
    Above,
    Below,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AudioArg {
    Tv,
    Local,
    Virtual,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum AudioCodecArg {
    Lpcm,
    Aac,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum PresetArg {
    UltraLowLatency,
    CrispText,
    Pro1440p60,
    Compat720p60,
}

#[derive(Subcommand, Debug)]
enum MediaCmd {
    Pause,
    Resume,
    Stop,
    /// List a file's audio and subtitle tracks and the subtitle files next to it
    Info { file: PathBuf },
    /// Show what is playing
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Jump to a position: seconds, MM:SS or H:MM:SS
    Seek {
        #[arg(value_parser = parse_media_time)]
        position: u64,
    },
    /// Set the player volume (0-100)
    Volume {
        #[arg(value_parser = clap::value_parser!(u8).range(0..=100))]
        level: u8,
    },
}

fn parse_media_time(s: &str) -> Result<u64, String> {
    let parts: Vec<&str> = s.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return Err(format!("expected seconds, MM:SS or H:MM:SS, got '{s}'"));
    }
    parts.iter().try_fold(0u64, |acc, p| {
        p.parse::<u64>().map(|v| acc * 60 + v).map_err(|_| format!("expected seconds, MM:SS or H:MM:SS, got '{s}'"))
    })
}

fn fmt_media_time(secs: Option<u64>) -> String {
    secs.map_or_else(|| "--:--".into(), corpeti_core::dlna::renderer::format_time)
}

fn print_response(resp: &DaemonResponse) -> Result<()> {
    match resp {
        DaemonResponse::Ok { message } => println!("{message}"),
        DaemonResponse::Error { message } => anyhow::bail!("{message}"),
        other => println!("{other:?}"),
    }
    Ok(())
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Inspect GPU VA-API zero-copy, Mutter virtual monitor, PipeWire, and Wi-Fi P2P readiness
    Diag,
    /// List active physical and virtual monitors
    Monitors,
    /// Scan for Miracast (Wi-Fi Direct P2P + LAN MS-MICE) and Chromecast displays in parallel
    Scan {
        #[arg(short, long, default_value_t = 5)]
        duration: u64,
        /// Output machine-readable JSON (used by GNOME Quick Settings extension)
        #[arg(long)]
        json: bool,
    },
    /// Cast to a discovered TV (Miracast or Chromecast, by name/ID) or direct IP[:port]
    Cast {
        /// Device ID, partial name, or IP[:port] (7250 = Miracast MICE, 8009 = Chromecast)
        target: String,
        #[arg(long, value_enum, default_value_t = ModeArg::Extend)]
        mode: ModeArg,
        #[arg(long, value_enum, default_value_t = PositionArg::Right)]
        position: PositionArg,
        #[arg(long, default_value_t = 1920)]
        width: u32,
        #[arg(long, default_value_t = 1080)]
        height: u32,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        #[arg(long, default_value_t = 1.0)]
        scale: f64,
        /// Physical monitor connector to mirror when --mode mirror (e.g. eDP-1)
        #[arg(long)]
        connector: Option<String>,
        /// Compositor window ID to cast directly when --mode window (GNOME Mutter Meta.Window id)
        #[arg(long)]
        window_id: Option<u64>,
        #[arg(long, value_enum, default_value_t = AudioArg::Tv)]
        audio: AudioArg,
        #[arg(long, value_enum, default_value_t = AudioCodecArg::Lpcm)]
        audio_codec: AudioCodecArg,
        #[arg(long, value_enum, default_value_t = VideoCodecArg::H264)]
        video_codec: VideoCodecArg,
        #[arg(long, value_enum, default_value_t = PresetArg::UltraLowLatency)]
        preset: PresetArg,
        /// Override target video bitrate in kbps (e.g. 20000 = 20 Mbps)
        #[arg(long)]
        bitrate: Option<u32>,
        /// Disable adaptive bitrate lowering on repeated M13 IDR requests (useful for benchmarks)
        #[arg(long)]
        no_abr: bool,
        /// Optional WPS PIN for Wi-Fi Direct TVs requiring PIN pairing
        #[arg(long)]
        pin: Option<String>,
        /// Use synthetic 1080p60 test video/audio instead of desktop capture
        #[arg(long)]
        synthetic: bool,
        /// Run in foreground standalone mode (without needing corpeti-castd)
        #[arg(long)]
        standalone: bool,
        /// How far video/audio PTS leads the PCR, in ms (6–500). Lower = less TV-side delay,
        /// but frames that arrive after their PTS may be dropped by the TV.
        #[arg(long, default_value_t = corpeti_core::DEFAULT_PLAYOUT_DELAY_MS)]
        playout_ms: u32,
        /// Stretch non-16:9 screens/windows to fill the TV instead of adding black bars
        #[arg(long)]
        stretch: bool,
        /// MS-WFDPE latency mode to request from MS-MICE sinks: low | normal | high | off
        #[arg(long, default_value = "low", value_parser = parse_sink_latency)]
        sink_latency: SinkLatencyMode,
    },
    /// Switch display mode live mid-cast without disconnecting (extend | mirror | window)
    Mode {
        #[arg(value_enum)]
        mode: ModeArg,
        /// Physical monitor connector to mirror when switching to mirror (e.g. eDP-1)
        #[arg(long)]
        connector: Option<String>,
        /// Compositor window ID to cast directly when switching to window (GNOME Mutter Meta.Window id)
        #[arg(long)]
        window_id: Option<u64>,
        #[arg(long, value_enum, default_value_t = PositionArg::Right)]
        position: PositionArg,
    },
    /// Switch audio routing live mid-cast (tv | local | virtual)
    Audio {
        #[arg(value_enum)]
        mode: AudioArg,
    },
    /// Adjust video bitrate live mid-cast (kbps)
    Bitrate { kbps: u32 },
    /// Inject an immediate hardware IDR keyframe
    Idr,
    /// Chromecast-style presentation launcher (Google Slides, YouTube, Figma, Web URL -> Virtual TV Monitor!)
    Present {
        /// Google Slides, YouTube, or web URL to present fullscreen on the TV
        url: String,
        /// Also open Speaker Notes / Editor on your laptop monitor (Google Slides)
        #[arg(long, default_value_t = true)]
        notes: bool,
    },
    /// Play a video, music or photo file on a TV or speaker (DLNA or Chromecast). The TV plays the file
    /// itself at full quality; control it with `corpeti-cast media` or the TV remote.
    Play {
        /// Media file to play
        file: PathBuf,
        /// Media player name, IP or id (default: the only one found; see `renderers`)
        #[arg(long)]
        to: Option<String>,
        /// External subtitle file (default: the first one next to the video, e.g. Movie.en.srt)
        #[arg(long, conflicts_with = "no_subtitles")]
        subtitle: Option<PathBuf>,
        /// Do not send a subtitle file
        #[arg(long)]
        no_subtitles: bool,
        /// Play this audio track (number from `media info`); uses ffmpeg
        #[arg(long, value_name = "N")]
        audio: Option<usize>,
        /// Convert the audio to AAC for TVs that play no sound (DTS, TrueHD...); uses ffmpeg
        #[arg(long)]
        convert_audio: bool,
        /// Put the subtitle file inside the video, for TVs that ignore subtitle files; uses ffmpeg
        #[arg(long, conflicts_with = "no_subtitles")]
        embed_subtitles: bool,
        /// Start at this time (seconds, MM:SS or H:MM:SS)
        #[arg(long, value_name = "TIME", value_parser = parse_media_time)]
        start_at: Option<u64>,
    },
    /// Control the file playing on the TV: pause | resume | stop | status | seek <[H:]MM:SS> | volume <0-100>
    Media {
        #[command(subcommand)]
        action: MediaCmd,
    },
    /// List DLNA and Chromecast media players (TVs, speakers) on the network
    Renderers {
        #[arg(short, long, default_value_t = 3)]
        duration: u64,
        #[arg(long)]
        json: bool,
    },
    /// Lock the stream another app is casting to a Chromecast (e.g. 3Cat, RTVE, live TV) to the best quality it offers
    Boost {
        /// Chromecast name, IP, or id (default: auto-detect the Chromecast playing HLS)
        #[arg(long)]
        to: Option<String>,
    },
    /// Freeze the current frame on the TV ("Hold Slide") while you freely edit on your laptop
    Freeze {
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Blank the TV screen ("Privacy Curtain") without disconnecting
    Blank {
        #[arg(value_enum)]
        state: ToggleArg,
    },
    /// Show live cast status and pipeline latency telemetry
    Status {
        /// Continuously refresh every second
        #[arg(short, long)]
        watch: bool,
        /// Output machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Stop the active cast cleanly (restores audio & removes virtual monitor)
    Stop,
    /// Run the built-in spec-compliant Miracast Sink simulator (for testing on localhost/LAN)
    Sink {
        #[arg(long, default_value = "127.0.0.1")]
        bind: IpAddr,
        #[arg(long, default_value_t = 7250)]
        mice_port: u16,
        #[arg(long, default_value_t = 19000)]
        rtp_port: u16,
        /// Optional path to dump received MPEG-TS stream
        #[arg(long)]
        dump_ts: Option<PathBuf>,
    },
    /// Run the full autonomous latency, throughput, PSNR/SSIM & M13 IDR benchmark suite
    Bench {
        #[arg(short, long, default_value_t = 5)]
        duration: u64,
        /// Print machine-readable JSON report
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let client = DaemonClient::new(cli.socket);

    match cli.command {
        Commands::Diag => {
            let d = collect_diagnostics().await;
            println!("=== corpeti-cast System Diagnostics ===");
            println!("OS:                     {}", d.os_pretty);
            println!("Session / Desktop:      {} / {}", d.session_type, d.desktop_env);
            println!("In-process GStreamer:   {}", yes_no(d.libgstreamer_loaded));
            println!("Preferred Encoder:      {}", d.preferred_encoder);
            println!("Zero-Copy DMA-BUF GPU:  {}", yes_no(d.zero_copy_dmabuf_supported));
            println!("Available Encoders:     {}", d.gpu_encoders_available.join(", "));
            println!("Mutter Virtual Monitor: {}", yes_no(d.mutter_screencast_available));
            println!("Mutter DisplayConfig:   {}", yes_no(d.mutter_display_config_available));
            println!("XDG Portal Fallback:    {}", yes_no(d.xdg_portal_available));
            println!("PipeWire Audio Router:  {}", yes_no(d.pipewire_available));
            println!(
                "Wi-Fi Direct P2P (NM):  {} ({})",
                yes_no(d.nm_wifi_p2p_available),
                d.wifi_p2p_interface.as_deref().unwrap_or("none")
            );
            println!("Firewall (RTSP 7236):   {}", d.firewall_rtsp_status);
            println!("Firewall (media files): {}", d.firewall_media_status);
        }
        Commands::Monitors => {
            let mons = DisplayManager::list_monitors().await?;
            println!("{:<12} {:<16} {:<16} {:<12} {:<8} FLAGS", "CONNECTOR", "PRODUCT", "MODE", "POSITION", "SCALE");
            for m in mons {
                let mut flags = Vec::new();
                if m.is_primary {
                    flags.push("PRIMARY");
                }
                if m.is_virtual {
                    flags.push("VIRTUAL");
                }
                println!(
                    "{:<12} {:<16} {}x{}@{:.0}Hz  {:>4},{:<6} {:.2}x    {}",
                    m.connector,
                    m.product,
                    m.width,
                    m.height,
                    m.refresh_hz,
                    m.x,
                    m.y,
                    m.scale,
                    flags.join(",")
                );
            }
        }
        Commands::Scan { duration, json } => {
            if !json {
                println!(
                    "Scanning for Miracast (Wi-Fi Direct P2P + LAN MS-MICE) and Chromecast displays for {}s...",
                    duration
                );
            }
            let devices = match client.request(&DaemonRequest::StartScan { duration_secs: duration }).await {
                Ok(DaemonResponse::Devices { devices }) => devices,
                _ => {
                    let eng = CastEngine::new();
                    eng.scan_devices(duration).await?
                }
            };
            if json {
                println!("{}", serde_json::to_string(&devices)?);
            } else if devices.is_empty() {
                println!("No Miracast displays found. Tip: make sure Screen Mirroring / Miracast is enabled on your TV, or test locally with `corpeti-cast sink`.");
            } else {
                println!("{:<28} {:<24} {:<20} {:<18} SIGNAL", "ID", "NAME", "PROTOCOL", "ADDR");
                for dev in devices {
                    let addr = dev
                        .ip
                        .map(|ip| format!("{}:{}", ip, dev.port))
                        .or(dev.mac_address)
                        .unwrap_or_else(|| "-".into());
                    let sig = dev
                        .signal_strength
                        .map(|s| format!("{}%", s))
                        .unwrap_or_else(|| "LAN".into());
                    println!("{:<28} {:<24} {:<20} {:<18} {}", dev.id, dev.name, dev.protocol, addr, sig);
                }
            }
        }
        Commands::Cast {
            target,
            mode,
            position,
            width,
            height,
            fps,
            scale,
            connector,
            window_id,
            audio,
            audio_codec,
            video_codec,
            preset,
            bitrate,
            no_abr,
            pin,
            synthetic,
            standalone,
            playout_ms,
            stretch,
            sink_latency,
        } => {
            let preset_val = match preset {
                PresetArg::UltraLowLatency => QualityPreset::UltraLowLatency,
                PresetArg::CrispText => QualityPreset::CrispDesktopText,
                PresetArg::Pro1440p60 => QualityPreset::Pro1440p60,
                PresetArg::Compat720p60 => QualityPreset::Compat720p60,
            };
            let mut video = VideoEncodeConfig::from_preset(preset_val);
            video.codec = match video_codec {
                VideoCodecArg::H264 => VideoCodec::H264,
                VideoCodecArg::Hevc => VideoCodec::Hevc,
            };
            video.width = width;
            video.height = height;
            video.fps = fps;
            if let Some(b) = bitrate {
                video.bitrate_kbps = b;
                video.cpb_size_kbits = (b / 12).clamp(600, 1200);
            }
            if no_abr {
                video.adaptive_bitrate = false;
            }
            video.preserve_aspect_ratio = !stretch;

            let display_mode = match mode {
                ModeArg::Extend => DisplayMode::Extend {
                    position: match position {
                        PositionArg::Right => MonitorPosition::Right,
                        PositionArg::Left => MonitorPosition::Left,
                        PositionArg::Above => MonitorPosition::Above,
                        PositionArg::Below => MonitorPosition::Below,
                    },
                    width,
                    height,
                    refresh_hz: fps,
                    scale,
                },
                ModeArg::Mirror => DisplayMode::Mirror { connector },
                ModeArg::Window => DisplayMode::PresentWindow { window_id },
            };

            let config = CastSessionConfig {
                display_mode,
                audio_mode: to_audio_mode(audio),
                audio_codec: match audio_codec {
                    AudioCodecArg::Lpcm => AudioCodec::Lpcm48k,
                    AudioCodecArg::Aac => AudioCodec::AacLc48k,
                },
                video,
                prefer_5ghz_p2p: true,
                wps_pin: pin,
                synthetic_source: synthetic,
                playout_delay_ms: playout_ms,
                sink_latency_mode: sink_latency,
            };

            let device = resolve_target(&target, &client).await?;
            println!("Connecting to {} ({}) ...", device.name, device.protocol);

            if !standalone {
                if let Ok(resp) = client
                    .request(&DaemonRequest::Connect {
                        device: device.clone(),
                        config: config.clone(),
                    })
                    .await
                {
                    println!("Daemon response: {:?}", resp);
                    return Ok(());
                }
                println!("Daemon not running -> running cast directly in foreground (Ctrl+C to stop)...");
            }

            let engine = CastEngine::new();
            engine.start_cast(device, config).await?;
            let ctrl_c = tokio::signal::ctrl_c();
            tokio::pin!(ctrl_c);
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tokio::select! {
                    _ = &mut ctrl_c => {
                        println!("\nStopping cast cleanly...");
                        engine.stop_cast().await;
                        break;
                    }
                    _ = tick.tick() => {
                        let st = engine.state.read().clone();
                        let tel = engine.latest_telemetry.read().clone();
                        match st {
                            SessionState::Streaming { negotiated_resolution, negotiated_audio, .. } => {
                                if let Some(t) = tel {
                                    println!(
                                        "[LIVE] {} | {} | [{}] out {:.1} / fresh {:.1} fps (rep {} drop {}) | {:.1} Mbps | gap_max {:.1}ms q_age {:.2}ms enc {:.2}ms pace {:.2}ms | IDRs: {} M13: {}",
                                        negotiated_resolution,
                                        negotiated_audio,
                                        t.memory_path,
                                        t.video_fps,
                                        t.fresh_fps,
                                        t.repeat_frames_encoded,
                                        t.video_frames_dropped,
                                        t.video_bitrate_kbps / 1000.0,
                                        t.max_frame_gap_ms,
                                        t.queue_age_us as f64 / 1000.0,
                                        t.encode_latency_us as f64 / 1000.0,
                                        t.pace_latency_us as f64 / 1000.0,
                                        t.idr_frames_sent,
                                        t.m13_idr_requests
                                    );
                                }
                            }
                            SessionState::Error { message } => {
                                eprintln!("Cast error: {}", message);
                                break;
                            }
                            SessionState::Idle => break,
                            other => println!("[STATE] {:?}", other),
                        }
                    }
                }
            }
        }
        Commands::Mode {
            mode,
            connector,
            window_id,
            position,
        } => {
            let display_mode = match mode {
                ModeArg::Extend => DisplayMode::Extend {
                    position: match position {
                        PositionArg::Right => MonitorPosition::Right,
                        PositionArg::Left => MonitorPosition::Left,
                        PositionArg::Above => MonitorPosition::Above,
                        PositionArg::Below => MonitorPosition::Below,
                    },
                    width: 1920,
                    height: 1080,
                    refresh_hz: 60,
                    scale: 1.0,
                },
                ModeArg::Mirror => DisplayMode::Mirror { connector },
                ModeArg::Window => DisplayMode::PresentWindow { window_id },
            };
            let resp = client
                .request(&DaemonRequest::SetDisplayMode { mode: display_mode })
                .await?;
            println!("{:?}", resp);
        }
        Commands::Audio { mode } => {
            let resp = client
                .request(&DaemonRequest::SetAudioMode {
                    mode: to_audio_mode(mode),
                })
                .await?;
            println!("{:?}", resp);
        }
        Commands::Bitrate { kbps } => {
            let resp = client
                .request(&DaemonRequest::SetBitrate { bitrate_kbps: kbps })
                .await?;
            println!("{:?}", resp);
        }
        Commands::Idr => {
            let resp = client.request(&DaemonRequest::ForceIdr).await?;
            println!("{:?}", resp);
        }
        Commands::Present { url, notes } => {
            match client
                .request(&DaemonRequest::PresentUrl {
                    url: url.clone(),
                    open_speaker_notes: notes,
                })
                .await
            {
                Ok(resp) => println!("{:?}", resp),
                Err(_) => {
                    let mons = DisplayManager::list_monitors().await.unwrap_or_default();
                    let plan = launch_presentation_on_tv(&url, &mons, notes)?;
                    println!("Launched {} on TV: {}", plan.kind_label, plan.tv_url);
                    if let Some(n) = plan.laptop_notes_url {
                        println!("Opened Presenter Notes on laptop: {}", n);
                    }
                }
            }
        }
        Commands::Play { file, to, subtitle, no_subtitles, audio, convert_audio, embed_subtitles, start_at } => {
            if audio == Some(0) {
                anyhow::bail!("audio tracks are numbered from 1 (see `corpeti-cast media info FILE`)");
            }
            let prepare = corpeti_core::MediaPrepare {
                audio_track: audio.map(|n| n - 1),
                convert_audio,
                embed_subtitles,
            };
            let prepare = prepare.is_needed().then_some(prepare);
            let path = std::fs::canonicalize(&file).with_context(|| format!("cannot open {}", file.display()))?;
            let subtitle = match (subtitle, no_subtitles) {
                (_, true) => Some(String::new()),
                (Some(s), _) => Some(
                    std::fs::canonicalize(&s)
                        .with_context(|| format!("cannot open {}", s.display()))?
                        .to_string_lossy()
                        .into_owned(),
                ),
                (None, false) => None,
            };
            println!("Starting playback (searching for the TV if needed)...");
            let resp = client
                .request(&DaemonRequest::PlayMedia {
                    path: path.to_string_lossy().into_owned(),
                    renderer: to,
                    subtitle,
                    prepare,
                    start_at,
                    resume: false,
                })
                .await?;
            print_response(&resp)?;
        }
        Commands::Media { action } => {
            let action = match action {
                MediaCmd::Status { json } => {
                    let resp = client.request(&DaemonRequest::GetMediaStatus).await?;
                    let DaemonResponse::MediaStatus { media } = resp else { return print_response(&resp) };
                    if json {
                        println!("{}", serde_json::to_string(&media)?);
                    } else if !media.active {
                        match media.error {
                            Some(e) => println!("Failed: {e}"),
                            None => println!("Nothing is playing"),
                        }
                    } else if let Some(p) = media.prepare_progress {
                        println!(
                            "Preparing {} for {}: {p}%",
                            media.title.as_deref().unwrap_or("?"),
                            media.renderer_name.as_deref().unwrap_or("?")
                        );
                    } else {
                        println!(
                            "{} on {}: {:?}  {} / {}{}",
                            media.title.as_deref().unwrap_or("?"),
                            media.renderer_name.as_deref().unwrap_or("?"),
                            media.state.unwrap_or(corpeti_core::dlna::TransportState::Unknown),
                            fmt_media_time(media.position_secs),
                            fmt_media_time(media.duration_secs),
                            media.volume.map(|v| format!("  volume {v}")).unwrap_or_default()
                        );
                        if let Some(e) = media.error {
                            println!("warning: {e}");
                        }
                    }
                    return Ok(());
                }
                MediaCmd::Info { file } => {
                    let path = std::fs::canonicalize(&file).with_context(|| format!("cannot open {}", file.display()))?;
                    let resp = client
                        .request(&DaemonRequest::ProbeMedia { path: path.to_string_lossy().into_owned() })
                        .await?;
                    let DaemonResponse::MediaProbe { probe } = resp else { return print_response(&resp) };
                    println!("Length: {}", fmt_media_time(probe.duration_secs));
                    let mut audio_no = 0;
                    for t in &probe.tracks {
                        let kind = if t.kind == "audio" {
                            audio_no += 1;
                            format!("audio {audio_no}")
                        } else {
                            t.kind.clone()
                        };
                        println!(
                            "  {:<9} {:<8} {:<5}{}{}{}",
                            kind,
                            t.codec,
                            t.language.as_deref().unwrap_or("-"),
                            t.channels.map(|c| format!(" {c}ch")).unwrap_or_default(),
                            t.title.as_deref().map(|x| format!(" \"{x}\"")).unwrap_or_default(),
                            if t.default { " (default)" } else { "" }
                        );
                    }
                    if probe.tracks.is_empty() {
                        println!("  (install ffprobe to list the tracks inside the file)");
                    }
                    for s in &probe.external_subtitles {
                        println!("  subtitle file: {s}");
                    }
                    return Ok(());
                }
                MediaCmd::Pause => MediaAction::Pause,
                MediaCmd::Resume => MediaAction::Resume,
                MediaCmd::Stop => MediaAction::Stop,
                MediaCmd::Seek { position } => MediaAction::Seek { secs: position },
                MediaCmd::Volume { level } => MediaAction::Volume { level },
            };
            print_response(&client.request(&DaemonRequest::MediaControl { action }).await?)?;
        }
        Commands::Renderers { duration, json } => {
            let resp = client.request(&DaemonRequest::ListRenderers { duration_secs: duration }).await?;
            let DaemonResponse::Renderers { renderers } = resp else { return print_response(&resp) };
            if json {
                println!("{}", serde_json::to_string(&renderers)?);
            } else if renderers.is_empty() {
                println!("No DLNA or Chromecast media players found");
            } else {
                for r in renderers {
                    println!("{:<36} {:<11} {:<16} {}", r.name, r.protocol, r.ip, r.id);
                }
            }
        }
        Commands::Boost { to } => {
            println!("Inspecting the Chromecast stream and locking its best quality...");
            let resp = client
                .request(&DaemonRequest::BoostCast { renderer: to })
                .await?;
            print_response(&resp)?;
        }
        Commands::Freeze { state } => {
            let enabled = matches!(state, ToggleArg::On);
            let resp = client
                .request(&DaemonRequest::SetFreezeFrame { enabled })
                .await?;
            println!("{:?}", resp);
        }
        Commands::Blank { state } => {
            let enabled = matches!(state, ToggleArg::On);
            let resp = client
                .request(&DaemonRequest::SetBlankScreen { enabled })
                .await?;
            println!("{:?}", resp);
        }
        Commands::Status { watch, json } => loop {
            let resp = client.request(&DaemonRequest::GetStatus).await?;
            if json {
                println!("{}", serde_json::to_string(&resp)?);
                break;
            }
            if let DaemonResponse::Status {
                state,
                telemetry,
                ..
            } = resp
            {
                println!("State: {:?}", state);
                if let Some(t) = telemetry {
                    println!(
                        "  FPS: {:.1} (fresh={:.1}, repeats={}, drops={}, idr_rec={}) | Memory: {} | Bitrate: {:.1} Mbps (target {} kbps) | Audio: {:.0} kbps",
                        t.video_fps,
                        t.fresh_fps,
                        t.repeat_frames_encoded,
                        t.video_frames_dropped,
                        t.idr_recoveries,
                        t.memory_path,
                        t.video_bitrate_kbps / 1000.0,
                        t.target_bitrate_kbps,
                        t.audio_bitrate_kbps
                    );
                    println!(
                        "  Latency: {:.2} ms (encode={:.2}ms, q_age={:.2}ms, mux={:.2}ms, pace={:.2}ms, max_gap={:.1}ms) | M13 IDRs: {} | EAGAIN: {}",
                        t.estimated_pipeline_latency_ms,
                        t.encode_latency_us as f64 / 1000.0,
                        t.queue_age_us as f64 / 1000.0,
                        t.mux_latency_us as f64 / 1000.0,
                        t.pace_latency_us as f64 / 1000.0,
                        t.max_frame_gap_ms,
                        t.m13_idr_requests,
                        t.socket_eagain_events
                    );
                }
            }
            if !watch {
                break;
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        },
        Commands::Stop => {
            let resp = client.request(&DaemonRequest::Disconnect).await?;
            println!("{:?}", resp);
        }
        Commands::Sink {
            bind,
            mice_port,
            rtp_port,
            dump_ts,
        } => {
            let stop = Arc::new(AtomicBool::new(false));
            let s2 = stop.clone();
            tokio::spawn(async move {
                let _ = tokio::signal::ctrl_c().await;
                s2.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            println!(
                "Starting Miracast Sink Simulator on {}:{} (MICE) / UDP {} (RTP). Connect with: corpeti-cast cast {}:{} --standalone",
                bind, mice_port, rtp_port, bind, mice_port
            );
            let stats = run_sink_simulator(
                MiracastSinkConfig {
                    bind_ip: bind,
                    mice_port,
                    rtp_port,
                    dump_ts_path: dump_ts,
                    max_duration: None,
                    trigger_m13_after: None,
                },
                stop,
                None,
            )
            .await?;
            println!("=== Sink Session Summary ===\n{}", serde_json::to_string_pretty(&stats)?);
        }
        Commands::Bench { duration, json } => {
            let report = run_full_benchmark_suite(duration).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!("\n╔══════════════════════════════════════════════════════════════════╗");
                println!("║           corpeti-cast End-to-End Benchmark Report               ║");
                println!("╚══════════════════════════════════════════════════════════════════╝");
                println!("Primary Encoder:     {}", report.primary_encoder_bench.encoder_name);
                println!(
                    "  Max 1080p Speed:   {:.1} fps (avg {:.2} ms/frame, p95 {:.2} ms)",
                    report.primary_encoder_bench.max_throughput_fps,
                    report.primary_encoder_bench.avg_encode_ms,
                    report.primary_encoder_bench.p95_encode_ms
                );
                println!("  Rust WFD Mux Avg:  {:.1} µs/frame", report.primary_encoder_bench.avg_mux_us);
                if let Some(base) = &report.openh264_baseline_bench {
                    println!(
                        "OpenH264 Baseline:   {:.1} fps (avg {:.2} ms/frame) -> {:.1}x FASTER with corpeti-cast!",
                        base.max_throughput_fps,
                        base.avg_encode_ms,
                        report.speedup_vs_openh264.unwrap_or(1.0)
                    );
                }
                let s = &report.end_to_end_sink_stats;
                println!("\nLive 1080p60 Miracast Source -> Sink (MS-MICE + RTSP M1–M16 + RTP/UDP):");
                println!(
                    "  Sustained Video:   {:.1} fps ({} frames, {} IDRs) @ {:.2} Mbps",
                    s.measured_video_fps, s.video_frames_received, s.idr_frames_received, s.measured_bitrate_mbps
                );
                println!(
                    "  WFD Audio (0ms):   {} LPCM 48kHz packets | A/V sync delta: {:.2} ms",
                    s.audio_lpcm_packets,
                    s.av_sync_delta_ms.unwrap_or(0.0)
                );
                println!(
                    "  Transport Health:  RTP lost={} | TS sync err={} | TS CC err={}",
                    s.rtp_packets_lost, s.ts_sync_errors, s.ts_cc_errors
                );
                println!(
                    "  Pipeline Latency:  est {:.2} ms (mux p50={}µs p99={}µs | pace p50={}µs p99={}µs)",
                    report.estimated_glass_pipeline_ms,
                    report.mux_p50_us,
                    report.mux_p99_us,
                    report.pace_p50_us,
                    report.pace_p99_us
                );
                println!(
                    "  M13 IDR Recovery:  {:.2} ms (Sink M13 -> Hardware IDR received at Sink!)",
                    s.m13_idr_recovery_ms.unwrap_or(-1.0)
                );
                println!(
                    "  H.264 TV Compat:   AUD={} | SPS+PPS on IDR={} | Profile={} L{:.1} | ref_frames={}",
                    yes_no(s.all_frames_have_aud),
                    yes_no(s.all_idrs_have_sps_pps),
                    s.sps_profile_idc.unwrap_or(0),
                    s.sps_level_idc.unwrap_or(0) as f64 / 10.0,
                    s.sps_max_ref_frames.unwrap_or(0)
                );
                println!(
                    "  Visual Quality:    PSNR={:.2} dB | SSIM={:.4} | ffprobe MPEG-TS={}",
                    report.visual_quality.psnr_avg_db.unwrap_or(0.0),
                    report.visual_quality.ssim_all.unwrap_or(0.0),
                    yes_no(report.visual_quality.ffprobe_valid_mpegts)
                );
            }
        }
    }

    Ok(())
}

fn to_audio_mode(a: AudioArg) -> AudioRoutingMode {
    match a {
        AudioArg::Tv => AudioRoutingMode::RouteToTv,
        AudioArg::Local => AudioRoutingMode::KeepLocal,
        AudioArg::Virtual => AudioRoutingMode::AppOnlyVirtualSink,
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "YES" } else { "NO" }
}

async fn resolve_target(target: &str, client: &DaemonClient) -> Result<CastDevice> {
    // Explicit `chromecast:IP[:port]` target?
    if let Some(rest) = target.strip_prefix("chromecast:") {
        if let Ok(sock) = rest.parse::<std::net::SocketAddr>() {
            return Ok(CastDevice::chromecast(
                format!("Chromecast ({})", sock.ip()),
                sock.ip(),
                sock.port(),
            ));
        }
        if let Ok(ip) = rest.parse::<IpAddr>() {
            return Ok(CastDevice::chromecast(
                format!("Chromecast ({})", ip),
                ip,
                corpeti_core::chromecast::DEFAULT_CHROMECAST_PORT,
            ));
        }
    }

    // Direct IP or IP:port? Port 8009 targets Chromecast; otherwise Miracast Direct/MICE.
    if let Ok(sock) = target.parse::<std::net::SocketAddr>() {
        if sock.port() == corpeti_core::chromecast::DEFAULT_CHROMECAST_PORT {
            return Ok(CastDevice::chromecast(
                format!("Chromecast ({})", sock.ip()),
                sock.ip(),
                sock.port(),
            ));
        }
        return Ok(CastDevice::direct_ip(format!("TV ({})", sock), sock.ip(), sock.port()));
    }
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(CastDevice::direct_ip(format!("TV ({})", ip), ip, 7250));
    }
    if target.eq_ignore_ascii_case("localhost") {
        return Ok(CastDevice::direct_ip(
            "Local Miracast Sink",
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            7250,
        ));
    }

    // Look up in daemon's cached devices or run quick scan
    let devices = match client.request(&DaemonRequest::ListDevices).await {
        Ok(DaemonResponse::Devices { devices }) if !devices.is_empty() => devices,
        _ => {
            let eng = CastEngine::new();
            eng.scan_devices(4).await.context("scan for target device")?
        }
    };

    let t_low = target.to_ascii_lowercase();
    devices
        .into_iter()
        .find(|d| d.id.to_ascii_lowercase() == t_low || d.name.to_ascii_lowercase().contains(&t_low))
        .ok_or_else(|| anyhow!("Could not find Miracast or Chromecast display matching '{}'. Run `corpeti-cast scan` first.", target))
}

fn parse_sink_latency(s: &str) -> std::result::Result<SinkLatencyMode, String> {
    SinkLatencyMode::parse(s).ok_or_else(|| format!("expected low, normal, high or off; got '{s}'"))
}
