//! DLNA media casting in the daemon: the file server must outlive the CLI/GUI call.

use crate::engine::CastEngine;
use crate::prepare;
use anyhow::{Context, Result, anyhow, bail};
use corpeti_core::dlna::{
    self, DEFAULT_MEDIA_PORT, MediaCaster, MediaSource, MediaStatus, Renderer,
};
use corpeti_core::{MediaAction, MediaPrepare, MediaProbe, MediaTrack, SessionState};
use parking_lot::{Mutex, RwLock};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::{info, warn};

/// Port of the media server (`CORPETI_MEDIA_PORT` overrides).
fn media_port() -> u16 {
    std::env::var("CORPETI_MEDIA_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_MEDIA_PORT)
}

/// A play request (see `DaemonRequest::PlayMedia`).
#[derive(Debug, Clone, Default)]
pub struct PlayRequest {
    pub path: String,
    pub renderer: Option<String>,
    pub subtitle: Option<String>,
    pub prepare: Option<MediaPrepare>,
    pub start_at: Option<u64>,
    pub resume: bool,
}

/// A video being prepared with ffmpeg before it plays.
struct PrepareJob {
    id: uuid::Uuid,
    title: String,
    renderer_id: Option<String>,
    renderer_name: String,
    mime: String,
    progress: Arc<AtomicU8>,
    /// Set when it failed; kept so status can report it until the next play or stop.
    error: Option<String>,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
pub struct MediaService {
    caster: OnceCell<MediaCaster>,
    renderers: RwLock<Vec<Renderer>>,
    job: Mutex<Option<PrepareJob>>,
}

fn renderer_id_of(list: &[Renderer], name: &str) -> Option<String> {
    list.iter().find(|r| r.name == name).map(|r| r.id.clone())
}

/// Seeks once the TV plays (TVs refuse seeks while loading and resume at a keyframe).
fn spawn_seek_when_playing(engine: Arc<CastEngine>, start_at: Option<u64>) {
    let Some(secs) = start_at.filter(|s| *s > 0) else {
        return;
    };
    tokio::spawn(async move {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let st = engine.media.status().await;
            if !st.active {
                return;
            }
            if st.state == Some(dlna::TransportState::Playing) {
                if let Err(e) = engine.media.control(MediaAction::Seek { secs }).await {
                    warn!("Could not resume at {secs}s: {e:#}");
                }
                return;
            }
        }
    });
}

impl MediaService {
    async fn caster(&self) -> Result<&MediaCaster> {
        self.caster
            .get_or_try_init(|| MediaCaster::new(media_port()))
            .await
    }

    pub async fn discover(&self, duration_secs: u64) -> Result<Vec<Renderer>> {
        let found = dlna::discover(Duration::from_secs(duration_secs.clamp(1, 10))).await?;
        *self.renderers.write() = found.clone();
        Ok(found)
    }

    async fn resolve(&self, query: Option<&str>, mime: &str) -> Result<Renderer> {
        if self.renderers.read().is_empty() {
            self.discover(3).await?;
        }
        let pick = |list: &[Renderer]| select_renderer(list, query, mime);
        if let Some(r) = pick(&self.renderers.read()) {
            return r;
        }
        // The TV may have been off during the last search.
        let fresh = self.discover(3).await?;
        pick(&fresh)
            .unwrap_or_else(|| Err(anyhow!("no DLNA or Chromecast media player found on the network")))
    }

    /// Starts playing `req.path`. With `prepare`, ffmpeg first makes a fixed copy in the
    /// background (status reports its progress) and this returns right away.
    pub async fn play(&self, engine: &Arc<CastEngine>, req: PlayRequest) -> Result<String> {
        let path = PathBuf::from(&req.path);
        if !path.is_absolute() {
            bail!("media path must be absolute: {}", path.display());
        }
        let sub_path = match req.subtitle.as_deref().map(str::trim) {
            None => dlna::find_sidecar_subtitles(&path).into_iter().next(),
            Some("") => None,
            Some(p) => Some(PathBuf::from(p)),
        };
        let mime = dlna::mime_for_path(&path)
            .filter(|m| !m.starts_with("text/"))
            .with_context(|| {
                format!(
                    "{} is not a known video, audio or image type",
                    path.display()
                )
            })?
            .to_string();
        let prepare = req.prepare.clone().filter(MediaPrepare::is_needed);
        if prepare.is_some() && !mime.starts_with("video/") {
            bail!("only videos can be prepared for the TV");
        }
        let renderer = self.resolve(req.renderer.as_deref(), &mime).await?;
        self.cancel_job();
        // Playing a file replaces screen casting on that TV; end the Miracast/Chromecast session cleanly.
        let mut note = String::new();
        let cast_ip = *engine.active_device_ip.read();
        if cast_ip.or_else(|| active_cast_ip(&engine.state.read())) == Some(renderer.ip) {
            note = " (screen casting to this TV was stopped)".into();
            info!(
                "Stopping the screen cast to {} to play media on it",
                renderer.name
            );
            engine.stop_cast().await;
        }
        let title = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let name = renderer.name.clone();

        let Some(prepare) = prepare else {
            let sub = sub_path
                .as_deref()
                .map(MediaSource::open_subtitle)
                .transpose()?;
            let source = MediaSource::open(&path)?.with_subtitle(sub);
            let start_at = self.start_position(&req).await;
            self.caster()
                .await?
                .play(renderer, source)
                .await
                .with_context(|| format!("{name} did not start playback"))?;
            spawn_seek_when_playing(engine.clone(), start_at);
            let subs = sub_path
                .and_then(|p| {
                    p.file_name()
                        .map(|n| format!(" with subtitles {}", n.to_string_lossy()))
                })
                .unwrap_or_default();
            return Ok(format!("Playing '{title}' on {name}{subs}{note}"));
        };

        let encoder = prepare::audio_encoder().await?;
        let info = probe(&req.path).await?;
        if info.tracks.is_empty() {
            bail!("ffprobe is not installed or cannot read this file");
        }
        let container = if renderer.is_chromecast() {
            // Chromecast's Default Media Receiver has best-in-class MP4 + H.264 + AAC support.
            prepare::Container::Mp4
        } else if renderer.plays_type("video/x-matroska") || !renderer.plays_type("video/mp4") {
            prepare::Container::Matroska
        } else {
            prepare::Container::Mp4
        };
        let dir = prepare::work_dir();
        prepare::clean_work_dir();
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;
        let output = dir.join(format!(
            "{}.{}",
            uuid::Uuid::new_v4().simple(),
            container.extension()
        ));
        let charset = sub_path.as_deref().and_then(prepare::subtitle_charset);
        let args = prepare::ffmpeg_args(&prepare::Plan {
            input: &path,
            output: &output,
            tracks: &info.tracks,
            options: &prepare,
            subtitle: sub_path.as_deref(),
            subtitle_charset: charset,
            container,
            audio_encoder: encoder,
        })?;
        info!("Preparing '{title}' for {name}: ffmpeg {:?}", args);
        let progress = Arc::new(AtomicU8::new(0));
        let job_id = uuid::Uuid::new_v4();
        let task = tokio::spawn({
            let engine = engine.clone();
            let progress = progress.clone();
            let title = title.clone();
            async move {
                let result = async {
                    prepare::run(args, info.duration_secs, progress).await?;
                    let mut source = MediaSource::open(&output)?;
                    // The open file keeps the data until playback ends.
                    let _ = std::fs::remove_file(&output);
                    source.title = title.clone();
                    if !prepare.embed_subtitles {
                        let sub = sub_path
                            .as_deref()
                            .map(MediaSource::open_subtitle)
                            .transpose()?;
                        source = source.with_subtitle(sub);
                    }
                    let media = &engine.media;
                    let start_at = media.start_position(&req).await;
                    let name = renderer.name.clone();
                    media
                        .caster()
                        .await?
                        .play(renderer, source)
                        .await
                        .with_context(|| format!("{name} did not start playback"))?;
                    spawn_seek_when_playing(engine.clone(), start_at);
                    anyhow::Ok(())
                }
                .await;
                let _ = std::fs::remove_file(&output);
                let mut job = engine.media.job.lock();
                if job.as_ref().is_some_and(|j| j.id == job_id) {
                    match result {
                        Ok(()) => *job = None,
                        Err(e) => {
                            warn!("Preparing '{title}' failed: {e:#}");
                            if let Some(j) = job.as_mut() {
                                j.error = Some(format!("{e:#}"));
                                j.task = None;
                            }
                        }
                    }
                }
            }
        });
        *self.job.lock() = Some(PrepareJob {
            id: job_id,
            title: title.clone(),
            renderer_id: renderer_id_of(&self.renderers.read(), &name),
            renderer_name: name.clone(),
            mime,
            progress,
            error: None,
            task: Some(task),
        });
        Ok(format!("Preparing '{title}' for {name}{note}"))
    }

    /// The known Chromecasts another app is casting a boostable stream to. Uses the renderers
    /// found by the last scan; UIs poll this to show a Boost button only when it would work.
    pub async fn boostable_streams(&self) -> Vec<corpeti_core::dlna::BoostableStream> {
        let list = self.renderers.read().clone();
        if !list.iter().any(|r| r.is_chromecast()) {
            return Vec::new();
        }
        match self.caster().await {
            Ok(caster) => caster.boostable_streams(&list).await,
            Err(e) => {
                warn!("Cannot check Chromecast streams: {e:#}");
                Vec::new()
            }
        }
    }

    /// Inspects an active Chromecast HLS stream (e.g. 3Cat, RTVE Play, live TV apps) and
    /// reloads it locked to its highest-resolution variant (typically 1080p) via the daemon's
    /// same-origin HLS proxy.
    pub async fn boost_chromecast(
        &self,
        engine: &Arc<CastEngine>,
        renderer_query: Option<&str>,
    ) -> Result<String> {
        self.cancel_job();
        let mut list = self.renderers.read().clone();
        if list.is_empty() || !list.iter().any(|r| r.is_chromecast()) {
            list = self.discover(3).await?;
        }
        let chromecasts: Vec<Renderer> = list
            .into_iter()
            .filter(|r| r.is_chromecast() && r.plays_video())
            .collect();
        if chromecasts.is_empty() {
            bail!("No video-capable Chromecast found on the network");
        }

        let target = if let Some(q) = renderer_query {
            let ql = q.trim().to_ascii_lowercase();
            chromecasts
                .into_iter()
                .find(|r| {
                    r.id.to_ascii_lowercase() == ql
                        || r.ip.to_string() == ql
                        || r.name.to_ascii_lowercase().contains(&ql)
                })
                .ok_or_else(|| anyhow!("No Chromecast matching '{q}' found"))?
        } else if chromecasts.len() == 1 {
            chromecasts.into_iter().next().unwrap()
        } else {
            // Multiple Chromecasts: pick whichever one is currently playing an HLS stream.
            let mut found = None;
            for r in chromecasts {
                if let Ok(Some(active)) =
                    corpeti_core::chromecast::inspect_active_media(r.ip, r.chromecast_port()).await
                    && active.is_hls()
                {
                    found = Some(r);
                    break;
                }
            }
            found.ok_or_else(|| {
                anyhow!("No Chromecast is currently playing an HLS stream (specify one with --to)")
            })?
        };

        if *engine.active_device_ip.read() == Some(target.ip) {
            engine.stop_cast().await;
        }

        let caster = self.caster().await?;
        let info = caster.boost_chromecast(target).await?;
        let before = info
            .before_resolution
            .as_deref()
            .unwrap_or("auto");
        let mbps = info.bandwidth_kbps as f64 / 1000.0;
        Ok(format!(
            "Boosted '{}' on {}: {} -> {} ({:.1} Mbps)",
            info.title, info.renderer_name, before, info.target_resolution, mbps
        ))
    }

    /// Where a (re)started file should begin: `start_at`, or with `resume` the position
    /// the TV is at now.
    async fn start_position(&self, req: &PlayRequest) -> Option<u64> {
        if let Some(s) = req.start_at {
            return Some(s);
        }
        if !req.resume {
            return None;
        }
        let caster = self.caster.get()?;
        caster.status().await.position_secs.filter(|p| *p > 0)
    }

    fn cancel_job(&self) -> bool {
        match self.job.lock().take() {
            Some(job) => {
                if let Some(task) = job.task {
                    task.abort(); // drops ffmpeg, which is killed
                }
                prepare::clean_work_dir();
                true
            }
            None => false,
        }
    }

    pub async fn control(&self, action: MediaAction) -> Result<String> {
        info!("Media control: {action:?}");
        if matches!(action, MediaAction::Stop) && self.cancel_job() {
            if let Some(c) = self.caster.get() {
                let _ = c.stop().await;
            }
            return Ok("Stopped".into());
        }
        if self.job.lock().as_ref().is_some_and(|j| j.error.is_none()) {
            bail!("the video is still being prepared for the TV");
        }
        let caster = self.caster().await?;
        match action {
            MediaAction::Pause => caster.pause().await.map(|_| "Paused".to_string()),
            MediaAction::Resume => caster.resume().await.map(|_| "Playing".to_string()),
            MediaAction::Stop => caster.stop().await.map(|_| "Stopped".to_string()),
            MediaAction::Seek { secs } => caster
                .seek(secs)
                .await
                .map(|_| format!("Seeked to {}", dlna::renderer::format_time(secs))),
            MediaAction::Volume { level } => caster
                .set_volume(level)
                .await
                .map(|_| format!("Volume {}", level.min(100))),
        }
    }

    pub async fn status(&self) -> MediaStatus {
        if let Some(job) = self.job.lock().as_ref() {
            return MediaStatus {
                active: job.error.is_none(),
                renderer_id: job.renderer_id.clone(),
                renderer_name: Some(job.renderer_name.clone()),
                title: Some(job.title.clone()),
                mime: Some(job.mime.clone()),
                state: Some(dlna::TransportState::Transitioning),
                prepare_progress: Some(job.progress.load(Ordering::Relaxed)),
                error: job.error.clone(),
                ..MediaStatus::default()
            };
        }
        match self.caster.get() {
            Some(c) => c.status().await,
            None => MediaStatus::default(),
        }
    }
}

/// External subtitle files next to `path` and, when ffprobe is installed, the
/// audio/subtitle tracks inside it.
pub async fn probe(path: &str) -> Result<MediaProbe> {
    let path = Path::new(path);
    if !path.is_file() {
        bail!("{} is not a file", path.display());
    }
    let external_subtitles = dlna::find_sidecar_subtitles(path)
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    let out = tokio::process::Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(path)
        .output()
        .await;
    let (tracks, duration_secs) = match out {
        Ok(o) if o.status.success() => parse_ffprobe(&o.stdout),
        _ => (Vec::new(), None),
    };
    Ok(MediaProbe {
        external_subtitles,
        tracks,
        duration_secs,
    })
}

fn parse_ffprobe(json: &[u8]) -> (Vec<MediaTrack>, Option<u64>) {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(json) else {
        return (Vec::new(), None);
    };
    let tag = |s: &serde_json::Value, k: &str| {
        s.get("tags")
            .and_then(|t| t.get(k))
            .and_then(|x| x.as_str())
            .map(str::to_string)
    };
    let tracks = v["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| {
            let kind = s["codec_type"].as_str()?;
            (kind == "audio" || kind == "subtitle").then(|| MediaTrack {
                kind: kind.to_string(),
                codec: s["codec_name"].as_str().unwrap_or("?").to_string(),
                language: tag(s, "language").filter(|l| l != "und"),
                title: tag(s, "title"),
                channels: s["channels"].as_u64().map(|c| c as u32),
                default: s["disposition"]["default"].as_u64() == Some(1),
            })
        })
        .collect();
    let duration = v["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok())
        .map(|d| d as u64);
    (tracks, duration)
}

/// Picks a renderer by id, IP or case-insensitive name fragment; with no query,
/// the only renderer found. `None` means nothing matched (search again).
fn select_renderer(list: &[Renderer], query: Option<&str>, mime: &str) -> Option<Result<Renderer>> {
    let Some(q) = query.map(str::trim).filter(|q| !q.is_empty()) else {
        // Without a choice, skip players that cannot play this kind of file (a speaker for a video).
        let able: Vec<Renderer> = list
            .iter()
            .filter(|r| r.plays_kind_of(mime))
            .cloned()
            .collect();
        return match able.as_slice() {
            [] => None,
            [only] => Some(Ok(only.clone())),
            many => Some(Err(anyhow!(
                "several media players found ({}); choose one with --to",
                many.iter()
                    .map(|r| format!("'{}' {}", r.name, r.ip))
                    .collect::<Vec<_>>()
                    .join(", ")
            ))),
        };
    };
    let ql = q.to_lowercase();
    list.iter()
        .find(|r| r.id == q || r.ip.to_string() == q)
        .or_else(|| list.iter().find(|r| r.name.to_lowercase().contains(&ql)))
        .cloned()
        .map(Ok)
}

/// IP of the TV a Miracast session is running to (`mice:IP:port` / `direct:IP:port` ids).
fn active_cast_ip(state: &SessionState) -> Option<IpAddr> {
    let id = match state {
        SessionState::Streaming { device_id, .. } | SessionState::Paused { device_id, .. } => {
            device_id
        }
        _ => return None,
    };
    let rest = id.split_once(':')?.1;
    let host = rest.rsplit_once(':').map_or(rest, |(h, _)| h);
    host.trim_matches(['[', ']']).parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(name: &str, ip: &str) -> Renderer {
        Renderer {
            id: format!("dlna:{name}"),
            name: name.into(),
            ip: ip.parse().unwrap(),
            location: String::new(),
            av_transport_type: String::new(),
            av_transport_url: String::new(),
            rendering_control_type: None,
            rendering_control_url: None,
            sink_mimes: Vec::new(),
            protocol: dlna::RendererProtocol::Dlna,
            port: 0,
        }
    }

    #[test]
    fn renderer_selection() {
        let tv = r("[LG] webOS TV OLED65GX6LA", "192.168.0.210");
        let sonos = r("192.168.0.198 - Sonos Arc", "192.168.0.198");
        let both = [tv.clone(), sonos.clone()];
        assert!(select_renderer(&[], None, "video/mp4").is_none());
        let mut speaker = sonos.clone();
        speaker.sink_mimes = vec!["audio/mpeg".into()];
        let tv_and_speaker = [tv.clone(), speaker.clone()];
        assert_eq!(
            select_renderer(&tv_and_speaker, None, "video/mp4")
                .unwrap()
                .unwrap(),
            tv
        );
        assert!(
            select_renderer(&tv_and_speaker, None, "audio/flac")
                .unwrap()
                .is_err()
        );
        assert_eq!(
            select_renderer(std::slice::from_ref(&tv), None, "video/mp4")
                .unwrap()
                .unwrap(),
            tv
        );
        assert!(
            select_renderer(&both, None, "video/mp4")
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("Sonos Arc")
        );
        assert_eq!(
            select_renderer(&both, Some("192.168.0.210"), "video/mp4")
                .unwrap()
                .unwrap(),
            tv
        );
        assert_eq!(
            select_renderer(&both, Some("sonos"), "video/mp4")
                .unwrap()
                .unwrap(),
            sonos
        );
        assert_eq!(
            select_renderer(&both, Some("dlna:[LG] webOS TV OLED65GX6LA"), "video/mp4")
                .unwrap()
                .unwrap(),
            tv
        );
        assert!(select_renderer(&both, Some("kitchen"), "video/mp4").is_none());
    }

    #[test]
    fn ffprobe_tracks() {
        let json = br#"{"streams":[
            {"codec_type":"video","codec_name":"hevc"},
            {"codec_type":"audio","codec_name":"eac3","channels":6,"disposition":{"default":1},"tags":{"language":"eng","title":"Surround"}},
            {"codec_type":"audio","codec_name":"aac","channels":2,"disposition":{"default":0},"tags":{"language":"spa"}},
            {"codec_type":"subtitle","codec_name":"subrip","disposition":{"default":0},"tags":{"language":"und"}}
        ],"format":{"duration":"5423.712"}}"#;
        let (tracks, dur) = parse_ffprobe(json);
        assert_eq!(dur, Some(5423));
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].codec, "eac3");
        assert_eq!((tracks[0].channels, tracks[0].default), (Some(6), true));
        assert_eq!(tracks[1].language.as_deref(), Some("spa"));
        assert_eq!(
            (tracks[2].kind.as_str(), tracks[2].language.as_ref()),
            ("subtitle", None)
        );
        assert_eq!(parse_ffprobe(b"garbage"), (Vec::new(), None));
    }

    #[test]
    fn cast_ip_from_device_ids() {
        let st = |id: &str| SessionState::Paused {
            device_id: id.into(),
            device_name: String::new(),
        };
        assert_eq!(
            active_cast_ip(&st("mice:192.168.0.210:7250")),
            "192.168.0.210".parse().ok()
        );
        assert_eq!(
            active_cast_ip(&st("direct:10.0.0.2:7236")),
            "10.0.0.2".parse().ok()
        );
        assert_eq!(active_cast_ip(&st("p2p:aa:bb:cc:dd:ee:ff")), None);
        assert_eq!(active_cast_ip(&SessionState::Idle), None);
    }
}
