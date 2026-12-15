//! Cast media files to a TV over DLNA/UPnP, the way phone "cast" buttons do.
//!
//! Unlike Miracast, nothing is encoded here: the TV is told to play a URL and
//! fetches the file itself from [`MediaServer`], so it plays at the file's own
//! quality with the TV's player (and its remote control).

pub mod http;
pub mod renderer;
pub mod server;
pub mod xml;

pub use renderer::{
    MediaInfo, Position, Renderer, RendererProtocol, SubtitleInfo, TransportState, discover,
};
pub use server::{
    DEFAULT_MEDIA_PORT, MediaServer, MediaSource, Published, find_sidecar_subtitles, local_ip_for,
    mime_for_path,
};

use anyhow::{Result, anyhow};
use corpeti_chromecast::{CastMediaLoad, CastPlayerState, ChromecastMediaClient, srt_to_vtt};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tracing::{info, warn};

/// What the caster is playing, for UIs (serialized over IPC and JNI).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaStatus {
    pub active: bool,
    pub renderer_id: Option<String>,
    pub renderer_name: Option<String>,
    pub title: Option<String>,
    pub mime: Option<String>,
    pub state: Option<TransportState>,
    pub position_secs: Option<u64>,
    pub duration_secs: Option<u64>,
    pub volume: Option<u8>,
    /// Set when the renderer stopped answering.
    pub error: Option<String>,
    /// File name of the external subtitle sent with the media.
    #[serde(default)]
    pub subtitle: Option<String>,
    /// Percent done while the file is being prepared (converted) before playing.
    #[serde(default)]
    pub prepare_progress: Option<u8>,
}

#[derive(Clone)]
enum ActiveBackend {
    Dlna(Renderer),
    Chromecast {
        renderer: Renderer,
        client: Arc<ChromecastMediaClient>,
    },
}

#[derive(Clone)]
struct Playing {
    backend: ActiveBackend,
    title: String,
    mime: String,
    subtitle: Option<String>,
}

impl Playing {
    fn renderer(&self) -> &Renderer {
        match &self.backend {
            ActiveBackend::Dlna(r) | ActiveBackend::Chromecast { renderer: r, .. } => r,
        }
    }
}

fn map_cast_state(s: CastPlayerState) -> TransportState {
    match s {
        CastPlayerState::Playing => TransportState::Playing,
        CastPlayerState::Paused => TransportState::Paused,
        CastPlayerState::Buffering => TransportState::Transitioning,
        CastPlayerState::Idle => TransportState::Stopped,
        CastPlayerState::Unknown => TransportState::Unknown,
    }
}

/// One media server plus the renderer it is currently playing on.
pub struct MediaCaster {
    server: MediaServer,
    current: Mutex<Option<Playing>>,
}

impl MediaCaster {
    /// Binds the media server on `port`, or on a free port if that one is taken
    /// (a firewall may then block the TV).
    pub async fn new(port: u16) -> Result<Self> {
        let server = match MediaServer::bind(port).await {
            Ok(s) => s,
            Err(e) if port != 0 => {
                warn!("{e:#}; using a random port, which a firewall may block");
                MediaServer::bind(0).await?
            }
            Err(e) => return Err(e),
        };
        Ok(Self {
            server,
            current: Mutex::new(None),
        })
    }

    pub fn port(&self) -> u16 {
        self.server.port()
    }

    fn playing(&self) -> Result<Playing> {
        self.current
            .lock()
            .clone()
            .ok_or_else(|| anyhow!("nothing is playing"))
    }

