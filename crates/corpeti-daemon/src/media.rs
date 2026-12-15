//! DLNA media casting in the daemon: the file server must outlive the CLI/GUI call.

use crate::engine::CastEngine;
use anyhow::{Context, Result, anyhow, bail};
use corpeti_core::dlna::{
    self, DEFAULT_MEDIA_PORT, MediaCaster, MediaSource, MediaStatus, Renderer,
};
use corpeti_core::{MediaAction, MediaProbe, MediaTrack, SessionState};
use parking_lot::RwLock;
use std::net::IpAddr;
use std::path::Path;
use std::time::Duration;
use tokio::sync::OnceCell;
use tracing::info;

/// Port of the media server (`CORPETI_MEDIA_PORT` overrides).
fn media_port() -> u16 {
    std::env::var("CORPETI_MEDIA_PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(DEFAULT_MEDIA_PORT)
}

#[derive(Default)]
pub struct MediaService {
    caster: OnceCell<MediaCaster>,
    renderers: RwLock<Vec<Renderer>>,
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
        pick(&fresh).unwrap_or_else(|| Err(anyhow!("no DLNA media player found on the network")))
    }

    pub async fn play(
        &self,
        engine: &CastEngine,
        path: &str,
        query: Option<&str>,
        subtitle: Option<&str>,
    ) -> Result<String> {
        let path = Path::new(path);
        if !path.is_absolute() {
            bail!("media path must be absolute: {}", path.display());
        }
        let sub_path = match subtitle.map(str::trim) {
            None => dlna::find_sidecar_subtitles(path).into_iter().next(),
            Some("") => None,
            Some(p) => Some(std::path::PathBuf::from(p)),
        };
        let sub = match &sub_path {
            Some(p) => Some(MediaSource::open_subtitle(p)?),
            None => None,
        };
        let source = MediaSource::open(path)?.with_subtitle(sub);
        let renderer = self.resolve(query, &source.mime).await?;
        // Playing a file replaces Screen Share on that TV; end the Miracast session cleanly.
        let mut note = String::new();
        if active_cast_ip(&engine.state.read()) == Some(renderer.ip) {
            note = " (screen casting to this TV was stopped)".into();
        }
        if !note.is_empty() {
            info!(
                "Stopping the screen cast to {} to play media on it",
                renderer.name
            );
            engine.stop_cast().await;
        }
        let title = source.title.clone();
        let name = renderer.name.clone();
        self.caster()
            .await?
            .play(renderer, source)
            .await
            .with_context(|| format!("{name} did not start playback"))?;
        let subs = sub_path
            .and_then(|p| {
                p.file_name()
                    .map(|n| format!(" with subtitles {}", n.to_string_lossy()))
            })
            .unwrap_or_default();
        Ok(format!("Playing '{title}' on {name}{subs}{note}"))
    }

    pub async fn control(&self, action: MediaAction) -> Result<String> {
        info!("Media control: {action:?}");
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