    /// Serves `source` and tells `renderer` (DLNA or Chromecast) to play it.
    pub async fn play(&self, renderer: Renderer, mut source: MediaSource) -> Result<()> {
        let local_ip = local_ip_for(renderer.ip)?;
        self.server.clear();
        let media_title = source.title.clone();
        let mime = source.mime.clone();
        let size = source.size;
        let is_chromecast = renderer.is_chromecast();

        // Chromecast's Default Media Receiver natively renders WebVTT (text/vtt).
        // Transparently convert `.srt` subtitles to WebVTT in-memory so zero ffmpeg is needed.
        if is_chromecast
            && let Some(sub) = source.subtitle.as_ref()
            && sub.mime == "text/srt"
            && let Ok(raw) = sub.read_all()
        {
            let vtt = srt_to_vtt(&raw);
            source.subtitle = Some(Arc::new(MediaSource::from_bytes(
                vtt,
                "text/vtt".into(),
                sub.title.clone(),
            )));
        }

        let subtitle = source
            .subtitle
            .as_ref()
            .map(|s| (s.mime.clone(), s.extension().to_string(), s.title.clone()));
        let subtitle_name = subtitle.as_ref().map(|s| s.2.clone());
        let published = self.server.publish(Arc::new(source), local_ip);
        let url = published.url;
        info!(
            "Casting '{media_title}' ({mime}, {size} bytes{}) to {} ({}) via {url}",
            subtitle
                .as_ref()
                .map(|s| format!(", subtitles {}", s.2))
                .unwrap_or_default(),
            renderer.name,
            renderer.protocol,
        );

        let backend = if is_chromecast {
            let client = match ChromecastMediaClient::connect(renderer.ip, renderer.chromecast_port()).await {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    self.server.clear();
                    return Err(e);
                }
            };
            let vtt_url = published
                .subtitle_url
                .filter(|_| subtitle.as_ref().is_some_and(|(m, _, _)| m == "text/vtt"));
            let load = CastMediaLoad {
                url,
                mime: mime.clone(),
                title: media_title.clone(),
                subtitle_vtt_url: vtt_url,
                subtitle_name: subtitle_name.clone(),
            };
            if let Err(e) = client.load(&load).await {
                self.server.clear();
                return Err(e);
            }
            ActiveBackend::Chromecast { renderer, client }
        } else {
            let media = MediaInfo {
                url,
                title: media_title.clone(),
                mime: mime.clone(),
                size: Some(size),
                subtitle: published
                    .subtitle_url
                    .zip(subtitle)
                    .map(|(url, (mime, format, _))| SubtitleInfo { url, mime, format }),
            };
            if let Err(e) = renderer.load_and_play(&media).await {
                self.server.clear();
                return Err(e);
            }
            ActiveBackend::Dlna(renderer)
        };

        *self.current.lock() = Some(Playing {
            backend,
            title: media_title,
            mime,
            subtitle: subtitle_name,
        });
        Ok(())
    }

    pub async fn pause(&self) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.pause().await,
            ActiveBackend::Chromecast { client, .. } => client.pause().await,
        }
    }

    pub async fn resume(&self) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.play().await,
            ActiveBackend::Chromecast { client, .. } => client.play().await,
        }
    }

    /// Seeks; DLNA renderers that refuse to seek while paused (LG webOS) are resumed for
    /// the seek and paused again.
    pub async fn seek(&self, secs: u64) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Chromecast { client, .. } => client.seek(secs).await,
            ActiveBackend::Dlna(r) => {
                if r.transport_state().await.ok() != Some(TransportState::Paused) {
                    return r.seek(secs).await;
                }
                if r.seek(secs).await.is_ok() {
                    return Ok(());
                }
                r.play().await?;
                let res = r.seek(secs).await;
                r.pause().await?;
                res
            }
        }
    }

    pub async fn set_volume(&self, volume: u8) -> Result<()> {
        match self.playing()?.backend {
            ActiveBackend::Dlna(r) => r.set_volume(volume).await,
            ActiveBackend::Chromecast { client, .. } => client.set_volume(volume).await,
        }
    }

    /// Stops playback on the TV and stops serving the file.
    pub async fn stop(&self) -> Result<()> {
        let playing = self.current.lock().take();
        self.server.clear();
        match playing.map(|p| p.backend) {
            Some(ActiveBackend::Dlna(r)) => r.stop().await,
            Some(ActiveBackend::Chromecast { client, .. }) => client.stop().await,
            None => Ok(()),
        }
    }

    pub async fn status(&self) -> MediaStatus {
        let Some(p) = self.current.lock().clone() else {
            return MediaStatus::default();
        };
        let r = p.renderer();
        let mut st = MediaStatus {
            active: true,
            renderer_id: Some(r.id.clone()),
            renderer_name: Some(r.name.clone()),
            title: Some(p.title.clone()),
            mime: Some(p.mime.clone()),
            subtitle: p.subtitle.clone(),
            ..MediaStatus::default()
        };
        match &p.backend {
            ActiveBackend::Dlna(r) => {
                let (state, pos, vol) = tokio::join!(
                    r.transport_state(),
                    r.position(),
                    r.volume()
                );
                match state {
                    Ok(s) => st.state = Some(s),
                    Err(e) => st.error = Some(format!("{e:#}")),
                }
                if let Ok(pos) = pos {
                    st.position_secs = pos.position_secs;
                    st.duration_secs = pos.duration_secs;
                }
                st.volume = vol.ok();
            }
            ActiveBackend::Chromecast { client, .. } => match client.status().await {
                Ok(cs) => {
                    st.state = cs.state.map(map_cast_state);
                    st.position_secs = cs.position_secs;
                    st.duration_secs = cs.duration_secs;
                    st.volume = cs.volume;
                }
                Err(e) => st.error = Some(format!("{e:#}")),
            },
        }
        st
    }
}
